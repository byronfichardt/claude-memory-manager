pub mod dreams;
pub mod edges;
pub mod encountered;
pub mod history;
pub mod memories;
pub mod repo_edges;
pub mod settings;
pub mod snapshots;
pub mod topics;
pub mod workplace;

#[cfg(test)]
mod smoke_test;

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

/// Captured startup errors (directory creation, DB init) that the UI can
/// surface. Populated by `db_path` / `data_dir` / `init`.
static STARTUP_ERRORS: OnceLock<RwLock<Vec<String>>> = OnceLock::new();

fn startup_errors() -> &'static RwLock<Vec<String>> {
    STARTUP_ERRORS.get_or_init(|| RwLock::new(Vec::new()))
}

pub fn record_startup_error(msg: impl Into<String>) {
    let msg = msg.into();
    eprintln!("[claude-memory-manager startup] {}", msg);
    if let Ok(mut errs) = startup_errors().write() {
        errs.push(msg.clone());
    }
    append_startup_log(&msg);
}

pub fn get_startup_errors() -> Vec<String> {
    startup_errors()
        .read()
        .map(|errs| errs.clone())
        .unwrap_or_default()
}

/// Append a line to `<data_dir>/startup.log`. Best-effort: if we can't reach
/// the data dir (the very thing that may have failed), fall back to the home
/// directory, then silently give up. Never panics.
fn append_startup_log(msg: &str) {
    use std::io::Write;

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("{} {}\n", ts, msg);

    // Try the resolved data dir first (without triggering recursive error recording)
    let data_dir_candidate = resolve_data_dir_raw();
    let candidates: [Option<PathBuf>; 2] = [
        data_dir_candidate.map(|d| d.join("startup.log")),
        crate::services::platform::home_dir().map(|h| h.join(".claude-memory-manager-startup.log")),
    ];

    for candidate in candidates.into_iter().flatten() {
        if let Some(parent) = candidate.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&candidate)
        {
            if f.write_all(line.as_bytes()).is_ok() {
                return;
            }
        }
    }
}

/// Path to the SQLite database file.
///
/// Lookup order:
/// 1. `CLAUDE_MEMORY_DB_DIR` environment variable (escape hatch for users whose
///    endpoint protection tools monitor the default hidden home directory)
/// 2. `~/.claude-memory-manager/` (default; on Windows `~` is `%USERPROFILE%`,
///    so `C:\Users\<name>\.claude-memory-manager\`, next to `.claude`)
///
/// The DB will be migrated from older locations if found.
pub fn db_path() -> PathBuf {
    let data_dir = ensure_data_dir();

    let new_db = data_dir.join("memories.db");
    if !new_db.exists() {
        migrate_from_old_locations(&data_dir);
    }

    new_db
}

/// Data directory holding `memories.db` and sidecar state files
/// (e.g. `active-project.json`). Created if missing.
pub fn data_dir() -> PathBuf {
    ensure_data_dir()
}

fn ensure_data_dir() -> PathBuf {
    let dir = resolve_data_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        record_startup_error(format!("Failed to create data dir {}: {}", dir.display(), e));
    }
    dir
}

fn resolve_data_dir() -> PathBuf {
    resolve_data_dir_raw().unwrap_or_else(|| {
        record_startup_error(
            "No home directory available; falling back to current working directory",
        );
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".claude-memory-manager")
    })
}

/// Same as resolve_data_dir, but returns None instead of recording an error.
/// Used internally by the error-recording machinery to avoid recursion.
fn resolve_data_dir_raw() -> Option<PathBuf> {
    // Escape hatch for endpoint-protection tools like WithSecure XFENCE
    if let Ok(custom) = std::env::var("CLAUDE_MEMORY_DB_DIR") {
        if !custom.is_empty() {
            return Some(PathBuf::from(custom));
        }
    }

    crate::services::platform::home_dir().map(|h| h.join(".claude-memory-manager"))
}

