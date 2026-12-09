//! Leaving a workplace: retire the memories that only applied there, without
//! the user reading them one by one.
//!
//! A store built up over years at one employer holds thousands of memories.
//! Two things make the sort cheap for the person doing it:
//!
//! 1. Most of those memories are scoped to a repository. Ticking the
//!    workplace's repositories archives all of them at once, with no model
//!    call.
//! 2. The rest are scoped to no repository, so nothing but their text says
//!    where they belong. Claude sorts those in batches and only the ones it
//!    cannot call are left for the user.
//!
//! Everything a move does is an archive or a scope change it has recorded, so
//! the whole move undoes in one step. See `store::workplace`.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::services::claude_api::ClaudeClient;
use crate::services::organizer;
use crate::store::memories::{self, Memory};
use crate::store::workplace::{self as moves, Action, Counts, Decision, Move};

pub const PROGRESS_EVENT: &str = "workplace:progress";

pub const BATCH_SIZE: usize = 25;
/// Batches sent to Claude at once. A store of thousands is a hundred-odd
/// calls; a few in flight keeps that to minutes without hammering the account.
const CONCURRENCY: usize = 3;
const MAX_CONTENT: usize = 400;
const MAX_REPOS_IN_PROMPT: usize = 60;
const MAX_ERRORS: usize = 5;

const NO_VERDICT: &str = "Claude gave no verdict on this one.";

const SYSTEM: &str = r#"Someone has left a workplace and kept their coding assistant's memory store. Sort each memory by whether it still applies now that they work somewhere else, on different systems.

"workplace": it only made sense there. It describes that employer's systems, services, repositories, infrastructure, environments, deploy or release steps, internal tools and libraries, team conventions and processes, colleagues, tickets, or where work there stood. Followed anywhere else it would be wrong or meaningless.

"portable": still true after the move. Who the person is and how they like to work, their own style and tool preferences, how they want the assistant to behave, technical knowledge and lessons that hold in any codebase, and anything about their own personal projects.

"unsure": it could be either and a wrong call would matter. Typically a rule that may be the person's own preference or may only have been that team's convention. Use it sparingly.

How to decide:
- A lesson learned there is portable only if it would help in another company's codebase. If it explains how that company's system behaves, it is workplace.
- A memory that names the workplace's repositories, services, hosts, teams or ticket keys is workplace, unless it is plainly about the person.
- A memory marked "in a workplace repository" was saved while working there: call it portable only when nothing in it depends on that codebase.
- Judge what the memory says, not its type: a "feedback" memory can be a team convention, a "project" memory can be a general lesson.

Each memory is numbered. Put every number in exactly one list. Give a reason, under 20 words and in plain language, only for "unsure".

Respond with ONLY valid JSON (no prose, no markdown fences):
{"workplace": [1, 4], "portable": [2, 3], "unsure": [{"n": 5, "why": "..."}]}"#;

// ── What is in the store ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectCount {
    /// The project scope as stored on its memories.
    pub project: String,
    pub name: String,
    /// The folder the repository sits in, for grouping.
    pub parent: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preview {
    pub live: usize,
    pub archived: i64,
    /// Live memories scoped to no repository: the ones Claude has to sort.
    pub unscoped: usize,
    pub projects: Vec<ProjectCount>,
    pub batch_size: usize,
}

fn scope_of(m: &Memory) -> Option<&str> {
    m.project.as_deref().map(str::trim).filter(|p| !p.is_empty())
}

fn repo_name(project: &str) -> String {
    Path::new(project)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| project.to_string())
}

fn project_counts(live: &[Memory]) -> Vec<ProjectCount> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for m in live {
        if let Some(project) = scope_of(m) {
            *counts.entry(project).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .map(|(project, count)| ProjectCount {
            project: project.to_string(),
            name: repo_name(project),
            parent: Path::new(project)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            count,
        })
        .collect()
}

/// What a move would have to work with: the repositories that have memories,
/// and how many memories belong to none.
pub fn preview() -> Result<Preview, String> {
    let live = memories::list_live()?;
    Ok(Preview {
        archived: memories::count()? - live.len() as i64,
        unscoped: live.iter().filter(|m| scope_of(m).is_none()).count(),
        projects: project_counts(&live),
        live: live.len(),
        batch_size: BATCH_SIZE,
    })
}

// ── A move's state ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    #[serde(rename = "move")]
    pub mv: Move,
    /// Claude is sorting right now, in this process.
    pub active: bool,
    /// Memories the move still has to decide on.
    pub pending: usize,
    pub counts: Counts,
    pub errors: Vec<String>,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Ask the running sort to stop after the batches already with Claude. What it
/// has decided stays decided; `run` picks up where it left off.
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

struct ActiveGuard;

impl ActiveGuard {
    fn acquire() -> Option<Self> {
        ACTIVE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| ActiveGuard)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::SeqCst);
    }
}

