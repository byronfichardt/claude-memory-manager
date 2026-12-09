//! Auto-organization engine. Classifies untopiced memories into topics,
//! merges near-duplicates within topics, and consolidates overlapping topics.
//! Uses `claude -p` under the hood.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::services::claude_api::ClaudeClient;
use crate::services::{dedup, episodic, ranking, snapshot_cleanup};
use crate::store::{dreams, edges, history, memories, settings, snapshots, topics};

pub const PROGRESS_EVENT: &str = "organizer:progress";

#[derive(Serialize, Clone)]
pub struct OrganizerProgress {
    pub phase: &'static str,
    pub message: String,
    pub current: usize,
    pub total: usize,
}

fn emit(handle: Option<&AppHandle>, phase: &'static str, message: impl Into<String>, current: usize, total: usize) {
    if let Some(h) = handle {
        let _ = h.emit(
            PROGRESS_EVENT,
            OrganizerProgress {
                phase,
                message: message.into(),
                current,
                total,
            },
        );
    }
}

const SETTING_LAST_ORGANIZE_TS: &str = "last_organize_ts";
const SETTING_INITIAL_RELATE_DONE: &str = "initial_relate_done";
pub const SETTING_AUTO_ORGANIZE: &str = "auto_organize";
pub const SETTING_AUTO_ORGANIZE_THRESHOLD: &str = "auto_organize_threshold";

/// Unclassified memories required before an automatic pass fires.
pub const AUTO_ORGANIZE_DEFAULT_THRESHOLD: i64 = 20;

/// Guards against two passes running at once (tray timer vs. manual Organize).
/// A pass shells out to the `claude` CLI many times, so overlapping runs would
/// double the API cost and race on the same rows.
static ORGANIZE_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// True while a pass is in flight.
pub fn is_running() -> bool {
    ORGANIZE_RUNNING.load(std::sync::atomic::Ordering::SeqCst)
}

/// RAII guard so the flag clears on every exit path, including early returns.
struct RunGuard;