fn migrate_from_old_locations(new_dir: &std::path::Path) {
    let home = match crate::services::platform::home_dir() {
        Some(h) => h,
        None => return,
    };

    let candidates = [
        // Previous default: ~/.claude-memory-manager (same as current, no-op)
        // ~/Library/Application Support/claude-memory-manager (macOS original).
        // On Windows this resolves to %LOCALAPPDATA%\claude-memory-manager,
        // which no release ever used, so the lookup finds nothing there.
        dirs::data_local_dir().map(|d| d.join("claude-memory-manager")),
        // ~/.claude-memory-manager fallback
        Some(home.join(".claude-memory-manager")),
    ];

    for src_dir in candidates.iter().flatten() {
        if src_dir == new_dir {
            continue;
        }
        let src_db = src_dir.join("memories.db");
        if src_db.exists() {
            for name in ["memories.db", "memories.db-wal", "memories.db-shm"] {
                let src = src_dir.join(name);
                if src.exists() {
                    let _ = std::fs::rename(&src, new_dir.join(name));
                }
            }
            return;
        }
    }
}

/// Connection pool. WAL mode allows concurrent readers when each caller
/// holds its own connection — a single Mutex<Connection> serializes
/// everything (including reads), which stalls the UI when the organizer
/// is writing.
///
/// Held in a slot rather than a `OnceLock` so [`close`] can drop it: Windows
/// will not delete database files that are still open.
static POOL: RwLock<Option<Pool<SqliteConnectionManager>>> = RwLock::new(None);

fn pool() -> Option<Pool<SqliteConnectionManager>> {
    POOL.read().ok().and_then(|slot| slot.clone())
}

pub fn init() -> Result<(), String> {
    // Register sqlite-vec for all SQLite connections in this process.
    // Must happen before any connections are created so every pool connection
    // and hook connection picks up the vec0 virtual table module automatically.
    // SAFETY: sqlite3_vec_init is a valid SQLite auto-extension entry point.
    unsafe {
        rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute(
            sqlite_vec::sqlite3_vec_init as *const (),
        )));
    }

    let pool = build_pool().map_err(|e| {
        record_startup_error(format!("DB init failed: {}", e));
        e
    })?;

    // Run migrations and an initial WAL checkpoint on a fresh connection.
    let conn = pool.get().map_err(|e| format!("DB pool acquire: {}", e))?;
    run_migrations(&conn)?;
    let _ = conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");
    drop(conn);

    let mut slot = POOL.write().map_err(|_| "DB pool lock poisoned".to_string())?;
    if slot.is_some() {
        return Err("DB already initialized".to_string());
    }
    *slot = Some(pool);
    Ok(())
}

/// One isolated on-disk store per test process, held exclusively by the
/// caller. `memories.db` is created first so `db_path()` never moves the
/// user's real store into the temp dir.
#[cfg(test)]
pub(crate) fn test_store() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("cmm-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Connection::open(dir.join("memories.db")).unwrap();
        std::env::set_var("CLAUDE_MEMORY_DB_DIR", &dir);
        init().expect("isolated store must be the first init in this process");
        assert!(db_path().starts_with(&dir));
    });
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn with_conn<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&Connection) -> Result<R, String>,
{
    let pool = pool().ok_or_else(|| "DB not initialized".to_string())?;
    let conn = pool.get().map_err(|e| format!("DB pool acquire: {}", e))?;
    f(&conn)
}

/// Open a single raw SQLite connection for the UserPromptSubmit hook.
///
/// The hook is a fresh OS process per prompt: spinning up an r2d2 pool and
/// running `wal_checkpoint TRUNCATE` on the hot path is pure waste. This
/// opens one connection, sets the minimal pragmas, and runs migrations
/// lazily. No pool, no startup checkpoint.
pub fn open_hook_connection() -> Result<Connection, String> {
    let path = db_path();
    let conn = Connection::open(&path)
        .map_err(|e| format!("open hook DB at {}: {}", path.display(), e))?;
    conn.busy_handler(Some(on_busy))
        .map_err(|e| format!("busy_handler: {}", e))?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| format!("journal_mode: {}", e))?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| format!("synchronous: {}", e))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|e| format!("foreign_keys: {}", e))?;

    // Run migrations idempotently — short-circuits fast via the schema_version
    // check when already current. Covers the edge case of a hook invocation
    // against a DB that was created by an older build and never touched by a
    // newer GUI/MCP process yet.
    run_migrations(&conn)?;

    Ok(conn)
}

