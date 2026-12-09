//! Claude Code UserPromptSubmit hook handler.
//!
//! Invoked by Claude Code on every user message (before Claude processes it).
//! Reads a JSON event from stdin, queries the memory store with the prompt text,
//! and writes relevant memories to stdout as additional context.
//!
//! This gives deterministic memory retrieval — Claude sees relevant memories in
//! every turn without having to choose to call the memory_search tool.
//!
//! Exit 0 = allow the prompt to proceed (always, even on error — we never block).
//! Stdout text is injected into Claude's context for this turn.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::services::{dedup, perf, project, ranking};
use crate::store::{self, edges, encountered, memories, repo_edges, snapshots};

const MAX_RESULTS: u32 = 5;
const MAX_SNIPPET_CHARS: usize = 300;
const MIN_PROMPT_LEN: usize = 4;
const MAX_TITLE_LEN: usize = 80;

#[derive(serde::Deserialize)]
struct HookEvent {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    transcript_path: String,
    #[serde(default)]
    hook_event_name: String,
}

/// Resolve the active project for this hook invocation.
/// Priority: transcript inference > cwd git root > None.
fn detect_active_project(event: &HookEvent) -> Option<PathBuf> {
    if !event.transcript_path.is_empty() {
        if let Some(p) = project::infer_project_from_transcript(Path::new(&event.transcript_path)) {
            return Some(p);
        }
    }
    if !event.cwd.is_empty() {
        if let Some(p) = project::resolve_project(Path::new(&event.cwd)) {
            return Some(p);
        }
    }
    None
}

