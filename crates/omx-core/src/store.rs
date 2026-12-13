//! SQLite storage (ports `core/store.py`).
//!
//! One file, `~/.omx/omx.db`, in WAL mode. Schema changes are numbered
//! migrations appended to [`MIGRATIONS`]; `meta.schema_version` records the
//! last one applied. Never edit or reorder a migration once released: add a new
//! one at the end.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

use crate::Result;

/// Numbered migrations, applied in order. Index 0 is migration 1.
pub const MIGRATIONS: &[&str] = &[
    // 1: the phase 1 schema. Columns mirror Optimux's final schema (its
    // migrations 1-17) minus the web/team-only parts (user_id, logins,
    // deleted_projects, sent_*, plans, model_events).
    r#"
    CREATE TABLE memory (
        scope TEXT NOT NULL CHECK (scope IN ('personal', 'professional', 'project')),
        project TEXT NOT NULL DEFAULT '',
        content TEXT NOT NULL DEFAULT '',
        updated INTEGER NOT NULL,
        PRIMARY KEY (scope, project)
    );

    CREATE TABLE memory_versions (
        id INTEGER PRIMARY KEY,
        scope TEXT NOT NULL CHECK (scope IN ('personal', 'professional', 'project')),
        project TEXT NOT NULL DEFAULT '',
        ts REAL NOT NULL,
        source TEXT NOT NULL CHECK (source IN ('user', 'model', 'curator', 'undo', 'import')),
        session_id TEXT,
        summary TEXT NOT NULL DEFAULT '',
        before TEXT NOT NULL,
        after TEXT NOT NULL,
        cost REAL
    );
    CREATE INDEX memory_versions_scope ON memory_versions (scope, project, id);

    CREATE TABLE sessions (
        id TEXT PRIMARY KEY,
        project TEXT,
        title TEXT NOT NULL DEFAULT '',
        created REAL NOT NULL,
        updated REAL NOT NULL,
        tier TEXT,
        tier_pinned INTEGER NOT NULL DEFAULT 0,
        last_turn_ok INTEGER NOT NULL DEFAULT 1,
        archived INTEGER NOT NULL DEFAULT 0,
        turns INTEGER NOT NULL DEFAULT 0,
        curated_turns INTEGER NOT NULL DEFAULT 0,
        history TEXT NOT NULL DEFAULT '[]'
    );
    CREATE INDEX sessions_project_updated ON sessions (project, updated);

    CREATE TABLE usage (
        id INTEGER PRIMARY KEY,
        ts REAL NOT NULL,
        session TEXT,
        project TEXT,
        task_id TEXT,
        role TEXT,
        model TEXT,
        prompt_tokens INTEGER NOT NULL DEFAULT 0,
        completion_tokens INTEGER NOT NULL DEFAULT 0,
        cached_tokens INTEGER NOT NULL DEFAULT 0,
        reasoning_tokens INTEGER NOT NULL DEFAULT 0,
        cost REAL,
        duration_ms INTEGER,
        estimated INTEGER NOT NULL DEFAULT 0,
        skill TEXT,
        plan_id TEXT,
        step INTEGER,
        ref_model TEXT,
        ref_cost REAL,
        read_tokens INTEGER,
        write_tokens INTEGER
    );
    CREATE INDEX usage_ts ON usage (ts);
    CREATE INDEX usage_project_ts ON usage (project, ts);
    CREATE INDEX usage_session ON usage (session);
    CREATE INDEX usage_task ON usage (task_id);

    CREATE TABLE tasks (
        id TEXT PRIMARY KEY,
        ts REAL NOT NULL,
        session TEXT,
        project TEXT,
        kind TEXT,
        tier TEXT,
        model TEXT,
        conductor_model TEXT,
        conductor_tier TEXT,
        conductor_error TEXT,
        escalated INTEGER NOT NULL DEFAULT 0,
        escalation_reason TEXT,
        outcome TEXT,
        steps INTEGER NOT NULL DEFAULT 0,
        calls INTEGER NOT NULL DEFAULT 0,
        cost REAL,
        calls_without_cost INTEGER NOT NULL DEFAULT 0,
        duration_ms INTEGER
    );
    CREATE INDEX tasks_ts ON tasks (ts);
    CREATE INDEX tasks_session ON tasks (session);
    "#,
    // 2: routing benchmark runs (`omx bench`)
    r#"
    CREATE TABLE bench_runs (
        id INTEGER PRIMARY KEY,
        ts REAL NOT NULL,
        conductor_model TEXT NOT NULL,
        suite TEXT NOT NULL,
        suite_hash TEXT NOT NULL,
        repeat INTEGER NOT NULL DEFAULT 1,
        cases INTEGER NOT NULL,
        correct INTEGER NOT NULL,
        errors INTEGER NOT NULL DEFAULT 0,
        under INTEGER NOT NULL DEFAULT 0,
        over INTEGER NOT NULL DEFAULT 0,
        cost REAL NOT NULL DEFAULT 0,
        calls_without_cost INTEGER NOT NULL DEFAULT 0,
        p50_ms INTEGER NOT NULL DEFAULT 0,
        p95_ms INTEGER NOT NULL DEFAULT 0,
        omx_version TEXT NOT NULL DEFAULT ''
    );
    CREATE INDEX bench_runs_ts ON bench_runs (ts);

    CREATE TABLE bench_results (
        id INTEGER PRIMARY KEY,
        run_id INTEGER NOT NULL REFERENCES bench_runs (id) ON DELETE CASCADE,
        case_id TEXT NOT NULL,
        expected TEXT NOT NULL,
        got TEXT,
        ms INTEGER NOT NULL DEFAULT 0,
        prompt_tokens INTEGER,
        completion_tokens INTEGER,
        cost REAL,
        error TEXT
    );
    CREATE INDEX bench_results_run ON bench_results (run_id);
    "#,
    // 3: user feedback and task classification
    r#"
    ALTER TABLE tasks ADD COLUMN use_case TEXT NOT NULL DEFAULT 'unknown';
    ALTER TABLE tasks ADD COLUMN agent_role TEXT NOT NULL DEFAULT 'unknown';
    CREATE TABLE task_feedback (
        task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
        trigger TEXT,
        offered_at REAL,
        vote INTEGER CHECK (vote IN (-1, 1)),
        reason TEXT,
        skipped INTEGER NOT NULL DEFAULT 0 CHECK (skipped IN (0, 1)),
        updated_at REAL NOT NULL
    );
    "#,
    "ALTER TABLE tasks ADD COLUMN adaptive_rule TEXT;",
    // 5: what was asked, shortened, so reports can say what a cost was for
    "ALTER TABLE tasks ADD COLUMN request TEXT;",
];

