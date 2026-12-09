use rusqlite::{params, Row};
use serde::{Deserialize, Serialize};

use super::with_conn;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamProposal {
    pub id: String,
    pub proposal_type: String, // "new" | "stale" | "conflict" | "abstract"
    pub title: String,
    pub content: String,
    pub description: String,
    pub memory_type: String,
    pub reasoning: String,
    pub target_memory_id: Option<String>,
    #[serde(default)]
    pub related_memory_id: Option<String>,
    /// The episodic memories an "abstract" proposal would replace.
    #[serde(default)]
    pub source_ids: Vec<String>,
    pub status: String, // "pending" | "applied" | "dismissed"
    pub created_at: i64,
}

fn row_to_proposal(row: &Row) -> rusqlite::Result<DreamProposal> {
    Ok(DreamProposal {
        id: row.get("id")?,
        proposal_type: row.get("proposal_type")?,
        title: row.get("title")?,
        content: row.get("content")?,
        description: row.get("description")?,
        memory_type: row.get("memory_type")?,
        reasoning: row.get("reasoning")?,
        target_memory_id: row.get("target_memory_id")?,
        related_memory_id: row.get("related_memory_id")?,
        source_ids: row
            .get::<_, Option<String>>("source_ids")?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default(),
        status: row.get("status")?,
        created_at: row.get("created_at")?,
    })
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn save_proposal(proposal: &DreamProposal) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            r#"INSERT OR REPLACE INTO dream_proposals
               (id, proposal_type, title, content, description, memory_type, reasoning, target_memory_id, related_memory_id, source_ids, status, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"#,
            params![
                proposal.id,
                proposal.proposal_type,
                proposal.title,
                proposal.content,
                proposal.description,
                proposal.memory_type,
                proposal.reasoning,
                proposal.target_memory_id,
                proposal.related_memory_id,
                if proposal.source_ids.is_empty() {
                    None
                } else {
                    Some(serde_json::to_string(&proposal.source_ids).map_err(|e| e.to_string())?)
                },
                proposal.status,
                proposal.created_at,
            ],
        )
        .map_err(|e| format!("save dream proposal: {}", e))?;
        Ok(())
    })
}

pub fn save_proposals(proposals: &[DreamProposal]) -> Result<(), String> {
    // Each dream run is a fresh slate for its own proposals; organizer-raised
    // conflicts and abstractions survive it.
    clear_pending()?;
    for p in proposals {
        save_proposal(p)?;
    }
    Ok(())
}

/// A conflict stays open only while both of its memories are still active; an
/// abstraction only while at least one of the episodes it replaces is.
const LIVE: &str = "(proposal_type != 'conflict' OR (SELECT COUNT(*) FROM memories m \
    WHERE m.id IN (dream_proposals.target_memory_id, dream_proposals.related_memory_id) \
    AND m.archived_at IS NULL) = 2) \
    AND (proposal_type != 'abstract' OR EXISTS (SELECT 1 FROM memories m \
    WHERE m.id IN (SELECT value FROM json_each(COALESCE(dream_proposals.source_ids, '[]'))) \
    AND m.archived_at IS NULL))";

pub fn list_pending() -> Result<Vec<DreamProposal>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT * FROM dream_proposals WHERE status = 'pending' AND {LIVE} ORDER BY proposal_type DESC, created_at ASC"
            ))
            .map_err(|e| format!("prepare list_pending: {}", e))?;
        let rows = stmt
            .query_map([], row_to_proposal)
            .map_err(|e| format!("query list_pending: {}", e))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    })
}

pub fn set_status(id: &str, status: &str) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            "UPDATE dream_proposals SET status = ?1 WHERE id = ?2",
            params![status, id],
        )
        .map_err(|e| format!("set dream status: {}", e))?;
        Ok(())
    })
}

pub fn get(id: &str) -> Result<Option<DreamProposal>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT * FROM dream_proposals WHERE id = ?1")
            .map_err(|e| format!("prepare get dream: {}", e))?;
        let mut rows = stmt
            .query_map(params![id], row_to_proposal)
            .map_err(|e| format!("query get dream: {}", e))?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| e.to_string())?)),
            None => Ok(None),
        }
    })
}

pub fn pending_count() -> Result<i64, String> {
    with_conn(|conn| {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM dream_proposals WHERE status = 'pending' AND {LIVE}"),
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())
    })
}

fn clear_pending() -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            "DELETE FROM dream_proposals WHERE status = 'pending' AND proposal_type NOT IN ('conflict', 'abstract')",
            [],
        )
            .map_err(|e| format!("clear pending dreams: {}", e))?;
        Ok(())
    })
}

/// Marks a conflict whose resolution was undone: it goes back to the user and
/// is never settled automatically again.
pub const CONFLICT_REOPENED: &str = "reopened";

/// The proposal, in any status, already raised for this pair. A dismissed
/// conflict means "keep both" and is never raised again.
pub fn find_conflict(a: &str, b: &str) -> Result<Option<DreamProposal>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                r#"SELECT * FROM dream_proposals WHERE proposal_type = 'conflict'
                   AND ((target_memory_id = ?1 AND related_memory_id = ?2)
                     OR (target_memory_id = ?2 AND related_memory_id = ?1))
                   ORDER BY created_at DESC LIMIT 1"#,
            )
            .map_err(|e| format!("prepare find_conflict: {}", e))?;
        let mut rows = stmt
            .query_map(params![a, b], row_to_proposal)
            .map_err(|e| format!("find_conflict: {}", e))?;
        rows.next().transpose().map_err(|e| e.to_string())
    })
}

pub fn pending_conflict_count() -> Result<i64, String> {
    with_conn(|conn| {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM dream_proposals WHERE status = 'pending' AND proposal_type = 'conflict' AND {LIVE}"),
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())
    })
}

/// Pending conflicts not yet explained: their `content` holds no check result.
pub fn unexplained_conflicts() -> Result<Vec<DreamProposal>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT * FROM dream_proposals WHERE status = 'pending' AND proposal_type = 'conflict' AND content = '' AND {LIVE} ORDER BY created_at"
            ))
            .map_err(|e| format!("prepare unexplained_conflicts: {}", e))?;
        let rows = stmt
            .query_map([], row_to_proposal)
            .map_err(|e| format!("unexplained_conflicts: {}", e))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    })
}

pub fn set_content(id: &str, content: &str) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            "UPDATE dream_proposals SET content = ?1 WHERE id = ?2",
            params![content, id],
        )
        .map_err(|e| format!("set proposal content: {}", e))?;
        Ok(())
    })
}

pub fn reopen_conflict(id: &str) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            "UPDATE dream_proposals SET status = 'pending', description = ?1 WHERE id = ?2",
            params![CONFLICT_REOPENED, id],
        )
        .map_err(|e| format!("reopen conflict: {}", e))?;
        Ok(())
    })
}

/// Every memory already named by an abstraction proposal, in any status. A
/// dismissed one means "leave these as they are" and is never raised again.
pub fn abstracted_source_ids() -> Result<std::collections::HashSet<String>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT j.value FROM dream_proposals d, json_each(COALESCE(d.source_ids, '[]')) j WHERE d.proposal_type = 'abstract'",
            )
            .map_err(|e| format!("prepare abstracted_source_ids: {}", e))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("abstracted_source_ids: {}", e))?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    })
}

pub fn now() -> i64 {
    now_ts()
}