pub fn run() -> Result<(), String> {
    let mut timer = perf::Timer::start();

    // Read JSON event from stdin
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| format!("read stdin: {}", e))?;

    // Windows PowerShell puts a UTF-8 byte-order mark in front of text it
    // pipes to a program; serde_json rejects it.
    let input = input.trim_start_matches('\u{feff}');

    if input.trim().is_empty() {
        return Ok(());
    }

    let event: HookEvent = serde_json::from_str(input)
        .map_err(|e| format!("parse hook event: {}", e))?;

    if event.hook_event_name == "SessionStart" {
        return run_session_start(timer);
    }

    // Don't bother with very short prompts ("ok", "yes", etc.)
    if event.prompt.trim().len() < MIN_PROMPT_LEN {
        return Ok(());
    }

    timer.mark("read_input");

    // Hook runs as a fresh process per prompt — use a single raw connection
    // rather than spinning up a pool with a WAL checkpoint on every invoke.
    let conn = store::open_hook_connection().map_err(|e| format!("store init: {}", e))?;
    timer.mark("open_db");

    let _ = memories::archive_expired_with_conn(&conn, chrono::Utc::now().timestamp());
    timer.mark("archive_expired");

    // Detect active project once per invocation — reused for retrieval and save.
    let active_project = detect_active_project(&event);
    timer.mark("detect_project");

    // Publish the pointer so the MCP server (which doesn't see transcript_path)
    // can scope memory_add / memory_search to the same project the hook sees.
    project::write_active_project(&event.session_id, active_project.as_deref());
    timer.mark("write_active_project");

    let mut out = String::new();

    // Correction nudge goes first so it's the first thing Claude reads.
    // Fires independently of retrieval — even on empty memory context, a
    // correction should still prompt an immediate memory_add.
    if detect_correction_signal(&event.prompt) {
        out.push_str(CORRECTION_NUDGE);
        out.push('\n');
    }

    // Check for explicit "remember this" directive. If found, save it directly
    // as a deterministic manual memory.
    if let Some(text_to_save) = extract_remember_directive(&event.prompt) {
        match save_user_memory(&conn, text_to_save, active_project.as_deref()) {
            Ok(outcome) => out.push_str(&render_remember(&outcome)),
            Err(e) => {
                eprintln!("[hook] remember save failed: {}", e);
                // Fall through to normal retrieval anyway
            }
        }
    }

    timer.mark("remember");

    // Hybrid retrieval: FTS5 + graph expansion + re-ranking + project affinity
    let final_hits = hybrid_search(&conn, &event.prompt, active_project.as_deref())?;
    timer.mark("search");

    if !final_hits.is_empty() {
        out.push_str("<memory-context>\n");
        out.push_str("Relevant memories from your persistent memory store (retrieved automatically):\n\n");
        out.push_str(ranking::PRECEDENCE_NOTE);
        out.push_str("\n\n");

        let contradiction_map = contradictions_for(&conn, &final_hits);

        for (i, hit) in final_hits.iter().enumerate() {
            let topic = hit.topic.as_deref().unwrap_or("untopiced");
            let tag = ranking::context_tag(hit.memory_type.as_deref(), hit.project.as_deref());
            out.push_str(&format!("{}. **{}** _{}_ [{}]", i + 1, hit.title, topic, tag));
            if !hit.description.is_empty() {
                out.push_str(&format!(" — {}", hit.description));
            }
            out.push('\n');

            let snippet = clean_snippet(&hit.snippet);
            let body = ranking::inject_body(
                hit.memory_type.as_deref(),
                &hit.content,
                &truncate_chars(&snippet, MAX_SNIPPET_CHARS),
            );
            if !body.is_empty() {
                out.push_str(&format!("   {}\n", body));
            }
            if let Some(warning) = ranking::contradiction_line(
                contradiction_map.get(&hit.id).map(|v| v.as_slice()).unwrap_or(&[]),
            ) {
                out.push_str(&warning);
                out.push('\n');
            }
            out.push('\n');
        }

        out.push_str("</memory-context>\n");
        timer.mark("format");

        // Inject cross-repo context when the current project has known dependencies.
        if let Some(ref project_path) = active_project {
            let repo_str = project_path.to_string_lossy();
            if let Ok(dep_edges) = repo_edges::dependencies_of(&repo_str) {
                if !dep_edges.is_empty() {
                    out.push_str("<repo-relationship-context>\n");
                    out.push_str(&format!(
                        "This repo ({}) has recorded dependencies on:\n",
                        project_path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| repo_str.to_string()),
                    ));
                    for edge in &dep_edges {
                        out.push_str(&format!(
                            "  --[{}]--> {} ({})\n",
                            edge.relationship_type,
                            std::path::Path::new(&edge.target_repo)
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| edge.target_repo.clone()),
                            edge.evidence,
                        ));
                    }
                    out.push_str("Use repo_graph to see the full picture. Use repo_link to record new dependencies you discover.\n");
                    out.push_str("</repo-relationship-context>\n");
                }
            }
        }

        timer.mark("repo_context");

        // First-encounter: fire once per repo, nudges Claude to map dependencies
        // before answering. Runs the static scanner to surface heuristic hints,
        // then asks Claude to verify and extend with what the scanner can't see.
        if let Some(ref project_path) = active_project {
            if encountered::is_first_encounter(project_path) {
                encountered::mark_encountered(project_path);

                let repo_name = project_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| project_path.to_string_lossy().to_string());

                let scan_hints: Vec<repo_edges::ScanProposal> = project_path
                    .parent()
                    .and_then(|p| repo_edges::scan_directory(&p.to_string_lossy()).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p.source_repo == repo_name || p.target_repo == repo_name)
                    .collect();

                out.push_str(&build_first_encounter_nudge(&repo_name, &scan_hints));
                out.push('\n');
            }
        }

        timer.mark("first_encounter");

        // Usage + co-access only for memories Claude actually saw.
        let ids: Vec<&str> = final_hits.iter().map(|h| h.id.as_str()).collect();
        memories::bump_access_counts(&conn, &ids);
        if final_hits.len() > 1 {
            let _ = edges::strengthen_co_access_batch(
                &conn,
                &ids,
                CO_ACCESS_INITIAL_WEIGHT,
                CO_ACCESS_DELTA,
            );
        }
        timer.mark("record_access");
    }

    // Always-on save checklist. Appended last so Claude sees it right before
    // composing its reply — the intended trigger point for the self-check.
    // Fires on every prompt (≥ MIN_PROMPT_LEN, already filtered above).
    out.push_str(SAVE_CHECKLIST);
    out.push('\n');

    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(out.as_bytes())
        .map_err(|e| format!("write stdout: {}", e))?;
    handle.flush().map_err(|e| format!("flush: {}", e))?;
    timer.mark("write_output");

    timer.finish(
        "hook",
        "UserPromptSubmit",
        serde_json::json!({
            "prompt_chars": event.prompt.chars().count(),
            "hits": final_hits.len(),
            "output_bytes": out.len(),
            "transcript_bytes": perf::file_size(Path::new(&event.transcript_path)),
            "db_bytes": perf::file_size(&store::db_path()),
        }),
    );

    Ok(())
}

const MAX_PROFILE_ENTRIES: u32 = 20;
const MAX_PROFILE_LINE_CHARS: usize = 400;

/// SessionStart (startup, resume, clear and after compaction): put the user's
/// profile in front of Claude once, so facts about them inform answers whose
/// wording shares nothing with those facts.
fn run_session_start(mut timer: perf::Timer) -> Result<(), String> {
    let conn = store::open_hook_connection().map_err(|e| format!("store init: {}", e))?;
    let now = chrono::Utc::now().timestamp();
    let _ = memories::archive_expired_with_conn(&conn, now);
    let profile = memories::list_profile_with_conn(&conn, MAX_PROFILE_ENTRIES)?;
    timer.mark("profile");

    let out = render_profile(&profile);
    if !out.is_empty() {
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        handle
            .write_all(out.as_bytes())
            .map_err(|e| format!("write stdout: {}", e))?;
        handle.flush().map_err(|e| format!("flush: {}", e))?;
    }
    timer.finish(
        "hook",
        "SessionStart",
        serde_json::json!({ "profile_entries": profile.len(), "output_bytes": out.len() }),
    );
    Ok(())
}