/// An open database with the schema up to date.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open (creating if needed) the database at `path` and migrate it.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    /// A private in-memory database (tests, dry runs).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        self.conn
            .execute_batch("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT)")?;
        let version = self.schema_version()?;
        if version > MIGRATIONS.len() {
            return Err(crate::Error::Other(format!(
                "the database is at schema version {version}, newer than this omx knows ({}); update omx",
                MIGRATIONS.len()
            )));
        }
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            let number = i + 1;
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
                params![number.to_string()],
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    /// The last migration applied (0 for an empty database).
    pub fn schema_version(&self) -> Result<usize> {
        Ok(self
            .get_meta("schema_version")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

/// Seconds since the Unix epoch, as stored in `ts` columns.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(store: &Store) -> Vec<String> {
        let mut stmt = store
            .conn()
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn migrates_an_empty_database() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        let t = tables(&store);
        for name in [
            "meta",
            "memory",
            "memory_versions",
            "sessions",
            "usage",
            "tasks",
        ] {
            assert!(t.contains(&name.to_string()), "missing table {name}: {t:?}");
        }
    }

    #[test]
    fn reopening_keeps_data_and_does_not_rerun_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("omx.db");
        {
            let store = Store::open(&path).unwrap();
            store.set_meta("hello", "world").unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.get_meta("hello").unwrap().as_deref(), Some("world"));
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.len());
        let mode: String = store
            .conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn refuses_a_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omx.db");
        {
            let store = Store::open(&path).unwrap();
            store.set_meta("schema_version", "999").unwrap();
        }
        let err = Store::open(&path).err().unwrap().to_string();
        assert!(err.contains("newer"), "{err}");
    }

    #[test]
    fn memory_scope_is_checked() {
        let store = Store::open_in_memory().unwrap();
        let bad = store.conn().execute(
            "INSERT INTO memory (scope, project, content, updated) VALUES ('team', '', 'x', 0)",
            [],
        );
        assert!(bad.is_err());
    }
}