impl Drop for RunGuard {
    fn drop(&mut self) {
        ORGANIZE_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl RunGuard {
    /// Returns `None` if a pass is already running.
    fn acquire() -> Option<Self> {
        ORGANIZE_RUNNING
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .ok()
            .map(|_| RunGuard)
    }
}

/// `RunGuard` only covers this process. The tray app and every MCP server
/// process run the maintenance loop, so a pass also needs this DB lease.
const SETTING_ORGANIZE_LEASE: &str = "organize_lease_until";

/// Outlives any real pass; only matters if a process dies mid-pass.
const ORGANIZE_LEASE_SECS: i64 = 2 * 3600;

struct PassLease;

impl PassLease {
    fn acquire() -> Option<Self> {
        let now = chrono::Utc::now().timestamp();
        settings::claim_lease(SETTING_ORGANIZE_LEASE, now, now + ORGANIZE_LEASE_SECS)
            .unwrap_or(false)
            .then_some(PassLease)
    }
}

impl Drop for PassLease {
    fn drop(&mut self) {
        let _ = settings::release_lease(SETTING_ORGANIZE_LEASE);
    }
}

pub const SETTING_SPLIT_THRESHOLD: &str = "split_threshold";
const SETTING_SPLIT_LAST_SIZE_PREFIX: &str = "split_last_size:";
const SETTING_SPLIT_LAST_THRESHOLD_PREFIX: &str = "split_last_threshold:";

const CLASSIFY_BATCH_SIZE: usize = 25;
const CLASSIFY_MAX_CONTENT: usize = 300;
const DEDUP_MAX_CONTENT: usize = 1000;
const DEDUP_MIN_TOPIC_SIZE: usize = 2;
const CONSOLIDATE_SAMPLE_PER_TOPIC: usize = 6;
const RELATE_BATCH_SIZE: usize = 20;
const RELATE_MAX_CONTENT: usize = 400;
const CONFLICT_CHECK_MAX_CONTENT: usize = 2000;
/// `relates-to` edges below this weight are pruned. Co-access seeds edges at
/// 0.1 and strengthens by 0.05 per repeat, so 0.2 keeps only pairs co-retrieved
/// at least ~3 times and drops one-off coincidences.
const RELATES_PRUNE_FLOOR: f64 = 0.2;
/// Max `relates-to` edges kept per node (by weight) after the floor pass.
const RELATES_PRUNE_TOP_K: usize = 12;
pub const SPLIT_DEFAULT_THRESHOLD: usize = 15;
pub const SPLIT_THRESHOLD_MIN: usize = 5;
const SPLIT_MIN_SUB_TOPIC_SIZE: usize = 3;
const SPLIT_GROWTH_RATIO: f64 = 1.3;
const SPLIT_MAX_CONTENT: usize = 300;

const CLASSIFY_SYSTEM: &str = r#"You classify memories from a knowledge base into topics.

Rules:
1. Assign each memory to exactly one topic.
2. STRONGLY prefer broad, reusable topics. Don't create a topic that will only have 1 member — find a broader bucket.
3. Topics are FUNCTIONAL categories (what kind of knowledge), NOT project names. Memories about specific projects (e.g. "launchpad", "numbat", "vigil") should be classified by WHAT they're about (deployment, architecture, setup) — never by the project name itself.
4. Topics should be short (1-2 words), lowercase, kebab-case if multi-word.
5. Prefer existing topics when applicable. Existing topics listed in the prompt should be reused unless the memory truly doesn't fit any of them.
6. Good topic examples: "deployment", "testing", "user-profile", "docker", "database", "git-workflow", "projects", "architecture", "security".
7. Bad topic examples: "general", "misc", "other", "stuff", "notes", "launchpad" (project name), "numbat" (project name), "work-project-x" (too specific).

Respond with ONLY valid JSON in this exact format (no prose, no markdown fences):
{"assignments": [{"id": "memory-id", "topic": "topic-name"}]}"#;

const CONSOLIDATE_SYSTEM: &str = r#"You consolidate topic buckets in a memory knowledge base. Identify topics that should merge into broader parent topics.

MERGE THESE:
1. Single-member topics that fit naturally into an existing broader topic (e.g. "file-safety" → "safety").
2. Clearly overlapping / semantically redundant topic pairs (e.g. "workflow" + "git-workflow").
3. Project-name topics (named after a specific project/product like "launchpad", "numbat", "vigil") — consolidate into a broader topic like "projects".

DO NOT MERGE:
1. Any topic with 5 or more members — these are healthy, leave them alone even if semantically adjacent to another topic.
2. Topics that represent genuinely different functional categories, even if conceptually related. For example:
   - "docker" and "deployment" are related but distinct — keep them separate.
   - "testing" and "code-quality" are related but distinct — keep them separate.
3. Do NOT put a memory in a topic where it clearly doesn't belong just to avoid a single-member topic. If a memory doesn't fit any existing topic, leave it in its current topic — a single-member topic is better than a wrong classification.

BE CONSERVATIVE: When in doubt, DON'T merge. It's safer to leave a topic alone than to force a bad merge.

For each merge, pick the best target topic name. Prefer existing topics over inventing new umbrella names.

Respond with ONLY valid JSON (no prose, no markdown fences):
{"merges": [{"sources": ["topic-a", "topic-b"], "target": "topic-a", "reason": "brief justification"}]}

If nothing should merge, return {"merges": []}."#;

const RELATE_SYSTEM: &str = r#"You identify semantic relationships between memories in a knowledge base.

For each pair of memories that have a meaningful relationship, output an edge.

Edge types:
- "relates-to": memories discuss related concepts or share common context
- "supersedes": memory A replaces/updates memory B (B is outdated)
- "depends-on": memory A only makes sense if you also know memory B
- "contradicts": memories contain conflicting information

Rules:
1. Only emit edges where the relationship is clear and useful for retrieval.
2. Don't emit "relates-to" for every pair in the same topic — only genuinely connected ones.
3. For "supersedes" and "contradicts", order matters: source supersedes/contradicts target.
4. Aim for precision over recall — fewer strong edges beat many weak ones.

Respond with ONLY valid JSON (no prose, no markdown fences):
{"edges": [{"source_id": "id1", "target_id": "id2", "edge_type": "relates-to"}]}"#;

const CONFLICT_CHECK_SYSTEM: &str = r#"Two memories from a coding assistant's memory store were flagged as contradicting each other. A person must decide which one is right, and most of them are too technical to compare quickly.

Decide whether they truly conflict: following one would mean breaking the other. They do NOT truly conflict when one is a workaround or detail for a case the other discourages, when they cover different situations or projects, or when one simply adds to the other.

Write for a busy reader in plain language, no jargon you can avoid, each line under 25 words:
- "a_says": what memory A tells you to do or believe.
- "b_says": what memory B tells you to do or believe.
- "disagreement": if they truly conflict, the exact point they disagree on; if not, why both can stand.

Respond with ONLY valid JSON (no prose, no markdown fences):
{"real_conflict": true, "a_says": "...", "b_says": "...", "disagreement": "..."}"#;

const SPLIT_SYSTEM: &str = r#"You evaluate whether a topic bucket has grown too broad and should be split into narrower sub-topics.

You are shown one topic and all memories currently classified under it. Decide whether the memories form two or more coherent sub-groups that deserve their own topics.

SPLIT when:
1. The memories clearly cluster into 2+ distinct themes (e.g. a "deployment" bucket that holds both "kubernetes" and "kamal" content).
2. Each candidate sub-group has at least 3 members with meaningfully different focus from the others.
3. The new sub-topic names would be as reusable as a normal top-level topic (short, functional, not project-specific).

DO NOT SPLIT when:
1. The memories all share one coherent theme, even if the bucket is large.
2. A proposed sub-group would have fewer than 3 members.
3. The split would just create a project-name topic (e.g. "numbat-deployment") — project-specific buckets are explicitly discouraged.
4. You're uncertain. A large coherent topic is better than a bad split.

When splitting, you may leave some members in the original topic by naming it as one of the sub-topics. Every member_id you list must currently be in the topic being evaluated. Write every id out in full — never shorten a list with "..." or a comment.

Respond with ONLY valid JSON (no prose, no markdown fences). If no split is warranted:
{"split": false, "reason": "brief justification"}

If splitting:
{"split": true, "sub_topics": [{"name": "topic-a", "member_ids": ["id1", "id2", "id3"], "reason": "brief"}, {"name": "topic-b", "member_ids": ["id4", "id5", "id6"], "reason": "brief"}]}"#;

const DEDUP_SYSTEM: &str = r#"You identify groups of memories that are near-duplicates — different phrasings of the same information, or memories that overlap enough that merging would lose nothing.

Rules:
1. Only flag STRONG duplicates. When in doubt, don't merge.
2. Memories that discuss the same topic but contain different facts are NOT duplicates.
3. For each duplicate group, provide a merged version that preserves all unique information.
4. Skip singletons — they are not duplicates.
5. Never group memories whose project differs — the same rule can be right in one repo and wrong in another.

Respond with ONLY valid JSON (no prose, no markdown fences):
{"merges": [{"source_ids": ["id1", "id2"], "merged_title": "...", "merged_description": "...", "merged_content": "..."}]}"#;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct OrganizerReport {
    pub classified_count: usize,
    pub new_topics_created: Vec<String>,
    pub merged_count: usize,
    pub edges_created: usize,
    pub consolidated_topics: Vec<String>,
    pub split_topics: Vec<String>,
    /// Memories archived by prune-on-supersede (superseded originals removed from recall).
    pub archived_count: usize,
    /// Weak/excess `relates-to` edges pruned this pass.
    pub pruned_edges: usize,
    /// Contradicting pairs newly queued for the user to resolve.
    #[serde(default)]
    pub conflicts_raised: usize,
    /// Contradicting pairs settled by rule: the newer memory kept.
    #[serde(default)]
    pub conflicts_auto_resolved: usize,
    /// Contradictions dropped because the memories belong to different projects.
    #[serde(default)]
    pub conflicts_dropped: usize,
    /// Contradictions waiting in Dreaming for the user after this pass.
    #[serde(default)]
    pub conflicts_waiting: usize,
    #[serde(default)]
    pub snapshots_archived: usize,
    /// Episodic memories grouped into general lessons, waiting in Dreaming.
    #[serde(default)]
    pub abstractions_proposed: usize,
    pub errors: Vec<String>,
}

#[derive(Deserialize)]
struct AiConsolidateResponse {
    #[serde(default)]
    merges: Vec<TopicMerge>,
}

#[derive(Deserialize)]
struct TopicMerge {
    sources: Vec<String>,
    target: String,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
struct AiClassifyResponse {
    assignments: Vec<Assignment>,
}

#[derive(Deserialize)]
struct Assignment {
    id: String,
    topic: String,
}

#[derive(Deserialize)]
struct AiRelateResponse {
    #[serde(default)]
    edges: Vec<AiEdge>,
}

#[derive(Deserialize, Serialize, Clone)]
struct AiEdge {
    source_id: String,
    target_id: String,
    edge_type: String,
}

#[derive(Deserialize)]
struct AiDedupResponse {
    #[serde(default)]
    merges: Vec<Merge>,
}

#[derive(Deserialize)]
struct Merge {
    source_ids: Vec<String>,
    merged_title: String,
    #[serde(default)]
    merged_description: String,
    merged_content: String,
}

#[derive(Deserialize)]
struct AiSplitResponse {
    #[serde(default)]
    split: bool,
    #[serde(default)]
    sub_topics: Vec<SplitSubTopic>,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize, Clone)]
struct SplitSubTopic {
    name: String,
    member_ids: Vec<String>,
    #[serde(default)]
    reason: String,
}

/// Threshold of unclassified memories that triggers an automatic pass.
pub fn auto_organize_threshold() -> i64 {
    settings::get(SETTING_AUTO_ORGANIZE_THRESHOLD, "")
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(AUTO_ORGANIZE_DEFAULT_THRESHOLD)
}

/// Drop weak and excess `relates-to` edges. Pure SQL, so it needs neither the
/// Claude CLI nor a backlog of unclassified memories to be worth running.
pub fn prune_weak_edges() -> Result<usize, String> {
    edges::prune_relates_to(RELATES_PRUNE_FLOOR, RELATES_PRUNE_TOP_K)
}

/// Run a pass if auto-organize is on and enough memories are waiting to be
/// classified. Returns `None` when the trigger conditions aren't met.
///
/// Called by the `maintenance` loop.
pub async fn maybe_auto_organize(handle: Option<AppHandle>) -> Option<OrganizerReport> {
    if !settings::get_bool(SETTING_AUTO_ORGANIZE, false).unwrap_or(false) {
        return None;
    }
    if is_running() {
        return None;
    }

    let pending = memories::count_untopiced().unwrap_or(0);
    if pending < auto_organize_threshold() {
        return None;
    }

    match run_full_pass(handle, false).await {
        Ok(report) => Some(report),
        Err(e) => {
            eprintln!("auto-organize failed: {}", e);
            None
        }
    }
}

/// Run a full organization pass: classify untopiced memories, dedup within topics,
/// then consolidate overlapping topics.
///
/// Only dedup/consolidate run on topics that changed since the last pass.
/// When `force` is true, the split growth guard is bypassed so every over-threshold
/// topic is re-evaluated regardless of how recently it was last checked.
pub async fn run_full_pass(handle: Option<AppHandle>, force: bool) -> Result<OrganizerReport, String> {
    let _guard = match RunGuard::acquire() {
        Some(g) => g,
        None => return Err("An organize pass is already running.".to_string()),
    };
    let _lease = match PassLease::acquire() {
        Some(l) => l,
        None => return Err("An organize pass is already running in another process.".to_string()),
    };

    let h = handle.as_ref();
    let mut report = OrganizerReport::default();
    let client = ClaudeClient::new(None).await;

    // Fail loudly and early if the CLI can't authenticate. Otherwise every
    // Claude-backed phase fails one by one while the SQL-only phases succeed,
    // which looks like "organize ran but did nothing".
    client.ensure_logged_in()?;

    let last_ts: i64 = settings::get(SETTING_LAST_ORGANIZE_TS, "0")
        .unwrap_or_else(|_| "0".to_string())
        .parse()
        .unwrap_or(0);
    let now_ts = chrono::Utc::now().timestamp();

    emit(h, "starting", "Preparing organizer", 0, 0);

    // Phase 1: classify untopiced memories
    match classify_untopiced(h, &client, &mut report).await {
        Ok(()) => {}
        Err(e) => report.errors.push(format!("classify: {}", e)),
    }

    // Phase 1.5: discover relationships.
    let initial_relate_done = settings::get_bool(SETTING_INITIAL_RELATE_DONE, false)
        .unwrap_or(false);

    if !initial_relate_done {
        match relate_all_topics(h, &client, &mut report).await {
            Ok(()) => {
                let _ = settings::set_bool(SETTING_INITIAL_RELATE_DONE, true);
            }
            Err(e) => report.errors.push(format!("relate (initial): {}", e)),
        }
    } else {
        match relate_changed_topics(h, &client, &mut report, last_ts).await {
            Ok(()) => {}
            Err(e) => report.errors.push(format!("relate: {}", e)),
        }
    }

    match archive_stale_snapshots(h, &client, &mut report).await {
        Ok(()) => {}
        Err(e) => report.errors.push(format!("snapshots: {}", e)),
    }

    // Phase 2: store-wide near-dup clusters (cross-topic), then the
    // per-topic pass for leftover same-topic paraphrases the clusterer
    // did not group.
    match dedup_storewide(h, &client, &mut report).await {
        Ok(()) => {}
        Err(e) => report.errors.push(format!("dedup storewide: {}", e)),
    }
    match dedup_changed_topics(h, &client, &mut report, last_ts).await {
        Ok(()) => {}
        Err(e) => report.errors.push(format!("dedup: {}", e)),
    }

    // Phase 2.5: turn episodic memories (one ticket, one day) into the
    // general lessons they share. Runs after dedup so paraphrases are already
    // folded together; raises proposals for the user rather than rewriting.
    match propose_abstractions(h, &client, &mut report).await {
        Ok(()) => {}
        Err(e) => report.errors.push(format!("abstract: {}", e)),
    }

    // Phase 3: consolidate only if new classifications happened
    if report.classified_count > 0 || !report.new_topics_created.is_empty() {
        emit(h, "consolidate", "Consolidating overlapping topics", 0, 1);
        match consolidate_topics(&client, &mut report).await {
            Ok(()) => {}
            Err(e) => report.errors.push(format!("consolidate: {}", e)),
        }
    }

    // Phase 4: split oversized topics. Runs every pass — the per-topic
    // growth guard keeps cost bounded when nothing has changed meaningfully.
    // `force` bypasses the guard so a manual Organize always gets a fresh look.
    match split_oversized_topics(h, &client, &mut report, force).await {
        Ok(()) => {}
        Err(e) => report.errors.push(format!("split: {}", e)),
    }

    settle_and_count_conflicts(&mut report);
    emit(h, "conflicts", "Explaining contradicting memories", 0, 1);
    if let Err(e) = explain_pending_conflicts(&client).await {
        report.errors.push(format!("explain conflicts: {}", e));
    }

    // Phase 5: prune the low-signal `relates-to` graph. Co-access wiring adds
    // edges on every prompt, so this bounded sweep every pass stops the graph
    // from growing N² and diluting the meaningful typed edges.
    emit(h, "prune", "Pruning weak relationship edges", 0, 1);
    match prune_weak_edges() {
        Ok(n) => report.pruned_edges = n,
        Err(e) => report.errors.push(format!("prune edges: {}", e)),
    }

    let _ = settings::set(SETTING_LAST_ORGANIZE_TS, &now_ts.to_string());

    emit(h, "done", "Organize complete", 0, 0);

    Ok(report)
}

async fn propose_abstractions(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
) -> Result<(), String> {
    let live: Vec<memories::Memory> = memories::list_all()?
        .into_iter()
        .filter(|m| m.archived_at.is_none())
        .collect();
    let groups = episodic::candidate_groups(&live, &snapshots::verdicts()?, &dreams::abstracted_source_ids()?);

    let total = groups.len();
    for (i, group) in groups.iter().enumerate() {
        emit(handle, "abstract", format!("Looking for lessons in {} episodic memories", group.len()), i, total);
        let response = match client.analyze(episodic::ABSTRACT_SYSTEM, &episodic::group_prompt(group)).await {
            Ok(r) => r,
            Err(e) => {
                report.errors.push(format!("abstract batch: {}", e));
                continue;
            }
        };
        let json = extract_json(&response.text);
        let parsed: episodic::AbstractResponse = match serde_json::from_str(json) {
            Ok(p) => p,
            Err(e) => {
                report.errors.push(format!("parse abstract response: {} (raw: {})", e, truncate(json, 200)));
                continue;
            }
        };
        for proposal in episodic::to_proposals(group, parsed) {
            dreams::save_proposal(&proposal)?;
            report.abstractions_proposed += 1;
        }
    }
    Ok(())
}

async fn archive_stale_snapshots(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
) -> Result<(), String> {
    let live: Vec<memories::Memory> = memories::list_all()?
        .into_iter()
        .filter(|m| m.archived_at.is_none())
        .collect();
    let mut verdicts = snapshots::verdicts()?;
    let pending = snapshot_cleanup::needs_review(&live, &verdicts);

    let total = pending.chunks(snapshot_cleanup::BATCH_SIZE).count();
    for (i, chunk) in pending.chunks(snapshot_cleanup::BATCH_SIZE).enumerate() {
        emit(handle, "snapshots", format!("Checking {} possible status snapshots", chunk.len()), i, total);
        match snapshot_cleanup::classify_batch(client, chunk).await {
            Ok(ids) => snapshot_cleanup::record_verdicts(chunk, &ids, &mut verdicts)?,
            Err(e) => report.errors.push(format!("snapshot batch: {}", e)),
        }
    }

    let superseded = edges::list_by_type("supersedes")?
        .into_iter()
        .map(|e| e.target_id)
        .collect();
    report.snapshots_archived =
        snapshot_cleanup::archive_stale(&live, &verdicts, &superseded, chrono::Utc::now().timestamp())?;
    Ok(())
}

/// Consolidate overlapping topics (Phase 3). Reads all topics with samples,
/// asks the AI which should merge, then bulk-reassigns memories.
pub async fn consolidate_topics(
    client: &ClaudeClient,
    report: &mut OrganizerReport,
) -> Result<(), String> {
    let all_topics = topics::list_all()?;
    if all_topics.len() < 2 {
        return Ok(());
    }

    // Build prompt: each topic with a sample of its memories
    let mut prompt = String::from("Here are the current topics with sample memories:\n\n");
    for topic in &all_topics {
        prompt.push_str(&format!(
            "## {} ({} memor{})\n",
            topic.name,
            topic.memory_count,
            if topic.memory_count == 1 { "y" } else { "ies" }
        ));
        let mems = memories::list_live_by_topic(&topic.name)?;
        for m in mems.iter().take(CONSOLIDATE_SAMPLE_PER_TOPIC) {
            if m.description.is_empty() {
                prompt.push_str(&format!("- {}\n", m.title));
            } else {
                prompt.push_str(&format!("- {}: {}\n", m.title, m.description));
            }
        }
        if mems.len() > CONSOLIDATE_SAMPLE_PER_TOPIC {
            prompt.push_str(&format!(
                "  (... and {} more)\n",
                mems.len() - CONSOLIDATE_SAMPLE_PER_TOPIC
            ));
        }
        prompt.push('\n');
    }

    let response = client.analyze(CONSOLIDATE_SYSTEM, &prompt).await?;
    let json = extract_json(&response.text);
    let parsed: AiConsolidateResponse = serde_json::from_str(json).map_err(|e| {
        format!(
            "parse consolidate response: {} (raw: {})",
            e,
            truncate(json, 300)
        )
    })?;

    for merge in parsed.merges {
        match apply_topic_merge(&merge) {
            Ok(moved) => {
                let summary = format!(
                    "{} → {} ({} memories)",
                    merge.sources.join("+"),
                    merge.target,
                    moved
                );
                report.consolidated_topics.push(summary);
            }
            Err(e) => report
                .errors
                .push(format!("consolidate merge failed: {}", e)),
        }
    }

    Ok(())
}

/// Apply a topic merge: move all memories from source topics to the target topic,
/// snapshot the before-state for undo, and remove now-empty source topics.
fn apply_topic_merge(merge: &TopicMerge) -> Result<usize, String> {
    let target = normalize_topic(&merge.target);
    if target.is_empty() {
        return Err("empty target topic".to_string());
    }

    // Collect memories currently in the source topics (for snapshot + move)
    let mut affected = Vec::new();
    for source in &merge.sources {
        let source_norm = normalize_topic(source);
        if source_norm.is_empty() || source_norm == target {
            continue;
        }
        let mems = memories::list_by_topic(&source_norm)?;
        for m in mems {
            affected.push((source_norm.clone(), m));
        }
    }

    if affected.is_empty() {
        return Ok(0);
    }

    // Snapshot BEFORE any mutation
    let snapshot = serde_json::json!({
        "action": "consolidate",
        "target": target,
        "sources": merge.sources,
        "reason": merge.reason,
        "affected": affected.iter().map(|(src, m)| serde_json::json!({
            "source_topic": src,
            "memory_id": m.id,
        })).collect::<Vec<_>>(),
    });
    history::record("consolidate", snapshot)?;

    // Ensure target topic exists
    topics::ensure(&target, None, None)?;

    // Move each affected memory to the target topic
    let moved_count = affected.len();
    for (_src, m) in &affected {
        memories::update(&m.id, &m.title, &m.description, &m.content, Some(&target))?;
    }

    // Remove now-empty source topics (best-effort — won't hurt if some remain)
    for source in &merge.sources {
        let source_norm = normalize_topic(source);
        if source_norm.is_empty() || source_norm == target {
            continue;
        }
        let remaining = memories::list_by_topic(&source_norm)?;
        if remaining.is_empty() {
            let _ = topics::delete_empty(&source_norm);
        }
    }

    Ok(moved_count)
}

/// Split oversized topics (Phase 4). For each topic whose size exceeds the
/// configured threshold AND has grown meaningfully since the last evaluation,
/// ask the AI whether to split into narrower sub-topics and apply the result.
///
/// Growth guard: per-topic `split_last_size:<topic>` is stored after each
/// evaluation. A topic is only re-asked once its size reaches `last * 1.3`,
/// so cost stays bounded across recurring passes.
pub async fn split_oversized_topics(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
    force: bool,
) -> Result<(), String> {
    let threshold = load_split_threshold();
    let all_topics = topics::list_all()?;

    let candidates: Vec<&topics::Topic> = all_topics
        .iter()
        .filter(|t| (t.memory_count as usize) >= threshold)
        .filter(|t| force || should_reevaluate_split(&t.name, t.memory_count as usize, threshold))
        .collect();

    if candidates.is_empty() {
        return Ok(());
    }

    let total = candidates.len();
    for (i, topic) in candidates.iter().enumerate() {
        emit(
            handle,
            "split",
            format!("Evaluating split for '{}'", topic.name),
            i,
            total,
        );

        let mems = memories::list_live_by_topic(&topic.name)?;
        match evaluate_split(client, &topic.name, &mems).await {
            Ok(Some(response)) => match apply_split(&topic.name, &mems, &response) {
                Ok(Some(summary)) => report.split_topics.push(summary),
                Ok(None) => {}
                Err(e) => report
                    .errors
                    .push(format!("apply split {}: {}", topic.name, e)),
            },
            Ok(None) => {}
            Err(e) => report
                .errors
                .push(format!("evaluate split {}: {}", topic.name, e)),
        }

        // Record the size and threshold we evaluated at, so we don't re-ask
        // until the topic grows past the growth ratio OR threshold is lowered.
        record_split_evaluation(&topic.name, mems.len(), threshold);
    }

    Ok(())
}

fn load_split_threshold() -> usize {
    settings::get(SETTING_SPLIT_THRESHOLD, &SPLIT_DEFAULT_THRESHOLD.to_string())
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(SPLIT_DEFAULT_THRESHOLD)
}

fn should_reevaluate_split(topic: &str, current_size: usize, current_threshold: usize) -> bool {
    let size_key = format!("{}{}", SETTING_SPLIT_LAST_SIZE_PREFIX, topic);
    let last_size: usize = settings::get(&size_key, "0")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    if last_size == 0 {
        return true; // never evaluated
    }

    // If threshold was lowered since last eval, force a fresh look.
    let thresh_key = format!("{}{}", SETTING_SPLIT_LAST_THRESHOLD_PREFIX, topic);
    let last_threshold: usize = settings::get(&thresh_key, "0")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX);