fn render_profile(entries: &[memories::Memory]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "<user-profile>\nStanding facts about the user, shown at the start of every session. \
         Let them inform every answer, not only ones that mention them. \
         Full text: memory_get(id). If one is out of date, memory_add the correction with supersedes: [id].\n\n",
    );
    for m in entries {
        let body = if m.content.trim().is_empty() { &m.description } else { &m.content };
        let summary = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let until = m
            .expires_at
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|d| format!(" (until {})", d.format("%Y-%m-%d")))
            .unwrap_or_default();
        out.push_str(&format!(
            "- {} — {}{} [id: {}]\n",
            m.title.trim(),
            truncate_chars(&summary, MAX_PROFILE_LINE_CHARS),
            until,
            m.id
        ));
    }
    out.push_str("</user-profile>\n");
    out
}

const FTS_OVERFETCH: u32 = 10;
const RULES_OVERFETCH: u32 = 3;
const CO_ACCESS_INITIAL_WEIGHT: f64 = 0.1;
const CO_ACCESS_DELTA: f64 = 0.05;

/// Hybrid search: FTS5 keyword search + 1-hop graph expansion + re-ranking + project affinity.
///
/// 1. Over-fetch FTS candidates (10 instead of 5)
/// 2. Add a standing-rule-only FTS lane when the pool has none
/// 3. Walk 1-hop graph neighbors of FTS hits
/// 4. Fetch any neighbor memories not already in FTS results
/// 5. Re-rank using combined FTS + graph + project affinity + type score
/// 6. Return top MAX_RESULTS, reserving a slot for a standing rule
fn hybrid_search(
    conn: &Connection,
    prompt: &str,
    current_project: Option<&Path>,
) -> Result<Vec<memories::SearchHit>, String> {
    // Step 1: Get FTS candidates (over-fetch for re-ranking headroom)
    let mut fts_hits = memories::search_with_conn(conn, prompt, Some(FTS_OVERFETCH))
        .map_err(|e| format!("search: {}", e))?;

    if fts_hits.is_empty() {
        return Ok(fts_hits);
    }

    add_standing_rule_candidates(conn, prompt, current_project, &mut fts_hits);

    // Step 2: Get 1-hop graph neighbors
    let fts_ids: Vec<&str> = fts_hits.iter().map(|h| h.id.as_str()).collect();
    let neighbor_edges: Vec<_> = edges::get_neighbors_batch_with_conn(conn, &fts_ids)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| ranking::graph_edge_usable(&e.edge_type, e.weight))
        .collect();

    // Normalize FTS scores (BM25 in SQLite FTS5: lower = better, all negative)
    let min_score = fts_hits.iter().map(|h| h.score).fold(f64::INFINITY, f64::min);
    let max_score = fts_hits.iter().map(|h| h.score).fold(f64::NEG_INFINITY, f64::max);
    let score_range = (max_score - min_score).abs();

    let normalize_fts = |score: f64| -> f64 {
        if score_range < f64::EPSILON {
            1.0
        } else {
            // Invert because lower BM25 = better match
            1.0 - ((score - min_score) / score_range)
        }
    };

    // Build a map of memory_id -> normalized FTS score
    let mut fts_score_map: std::collections::HashMap<&str, f64> = std::collections::HashMap::new();
    for hit in &fts_hits {
        fts_score_map.insert(&hit.id, normalize_fts(hit.score));
    }

    // Step 3: Find neighbor memory IDs not already in FTS results
    let fts_id_set: std::collections::HashSet<&str> = fts_ids.iter().copied().collect();
    let mut neighbor_ids: Vec<String> = Vec::new();
    for edge in &neighbor_edges {
        let other_is_target = fts_id_set.contains(edge.source_id.as_str());
        let other = if other_is_target { &edge.target_id } else { &edge.source_id };
        if !ranking::graph_edge_boosts_end(&edge.edge_type, other_is_target) {
            continue;
        }
        if !fts_id_set.contains(other.as_str()) && !neighbor_ids.contains(other) {
            neighbor_ids.push(other.clone());
        }
    }

    // Step 4: Compute graph boost for all candidates
    // graph_boost(memory) = avg(edge.weight * connected_fts_hit_score) for edges connecting to FTS hits
    let mut graph_boost: std::collections::HashMap<String, (f64, usize)> = std::collections::HashMap::new();

    for edge in &neighbor_edges {
        // For each edge, determine which end is an FTS hit and compute boost for the other end
        let (fts_end, other_end, other_is_target) = if fts_score_map.contains_key(edge.source_id.as_str()) {
            (edge.source_id.as_str(), edge.target_id.as_str(), true)
        } else if fts_score_map.contains_key(edge.target_id.as_str()) {
            (edge.target_id.as_str(), edge.source_id.as_str(), false)
        } else {
            continue;
        };

        let fts_score = fts_score_map.get(fts_end).copied().unwrap_or(0.0);
        let boost_value = edge.weight * fts_score;

        if ranking::graph_edge_boosts_end(&edge.edge_type, other_is_target) {
            let entry = graph_boost.entry(other_end.to_string()).or_insert((0.0, 0));
            entry.0 += boost_value;
            entry.1 += 1;
        }

        // Also boost the FTS hit itself (bidirectional benefit)
        if ranking::graph_edge_boosts_end(&edge.edge_type, !other_is_target) {
            let entry = graph_boost.entry(fts_end.to_string()).or_insert((0.0, 0));
            entry.0 += edge.weight * 0.5; // smaller self-boost
            entry.1 += 1;
        }
    }

    // Step 5: Score and rank all candidates
    struct ScoredHit {
        hit: memories::SearchHit,
        combined_score: f64,
    }

    let mut scored: Vec<ScoredHit> = Vec::new();

    let now = chrono::Utc::now().timestamp();

    // Score FTS hits
    for hit in fts_hits {
        let norm_fts = normalize_fts(hit.score);
        let g_boost = graph_boost
            .get(&hit.id)
            .map(|(sum, count)| if *count > 0 { sum / *count as f64 } else { 0.0 })
            .unwrap_or(0.0);
        let combined = ranking::combined_score(
            norm_fts,
            hit.memory_type.as_deref(),
            hit.project.as_deref(),
            current_project,
            g_boost,
            hit.access_count,
            hit.updated_at,
            now,
        );
        scored.push(ScoredHit { hit, combined_score: combined });
    }

    // Fetch and score graph-only neighbors (no FTS signal)
    if !neighbor_ids.is_empty() {
        let id_refs: Vec<&str> = neighbor_ids.iter().map(|s| s.as_str()).collect();
        if let Ok(neighbor_memories) = memories::get_by_ids_with_conn(conn, &id_refs) {
            for mem in neighbor_memories {
                let g_boost = graph_boost
                    .get(&mem.id)
                    .map(|(sum, count)| if *count > 0 { sum / *count as f64 } else { 0.0 })
                    .unwrap_or(0.0);
                let combined = ranking::combined_score(
                    0.0,
                    mem.memory_type.as_deref(),
                    mem.project.as_deref(),
                    current_project,
                    g_boost,
                    mem.access_count,
                    mem.updated_at,
                    now,
                );

                // Convert Memory to SearchHit for uniform output
                let snippet = truncate_chars(&mem.content, MAX_SNIPPET_CHARS);
                scored.push(ScoredHit {
                    hit: memories::SearchHit {
                        id: mem.id,
                        title: mem.title,
                        description: mem.description,
                        snippet,
                        topic: mem.topic,
                        memory_type: mem.memory_type,
                        project: mem.project,
                        score: 0.0, // no FTS score
                        access_count: mem.access_count,
                        updated_at: mem.updated_at,
                        content: mem.content,
                    },
                    combined_score: combined,
                });
            }
        }
    }

    // Sort by combined score (descending)
    scored.sort_by(|a, b| b.combined_score.partial_cmp(&a.combined_score).unwrap_or(std::cmp::Ordering::Equal));

    let eligible: Vec<bool> = scored
        .iter()
        .map(|s| {
            ranking::is_applicable_standing_rule(
                s.hit.memory_type.as_deref(),
                s.hit.project.as_deref(),
                current_project,
            )
        })
        .collect();

    let mut results: Vec<memories::SearchHit> = Vec::new();
    for i in ranking::reserve_standing_rule_slot(&eligible, MAX_RESULTS as usize) {
        let keep_anyway = eligible[i];
        if !keep_anyway && scored[i].combined_score < ranking::MIN_INJECT_SCORE {
            continue;
        }
        results.push(scored[i].hit.clone());
    }

    // Standing rules first so Claude reads the instruction before project notes.
    results.sort_by(|a, b| {
        ranking::is_standing_rule(b.memory_type.as_deref())
            .cmp(&ranking::is_standing_rule(a.memory_type.as_deref()))
    });

    Ok(results)
}

