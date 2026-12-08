//! Workplace moves: one reversible batch that retires the memories which only
//! applied at a workplace the user has left.
//!
//! A move owns a row per memory it has decided on. `archived` and `rescoped`
//! record what the move itself changed, so undoing it restores exactly that and
//! nothing a later edit or another archive did.

use std::collections::HashSet;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use super::memories::{self, Memory};
use super::with_conn;

/// Only made sense at the workplace.
pub const WORKPLACE: &str = "workplace";
/// Still true after the move.
pub const PORTABLE: &str = "portable";
/// Claude could not tell; stays live until the user decides.
pub const UNSURE: &str = "unsure";

/// Sorting has not finished (it may be paused; see `services::workplace`).
pub const RUNNING: &str = "running";
pub const DONE: &str = "done";
pub const UNDONE: &str = "undone";

/// Decided by the repository the memory is scoped to.
pub const ORIGIN_REPO: &str = "repo";
pub const ORIGIN_CLAUDE: &str = "claude";
pub const ORIGIN_USER: &str = "user";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Move {
    pub id: String,
    pub label: String,
    pub description: String,
    /// Project scopes that belonged to the workplace.
    pub projects: Vec<String>,
    /// Ask Claude to pick general lessons out of those projects' memories
    /// instead of archiving them wholesale.
    pub rescue: bool,
    pub status: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

/// What a decision does to its memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Archive,
    Keep,
    /// Keep, and lift it out of its repository so it applies everywhere.
    KeepEverywhere,
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub memory_id: String,
    pub verdict: &'static str,
    pub reason: String,
    pub origin: &'static str,
    pub action: Action,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Counts {
    pub archived: i64,
    pub kept: i64,
    pub unsure: i64,
    /// Kept memories lifted out of a workplace repository.
    pub rescued: i64,
}

/// A memory waiting for the user's call, with why Claude could not make it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnsureItem {
    pub memory: Memory,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchivedPage {
    pub total: i64,
    pub memories: Vec<Memory>,
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

fn ensure_tables(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS workplace_moves (
            id TEXT PRIMARY KEY,
            label TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            projects TEXT NOT NULL DEFAULT '[]',
            rescue INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            finished_at INTEGER
        );
        CREATE TABLE IF NOT EXISTS workplace_move_items (
            move_id TEXT NOT NULL,
            memory_id TEXT NOT NULL,
            verdict TEXT NOT NULL,
            reason TEXT NOT NULL DEFAULT '',
            origin TEXT NOT NULL,
            archived INTEGER NOT NULL DEFAULT 0,
            rescoped INTEGER NOT NULL DEFAULT 0,
            prev_project TEXT,
            decided_at INTEGER NOT NULL,
            PRIMARY KEY (move_id, memory_id)
        );
        CREATE INDEX IF NOT EXISTS idx_workplace_items_memory ON workplace_move_items(memory_id);",
    )
    .map_err(|e| format!("workplace tables: {}", e))
}

fn row_to_move(row: &Row) -> rusqlite::Result<Move> {
    let projects: String = row.get("projects")?;
    Ok(Move {
        id: row.get("id")?,
        label: row.get("label")?,
        description: row.get("description")?,
        projects: serde_json::from_str(&projects).unwrap_or_default(),
        rescue: row.get::<_, i64>("rescue")? != 0,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
        finished_at: row.get("finished_at")?,
    })
}

pub fn create(label: &str, description: &str, projects: &[String], rescue: bool) -> Result<Move, String> {
    let mv = Move {
        id: uuid::Uuid::new_v4().to_string(),
        label: label.to_string(),
        description: description.to_string(),
        projects: projects.to_vec(),
        rescue,
        status: RUNNING.to_string(),
        created_at: now_ts(),
        finished_at: None,
    };
    let projects_json = serde_json::to_string(&mv.projects).map_err(|e| e.to_string())?;
    with_conn(|conn| {
        ensure_tables(conn)?;
        conn.execute(
            "INSERT INTO workplace_moves (id, label, description, projects, rescue, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![mv.id, mv.label, mv.description, projects_json, mv.rescue as i64, mv.status, mv.created_at],
        )
        .map_err(|e| format!("create workplace move: {}", e))?;
        Ok(())
    })?;
    Ok(mv)
}

pub fn get(id: &str) -> Result<Option<Move>, String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        conn.query_row("SELECT * FROM workplace_moves WHERE id = ?1", params![id], row_to_move)
            .optional()
            .map_err(|e| format!("get workplace move: {}", e))
    })
}

