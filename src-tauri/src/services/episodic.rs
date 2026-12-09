//! Episodic versus semantic memories.
//!
//! An episodic memory records what happened on one ticket, task or day ("I
//! fixed TAF-1452 by rounding per line"). It only helps a session that comes
//! back to that exact ticket, so recall rarely surfaces it. A semantic memory
//! records what is generally true ("duties round per line because customs
//! checks each line"), and a procedural one records how to do something. Both
//! help any later session that touches the subject.
//!
//! Two places use this:
//! - `memory_add` saves an episodic-looking memory but asks the caller to
//!   rewrite it as the lesson and supersede the original.
//! - The organizer groups episodic memories of one project and topic, asks
//!   Claude for the general lessons they share, and raises each as an
//!   "abstract" proposal. Applying one saves the lesson and archives the
//!   episodes it replaces (reversible with Undo).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Deserialize;

use crate::services::snapshot_cleanup::{has_iso_date, has_ticket_key};
use crate::store::{dreams, edges, history, memories, snapshots};

/// Phrases that tell a story about one piece of work rather than state a fact.
/// Matched only in the title and description: the body may legitimately carry
/// the incident as the "Why", or a `Learned from: KEY-1` provenance line.
const NARRATIVE_PHRASES: &[&str] = &[
    "i fixed",
    "i worked on",
    "i changed",
    "i added",
    "i implemented",
    "i updated",
    "i found",
    "we fixed",
    "we changed",
    "we added",
    "we worked on",
    "worked on",
    "this session",
    "this ticket",
    "in this pr",
    "today",
    "yesterday",
];

/// Most groups sent to Claude in one organize pass, largest first, so a large
/// backlog is worked through over several passes at a bounded cost.
pub const MAX_GROUPS_PER_PASS: usize = 8;
/// Most memories in one group's prompt.
pub const MAX_GROUP_SIZE: usize = 20;
pub const MAX_CONTENT: usize = 800;

/// Does this memory's framing (title and description) read as an episode?
pub fn looks_episodic(title: &str, description: &str) -> bool {
    let framing = format!("{} {}", title, description);
    if has_ticket_key(&framing) || has_iso_date(&framing) {
        return true;
    }
    let lower = framing.to_lowercase();
    NARRATIVE_PHRASES.iter().any(|p| contains_phrase(&lower, p))
}