fn contradictions_for(
    conn: &Connection,
    hits: &[memories::SearchHit],
) -> std::collections::HashMap<String, Vec<String>> {
    let mut out: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    if hits.is_empty() {
        return out;
    }
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    let edges = match edges::get_neighbors_batch_with_conn(conn, &ids) {
        Ok(e) => e,
        Err(_) => return out,
    };
    let hit_titles: std::collections::HashMap<&str, &str> = hits
        .iter()
        .map(|h| (h.id.as_str(), h.title.as_str()))
        .collect();

    let mut other_ids: Vec<String> = Vec::new();
    for edge in &edges {
        if edge.edge_type != "contradicts" {
            continue;
        }
        for end in [&edge.source_id, &edge.target_id] {
            if !hit_titles.contains_key(end.as_str()) && !other_ids.contains(end) {
                other_ids.push(end.clone());
            }
        }
    }
    let other_refs: Vec<&str> = other_ids.iter().map(|s| s.as_str()).collect();
    let others = memories::get_by_ids_with_conn(conn, &other_refs).unwrap_or_default();
    let other_titles: std::collections::HashMap<String, String> = others
        .into_iter()
        .map(|m| (m.id, m.title))
        .collect();

    for edge in &edges {
        if edge.edge_type != "contradicts" {
            continue;
        }
        let src = edge.source_id.as_str();
        let tgt = edge.target_id.as_str();
        if hit_titles.contains_key(src) {
            let title = hit_titles
                .get(tgt)
                .copied()
                .map(str::to_string)
                .or_else(|| other_titles.get(tgt).cloned())
                .unwrap_or_else(|| tgt.to_string());
            out.entry(src.to_string()).or_default().push(title);
        }
        if hit_titles.contains_key(tgt) {
            let title = hit_titles
                .get(src)
                .copied()
                .map(str::to_string)
                .or_else(|| other_titles.get(src).cloned())
                .unwrap_or_else(|| src.to_string());
            out.entry(tgt.to_string()).or_default().push(title);
        }
    }
    out
}

