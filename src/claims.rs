//! File claims with leases: the lock and intention system for delegated runs.
//!
//! Claims live in the shared state database, so every router process (the
//! orchestrator's and each worker's) sees the same ones. A claim is one of:
//!
//! - `write`: the run will edit this path. One writer per path in the shared tree.
//! - `read`: the run reads this path; any number may hold one.
//! - `intent`: the run expects to touch this path later. Never blocks anything;
//!   overlaps are logged so the orchestrator can plan around them.
//!
//! A run whose writes overlap a live writer or reader of the shared tree does not
//! wait when the directory is a git repository: it gets an isolated worktree
//! (`isolated` claims) and merges back when done. Claims are leases: a running
//! task renews them, and a crashed one's expire on their own.

use crate::db::{Db, now};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Write,
    Read,
    Intent,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Read => "read",
            Self::Intent => "intent",
        }
    }
}

/// What a task asks to claim, as absolute normalized paths.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub writes: Vec<String>,
    pub reads: Vec<String>,
    pub intents: Vec<String>,
    /// The worker task this one was delegated from. Its claims never block this task: the
    /// parent waits on it, so waiting on the parent would deadlock both.
    pub parent: Option<String>,
}

pub enum Decision {
    /// Claims granted in the shared tree.
    Shared,
    /// Overlaps a live writer or reader: run in an isolated worktree.
    Isolate { holder: String, path: String },
    /// Overlaps and cannot isolate (not a git repository): wait.
    Wait { holder: String, path: String },
}

/// Lowercase forward-slash path without a trailing slash, for overlap checks.
pub fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    // Windows verbatim paths (from canonicalize) name the same file as plain ones.
    let path = path
        .strip_prefix("//?/UNC/")
        .map(|rest| format!("//{rest}"))
        .or_else(|| path.strip_prefix("//?/").map(str::to_string))
        .unwrap_or(path);
    let path = if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    };
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "." => {}
            "" if !out.is_empty() => {}
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
            }
            part => out.push(part),
        }
    }
    out.join("/")
}

/// `file` (relative to `dir`, or absolute) as a claim path.
pub fn resolve(dir: &Path, file: &str) -> String {
    let file = file.trim();
    let path = Path::new(file);
    if path.is_absolute() {
        normalize(file)
    } else if file.is_empty() || file == "." {
        normalize(&dir.to_string_lossy())
    } else {
        normalize(&dir.join(file).to_string_lossy())
    }
}

/// Whether two claim paths cover any of the same files.
pub fn overlaps(a: &str, b: &str) -> bool {
    a == b || b.starts_with(&format!("{a}/")) || a.starts_with(&format!("{b}/"))
}

#[derive(Serialize)]
pub struct LiveClaim {
    pub task_id: String,
    pub path: String,
    pub mode: String,
    pub isolated: bool,
    pub granted: i64,
    pub expires: i64,
}

#[derive(Serialize)]
pub struct ClaimEvent {
    pub id: i64,
    pub at: i64,
    pub task_id: String,
    pub event: String,
    pub paths: Vec<String>,
    pub detail: Option<String>,
}

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS claims (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL,
    path TEXT NOT NULL,
    mode TEXT NOT NULL CHECK (mode IN ('write', 'read', 'intent')),
    isolated INTEGER NOT NULL DEFAULT 0,
    granted INTEGER NOT NULL,
    expires INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS claims_task ON claims(task_id);
CREATE TABLE IF NOT EXISTS claim_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    task_id TEXT NOT NULL,
    event TEXT NOT NULL,
    paths TEXT NOT NULL DEFAULT '[]',
    detail TEXT
);
";

fn log(
    connection: &Connection,
    task: &str,
    event: &str,
    paths: &[String],
    detail: Option<&str>,
) -> Result<()> {
    connection.execute(
        "INSERT INTO claim_events (at, task_id, event, paths, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![now(), task, event, serde_json::to_string(paths)?, detail],
    )?;
    Ok(())
}