    if current_threshold < last_threshold {
        return true;
    }

    // Otherwise gate on meaningful growth.
    current_size as f64 >= (last_size as f64) * SPLIT_GROWTH_RATIO
}

fn record_split_evaluation(topic: &str, size: usize, threshold: usize) {
    let size_key = format!("{}{}", SETTING_SPLIT_LAST_SIZE_PREFIX, topic);
    let thresh_key = format!("{}{}", SETTING_SPLIT_LAST_THRESHOLD_PREFIX, topic);
    let _ = settings::set(&size_key, &size.to_string());
    let _ = settings::set(&thresh_key, &threshold.to_string());
}

async fn evaluate_split(
    client: &ClaudeClient,
    topic: &str,
    mems: &[memories::Memory],
) -> Result<Option<AiSplitResponse>, String> {
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "Topic: {} ({} memories)\n\n",
        topic,
        mems.len()
    ));
    prompt.push_str("Members:\n\n");
    for m in mems {
        prompt.push_str(&format!("[id={}]\n", m.id));
        prompt.push_str(&format!("title: {}\n", m.title));
        if !m.description.is_empty() {
            prompt.push_str(&format!("description: {}\n", m.description));
        }
        let content_preview = truncate(&m.content, SPLIT_MAX_CONTENT);
        prompt.push_str(&format!("content: {}\n\n", content_preview));
    }

    let response = client.analyze(SPLIT_SYSTEM, &prompt).await?;
    let json = extract_json(&response.text);
    let parsed: AiSplitResponse = serde_json::from_str(json)
        .map_err(|e| format!("parse split response: {} (near: {})", e, json_error_excerpt(json, &e)))?;

    if !parsed.split || parsed.sub_topics.is_empty() {
        return Ok(None);
    }

    Ok(Some(parsed))
}