fn add_standing_rule_candidates(
    conn: &Connection,
    prompt: &str,
    current_project: Option<&Path>,
    candidates: &mut Vec<memories::SearchHit>,
) {
    if candidates.iter().any(|h| {
        ranking::is_applicable_standing_rule(
            h.memory_type.as_deref(),
            h.project.as_deref(),
            current_project,
        )
    }) {
        return;
    }

    let rules = match memories::search_standing_rules_with_conn(conn, prompt, Some(RULES_OVERFETCH))
    {
        Ok(r) => r,
        Err(_) => return,
    };

    let known: std::collections::HashSet<String> =
        candidates.iter().map(|h| h.id.clone()).collect();
    candidates.extend(rules.into_iter().filter(|r| !known.contains(&r.id)));
}

fn build_first_encounter_nudge(repo_name: &str, scan_hints: &[repo_edges::ScanProposal]) -> String {
    let mut s = String::from("<first-encounter>\n");
    s.push_str(&format!(
        "First time entering `{}`. Before answering the user's question, spend 2-3 tool calls mapping its external dependencies — this builds the repo relationship graph over time.\n\n",
        repo_name
    ));

    if !scan_hints.is_empty() {
        s.push_str("Static scan found these potential relationships (read the relevant files to verify, then confirm with repo_link):\n");
        for hint in scan_hints {
            s.push_str(&format!(
                "  {} --[{}]--> {}  ({})\n",
                hint.source_repo, hint.relationship_type, hint.target_repo, hint.evidence
            ));
        }
        s.push('\n');
    }

    s.push_str("Also check what the scanner can't see:\n");
    s.push_str("- fetch/axios/HTTP client calls with hardcoded service URLs\n");
    s.push_str("- TypeScript/JS imports of internal packages (also check workspaces field in package.json)\n");
    s.push_str("- Framework proxy config: vite.config.ts proxy targets, next.config.js rewrites/redirects\n");
    s.push_str("- API client setup files (e.g. src/api.ts, src/services/, lib/http.ts)\n");
    s.push_str("- VITE_*/NEXT_PUBLIC_*/REACT_APP_* env vars pointing to backend services\n\n");
    s.push_str("Call `repo_link` for each real dependency you find. If nothing turns up after a brief look, proceed — the graph builds incrementally.\n");
    s.push_str("</first-encounter>\n");
    s
}

const CORRECTION_NUDGE: &str = "\
<memory-correction-detected>
The user's message reads as a correction or pushback. Before responding to the rest of it, call memory_add with type=feedback to capture: (1) the rule, (2) why it matters. Save first, reply second — the save is the point, the reply is the easy part.
</memory-correction-detected>";

const REMEMBER_ACK: &str = "You do NOT need to call memory_add for this — it's already saved.\nAcknowledge the save briefly and proceed with any other part of the user's request.\n</memory-saved>\n\n";