/// Where a memory the move has to decide on sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Scoped to no repository.
    Unscoped,
    /// In one of the workplace's repositories, with general lessons to rescue.
    WorkplaceRepo,
}

#[derive(Debug, Clone)]
struct Candidate {
    memory: Memory,
    place: Place,
}

/// Live memories in the workplace's repositories that the move has not dealt
/// with yet.
fn undecided_in_repos(mv: &Move, live: &[Memory], decided: &HashSet<String>) -> Vec<Memory> {
    live.iter()
        .filter(|m| m.created_at <= mv.created_at && !decided.contains(&m.id))
        .filter(|m| scope_of(m).is_some_and(|p| mv.projects.iter().any(|w| w == p)))
        .cloned()
        .collect()
}

/// What Claude still has to sort. Memories saved after the move began belong
/// to the new workplace and are left alone.
fn pending(mv: &Move) -> Result<Vec<Candidate>, String> {
    let live = memories::list_live()?;
    let decided = moves::decided_ids(&mv.id)?;
    let mut out: Vec<Candidate> = live
        .iter()
        .filter(|m| m.created_at <= mv.created_at && !decided.contains(&m.id))
        .filter(|m| scope_of(m).is_none())
        .map(|m| Candidate { memory: m.clone(), place: Place::Unscoped })
        .collect();
    if mv.rescue {
        out.extend(
            undecided_in_repos(mv, &live, &decided)
                .into_iter()
                .map(|memory| Candidate { memory, place: Place::WorkplaceRepo }),
        );
    }
    Ok(out)
}

pub fn summary(mv: &Move, errors: Vec<String>) -> Result<Summary, String> {
    let pending = if mv.status == moves::RUNNING { pending(mv)?.len() } else { 0 };
    Ok(Summary {
        mv: mv.clone(),
        active: is_active(),
        pending,
        counts: moves::counts(&mv.id)?,
        errors,
    })
}

/// The most recent move, if there has been one.
pub fn latest() -> Result<Option<Summary>, String> {
    match moves::latest()? {
        Some(mv) => Ok(Some(summary(&mv, Vec::new())?)),
        None => Ok(None),
    }
}

fn get_move(move_id: &str) -> Result<Move, String> {
    moves::get(move_id)?.ok_or_else(|| format!("workplace move not found: {}", move_id))
}

// ── Starting, undoing, settling ──────────────────────────────────────────────

/// Archive what the repository alone decides: every memory in the workplace's
/// repositories, unless general lessons are to be rescued from them first.
fn archive_repos(mv: &Move) -> Result<(), String> {
    if mv.rescue {
        return Ok(());
    }
    let live = memories::list_live()?;
    let decided = moves::decided_ids(&mv.id)?;
    let decisions: Vec<Decision> = undecided_in_repos(mv, &live, &decided)
        .into_iter()
        .map(|m| Decision {
            memory_id: m.id,
            verdict: moves::WORKPLACE,
            reason: String::new(),
            origin: moves::ORIGIN_REPO,
            action: Action::Archive,
        })
        .collect();
    moves::apply(&mv.id, &decisions)
}

/// Begin a move. The workplace's repositories are archived before this
/// returns; sorting the rest is `run`.
pub fn start(label: &str, description: &str, projects: &[String], rescue: bool) -> Result<Summary, String> {
    let label = label.trim();
    if label.is_empty() {
        return Err("Give the workplace a name.".to_string());
    }
    if let Some(prev) = moves::latest()? {
        if prev.status == moves::RUNNING {
            return Err(format!(
                "The move away from {} is not finished. Finish or undo it first.",
                prev.label
            ));
        }
    }

    let live = memories::list_live()?;
    let known: HashSet<&str> = live.iter().filter_map(scope_of).collect();
    let mut seen = HashSet::new();
    let projects: Vec<String> = projects
        .iter()
        .map(|p| p.trim())
        .filter(|p| known.contains(p) && seen.insert(*p))
        .map(str::to_string)
        .collect();
    if projects.is_empty() && !live.iter().any(|m| scope_of(m).is_none()) {
        return Err("There is nothing to sort: pick at least one repository.".to_string());
    }

    let mv = moves::create(label, description.trim(), &projects, rescue)?;
    archive_repos(&mv)?;
    summary(&mv, Vec::new())
}

/// Put back everything the move did.
pub fn undo(move_id: &str) -> Result<usize, String> {
    if is_active() {
        return Err("Stop the sort before undoing it.".to_string());
    }
    get_move(move_id)?;
    moves::undo(move_id)
}