/// Drops expired leases, logging each task whose claims lapsed.
fn sweep(connection: &Connection, time: i64) -> Result<()> {
    let mut query = connection.prepare(
        "SELECT task_id, group_concat(path, char(10)) FROM claims WHERE expires <= ?1 GROUP BY task_id",
    )?;
    let lapsed = query
        .query_map([time], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (task, paths) in lapsed {
        let paths: Vec<String> = paths.lines().map(str::to_string).collect();
        log(
            connection,
            &task,
            "claim.expired",
            &paths,
            Some("No heartbeat: the run stopped without releasing its claims"),
        )?;
    }
    connection.execute("DELETE FROM claims WHERE expires <= ?1", [time])?;
    Ok(())
}

fn live(connection: &Connection, exclude: &str) -> Result<Vec<(String, String, Mode, bool)>> {
    let mut query = connection.prepare(
        "SELECT task_id, path, mode, isolated FROM claims WHERE task_id != ?1 ORDER BY id",
    )?;
    let rows = query
        .query_map([exclude], |row| {
            let mode = match row.get::<_, String>(2)?.as_str() {
                "write" => Mode::Write,
                "read" => Mode::Read,
                _ => Mode::Intent,
            };
            Ok((row.get(0)?, row.get(1)?, mode, row.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

impl Db {
    /// Decides and, unless the task must wait, grants its claims in one step.
    /// Call under the admission lock so two routers never grant the same path.
    pub fn claim(
        &self,
        task: &str,
        request: &Request,
        can_isolate: bool,
        lease: u64,
    ) -> Result<Decision> {
        let connection = self.connection()?;
        let time = now();
        sweep(&connection, time)?;
        let mut others = live(&connection, task)?;
        if let Some(parent) = &request.parent {
            others.retain(|(holder, ..)| holder != parent);
        }
        // Only the shared tree can collide physically; isolated runs meet at merge time.
        let blocker = request.writes.iter().find_map(|mine| {
            others
                .iter()
                .find(|(_, theirs, mode, isolated)| {
                    !isolated && matches!(mode, Mode::Write | Mode::Read) && overlaps(mine, theirs)
                })
                .map(|(holder, theirs, ..)| (holder.clone(), theirs.clone()))
        });
        let blocker = blocker.or_else(|| {
            request.reads.iter().find_map(|mine| {
                others
                    .iter()
                    .find(|(_, theirs, mode, isolated)| {
                        !isolated && *mode == Mode::Write && overlaps(mine, theirs)
                    })
                    .map(|(holder, theirs, ..)| (holder.clone(), theirs.clone()))
            })
        });
        let isolated = match blocker {
            Some((holder, path)) if !can_isolate => {
                return Ok(Decision::Wait { holder, path });
            }
            Some(_) => true,
            None => false,
        };
        // Soft intents never block; they warn both sides of a likely collision.
        let mine = request
            .writes
            .iter()
            .chain(&request.reads)
            .chain(&request.intents);
        let mut predicted = Vec::new();
        for path in mine {
            for (holder, theirs, mode, _) in &others {
                let soft = *mode == Mode::Intent || request.intents.contains(path);
                let both_read = *mode == Mode::Read && request.reads.contains(path);
                if soft && !both_read && overlaps(path, theirs) && !predicted.contains(theirs) {
                    predicted.push(theirs.clone());
                    log(
                        &connection,
                        task,
                        "claim.intent_overlap",
                        &[path.clone(), theirs.clone()],
                        Some(&format!("{holder} also plans to work here")),
                    )?;
                }
            }
        }
        let expires = time + lease as i64;
        for (mode, paths) in [
            (Mode::Write, &request.writes),
            (Mode::Read, &request.reads),
            (Mode::Intent, &request.intents),
        ] {
            for path in paths {
                connection.execute(
                    "INSERT INTO claims (task_id, path, mode, isolated, granted, expires) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![task, path, mode.name(), isolated, time, expires],
                )?;
            }
        }
        let all: Vec<String> = request
            .writes
            .iter()
            .chain(&request.reads)
            .chain(&request.intents)
            .cloned()
            .collect();
        log(
            &connection,
            task,
            "claim.granted",
            &all,
            isolated.then_some("isolated worktree"),
        )?;
        Ok(match blocker {
            Some((holder, path)) => Decision::Isolate { holder, path },
            None => Decision::Shared,
        })
    }

    /// Extends a running task's leases.
    pub fn renew_claims(&self, task: &str, lease: u64) -> Result<()> {
        self.connection()?.execute(
            "UPDATE claims SET expires = ?2 WHERE task_id = ?1",
            params![task, now() + lease as i64],
        )?;
        Ok(())
    }

    pub fn release_claims(&self, task: &str) -> Result<()> {
        let connection = self.connection()?;
        let released = connection.execute("DELETE FROM claims WHERE task_id = ?1", [task])?;
        if released > 0 {
            log(&connection, task, "claim.released", &[], None)?;
        }
        Ok(())
    }

    /// Whether any live writer or reader other than `task` holds one of `paths` in the shared tree.
    pub fn shared_holder(&self, task: &str, paths: &[String]) -> Result<Option<String>> {
        let connection = self.connection()?;
        sweep(&connection, now())?;
        Ok(live(&connection, task)?
            .into_iter()
            .find(|(_, theirs, mode, isolated)| {
                !isolated
                    && *mode != Mode::Intent
                    && paths.iter().any(|path| overlaps(path, theirs))
            })
            .map(|(holder, ..)| holder))
    }

    pub fn claim_event(
        &self,
        task: &str,
        event: &str,
        paths: &[String],
        detail: Option<&str>,
    ) -> Result<()> {
        log(&*self.connection()?, task, event, paths, detail)
    }

    /// Live claims and recent claim events, for Baton and list_claims.
    pub fn claims_snapshot(connection: &Connection, events: u32) -> Result<serde_json::Value> {
        let time = now();
        let mut query = connection.prepare(
            "SELECT task_id, path, mode, isolated, granted, expires FROM claims WHERE expires > ?1 ORDER BY id",
        )?;
        let claims = query
            .query_map([time], |row| {
                Ok(LiveClaim {
                    task_id: row.get(0)?,
                    path: row.get(1)?,
                    mode: row.get(2)?,
                    isolated: row.get(3)?,
                    granted: row.get(4)?,
                    expires: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut query = connection.prepare(
            "SELECT id, at, task_id, event, paths, detail FROM claim_events ORDER BY id DESC LIMIT ?1",
        )?;
        let events = query
            .query_map([events], |row| {
                let paths: String = row.get(4)?;
                Ok(ClaimEvent {
                    id: row.get(0)?,
                    at: row.get(1)?,
                    task_id: row.get(2)?,
                    event: row.get(3)?,
                    paths: serde_json::from_str(&paths).unwrap_or_default(),
                    detail: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(serde_json::json!({ "now": time, "claims": claims, "events": events }))
    }

    pub fn claims_json(&self, events: u32) -> Result<serde_json::Value> {
        Self::claims_snapshot(&*self.connection()?, events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), true, None).unwrap();
        (dir, db)
    }

    fn writes(paths: &[&str]) -> Request {
        Request {
            writes: paths.iter().map(|p| normalize(p)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn normalizes_and_overlaps_by_path_prefix() {
        assert_eq!(normalize("C:\\Repo\\./src\\..\\src\\a.ts"), {
            if cfg!(windows) {
                "c:/repo/src/a.ts"
            } else {
                "C:/Repo/src/a.ts"
            }
        });
        assert_eq!(
            normalize(r"\\?\C:\Repo\src\a.ts"),
            normalize(r"C:\Repo\src\a.ts")
        );
        assert!(overlaps("/r/src", "/r/src/a.ts"));
        assert!(!overlaps("/r/src", "/r/srcx/a.ts"));
        assert_eq!(resolve(Path::new("/r"), "."), normalize("/r"));
    }

    #[test]
    fn overlapping_writers_isolate_or_wait_and_disjoint_ones_share() {
        let (_dir, db) = db();
        assert!(matches!(
            db.claim("a", &writes(&["/r/src/a.ts"]), true, 60).unwrap(),
            Decision::Shared
        ));
        assert!(matches!(
            db.claim("b", &writes(&["/r/src/b.ts"]), true, 60).unwrap(),
            Decision::Shared
        ));
        assert!(matches!(
            db.claim("c", &writes(&["/r/src"]), true, 60).unwrap(),
            Decision::Isolate { .. }
        ));
        // An isolated writer does not block the shared tree.
        assert!(matches!(
            db.claim("d", &writes(&["/r/lib"]), true, 60).unwrap(),
            Decision::Shared
        ));
        assert!(matches!(
            db.claim("e", &writes(&["/r/src/a.ts"]), false, 60).unwrap(),
            Decision::Wait { .. }
        ));
        db.release_claims("a").unwrap();
        assert!(
            db.shared_holder("x", &[normalize("/r/src/a.ts")])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn readers_share_and_intents_never_block() {
        let (_dir, db) = db();
        let read = Request {
            reads: vec![normalize("/r/a")],
            ..Default::default()
        };
        assert!(matches!(
            db.claim("a", &read, false, 60).unwrap(),
            Decision::Shared
        ));
        assert!(matches!(
            db.claim("b", &read, false, 60).unwrap(),
            Decision::Shared
        ));
        let intent = Request {
            intents: vec![normalize("/r/a")],
            ..Default::default()
        };
        assert!(matches!(
            db.claim("c", &intent, false, 60).unwrap(),
            Decision::Shared
        ));
        assert!(matches!(
            db.claim("d", &writes(&["/r/a"]), false, 60).unwrap(),
            Decision::Wait { .. }
        ));
        let snapshot = db.claims_json(50).unwrap();
        assert_eq!(snapshot["claims"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_delegated_subtask_works_on_its_parents_files() {
        let (_dir, db) = db();
        db.claim("parent", &writes(&["/r/a"]), false, 60).unwrap();
        let child = Request {
            parent: Some("parent".into()),
            ..writes(&["/r/a"])
        };
        assert!(matches!(
            db.claim("child", &child, false, 60).unwrap(),
            Decision::Shared
        ));
        // Anyone else still waits for both.
        assert!(matches!(
            db.claim("other", &writes(&["/r/a"]), false, 60).unwrap(),
            Decision::Wait { .. }
        ));
    }

    #[test]
    fn expired_leases_free_their_paths() {
        let (_dir, db) = db();
        db.claim("a", &writes(&["/r/a"]), false, 60).unwrap();
        db.connection()
            .unwrap()
            .execute("UPDATE claims SET expires = 0", [])
            .unwrap();
        assert!(matches!(
            db.claim("b", &writes(&["/r/a"]), false, 60).unwrap(),
            Decision::Shared
        ));
        let snapshot = db.claims_json(50).unwrap();
        assert!(
            snapshot["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["event"] == "claim.expired")
        );
    }
}
