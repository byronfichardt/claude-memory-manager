//! Project scoping utilities — resolving the active project from cwd or transcript,
//! and applying scope to memories on insert.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::services::platform;

/// How recently another session's pointer must have changed to be used as the
/// fallback when a server can't identify its own session.
const ACTIVE_PROJECT_TTL_SECS: u64 = 600;

/// A session's pointer is only rewritten when its project changes, so it is
/// kept until the session has been idle this long.
const ACTIVE_PROJECT_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

/// Filename (inside the memory manager data dir) for the hook→MCP project pointer.
const ACTIVE_PROJECT_FILENAME: &str = "active-project.json";

/// Walk upward from `start` looking for a `.git` directory or file (worktree).
/// Stops at `$HOME` or filesystem root.
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let home = platform::home_dir();
    let mut current: Option<&Path> = Some(start);

    while let Some(dir) = current {
        let git = dir.join(".git");
        // .git can be a directory (normal repo) or a file (worktree/submodule)
        if git.exists() {
            return Some(platform::normalize_project_path(dir));
        }

        // Stop at $HOME — don't resolve "anything under ~" as a project
        if let Some(ref h) = home {
            if platform::same_path(dir, h) {
                return None;
            }
        }

        current = dir.parent();
    }

    None
}

/// Path segment Claude Code uses for its per-ticket worktrees, in the Unix
/// and the Windows spelling. Stored project strings can hold either.
const CLAUDE_WORKTREE_SEGMENTS: [&str; 2] = [".claude/worktrees/", ".claude\\worktrees\\"];

/// Settings key holding a JSON object of `{ "<path prefix>": "<canonical path>" }`.
/// Used for checkouts that are genuine clones rather than worktrees (e.g. the
/// bugsnag-triage working copies under ~/.local/var), which `find_git_root`
/// legitimately resolves to themselves.
const SETTING_PROJECT_ALIASES: &str = "project_aliases";

/// Collapse a git worktree path to the repository's main worktree.
///
/// A linked worktree has a `.git` **file** containing `gitdir: <path>`, pointing
/// at `<main-repo>/.git/worktrees/<name>`. Walking back up from that to the
/// `.git` directory's parent yields the main worktree root.
///
/// Returns None when `path` is not a linked worktree.
fn main_worktree_of(path: &Path) -> Option<PathBuf> {
    let git = path.join(".git");
    if !git.is_file() {
        return None;
    }
    let contents = std::fs::read_to_string(&git).ok()?;
    let gitdir = contents.strip_prefix("gitdir:")?.trim();
    let gitdir = Path::new(gitdir);

    // <main>/.git/worktrees/<name> -> <main>/.git -> <main>
    let worktrees_dir = gitdir.parent()?;
    if worktrees_dir.file_name()? != "worktrees" {
        return None;
    }
    let dot_git = worktrees_dir.parent()?;
    if dot_git.file_name()? != ".git" {
        return None;
    }
    Some(dot_git.parent()?.to_path_buf())
}

/// Textual fallback for worktree paths whose checkout no longer exists on disk
/// (the directory is gone but the recorded project string persists in the store).
fn strip_claude_worktree_suffix(path: &Path) -> Option<PathBuf> {
    let s = path.to_string_lossy();
    let idx = CLAUDE_WORKTREE_SEGMENTS.iter().filter_map(|seg| s.find(seg)).min()?;
    Some(PathBuf::from(s[..idx].trim_end_matches(['/', '\\']).to_string()))
}

/// Read the user-configured alias table. Any problem yields an empty table —
/// a broken alias setting must never stop a memory being scoped.
fn load_aliases() -> HashMap<String, String> {
    match crate::store::settings::get(SETTING_PROJECT_ALIASES, "") {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => HashMap::new(),
    }
}

/// Pure half of [`canonical_project`], with the alias table supplied.
pub fn canonical_project_with_aliases(path: &Path, aliases: &HashMap<String, String>) -> PathBuf {
    let collapsed = main_worktree_of(path)
        .or_else(|| strip_claude_worktree_suffix(path))
        .unwrap_or_else(|| path.to_path_buf());
    // Git writes `gitdir:` with forward slashes on Windows, and callers pass
    // either separator; settle on one spelling before the path becomes a key.
    let collapsed = platform::normalize_project_path(&collapsed);
    match aliases.get(collapsed.to_string_lossy().as_ref()) {
        Some(target) => PathBuf::from(target),
        None => collapsed,
    }
}

