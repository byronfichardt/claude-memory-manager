//! Install / uninstall orchestration for Claude Memory Manager.
//!
//! Wires the app into Claude Code's config directories (CLAUDE.md managed
//! section, MCP server registration, UserPromptSubmit hook) and undoes all
//! of it. Invoked by thin Tauri command wrappers in `commands/autopilot.rs`.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::services::platform::{self, NoConsoleWindow};
use crate::services::{autostart, bootstrap, ingestion, profiles};
use crate::store::settings;

/// MCP server identifier written to `.claude.json` via `claude mcp add`.
pub const MCP_SERVER_NAME: &str = "claude-memory-manager";
/// Preference key for the auto-installed UserPromptSubmit hook.
pub const SETTING_HOOK_ENABLED: &str = "hook_enabled";
/// Optional override for the SQLite data directory (exposed via Settings UI
/// and propagated to the MCP child process via `--env` on registration).
pub const SETTING_CUSTOM_DB_DIR: &str = "custom_db_dir";

#[derive(Serialize)]
pub struct ConfigDirRegistration {
    pub label: String,
    pub path: String,
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct SetupResult {
    pub bootstrap: bootstrap::BootstrapStatus,
    pub ingestion: ingestion::IngestionReport,
    pub mcp_registrations: Vec<ConfigDirRegistration>,
}

#[derive(Serialize)]
pub struct UninstallStep {
    pub label: String,
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct UninstallReport {
    pub steps: Vec<UninstallStep>,
    pub data_dir_removed: bool,
    pub data_dir_path: String,
}

/// Full first-time setup: write the managed CLAUDE.md section, ingest existing
/// memory files, and register the MCP server + hook in every detected config
/// directory. Idempotent — safe to re-run.
pub fn run_first_time_setup() -> Result<SetupResult, String> {
    // Step 1: Write the managed section to every CLAUDE.md we can find
    // (also short-circuits with NO_CLAUDE_INSTALL if no ~/.claude* found)
    bootstrap::ensure_claude_md_all()?;

    // Step 2: Ingest existing memory files from all configs
    let report = ingestion::ingest_existing_files()?;

    // Step 3: Register the MCP server in every config dir — but only if the
    // claude CLI is available. Without it, `claude mcp add` would fail per
    // config dir with a confusing error. Probe once up front.
    let mcp_registrations = if bootstrap::is_claude_cli_available() {
        register_in_all_configs()
    } else {
        profiles::selected()
            .into_iter()
            .map(|profile| ConfigDirRegistration {
                label: profile.label,
                path: profile.dir.to_string_lossy().to_string(),
                success: false,
                error: Some(bootstrap::ERR_NO_CLAUDE_CLI.to_string()),
            })
            .collect()
    };

    let status = bootstrap::get_status()?;
    Ok(SetupResult {
        bootstrap: status,
        ingestion: report,
        mcp_registrations,
    })
}

/// Claude Code's own user-level config file for a profile, where
/// `claude mcp add --scope user` records servers.
///
/// The default profile's file sits *beside* its directory (`~/.claude.json`);
/// every other profile's sits inside it (`~/.claude-work/.claude.json`).
pub fn user_config_file(config_dir: &Path) -> PathBuf {
    user_config_file_for(config_dir, profiles::default_dir().as_deref())
}

fn user_config_file_for(config_dir: &Path, default_dir: Option<&Path>) -> PathBuf {
    let inside = config_dir.join(".claude.json");
    match default_dir {
        Some(d) if platform::same_path(d, config_dir) => config_dir
            .parent()
            .map(|home| home.join(".claude.json"))
            .unwrap_or(inside),
        _ => inside,
    }
}

/// The `CLAUDE_CONFIG_DIR` values to run the CLI with (None = unset) so that
/// every Claude Code session using this profile sees an MCP change.
///
/// A named profile is only ever reached through `CLAUDE_CONFIG_DIR`. The
/// default profile is used with the variable unset, which is what makes it the
/// default. It can also be launched with the variable pointing at `~/.claude`,
/// and Claude Code then keeps a second user config inside the directory; that
/// copy is kept in step when it already exists.
fn cli_config_envs(config_dir: &Path, default_dir: Option<&Path>) -> Vec<Option<PathBuf>> {
    let is_default = default_dir.is_some_and(|d| platform::same_path(d, config_dir));
    if !is_default {
        return vec![Some(config_dir.to_path_buf())];
    }
    let mut envs = vec![None];
    if config_dir.join(".claude.json").is_file() {
        envs.push(Some(config_dir.to_path_buf()));
    }
    envs
}

/// The `claude` CLI, pointed at one user config.
fn claude_cli(config_env: Option<&Path>) -> Command {
    let mut cmd = Command::new(bootstrap::claude_binary_path());
    match config_env {
        Some(dir) => cmd.env("CLAUDE_CONFIG_DIR", dir),
        // This process may itself have been launched with the variable set.
        None => cmd.env_remove("CLAUDE_CONFIG_DIR"),
    };
    cmd.no_console_window();
    cmd
}

fn file_registers_server(config_file: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(config_file) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };
    json.get("mcpServers")
        .and_then(|v| v.as_object())
        .is_some_and(|servers| servers.contains_key(MCP_SERVER_NAME))
}

/// Whether sessions using this profile will find the MCP server. Reads the
/// config file directly: `claude mcp list` health-checks every server.
pub fn is_mcp_registered_in(config_dir: &Path) -> bool {
    file_registers_server(&user_config_file(config_dir))
}

/// Remove the MCP server from a profile. A server that was not registered
/// counts as removed.
pub fn unregister_mcp_in_dir(config_dir: &Path) -> Result<(), String> {
    let mut errors = Vec::new();
    for config_env in cli_config_envs(config_dir, profiles::default_dir().as_deref()) {
        let output = claude_cli(config_env.as_deref())
            .args(["mcp", "remove", MCP_SERVER_NAME, "--scope", "user"])
            .output();
        match output {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).to_string();
                if !(stderr.contains("not found") || stderr.contains("No MCP server")) {
                    errors.push(stderr.trim().to_string());
                }
            }
            Err(e) => errors.push(e.to_string()),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Connect the app to one profile: CLAUDE.md section, MCP server, permission
/// and (when enabled) the hook.
pub fn connect_profile(config_dir: &Path) -> Result<(), String> {
    bootstrap::ensure_claude_md_in(config_dir)?;
    if !bootstrap::is_claude_cli_available() {
        return Err(bootstrap::ERR_NO_CLAUDE_CLI.to_string());
    }
    register_mcp_in_dir(config_dir)
}

/// Take every trace of the app out of one profile. The memory store is shared
/// between profiles and is left alone.
pub fn disconnect_profile(config_dir: &Path) -> Result<(), String> {
    let results = [
        bootstrap::remove_memory_hook_in(config_dir),
        bootstrap::remove_mcp_permissions_in(config_dir),
        unregister_mcp_in_dir(config_dir),
        bootstrap::remove_claude_md_section_in(config_dir),
    ];
    let errors: Vec<String> = results.into_iter().filter_map(Result::err).collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Register the MCP server in every selected profile.
pub fn register_in_all_configs() -> Vec<ConfigDirRegistration> {
    profiles::selected()
        .into_iter()
        .map(|profile| (profile.label, profile.dir))
        .map(|(label, dir)| {
            let path_str = dir.to_string_lossy().to_string();
            match register_mcp_in_dir(&dir) {
                Ok(_) => ConfigDirRegistration {
                    label,
                    path: path_str,
                    success: true,
                    error: None,
                },
                Err(e) => ConfigDirRegistration {
                    label,
                    path: path_str,
                    success: false,
                    error: Some(e),
                },
            }
        })
        .collect()
}

/// Register the MCP server for one profile through the claude CLI (see
/// [`cli_config_envs`] for which user config that reaches), AND write to that
/// dir's settings.json. Also installs the UserPromptSubmit hook for
/// deterministic memory retrieval.
pub fn register_mcp_in_dir(config_dir: &Path) -> Result<(), String> {
    let binary = std::env::current_exe()
        .map_err(|e| format!("Failed to get binary path: {}", e))?
        .to_string_lossy()
        .to_string();

    let mut add_args = vec![
        "mcp".to_string(),
        "add".to_string(),
        MCP_SERVER_NAME.to_string(),
        "--scope".to_string(),
        "user".to_string(),
    ];

    // If user has set a custom DB dir, pass it via --env so the MCP server
    // child process inherits it. This is the WithSecure XFENCE escape hatch.
    let custom_db = settings::get(SETTING_CUSTOM_DB_DIR, "").unwrap_or_default();
    if !custom_db.is_empty() {
        add_args.push("--env".to_string());
        add_args.push(format!("CLAUDE_MEMORY_DB_DIR={}", custom_db));
    }

    add_args.push("--".to_string());
    add_args.push(binary.clone());
    add_args.push("--mcp-server".to_string());

    for config_env in cli_config_envs(config_dir, profiles::default_dir().as_deref()) {
        // Remove existing (ignore errors)
        let _ = claude_cli(config_env.as_deref())
            .args(["mcp", "remove", MCP_SERVER_NAME, "--scope", "user"])
            .output();

        let output = claude_cli(config_env.as_deref())
            .args(&add_args)
            .output()
            .map_err(|e| format!("Failed to run 'claude mcp add' for {}: {}", config_dir.display(), e))?;

        if !output.status.success() {
            return Err(format!(
                "claude mcp add ({}) failed: {}",
                config_dir.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }

    bootstrap::ensure_mcp_permissions_in(config_dir)?;

    // Install the UserPromptSubmit hook for deterministic memory retrieval
    // (respect the user's auto_hook preference; default on)
    if settings::get_bool(SETTING_HOOK_ENABLED, true).unwrap_or(true) {
        let _ = bootstrap::ensure_memory_hook_in(config_dir, &binary);
    }

    Ok(())
}

/// Take the app out of every Claude Code profile on the machine: hook,
/// permission, MCP server and CLAUDE.md section. The memory store is left
/// alone.
///
/// Ordering matters: the hook is removed FIRST, so if any step later fails
/// the user isn't left with a broken hook pointing at a binary that may be
/// about to be deleted.
pub fn disconnect_everywhere() -> Vec<UninstallStep> {
    let mut steps: Vec<UninstallStep> = Vec::new();
    let dirs = bootstrap::list_claude_config_dirs();

    // Step 1: Remove the hook from every config dir
    for (label, dir) in &dirs {
        let result = bootstrap::remove_memory_hook_in(dir);
        steps.push(UninstallStep {
            label: format!("Remove hook ({})", label),
            success: result.is_ok(),
            error: result.err(),
        });
    }

    // Step 2: Remove MCP permission entry
    for (label, dir) in &dirs {
        let result = bootstrap::remove_mcp_permissions_in(dir);
        steps.push(UninstallStep {
            label: format!("Remove MCP permission ({})", label),
            success: result.is_ok(),
            error: result.err(),
        });
    }

    // Step 3: Unregister the MCP server via `claude mcp remove`
    for (label, dir) in &dirs {
        let result = unregister_mcp_in_dir(dir);
        steps.push(UninstallStep {
            label: format!("Unregister MCP ({})", label),
            success: result.is_ok(),
            error: result.err(),
        });
    }

    // Step 4: Remove managed CLAUDE.md section
    for (label, dir) in &dirs {
        let result = bootstrap::remove_claude_md_section_in(dir);
        steps.push(UninstallStep {
            label: format!("Strip CLAUDE.md section ({})", label),
            success: result.is_ok(),
            error: result.err(),
        });
    }

    steps
}

/// Remove every trace of Claude Memory Manager from the user's Claude Code
/// configuration, remove the sign-in entry and delete the local data
/// directory. Called from the "Danger zone" button in Settings before the app
/// itself is removed (dragged to the Trash on macOS, uninstalled from the Apps
/// list on Windows).
///
/// `startup_entry` is the name of the "start when I sign in" entry.
pub fn uninstall_everything(startup_entry: &str) -> UninstallReport {
    let mut steps = disconnect_everywhere();

    if cfg!(windows) {
        let result = autostart::remove(startup_entry);
        steps.push(UninstallStep {
            label: "Remove the start-at-sign-in entry".to_string(),
            success: result.is_ok(),
            error: result.err(),
        });
    }

    // Last: remove the data directory. On macOS/Linux an unlinked file with
    // open fds is fine, so the pool stays open and the app keeps running
    // against the deleted inode until it exits. Windows refuses to delete an
    // open file, so there everything holding the files is let go first: this
    // process's connections and embedding model, and the memory-tools server
    // of every open Claude Code session.
    #[cfg(windows)]
    {
        crate::services::embeddings::unload();
        crate::store::close();
        let stopped = platform::stop_other_copies();
        if stopped > 0 {
            steps.push(UninstallStep {
                label: format!(
                    "Stop the memory tools of {} open Claude Code session{}",
                    stopped,
                    if stopped == 1 { "" } else { "s" }
                ),
                success: true,
                error: None,
            });
        }
    }
    #[cfg(not(windows))]
    crate::store::shutdown();

    let data_dir = crate::store::data_dir();
    let data_dir_path = data_dir.to_string_lossy().to_string();
    let data_dir_removed = match remove_dir_with_retries(&data_dir) {
        Ok(_) => true,
        Err(e) => {
            steps.push(UninstallStep {
                label: "Delete the memory data".to_string(),
                success: false,
                error: Some(describe_leftovers(&data_dir, &e)),
            });
            false
        }
    };

    UninstallReport {
        steps,
        data_dir_removed,
        data_dir_path,
    }
}

/// A file that was just closed can stay locked for a moment on Windows (a
/// connection still being returned to the pool, antivirus scanning it), so try
/// for a few seconds before giving up. Elsewhere the first attempt decides.
fn remove_dir_with_retries(dir: &Path) -> std::io::Result<()> {
    let attempts: u32 = if cfg!(windows) { 10 } else { 1 };
    let mut last = Ok(());
    for attempt in 0..attempts {
        last = std::fs::remove_dir_all(dir);
        match &last {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if attempt + 1 < attempts => {
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            Err(_) => {}
        }
    }
    last
}

/// Say exactly what is still on disk and what to do about it.
fn describe_leftovers(dir: &Path, error: &std::io::Error) -> String {
    let names: Vec<String> = walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.path().strip_prefix(dir).ok().map(|p| p.display().to_string()))
        .collect();
    leftovers_message(&dir.display().to_string(), &names, &error.to_string())
}

fn leftovers_message(dir: &str, names: &[String], error: &str) -> String {
    if names.is_empty() {
        return format!(
            "{} could not be removed ({}). Quit this app, then delete that folder.",
            dir, error
        );
    }
    const SHOWN: usize = 5;
    let mut listed = names.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > SHOWN {
        listed.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    format!(
        "{} file{} in {} still open in another program: {} ({}). Quit this app, then delete that folder.",
        names.len(),
        if names.len() == 1 { " is" } else { "s are" },
        dir,
        listed,
        error
    )
}

/// Brings a hook installed by an older version up to every event it now answers.
pub fn upgrade_installed_hooks() {
    if !settings::get_bool(SETTING_HOOK_ENABLED, true).unwrap_or(true) {
        return;
    }
    let binary = match std::env::current_exe() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => return,
    };
    for (_, dir) in bootstrap::list_claude_config_dirs() {
        if bootstrap::memory_hook_needs_upgrade_in(&dir) {
            let _ = bootstrap::ensure_memory_hook_in(&dir, &binary);
        }
    }
}

/// Earlier versions registered the default profile's MCP server only in
/// `~/.claude/.claude.json`, which Claude Code reads solely when it is launched
/// with `CLAUDE_CONFIG_DIR=~/.claude`. Register it where a plain `claude`
/// session looks as well.
pub fn upgrade_default_profile_registration() {
    for profile in profiles::selected().into_iter().filter(|p| p.is_default) {
        let legacy_copy = profile.dir.join(".claude.json");
        if file_registers_server(&legacy_copy) && !is_mcp_registered_in(&profile.dir) {
            let _ = register_mcp_in_dir(&profile.dir);
        }
    }
}

/// Attempt a first-time setup automatically on launch, so users who install
/// this app and never click "Get started" still get CLAUDE.md injection,
/// ingestion, MCP registration, and hook install.
///
/// Fires once per install — the success marker at `<data_dir>/first-run.json`
/// suppresses future auto-runs. If a run fails (e.g. because Claude Code
/// isn't installed yet, or the CLI isn't on PATH), we deliberately leave the
/// marker absent so the next launch retries.
pub fn maybe_auto_bootstrap() {
    let marker_path = crate::store::data_dir().join("first-run.json");

    // Already completed a successful auto-run, and the app is still connected
    // somewhere: nothing to do. With the marker present but every profile
    // empty, the app was taken out of Claude Code without its data being
    // removed (on Windows: uninstalled from the Apps list, then installed
    // again), so set it up afresh.
    if is_successful_marker(&marker_path) && profiles::connected_anywhere() {
        return;
    }

    // Already bootstrapped via the UI button? Write the marker and exit.
    let status = match bootstrap::get_status() {
        Ok(s) => s,
        Err(_) => return,
    };

    if status.managed_section_present && status.memory_count > 0 {
        write_success_marker(&marker_path, "already-configured");
        return;
    }

    // Preconditions for auto-run: a Claude Code install must exist. If the
    // user hasn't installed Claude Code yet, there's nothing we can do — the
    // UI will render a "install Claude Code first" card.
    if !status.claude_code_installed {
        crate::store::record_startup_error(
            "Auto-bootstrap skipped: no ~/.claude* directory found. Install Claude Code and reopen.",
        );
        return;
    }

    // Run the same logic as the "Get started" button. Errors are logged;
    // marker is written only on success so transient failures retry later.
    match run_first_time_setup() {
        Ok(result) => {
            let any_mcp_success = result.mcp_registrations.iter().any(|r| r.success);
            let all_mcp_fail = !result.mcp_registrations.is_empty() && !any_mcp_success;

            if all_mcp_fail {
                // CLAUDE.md was still written, but MCP couldn't register.
                // Don't write the success marker — the user may resolve the
                // CLI path issue and benefit from a retry next launch.
                crate::store::record_startup_error(format!(
                    "Auto-bootstrap: CLAUDE.md injected but MCP registration failed in all {} config dir(s). Reopen after fixing the claude CLI.",
                    result.mcp_registrations.len()
                ));
            } else {
                write_success_marker(&marker_path, "ok");
            }
        }
        Err(e) => {
            crate::store::record_startup_error(format!(
                "Auto-bootstrap failed: {}. Will retry next launch.",
                e
            ));
        }
    }
}

fn is_successful_marker(path: &Path) -> bool {
    let content = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let json: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return false,
    };
    json.get("success").and_then(|v| v.as_bool()) == Some(true)
}

fn write_success_marker(path: &Path, reason: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let body = serde_json::json!({
        "success": true,
        "reason": reason,
        "timestamp": ts,
    });
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, body.to_string() + "\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home() -> PathBuf {
        let home = std::env::temp_dir().join(format!("cmm-installer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".claude-work")).unwrap();
        home
    }

    #[test]
    fn the_default_profile_keeps_its_user_config_beside_the_directory() {
        let home = temp_home();
        let default = home.join(".claude");

        assert_eq!(user_config_file_for(&default, Some(&default)), home.join(".claude.json"));
        assert_eq!(
            user_config_file_for(&home.join(".claude-work"), Some(&default)),
            home.join(".claude-work").join(".claude.json")
        );
    }

    #[test]
    fn the_default_profile_is_registered_without_claude_config_dir() {
        let home = temp_home();
        let default = home.join(".claude");

        assert_eq!(cli_config_envs(&default, Some(&default)), vec![None]);
    }

    #[test]
    fn a_default_profile_also_used_through_the_variable_gets_both_copies() {
        let home = temp_home();
        let default = home.join(".claude");
        std::fs::write(default.join(".claude.json"), "{}").unwrap();

        assert_eq!(
            cli_config_envs(&default, Some(&default)),
            vec![None, Some(default.clone())]
        );
    }

    #[test]
    fn a_named_profile_is_registered_through_claude_config_dir() {
        let home = temp_home();
        let work = home.join(".claude-work");

        assert_eq!(cli_config_envs(&work, Some(&home.join(".claude"))), vec![Some(work.clone())]);
    }

    #[test]
    fn leftovers_are_named_and_capped() {
        let one = leftovers_message(r"C:\data", &["memories.db".to_string()], "in use");
        assert!(one.contains("1 file is in"), "{}", one);
        assert!(one.contains("memories.db"), "{}", one);

        let many: Vec<String> = (0..8).map(|i| format!("f{}", i)).collect();
        let msg = leftovers_message(r"C:\data", &many, "in use");
        assert!(msg.contains("8 files are in"), "{}", msg);
        assert!(msg.contains("f4 and 3 more"), "{}", msg);
        assert!(!msg.contains("f5"), "{}", msg);

        let none = leftovers_message(r"C:\data", &[], "access denied");
        assert!(none.contains("could not be removed (access denied)"), "{}", none);
    }

    #[test]
    fn registration_is_read_from_the_user_config_file() {
        let home = temp_home();
        let file = home.join(".claude.json");
        assert!(!file_registers_server(&file));

        std::fs::write(&file, r#"{"mcpServers":{"other":{}}}"#).unwrap();
        assert!(!file_registers_server(&file));

        std::fs::write(&file, r#"{"mcpServers":{"claude-memory-manager":{"command":"x"}}}"#).unwrap();
        assert!(file_registers_server(&file));
    }
}
