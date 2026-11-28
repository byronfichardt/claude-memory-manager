//! The few places where macOS, Linux and Windows genuinely differ.

use std::path::{Path, PathBuf};

/// File name of the Claude Code CLI inside `~/.local/bin`.
#[cfg(windows)]
const CLAUDE_BINARY_NAMES: &[&str] = &["claude.exe", "claude.cmd"];
#[cfg(not(windows))]
const CLAUDE_BINARY_NAMES: &[&str] = &["claude"];

/// Spawning a console program (the `claude` CLI) from a GUI-subsystem process
/// on Windows opens a console window for every call unless this flag is set.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Keeps a child process from flashing a console window. No-op off Windows.
pub trait NoConsoleWindow {
    fn no_console_window(&mut self) -> &mut Self;
}

impl NoConsoleWindow for std::process::Command {
    fn no_console_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

impl NoConsoleWindow for tokio::process::Command {
    fn no_console_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        self.creation_flags(CREATE_NO_WINDOW);
        self
    }
}

/// The user's home folder, resolved the way Claude Code resolves it.
///
/// Claude Code (Node's `os.homedir()`) takes `USERPROFILE` on Windows before
/// asking the system; `dirs::home_dir()` only asks the system. The two have to
/// agree, or the app would look for `.claude` in a different folder from the
/// CLI it drives whenever `USERPROFILE` is redirected (a sandbox, a test run
/// against a throwaway home).
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(profile));
    }
    dirs::home_dir()
}

/// Where the Claude Code CLI lives.
///
/// GUI apps do not inherit the shell's PATH on macOS, so the native installer's
/// `~/.local/bin` is checked first on every OS. Windows then falls back to a
/// PATH search, because an npm install puts a `claude.cmd` shim elsewhere and
/// `Command` only resolves bare names to `.exe`.
pub fn claude_binary_path() -> String {
    let local_bin = home_dir().map(|h| h.join(".local").join("bin"));

    if let Some(ref dir) = local_bin {
        if let Some(found) = first_existing(dir, CLAUDE_BINARY_NAMES) {
            return found.to_string_lossy().to_string();
        }
    }

    #[cfg(windows)]
    if let Some(found) = find_on_path(CLAUDE_BINARY_NAMES) {
        return found.to_string_lossy().to_string();
    }

    match local_bin {
        // Unix keeps the historic behaviour: name the standard location even
        // when it is missing, so the error message says where it was expected.
        Some(dir) if cfg!(not(windows)) => dir.join("claude").to_string_lossy().to_string(),
        _ => "claude".to_string(),
    }
}

fn first_existing(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

#[cfg(windows)]
fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| first_existing(&dir, names))
}

/// Stop every other running copy of this executable and return how many were
/// stopped.
///
/// Each open Claude Code session keeps one copy running as its memory-tools
/// server, and each of those holds the database open. Windows will not delete
/// an open file, so "Uninstall cleanly" has to stop them first. Only processes
/// started from this exact file are touched.
#[cfg(windows)]
pub fn stop_other_copies() -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    let Ok(this_exe) = std::env::current_exe() else {
        return 0;
    };
    let this_pid = std::process::id();
    let mut stopped = 0;

    // SAFETY: plain Win32 calls on handles this function opens and closes
    // itself; every buffer passed is sized by the accompanying length.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;

        while more {
            let pid = entry.th32ProcessID;
            if pid != this_pid && pid != 0 {
                let process = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                );
                if !process.is_null() {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) != 0 {
                        let image = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
                        if same_path(&image, &this_exe) && TerminateProcess(process, 0) != 0 {
                            // Wait for the handles it held to be released.
                            WaitForSingleObject(process, 5000);
                            stopped += 1;
                        }
                    }
                    CloseHandle(process);
                }
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }

        CloseHandle(snapshot);
    }

    stopped
}

/// One spelling per directory, so the same repo never becomes two projects.
///
/// Windows hands the same folder over as `D:\repo`, `d:\repo`, `D:/repo` or
/// `\\?\D:\repo` depending on who is asking (Claude Code, Git, an editor).
/// Project identity is compared as text in SQL, so those must collapse to one
/// form: backslashes, upper-case drive letter, no trailing separator.
///
/// Paths that are not Windows-absolute (including Unix-style paths recorded on
/// another machine) are returned untouched, as is everything off Windows.
pub fn normalize_project_path(path: &Path) -> PathBuf {
    if cfg!(windows) {
        match normalize_windows_path(&path.to_string_lossy()) {
            Some(normalized) => PathBuf::from(normalized),
            None => path.to_path_buf(),
        }
    } else {
        path.to_path_buf()
    }
}