/// Reduce any checkout path to a single stable identity for the repository.
///
/// Without this, one repo fragments into several project keys — a worktree, a
/// clone under another root, the main checkout — and project affinity scores
/// each of them as a *different* project (-0.20) instead of the same one (+0.40).
pub fn canonical_project(path: &Path) -> PathBuf {
    canonical_project_with_aliases(path, &load_aliases())
}

/// Resolve a directory to its project identifier.
/// Returns the canonical git root if inside a git repo, else None (we treat
/// ambiguity as "no project").
pub fn resolve_project(cwd: &Path) -> Option<PathBuf> {
    find_git_root(cwd).map(|root| canonical_project(&root))
}

/// True if two paths share their immediate parent directory.
/// e.g. /Users/byron/projects/personal/hearth and /Users/byron/projects/personal/classifyhq
/// both have parent /Users/byron/projects/personal — returns true.
pub fn shared_parent(a: &Path, b: &Path) -> bool {
    match (a.parent(), b.parent()) {
        (Some(pa), Some(pb)) => platform::same_path(pa, pb),
        _ => false,
    }
}

// Project-affinity scoring — additive re-rank boosts applied by the hook and
// the MCP memory_search tool when a current project is known.
pub const PROJECT_AFFINITY_EXACT: f64 = 0.40;
pub const PROJECT_AFFINITY_SHARED_PARENT: f64 = 0.15;
pub const PROJECT_AFFINITY_UNRELATED: f64 = -0.20;

/// Compute the project-affinity boost for a memory given the current active project.
/// - No active project → 0 (graceful degradation)
/// - Memory is global (NULL project) → 0 (globals always apply, neutral)
/// - Exact match → +0.40
/// - Shared immediate parent directory → +0.15
/// - Different project → -0.20
pub fn project_affinity(memory_project: Option<&str>, current: Option<&Path>) -> f64 {
    match (memory_project, current) {
        (_, None) => 0.0,
        (None, Some(_)) => 0.0,
        (Some(mp), Some(cp)) => {
            let mp_path = Path::new(mp);
            if platform::same_path(mp_path, cp) {
                PROJECT_AFFINITY_EXACT
            } else if shared_parent(mp_path, cp) {
                PROJECT_AFFINITY_SHARED_PARENT
            } else {
                PROJECT_AFFINITY_UNRELATED
            }
        }
    }
}

/// Compute the final scope for a new memory.
///
/// Rules (priority order):
/// 1. `memory_type == "user"` → always `None` (global, hard rule)
/// 2. Explicit override: `"global"` → None; absolute path → Some(path)
/// 3. Type-driven default:
///    - `feedback` / `reference` → None (global default)
///    - `project` / None / other → `detected_project` (or None if not detected)
pub fn resolve_memory_scope(
    memory_type: Option<&str>,
    explicit: Option<&str>,
    detected_project: Option<&Path>,
) -> Option<String> {
    resolve_memory_scope_with_aliases(memory_type, explicit, detected_project, &load_aliases())
}

/// Pure half of [`resolve_memory_scope`], with the alias table supplied.
pub fn resolve_memory_scope_with_aliases(
    memory_type: Option<&str>,
    explicit: Option<&str>,
    detected_project: Option<&Path>,
    aliases: &HashMap<String, String>,
) -> Option<String> {
    let canonical = |p: &Path| {
        canonical_project_with_aliases(p, aliases)
            .to_string_lossy()
            .to_string()
    };

    // Hard rule: user type is always global
    if memory_type == Some("user") {
        return None;
    }

    // Explicit override takes precedence
    if let Some(e) = explicit {
        let trimmed = e.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("global") {
            return None;
        }
        // Canonicalise too: a caller passing its own cwd inside a worktree would
        // otherwise mint a fresh project identity for the same repo.
        return Some(canonical(Path::new(trimmed)));
    }

    // Type-driven defaults
    match memory_type {
        Some("feedback") | Some("reference") => None,
        _ => detected_project.map(|p| canonical(p)),
    }
}