/// The most recently started move, whatever its status.
pub fn latest() -> Result<Option<Move>, String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        conn.query_row(
            "SELECT * FROM workplace_moves ORDER BY created_at DESC, rowid DESC LIMIT 1",
            [],
            row_to_move,
        )
        .optional()
        .map_err(|e| format!("latest workplace move: {}", e))
    })
}

pub fn set_status(id: &str, status: &str) -> Result<(), String> {
    let finished_at = (status != RUNNING).then(now_ts);
    with_conn(|conn| {
        ensure_tables(conn)?;
        conn.execute(
            "UPDATE workplace_moves SET status = ?1, finished_at = ?2 WHERE id = ?3",
            params![status, finished_at, id],
        )
        .map_err(|e| format!("set workplace move status: {}", e))?;
        Ok(())
    })
}

/// Memories this move has already decided on.
pub fn decided_ids(move_id: &str) -> Result<HashSet<String>, String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        let mut stmt = conn
            .prepare("SELECT memory_id FROM workplace_move_items WHERE move_id = ?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![move_id], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    })
}

/// Record a batch of decisions and carry them out, all or nothing. A decision
/// on a memory the move already decided replaces the earlier one, which is how
/// the user settles an `unsure`.
pub fn apply(move_id: &str, decisions: &[Decision]) -> Result<(), String> {
    if decisions.is_empty() {
        return Ok(());
    }
    with_conn(|conn| {
        ensure_tables(conn)?;
        let tx = conn.unchecked_transaction().map_err(|e| format!("begin: {}", e))?;
        let now = now_ts();
        for d in decisions {
            let mut archived = false;
            let mut prev_project: Option<String> = None;
            let mut rescoped = false;
            match d.action {
                Action::Archive => {
                    archived = memories::archive_with_conn(&tx, &d.memory_id)?;
                }
                Action::Keep => {}
                Action::KeepEverywhere => {
                    prev_project = tx
                        .query_row("SELECT project FROM memories WHERE id = ?1", params![d.memory_id], |r| {
                            r.get::<_, Option<String>>(0)
                        })
                        .optional()
                        .map_err(|e| format!("read project: {}", e))?
                        .flatten();
                    if prev_project.is_some() {
                        tx.execute("UPDATE memories SET project = NULL WHERE id = ?1", params![d.memory_id])
                            .map_err(|e| format!("lift out of repo: {}", e))?;
                        rescoped = true;
                    }
                }
            }
            tx.execute(
                "INSERT INTO workplace_move_items
                    (move_id, memory_id, verdict, reason, origin, archived, rescoped, prev_project, decided_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(move_id, memory_id) DO UPDATE SET
                    verdict = excluded.verdict,
                    origin = excluded.origin,
                    archived = MAX(workplace_move_items.archived, excluded.archived),
                    decided_at = excluded.decided_at",
                params![
                    move_id,
                    d.memory_id,
                    d.verdict,
                    d.reason,
                    d.origin,
                    archived as i64,
                    rescoped as i64,
                    prev_project,
                    now
                ],
            )
            .map_err(|e| format!("record decision: {}", e))?;
        }
        tx.commit().map_err(|e| format!("commit: {}", e))
    })
}

pub fn counts(move_id: &str) -> Result<Counts, String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        conn.query_row(
            "SELECT COALESCE(SUM(archived), 0),
                    COALESCE(SUM(verdict = ?2), 0),
                    COALESCE(SUM(verdict = ?3), 0),
                    COALESCE(SUM(rescoped), 0)
             FROM workplace_move_items WHERE move_id = ?1",
            params![move_id, PORTABLE, UNSURE],
            |r| {
                Ok(Counts {
                    archived: r.get(0)?,
                    kept: r.get(1)?,
                    unsure: r.get(2)?,
                    rescued: r.get(3)?,
                })
            },
        )
        .map_err(|e| format!("workplace move counts: {}", e))
    })
}

/// Memories still waiting for the user's call, most used first: those are the
/// ones a wrong guess would cost most.
pub fn unsure_items(move_id: &str) -> Result<Vec<UnsureItem>, String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        let mut stmt = conn
            .prepare(
                "SELECT m.*, i.reason AS verdict_reason
                 FROM workplace_move_items i
                 JOIN memories m ON m.id = i.memory_id
                 WHERE i.move_id = ?1 AND i.verdict = ?2
                 ORDER BY m.access_count DESC, m.updated_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![move_id, UNSURE], |row| {
                Ok(UnsureItem {
                    memory: memories::row_to_memory(row)?,
                    reason: row.get("verdict_reason")?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
    })
}

/// True when the move has that memory down as `unsure`.
pub fn is_unsure(move_id: &str, memory_id: &str) -> Result<bool, String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        conn.prepare("SELECT 1 FROM workplace_move_items WHERE move_id = ?1 AND memory_id = ?2 AND verdict = ?3")
            .and_then(|mut s| s.exists(params![move_id, memory_id, UNSURE]))
            .map_err(|e| e.to_string())
    })
}