/// Validate and apply a split. Returns Some(summary) on success, None if the
/// AI's split was rejected during validation (treated as a no-op, not an error).
fn apply_split(
    original_topic: &str,
    current_members: &[memories::Memory],
    response: &AiSplitResponse,
) -> Result<Option<String>, String> {
    let member_ids: std::collections::HashSet<&str> =
        current_members.iter().map(|m| m.id.as_str()).collect();

    // Normalize and validate sub-topic shape before touching any data.
    let mut normalized: Vec<(String, Vec<String>, String)> = Vec::new();
    let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_members: std::collections::HashSet<String> = std::collections::HashSet::new();

    for sub in &response.sub_topics {
        let name = normalize_topic(&sub.name);
        if name.is_empty() {
            return Ok(None);
        }
        if !seen_names.insert(name.clone()) {
            return Ok(None); // duplicate sub-topic name
        }
        let mut filtered: Vec<String> = Vec::new();
        for id in &sub.member_ids {
            if !member_ids.contains(id.as_str()) {
                continue; // unknown id — skip, don't fail
            }
            if !seen_members.insert(id.clone()) {
                continue; // same member listed under two sub-topics — keep first
            }
            filtered.push(id.clone());
        }
        if filtered.len() < SPLIT_MIN_SUB_TOPIC_SIZE {
            return Ok(None);
        }
        normalized.push((name, filtered, sub.reason.clone()));
    }

    if normalized.len() < 2 {
        return Ok(None);
    }

    // Reject trivial splits where everything lands back in the original topic.
    if normalized.len() == 1 && normalized[0].0 == original_topic {
        return Ok(None);
    }

    // Snapshot BEFORE mutating, so undo can restore the original topic.
    let moves: Vec<serde_json::Value> = normalized
        .iter()
        .flat_map(|(target, ids, _)| {
            ids.iter().map(move |id| {
                serde_json::json!({ "memory_id": id, "target_topic": target })
            })
        })
        .collect();

    let snapshot = serde_json::json!({
        "action": "split",
        "original_topic": original_topic,
        "sub_topics": normalized
            .iter()
            .map(|(n, ids, r)| serde_json::json!({
                "name": n,
                "member_ids": ids,
                "reason": r,
            }))
            .collect::<Vec<_>>(),
        "moves": moves,
    });
    history::record("split", snapshot)?;

    // Ensure sub-topics exist.
    for (name, _, _) in &normalized {
        topics::ensure(name, None, None)?;
    }

    // Reassign each member.
    let mut total_moved = 0usize;
    let by_id: std::collections::HashMap<&str, &memories::Memory> =
        current_members.iter().map(|m| (m.id.as_str(), m)).collect();

    for (target, ids, _) in &normalized {
        for id in ids {
            if let Some(m) = by_id.get(id.as_str()) {
                if m.topic.as_deref() == Some(target.as_str()) {
                    continue; // staying in original (target == original_topic case)
                }
                memories::update(&m.id, &m.title, &m.description, &m.content, Some(target))?;
                total_moved += 1;
            }
        }
    }

    if total_moved == 0 {
        return Ok(None);
    }

    // If the original topic is now empty (every member moved elsewhere), remove it.
    let remaining = memories::list_by_topic(original_topic)?;
    if remaining.is_empty() {
        let _ = topics::delete_empty(original_topic);
    }

    // Reset size+threshold tracking for each new sub-topic so its own growth
    // curve starts fresh — otherwise a new sub-topic would inherit the
    // original's threshold and immediately qualify for re-evaluation.
    let current_threshold = load_split_threshold();
    for (name, _, _) in &normalized {
        if name != original_topic {
            let sub_size = memories::list_by_topic(name)?.len();
            record_split_evaluation(name, sub_size, current_threshold);
        }
    }

    let summary = format!(
        "{} → {} ({} memories)",
        original_topic,
        normalized
            .iter()
            .map(|(n, _, _)| n.clone())
            .collect::<Vec<_>>()
            .join("+"),
        total_moved
    );
    Ok(Some(summary))
}

/// Classify all untopiced memories in batches.
pub async fn classify_untopiced(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
) -> Result<(), String> {
    let untopiced = memories::list_untopiced()?;
    if untopiced.is_empty() {
        return Ok(());
    }

    let existing_topics: Vec<String> =
        topics::list_all()?.into_iter().map(|t| t.name).collect();

    let total_batches = untopiced.chunks(CLASSIFY_BATCH_SIZE).count();
    for (i, chunk) in untopiced.chunks(CLASSIFY_BATCH_SIZE).enumerate() {
        emit(
            handle,
            "classify",
            format!("Classifying {} memories", chunk.len()),
            i,
            total_batches,
        );
        match classify_batch(client, chunk, &existing_topics).await {
            Ok(assignments) => {
                apply_classifications(&assignments, &existing_topics, report)?;
            }
            Err(e) => {
                report
                    .errors
                    .push(format!("classify batch: {}", e));
            }
        }
    }

    Ok(())
}

async fn classify_batch(
    client: &ClaudeClient,
    batch: &[memories::Memory],
    existing_topics: &[String],
) -> Result<Vec<Assignment>, String> {
    let mut prompt = String::new();
    if !existing_topics.is_empty() {
        prompt.push_str("Existing topics: ");
        prompt.push_str(&existing_topics.join(", "));
        prompt.push_str("\n\n");
    }
    prompt.push_str("Classify these memories:\n\n");

    for m in batch {
        prompt.push_str(&format!("[id={}]\n", m.id));
        prompt.push_str(&format!("title: {}\n", m.title));
        if !m.description.is_empty() {
            prompt.push_str(&format!("description: {}\n", m.description));
        }
        if let Some(t) = &m.memory_type {
            prompt.push_str(&format!("type: {}\n", t));
        }
        let content_preview = truncate(&m.content, CLASSIFY_MAX_CONTENT);
        prompt.push_str(&format!("content: {}\n\n", content_preview));
    }

    let response = client.analyze(CLASSIFY_SYSTEM, &prompt).await?;
    let json = extract_json(&response.text);
    let parsed: AiClassifyResponse = serde_json::from_str(json)
        .map_err(|e| format!("parse classify response: {} (raw: {})", e, truncate(json, 200)))?;

    Ok(parsed.assignments)
}

fn apply_classifications(
    assignments: &[Assignment],
    existing_topics: &[String],
    report: &mut OrganizerReport,
) -> Result<(), String> {
    for a in assignments {
        // Ensure topic exists
        let topic_name = normalize_topic(&a.topic);
        if topic_name.is_empty() {
            continue;
        }

        if !existing_topics.contains(&topic_name)
            && !report.new_topics_created.contains(&topic_name)
        {
            topics::ensure(&topic_name, None, None)?;
            report.new_topics_created.push(topic_name.clone());
        }

        // Get current memory to preserve title/description/content
        if let Some(m) = memories::get(&a.id)? {
            memories::update(&m.id, &m.title, &m.description, &m.content, Some(&topic_name))?;
            report.classified_count += 1;
        }
    }
    Ok(())
}

/// Cluster the whole store and send only those groups to the LLM.
/// This is the Update 2 path: paraphrases that landed in different topics
/// are visible here. Falls back to lexical Jaccard when embeddings are cold.
async fn dedup_storewide(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
) -> Result<(), String> {
    let all = memories::list_all()?;
    let live: Vec<_> = all
        .into_iter()
        .filter(|m| m.archived_at.is_none())
        .collect();
    if live.len() < DEDUP_MIN_TOPIC_SIZE {
        return Ok(());
    }

    let clusters = dedup::cluster_storewide(&live);
    if clusters.is_empty() {
        return Ok(());
    }

    let by_id: std::collections::HashMap<String, memories::Memory> =
        live.into_iter().map(|m| (m.id.clone(), m)).collect();

    let total = clusters.len();
    for (i, cluster) in clusters.into_iter().enumerate() {
        let mems: Vec<memories::Memory> = cluster
            .iter()
            .filter_map(|c| by_id.get(&c.id).cloned())
            .collect();
        if mems.len() < 2 {
            continue;
        }
        emit(
            handle,
            "dedup",
            format!("Deduping store-wide cluster of {}", mems.len()),
            i,
            total,
        );
        match dedup_batch(client, &mems).await {
            Ok(merges) => {
                for merge in merges {
                    let topic = mems
                        .first()
                        .and_then(|m| m.topic.clone())
                        .unwrap_or_else(|| "untopiced".to_string());
                    match apply_merge(&merge, &topic) {
                        Ok(()) => report.merged_count += 1,
                        Err(e) => report
                            .errors
                            .push(format!("apply storewide merge: {}", e)),
                    }
                }
            }
            Err(e) => report.errors.push(format!("dedup storewide cluster: {}", e)),
        }
    }
    Ok(())
}