const BUSY_TIMEOUT_MS: u64 = 5000;
const BUSY_RETRY_MS: u64 = 5;

/// Microseconds this process has spent waiting on SQLite locks, read by
/// `services::perf` to separate lock contention from query cost.
static LOCK_WAIT_US: AtomicU64 = AtomicU64::new(0);

pub fn lock_wait_ms() -> u64 {
    LOCK_WAIT_US.load(Ordering::Relaxed) / 1000
}

/// Same 5s budget as `PRAGMA busy_timeout = 5000`, but counted.
fn on_busy(attempt: i32) -> bool {
    if attempt.max(0) as u64 * BUSY_RETRY_MS >= BUSY_TIMEOUT_MS {
        return false;
    }
    let slept = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(BUSY_RETRY_MS));
    LOCK_WAIT_US.fetch_add(slept.elapsed().as_micros() as u64, Ordering::Relaxed);
    true
}

/// Flush WAL to disk before the process exits.
pub fn shutdown() {
    if let Some(pool) = pool() {
        if let Ok(conn) = pool.get() {
            let _ = conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");
        }
    }
}

/// Flush the WAL and close every pooled connection, so this process no longer
/// holds the database files open. Store calls fail with "DB not initialized"
/// afterwards. A connection that is in use closes when its caller returns it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn close() {
    shutdown();
    if let Ok(mut slot) = POOL.write() {
        *slot = None;
    }
}

fn build_pool() -> Result<Pool<SqliteConnectionManager>, String> {
    let path = db_path();
    let manager = SqliteConnectionManager::file(&path).with_init(|c| {
        c.busy_handler(Some(on_busy))?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.pragma_update(None, "synchronous", "NORMAL")?;
        c.pragma_update(None, "foreign_keys", "ON")?;
        Ok(())
    });

    Pool::builder()
        .max_size(8)
        .build(manager)
        .map_err(|e| format!("Failed to build DB pool at {}: {}", path.display(), e))
}