const SAVE_CHECKLIST: &str = "\
<memory-save-checklist>
Before replying, scan this turn for memory-worthy signals:
- user correction or stated preference/convention
- non-obvious project fact, debugging gotcha + fix, or architecture decision + rationale
- a lasting project decision (ownership, deadlines, chosen approach)
Not memory-worthy: progress/status snapshots (\"X is done\", handoff notes, what's left to do).
Save the lesson, not the episode: would it help if we never touch this ticket or task again? \
If not, rewrite it as what is generally true (semantic) or how to do it (procedural), \
with the ticket only as a last line \"Learned from: KEY-123\".
If any apply, call memory_add NOW — do not batch to end of session. Saves are cheap; reconstructing lost context is not.

Repo relationship signals — call repo_link if you notice:
- An HTTP client or service class in this repo that calls another service's URL
- An imported SDK, client library, or package from another internal repo
- A shared database schema or API contract between two repos
- Any env var like OTHER_SERVICE_URL that points to a sibling service
Record these once; they build the cross-repo graph automatically over time.
</memory-save-checklist>";

/// Heuristic detector for correction/pushback signals in a user prompt.
///
/// Two classes of trigger:
/// 1. Start-of-message words: "no", "don't", "do not", "stop", "actually",
///    "wait", "nope" — corrections usually lead the message.
/// 2. Anywhere phrases: "you missed", "you misunderstood", "that's wrong",
///    "that is wrong", "not quite", "that's not right", "that's not what",
///    "i already" — strong signals regardless of position.
///
/// Kept tight on purpose: false positives force Claude to waste a turn
/// deciding not to save, which defeats the nudge.
fn detect_correction_signal(prompt: &str) -> bool {
    let lower = prompt.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }

    const START_TRIGGERS: &[&str] = &[
        "no", "don't", "dont", "do not", "stop", "actually", "wait", "nope",
    ];
    for trigger in START_TRIGGERS {
        if starts_with_word(&lower, trigger) {
            return true;
        }
    }

    const ANYWHERE_TRIGGERS: &[&str] = &[
        "you missed",
        "you misunderstood",
        "that's wrong",
        "that is wrong",
        "not quite",
        "that's not right",
        "that's not what",
        "i already",
    ];
    for phrase in ANYWHERE_TRIGGERS {
        if contains_phrase(&lower, phrase) {
            return true;
        }
    }

    false
}

/// True if `haystack` starts with `needle` followed by a non-word character
/// (or end-of-string). Avoids matching "notebook" when looking for "no".
/// Both args assumed lowercased.
fn starts_with_word(haystack: &str, needle: &str) -> bool {
    if !haystack.starts_with(needle) {
        return false;
    }
    match haystack[needle.len()..].chars().next() {
        None => true,
        Some(c) => !is_word_char(c),
    }
}

/// True if `haystack` contains `needle` with word boundaries on both sides.
/// Both args assumed lowercased.
fn contains_phrase(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = abs == 0
            || !is_word_char(haystack[..abs].chars().last().unwrap_or(' '));
        let after_idx = abs + needle.len();
        let after_ok = after_idx >= haystack.len()
            || !is_word_char(haystack[after_idx..].chars().next().unwrap_or(' '));
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len().max(1);
    }
    false
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '\'' || c == '_'
}

/// Detects explicit save-to-memory directives at the start of a user prompt.
/// Returns the text content to save if found.
///
/// Recognized patterns (case-insensitive on the prefix):
/// - "remember: <text>"
/// - "remember that <text>"
/// - "/remember <text>"
/// - "!remember <text>"
fn extract_remember_directive(prompt: &str) -> Option<String> {
    let trimmed = prompt.trim();
    let lower = trimmed.to_lowercase();

    const PREFIXES: &[&str] = &[
        "remember: ",
        "remember:",
        "remember that ",
        "/remember ",
        "/remember:",
        "!remember ",
        "!remember:",
    ];

    for prefix in PREFIXES {
        if lower.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim();
            if rest.len() >= MIN_PROMPT_LEN {
                return Some(rest.to_string());
            }
        }
    }

    None
}

#[derive(Debug, PartialEq)]
enum RememberOutcome {
    Saved(String),
    Duplicate(String),
    Snapshot(String),
}

fn render_remember(outcome: &RememberOutcome) -> String {
    match outcome {
        RememberOutcome::Snapshot(title) => format!(
            "<memory-not-saved>\n✗ Not saved: the user's `remember:` text matches a status snapshot that was archived as stale.\nArchived title: {}\nTell the user it was not saved because progress/status updates are not kept as memories. If there is a lasting lesson in it, offer to save that instead with memory_add.\n</memory-not-saved>\n\n",
            title
        ),
        RememberOutcome::Saved(title) => format!(
            "<memory-saved>\n✓ Memory saved automatically via the user's `remember:` directive.\nTitle: {}\n{}",
            title, REMEMBER_ACK
        ),
        RememberOutcome::Duplicate(title) => format!(
            "<memory-saved>\n✓ A very similar memory already exists — not saved again.\nTitle: {}\n{}",
            title, REMEMBER_ACK
        ),
    }
}