/// Dedup only topics that have memories created/updated since `since_ts`.
async fn dedup_changed_topics(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
    since_ts: i64,
) -> Result<(), String> {
    let changed_topics = memories::list_topics_changed_since(since_ts)?;
    if changed_topics.is_empty() {
        return Ok(());
    }

    let total = changed_topics.len();
    for (i, topic_name) in changed_topics.into_iter().enumerate() {
        let mems = memories::list_live_by_topic(&topic_name)?;
        if mems.len() < DEDUP_MIN_TOPIC_SIZE {
            continue;
        }

        emit(
            handle,
            "dedup",
            format!("Deduping topic '{}'", topic_name),
            i,
            total,
        );
        match dedup_batch(client, &mems).await {
            Ok(merges) => {
                for merge in merges {
                    match apply_merge(&merge, &topic_name) {
                        Ok(()) => report.merged_count += 1,
                        Err(e) => report
                            .errors
                            .push(format!("apply merge in {}: {}", topic_name, e)),
                    }
                }
            }
            Err(e) => report.errors.push(format!("dedup {}: {}", topic_name, e)),
        }
    }
    Ok(())
}

async fn dedup_batch(
    client: &ClaudeClient,
    batch: &[memories::Memory],
) -> Result<Vec<Merge>, String> {
    let verdicts = snapshots::verdicts()?;
    let batch = snapshot_cleanup::excluding_snapshots(batch, &verdicts);
    if batch.len() < 2 {
        return Ok(Vec::new());
    }

    let mut prompt = String::new();
    prompt.push_str(
        "These memories look similar (they may be in different topics). Identify near-duplicates:\n\n",
    );

    for m in &batch {
        prompt.push_str(&format!("[id={}]\n", m.id));
        prompt.push_str(&format!("title: {}\n", m.title));
        prompt.push_str(&format!("project: {}\n", m.project.as_deref().unwrap_or("global")));
        if !m.description.is_empty() {
            prompt.push_str(&format!("description: {}\n", m.description));
        }
        let content_preview = truncate(&m.content, DEDUP_MAX_CONTENT);
        prompt.push_str(&format!("content: {}\n\n", content_preview));
    }

    let response = client.analyze(DEDUP_SYSTEM, &prompt).await?;
    let json = extract_json(&response.text);
    let parsed: AiDedupResponse = serde_json::from_str(json)
        .map_err(|e| format!("parse dedup response: {} (raw: {})", e, truncate(json, 200)))?;

    let project_of: std::collections::HashMap<&str, Option<&str>> =
        batch.iter().map(|m| (m.id.as_str(), m.project.as_deref())).collect();
    Ok(parsed
        .merges
        .into_iter()
        .filter(|merge| {
            let projects: Vec<Option<&str>> = merge
                .source_ids
                .iter()
                .filter_map(|id| project_of.get(id.as_str()).copied())
                .collect();
            dedup::merge_projects_compatible(&projects)
        })
        .collect())
}

fn apply_merge(merge: &Merge, topic: &str) -> Result<(), String> {
    // Validate that all source ids exist
    let mut source_memories = Vec::new();
    for id in &merge.source_ids {
        if let Some(m) = memories::get(id)? {
            source_memories.push(m);
        }
    }
    if source_memories.len() < 2 {
        return Err("merge requires at least 2 source memories".to_string());
    }
    for m in &source_memories {
        if snapshots::is_snapshot(&m.id)? {
            return Err(format!("merge refused: {} is a status snapshot", m.id));
        }
    }

    let types: Vec<Option<&str>> = source_memories
        .iter()
        .map(|m| m.memory_type.as_deref())
        .collect();
    let projects: Vec<Option<&str>> = source_memories
        .iter()
        .map(|m| m.project.as_deref())
        .collect();
    if !dedup::merge_types_compatible(&types) {
        return Err("merge refused: incompatible memory types".to_string());
    }
    if !dedup::merge_projects_compatible(&projects) {
        return Err(
            "merge refused: different projects — opposite repo rules must stay separate"
                .to_string(),
        );
    }
    let memory_type = dedup::merge_memory_type(&types);
    let shared_project = dedup::merge_project(&projects);

    // Snapshot originals for undo BEFORE any destructive op
    let snapshot = serde_json::json!({
        "action": "merge",
        "topic": topic,
        "originals": source_memories,
        "merged_title": merge.merged_title,
    });
    history::record("merge", snapshot)?;

    // Insert the merged memory. Ordering: insert first, then delete sources.
    // If this errors halfway, we can still recover from the history log.
    memories::insert(memories::NewMemory {
        title: merge.merged_title.clone(),
        description: merge.merged_description.clone(),
        content: merge.merged_content.clone(),
        memory_type,
        topic: Some(topic.to_string()),
        source: Some("auto_merged".to_string()),
        project: shared_project,
    })?;

    // Delete originals
    for m in &source_memories {
        memories::delete(&m.id)?;
    }

    Ok(())
}

/// Undo the most recent merge by restoring the source memories and deleting the merged one.
pub fn undo_last() -> Result<String, String> {
    let entry = history::get_most_recent()?.ok_or_else(|| "no history".to_string())?;

    let snapshot: serde_json::Value = serde_json::from_str(&entry.snapshot)
        .map_err(|e| format!("parse snapshot: {}", e))?;

    let action = snapshot
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    match action {
        "merge" => undo_merge(&snapshot, &entry)?,
        "consolidate" => undo_consolidate(&snapshot)?,
        "relate" => undo_relate(&snapshot)?,
        "split" => undo_split(&snapshot)?,
        "archive" => undo_archive(&snapshot)?,
        "abstract" => episodic::undo(&snapshot)?,
        _ => return Err(format!("unknown action: {}", action)),
    };

    history::delete_entry(entry.id)?;
    Ok(format!("Undid: {}", action))
}

fn undo_archive(snapshot: &serde_json::Value) -> Result<(), String> {
    let field = |k: &str| snapshot.get(k).and_then(|v| v.as_str());
    let memory_id = field("memory_id").ok_or("archive snapshot has no memory_id")?;
    memories::unarchive(memory_id)?;

    let resolved_conflict = field("reason") == Some("conflict_resolved");
    if resolved_conflict {
        if let Some(kept) = field("superseded_by") {
            edges::delete_between(kept, memory_id, "supersedes")?;
            edges::insert(kept, memory_id, "contradicts", 0.5, field("origin").unwrap_or("user_resolved"))?;
        }
    }
    if field("reason") == Some("snapshot") {
        snapshots::set_verdict(memory_id, snapshots::KEPT)?;
    }
    if let Some(proposal_id) = field("dream_proposal_id") {
        if resolved_conflict {
            dreams::reopen_conflict(proposal_id)?;
        } else {
            dreams::set_status(proposal_id, "pending")?;
        }
    }
    Ok(())
}

/// Undo a topic consolidation by re-assigning memories back to their original topics.
fn undo_consolidate(snapshot: &serde_json::Value) -> Result<(), String> {
    let affected = snapshot
        .get("affected")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "snapshot missing affected list".to_string())?;

    for entry in affected {
        let source_topic = entry
            .get("source_topic")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let memory_id = entry
            .get("memory_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if source_topic.is_empty() || memory_id.is_empty() {
            continue;
        }

        // Ensure the source topic exists (it may have been deleted when emptied)
        topics::ensure(source_topic, None, None)?;

        // Re-assign the memory
        if let Some(m) = memories::get(memory_id)? {
            memories::update(&m.id, &m.title, &m.description, &m.content, Some(source_topic))?;
        }
    }

    Ok(())
}

fn undo_merge(
    snapshot: &serde_json::Value,
    _entry: &history::HistoryEntry,
) -> Result<(), String> {
    let originals = snapshot
        .get("originals")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "snapshot missing originals".to_string())?;

    let merged_title = snapshot
        .get("merged_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Delete the merged memory (find by title — not perfect but works for recent undo)
    if !merged_title.is_empty() {
        let all = memories::list_all()?;
        for m in all {
            if m.title == merged_title && m.source.as_deref() == Some("auto_merged") {
                let _ = memories::delete(&m.id);
                break;
            }
        }
    }

    // Re-insert the originals
    for orig in originals {
        let title = orig
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Restored")
            .to_string();
        let description = orig
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let content = orig
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let topic = orig.get("topic").and_then(|v| v.as_str()).map(String::from);
        let memory_type = orig
            .get("memory_type")
            .and_then(|v| v.as_str())
            .map(String::from);
        let project = orig.get("project").and_then(|v| v.as_str()).map(String::from);

        let _ = memories::insert(memories::NewMemory {
            title,
            description,
            content,
            memory_type,
            topic,
            source: Some("restored_by_undo".to_string()),
            project,
        });
    }

    Ok(())
}

/// Undo a split by moving every affected memory back to the original topic
/// and removing any sub-topics that were created and are now empty.
fn undo_split(snapshot: &serde_json::Value) -> Result<(), String> {
    let original_topic = snapshot
        .get("original_topic")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "snapshot missing original_topic".to_string())?;

    let moves = snapshot
        .get("moves")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "snapshot missing moves".to_string())?;

    // Ensure the original topic exists again (it may have been removed when emptied).
    topics::ensure(original_topic, None, None)?;

    let mut touched_sub_topics: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    for entry in moves {
        let memory_id = entry
            .get("memory_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let target_topic = entry
            .get("target_topic")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if memory_id.is_empty() {
            continue;
        }

        if !target_topic.is_empty() && target_topic != original_topic {
            touched_sub_topics.insert(target_topic.to_string());
        }

        if let Some(m) = memories::get(memory_id)? {
            memories::update(
                &m.id,
                &m.title,
                &m.description,
                &m.content,
                Some(original_topic),
            )?;
        }
    }

    // Drop any sub-topics the split created that are now empty.
    for sub in touched_sub_topics {
        let remaining = memories::list_by_topic(&sub)?;
        if remaining.is_empty() {
            let _ = topics::delete_empty(&sub);
        }
    }

    // Restore the original's size+threshold tracker so the split phase doesn't
    // immediately re-propose the same split on the next pass.
    let current_size = memories::list_by_topic(original_topic)?.len();
    record_split_evaluation(original_topic, current_size, load_split_threshold());

    Ok(())
}

