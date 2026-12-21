use crate::{
    config::{Backend, BackendConfig},
    observed::Observed,
    token_usage::TokenCounter,
};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

pub const FIVE_HOURS: i64 = 5 * 60 * 60;
const WEEK: i64 = 7 * 24 * 60 * 60;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub struct Db {
    connection: Mutex<Connection>,
    admission: PathBuf,
    _lock: File,
}

/// Where a window's percentage comes from. Santaro can only *measure* a window when the backend
/// reports it or the user calibrates it. Local estimate units have no conversion to a percentage
/// (their capacities are uncalibrated guesses), so an unmeasured window has no number at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The backend's own rate-limit report.
    Observed,
    /// A percentage the user entered with `calibrate_usage`.
    Calibrated,
    /// No live reading and no calibration: Santaro does not know.
    Unknown,
}

impl Source {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Calibrated => "calibrated",
            Self::Unknown => "unknown",
        }
    }

    fn parse(name: &str) -> Self {
        match name {
            "calibrated" => Self::Calibrated,
            _ => Self::Observed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Usage {
    pub model: Backend,
    /// Measured utilization, or `None` when nothing measures the window.
    pub five_hour_pct: Option<f64>,
    pub weekly_pct: Option<f64>,
    pub weekly_reset_at_unix: Option<i64>,
    pub five_hour_reset_at_unix: Option<i64>,
    pub cooldown_until_unix: Option<i64>,
    pub attempts: u64,
    pub completed: u64,
    /// Local estimate units charged to this backend, as a share of its configured capacity
    /// (×100, the busier window). It orders a backend against the others and nothing else: the
    /// capacities are placeholders, so it is not a utilization and never gates routing.
    pub load: f64,
    pub five_hour_source: Source,
    pub weekly_source: Source,
    pub observed_at_unix: Option<i64>,
}

impl Usage {
    /// A backend routing may pick. Only a cooldown or a *measured* full five-hour window rules
    /// one out: a local estimate is not evidence that a real quota is spent.
    pub fn available(&self) -> bool {
        self.cooldown_until_unix.is_none() && self.five_hour_pct.is_none_or(|pct| pct < 100.0)
    }

    /// How busy this backend looks for ranking: its measured utilization when a window has one,
    /// else its estimate load. A measurement always beats the estimate it replaces.
    pub fn pressure(&self) -> f64 {
        match (self.five_hour_pct, self.weekly_pct) {
            (None, None) => self.load,
            (five, weekly) => five.unwrap_or(0.0).max(weekly.unwrap_or(0.0)),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TaskStatus {
    pub task_id: String,
    pub status: String,
    pub category: String,
    pub elapsed_seconds: i64,
    pub reason: Option<String>,
    pub attempts: Vec<AttemptStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<Confirmation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Confirmation {
    pub code: String,
    pub model: Backend,
    pub weekly_pct: f64,
    pub threshold_pct: f64,
    pub spillover: Vec<Backend>,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct AttemptStatus {
    pub model: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub reason: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Serialize)]
pub struct SessionTokens {
    task_id: String,
    model: String,
    tokens: i64,
    at: i64,
    category: String,
    status: String,
    title: Option<String>,
}

#[derive(Serialize)]
pub struct TokenBucket {
    model: String,
    at: i64,
    tokens: i64,
}

pub struct Checkpoint<'a> {
    pub stdout: &'a [u8],
    pub stderr: &'a [u8],
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub estimate: f64,
    pub stdout_chunk: &'a [u8],
    pub tokens: Option<u64>,
    pub stderr_chunk: &'a [u8],
}

impl Db {
    pub fn open(directory: &Path, initially_enabled: bool, legacy: Option<&Path>) -> Result<Self> {
        let mut mkdir = fs::DirBuilder::new();
        mkdir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            mkdir.mode(0o700);
        }
        mkdir.create(directory)?;
        let admission = directory.join("admission.lock");
        let _startup = exclusive_lock(&admission)?;
        let lock = open_lock(&directory.join("router.lock"))?;
        let recover = match lock.try_lock() {
            Ok(()) => {
                lock.unlock()?;
                true
            }
            Err(std::fs::TryLockError::WouldBlock) => false,
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        };
        lock.try_lock_shared().context(
            "state is still held by an older router process; quit Claude Desktop before upgrading",
        )?;

        let path = directory.join("state.db");
        if !path.exists()
            && let Some(legacy) = legacy.filter(|dir| dir.join("state.db").is_file())
        {
            let _legacy_admission = exclusive_lock(&legacy.join("admission.lock"))?;
            let legacy_owner = open_lock(&legacy.join("router.lock"))?;
            legacy_owner
                .try_lock()
                .context("quit the previous Santaro process before migrating its state")?;
            let previous = Connection::open_with_flags(
                legacy.join("state.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let temporary = directory.join("state.db.import");
            previous.backup(rusqlite::MAIN_DB, &temporary, None)?;
            fs::rename(temporary, &path)?;
        }
        let mut connection = Connection::open(path)?;
        connection.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = FULL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS settings (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                enabled INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                category TEXT NOT NULL,
                status TEXT NOT NULL,
                created INTEGER NOT NULL,
                finished INTEGER,
                reason TEXT,
                confirmation TEXT
            );
            CREATE TABLE IF NOT EXISTS attempts (
                id INTEGER PRIMARY KEY,
                task_id TEXT NOT NULL REFERENCES tasks(id),
                model TEXT NOT NULL,
                status TEXT NOT NULL,
                stdout BLOB NOT NULL DEFAULT X'',
                stderr BLOB NOT NULL DEFAULT X'',
                stdout_bytes INTEGER NOT NULL DEFAULT 0,
                stderr_bytes INTEGER NOT NULL DEFAULT 0,
                estimate REAL NOT NULL,
                exit_code INTEGER,
                reason TEXT
            );
            CREATE INDEX IF NOT EXISTS attempts_task ON attempts(task_id, id);
            CREATE INDEX IF NOT EXISTS attempts_model ON attempts(model, status);
            CREATE TABLE IF NOT EXISTS quotas (
                model TEXT PRIMARY KEY,
                weekly_start INTEGER,
                cooldown_until INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS usage_events (
                model TEXT NOT NULL,
                at INTEGER NOT NULL,
                five REAL NOT NULL,
                weekly REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS usage_model_time ON usage_events(model, at);
        ",
        )?;
        let time = now();
        let tx = connection.transaction()?;
        if tx.query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))? < 1 {
            tx.execute("ALTER TABLE tasks ADD COLUMN working_dir TEXT", [])?;
            tx.execute_batch(include_str!("baton-feed.sql"))?;
            tx.pragma_update(None, "user_version", 1)?;
        }
        if tx.query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))? < 2 {
            tx.execute_batch(
                "ALTER TABLE tasks ADD COLUMN baton_context TEXT;
                 CREATE VIEW baton_feed_v2 AS
                   SELECT f.*, t.baton_context FROM baton_feed_v1 f JOIN tasks t ON t.id = f.task_id;
                 CREATE TABLE baton_attempt_tokens (
                     attempt_id INTEGER PRIMARY KEY REFERENCES attempts(id),
                     at INTEGER NOT NULL,
                     tokens INTEGER NOT NULL
                 );
                 CREATE INDEX baton_attempt_tokens_time ON baton_attempt_tokens(at);"
            )?;
            backfill_tokens(&tx, time)?;
            tx.pragma_update(None, "user_version", 2)?;
        }
        if tx.query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))? < 3 {
            tx.execute_batch(
                "CREATE TABLE observed_usage (
                     model TEXT PRIMARY KEY,
                     at INTEGER NOT NULL,
                     five_pct REAL,
                     five_reset INTEGER,
                     weekly_pct REAL,
                     weekly_reset INTEGER
                 );",
            )?;
            tx.pragma_update(None, "user_version", 3)?;
        }
        if tx.query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))? < 4 {
            tx.execute_batch(crate::claims::SCHEMA)?;
            tx.pragma_update(None, "user_version", 4)?;
        }
        if tx.query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))? < 5 {
            // A calibration is a measurement the user supplies, stored beside backend readings.
            // Rows written before this all came from the backends themselves.
            tx.execute_batch(
                "ALTER TABLE observed_usage ADD COLUMN five_source TEXT NOT NULL DEFAULT 'observed';
                 ALTER TABLE observed_usage ADD COLUMN weekly_source TEXT NOT NULL DEFAULT 'observed';",
            )?;
            tx.pragma_update(None, "user_version", 5)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO settings VALUES (1, ?1)",
            [initially_enabled],
        )?;
        if recover {
            tx.execute(
            "INSERT INTO usage_events SELECT model, ?1, estimate, estimate FROM attempts WHERE status = 'running'",
            [time],
        )?;
            tx.execute(
                "UPDATE attempts SET status = 'failed', reason = 'Router stopped during execution'
             WHERE status = 'running'",
                [],
            )?;
            tx.execute(
                "UPDATE tasks SET status = CASE WHEN EXISTS (
                 SELECT 1 FROM attempts WHERE task_id = tasks.id AND status = 'completed'
             ) THEN 'completed' ELSE 'failed' END, finished = ?1,
             reason = CASE WHEN EXISTS (
                 SELECT 1 FROM attempts WHERE task_id = tasks.id AND status = 'completed'
             ) THEN NULL ELSE 'Router restarted. Checkpoints are available for recovery.' END
             WHERE status IN ('queued', 'running')",
                [time],
            )?; // No router is alive, so no claim has an owner left to renew it.
            tx.execute(
                "INSERT INTO claim_events (at, task_id, event, detail)
                 SELECT ?1, task_id, 'claim.expired', 'Router restarted' FROM claims GROUP BY task_id",
                [time],
            )?;
            tx.execute("DELETE FROM claims", [])?;
        }
        tx.commit()?;
        Ok(Self {
            connection: Mutex::new(connection),
            admission,
            _lock: lock,
        })
    }

    pub(crate) fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))
    }

    pub fn feed(connection: &Connection, after: u64) -> Result<Vec<u8>> {
        let mut query = connection.prepare(
            "SELECT id, task_id, attempt_id, kind, model, status, reason, exit_code, output,
                    at, category, working_dir, baton_context FROM baton_feed_v2 WHERE id > ?1 ORDER BY id LIMIT 24",
        )?;
        let events = query
            .query_map([after], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, i64>(0)?,
                    "task_id": row.get::<_, String>(1)?,
                    "attempt_id": row.get::<_, Option<i64>>(2)?,
                    "kind": row.get::<_, String>(3)?,
                    "model": row.get::<_, Option<String>>(4)?,
                    "status": row.get::<_, Option<String>>(5)?,
                    "reason": row.get::<_, Option<String>>(6)?,
                    "exit_code": row.get::<_, Option<i32>>(7)?,
                    "output": row.get::<_, String>(8)?,
                    "at": row.get::<_, i64>(9)?,
                    "category": row.get::<_, String>(10)?,
                    "working_dir": row.get::<_, Option<String>>(11)?,
                    "baton_context": row.get::<_, Option<String>>(12)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::to_vec(&events)?)
    }

    /// Recent tasks, newest first, optionally only those whose working_dir is `under` a folder.
    pub fn recent_tasks(
        connection: &Connection,
        query: &crate::bridge::TasksQuery,
    ) -> Result<Vec<u8>> {
        let normalize = |p: &str| {
            let p = p.replace('\\', "/");
            let p = p.trim_end_matches('/').to_owned();
            if cfg!(windows) { p.to_lowercase() } else { p }
        };
        let under = query.under.as_deref().map(normalize);
        let mut statement = connection.prepare(
            "SELECT t.id, t.category, t.status, t.created, t.finished, t.reason, t.working_dir,
                    (SELECT model FROM attempts a WHERE a.task_id = t.id ORDER BY a.id DESC LIMIT 1)
             FROM tasks t ORDER BY t.created DESC, t.rowid DESC LIMIT 2000",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut tasks = Vec::new();
        for row in rows {
            let (id, category, status, created, finished, reason, dir, model) = row?;
            if let Some(under) = &under {
                let Some(dir) = &dir else { continue };
                let dir = normalize(dir);
                if !(dir == *under || dir.starts_with(&format!("{under}/"))) {
                    continue;
                }
            }
            tasks.push(serde_json::json!({
                "id": id, "category": category, "status": status, "created": created,
                "finished": finished, "reason": reason, "working_dir": dir, "model": model,
            }));
            if tasks.len() >= query.limit as usize {
                break;
            }
        }
        Ok(serde_json::to_vec(&tasks)?)
    }

    /// Token totals per task and model over the past week, newest first.
    pub fn session_tokens(&self, time: i64) -> Result<Vec<SessionTokens>> {
        let connection = self.connection()?;
        let mut query = connection.prepare(
            "SELECT t.id, a.model, sum(u.tokens), max(u.at), t.category, t.status, t.baton_context
             FROM baton_attempt_tokens u JOIN attempts a ON a.id = u.attempt_id
             JOIN tasks t ON t.id = a.task_id
             WHERE u.at >= ?1 GROUP BY t.id, a.model ORDER BY max(u.at) DESC LIMIT 60",
        )?;
        let rows = query
            .query_map([time - WEEK], |row| {
                let context: Option<String> = row.get(6)?;
                let title = context
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .and_then(|value| value["title"].as_str().map(str::to_string));
                Ok(SessionTokens {
                    task_id: row.get(0)?,
                    model: row.get(1)?,
                    tokens: row.get(2)?,
                    at: row.get(3)?,
                    category: row.get(4)?,
                    status: row.get(5)?,
                    title,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Saves a backend-reported reading. Fields the reading lacks keep their last value.
    pub fn observe(&self, model: &str, at: i64, observed: &Observed) -> Result<()> {
        self.connection()?.execute(
            "INSERT INTO observed_usage
               (model, at, five_pct, five_reset, weekly_pct, weekly_reset, five_source, weekly_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'observed', 'observed')
             ON CONFLICT(model) DO UPDATE SET
               at = max(at, excluded.at),
               five_pct = coalesce(excluded.five_pct, five_pct),
               five_reset = coalesce(excluded.five_reset, five_reset),
               weekly_pct = coalesce(excluded.weekly_pct, weekly_pct),
               weekly_reset = coalesce(excluded.weekly_reset, weekly_reset),
               five_source = CASE WHEN excluded.five_pct IS NULL THEN five_source ELSE 'observed' END,
               weekly_source = CASE WHEN excluded.weekly_pct IS NULL THEN weekly_source ELSE 'observed' END
             WHERE excluded.at >= observed_usage.at",
            params![
                model,
                at,
                observed.five_pct,
                observed.five_reset,
                observed.weekly_pct,
                observed.weekly_reset
            ],
        )?;
        Ok(())
    }

    pub fn observed_at(&self, model: &str) -> Result<Option<i64>> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT at FROM observed_usage WHERE model = ?1",
                [model],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn token_history(&self, time: i64) -> Result<Vec<TokenBucket>> {
        let connection = self.connection()?;
        let mut query = connection.prepare(
            "SELECT a.model, u.at - u.at % 3600 AS hour, sum(u.tokens)
             FROM baton_attempt_tokens u JOIN attempts a ON a.id = u.attempt_id
             WHERE u.at >= ?1 GROUP BY a.model, hour ORDER BY hour",
        )?;
        let buckets = query
            .query_map([time - WEEK], |row| {
                Ok(TokenBucket {
                    model: row.get(0)?,
                    at: row.get(1)?,
                    tokens: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(buckets)
    }

    pub fn enabled(&self) -> Result<bool> {
        Ok(self
            .connection()?
            .query_row("SELECT enabled FROM settings", [], |row| row.get(0))?)
    }

    pub fn toggle(&self, enabled: bool) -> Result<()> {
        self.connection()?
            .execute("UPDATE settings SET enabled = ?1", [enabled])?;
        Ok(())
    }

    // Hold this across reading quotas and reserving the selected backend.
    /// Attempts of `model` running in any Santaro process: they share this database.
    /// Attempts whose task already finished (a crashed run) do not count.
    /// Attempts on `model` that hold a slot: their task is past admission (`running`, not
    /// `queued`) and is not `except`. A queued task's reserved attempt is already marked
    /// `running`, so counting queued tasks made two waiting OpenCode tasks block each other
    /// forever.
    pub fn running_attempts(&self, model: &str, except: &str) -> Result<i64> {
        let connection = self.connection()?;
        Ok(connection.query_row(
            "SELECT count(*) FROM attempts a JOIN tasks t ON t.id = a.task_id
             WHERE a.model = ?1 AND a.status = 'running' AND t.status = 'running' AND t.id != ?2",
            [model, except],
            |row| row.get(0),
        )?)
    }

    pub fn lock_admission(&self) -> Result<File> {
        exclusive_lock(&self.admission)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_attempt(
        &self,
        task: &str,
        category: &str,
        model: Backend,
        estimate: f64,
        time: i64,
        working_dir: &Path,
        baton_context: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<i64> {
        self.start_named_attempt(
            task,
            category,
            model.name(),
            estimate,
            time,
            working_dir,
            baton_context,
            prompt,
        )
    }

    /// Like `start_attempt` for runners outside the three backends, such as `local`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_named_attempt(
        &self,
        task: &str,
        category: &str,
        name: &str,
        estimate: f64,
        time: i64,
        working_dir: &Path,
        baton_context: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<i64> {
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        ensure_week(&tx, name, time)?;
        tx.execute(
            "INSERT OR IGNORE INTO tasks (id, category, status, created, working_dir, baton_context)
             VALUES (?1, ?2, 'running', ?3, ?4, ?5)",
            params![task, category, time, working_dir.to_string_lossy(), baton_context],
        )?;
        tx.execute(
            "INSERT INTO attempts (task_id, model, status, estimate) VALUES (?1, ?2, 'running', ?3)",
            params![task, name, estimate],
        )?;
        let id = tx.last_insert_rowid();
        if let Some(prompt) = prompt {
            tx.execute(
                "INSERT INTO baton_feed(task_id, attempt_id, kind, model, output)
                 VALUES (?1, ?2, 'prompt', ?3, ?4)",
                params![task, id, name, prompt.as_bytes()],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn checkpoint(&self, id: i64, data: &Checkpoint<'_>) -> Result<()> {
        let _admission = self.lock_admission()?;
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        save_checkpoint(&tx, id, data)?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_attempt(
        &self,
        id: i64,
        data: &Checkpoint<'_>,
        status: &str,
        exit_code: Option<i32>,
        reason: Option<&str>,
        cooldown: Option<i64>,
    ) -> Result<()> {
        let _admission = self.lock_admission()?;
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        let time = now();
        let name: String = tx.query_row(
            "SELECT model FROM attempts WHERE id = ?1 AND status = 'running'",
            [id],
            |row| row.get(0),
        )?;
        ensure_week(&tx, &name, time)?;
        save_checkpoint(&tx, id, data)?;
        tx.execute(
            "UPDATE attempts SET status = ?2, exit_code = ?3, reason = ?4 WHERE id = ?1",
            params![id, status, exit_code, reason],
        )?;
        tx.execute(
            "INSERT INTO usage_events VALUES (?1, ?2, ?3, ?3)",
            params![name, time, data.estimate],
        )?;
        if let Some(seconds) = cooldown {
            tx.execute(
                "UPDATE quotas SET cooldown_until = max(cooldown_until, ?2) WHERE model = ?1",
                params![name, time + seconds],
            )?;
        } else if status == "completed" {
            // A finished run proves the backend works: drop any earlier failure backoff.
            tx.execute(
                "UPDATE quotas SET cooldown_until = 0 WHERE model = ?1",
                [&name],
            )?;
        }
        tx.execute(
            "DELETE FROM usage_events WHERE at <= ?1",
            [time - WEEK - FIVE_HOURS],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_task(
        &self,
        id: &str,
        status: &str,
        reason: Option<&str>,
        confirmation: Option<&Confirmation>,
    ) -> Result<()> {
        self.connection()?.execute(
            "UPDATE tasks SET status = ?2, finished = ?3, reason = ?4, confirmation = ?5 WHERE id = ?1",
            params![id, status, now(), reason, confirmation.map(serde_json::to_string).transpose()?],
        )?;
        Ok(())
    }

    pub fn cancel_unstarted(&self, attempt: i64) -> Result<()> {
        let _admission = self.lock_admission()?;
        self.connection()?.execute(
            "UPDATE attempts SET status = 'failed', reason = 'Request cancelled before spawn' WHERE id = ?1",
            [attempt],
        )?;
        Ok(())
    }

    /// When a quota key (a backend or one of its accounts) may run again; 0 when it may now.
    pub fn cooldown(&self, key: &str) -> Result<i64> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT cooldown_until FROM quotas WHERE model = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn set_cooldown(&self, key: &str, until: i64) -> Result<()> {
        self.connection()?.execute(
            "INSERT INTO quotas (model, cooldown_until) VALUES (?1, ?2)
             ON CONFLICT(model) DO UPDATE SET cooldown_until = max(cooldown_until, excluded.cooldown_until)",
            params![key, until],
        )?;
        Ok(())
    }

    /// Settles a `conflict` task once its changes were merged or dropped.
    pub fn resolve_conflict(&self, id: &str, status: &str, reason: Option<&str>) -> Result<bool> {
        Ok(self.connection()?.execute(
            "UPDATE tasks SET status = ?2, reason = ?3 WHERE id = ?1 AND status = 'conflict'",
            params![id, status, reason],
        )? > 0)
    }

    pub fn task_dir(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .connection()?
            .query_row("SELECT working_dir FROM tasks WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .flatten())
    }

    /// Moves a live task between `running` and `queued` (waiting on overlapping work).
    pub fn set_task_status(&self, id: &str, status: &str) -> Result<()> {
        self.connection()?.execute(
            "UPDATE tasks SET status = ?2 WHERE id = ?1 AND status IN ('running', 'queued')",
            params![id, status],
        )?;
        Ok(())
    }

    pub fn fail_internal(&self, id: &str) -> Result<()> {
        self.abandon(
            id,
            "Internal execution error. Check the server log and the last checkpoint.",
        )
    }

    /// Ends a task and its running attempts as failed with `reason`.
    pub fn abandon(&self, id: &str, reason: &str) -> Result<()> {
        let _admission = self.lock_admission()?;
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        tx.execute(
            "INSERT INTO usage_events SELECT model, ?2, estimate, estimate FROM attempts
             WHERE task_id = ?1 AND status = 'running'",
            params![id, now()],
        )?;
        tx.execute(
            "UPDATE attempts SET status = 'failed', reason = ?2 WHERE task_id = ?1 AND status = 'running'",
            params![id, reason],
        )?;
        tx.execute(
            "UPDATE tasks SET status = 'failed', finished = ?2, reason = ?3 WHERE id = ?1",
            params![id, now(), reason],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn status(&self, id: &str) -> Result<Option<TaskStatus>> {
        let connection = self.connection()?;
        let task = connection.query_row(
            "SELECT category, status, created, finished, reason, confirmation FROM tasks WHERE id = ?1",
            [id],
            |row| Ok((TaskStatus {
                task_id: id.into(),
                category: row.get(0)?,
                status: row.get(1)?,
                elapsed_seconds: (row.get::<_, Option<i64>>(3)?.unwrap_or_else(now) - row.get::<_, i64>(2)?).max(0),
                reason: row.get(4)?,
                attempts: Vec::new(),
                confirmation: None,
            }, row.get::<_, Option<String>>(5)?)),
        ).optional()?;
        let Some((mut task, confirmation)) = task else {
            return Ok(None);
        };
        task.confirmation = confirmation
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let mut statement = connection.prepare(
            "SELECT model, status, exit_code, reason, stdout, stderr, stdout_bytes, stderr_bytes
             FROM attempts WHERE task_id = ?1 ORDER BY id",
        )?;
        let attempts = statement.query_map([id], |row| {
            let stdout: Vec<u8> = row.get(4)?;
            let stderr: Vec<u8> = row.get(5)?;
            let stdout_bytes = row.get(6)?;
            let stderr_bytes = row.get(7)?;
            Ok(AttemptStatus {
                model: row.get(0)?,
                status: row.get(1)?,
                exit_code: row.get(2)?,
                reason: row.get(3)?,
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                stdout_bytes,
                stderr_bytes,
                stdout_truncated: stdout_bytes > stdout.len() as u64,
                stderr_truncated: stderr_bytes > stderr.len() as u64,
            })
        })?;
        task.attempts = attempts.collect::<rusqlite::Result<_>>()?;
        Ok(Some(task))
    }

    pub fn usage(&self, model: Backend, config: &BackendConfig, time: i64) -> Result<Usage> {
        let connection = self.connection()?;
        let name = model.name();
        let (start, cooldown): (Option<i64>, i64) = connection
            .query_row(
                "SELECT weekly_start, cooldown_until FROM quotas WHERE model = ?1",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((None, 0));
        let start = start.map(|start| cycle_start(start, time));
        type Reading = (
            i64,
            Option<f64>,
            Option<i64>,
            Option<f64>,
            Option<i64>,
            String,
            String,
        );
        let reading: Option<Reading> = connection
            .query_row(
                "SELECT at, five_pct, five_reset, weekly_pct, weekly_reset, five_source, weekly_source
                 FROM observed_usage WHERE model = ?1",
                [name],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        let (five, weekly): (f64, f64) = connection.query_row(
            "SELECT coalesce(sum(CASE WHEN at > ?2 THEN five ELSE 0 END), 0.0),
                    coalesce(sum(CASE WHEN at >= ?3 THEN weekly ELSE 0 END), 0.0)
             FROM usage_events WHERE model = ?1 AND at >= min(?2, ?3)",
            params![name, time - FIVE_HOURS, start.unwrap_or(time)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (reserved, attempts, completed): (f64, u64, u64) = connection.query_row(
            "SELECT coalesce(sum(CASE WHEN status = 'running' THEN estimate ELSE 0 END), 0.0),
                    count(*), count(CASE WHEN status = 'completed' THEN 1 END)
             FROM attempts WHERE model = ?1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let share = |units: f64, capacity: f64| (units + reserved).max(0.0) / capacity * 100.0;
        let mut usage = Usage {
            model,
            five_hour_pct: None,
            weekly_pct: None,
            weekly_reset_at_unix: start.map(|start| start + WEEK),
            five_hour_reset_at_unix: None,
            cooldown_until_unix: (cooldown > time).then_some(cooldown),
            attempts,
            completed,
            load: share(five, config.five_hour_capacity).max(share(weekly, config.weekly_capacity)),
            five_hour_source: Source::Unknown,
            weekly_source: Source::Unknown,
            observed_at_unix: None,
        };
        // A reading is the window's utilization, full stop. Local estimates are never added on
        // top: a backend's own report already counts the Santaro runs that produced it, and the
        // report arrives mid-run while the charge lands at the end, so adding it double-counts
        // every attempt against a capacity nobody calibrated.
        if let Some((at, five_pct, five_reset, weekly_pct, weekly_reset, five_src, weekly_src)) =
            reading
        {
            let live = |reset: Option<i64>, length: i64| match reset {
                Some(reset) => reset > time,
                None => at > time - length,
            };
            if let Some(pct) = five_pct.filter(|_| live(five_reset, FIVE_HOURS)) {
                usage.five_hour_pct = Some(pct);
                usage.five_hour_reset_at_unix = five_reset;
                usage.five_hour_source = Source::parse(&five_src);
                usage.observed_at_unix = Some(at);
            }
            if let Some(pct) = weekly_pct.filter(|_| live(weekly_reset, WEEK)) {
                usage.weekly_pct = Some(pct);
                usage.weekly_reset_at_unix = weekly_reset.or(usage.weekly_reset_at_unix);
                usage.weekly_source = Source::parse(&weekly_src);
                usage.observed_at_unix = Some(at);
            }
        }
        Ok(usage)
    }

    /// Records percentages the user read off a CLI. A calibration is a measurement, so it is
    /// stored where backend readings live and anchors the window the same way. It is not turned
    /// into estimate units: those are in uncalibrated capacity units, so one delegated run used
    /// to wipe a calibration out.
    pub fn calibrate(
        &self,
        model: Backend,
        five_pct: Option<f64>,
        weekly_pct: Option<f64>,
        reset_week: bool,
        time: i64,
    ) -> Result<()> {
        let name = model.name();
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        if five_pct.is_some() {
            tx.execute(
                "UPDATE usage_events SET five = 0 WHERE model = ?1 AND at > ?2",
                params![name, time - FIVE_HOURS],
            )?;
            tx.execute(
                "UPDATE quotas SET cooldown_until = 0 WHERE model = ?1",
                [name],
            )?;
        }
        let mut start = ensure_week(&tx, name, time)?;
        if reset_week {
            tx.execute(
                "UPDATE quotas SET weekly_start = ?2 WHERE model = ?1",
                params![name, time],
            )?;
            start = time;
        }
        if reset_week || weekly_pct.is_some() {
            // A reset and an invocation may occur in the same wall-clock second.
            tx.execute(
                "UPDATE usage_events SET weekly = 0 WHERE model = ?1 AND at >= ?2",
                params![name, start],
            )?;
        }
        // Stamped with the calibration time, so an older backend reading found later loses.
        // A window the call does not name keeps whatever measured it.
        tx.execute(
            "INSERT INTO observed_usage
               (model, at, five_pct, five_reset, weekly_pct, weekly_reset, five_source, weekly_source)
             VALUES (?1, ?2, ?3, NULL, ?4, NULL, 'calibrated', 'calibrated')
             ON CONFLICT(model) DO UPDATE SET
               at = max(at, ?2),
               five_pct = CASE WHEN ?5 THEN ?3 ELSE five_pct END,
               five_reset = CASE WHEN ?5 THEN NULL ELSE five_reset END,
               five_source = CASE WHEN ?5 THEN 'calibrated' ELSE five_source END,
               weekly_pct = CASE WHEN ?6 THEN ?4 ELSE weekly_pct END,
               weekly_reset = CASE WHEN ?6 THEN NULL ELSE weekly_reset END,
               weekly_source = CASE WHEN ?6 THEN 'calibrated' ELSE weekly_source END",
            params![
                name,
                time,
                five_pct,
                weekly_pct,
                five_pct.is_some(),
                weekly_pct.is_some()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn exclusive_lock(path: &Path) -> Result<File> {
    let file = open_lock(path)?;
    file.lock().context("locking shared router admission")?;
    Ok(file)
}

fn cycle_start(start: i64, time: i64) -> i64 {
    start + (time - start).max(0) / WEEK * WEEK
}

fn ensure_week(connection: &Connection, model: &str, time: i64) -> rusqlite::Result<i64> {
    connection.execute(
        "INSERT OR IGNORE INTO quotas (model, weekly_start) VALUES (?1, ?2)",
        params![model, time],
    )?;
    let start: i64 = connection.query_row(
        "SELECT weekly_start FROM quotas WHERE model = ?1",
        [model],
        |row| row.get(0),
    )?;
    Ok(cycle_start(start, time))
}

fn backfill_tokens(connection: &Connection, time: i64) -> rusqlite::Result<()> {
    let mut query = connection.prepare(
        "SELECT a.id, a.model, a.stdout, coalesce(t.finished, t.created)
         FROM attempts a JOIN tasks t ON a.task_id = t.id
         WHERE a.status != 'running' AND coalesce(t.finished, t.created) >= ?1
           AND length(a.stdout) > 0 AND (a.model != 'codex' OR a.stdout_bytes = length(a.stdout))",
    )?;
    let mut rows = query.query([time - WEEK])?;
    while let Some(row) = rows.next()? {
        let model: String = row.get(1)?;
        let Some(model) = Backend::parse(&model) else {
            continue;
        };
        let output: Vec<u8> = row.get(2)?;
        let mut counter = TokenCounter::default();
        counter.push(model, &output);
        counter.finish_line(model);
        if let Some(tokens) = counter.total.and_then(|tokens| i64::try_from(tokens).ok()) {
            connection.execute(
                "INSERT INTO baton_attempt_tokens VALUES (?1, ?2, ?3)",
                params![row.get::<_, i64>(0)?, row.get::<_, i64>(3)?, tokens],
            )?;
        }
    }
    Ok(())
}

fn save_checkpoint(
    connection: &Connection,
    id: i64,
    data: &Checkpoint<'_>,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE attempts SET stdout = ?2, stderr = ?3, stdout_bytes = ?4, stderr_bytes = ?5, estimate = ?6
         WHERE id = ?1 AND status = 'running'",
        params![id, data.stdout, data.stderr, data.stdout_bytes, data.stderr_bytes, data.estimate],
    )?;
    if let Some(tokens) = data.tokens.and_then(|tokens| i64::try_from(tokens).ok()) {
        connection.execute(
            "INSERT INTO baton_attempt_tokens (attempt_id, at, tokens) VALUES (?1, ?2, ?3)
             ON CONFLICT(attempt_id) DO UPDATE SET at = excluded.at, tokens = excluded.tokens
             WHERE baton_attempt_tokens.tokens != excluded.tokens",
            params![id, now(), tokens],
        )?;
    }
    for (kind, chunk) in [("stdout", data.stdout_chunk), ("stderr", data.stderr_chunk)] {
        if !chunk.is_empty() {
            connection.execute(
                "INSERT INTO baton_feed(task_id, attempt_id, kind, model, output)
                 SELECT task_id, id, ?2, model, ?3 FROM attempts WHERE id = ?1 AND status = 'running'",
                params![id, kind, chunk],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Backends;

    fn backend() -> BackendConfig {
        let backends: Backends =
            toml::from_str::<crate::config::Config>(include_str!("../config.example.toml"))
                .unwrap()
                .backends;
        backends.codex
    }

    /// The real Claude backend: a five-hour "capacity" of 80 estimate units, against which one
    /// delegated run charges hundreds. See `a_runs_own_charge_is_not_added_to_its_own_reading`.
    fn claude() -> BackendConfig {
        let mut config = backend();
        config.five_hour_capacity = 80.0;
        config.weekly_capacity = 300.0;
        config
    }

    #[test]
    fn queued_opencode_tasks_do_not_hold_slots() -> Result<()> {
        // The bug: two queued OpenCode tasks each counted the other's reserved attempt as
        // running, so with two slots both waited forever.
        let dir = tempfile::tempdir()?;
        let db = Db::open(dir.path(), true, None)?;
        for (id, status) in [("a", "queued"), ("b", "queued"), ("c", "running")] {
            let connection = db.connection()?;
            connection.execute(
                "INSERT INTO tasks (id, category, status, created) VALUES (?1, 'general', ?2, 0)",
                [id, status],
            )?;
            connection.execute(
                "INSERT INTO attempts (task_id, model, status, estimate) VALUES (?1, 'opencode', 'running', 0)",
                [id],
            )?;
        }
        assert_eq!(
            db.running_attempts("opencode", "a")?,
            1,
            "only c holds a slot"
        );
        assert_eq!(
            db.running_attempts("opencode", "c")?,
            0,
            "a task never counts itself"
        );
        Ok(())
    }

    #[test]
    fn five_hour_window_expires_independently_of_weekly_cycle() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(dir.path(), true, None)?;
        let config = backend();
        let start = 1_000_000;
        db.calibrate(Backend::Codex, Some(50.0), Some(75.0), false, start)?;
        let before = db.usage(Backend::Codex, &config, start + FIVE_HOURS - 1)?;
        assert_eq!(before.five_hour_pct, Some(50.0));
        assert_eq!(before.weekly_pct, Some(75.0));
        assert_eq!(before.five_hour_source, Source::Calibrated);
        let after = db.usage(Backend::Codex, &config, start + FIVE_HOURS)?;
        // The calibration only spoke for its own window. Past it, Santaro does not know.
        assert_eq!(after.five_hour_pct, None);
        assert_eq!(after.five_hour_source, Source::Unknown);
        assert_eq!(after.weekly_pct, Some(75.0));
        let week = db.usage(Backend::Codex, &config, start + WEEK)?;
        assert_eq!(week.weekly_pct, None);
        assert_eq!(week.weekly_reset_at_unix, Some(start + 2 * WEEK));
        Ok(())
    }

    #[test]
    fn observed_readings_anchor_usage_until_their_reset() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(dir.path(), true, None)?;
        let config = backend();
        let time = 2_000_000;
        db.observe(
            "codex",
            time,
            &Observed {
                five_pct: Some(97.0),
                five_reset: Some(time + 600),
                weekly_pct: Some(51.0),
                weekly_reset: Some(time + 6000),
            },
        )?;
        let usage = db.usage(Backend::Codex, &config, time + 1)?;
        assert_eq!(usage.five_hour_pct, Some(97.0));
        assert_eq!(usage.weekly_pct, Some(51.0));
        assert_eq!(usage.five_hour_source, Source::Observed);
        assert!(usage.available());
        // After the five-hour reset only the weekly reading still applies.
        let later = db.usage(Backend::Codex, &config, time + 601)?;
        assert_eq!(later.five_hour_source, Source::Unknown);
        assert_eq!(later.five_hour_pct, None);
        assert_eq!(later.weekly_pct, Some(51.0));
        // An older reading does not replace a newer one.
        db.observe(
            "codex",
            time - 10,
            &Observed {
                five_pct: Some(1.0),
                ..Default::default()
            },
        )?;
        assert_eq!(
            db.usage(Backend::Codex, &config, time + 1)?.five_hour_pct,
            Some(97.0)
        );
        Ok(())
    }

    /// Claude streams its `rate_limit_event` while a run is still going; the run's estimated
    /// charge lands when it finishes, after the reading. Adding that charge on top of the
    /// reading made every run count itself twice, against a placeholder capacity: the live
    /// database reported five-hour 330.4% and weekly 92.7% off a reading of 54% and 19%.
    #[test]
    fn a_runs_own_charge_is_not_added_to_its_own_reading() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(dir.path(), true, None)?;
        let config = claude();
        let time = 1_797_660_728;
        db.observe(
            "claude",
            time,
            &Observed {
                five_pct: Some(54.0),
                five_reset: Some(time + 14_872),
                weekly_pct: Some(19.0),
                weekly_reset: Some(time + 546_472),
            },
        )?;
        // The charge the run recorded on finishing, taken from the live database.
        let attempt = db.start_attempt(
            "task",
            "general",
            Backend::Claude,
            221.118_070_373,
            time,
            dir.path(),
            None,
            None,
        )?;
        db.finish_attempt(
            attempt,
            &Checkpoint {
                stdout: &[],
                stderr: &[],
                stdout_bytes: 0,
                stderr_bytes: 0,
                estimate: 221.118_070_373,
                stdout_chunk: &[],
                stderr_chunk: &[],
                tokens: None,
            },
            "completed",
            Some(0),
            None,
            None,
        )?;
        let usage = db.usage(Backend::Claude, &config, time + 351)?;
        assert_eq!(usage.five_hour_pct, Some(54.0), "the backend's own figure");
        assert_eq!(usage.weekly_pct, Some(19.0));
        assert_eq!(usage.five_hour_source, Source::Observed);
        assert!(usage.available(), "54% is not a spent window");
        // What the old `reading + charge / capacity` sum produced from these same rows. The
        // charge is still visible as load, where nothing can read it as a percentage.
        let charge = 221.118_070_373;
        assert!(
            (54.0 + charge / config.five_hour_capacity * 100.0 - 330.397_588_0).abs() < 1e-6,
            "the reported 330.4% came from this sum"
        );
        assert!(
            (19.0 + charge / config.weekly_capacity * 100.0 - 92.706_023_5).abs() < 1e-6,
            "and the reported 92.7% from this one"
        );
        assert!(usage.load > 100.0, "{}", usage.load);
        Ok(())
    }

    /// Without a reading the estimate is units of an uncalibrated capacity, so it is reported as
    /// no figure at all rather than as agy's "122% of the five-hour window".
    #[test]
    fn an_unmeasured_window_has_no_percentage_and_never_blocks_routing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(dir.path(), true, None)?;
        let config = claude();
        let time = now();
        let attempt = db.start_attempt(
            "task",
            "general",
            Backend::Agy,
            config.five_hour_capacity * 3.0,
            time,
            dir.path(),
            None,
            None,
        )?;
        let usage = db.usage(Backend::Agy, &config, time)?;
        assert_eq!(usage.five_hour_pct, None);
        assert_eq!(usage.weekly_pct, None);
        assert_eq!(usage.five_hour_source, Source::Unknown);
        assert_eq!(usage.pressure(), usage.load, "ranking still uses the load");
        assert!(
            usage.available(),
            "an estimate is not evidence that a quota is spent"
        );
        db.cancel_unstarted(attempt)?;
        assert_eq!(db.usage(Backend::Agy, &config, time)?.load, 0.0);
        Ok(())
    }

    /// A calibration is the user's own measurement, so a later delegated run cannot erase it.
    /// Before, it was stored as `pct × capacity` estimate units and one run swamped it.
    #[test]
    fn a_calibration_survives_the_next_run() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(dir.path(), true, None)?;
        let config = claude();
        let time = now();
        db.calibrate(Backend::Claude, Some(64.0), None, false, time)?;
        let attempt = db.start_attempt(
            "task",
            "general",
            Backend::Claude,
            500.0,
            time,
            dir.path(),
            None,
            None,
        )?;
        let usage = db.usage(Backend::Claude, &config, time + 60)?;
        assert_eq!(usage.five_hour_pct, Some(64.0));
        assert_eq!(usage.five_hour_source, Source::Calibrated);
        assert_eq!(usage.weekly_pct, None, "the call named only one window");
        db.cancel_unstarted(attempt)?;
        // A newer backend reading replaces the calibration; the backend knows better.
        db.observe(
            "claude",
            time + 120,
            &Observed {
                five_pct: Some(70.0),
                five_reset: Some(time + 3600),
                ..Default::default()
            },
        )?;
        let usage = db.usage(Backend::Claude, &config, time + 180)?;
        assert_eq!(usage.five_hour_pct, Some(70.0));
        assert_eq!(usage.five_hour_source, Source::Observed);
        Ok(())
    }

    #[test]
    fn a_measured_full_five_hour_window_blocks_the_backend() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open(dir.path(), true, None)?;
        let config = backend();
        let time = now();
        db.calibrate(Backend::Codex, Some(100.0), None, false, time)?;
        assert!(!db.usage(Backend::Codex, &config, time)?.available());
        Ok(())
    }
}