/// Save a user-directed memory. Derives a title from the first sentence or
/// first MAX_TITLE_LEN chars. Content is the full text. Returns what happened.
///
/// NOTE: `remember:` directives are currently classified as type=user, which is
/// always global per scope rules. The `active_project` param is plumbed through
/// for future directives that support scoped saves (e.g. `remember-here:`).
fn save_user_memory(
    conn: &Connection,
    text: String,
    active_project: Option<&Path>,
) -> Result<RememberOutcome, String> {
    let title = derive_title(&text);
    let description = String::new();

    let memory_type = Some("user".to_string());
    let project = project::resolve_memory_scope(memory_type.as_deref(), None, active_project);

    if let Ok(Some(tombstone)) = snapshots::tombstone_for_with_conn(conn, &title, "", &text) {
        return Ok(RememberOutcome::Snapshot(tombstone.title));
    }
    if let Ok(Some(existing)) = dedup::existing_near_duplicate_with_conn(conn, &title, &text, project.as_deref()) {
        return Ok(RememberOutcome::Duplicate(existing.title));
    }

    let memory = memories::insert_with_conn(
        conn,
        memories::NewMemory {
            title: title.clone(),
            description,
            content: text,
            memory_type,
            topic: None,
            source: Some("user_remember_directive".to_string()),
            project,
        },
    )?;

    Ok(RememberOutcome::Saved(memory.title))
}

fn derive_title(text: &str) -> String {
    let trimmed = text.trim();
    // Take first sentence or first N chars, whichever is shorter
    let first_sentence = trimmed
        .split(|c| c == '.' || c == '!' || c == '?' || c == '\n')
        .next()
        .unwrap_or(trimmed)
        .trim();

    if first_sentence.chars().count() <= MAX_TITLE_LEN {
        first_sentence.to_string()
    } else {
        let truncated: String = first_sentence.chars().take(MAX_TITLE_LEN).collect();
        format!("{}...", truncated)
    }
}