/// Undo a relate pass by removing the edges that were created.
fn undo_relate(snapshot: &serde_json::Value) -> Result<(), String> {
    let ai_edges = snapshot
        .get("edges")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "snapshot missing edges list".to_string())?;

    for edge_val in ai_edges {
        let source_id = edge_val.get("source_id").and_then(|v| v.as_str()).unwrap_or("");
        let target_id = edge_val.get("target_id").and_then(|v| v.as_str()).unwrap_or("");
        let edge_type = edge_val.get("edge_type").and_then(|v| v.as_str()).unwrap_or("");

        if source_id.is_empty() || target_id.is_empty() || edge_type.is_empty() {
            continue;
        }

        // Delete the specific edge by its unique constraint fields
        let _ = crate::store::with_conn(|conn| {
            conn.execute(
                "DELETE FROM memory_edges WHERE source_id = ?1 AND target_id = ?2 AND edge_type = ?3 AND source_origin = 'ai_discovered'",
                rusqlite::params![source_id, target_id, edge_type],
            )
            .map_err(|e| format!("undo relate edge: {}", e))?;
            Ok(())
        });
    }

    Ok(())
}

/// Initial full relate pass — runs once to seed the graph across all topics.
async fn relate_all_topics(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
) -> Result<(), String> {
    let all_topics = topics::list_all()?;

    let total = all_topics.len();
    for (i, topic) in all_topics.iter().enumerate() {
        let mems = memories::list_live_by_topic(&topic.name)?;
        if mems.len() < 2 {
            continue;
        }

        emit(
            handle,
            "relate",
            format!("Relating memories in '{}'", topic.name),
            i,
            total,
        );
        for chunk in mems.chunks(RELATE_BATCH_SIZE) {
            match relate_batch(client, chunk).await {
                Ok(ai_edges) => {
                    if !ai_edges.is_empty() {
                        apply_discovered_edges(&ai_edges, &topic.name, report)?;
                    }
                }
                Err(e) => report.errors.push(format!("relate {}: {}", topic.name, e)),
            }
        }
    }

    Ok(())
}

/// Discover relationships within every topic that gained or changed a member
/// since the last pass, including memories saved with an explicit topic.
async fn relate_changed_topics(
    handle: Option<&AppHandle>,
    client: &ClaudeClient,
    report: &mut OrganizerReport,
    since_ts: i64,
) -> Result<(), String> {
    let topics_to_relate = memories::list_topics_changed_since(since_ts)?;

    let total = topics_to_relate.len();
    for (i, topic_name) in topics_to_relate.iter().enumerate() {
        let mems = memories::list_live_by_topic(topic_name)?;
        if mems.len() < 2 {
            continue;
        }

        emit(
            handle,
            "relate",
            format!("Relating memories in '{}'", topic_name),
            i,
            total,
        );
        // Process in batches
        for chunk in mems.chunks(RELATE_BATCH_SIZE) {
            match relate_batch(client, chunk).await {
                Ok(ai_edges) => {
                    if !ai_edges.is_empty() {
                        apply_discovered_edges(&ai_edges, topic_name, report)?;
                    }
                }
                Err(e) => report.errors.push(format!("relate {}: {}", topic_name, e)),
            }
        }
    }

    Ok(())
}

async fn relate_batch(
    client: &ClaudeClient,
    batch: &[memories::Memory],
) -> Result<Vec<AiEdge>, String> {
    let mut prompt = String::new();
    prompt.push_str("Identify relationships between these memories:\n\n");

    for m in batch {
        prompt.push_str(&format!("[id={}]\n", m.id));
        prompt.push_str(&format!("title: {}\n", m.title));
        if !m.description.is_empty() {
            prompt.push_str(&format!("description: {}\n", m.description));
        }
        let content_preview = truncate(&m.content, RELATE_MAX_CONTENT);
        prompt.push_str(&format!("content: {}\n\n", content_preview));
    }

    let response = client.analyze(RELATE_SYSTEM, &prompt).await?;
    let json = extract_json(&response.text);
    let parsed: AiRelateResponse = serde_json::from_str(json)
        .map_err(|e| format!("parse relate response: {} (raw: {})", e, truncate(json, 200)))?;

    Ok(parsed.edges)
}

fn apply_discovered_edges(
    ai_edges: &[AiEdge],
    topic: &str,
    report: &mut OrganizerReport,
) -> Result<(), String> {
    // Snapshot before applying (for undo)
    let snapshot = serde_json::json!({
        "action": "relate",
        "topic": topic,
        "edges": ai_edges,
    });
    history::record("relate", snapshot)?;

    let valid_types = ["relates-to", "supersedes", "depends-on", "contradicts"];

    for ai_edge in ai_edges {
        let edge_type = ai_edge.edge_type.trim().to_lowercase();
        if !valid_types.contains(&edge_type.as_str()) {
            continue;
        }

        // Verify both memories exist (and keep them for the supersede check below)
        let source = memories::get(&ai_edge.source_id)?;
        let target = memories::get(&ai_edge.target_id)?;
        let (source, target) = match (source, target) {
            (Some(s), Some(t)) => (s, t),
            _ => continue,
        };

        match edges::insert(
            &ai_edge.source_id,
            &ai_edge.target_id,
            &edge_type,
            0.5,
            "ai_discovered",
        ) {
            Ok(_) => report.edges_created += 1,
            Err(e) => report.errors.push(format!("edge insert: {}", e)),
        }

        // Prune-on-supersede: a `supersedes` edge means `source` replaces the now
        // outdated `target`. Archive the target so recall stops returning the
        // stale version alongside the correction. Reversible (archived, not
        // deleted) and recorded to history for undo.
        //
        // Gated to same-project supersedes as a false-positive guard: the relate
        // pass runs per-topic (so both already share `topic`), and requiring the
        // same project too means we only auto-archive when the two memories are
        // near-certainly the same fact evolved — not a loose cross-context link
        // the model happened to label "supersedes".
        if edge_type == "supersedes" && source.project == target.project {
            match memories::archive(&target.id) {
                Ok(true) => {
                    report.archived_count += 1;
                    let _ = history::record(
                        "archive",
                        serde_json::json!({
                            "action": "archive",
                            "reason": "superseded",
                            "memory_id": target.id,
                            "superseded_by": source.id,
                            "topic": topic,
                        }),
                    );
                }
                Ok(false) => {}
                Err(e) => report.errors.push(format!("archive superseded: {}", e)),
            }
        }
    }

    Ok(())
}

/// Settles what it can, then counts every contradiction left for the user, even
/// when settling stopped partway.
fn settle_and_count_conflicts(report: &mut OrganizerReport) {
    if let Err(e) = settle_conflicts(report) {
        report.errors.push(format!("conflicts: {}", e));
    }
    if let Ok(n) = dreams::pending_conflict_count() {
        report.conflicts_waiting = n as usize;
    }
}