/// Pure string half of [`normalize_project_path`], testable on any OS.
/// Returns None when `raw` is not a drive-letter or UNC path.
pub fn normalize_windows_path(raw: &str) -> Option<String> {
    let unified = raw.replace('/', "\\");
    let rest = unified
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!(r"\\{}", r))
        .or_else(|| unified.strip_prefix(r"\\?\").map(str::to_string))
        .unwrap_or(unified);

    let bytes = rest.as_bytes();
    let is_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\';
    let is_unc = rest.starts_with(r"\\") && rest.len() > 2;
    if !is_drive && !is_unc {
        return None;
    }

    let mut out = if is_drive {
        format!("{}{}", rest[..1].to_ascii_uppercase(), &rest[1..])
    } else {
        rest
    };
    while out.len() > 3 && out.ends_with('\\') {
        out.pop();
    }
    Some(out)
}

/// Turn a path token from a shell command into a native absolute path.
///
/// Claude Code's Bash tool is Git Bash on Windows, so commands spell drives
/// three ways: `/d/repo/file`, `D:/repo/file` and `D:\repo\file`.
pub fn shell_token_to_path(token: &str) -> Option<PathBuf> {
    if cfg!(windows) {
        windows_shell_token_to_path(token).map(PathBuf::from)
    } else if token.starts_with('/') && token.len() > 1 {
        Some(PathBuf::from(token))
    } else {
        None
    }
}

/// Pure string half of [`shell_token_to_path`] for Windows, testable anywhere.
pub fn windows_shell_token_to_path(token: &str) -> Option<String> {
    let bytes = token.as_bytes();

    // /d/repo -> D:\repo (MSYS drive mount)
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b'/' {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        return normalize_windows_path(&format!("{}:{}", drive, &token[2..]));
    }

    normalize_windows_path(token)
}

/// True when two project paths name the same directory. Windows file systems
/// are case-insensitive and accept either separator.
pub fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if cfg!(windows) {
        let (a, b) = (a.to_string_lossy(), b.to_string_lossy());
        match (normalize_windows_path(&a), normalize_windows_path(&b)) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
            _ => false,
        }
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_paths_collapse_to_one_spelling() {
        for raw in [r"d:\Projects\repo", "D:/Projects/repo", r"\\?\D:\Projects\repo", r"D:\Projects\repo\"] {
            assert_eq!(normalize_windows_path(raw).as_deref(), Some(r"D:\Projects\repo"), "{}", raw);
        }
    }

    #[test]
    fn drive_root_keeps_its_separator() {
        assert_eq!(normalize_windows_path("c:/").as_deref(), Some(r"C:\"));
    }

    #[test]
    fn unc_paths_are_kept() {
        assert_eq!(
            normalize_windows_path(r"\\?\UNC\server\share\repo").as_deref(),
            Some(r"\\server\share\repo")
        );
        assert_eq!(
            normalize_windows_path("//server/share/repo/").as_deref(),
            Some(r"\\server\share\repo")
        );
    }

    #[test]
    fn unix_and_relative_paths_are_not_windows_paths() {
        assert_eq!(normalize_windows_path("/Users/byron/projects/hearth"), None);
        assert_eq!(normalize_windows_path("src/main.rs"), None);
        assert_eq!(normalize_windows_path("D:relative"), None);
    }

    #[test]
    fn git_bash_drive_mounts_become_drive_paths() {
        assert_eq!(
            windows_shell_token_to_path("/d/projects/repo/src").as_deref(),
            Some(r"D:\projects\repo\src")
        );
        assert_eq!(
            windows_shell_token_to_path("C:/Users/me/repo").as_deref(),
            Some(r"C:\Users\me\repo")
        );
        assert_eq!(windows_shell_token_to_path("/usr/bin/env"), None);
        assert_eq!(windows_shell_token_to_path("--flag"), None);
    }

    #[cfg(windows)]
    #[test]
    fn same_path_ignores_case_and_separator_on_windows() {
        assert!(same_path(Path::new(r"D:\Projects\Repo"), Path::new("d:/projects/repo")));
        assert!(!same_path(Path::new(r"D:\Projects\Repo"), Path::new(r"D:\Projects\Other")));
    }
}