/// Parse a Claude Code session transcript (JSONL) and infer the active project.
/// Reads up to the last `max_entries` lines, extracts file paths from tool uses
/// (Read/Write/Edit/Glob/Grep, plus absolute paths in Bash commands), walks each
/// to its git root, and returns the most common root.
///
/// Returns None if the transcript is missing/malformed or no project-affine
/// activity is found.
pub fn infer_project_from_transcript(transcript_path: &Path) -> Option<PathBuf> {
    infer_project_from_transcript_with_limit(transcript_path, 50)
}

pub(crate) fn infer_project_from_transcript_with_limit(
    transcript_path: &Path,
    max_entries: usize,
) -> Option<PathBuf> {
    let recent = read_tail_lines(transcript_path, max_entries)?;

    // Count occurrences per git root, weighted by recency (later = higher weight)
    let mut counts: HashMap<PathBuf, f64> = HashMap::new();
    let total = recent.len();

    for (i, line) in recent.iter().enumerate() {
        // More recent entries get slightly higher weight
        let recency_weight = 1.0 + (i as f64 / total.max(1) as f64);

        let paths = extract_paths_from_line(line);
        for path in paths {
            if let Some(root) = find_git_root(&path) {
                *counts.entry(root).or_insert(0.0) += recency_weight;
            }
        }
    }

    counts
        .into_iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(root, _)| root)
}

/// First read window for `read_tail_lines`; grows 4x until it holds enough lines.
const TAIL_INITIAL_WINDOW_BYTES: u64 = 256 * 1024;

/// The last `max_lines` complete lines of `path`, read from the end of the file.
/// Transcripts reach tens of MB, and only their tail is needed.
fn read_tail_lines(path: &Path, max_lines: usize) -> Option<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut window = TAIL_INITIAL_WINDOW_BYTES.min(len);
    loop {
        file.seek(SeekFrom::Start(len - window)).ok()?;
        let mut buf = Vec::with_capacity(window as usize);
        file.by_ref().take(window).read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);

        let reached_start = window == len;
        let mut lines: Vec<&str> = text.lines().collect();
        if !reached_start && !lines.is_empty() {
            lines.remove(0);
        }
        if reached_start || lines.len() >= max_lines {
            let start = lines.len().saturating_sub(max_lines);
            return Some(lines[start..].iter().map(|l| l.to_string()).collect());
        }
        window = (window * 4).min(len);
    }
}

/// Extract file/directory paths from a single transcript JSONL line.
/// Handles `tool_use` blocks for Read/Write/Edit/Glob/Grep and absolute-path
/// mentions in Bash commands.
fn extract_paths_from_line(line: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let value: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return out,
    };

    // Only interested in assistant messages that contain tool_use blocks
    if value.get("type").and_then(|v| v.as_str()) != Some("assistant") {
        return out;
    }

    let content = value
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array());

    let Some(blocks) = content else { return out };

    for block in blocks {
        if block.get("type").and_then(|v| v.as_str()) != Some("tool_use") {
            continue;
        }
        let tool = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let input = match block.get("input") {
            Some(v) => v,
            None => continue,
        };

        match tool {
            "Read" | "Write" | "Edit" | "NotebookEdit" => {
                if let Some(p) = input.get("file_path").and_then(|v| v.as_str()) {
                    if let Some(path) = parse_path(p) {
                        out.push(path);
                    }
                }
            }
            "Glob" | "Grep" => {
                if let Some(p) = input.get("path").and_then(|v| v.as_str()) {
                    if let Some(path) = parse_path(p) {
                        out.push(path);
                    }
                }
            }
            "Bash" => {
                if let Some(cmd) = input.get("command").and_then(|v| v.as_str()) {
                    out.extend(extract_abs_paths_from_bash(cmd));
                }
            }
            _ => {}
        }
    }

    out
}

/// Parse a string as an absolute path. Ignores relative paths since we can't
/// know their git root without knowing the cwd at the time of the tool use.
fn parse_path(s: &str) -> Option<PathBuf> {
    let p = PathBuf::from(s);
    if p.is_absolute() {
        Some(p)
    } else {
        None
    }
}