/// Settle every live `contradicts` pair by rule where one decides it, and
/// queue only the rest for the user. Pairs the user already answered, and
/// conflicts reopened by an undo, are left alone.
fn settle_conflicts(report: &mut OrganizerReport) -> Result<(), String> {
    for edge in edges::list_by_type("contradicts")? {
        let (a, b) = match (memories::get(&edge.source_id)?, memories::get(&edge.target_id)?) {
            (Some(a), Some(b)) if a.archived_at.is_none() && b.archived_at.is_none() => (a, b),
            _ => continue,
        };
        let existing = dreams::find_conflict(&a.id, &b.id)?;
        let open = match &existing {
            None => None,
            Some(p) if p.status == "pending" && p.description != dreams::CONFLICT_REOPENED => Some(p.id.clone()),
            Some(_) => continue,
        };

        let verdict = ranking::conflict_verdict(
            (a.memory_type.as_deref(), a.project.as_deref(), a.created_at),
            (b.memory_type.as_deref(), b.project.as_deref(), b.created_at),
        );
        match verdict {
            ranking::ConflictVerdict::Unrelated => {
                edges::delete_between(&a.id, &b.id, "contradicts")?;
                if let Some(id) = open {
                    dreams::set_status(&id, "dismissed")?;
                }
                report.conflicts_dropped += 1;
            }
            ranking::ConflictVerdict::Keep(i) => {
                let id = match open {
                    Some(id) => id,
                    None => save_conflict_proposal(&a, &b, "Settled by rule: the newer memory was kept.")?,
                };
                let keep = if i == 0 { &a.id } else { &b.id };
                resolve_conflict_as(&id, keep, "auto_resolved")?;
                report.conflicts_auto_resolved += 1;
            }
            ranking::ConflictVerdict::Ask => {
                if open.is_none() {
                    save_conflict_proposal(
                        &a,
                        &b,
                        "A newer note disputes an older standing rule, so this needs your call.",
                    )?;
                    report.conflicts_raised += 1;
                }
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct AiConflictCheck {
    real_conflict: bool,
    a_says: String,
    b_says: String,
    disagreement: String,
}

/// Ask Claude what each side of a pending conflict says and whether they truly
/// clash, and store the answer on the proposal for the Dreaming card.
pub async fn explain_pending_conflicts(client: &ClaudeClient) -> Result<usize, String> {
    let mut explained = 0;
    for proposal in dreams::unexplained_conflicts()? {
        let (Some(a_id), Some(b_id)) = (&proposal.related_memory_id, &proposal.target_memory_id) else {
            continue;
        };
        let (Some(a), Some(b)) = (memories::get(a_id)?, memories::get(b_id)?) else {
            continue;
        };
        let describe = |label: &str, m: &memories::Memory| {
            format!(
                "Memory {}:\ntitle: {}\nkind: {}\nproject: {}\ndescription: {}\ncontent: {}\n\n",
                label,
                m.title,
                m.memory_type.as_deref().unwrap_or("unknown"),
                m.project.as_deref().unwrap_or("global"),
                m.description,
                truncate(&m.content, CONFLICT_CHECK_MAX_CONTENT),
            )
        };
        let prompt = format!("{}{}", describe("A", &a), describe("B", &b));
        let response = client.analyze(CONFLICT_CHECK_SYSTEM, &prompt).await?;
        let json = extract_json(&response.text);
        let check: AiConflictCheck = serde_json::from_str(json)
            .map_err(|e| format!("parse conflict check: {} (raw: {})", e, truncate(json, 200)))?;
        let stored = serde_json::json!({
            "real_conflict": check.real_conflict,
            "disagreement": check.disagreement,
            "says": { a.id.clone(): check.a_says, b.id.clone(): check.b_says },
        });
        dreams::set_content(&proposal.id, &stored.to_string())?;
        explained += 1;
    }
    Ok(explained)
}

fn save_conflict_proposal(
    a: &memories::Memory,
    b: &memories::Memory,
    reasoning: &str,
) -> Result<String, String> {
    let id = uuid::Uuid::new_v4().to_string();
    dreams::save_proposal(&dreams::DreamProposal {
        id: id.clone(),
        proposal_type: "conflict".to_string(),
        title: format!("{} ⟷ {}", a.title, b.title),
        content: String::new(),
        description: String::new(),
        memory_type: a.memory_type.clone().unwrap_or_else(|| "project".to_string()),
        reasoning: reasoning.to_string(),
        target_memory_id: Some(b.id.clone()),
        related_memory_id: Some(a.id.clone()),
        source_ids: Vec::new(),
        status: "pending".to_string(),
        created_at: dreams::now(),
    })?;
    Ok(id)
}

/// Keep `keep_id` from a conflict proposal: the other side is archived and
/// linked as superseded, and the `contradicts` edge between them is dropped.
pub fn resolve_conflict(proposal_id: &str, keep_id: &str) -> Result<(), String> {
    resolve_conflict_as(proposal_id, keep_id, "user_resolved")
}

fn resolve_conflict_as(proposal_id: &str, keep_id: &str, origin: &str) -> Result<(), String> {
    let proposal = dreams::get(proposal_id)?
        .ok_or_else(|| format!("dream proposal not found: {}", proposal_id))?;
    if proposal.proposal_type != "conflict" {
        return Err(format!("proposal {} is not a conflict", proposal_id));
    }
    if proposal.status != "pending" {
        return Err("this contradiction has already been settled".to_string());
    }
    let drop_id = match (proposal.target_memory_id, proposal.related_memory_id) {
        (Some(a), Some(b)) if a == keep_id => b,
        (Some(a), Some(b)) if b == keep_id => a,
        _ => return Err(format!("{} is not part of conflict {}", keep_id, proposal_id)),
    };
    match memories::get(keep_id)? {
        Some(m) if m.archived_at.is_none() => {}
        _ => return Err("the memory you chose to keep is no longer active".to_string()),
    }

    edges::insert(keep_id, &drop_id, "supersedes", 0.95, origin)?;
    edges::delete_between(keep_id, &drop_id, "contradicts")?;
    memories::archive(&drop_id)?;
    history::record(
        "archive",
        serde_json::json!({
            "action": "archive",
            "reason": "conflict_resolved",
            "memory_id": drop_id,
            "superseded_by": keep_id,
            "dream_proposal_id": proposal_id,
            "origin": origin,
        }),
    )?;
    dreams::set_status(proposal_id, "applied")
}

fn normalize_topic(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

fn json_error_excerpt(json: &str, err: &serde_json::Error) -> String {
    let line = json.lines().nth(err.line().saturating_sub(1)).unwrap_or("");
    let chars: Vec<char> = line.chars().collect();
    let at = err.column().saturating_sub(1).min(chars.len());
    let start = at.saturating_sub(120);
    let end = (at + 40).min(chars.len());
    chars[start..end].iter().collect()
}

fn extract_json(text: &str) -> &str {
    let trimmed = text.trim();

    // Strip ```json fences
    if let Some(start) = trimmed.find("```json") {
        let after = &trimmed[start + 7..];
        if let Some(end) = after.find("```") {
            return after[..end].trim();
        }
    }
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let after = if let Some(nl) = after.find('\n') {
            &after[nl + 1..]
        } else {
            after
        };
        if let Some(end) = after.find("```") {
            return after[..end].trim();
        }
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_guard_is_exclusive_and_releases_on_drop() {
        assert!(!is_running());

        let first = RunGuard::acquire().expect("first acquire should succeed");
        assert!(is_running());
        // A second pass (tray timer firing while Organize is mid-run) must be
        // refused rather than doubling up on `claude` CLI calls.
        assert!(RunGuard::acquire().is_none());

        drop(first);
        assert!(!is_running());
        assert!(RunGuard::acquire().is_some());
    }

    #[test]
    fn test_normalize_topic() {
        assert_eq!(normalize_topic("Deployment"), "deployment");
        assert_eq!(normalize_topic("  User Profile  "), "user-profile");
        assert_eq!(normalize_topic("api/design"), "api-design");
        assert_eq!(normalize_topic("--kebab--case--"), "kebab--case");
    }

    #[test]
    fn test_extract_json_plain() {
        assert_eq!(extract_json(r#"{"foo": 1}"#), r#"{"foo": 1}"#);
    }

    #[test]
    fn test_extract_json_fenced() {
        let input = "```json\n{\"foo\": 1}\n```";
        assert_eq!(extract_json(input), r#"{"foo": 1}"#);
    }

    #[test]
    fn test_extract_json_plain_fence() {
        let input = "```\n{\"foo\": 1}\n```";
        assert_eq!(extract_json(input), r#"{"foo": 1}"#);
    }

    #[test]
    fn test_split_response_no_split() {
        let raw = r#"{"split": false, "reason": "coherent"}"#;
        let parsed: AiSplitResponse = serde_json::from_str(raw).unwrap();
        assert!(!parsed.split);
        assert_eq!(parsed.reason, "coherent");
        assert!(parsed.sub_topics.is_empty());
    }

    #[test]
    fn test_split_response_with_sub_topics() {
        let raw = r#"{
            "split": true,
            "sub_topics": [
                {"name": "kubernetes", "member_ids": ["a", "b", "c"], "reason": "k8s-specific"},
                {"name": "kamal", "member_ids": ["d", "e", "f"], "reason": "kamal-specific"}
            ]
        }"#;
        let parsed: AiSplitResponse = serde_json::from_str(raw).unwrap();
        assert!(parsed.split);
        assert_eq!(parsed.sub_topics.len(), 2);
        assert_eq!(parsed.sub_topics[0].name, "kubernetes");
        assert_eq!(parsed.sub_topics[0].member_ids.len(), 3);
    }

    #[test]
    fn test_growth_guard_math() {
        // With ratio 1.3: last=10 means re-evaluate at 13+; last=15 means re-evaluate at 20+.
        let ratio = SPLIT_GROWTH_RATIO;
        assert!(10.0 * ratio <= 13.0);
        assert!(15.0 * ratio <= 20.0);
        assert!(15.0 * ratio > 19.0); // 19 is NOT enough growth from 15
    }

    // ── should_reevaluate_split logic (pure, using fake settings via closures) ──
    // We test the decision logic by verifying the three code paths directly.

    /// Simulates the decision logic of should_reevaluate_split without hitting SQLite.
    fn reevaluate_decision(
        last_size: usize,
        last_threshold: Option<usize>, // None = key absent (default 0)
        current_size: usize,
        current_threshold: usize,
    ) -> bool {
        if last_size == 0 {
            return true; // never evaluated
        }

        let lt = last_threshold.unwrap_or(0); // mirrors settings::get default "0"
        if current_threshold < lt {
            return true; // threshold was lowered
        }

        current_size as f64 >= (last_size as f64) * SPLIT_GROWTH_RATIO
    }

    #[test]
    fn test_reevaluate_never_evaluated() {
        // last_size == 0 means first time — always evaluate.
        assert!(reevaluate_decision(0, None, 20, 15));
        assert!(reevaluate_decision(0, Some(0), 5, 8));
    }

    #[test]
    fn test_reevaluate_growth_guard_blocks() {
        // Evaluated at 20, current 22 — 22 < 20*1.3=26, should NOT re-evaluate.
        assert!(!reevaluate_decision(20, Some(15), 22, 15));
    }

    #[test]
    fn test_reevaluate_growth_guard_passes() {
        // Evaluated at 20, current 26 — 26 >= 20*1.3=26, SHOULD re-evaluate.
        assert!(reevaluate_decision(20, Some(15), 26, 15));
    }

    #[test]
    fn test_reevaluate_threshold_lowered_forces_reeval() {
        // Evaluated at threshold=15. User lowers to 8. Force re-evaluation.
        assert!(reevaluate_decision(20, Some(15), 22, 8));
        assert!(reevaluate_decision(10, Some(12), 11, 5));
    }

    #[test]
    fn test_reevaluate_threshold_raised_uses_growth_guard() {
        // Threshold raised from 8 to 15. Growth guard still applies.
        // Evaluated at 10, current 12 — 12 < 10*1.3=13, should NOT re-evaluate.
        assert!(!reevaluate_decision(10, Some(8), 12, 15));
        // But at 13 (>= 10*1.3) it would.
        assert!(reevaluate_decision(10, Some(8), 13, 15));
    }

    #[test]
    fn test_reevaluate_legacy_no_threshold_key() {
        // Topics evaluated before v0.3.2 have no threshold key (last_threshold=0).
        // current_threshold < 0 is always false for usize → falls through to growth guard.
        assert!(!reevaluate_decision(20, None, 22, 15)); // 22 < 26, blocked
        assert!(reevaluate_decision(20, None, 26, 15));  // 26 >= 26, passes
        // Even if user changes threshold, legacy topics only respond to growth.
        assert!(!reevaluate_decision(20, None, 22, 8));  // threshold lowered but key absent
    }

    #[test]
    fn test_reevaluate_threshold_equal_uses_growth_guard() {
        // Same threshold as last eval — growth guard decides.
        assert!(!reevaluate_decision(15, Some(15), 18, 15)); // 18 < 19.5
        assert!(reevaluate_decision(15, Some(15), 20, 15));  // 20 >= 19.5
    }

    #[test]
    fn conflicts_settle_by_rule_and_only_disputes_reach_the_user() {
        let _store = crate::store::test_store();

        let new = |title: &str, memory_type: &str, project: Option<&str>, created_at: i64| {
            let m = memories::insert(memories::NewMemory {
                title: title.to_string(),
                description: String::new(),
                content: format!("{title} body"),
                memory_type: Some(memory_type.to_string()),
                topic: None,
                source: None,
                project: project.map(str::to_string),
            })
            .unwrap();
            crate::store::with_conn(|c| {
                c.execute("UPDATE memories SET created_at = ?1 WHERE id = ?2", rusqlite::params![created_at, m.id])
                    .map_err(|e| e.to_string())
            })
            .unwrap();
            m
        };
        let contradict = |a: &memories::Memory, b: &memories::Memory| {
            edges::insert(&a.id, &b.id, "contradicts", 0.5, "ai_discovered").unwrap();
        };
        let archived = |m: &memories::Memory| memories::get(&m.id).unwrap().unwrap().archived_at.is_some();
        let settle = || {
            let mut report = OrganizerReport::default();
            settle_and_count_conflicts(&mut report);
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            (
                report.conflicts_auto_resolved,
                report.conflicts_dropped,
                report.conflicts_raised,
                report.conflicts_waiting,
            )
        };
        let edge_types = |m: &memories::Memory| -> Vec<String> {
            edges::list_by_memory(&m.id).unwrap().into_iter().map(|e| e.edge_type).collect()
        };

        let status_of = |a: &memories::Memory, b: &memories::Memory| {
            dreams::find_conflict(&a.id, &b.id).unwrap().unwrap().status
        };

        let backlog_old = new("Cache for an hour", "project", Some("/p/a"), 100);
        let backlog_new = new("Cache for a day", "project", Some("/p/a"), 200);
        contradict(&backlog_old, &backlog_new);
        save_conflict_proposal(&backlog_old, &backlog_new, "raised by an older version").unwrap();

        let kept_a = new("Tabs", "project", Some("/p/a"), 100);
        let kept_b = new("Spaces", "project", Some("/p/a"), 200);
        contradict(&kept_a, &kept_b);
        let kept_id = save_conflict_proposal(&kept_a, &kept_b, "raised by an older version").unwrap();
        dreams::set_status(&kept_id, "dismissed").unwrap();

        let card_a = new("Port 8080", "project", Some("/p/a"), 100);
        let card_b = new("Port 3000", "project", Some("/p/c"), 200);
        contradict(&card_a, &card_b);
        save_conflict_proposal(&card_a, &card_b, "raised by an older version").unwrap();

        let old_note = new("Deploy with kubernetes", "project", None, 100);
        let new_rule = new("Deploy with kamal", "feedback", None, 200);
        contradict(&old_note, &new_rule);

        let here = new("Use pnpm", "project", Some("/p/a"), 100);
        let there = new("Use npm", "project", Some("/p/b"), 200);
        contradict(&here, &there);

        let old_rule = new("Never write to prod", "feedback", None, 100);
        let new_note = new("Write to prod for this fix", "project", None, 200);
        contradict(&old_rule, &new_note);

        let global_rule = new("Ask before docker exec", "feedback", None, 100);
        let local_note = new("Docker allowed for workers", "project", Some("/p/a"), 200);
        contradict(&global_rule, &local_note);

        assert_eq!(settle(), (2, 3, 1, 1));
        assert!(archived(&backlog_old) && !archived(&backlog_new));
        assert_eq!(status_of(&backlog_old, &backlog_new), "applied");
        assert!(!archived(&kept_a) && !archived(&kept_b));
        assert_eq!(status_of(&kept_a, &kept_b), "dismissed");
        assert_eq!(status_of(&card_a, &card_b), "dismissed");
        assert!(edges::list_by_memory(&card_a.id).unwrap().is_empty());
        assert!(archived(&old_note) && !archived(&new_rule));
        assert_eq!(edge_types(&old_note), vec!["supersedes"]);
        assert!(!archived(&here) && !archived(&there));
        assert!(edges::list_by_memory(&here.id).unwrap().is_empty());
        assert!(!archived(&global_rule) && !archived(&local_note));
        assert!(edges::list_by_memory(&local_note.id).unwrap().is_empty());
        assert_eq!(settle(), (0, 0, 0, 1));

        dreams::save_proposals(&[]).unwrap();
        let disputed = dreams::list_pending()
            .unwrap()
            .into_iter()
            .find(|p| p.proposal_type == "conflict")
            .expect("dream run kept the dispute");
        let unexplained: Vec<String> = dreams::unexplained_conflicts().unwrap().into_iter().map(|p| p.id).collect();
        assert_eq!(unexplained, vec![disputed.id.clone()]);
        dreams::set_content(&disputed.id, r#"{"real_conflict":true}"#).unwrap();
        assert!(dreams::unexplained_conflicts().unwrap().is_empty());
        assert!(resolve_conflict(&disputed.id, "not-a-side").is_err());
        resolve_conflict(&disputed.id, &old_rule.id).unwrap();
        assert!(archived(&new_note));
        assert_eq!(edge_types(&new_note), vec!["supersedes"]);
        assert!(resolve_conflict(&disputed.id, &old_rule.id).is_err());

        let gone_a = new("Use yarn", "project", Some("/p/a"), 100);
        let gone_b = new("Use bun", "project", Some("/p/a"), 200);
        contradict(&gone_a, &gone_b);
        save_conflict_proposal(&gone_a, &gone_b, "one side archived elsewhere").unwrap();
        let before = dreams::pending_conflict_count().unwrap();
        memories::archive(&gone_b.id).unwrap();
        assert_eq!(dreams::pending_conflict_count().unwrap(), before - 1);
        assert!(dreams::list_pending().unwrap().iter().all(|p| p.target_memory_id.as_deref() != Some(gone_a.id.as_str())
            && p.related_memory_id.as_deref() != Some(gone_a.id.as_str())));
        memories::unarchive(&gone_b.id).unwrap();
        assert_eq!(dreams::pending_conflict_count().unwrap(), before);
        memories::archive(&gone_b.id).unwrap();

        crate::store::with_conn(|c| c.execute("UPDATE history SET timestamp = 0", []).map_err(|e| e.to_string()))
            .unwrap();
        undo_last().unwrap();
        assert!(!archived(&new_note));
        assert_eq!(edge_types(&new_note), vec!["contradicts"]);
        undo_last().unwrap();
        assert!(!archived(&old_note));
        assert_eq!(edge_types(&old_note), vec!["contradicts"]);
        assert_eq!(dreams::pending_conflict_count().unwrap(), 2);
        assert_eq!(settle(), (0, 0, 0, 2));
        assert!(!archived(&old_note));
    }

    #[test]
    fn merge_refuses_a_confirmed_snapshot_source() {
        let _store = crate::store::test_store();
        let add = |title: &str| {
            memories::insert(memories::NewMemory {
                title: title.to_string(),
                description: String::new(),
                content: format!("{title} body"),
                memory_type: Some("project".to_string()),
                topic: None,
                source: None,
                project: None,
            })
            .unwrap()
        };
        let snap = add("Numbat sync DONE and merged");
        let lesson = add("Numbat sync retries three times");
        snapshots::set_verdict(&snap.id, snapshots::SNAPSHOT).unwrap();

        let merge = Merge {
            source_ids: vec![snap.id.clone(), lesson.id.clone()],
            merged_title: "Numbat sync".to_string(),
            merged_description: String::new(),
            merged_content: "Numbat sync retries three times; done and merged".to_string(),
        };
        assert!(apply_merge(&merge, "numbat").unwrap_err().contains("status snapshot"));
        assert!(memories::get(&snap.id).unwrap().is_some());
        assert!(memories::get(&lesson.id).unwrap().is_some());
    }

    #[test]
    fn cross_project_merge_is_refused_without_a_history_entry() {
        let _store = crate::store::test_store();
        let add = |project: &str| {
            memories::insert(memories::NewMemory {
                title: "Run migrations before deploy".to_string(),
                description: String::new(),
                content: format!("Run migrations before deploying {project}"),
                memory_type: Some("feedback".to_string()),
                topic: None,
                source: None,
                project: Some(project.to_string()),
            })
            .unwrap()
        };
        let here = add("/repo/here");
        let there = add("/repo/there");

        let merge = Merge {
            source_ids: vec![here.id.clone(), there.id.clone()],
            merged_title: "Run migrations before deploy".to_string(),
            merged_description: String::new(),
            merged_content: "Run migrations before deploy".to_string(),
        };
        assert!(apply_merge(&merge, "deployment").unwrap_err().contains("different projects"));
        let recorded = history::list_recent(1000).unwrap();
        assert!(!recorded.iter().any(|e| e.snapshot.contains(&here.id)));
        assert!(memories::get(&here.id).unwrap().is_some());
        assert!(memories::get(&there.id).unwrap().is_some());
    }

    #[test]
    fn json_error_excerpt_points_at_the_failure() {
        let json = r#"{"split": true, "sub_topics": [{"name": "pricing", "member_ids": ["a", "b" ...]}]}"#;
        let err = serde_json::from_str::<AiSplitResponse>(json).err().unwrap();
        assert!(json_error_excerpt(json, &err).ends_with(r#""b" ...]}]}"#));
    }
}