/// Put back everything the move changed: its archived memories return to
/// recall and the ones it lifted out of a repository go back into it. Returns
/// how many memories were restored.
pub fn undo(move_id: &str) -> Result<usize, String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        let tx = conn.unchecked_transaction().map_err(|e| format!("begin: {}", e))?;
        let now = now_ts();
        let restored = tx
            .execute(
                "UPDATE memories SET archived_at = NULL,
                        expires_at = CASE WHEN expires_at <= ?2 THEN NULL ELSE expires_at END
                 WHERE archived_at IS NOT NULL AND id IN
                    (SELECT memory_id FROM workplace_move_items WHERE move_id = ?1 AND archived = 1)",
                params![move_id, now],
            )
            .map_err(|e| format!("restore archived: {}", e))?;
        tx.execute(
            "UPDATE memories SET project =
                    (SELECT prev_project FROM workplace_move_items i
                     WHERE i.move_id = ?1 AND i.memory_id = memories.id)
             WHERE project IS NULL AND id IN
                (SELECT memory_id FROM workplace_move_items WHERE move_id = ?1 AND rescoped = 1)",
            params![move_id],
        )
        .map_err(|e| format!("restore scope: {}", e))?;
        tx.execute("DELETE FROM workplace_move_items WHERE move_id = ?1", params![move_id])
            .map_err(|e| format!("clear decisions: {}", e))?;
        tx.execute(
            "UPDATE workplace_moves SET status = ?1, finished_at = ?2 WHERE id = ?3",
            params![UNDONE, now, move_id],
        )
        .map_err(|e| format!("mark undone: {}", e))?;
        tx.commit().map_err(|e| format!("commit: {}", e))?;
        Ok(restored)
    })
}

/// A memory restored by hand is no longer something a move archived, so a
/// later undo of that move leaves it alone and the counts stay honest.
pub fn forget_archived(memory_id: &str) -> Result<(), String> {
    with_conn(|conn| {
        ensure_tables(conn)?;
        conn.execute(
            "UPDATE workplace_move_items SET archived = 0 WHERE memory_id = ?1",
            params![memory_id],
        )
        .map_err(|e| format!("forget archived: {}", e))?;
        Ok(())
    })
}

/// Archived memories, newest archive first, or best match first when `query`
/// has search terms. `move_id` narrows it to what one move archived.
pub fn archived(
    query: &str,
    move_id: Option<&str>,
    limit: u32,
    offset: u32,
) -> Result<ArchivedPage, String> {
    let fts = memories::sanitize_fts_query(query);
    let limit = limit.clamp(1, 200) as i64;
    let offset = offset as i64;

    let mut from = "memories m";
    let mut order = "m.archived_at DESC, m.rowid DESC";
    let mut filter = String::from("m.archived_at IS NOT NULL");
    let mut named: Vec<(&str, &dyn rusqlite::ToSql)> = Vec::new();
    if let Some(id) = &move_id {
        filter.push_str(
            " AND m.id IN (SELECT memory_id FROM workplace_move_items WHERE move_id = :move AND archived = 1)",
        );
        named.push((":move", id));
    }
    if !fts.is_empty() {
        from = "memories_fts JOIN memories m ON m.rowid = memories_fts.rowid";
        order = "bm25(memories_fts)";
        filter.push_str(" AND memories_fts MATCH :query");
        named.push((":query", &fts));
    }

    with_conn(|conn| {
        ensure_tables(conn)?;
        let total: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {} WHERE {}", from, filter),
                named.as_slice(),
                |r| r.get(0),
            )
            .map_err(|e| format!("count archived: {}", e))?;

        let mut paged = named.clone();
        paged.push((":limit", &limit));
        paged.push((":offset", &offset));
        let mut stmt = conn
            .prepare(&format!(
                "SELECT m.* FROM {} WHERE {} ORDER BY {} LIMIT :limit OFFSET :offset",
                from, filter, order
            ))
            .map_err(|e| format!("prepare archived: {}", e))?;
        let rows = stmt
            .query_map(paged.as_slice(), memories::row_to_memory)
            .map_err(|e| format!("query archived: {}", e))?;
        let memories = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())?;

        Ok(ArchivedPage { total, memories })
    })
}