/// Best-effort extraction of absolute paths from a Bash command string.
/// Looks for tokens that look like absolute paths: `/...` on Unix; on Windows
/// (where the Bash tool is Git Bash) `/d/...`, `D:/...` and `D:\...`.
fn extract_abs_paths_from_bash(cmd: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    // Split on whitespace, also break on common shell separators
    for token in cmd.split(|c: char| c.is_whitespace() || c == '|' || c == ';' || c == '&' || c == '"' || c == '\'') {
        if token.len() < 2 {
            continue;
        }
        // Strip trailing punctuation
        let cleaned = token.trim_end_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | ')' | ']'));
        if let Some(p) = platform::shell_token_to_path(cleaned) {
            if p.is_absolute() {
                out.push(p);
            }
        }
    }
    out
}

/// Path to the active-project pointer file. Lives alongside `memories.db` so
/// the hook (writer) and MCP server (reader) agree without extra config.
pub fn active_project_path() -> PathBuf {
    crate::store::data_dir().join(ACTIVE_PROJECT_FILENAME)
}

/// Write the detected active project for `session_id` to the pointer file.
/// Best-effort: returns early on any IO/serialization error. Uses a temp-file
/// rename for atomicity so a concurrent reader never sees a truncated file.
///
/// `project == None` clears this session's pointer (records it explicitly as
/// "no project"), so a session moving from a repo to a non-repo dir doesn't
/// leak the stale project.
pub fn write_active_project(session_id: &str, project: Option<&Path>) {
    write_active_project_at(&active_project_path(), session_id, project, now_unix());
}

fn write_active_project_at(
    path: &Path,
    session_id: &str,
    project: Option<&Path>,
    now: u64,
) {
    if session_id.is_empty() {
        return;
    }

    let recorded_sessions = |root: &mut serde_json::Value| {
        root.get_mut("sessions")
            .and_then(|v| v.as_object_mut())
            .cloned()
            .unwrap_or_default()
    };

    if let Some(mut root) = read_json(path) {
        if pointer_is_current(&recorded_sessions(&mut root), session_id, project, now) {
            return;
        }
    }

    // Hooks from parallel sessions fire together; without the lock each
    // read-modify-write drops the entries written in between.
    let Ok(lock) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(path.with_extension("lock"))
    else {
        return;
    };
    if lock.lock().is_err() {
        return;
    }

    let mut root = read_json(path).unwrap_or_else(|| serde_json::json!({ "sessions": {} }));
    let mut sessions = recorded_sessions(&mut root);

    prune_expired_sessions(&mut sessions, now);

    let entry = serde_json::json!({
        "project": project.map(|p| p.to_string_lossy().to_string()),
        "updated_at": now,
    });
    sessions.insert(session_id.to_string(), entry);

    root["sessions"] = serde_json::Value::Object(sessions);

    let _ = atomic_write_json(path, &root);
}

/// True when this session already records `project`. Each MCP server reads its
/// own session's entry, so the entry only needs writing when the project
/// changes. The data dir is scanned by endpoint protection, so skipping the
/// write saves ~10-60 ms per prompt.
fn pointer_is_current(
    sessions: &serde_json::Map<String, serde_json::Value>,
    session_id: &str,
    project: Option<&Path>,
    now: u64,
) -> bool {
    let Some(entry) = sessions.get(session_id).filter(|e| retained(e, now)) else {
        return false;
    };
    let recorded = entry.get("project").and_then(|v| v.as_str());
    let wanted = project.map(|p| p.to_string_lossy());

    recorded == wanted.as_deref()
}

fn retained(entry: &serde_json::Value, now: u64) -> bool {
    entry
        .get("updated_at")
        .and_then(|v| v.as_u64())
        .is_some_and(|ts| now.saturating_sub(ts) <= ACTIVE_PROJECT_RETENTION_SECS)
}

/// Claude Code passes each MCP server the id of the session that spawned it;
/// it is the same `session_id` the hook records.
const SESSION_ID_ENV: &str = "CLAUDE_CODE_SESSION_ID";

/// The project pointer for this process's own Claude session when the hook has
/// recorded one. Without a session id (or entry), falls back to the freshest
/// non-expired pointer across all sessions. Returns None if the file is
/// missing, unreadable, or every candidate is stale / has `project == null`.
pub fn read_active_project() -> Option<PathBuf> {
    let session_id = std::env::var(SESSION_ID_ENV).ok();
    read_active_project_at(&active_project_path(), session_id.as_deref(), now_unix())
}