/// Whole-word phrase match, so "today" does not match "todays_rate".
fn contains_phrase(haystack: &str, phrase: &str) -> bool {
    haystack.match_indices(phrase).any(|(i, _)| {
        let before = haystack[..i].chars().next_back();
        let after = haystack[i + phrase.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Appended to `memory_add`'s reply when the saved memory reads as an episode.
pub fn save_nudge(id: &str) -> String {
    format!(
        "\n\nThis reads as an episode: it is framed around one ticket, date or piece of work (\"I fixed X in TAF-1452\"). \
         Would it help in a session that never touches that ticket again? If there is a lasting lesson, \
         call memory_add once more with it rewritten as semantic (what is true: \"Duties round per line, \
         because customs checks each line\") or procedural (how to do it: \"To verify a duty change, run X \
         against fixture Y\"), keep the ticket only as a last line \"Learned from: KEY-123\", and pass \
         supersedes: [\"{}\"]. If it really is only about that one ticket, leave it.",
        id
    )
}

pub const ABSTRACT_SYSTEM: &str = r#"You turn episodic memories from a coding assistant's memory store into general ones.

An EPISODIC memory records what happened on one ticket, task, file or day: "I fixed TAF-1452 by rounding duties per line."
A SEMANTIC memory records what is generally true: "Duties are rounded per line, not per order, because customs checks each line."
A PROCEDURAL memory records how to do something: "To verify a duty change, run the calculator against the EU fixture first."
The test: would this help in a future session that never touches that ticket or task again?

All memories below come from one project and one topic. Your job:
1. Find lessons shared by two or more memories and write ONE general memory that replaces all of them.
2. A single memory that holds a lasting lesson may be rewritten on its own.
3. Keep every concrete detail the lesson needs: file paths, commands, config keys, numbers, the reason. Drop the narrative: who did what, when, on which ticket. Ticket keys go only in a last line "Learned from: KEY-1, KEY-2".
4. Skip a memory that has no lasting lesson (a story about one event), and one that is already general. Do not invent a lesson the memories do not support.
5. Never combine memories that teach different things. Never drop a fact from a source that the new memory would then lose.

For each abstraction:
- "kind": "semantic" or "procedural".
- "memory_type": "project" for a fact about this codebase or how to work on it, "feedback" for a rule about how the assistant should work.
- "title": the lesson itself, short, no ticket key or date.
- "description": one line.
- "content": the full general memory, ending with the "Learned from:" line when tickets were involved.
- "reasoning": the shared lesson, in one sentence.

Respond with ONLY valid JSON (no prose, no markdown fences). If nothing qualifies, return {"abstractions": []}:
{"abstractions": [{"source_ids": ["id1", "id2"], "kind": "semantic", "memory_type": "project", "title": "...", "description": "...", "content": "...", "reasoning": "..."}]}"#;

#[derive(Debug, Deserialize)]
pub struct AbstractResponse {
    #[serde(default)]
    pub abstractions: Vec<Abstraction>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Abstraction {
    pub source_ids: Vec<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub memory_type: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub content: String,
    #[serde(default)]
    pub reasoning: String,
}

/// Live episodic memories not yet reviewed for abstraction, grouped by project
/// and topic, largest groups first. User-profile memories and confirmed status
/// snapshots are left out: snapshots are archived on their own, and a fact
/// about the user is not an episode.
pub fn candidate_groups(
    live: &[memories::Memory],
    snapshot_verdicts: &HashMap<String, String>,
    already_proposed: &HashSet<String>,
) -> Vec<Vec<memories::Memory>> {
    let mut groups: BTreeMap<(String, String), Vec<memories::Memory>> = BTreeMap::new();
    for m in live {
        if m.archived_at.is_some()
            || m.memory_type.as_deref() == Some("user")
            || snapshot_verdicts.get(&m.id).map(String::as_str) == Some(snapshots::SNAPSHOT)
            || already_proposed.contains(&m.id)
            || !looks_episodic(&m.title, &m.description)
        {
            continue;
        }
        let key = (
            m.project.clone().unwrap_or_default(),
            m.topic.clone().unwrap_or_default(),
        );
        groups.entry(key).or_default().push(m.clone());
    }
    let mut out: Vec<Vec<memories::Memory>> = groups
        .into_values()
        .flat_map(|g| g.chunks(MAX_GROUP_SIZE).map(<[_]>::to_vec).collect::<Vec<_>>())
        .collect();
    out.sort_by(|a, b| b.len().cmp(&a.len()));
    out.truncate(MAX_GROUPS_PER_PASS);
    out
}

pub fn group_prompt(group: &[memories::Memory]) -> String {
    let mut prompt = String::from("Find the general lessons in these episodic memories:\n\n");
    for m in group {
        prompt.push_str(&format!("[id={}]\n", m.id));
        prompt.push_str(&format!("type: {}\n", m.memory_type.as_deref().unwrap_or("project")));
        prompt.push_str(&format!("title: {}\n", m.title));
        if !m.description.is_empty() {
            prompt.push_str(&format!("description: {}\n", m.description));
        }
        let content: String = m.content.chars().take(MAX_CONTENT).collect();
        prompt.push_str(&format!("content: {}\n\n", content));
    }
    prompt
}

/// Turn Claude's answer for one group into proposals. Sources outside the group
/// are dropped, a memory is claimed by at most one abstraction, and a result
/// that still reads as an episode is refused.
pub fn to_proposals(group: &[memories::Memory], parsed: AbstractResponse) -> Vec<dreams::DreamProposal> {
    let in_group: HashSet<&str> = group.iter().map(|m| m.id.as_str()).collect();
    let mut claimed: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for a in parsed.abstractions {
        let sources: Vec<String> = a
            .source_ids
            .into_iter()
            .filter(|id| in_group.contains(id.as_str()) && !claimed.contains(id))
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let sources: Vec<String> = sources.into_iter().filter(|id| seen.insert(id.clone())).collect();
        if sources.is_empty() || a.title.trim().is_empty() || a.content.trim().is_empty() {
            continue;
        }
        if looks_episodic(&a.title, &a.description) {
            continue;
        }
        claimed.extend(sources.iter().cloned());

        let memory_type = match a.memory_type.as_str() {
            "feedback" | "reference" => a.memory_type,
            _ => "project".to_string(),
        };
        let kind = if a.kind == "procedural" { "Procedural" } else { "Semantic" };
        let reasoning = if a.reasoning.trim().is_empty() {
            format!("{} lesson drawn from {} episodic memories.", kind, sources.len())
        } else {
            format!("{}: {}", kind, a.reasoning.trim())
        };

        out.push(dreams::DreamProposal {
            id: uuid::Uuid::new_v4().to_string(),
            proposal_type: "abstract".to_string(),
            title: a.title.trim().to_string(),
            content: a.content.trim().to_string(),
            description: a.description.trim().to_string(),
            memory_type,
            reasoning,
            target_memory_id: sources.first().cloned(),
            related_memory_id: None,
            source_ids: sources,
            status: "pending".to_string(),
            created_at: dreams::now(),
        });
    }
    out
}

/// Save the general memory and archive the episodes it replaces. The episodes
/// stay in the store, linked by `supersedes` edges, and Undo brings them back.
pub fn apply(proposal: &dreams::DreamProposal) -> Result<memories::Memory, String> {
    let mut sources = Vec::new();
    for id in &proposal.source_ids {
        if let Some(m) = memories::get(id)? {
            if m.archived_at.is_none() {
                sources.push(m);
            }
        }
    }
    let first = sources
        .first()
        .ok_or("the memories this would replace are already gone")?;
    let projects: Vec<Option<&str>> = sources.iter().map(|m| m.project.as_deref()).collect();
    if !crate::services::dedup::merge_projects_compatible(&projects) {
        return Err("these memories belong to different projects".to_string());
    }

    let memory = memories::insert(memories::NewMemory {
        title: proposal.title.clone(),
        description: proposal.description.clone(),
        content: proposal.content.clone(),
        memory_type: Some(proposal.memory_type.clone()),
        topic: first.topic.clone(),
        source: Some("abstracted".to_string()),
        project: first.project.clone(),
    })?;

    let mut archived = Vec::new();
    for m in &sources {
        if m.id == memory.id {
            continue;
        }
        edges::insert(&memory.id, &m.id, "supersedes", 0.95, "abstracted")?;
        if memories::archive(&m.id)? {
            archived.push(m.id.clone());
        }
    }

    history::record(
        "abstract",
        serde_json::json!({
            "action": "abstract",
            "memory_id": memory.id,
            "archived_ids": archived,
            "dream_proposal_id": proposal.id,
        }),
    )?;
    dreams::set_status(&proposal.id, "applied")?;
    Ok(memory)
}

/// Bring the episodes back, retire the general memory, and put the proposal
/// back in front of the user.
pub fn undo(snapshot: &serde_json::Value) -> Result<(), String> {
    let memory_id = snapshot
        .get("memory_id")
        .and_then(|v| v.as_str())
        .ok_or("abstract snapshot has no memory_id")?;
    let archived: Vec<&str> = snapshot
        .get("archived_ids")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    for id in &archived {
        memories::unarchive(id)?;
        edges::delete_between(memory_id, id, "supersedes")?;
    }
    memories::archive(memory_id)?;
    if let Some(proposal_id) = snapshot.get("dream_proposal_id").and_then(|v| v.as_str()) {
        dreams::set_status(proposal_id, "pending")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_date_and_narrative_framing_reads_as_episodic() {
        assert!(looks_episodic("TAF-1452 duty rounding fix", ""));
        assert!(looks_episodic("Duty rounding", "Worked on the per-line rounding bug"));
        assert!(looks_episodic("Checkout bug (2026-11-03)", ""));
        assert!(looks_episodic("Rounding", "I fixed the rounding in the calculator"));
    }

    #[test]
    fn general_lessons_do_not_read_as_episodic() {
        assert!(!looks_episodic("Duties round per line, not per order", "Customs checks each line"));
        assert!(!looks_episodic("Run the EU fixture before changing duty code", ""));
        assert!(!looks_episodic("todays_rate is cached for an hour", ""));
        assert!(!looks_episodic("Status checks must pass before merge", ""));
    }

    #[test]
    fn provenance_in_the_body_does_not_count() {
        assert!(!looks_episodic("Duties round per line", "Customs checks each line"));
    }

    fn mem(id: &str, title: &str, project: Option<&str>, topic: &str, memory_type: &str) -> memories::Memory {
        memories::Memory {
            id: id.to_string(),
            title: title.to_string(),
            description: String::new(),
            content: format!("{} body", title),
            memory_type: Some(memory_type.to_string()),
            topic: Some(topic.to_string()),
            source: None,
            project: project.map(str::to_string),
            created_at: 0,
            updated_at: 0,
            access_count: 0,
            archived_at: None,
            expires_at: None,
        }
    }

    #[test]
    fn candidates_group_by_project_and_topic_and_skip_reviewed() {
        let live = vec![
            mem("a", "TAF-1 rounding fix", Some("/p/one"), "duties", "project"),
            mem("b", "TAF-2 rounding again", Some("/p/one"), "duties", "project"),
            mem("c", "TAF-3 rounding", Some("/p/two"), "duties", "project"),
            mem("d", "Duties round per line", Some("/p/one"), "duties", "project"),
            mem("e", "TAF-4 user thing", None, "profile", "user"),
            mem("f", "TAF-5 snapshot", Some("/p/one"), "duties", "project"),
            mem("g", "TAF-6 already proposed", Some("/p/one"), "duties", "project"),
        ];
        let verdicts = HashMap::from([("f".to_string(), snapshots::SNAPSHOT.to_string())]);
        let proposed = HashSet::from(["g".to_string()]);
        let groups = candidate_groups(&live, &verdicts, &proposed);
        let ids: Vec<Vec<&str>> = groups.iter().map(|g| g.iter().map(|m| m.id.as_str()).collect()).collect();
        assert_eq!(ids, vec![vec!["a", "b"], vec!["c"]]);
    }

    #[test]
    fn proposals_keep_only_group_sources_and_refuse_episodic_results() {
        let group = vec![
            mem("a", "TAF-1 rounding fix", Some("/p"), "duties", "project"),
            mem("b", "TAF-2 rounding again", Some("/p"), "duties", "project"),
        ];
        let parsed: AbstractResponse = serde_json::from_str(
            r#"{"abstractions": [
                {"source_ids": ["a", "b", "zzz"], "kind": "semantic", "memory_type": "project",
                 "title": "Duties round per line", "description": "Customs checks each line",
                 "content": "Round per line.\nLearned from: TAF-1, TAF-2", "reasoning": "Both were per-line rounding bugs."},
                {"source_ids": ["a"], "kind": "semantic", "memory_type": "project",
                 "title": "Claimed twice", "content": "x"},
                {"source_ids": ["b"], "kind": "procedural", "memory_type": "project",
                 "title": "TAF-2 notes", "content": "x"}
            ]}"#,
        )
        .unwrap();
        let proposals = to_proposals(&group, parsed);
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].source_ids, vec!["a", "b"]);
        assert_eq!(proposals[0].proposal_type, "abstract");
        assert!(proposals[0].reasoning.starts_with("Semantic:"));
    }

    #[test]
    fn apply_archives_episodes_and_undo_restores_them() {
        let _store = crate::store::test_store();
        let add = |title: &str, content: &str| {
            memories::insert(memories::NewMemory {
                title: title.to_string(),
                description: String::new(),
                content: content.to_string(),
                memory_type: Some("project".to_string()),
                topic: Some("wombat-billing".to_string()),
                source: None,
                project: Some("/tmp/wombat-episodic".to_string()),
            })
            .unwrap()
        };
        let a = add("WMB-7101 wombat invoice rounding", "Fixed wombat invoice rounding by rounding each line");
        let b = add("WMB-7102 wombat credit note rounding", "Credit notes also needed per-line rounding for wombat");

        let proposal = dreams::DreamProposal {
            id: uuid::Uuid::new_v4().to_string(),
            proposal_type: "abstract".to_string(),
            title: "Wombat billing rounds every amount per line".to_string(),
            content: "Invoices and credit notes round per line.\nLearned from: WMB-7101, WMB-7102".to_string(),
            description: "Per-line rounding for all wombat billing documents".to_string(),
            memory_type: "project".to_string(),
            reasoning: "Semantic: both were per-line rounding fixes.".to_string(),
            target_memory_id: Some(a.id.clone()),
            related_memory_id: None,
            source_ids: vec![a.id.clone(), b.id.clone()],
            status: "pending".to_string(),
            created_at: dreams::now(),
        };
        dreams::save_proposal(&proposal).unwrap();
        assert!(dreams::abstracted_source_ids().unwrap().contains(&a.id));
        assert!(dreams::list_pending().unwrap().iter().any(|p| p.id == proposal.id));

        let lesson = apply(&proposal).unwrap();
        assert_eq!(lesson.project.as_deref(), Some("/tmp/wombat-episodic"));
        assert!(memories::get(&a.id).unwrap().unwrap().archived_at.is_some());
        assert!(memories::get(&b.id).unwrap().unwrap().archived_at.is_some());
        assert!(!dreams::list_pending().unwrap().iter().any(|p| p.id == proposal.id));

        let entry = history::list_recent(1000)
            .unwrap()
            .into_iter()
            .find(|e| e.snapshot.contains(&lesson.id))
            .unwrap();
        undo(&serde_json::from_str(&entry.snapshot).unwrap()).unwrap();
        assert!(memories::get(&a.id).unwrap().unwrap().archived_at.is_none());
        assert!(memories::get(&b.id).unwrap().unwrap().archived_at.is_none());
        assert!(memories::get(&lesson.id).unwrap().unwrap().archived_at.is_some());
        assert_eq!(dreams::get(&proposal.id).unwrap().unwrap().status, "pending");

        // The test store is shared: leave no pending proposal behind.
        dreams::set_status(&proposal.id, "dismissed").unwrap();
    }
}