/// The user's call on memories Claude was unsure about.
pub fn settle(move_id: &str, memory_ids: &[String], archive: bool) -> Result<Summary, String> {
    let mv = get_move(move_id)?;
    let mut decisions = Vec::new();
    for id in memory_ids {
        if !moves::is_unsure(move_id, id)? {
            continue;
        }
        decisions.push(Decision {
            memory_id: id.clone(),
            verdict: if archive { moves::WORKPLACE } else { moves::PORTABLE },
            reason: String::new(),
            origin: moves::ORIGIN_USER,
            action: if archive { Action::Archive } else { Action::Keep },
        });
    }
    moves::apply(move_id, &decisions)?;
    summary(&mv, Vec::new())
}

// ── Sorting with Claude ──────────────────────────────────────────────────────

/// What Claude is told about the workplace, the same for every batch.
#[derive(Debug, Clone, Default)]
struct Context {
    label: String,
    description: String,
    /// Names of the workplace's repositories.
    left: Vec<String>,
    /// Names of repositories that are not part of it.
    staying: Vec<String>,
}

fn context(mv: &Move) -> Result<Context, String> {
    let names = |projects: Vec<&str>| -> Vec<String> {
        let mut seen = HashSet::new();
        projects
            .into_iter()
            .map(repo_name)
            .filter(|n| seen.insert(n.clone()))
            .take(MAX_REPOS_IN_PROMPT)
            .collect()
    };
    let live = memories::list_live()?;
    let staying: Vec<&str> = live
        .iter()
        .filter_map(scope_of)
        .filter(|p| !mv.projects.iter().any(|w| w == p))
        .collect();
    Ok(Context {
        label: mv.label.clone(),
        description: mv.description.clone(),
        left: names(mv.projects.iter().map(String::as_str).collect()),
        staying: names(staying),
    })
}

fn build_prompt(ctx: &Context, batch: &[Candidate]) -> String {
    let mut prompt = format!("The workplace they left: {}\n", ctx.label);
    if !ctx.description.is_empty() {
        prompt.push_str(&format!("What it was: {}\n", ctx.description));
    }
    if !ctx.left.is_empty() {
        prompt.push_str(&format!("Its repositories: {}\n", ctx.left.join(", ")));
    }
    if !ctx.staying.is_empty() {
        prompt.push_str(&format!("Repositories that are NOT part of it: {}\n", ctx.staying.join(", ")));
    }
    prompt.push_str("\nMemories:\n\n");

    for (i, c) in batch.iter().enumerate() {
        let m = &c.memory;
        let place = match (c.place, scope_of(m)) {
            (Place::WorkplaceRepo, Some(p)) => format!("in a workplace repository ({})", repo_name(p)),
            _ => "saved for every project".to_string(),
        };
        prompt.push_str(&format!(
            "[{}] type: {} · {}\ntitle: {}\n",
            i + 1,
            m.memory_type.as_deref().unwrap_or("unknown"),
            place,
            m.title
        ));
        if !m.description.is_empty() {
            prompt.push_str(&format!("description: {}\n", m.description));
        }
        let preview: String = m.content.chars().take(MAX_CONTENT).collect();
        prompt.push_str(&format!("content: {}\n\n", preview));
    }
    prompt
}