fn read_active_project_at(path: &Path, own_session: Option<&str>, now: u64) -> Option<PathBuf> {
    let root = read_json(path)?;
    let sessions = root.get("sessions")?.as_object()?;

    if let Some(entry) = own_session.and_then(|sid| sessions.get(sid)).filter(|e| retained(e, now)) {
        return entry
            .get("project")
            .and_then(|v| v.as_str())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
    }

    let mut best: Option<(u64, PathBuf)> = None;
    for (_sid, entry) in sessions {
        let Some(updated_at) = entry.get("updated_at").and_then(|v| v.as_u64()) else {
            continue;
        };
        if now.saturating_sub(updated_at) > ACTIVE_PROJECT_TTL_SECS {
            continue;
        }
        let Some(project_str) = entry.get("project").and_then(|v| v.as_str()) else {
            // project is explicit None for this session — skip
            continue;
        };
        if project_str.is_empty() {
            continue;
        }
        let candidate = PathBuf::from(project_str);
        match &best {
            Some((best_ts, _)) if *best_ts >= updated_at => {}
            _ => best = Some((updated_at, candidate)),
        }
    }
    best.map(|(_, p)| p)
}

fn prune_expired_sessions(sessions: &mut serde_json::Map<String, serde_json::Value>, now: u64) {
    sessions.retain(|_, entry| retained(entry, now));
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn atomic_write_json(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cmm-project-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn find_git_root_finds_dot_git_directory() {
        let root = tmpdir();
        let repo = root.join("myrepo");
        let sub = repo.join("src").join("deep");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let found = find_git_root(&sub);
        assert_eq!(found, Some(repo));
    }

    #[test]
    fn find_git_root_finds_dot_git_file_worktree() {
        let root = tmpdir();
        let repo = root.join("myrepo");
        let sub = repo.join("app");
        fs::create_dir_all(&sub).unwrap();
        // Worktrees use a file, not a directory
        fs::write(repo.join(".git"), "gitdir: /some/other/path").unwrap();

        let found = find_git_root(&sub);
        assert_eq!(found, Some(repo));
    }

    #[test]
    fn find_git_root_returns_none_for_non_git() {
        let root = tmpdir();
        let sub = root.join("no-git").join("here");
        fs::create_dir_all(&sub).unwrap();

        let found = find_git_root(&sub);
        assert!(found.is_none());
    }

    #[test]
    fn shared_parent_exact_match() {
        let a = Path::new("/Users/byron/projects/personal/hearth");
        let b = Path::new("/Users/byron/projects/personal/classifyhq");
        assert!(shared_parent(a, b));
    }

    #[test]
    fn shared_parent_different_depths() {
        let a = Path::new("/Users/byron/projects/personal/hearth");
        let b = Path::new("/Users/byron/projects/work/hobbii-api");
        assert!(!shared_parent(a, b));
    }

    #[test]
    fn shared_parent_identical_paths() {
        let a = Path::new("/Users/byron/projects/personal/hearth");
        let b = Path::new("/Users/byron/projects/personal/hearth");
        // Same path → same parent
        assert!(shared_parent(a, b));
    }

    #[test]
    fn resolve_memory_scope_user_is_always_global() {
        let p = Path::new("/projects/hearth");
        assert_eq!(resolve_memory_scope(Some("user"), None, Some(p)), None);
        assert_eq!(resolve_memory_scope(Some("user"), Some("/override"), Some(p)), None);
        assert_eq!(resolve_memory_scope(Some("user"), Some("global"), None), None);
    }

    #[test]
    fn resolve_memory_scope_explicit_override() {
        let p = Path::new("/projects/hearth");
        assert_eq!(
            resolve_memory_scope(Some("project"), Some("global"), Some(p)),
            None
        );
        assert_eq!(
            resolve_memory_scope(Some("project"), Some("/other/path"), Some(p)),
            Some("/other/path".to_string())
        );
    }

    #[test]
    fn resolve_memory_scope_feedback_defaults_global() {
        let p = Path::new("/projects/hearth");
        assert_eq!(resolve_memory_scope(Some("feedback"), None, Some(p)), None);
        assert_eq!(resolve_memory_scope(Some("reference"), None, Some(p)), None);
    }

    #[test]
    fn resolve_memory_scope_project_defaults_to_detected() {
        let p = Path::new("/projects/hearth");
        assert_eq!(
            resolve_memory_scope(Some("project"), None, Some(p)),
            Some("/projects/hearth".to_string())
        );
        assert_eq!(resolve_memory_scope(Some("project"), None, None), None);
    }

    #[test]
    fn resolve_memory_scope_no_type_defaults_to_detected() {
        let p = Path::new("/projects/hearth");
        assert_eq!(
            resolve_memory_scope(None, None, Some(p)),
            Some("/projects/hearth".to_string())
        );
    }

    #[test]
    fn resolve_memory_scope_explicit_empty_treated_as_global() {
        assert_eq!(resolve_memory_scope(Some("project"), Some(""), None), None);
        assert_eq!(resolve_memory_scope(Some("project"), Some("  "), None), None);
    }

    #[test]
    fn infer_project_handles_missing_file() {
        let fake = Path::new("/nonexistent/path/to/transcript.jsonl");
        assert!(infer_project_from_transcript(fake).is_none());
    }

    #[test]
    fn infer_project_from_transcript_picks_most_common_root() {
        // Build a fake git repo structure
        let root = tmpdir();
        let hearth = root.join("hearth");
        let classify = root.join("classifyhq");
        fs::create_dir_all(hearth.join("src")).unwrap();
        fs::create_dir_all(classify.join("src")).unwrap();
        fs::create_dir_all(hearth.join(".git")).unwrap();
        fs::create_dir_all(classify.join(".git")).unwrap();

        let hearth_file = hearth.join("src/main.rs");
        let classify_file = classify.join("src/app.ts");
        fs::write(&hearth_file, "").unwrap();
        fs::write(&classify_file, "").unwrap();

        // Build a transcript with 3 Hearth tool uses and 1 ClassifyHQ
        let transcript_path = root.join("transcript.jsonl");
        let entries = vec![
            make_tool_use_line("Read", &hearth_file.to_string_lossy()),
            make_tool_use_line("Edit", &hearth_file.to_string_lossy()),
            make_tool_use_line("Read", &classify_file.to_string_lossy()),
            make_tool_use_line("Write", &hearth_file.to_string_lossy()),
        ];
        fs::write(&transcript_path, entries.join("\n")).unwrap();

        let detected = infer_project_from_transcript(&transcript_path);
        assert_eq!(detected, Some(hearth));
    }

    #[test]
    fn infer_project_handles_malformed_jsonl() {
        let root = tmpdir();
        let transcript = root.join("bad.jsonl");
        fs::write(&transcript, "not json\n{also not valid\n").unwrap();
        assert!(infer_project_from_transcript(&transcript).is_none());
    }

    #[test]
    fn infer_project_empty_transcript() {
        let root = tmpdir();
        let transcript = root.join("empty.jsonl");
        fs::write(&transcript, "").unwrap();
        assert!(infer_project_from_transcript(&transcript).is_none());
    }

    #[test]
    fn active_project_roundtrip_returns_written_path() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let project = PathBuf::from("/Users/byron/projects/personal/hearth");

        write_active_project_at(&file, "sess-1", Some(&project), 1_000);
        let got = read_active_project_at(&file, None, 1_000);
        assert_eq!(got, Some(project));
    }

    #[test]
    fn active_project_picks_most_recent_session() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");
        let classify = PathBuf::from("/projects/classifyhq");

        write_active_project_at(&file, "sess-old", Some(&hearth), 1_000);
        write_active_project_at(&file, "sess-new", Some(&classify), 1_100);

        let got = read_active_project_at(&file, None, 1_100);
        assert_eq!(got, Some(classify));
    }

    fn recorded_updated_at(file: &Path, session_id: &str) -> u64 {
        read_json(file).unwrap()["sessions"][session_id]["updated_at"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn active_project_unchanged_pointer_is_not_rewritten() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");

        write_active_project_at(&file, "sess-1", Some(&hearth), 1_000);
        write_active_project_at(&file, "sess-1", Some(&hearth), 1_010);

        assert_eq!(recorded_updated_at(&file, "sess-1"), 1_000);
        assert_eq!(read_active_project_at(&file, None, 1_010), Some(hearth));
    }

    #[test]
    fn active_project_rewritten_only_when_project_changes() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");
        let classify = PathBuf::from("/projects/classifyhq");

        write_active_project_at(&file, "sess-1", Some(&hearth), 1_000);
        write_active_project_at(&file, "sess-1", Some(&classify), 1_010);
        assert_eq!(recorded_updated_at(&file, "sess-1"), 1_010);

        let hours_later = 1_010 + 6 * 60 * 60;
        write_active_project_at(&file, "sess-1", Some(&classify), hours_later);
        assert_eq!(recorded_updated_at(&file, "sess-1"), 1_010);
        assert_eq!(read_active_project_at(&file, Some("sess-1"), hours_later), Some(classify));
    }

    #[test]
    fn active_project_idle_session_dropped_after_retention() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");
        let classify = PathBuf::from("/projects/classifyhq");

        write_active_project_at(&file, "sess-idle", Some(&hearth), 1_000);
        let week_later = 1_000 + ACTIVE_PROJECT_RETENTION_SECS + 1;
        write_active_project_at(&file, "sess-new", Some(&classify), week_later);

        assert!(read_json(&file).unwrap()["sessions"].get("sess-idle").is_none());
        assert_eq!(read_active_project_at(&file, Some("sess-idle"), week_later), Some(classify));
    }

    #[test]
    fn active_project_own_session_wins_over_fresher_session() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");
        let classify = PathBuf::from("/projects/classifyhq");

        write_active_project_at(&file, "sess-1", Some(&hearth), 1_000);
        write_active_project_at(&file, "sess-2", Some(&classify), 1_005);
        write_active_project_at(&file, "sess-1", Some(&hearth), 1_010);

        assert_eq!(recorded_updated_at(&file, "sess-1"), 1_000);
        assert_eq!(read_active_project_at(&file, Some("sess-1"), 1_010), Some(hearth));
        assert_eq!(read_active_project_at(&file, Some("sess-2"), 1_010), Some(classify.clone()));
        assert_eq!(read_active_project_at(&file, Some("sess-unknown"), 1_010), Some(classify));
    }

    #[test]
    fn active_project_own_session_without_project_does_not_borrow_another() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");

        write_active_project_at(&file, "sess-repo", Some(&hearth), 1_000);
        write_active_project_at(&file, "sess-home", None, 1_005);

        assert_eq!(read_active_project_at(&file, Some("sess-home"), 1_005), None);
    }

    #[test]
    fn active_project_expires_past_ttl() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");
        write_active_project_at(&file, "sess-1", Some(&hearth), 1_000);

        // Read well past the TTL window
        let got = read_active_project_at(&file, None, 1_000 + ACTIVE_PROJECT_TTL_SECS + 1);
        assert!(got.is_none());
    }

    #[test]
    fn active_project_none_clears_for_session() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");

        write_active_project_at(&file, "sess-1", Some(&hearth), 1_000);
        write_active_project_at(&file, "sess-1", None, 1_050);

        let got = read_active_project_at(&file, None, 1_050);
        assert!(got.is_none());
    }

    #[test]
    fn active_project_read_handles_missing_file() {
        let dir = tmpdir();
        let missing = dir.join("nope.json");
        assert!(read_active_project_at(&missing, None, 1_000).is_none());
    }

    #[test]
    fn active_project_write_ignores_empty_session_id() {
        let dir = tmpdir();
        let file = dir.join("active.json");
        let hearth = PathBuf::from("/projects/hearth");
        write_active_project_at(&file, "", Some(&hearth), 1_000);
        assert!(!file.exists());
    }

    #[test]
    fn read_tail_lines_returns_last_complete_lines_across_window_growth() {
        let root = tmpdir();
        let file = root.join("long.jsonl");
        let lines: Vec<String> = (0..60).map(|i| format!("{i}:{}", "x".repeat(10_000))).collect();
        fs::write(&file, lines.join("\n") + "\n").unwrap();

        let tail = read_tail_lines(&file, 50).unwrap();
        assert_eq!(tail, lines[10..].to_vec());
    }

    #[test]
    fn read_tail_lines_short_file_returns_every_line() {
        let root = tmpdir();
        let file = root.join("short.jsonl");
        fs::write(&file, "a\nb\nc").unwrap();
        assert_eq!(read_tail_lines(&file, 50).unwrap(), vec!["a", "b", "c"]);
    }

    fn make_tool_use_line(tool: &str, file_path: &str) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "name": tool,
                    "input": { "file_path": file_path }
                }]
            }
        })
        .to_string()
    }

    // ── Project canonicalisation ─────────────────────────────────────────────

    fn no_aliases() -> HashMap<String, String> {
        HashMap::new()
    }

    /// A real linked worktree: `.git` is a FILE pointing into the main repo.
    #[test]
    fn canonical_project_collapses_a_real_linked_worktree() {
        let base = tmpdir();
        let main_repo = base.join("loyalty-service");
        let worktree = main_repo.join(".claude/worktrees/TAF-3045");
        fs::create_dir_all(main_repo.join(".git/worktrees/TAF-3045")).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}\n",
                main_repo.join(".git/worktrees/TAF-3045").display()
            ),
        )
        .unwrap();

        assert_eq!(
            canonical_project_with_aliases(&worktree, &no_aliases()),
            main_repo
        );
    }

    /// The checkout is gone but the recorded project string survives in the store.
    #[test]
    fn canonical_project_strips_worktree_suffix_when_checkout_is_missing() {
        let p = Path::new("/Users/byron/projects/work/loyalty-service/.claude/worktrees/TAF-3255");
        assert_eq!(
            canonical_project_with_aliases(p, &no_aliases()),
            PathBuf::from("/Users/byron/projects/work/loyalty-service")
        );
    }

    #[test]
    fn canonical_project_strips_nested_paths_below_a_worktree() {
        let p = Path::new(
            "/Users/byron/projects/work/loyalty-service/.claude/worktrees/TAF-3045/.cognito-tmp",
        );
        assert_eq!(
            canonical_project_with_aliases(p, &no_aliases()),
            PathBuf::from("/Users/byron/projects/work/loyalty-service")
        );
    }

    #[test]
    fn canonical_project_leaves_an_ordinary_repo_untouched() {
        let p = Path::new("/Users/byron/projects/work/loyalty-service");
        assert_eq!(canonical_project_with_aliases(p, &no_aliases()), p);
    }

    /// Separate clones are legitimately their own git root, so only the alias
    /// table can fold them onto the canonical checkout.
    #[test]
    fn canonical_project_applies_the_alias_table() {
        let mut aliases = HashMap::new();
        aliases.insert(
            "/Users/byron/.local/var/bugsnag-triage/repo".to_string(),
            "/Users/byron/projects/work/shopify-sanity-connector".to_string(),
        );
        assert_eq!(
            canonical_project_with_aliases(
                Path::new("/Users/byron/.local/var/bugsnag-triage/repo"),
                &aliases
            ),
            PathBuf::from("/Users/byron/projects/work/shopify-sanity-connector")
        );
    }

    /// Worktree collapse runs BEFORE the alias lookup, so an alias keyed on the
    /// main repo still fires for a memory written inside one of its worktrees.
    #[test]
    fn canonical_project_collapses_then_aliases() {
        let mut aliases = HashMap::new();
        aliases.insert("/repos/old-name".to_string(), "/repos/new-name".to_string());
        assert_eq!(
            canonical_project_with_aliases(
                Path::new("/repos/old-name/.claude/worktrees/TICKET-1"),
                &aliases
            ),
            PathBuf::from("/repos/new-name")
        );
    }

    #[test]
    fn resolve_memory_scope_canonicalises_an_explicit_worktree_path() {
        let scope = resolve_memory_scope_with_aliases(
            Some("project"),
            Some("/Users/byron/projects/work/loyalty-service/.claude/worktrees/TAF-3045"),
            None,
            &no_aliases(),
        );
        assert_eq!(
            scope.as_deref(),
            Some("/Users/byron/projects/work/loyalty-service")
        );
    }

    #[test]
    fn resolve_memory_scope_canonicalises_the_detected_project_too() {
        let detected =
            Path::new("/Users/byron/projects/work/shopify-theme/.claude/worktrees/TAF-3079");
        let scope =
            resolve_memory_scope_with_aliases(Some("project"), None, Some(detected), &no_aliases());
        assert_eq!(
            scope.as_deref(),
            Some("/Users/byron/projects/work/shopify-theme")
        );
    }

    #[test]
    fn resolve_memory_scope_still_forces_user_type_global() {
        let scope = resolve_memory_scope_with_aliases(
            Some("user"),
            Some("/Users/byron/projects/work/loyalty-service/.claude/worktrees/TAF-3045"),
            None,
            &no_aliases(),
        );
        assert_eq!(scope, None);
    }
}