fn run_migrations(conn: &Connection) -> Result<(), String> {
    // Version tracking
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY);",
    )
    .map_err(|e| format!("schema_version: {}", e))?;

    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    if version < 1 {
        apply_migration_v1(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (1)", [])
            .map_err(|e| format!("bump v1: {}", e))?;
    }

    if version < 2 {
        apply_migration_v2(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (2)", [])
            .map_err(|e| format!("bump v2: {}", e))?;
    }

    if version < 3 {
        apply_migration_v3(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (3)", [])
            .map_err(|e| format!("bump v3: {}", e))?;
    }

    if version < 4 {
        apply_migration_v4(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (4)", [])
            .map_err(|e| format!("bump v4: {}", e))?;
    }

    if version < 5 {
        apply_migration_v5(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (5)", [])
            .map_err(|e| format!("bump v5: {}", e))?;
    }

    if version < 6 {
        apply_migration_v6(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (6)", [])
            .map_err(|e| format!("bump v6: {}", e))?;
    }

    if version < 7 {
        apply_migration_v7(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (7)", [])
            .map_err(|e| format!("bump v7: {}", e))?;
    }

    if version < 8 {
        apply_migration_v8(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (8)", [])
            .map_err(|e| format!("bump v8: {}", e))?;
    }

    if version < 9 {
        apply_migration_v9(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (9)", [])
            .map_err(|e| format!("bump v9: {}", e))?;
    }

    if version < 10 {
        apply_migration_v10(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (10)", [])
            .map_err(|e| format!("bump v10: {}", e))?;
    }

    if version < 11 {
        apply_migration_v11(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (11)", [])
            .map_err(|e| format!("bump v11: {}", e))?;
    }

    if version < 12 {
        apply_migration_v12(conn)?;
        conn.execute("INSERT INTO schema_version (version) VALUES (12)", [])
            .map_err(|e| format!("bump v12: {}", e))?;
    }

    Ok(())
}

/// An abstraction proposal names every episodic memory it would replace, as a
/// JSON array of ids.
fn apply_migration_v12(conn: &Connection) -> Result<(), String> {
    let has_col: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('dream_proposals') WHERE name = 'source_ids'")
        .and_then(|mut s| s.exists([]))
        .unwrap_or(false);
    if has_col {
        return Ok(());
    }
    conn.execute_batch("ALTER TABLE dream_proposals ADD COLUMN source_ids TEXT;")
        .map_err(|e| format!("migration v12: {}", e))
}

/// A memory that is only true for a while carries `expires_at`; once it passes,
/// the memory is archived like any other retired memory.
fn apply_migration_v11(conn: &Connection) -> Result<(), String> {
    let has_col: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('memories') WHERE name = 'expires_at'")
        .and_then(|mut s| s.exists([]))
        .unwrap_or(false);
    if !has_col {
        conn.execute_batch("ALTER TABLE memories ADD COLUMN expires_at INTEGER;")
            .map_err(|e| format!("migration v11 add column: {}", e))?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memories_expiring ON memories(expires_at) \
         WHERE expires_at IS NOT NULL AND archived_at IS NULL;",
    )
    .map_err(|e| format!("migration v11 index: {}", e))
}

/// A conflict proposal names both sides of a `contradicts` edge.
fn apply_migration_v10(conn: &Connection) -> Result<(), String> {
    let has_col: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('dream_proposals') WHERE name = 'related_memory_id'")
        .and_then(|mut s| s.exists([]))
        .unwrap_or(false);
    if has_col {
        return Ok(());
    }
    conn.execute_batch("ALTER TABLE dream_proposals ADD COLUMN related_memory_id TEXT;")
        .map_err(|e| format!("migration v10: {}", e))
}

/// Adds a nullable `archived_at` column to `memories`. Archived memories stay in
/// the store (so archiving is reversible and their embeddings survive) but are
/// excluded from recall — FTS search and graph-neighbour hydration filter on
/// `archived_at IS NULL`. Guarded against a pre-existing column so a manual
/// backfill (e.g. the one-off superseded-cleanup) can't make the migration fail.
fn apply_migration_v9(conn: &Connection) -> Result<(), String> {
    let has_col: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('memories') WHERE name = 'archived_at'")
        .and_then(|mut s| s.exists([]))
        .unwrap_or(false);
    if !has_col {
        conn.execute_batch("ALTER TABLE memories ADD COLUMN archived_at INTEGER;")
            .map_err(|e| format!("migration v9 add column: {}", e))?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_memories_archived ON memories(archived_at);",
    )
    .map_err(|e| format!("migration v9 index: {}", e))
}

fn apply_migration_v8(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS dream_proposals (
            id TEXT PRIMARY KEY,
            proposal_type TEXT NOT NULL DEFAULT 'new',
            title TEXT NOT NULL DEFAULT '',
            content TEXT NOT NULL DEFAULT '',
            description TEXT NOT NULL DEFAULT '',
            memory_type TEXT NOT NULL DEFAULT 'project',
            reasoning TEXT NOT NULL DEFAULT '',
            target_memory_id TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_dream_status ON dream_proposals(status);
        "#,
    )
    .map_err(|e| format!("migration v8: {}", e))
}

fn apply_migration_v7(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        ALTER TABLE repo_edges ADD COLUMN namespace TEXT NOT NULL DEFAULT 'default';
        "#,
    )
    .map_err(|e| format!("migration v7: {}", e))
}

fn apply_migration_v6(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS vec_memories USING vec0(
            memory_id TEXT PRIMARY KEY,
            embedding float[768]
        );",
    )
    .map_err(|e| format!("migration v6: {}", e))
}

fn apply_migration_v5(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        -- Repo-level relationship graph: service/project dependency edges
        -- Built organically by Claude as it notices inter-service dependencies.
        CREATE TABLE IF NOT EXISTS repo_edges (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_repo TEXT NOT NULL,
            target_repo TEXT NOT NULL,
            relationship_type TEXT NOT NULL DEFAULT 'calls',
            evidence TEXT NOT NULL DEFAULT '',
            weight REAL NOT NULL DEFAULT 1.0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(source_repo, target_repo, relationship_type)
        );

        CREATE INDEX IF NOT EXISTS idx_repo_edges_source ON repo_edges(source_repo);
        CREATE INDEX IF NOT EXISTS idx_repo_edges_target ON repo_edges(target_repo);

        -- Config path for multi-config scoping (which ~/.claude* dir owns this memory)
        ALTER TABLE memories ADD COLUMN config_path TEXT;
        CREATE INDEX IF NOT EXISTS idx_memories_config ON memories(config_path);
        "#,
    )
    .map_err(|e| format!("migration v5: {}", e))
}

fn apply_migration_v3(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        ALTER TABLE memories ADD COLUMN project TEXT;
        CREATE INDEX idx_memories_project ON memories(project);
        "#,
    )
    .map_err(|e| format!("migration v3: {}", e))
}

// Rebuild the AFTER UPDATE trigger with a WHEN clause so access_count bumps
// (issued by the hook on every prompt) don't re-index FTS rows.
fn apply_migration_v4(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        DROP TRIGGER IF EXISTS memories_au;
        CREATE TRIGGER memories_au AFTER UPDATE ON memories
        WHEN new.title IS NOT old.title
          OR new.description IS NOT old.description
          OR new.content IS NOT old.content
        BEGIN
            INSERT INTO memories_fts(memories_fts, rowid, title, description, content)
            VALUES ('delete', old.rowid, old.title, old.description, old.content);
            INSERT INTO memories_fts(rowid, title, description, content)
            VALUES (new.rowid, new.title, new.description, new.content);
        END;
        "#,
    )
    .map_err(|e| format!("migration v4: {}", e))
}

fn apply_migration_v2(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        CREATE TABLE memory_edges (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_id TEXT NOT NULL,
            target_id TEXT NOT NULL,
            edge_type TEXT NOT NULL,
            weight REAL NOT NULL DEFAULT 0.5,
            source_origin TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            FOREIGN KEY(source_id) REFERENCES memories(id) ON DELETE CASCADE,
            FOREIGN KEY(target_id) REFERENCES memories(id) ON DELETE CASCADE,
            UNIQUE(source_id, target_id, edge_type)
        );

        CREATE INDEX idx_edges_source ON memory_edges(source_id);
        CREATE INDEX idx_edges_target ON memory_edges(target_id);
        CREATE INDEX idx_edges_type ON memory_edges(edge_type);
        "#,
    )
    .map_err(|e| format!("migration v2: {}", e))
}

fn apply_migration_v1(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        CREATE TABLE topics (
            name TEXT PRIMARY KEY,
            description TEXT,
            color TEXT,
            created_at INTEGER NOT NULL
        );

        CREATE TABLE memories (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            content TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            memory_type TEXT,
            topic TEXT,
            source TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            access_count INTEGER NOT NULL DEFAULT 0,
            FOREIGN KEY(topic) REFERENCES topics(name) ON DELETE SET NULL
        );

        CREATE INDEX idx_memories_topic ON memories(topic);
        CREATE INDEX idx_memories_updated ON memories(updated_at);
        CREATE INDEX idx_memories_hash ON memories(content_hash);

        -- FTS5 virtual table with porter stemming
        CREATE VIRTUAL TABLE memories_fts USING fts5(
            title,
            description,
            content,
            content='memories',
            content_rowid='rowid',
            tokenize='porter unicode61'
        );

        -- Sync triggers
        CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN
            INSERT INTO memories_fts(rowid, title, description, content)
            VALUES (new.rowid, new.title, new.description, new.content);
        END;

        CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN
            INSERT INTO memories_fts(memories_fts, rowid, title, description, content)
            VALUES ('delete', old.rowid, old.title, old.description, old.content);
        END;

        CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN
            INSERT INTO memories_fts(memories_fts, rowid, title, description, content)
            VALUES ('delete', old.rowid, old.title, old.description, old.content);
            INSERT INTO memories_fts(rowid, title, description, content)
            VALUES (new.rowid, new.title, new.description, new.content);
        END;
        "#,
    )
    .map_err(|e| format!("migration v1: {}", e))
}