#[derive(Deserialize)]
struct SortResponse {
    #[serde(default)]
    workplace: Vec<Entry>,
    #[serde(default)]
    portable: Vec<Entry>,
    #[serde(default)]
    unsure: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Entry {
    Number(usize),
    Explained {
        n: usize,
        #[serde(default)]
        why: String,
    },
    /// Anything else Claude put in a list; it places no memory.
    Other(serde::de::IgnoredAny),
}

#[derive(Debug, Clone, PartialEq)]
struct Verdict {
    verdict: &'static str,
    reason: String,
}

/// Claude's verdict for each memory of a batch, by position. `None` where it
/// gave none. A number it put in two lists is one it could not place: unsure.
fn parse_verdicts(text: &str, len: usize) -> Result<Vec<Option<Verdict>>, String> {
    let trimmed = text.trim();
    let json = match (trimmed.find('{'), trimmed.rfind('}')) {
        (Some(start), Some(end)) if end > start => &trimmed[start..=end],
        _ => trimmed,
    };
    let parsed: SortResponse = serde_json::from_str(json).map_err(|e| {
        let shown: String = json.chars().take(200).collect();
        format!("parse sort response: {} (raw: {})", e, shown)
    })?;

    let mut out: Vec<Option<Verdict>> = vec![None; len];
    let lists = [
        (moves::WORKPLACE, parsed.workplace),
        (moves::PORTABLE, parsed.portable),
        (moves::UNSURE, parsed.unsure),
    ];
    for (verdict, entries) in lists {
        for entry in entries {
            let (n, reason) = match entry {
                Entry::Number(n) => (n, String::new()),
                Entry::Explained { n, why } => (n, why.trim().to_string()),
                Entry::Other(_) => continue,
            };
            let Some(slot) = n.checked_sub(1).and_then(|i| out.get_mut(i)) else {
                continue;
            };
            *slot = Some(match slot.take() {
                Some(earlier) if earlier.verdict != verdict => Verdict {
                    verdict: moves::UNSURE,
                    reason: if verdict == moves::UNSURE { reason } else { earlier.reason },
                },
                _ => Verdict { verdict, reason },
            });
        }
    }
    Ok(out)
}

/// What a verdict means for a memory, given where the memory sits. `None`
/// leaves it for another try.
fn decide(c: &Candidate, verdict: Option<Verdict>, last_try: bool) -> Option<Decision> {
    let (verdict, reason, action) = match (c.place, verdict) {
        (_, None) if !last_try => return None,
        (Place::Unscoped, None) => (moves::UNSURE, NO_VERDICT.to_string(), Action::Keep),
        (Place::Unscoped, Some(v)) if v.verdict == moves::WORKPLACE => (moves::WORKPLACE, v.reason, Action::Archive),
        (Place::Unscoped, Some(v)) => (v.verdict, v.reason, Action::Keep),
        // In the workplace's own repository only a clear general lesson stays.
        (Place::WorkplaceRepo, Some(v)) if v.verdict == moves::PORTABLE => {
            (moves::PORTABLE, v.reason, Action::KeepEverywhere)
        }
        (Place::WorkplaceRepo, Some(v)) => (moves::WORKPLACE, v.reason, Action::Archive),
        (Place::WorkplaceRepo, None) => (moves::WORKPLACE, String::new(), Action::Archive),
    };
    Some(Decision {
        memory_id: c.memory.id.clone(),
        verdict,
        reason,
        origin: moves::ORIGIN_CLAUDE,
        action,
    })
}

fn apply_verdicts(
    mv: &Move,
    batch: &[Candidate],
    verdicts: Vec<Option<Verdict>>,
    last_try: bool,
) -> Result<(), String> {
    let decisions: Vec<Decision> = batch
        .iter()
        .zip(verdicts)
        .filter_map(|(c, v)| decide(c, v, last_try))
        .collect();
    moves::apply(&mv.id, &decisions)
}

fn note_error(errors: &mut Vec<String>, error: String) {
    if errors.len() < MAX_ERRORS && !errors.contains(&error) {
        errors.push(error);
    }
}

fn emit(handle: Option<&AppHandle>, mv: &Move, pending: usize, errors: &[String]) {
    let Some(h) = handle else { return };
    if let Ok(counts) = moves::counts(&mv.id) {
        let _ = h.emit(
            PROGRESS_EVENT,
            Summary { mv: mv.clone(), active: true, pending, counts, errors: errors.to_vec() },
        );
    }
}

/// One pass over what is pending. Stops early if asked to, or if a whole wave
/// of calls fails: that is the CLI being unusable, not a bad batch, and there
/// may be a hundred more waves behind it.
async fn sort_pass(
    handle: Option<&AppHandle>,
    client: &Arc<ClaudeClient>,
    ctx: &Context,
    mv: &Move,
    todo: &[Candidate],
    last_try: bool,
    errors: &mut Vec<String>,
) -> Result<(), String> {
    let batches: Vec<&[Candidate]> = todo.chunks(BATCH_SIZE).collect();
    let mut left = todo.len();

    for wave in batches.chunks(CONCURRENCY) {
        if STOP.load(Ordering::SeqCst) {
            return Ok(());
        }

        let calls: Vec<_> = wave
            .iter()
            .map(|batch| {
                let client = Arc::clone(client);
                let prompt = build_prompt(ctx, batch);
                tauri::async_runtime::spawn(async move { client.analyze(SYSTEM, &prompt).await })
            })
            .collect();

        let mut failed = 0;
        let mut last_error = String::new();
        for (batch, call) in wave.iter().zip(calls) {
            let verdicts = match call.await {
                Ok(Ok(response)) => parse_verdicts(&response.text, batch.len()),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(format!("sort task failed: {}", e)),
            };
            match verdicts {
                Ok(verdicts) => apply_verdicts(mv, batch, verdicts, last_try)?,
                Err(e) => {
                    failed += 1;
                    last_error = e.clone();
                    note_error(errors, e);
                }
            }
            left = left.saturating_sub(batch.len());
        }

        emit(handle, mv, left, errors);
        if failed == wave.len() {
            return Err(last_error);
        }
    }
    Ok(())
}

/// Sort what the move has not decided yet. Safe to call again after a stop, a
/// failure or a restart of the app: it only ever works on what is left.
pub async fn run(handle: Option<AppHandle>, move_id: &str) -> Result<Summary, String> {
    let mv = get_move(move_id)?;
    if mv.status != moves::RUNNING {
        return summary(&mv, Vec::new());
    }
    let guard = ActiveGuard::acquire().ok_or("This move is already being sorted.")?;
    if organizer::is_running() {
        return Err("An organize pass is running. Try again when it has finished.".to_string());
    }
    STOP.store(false, Ordering::SeqCst);

    let h = handle.as_ref();
    archive_repos(&mv)?;

    let mut errors = Vec::new();
    let mut todo = pending(&mv)?;
    emit(h, &mv, todo.len(), &errors);

    if !todo.is_empty() {
        let client = Arc::new(ClaudeClient::new(None).await);
        client.ensure_logged_in()?;
        let ctx = context(&mv)?;

        // A second pass picks up what Claude skipped or what failed in
        // transit; whatever it still skips then is the user's to decide.
        for last_try in [false, true] {
            sort_pass(h, &client, &ctx, &mv, &todo, last_try, &mut errors).await?;
            todo = pending(&mv)?;
            if todo.is_empty() || STOP.load(Ordering::SeqCst) {
                break;
            }
        }
    }

    if todo.is_empty() {
        moves::set_status(&mv.id, moves::DONE)?;
    }
    drop(guard);
    summary(&get_move(move_id)?, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(title: &str, content: &str, memory_type: &str, project: Option<&str>) -> Memory {
        memories::insert(memories::NewMemory {
            title: title.to_string(),
            description: String::new(),
            content: content.to_string(),
            memory_type: Some(memory_type.to_string()),
            topic: None,
            source: None,
            project: project.map(str::to_string),
        })
        .unwrap()
    }

    fn reload(m: &Memory) -> Memory {
        memories::get(&m.id).unwrap().unwrap()
    }

    fn is_live(m: &Memory) -> bool {
        reload(m).archived_at.is_none()
    }

    fn verdict(verdict: &'static str, reason: &str) -> Option<Verdict> {
        Some(Verdict { verdict, reason: reason.to_string() })
    }

    fn unscoped(m: &Memory) -> Candidate {
        Candidate { memory: m.clone(), place: Place::Unscoped }
    }

    /// A move that owns only the given repositories, so other tests' memories
    /// in the shared test store are never swept up.
    fn begin(label: &str, projects: &[&str], rescue: bool) -> Move {
        let projects: Vec<String> = projects.iter().map(|p| p.to_string()).collect();
        let mv = moves::create(label, "", &projects, rescue).unwrap();
        archive_repos(&mv).unwrap();
        mv
    }

    #[test]
    fn parses_numbers_reasons_and_leaves_gaps() {
        let text = r#"Here you go:
```json
{"workplace": [1, 4], "portable": [2], "unsure": [{"n": 5, "why": "could be the team's rule"}, 9]}
```"#;
        let got = parse_verdicts(text, 5).unwrap();
        assert_eq!(got[0], verdict(moves::WORKPLACE, ""));
        assert_eq!(got[1], verdict(moves::PORTABLE, ""));
        assert_eq!(got[2], None);
        assert_eq!(got[3], verdict(moves::WORKPLACE, ""));
        assert_eq!(got[4], verdict(moves::UNSURE, "could be the team's rule"));
    }

    #[test]
    fn a_number_in_two_lists_is_unsure() {
        let got = parse_verdicts(r#"{"workplace": [1], "portable": [1, 2]}"#, 2).unwrap();
        assert_eq!(got[0], verdict(moves::UNSURE, ""));
        assert_eq!(got[1], verdict(moves::PORTABLE, ""));
    }

    #[test]
    fn prose_instead_of_json_is_an_error() {
        assert!(parse_verdicts("I cannot help with that.", 3).is_err());
    }

    #[test]
    fn prompt_numbers_memories_and_names_the_workplace() {
        let ctx = Context {
            label: "Numbat Logistics".to_string(),
            description: "freight routing".to_string(),
            left: vec!["numbat-api".to_string()],
            staying: vec!["dotfiles".to_string()],
        };
        let in_repo = Memory { project: Some("/work/numbat-api".to_string()), ..blank("Numbat queue retries") };
        let batch = vec![
            unscoped(&blank("Prefers short answers")),
            Candidate { memory: in_repo, place: Place::WorkplaceRepo },
        ];
        let prompt = build_prompt(&ctx, &batch);

        assert!(prompt.contains("The workplace they left: Numbat Logistics"));
        assert!(prompt.contains("What it was: freight routing"));
        assert!(prompt.contains("Its repositories: numbat-api"));
        assert!(prompt.contains("NOT part of it: dotfiles"));
        assert!(prompt.contains("[1] type: feedback · saved for every project\ntitle: Prefers short answers"));
        assert!(prompt.contains("[2] type: feedback · in a workplace repository (numbat-api)"));
    }

    fn blank(title: &str) -> Memory {
        Memory {
            id: title.to_string(),
            title: title.to_string(),
            description: String::new(),
            content: String::new(),
            memory_type: Some("feedback".to_string()),
            topic: None,
            source: None,
            project: None,
            created_at: 0,
            updated_at: 0,
            access_count: 0,
            archived_at: None,
            expires_at: None,
        }
    }

    #[test]
    fn preview_counts_memories_per_repository() {
        let _store = crate::store::test_store();
        add("Wallaroo deploy steps", "Wallaroo deploys go through the blue pipeline", "project", Some("/work/wallaroo/api"));
        add("Wallaroo api ports", "Wallaroo api listens on 7001 behind the mesh", "project", Some("/work/wallaroo/api"));
        add("Wallaroo web theme", "Wallaroo web uses the slate theme tokens", "project", Some("/work/wallaroo/web"));

        let preview = preview().unwrap();
        let api = preview.projects.iter().find(|p| p.project == "/work/wallaroo/api").unwrap();
        assert_eq!((api.name.as_str(), api.parent.as_str(), api.count), ("api", "/work/wallaroo", 2));
        let web = preview.projects.iter().find(|p| p.project == "/work/wallaroo/web").unwrap();
        assert_eq!(web.count, 1);
    }

    #[test]
    fn ticked_repositories_are_archived_at_once_and_undo_restores_them() {
        let _store = crate::store::test_store();
        let theirs = add("Quoll billing cron", "Quoll billing cron runs at four on the batch host", "project", Some("/work/quoll/billing"));
        let also_theirs = add("Quoll billing flags", "Quoll billing reads flags from the ops table", "reference", Some("/work/quoll/billing"));
        let mine = add("Quoll-free side project", "My garden tracker stores readings in sqlite", "project", Some("/home/me/garden"));

        let mv = begin("Quoll Corp", &["/work/quoll/billing"], false);

        assert!(!is_live(&theirs));
        assert!(!is_live(&also_theirs));
        assert!(is_live(&mine));
        let counts = moves::counts(&mv.id).unwrap();
        assert_eq!((counts.archived, counts.unsure), (2, 0));

        let page = moves::archived("cron", Some(&mv.id), 10, 0).unwrap();
        assert_eq!(page.memories.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec![theirs.id.as_str()]);
        assert_eq!(moves::archived("", Some(&mv.id), 10, 0).unwrap().total, 2);

        assert_eq!(undo(&mv.id).unwrap(), 2);
        assert!(is_live(&theirs));
        assert!(is_live(&also_theirs));
        assert_eq!(moves::get(&mv.id).unwrap().unwrap().status, moves::UNDONE);
    }

    #[test]
    fn verdicts_archive_keep_or_wait_for_the_user() {
        let _store = crate::store::test_store();
        let team_rule = add("Bilby deploys need a ticket", "Every bilby deploy needs a CHG ticket linked", "feedback", None);
        let own_rule = add("Bilby-era habit: small commits", "The user wants small commits with plain messages", "feedback", None);
        let either = add("Bilby tabs or spaces", "Always indent with tabs in shell scripts", "feedback", None);
        let skipped = add("Bilby skipped memory", "Bilby dashboards live under the ops folder", "reference", None);
        let mv = begin("Bilby Ltd", &[], false);

        let batch = vec![unscoped(&team_rule), unscoped(&own_rule), unscoped(&either), unscoped(&skipped)];
        let verdicts = vec![
            verdict(moves::WORKPLACE, ""),
            verdict(moves::PORTABLE, ""),
            verdict(moves::UNSURE, "may be the team's convention"),
            None,
        ];
        apply_verdicts(&mv, &batch, verdicts, false).unwrap();

        assert!(!is_live(&team_rule));
        assert!(is_live(&own_rule));
        assert!(is_live(&either));
        // No verdict on the first try: still pending, not yet the user's problem.
        let waiting: Vec<String> = pending(&mv).unwrap().into_iter().map(|c| c.memory.id).collect();
        assert!(waiting.contains(&skipped.id));
        assert!(!waiting.contains(&either.id));

        apply_verdicts(&mv, &[unscoped(&skipped)], vec![None], true).unwrap();
        let unsure = moves::unsure_items(&mv.id).unwrap();
        let reasons: Vec<(&str, &str)> = unsure.iter().map(|u| (u.memory.id.as_str(), u.reason.as_str())).collect();
        assert!(reasons.contains(&(either.id.as_str(), "may be the team's convention")));
        assert!(reasons.contains(&(skipped.id.as_str(), NO_VERDICT)));

        settle(&mv.id, &[either.id.clone()], true).unwrap();
        settle(&mv.id, &[skipped.id.clone(), own_rule.id.clone()], false).unwrap();
        assert!(!is_live(&either));
        assert!(is_live(&skipped));
        let counts = moves::counts(&mv.id).unwrap();
        assert_eq!((counts.archived, counts.kept, counts.unsure), (2, 2, 0));

        undo(&mv.id).unwrap();
        assert!(is_live(&team_rule));
        assert!(is_live(&either));
    }

    #[test]
    fn rescued_lesson_leaves_its_repository_and_undo_puts_it_back() {
        let _store = crate::store::test_store();
        let repo = "/work/dunnart/ledger";
        let lesson = add("Dunnart lesson: WAL checkpoints", "SQLite WAL files grow until a checkpoint runs", "project", Some(repo));
        let local = add("Dunnart ledger schema", "Dunnart ledger keeps postings in the entries table", "project", Some(repo));
        let vague = add("Dunnart ledger maybe", "Dunnart ledger reviewers like one change per pull request", "feedback", Some(repo));
        let mv = begin("Dunnart Bank", &[repo], true);

        // With rescue on, nothing in the repository is archived until Claude has looked.
        assert!(is_live(&lesson) && is_live(&local));

        let batch: Vec<Candidate> = pending(&mv)
            .unwrap()
            .into_iter()
            .filter(|c| [&lesson.id, &local.id, &vague.id].contains(&&c.memory.id))
            .collect();
        assert!(batch.iter().all(|c| c.place == Place::WorkplaceRepo));
        let verdicts = batch
            .iter()
            .map(|c| {
                if c.memory.id == lesson.id {
                    verdict(moves::PORTABLE, "")
                } else if c.memory.id == local.id {
                    verdict(moves::WORKPLACE, "")
                } else {
                    verdict(moves::UNSURE, "hard to say")
                }
            })
            .collect();
        apply_verdicts(&mv, &batch, verdicts, false).unwrap();

        assert!(is_live(&lesson));
        assert_eq!(reload(&lesson).project, None);
        assert!(!is_live(&local));
        // Unsure inside the workplace's own repository goes with the repository.
        assert!(!is_live(&vague));
        assert_eq!(moves::counts(&mv.id).unwrap().rescued, 1);

        undo(&mv.id).unwrap();
        assert_eq!(reload(&lesson).project.as_deref(), Some(repo));
        assert!(is_live(&local) && is_live(&vague));
    }

    #[test]
    fn memories_saved_after_the_move_began_are_left_alone() {
        let _store = crate::store::test_store();
        let mv = begin("Potoroo Press", &["/work/potoroo/site"], false);
        let later = add("New job build command", "The new job builds with just build", "project", None);
        let later_in_repo = add("Potoroo site revisited", "Potoroo site notes written after leaving", "project", Some("/work/potoroo/site"));
        crate::store::with_conn(|c| {
            c.execute(
                "UPDATE memories SET created_at = ?1 WHERE id IN (?2, ?3)",
                rusqlite::params![mv.created_at + 60, later.id, later_in_repo.id],
            )
            .map_err(|e| e.to_string())
        })
        .unwrap();

        archive_repos(&mv).unwrap();
        assert!(is_live(&later_in_repo));
        assert!(!pending(&mv).unwrap().iter().any(|c| c.memory.id == later.id));
        undo(&mv.id).unwrap();
    }

    #[test]
    fn a_memory_restored_by_hand_stays_restored_through_undo_and_counts() {
        let _store = crate::store::test_store();
        let repo = "/work/bandicoot/infra";
        let wanted = add("Bandicoot terraform trick", "Bandicoot infra pins providers per module", "project", Some(repo));
        let other = add("Bandicoot vpn hosts", "Bandicoot vpn concentrators sit in two regions", "reference", Some(repo));
        let mv = begin("Bandicoot Inc", &[repo], false);

        memories::unarchive(&wanted.id).unwrap();
        moves::forget_archived(&wanted.id).unwrap();
        assert_eq!(moves::counts(&mv.id).unwrap().archived, 1);

        assert_eq!(undo(&mv.id).unwrap(), 1);
        assert!(is_live(&wanted) && is_live(&other));
    }

    #[test]
    fn a_second_move_cannot_start_while_one_is_unfinished() {
        let _store = crate::store::test_store();
        add("Antechinus runbook", "Antechinus runbooks live in the ops wiki", "reference", Some("/work/antechinus/ops"));
        let first = start("Antechinus", "", &["/work/antechinus/ops".to_string()], false).unwrap();
        assert_eq!(first.mv.status, moves::RUNNING);
        assert_eq!(first.counts.archived, 1);

        let err = start("Somewhere else", "", &[], false).unwrap_err();
        assert!(err.contains("Antechinus"));
        assert!(start("  ", "", &[], false).unwrap_err().contains("name"));

        undo(&first.mv.id).unwrap();
    }

    /// The whole sort against the real `claude` CLI, on a small made-up store.
    /// Needs a signed-in CLI and makes a few model calls:
    ///   cargo test --lib services::workplace::tests::real_cli -- --ignored --nocapture
    ///
    /// Not built on Windows: `run` links the Tauri window code into the test
    /// binary, which has no application manifest there, so the binary fails to
    /// start (0xc0000139) and no test runs at all.
    #[cfg(not(windows))]
    #[test]
    #[ignore = "calls the real claude CLI"]
    fn real_cli_sorts_a_small_store() {
        let _store = crate::store::test_store();
        let repo = "/work/numbat/routing-api";
        let side = "/home/me/garden-tracker";

        let workplace: Vec<Memory> = [
            ("Deploys go through the platform pipeline", "Numbat services deploy through the blue-green pipeline on the platform cluster; never kubectl apply by hand", "feedback"),
            ("Staging database host", "The routing staging Postgres is at pg-staging.numbat.internal on port 6432 behind pgbouncer", "reference"),
            ("Ticket prefix for freight work", "Freight routing tickets use the FRT- prefix and must be linked in every pull request description", "feedback"),
            ("On-call handover doc", "The on-call handover notes for the dispatch team live in the Numbat wiki under Ops/Handover", "reference"),
            ("Carrier rate cache invalidation", "The carrier rate cache in routing-api is invalidated by the nightly rates-sync job, not on write", "project"),
            ("Use the internal http client", "Always use numbat-httpkit instead of raw fetch so requests carry the tenant header", "feedback"),
            ("Feature flags service", "Flags are read from the flagship service; new flags need an entry in flags.yaml in the config repo", "project"),
            ("Release freeze calendar", "Numbat freezes production releases in the last week of each quarter for the finance close", "project"),
        ]
        .into_iter()
        .map(|(t, c, k)| add(t, c, k, None))
        .collect();

        let portable: Vec<Memory> = [
            ("Prefers short answers", "The user wants terse answers without a recap of what was just done", "user"),
            ("No emojis in commit messages", "Never put emojis in commit messages or code comments; the user finds them noisy", "feedback"),
            ("Explain before large refactors", "Before a refactor touching more than a few files, outline the plan and wait for a go-ahead", "feedback"),
            ("SQLite WAL needs checkpoints", "A SQLite WAL file grows without bound until a checkpoint runs; long-lived readers block it", "project"),
            ("User's editor setup", "The user works in Neovim with a tmux split and runs tests from the terminal", "user"),
            ("Rust error style the user likes", "The user prefers returning Result with context strings over panicking, in any Rust code", "feedback"),
            ("Timezone bugs lesson", "Store timestamps in UTC and convert at the edge; local-time storage caused repeated bugs", "project"),
        ]
        .into_iter()
        .map(|(t, c, k)| add(t, c, k, None))
        .collect();

        let either = [
            ("Squash merge pull requests", "Always squash-merge pull requests so main keeps one commit per change", "feedback"),
            ("Run the linter before pushing", "Run make lint before every push; CI rejects unformatted code", "feedback"),
        ]
        .map(|(t, c, k)| add(t, c, k, None));

        let repo_local = add("Routing graph is rebuilt hourly", "routing-api rebuilds the depot graph every hour from the depots table", "project", Some(repo));
        let repo_lesson = add("Retry with jitter", "Retries without jitter synchronise clients and cause thundering herds; always add jitter to backoff", "project", Some(repo));
        let own = add("Garden tracker sensor format", "The garden tracker stores soil readings as one row per sensor per hour", "project", Some(side));

        let mv = moves::create("Numbat Logistics", "freight routing and dispatch software", &[repo.to_string()], true).unwrap();
        let done = tauri::async_runtime::block_on(run(None, &mv.id)).unwrap();

        let name = |m: &Memory| format!("{} [{}]", m.title, if is_live(m) { "live" } else { "archived" });
        println!("counts: {:?}, errors: {:?}", done.counts, done.errors);
        for m in workplace.iter().chain(&portable).chain(&either).chain([&repo_local, &repo_lesson, &own]) {
            println!("  {}", name(m));
        }
        for u in moves::unsure_items(&mv.id).unwrap() {
            println!("  unsure: {} — {}", u.memory.title, u.reason);
        }

        assert_eq!(done.mv.status, moves::DONE);
        assert_eq!(done.pending, 0);
        assert!(done.errors.is_empty());
        let unsure: Vec<String> = moves::unsure_items(&mv.id).unwrap().into_iter().map(|u| u.memory.id).collect();
        for m in &workplace {
            assert!(!is_live(m) || unsure.contains(&m.id), "should not be kept outright: {}", m.title);
        }
        for m in &portable {
            assert!(is_live(m), "should be kept: {}", m.title);
        }
        assert!(!is_live(&repo_local));
        assert!(is_live(&own));
        assert_eq!(reload(&own).project.as_deref(), Some(side));
    }
}