/// Clean FTS5 snippet markers. SearchHit's snippet has `[word]` around matches.
fn clean_snippet(s: &str) -> String {
    s.replace('[', "").replace(']', "").trim().to_string()
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_entry(title: &str, description: &str, content: &str, expires_at: Option<i64>) -> memories::Memory {
        memories::Memory {
            id: format!("id-{}", title.len()),
            title: title.to_string(),
            description: description.to_string(),
            content: content.to_string(),
            memory_type: Some("user".to_string()),
            topic: None,
            source: None,
            project: None,
            created_at: 0,
            updated_at: 0,
            access_count: 0,
            archived_at: None,
            expires_at,
        }
    }

    #[test]
    fn profile_shows_one_line_per_fact_with_id_and_expiry() {
        let entries = vec![
            profile_entry("Citizenship", "Where they are from", "South African citizen,\n  Danish residence permit", None),
            profile_entry("No leave", "Leave rule", "Cannot take leave around Black Week", Some(1_798_761_600)),
            profile_entry("Pointer", "Only a description", "", None),
        ];
        let out = render_profile(&entries);
        assert!(out.starts_with("<user-profile>"));
        assert!(out.contains("- Citizenship — South African citizen, Danish residence permit [id: id-11]"));
        assert!(out.contains("- No leave — Cannot take leave around Black Week (until 2027-01-01) [id: id-8]"));
        assert!(out.contains("- Pointer — Only a description [id: id-7]"));
        assert!(!out.contains("Where they are from"));
        assert!(out.trim_end().ends_with("</user-profile>"));
    }

    #[test]
    fn empty_profile_prints_nothing() {
        assert_eq!(render_profile(&[]), "");
    }

    #[test]
    fn remember_refuses_an_archived_snapshot_and_says_so() {
        let _store = store::test_store();
        let snap = memories::insert(memories::NewMemory {
            title: "Bilby importer rewrite DONE".to_string(),
            description: String::new(),
            content: "Bilby importer rewrite done, merged and waiting on QA sign-off".to_string(),
            memory_type: Some("project".to_string()),
            topic: None,
            source: None,
            project: None,
        })
        .unwrap();
        memories::archive(&snap.id).unwrap();
        snapshots::set_verdict(&snap.id, snapshots::SNAPSHOT).unwrap();

        let outcome = store::with_conn(|c| {
            save_user_memory(c, "Bilby importer rewrite done, merged and waiting on QA sign-off".to_string(), None)
        })
        .unwrap();
        assert_eq!(outcome, RememberOutcome::Snapshot(snap.title));
        let rendered = render_remember(&outcome);
        assert!(rendered.starts_with("<memory-not-saved>"));
        assert!(!rendered.contains("already saved"));

        let outcome = store::with_conn(|c| {
            save_user_memory(c, "Bilby importer needs the legacy CSV header row skipped".to_string(), None)
        })
        .unwrap();
        assert!(matches!(outcome, RememberOutcome::Saved(_)));
    }

    #[test]
    fn test_extract_remember_directive() {
        assert_eq!(
            extract_remember_directive("remember: we use port 5432 for postgres"),
            Some("we use port 5432 for postgres".to_string())
        );
        assert_eq!(
            extract_remember_directive("Remember: use kebab-case for new files"),
            Some("use kebab-case for new files".to_string())
        );
        assert_eq!(
            extract_remember_directive("/remember the backup runs at 3am"),
            Some("the backup runs at 3am".to_string())
        );
        assert_eq!(
            extract_remember_directive("!remember skip tests locally"),
            Some("skip tests locally".to_string())
        );
        assert_eq!(
            extract_remember_directive("remember that apples are red"),
            Some("apples are red".to_string())
        );
        // Too short
        assert_eq!(extract_remember_directive("remember: a"), None);
        // No directive
        assert_eq!(extract_remember_directive("how do I deploy this"), None);
        // Partial match — "remember" without colon shouldn't trigger
        assert_eq!(extract_remember_directive("I need to remember to update"), None);
    }

    #[test]
    fn test_detect_correction_signal_start_triggers() {
        assert!(detect_correction_signal("no, that's not what I meant"));
        assert!(detect_correction_signal("No that's wrong"));
        assert!(detect_correction_signal("don't do that"));
        assert!(detect_correction_signal("dont do that"));
        assert!(detect_correction_signal("do not use mocks here"));
        assert!(detect_correction_signal("stop adding comments"));
        assert!(detect_correction_signal("actually, use the other approach"));
        assert!(detect_correction_signal("wait, back up"));
        assert!(detect_correction_signal("nope try again"));
    }

    #[test]
    fn test_detect_correction_signal_anywhere_triggers() {
        assert!(detect_correction_signal("you missed the auth check"));
        assert!(detect_correction_signal("i think you misunderstood"));
        assert!(detect_correction_signal("that's wrong — it's port 5433"));
        assert!(detect_correction_signal("hmm that is wrong"));
        assert!(detect_correction_signal("not quite, try again"));
        assert!(detect_correction_signal("that's not right"));
        assert!(detect_correction_signal("that's not what I asked for"));
        assert!(detect_correction_signal("i already said to skip that file"));
    }

    #[test]
    fn test_detect_correction_signal_negatives() {
        // Word boundary: don't fire on "notebook", "notes", "nope" only as prefix word
        assert!(!detect_correction_signal("notebook setup question"));
        assert!(!detect_correction_signal("notes on the API"));
        assert!(!detect_correction_signal("how do I use stopwatch mode"));
        // Benign use of trigger words mid-sentence
        assert!(!detect_correction_signal("can you add a stop button"));
        assert!(!detect_correction_signal("there is no error handling yet"));
        assert!(!detect_correction_signal("how should I implement this"));
        // Empty / whitespace
        assert!(!detect_correction_signal(""));
        assert!(!detect_correction_signal("   "));
    }

    #[test]
    fn test_starts_with_word_boundary() {
        assert!(starts_with_word("no, try again", "no"));
        assert!(starts_with_word("no", "no"));
        assert!(!starts_with_word("notebook is broken", "no"));
        assert!(!starts_with_word("none of this works", "no"));
        assert!(starts_with_word("don't", "don't"));
    }

    #[test]
    fn test_contains_phrase_boundary() {
        assert!(contains_phrase("you missed it", "you missed"));
        assert!(contains_phrase("hmm, you missed.", "you missed"));
        assert!(!contains_phrase("you missedit", "you missed"));
        assert!(!contains_phrase("ayou missed", "you missed"));
    }

    #[test]
    fn test_derive_title() {
        assert_eq!(derive_title("short fact"), "short fact");
        assert_eq!(derive_title("First sentence. More details here"), "First sentence");
        assert_eq!(
            derive_title("Port 5432 is used for postgres on the production server"),
            "Port 5432 is used for postgres on the production server"
        );
        // Long first sentence gets truncated with ellipsis
        let long = "x".repeat(100);
        let title = derive_title(&long);
        assert!(title.ends_with("..."));
        assert!(title.len() <= MAX_TITLE_LEN + 3);
    }
}
