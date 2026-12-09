//! Commands for leaving a workplace and for browsing what is archived.

use super::autopilot::blocking;
use crate::services::workplace::{self, Preview, Summary};
use crate::store::workplace::{self as moves, ArchivedPage, UnsureItem};
use crate::store::memories;

#[tauri::command]
pub async fn workplace_preview() -> Result<Preview, String> {
    blocking(workplace::preview).await
}

/// The most recent move, or `None` if there has never been one.
#[tauri::command]
pub async fn workplace_latest() -> Result<Option<Summary>, String> {
    blocking(workplace::latest).await
}

/// Begin a move. Returns once the ticked repositories are archived; the
/// frontend then calls `workplace_run` for the part that needs Claude.
#[tauri::command]
pub async fn workplace_start(
    label: String,
    description: String,
    projects: Vec<String>,
    rescue: bool,
) -> Result<Summary, String> {
    blocking(move || workplace::start(&label, &description, &projects, rescue)).await
}

/// Sort what is left of a move. Also how a stopped or interrupted move resumes.
#[tauri::command]
pub async fn workplace_run(app: tauri::AppHandle, move_id: String) -> Result<Summary, String> {
    workplace::run(Some(app), &move_id).await
}

#[tauri::command]
pub fn workplace_stop() {
    workplace::request_stop();
}

#[tauri::command]
pub async fn workplace_unsure(move_id: String) -> Result<Vec<UnsureItem>, String> {
    blocking(move || moves::unsure_items(&move_id)).await
}

/// Archive or keep memories Claude was unsure about.
#[tauri::command]
pub async fn workplace_settle(
    move_id: String,
    memory_ids: Vec<String>,
    archive: bool,
) -> Result<Summary, String> {
    blocking(move || workplace::settle(&move_id, &memory_ids, archive)).await
}

/// Restore everything a move archived. Returns how many memories came back.
#[tauri::command]
pub async fn workplace_undo(move_id: String) -> Result<usize, String> {
    blocking(move || workplace::undo(&move_id)).await
}

#[tauri::command]
pub async fn list_archived_memories(
    query: Option<String>,
    move_id: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Result<ArchivedPage, String> {
    blocking(move || {
        moves::archived(
            query.as_deref().unwrap_or(""),
            move_id.as_deref(),
            limit.unwrap_or(50),
            offset.unwrap_or(0),
        )
    })
    .await
}

/// Put one archived memory back into recall.
#[tauri::command]
pub async fn restore_memory(id: String) -> Result<(), String> {
    blocking(move || {
        memories::unarchive(&id)?;
        moves::forget_archived(&id)
    })
    .await
}
