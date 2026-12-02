//! Persistent project planning, execution, portability, and admin auth primitives for APM.

pub mod auth;
pub mod config;
pub mod events;
mod portability;
pub mod snapshot;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use uuid::Uuid;

const MAX_PATH_LEN: usize = 4096;
const MIN_PASSWORD_LEN: usize = 8;
const MAX_USERNAME_LEN: usize = 64;
const MAX_TOKEN_NAME_LEN: usize = 64;

/// Errors returned by the planning store.
#[derive(Debug, Error)]
pub enum Error {
    /// An underlying database operation failed.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    /// A filesystem operation failed.
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
    /// An import or export document could not be decoded or encoded.
    #[error("document error: {0}")]
    Document(#[from] serde_json::Error),
    /// The requested operation violates a planning or validation rule.
    #[error("{0}")]
    Invalid(&'static str),
}

/// Result of a planning store operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Normalize a project folder path used as its unique identifier.
pub fn normalize_project_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Invalid("project path must not be empty"));
    }
    if trimmed.len() > MAX_PATH_LEN {
        return Err(Error::Invalid("project path is too long"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "project path must not contain control characters",
        ));
    }

    // Collapse repeated forward slashes while preserving a leading double slash (UNC paths).
    let mut collapsed = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars().peekable();
    let leading_unc = trimmed.starts_with("//") && !trimmed.starts_with("///");
    if leading_unc {
        collapsed.push_str("//");
        chars.next();
        chars.next();
    }
    let mut prev_slash = false;
    for ch in chars {
        if ch == '/' {
            if !prev_slash {
                collapsed.push(ch);
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }

    // Strip trailing path separators while keeping root `/` or Windows drive roots like `C:\`.
    while collapsed.len() > 1
        && (collapsed.ends_with('/') || collapsed.ends_with('\\'))
        && !is_windows_drive_root(&collapsed)
    {
        collapsed.pop();
    }

    Ok(collapsed)
}

fn is_windows_drive_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Summary of a project visible to agents and the Web UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Project {
    pub path: String,
    pub name: String,
    pub brief: String,
    pub brief_approved: bool,
    pub approved: bool,
    pub archived: bool,
    pub require_commit: bool,
}

/// A milestone in a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Milestone {
    pub id: String,
    pub name: String,
    pub status: String,
}

/// A milestone together with its tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MilestoneDetail {
    pub id: String,
    pub name: String,
    pub status: String,
    pub tasks: Vec<Task>,
}

/// Complete view of a single project returned by `get_project`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectDetail {
    #[serde(flatten)]
    pub project: Project,
    pub milestones: Vec<MilestoneDetail>,
    pub dependencies: Vec<Dependency>,
}

/// A task and its current state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Task {
    pub id: String,
    pub milestone_id: String,
    pub name: String,
    pub requirements: String,
    pub status: String,
    pub claimed_by: Option<String>,
    pub evidence: Option<String>,
    pub commit_hash: Option<String>,
}

/// A relationship between two tasks or two milestones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub kind: String,
    pub item_id: String,
    pub prerequisite_id: String,
}

/// The class of objects connected by a dependency.
#[derive(Debug, Clone, Copy)]
pub enum DependencyKind {
    Milestone,
    Task,
}

/// Metadata returned when a task or milestone completes or changes state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemEventInfo {
    pub project_path: String,
    pub project_name: String,
    pub item_name: String,
}

/// A named MCP bearer token. The secret itself is never stored or returned after creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToken {
    pub id: i64,
    pub name: String,
    pub prefix: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

/// A connection to an APM SQLite database.
pub struct Store {
    db: Connection,
}

impl Store {
    /// Open or create a database and initialize its schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path != Path::new(":memory:") {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)
                {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS projects (
               path TEXT PRIMARY KEY,
               name TEXT NOT NULL,
               brief TEXT NOT NULL,
               brief_approved INTEGER NOT NULL DEFAULT 0,
               approved INTEGER NOT NULL DEFAULT 0,
               archived INTEGER NOT NULL DEFAULT 0,
               deleted INTEGER NOT NULL DEFAULT 0,
               deleted_at TEXT,
               require_commit INTEGER NOT NULL DEFAULT 0,
               created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
               updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
             );
             CREATE TABLE IF NOT EXISTS milestones (
               id TEXT PRIMARY KEY,
               project_path TEXT NOT NULL REFERENCES projects(path) ON DELETE CASCADE,
               name TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'pending'
             );
             CREATE TABLE IF NOT EXISTS tasks (
               id TEXT PRIMARY KEY,
               milestone_id TEXT NOT NULL REFERENCES milestones(id) ON DELETE CASCADE,
               name TEXT NOT NULL,
               requirements TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'pending',
               claimed_by TEXT,
               evidence TEXT,
               commit_hash TEXT
             );
             CREATE TABLE IF NOT EXISTS milestone_dependencies (
               item_id TEXT NOT NULL REFERENCES milestones(id) ON DELETE CASCADE,
               prerequisite_id TEXT NOT NULL REFERENCES milestones(id) ON DELETE CASCADE,
               PRIMARY KEY (item_id, prerequisite_id)
             );
             CREATE TABLE IF NOT EXISTS task_dependencies (
               item_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
               prerequisite_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
               PRIMARY KEY (item_id, prerequisite_id)
             );
             CREATE TABLE IF NOT EXISTS admin_users (
               id INTEGER PRIMARY KEY CHECK (id = 1),
               username TEXT NOT NULL UNIQUE,
               password_hash TEXT NOT NULL,
               created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
               updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
             );
             CREATE TABLE IF NOT EXISTS admin_sessions (
               token_hash BLOB PRIMARY KEY,
               expires_at INTEGER NOT NULL,
               created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS mcp_tokens (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               name TEXT NOT NULL,
               token_hash BLOB NOT NULL UNIQUE,
               prefix TEXT NOT NULL,
               created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
               last_used_at TEXT
             );
             CREATE VIEW IF NOT EXISTS ready_tasks AS
               SELECT t.id, m.project_path FROM tasks t
               JOIN milestones m ON m.id=t.milestone_id
               JOIN projects p ON p.path=m.project_path
               WHERE t.status='pending' AND m.status='pending'
                 AND p.approved=1 AND p.archived=0 AND p.deleted=0
                 AND NOT EXISTS(
                   SELECT 1 FROM milestone_dependencies d
                   JOIN milestones pre ON pre.id=d.prerequisite_id
                   WHERE d.item_id=m.id AND pre.status!='completed'
                 )
                 AND NOT EXISTS(
                   SELECT 1 FROM task_dependencies d
                   JOIN tasks pre ON pre.id=d.prerequisite_id
                   WHERE d.item_id=t.id AND pre.status!='completed'
                 );
             CREATE INDEX IF NOT EXISTS milestones_project ON milestones(project_path);
             CREATE INDEX IF NOT EXISTS tasks_milestone ON tasks(milestone_id);",
        )?;
        Ok(Self { db })
    }

    /// Create a draft project keyed by its normalized folder path.
    pub fn create_project(
        &self,
        project_path: &str,
        name: &str,
        brief: &str,
        require_commit: bool,
    ) -> Result<String> {
        let path = normalize_project_path(project_path)?;
        nonempty(name)?;
        nonempty(brief)?;
        let existing: Option<(bool, bool)> = self
            .db
            .query_row(
                "SELECT deleted, archived FROM projects WHERE path=?1",
                [&path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match existing {
            Some((true, _)) => {
                return Err(Error::Invalid(
                    "this path already has a project in Trash. Ask the user to restore it or permanently delete it, then retry. Do not create a new project for this path.",
                ))
            }
            Some((false, true)) => {
                return Err(Error::Invalid(
                    "this path already has an archived project. Ask the user to unarchive it instead of creating a new one.",
                ))
            }
            Some((false, false)) => {
                return Err(Error::Invalid(
                    "a project already exists for this path; continue it with get_project instead.",
                ))
            }
            None => {}
        }
        self.db.execute(
            "INSERT INTO projects(path,name,brief,require_commit) VALUES (?1,?2,?3,?4)",
            params![path, name.trim(), brief.trim(), require_commit],
        )?;
        Ok(path)
    }

    /// Fetch full details for a single non-deleted project by its folder path.
    pub fn get_project(&mut self, project_path: &str) -> Result<Option<ProjectDetail>> {
        let path = normalize_project_path(project_path)?;
        let tx = self.db.savepoint()?;
        let project = tx
            .query_row(
                "SELECT path,name,brief,brief_approved,approved,archived,require_commit
                 FROM projects WHERE path=?1 AND deleted=0",
                [&path],
                |row| {
                    Ok(Project {
                        path: row.get(0)?,
                        name: row.get(1)?,
                        brief: row.get(2)?,
                        brief_approved: row.get(3)?,
                        approved: row.get(4)?,
                        archived: row.get(5)?,
                        require_commit: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(project) = project else {
            return Ok(None);
        };
        let mut milestones = {
            let mut stmt = tx.prepare(
                "SELECT id,name,status FROM milestones WHERE project_path=?1 ORDER BY rowid",
            )?;
            let rows = stmt.query_map([&project.path], |row| {
                Ok(MilestoneDetail {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    status: row.get(2)?,
                    tasks: Vec::new(),
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for milestone in &mut milestones {
            let mut stmt = tx.prepare(
                "SELECT id,milestone_id,name,requirements,status,claimed_by,evidence,commit_hash
                 FROM tasks WHERE milestone_id=?1 ORDER BY rowid",
            )?;
            let rows = stmt.query_map([&milestone.id], |row| {
                Ok(Task {
                    id: row.get(0)?,
                    milestone_id: row.get(1)?,
                    name: row.get(2)?,
                    requirements: row.get(3)?,
                    status: row.get(4)?,
                    claimed_by: row.get(5)?,
                    evidence: row.get(6)?,
                    commit_hash: row.get(7)?,
                })
            })?;
            milestone.tasks = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        }
        let dependencies = {
            let mut stmt = tx.prepare(
                "SELECT 'milestone',d.item_id,d.prerequisite_id
                 FROM milestone_dependencies d JOIN milestones m ON m.id=d.item_id
                 WHERE m.project_path=?1
                 UNION ALL
                 SELECT 'task',d.item_id,d.prerequisite_id
                 FROM task_dependencies d JOIN tasks t ON t.id=d.item_id
                 JOIN milestones m ON m.id=t.milestone_id
                 WHERE m.project_path=?1",
            )?;
            let rows = stmt.query_map([&project.path], |row| {
                Ok(Dependency {
                    kind: row.get(0)?,
                    item_id: row.get(1)?,
                    prerequisite_id: row.get(2)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(Some(ProjectDetail {
            project,
            milestones,
            dependencies,
        }))
    }

    /// List non-deleted projects (optionally including archived projects).
    pub fn projects(&self, include_archived: bool) -> Result<Vec<Project>> {
        let mut stmt = self.db.prepare(
            "SELECT path,name,brief,brief_approved,approved,archived,require_commit
             FROM projects
             WHERE deleted=0 AND (?1=1 OR archived=0)
             ORDER BY name,path",
        )?;
        let rows = stmt.query_map([include_archived], |row| {
            Ok(Project {
                path: row.get(0)?,
                name: row.get(1)?,
                brief: row.get(2)?,
                brief_approved: row.get(3)?,
                approved: row.get(4)?,
                archived: row.get(5)?,
                require_commit: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Record agent-reported user approval of a project brief.
    pub fn approve_brief(&self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self.db.execute(
            "UPDATE projects SET brief_approved=1, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND deleted=0 AND archived=0 AND approved=0 AND brief_approved=0",
            [&path],
        )?;
        require_changed(n, "project not found, archived, or brief already approved")
    }

    /// Replace a draft brief before any work has been completed.
    pub fn update_brief(&self, project_path: &str, brief: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        nonempty(brief)?;
        let n = self.db.execute(
            "UPDATE projects SET brief=?2, brief_approved=0, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND deleted=0 AND archived=0 AND approved=0
             AND NOT EXISTS(
               SELECT 1 FROM milestones m JOIN tasks t ON t.milestone_id=m.id
               WHERE m.project_path=projects.path AND t.status!='pending'
             )",
            params![path, brief.trim()],
        )?;
        require_changed(
            n,
            "brief cannot be changed while work is completed or claimed, or the plan is approved",
        )
    }

    /// List milestones for an active project.
    pub fn milestones(&self, project_path: &str) -> Result<Vec<Milestone>> {
        let path = normalize_project_path(project_path)?;
        let mut stmt = self.db.prepare(
            "SELECT m.id,m.name,m.status FROM milestones m
             JOIN projects p ON p.path=m.project_path
             WHERE p.path=?1 AND p.archived=0 AND p.deleted=0 ORDER BY m.rowid",
        )?;
        let rows = stmt.query_map([&path], |row| {
            Ok(Milestone {
                id: row.get(0)?,
                name: row.get(1)?,
                status: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// List tasks for a milestone in an active project.
    pub fn tasks(&self, milestone_id: &str) -> Result<Vec<Task>> {
        let mut stmt = self.db.prepare(
            "SELECT t.id,t.milestone_id,t.name,t.requirements,t.status,t.claimed_by,t.evidence,t.commit_hash
             FROM tasks t
             JOIN milestones m ON m.id=t.milestone_id
             JOIN projects p ON p.path=m.project_path
             WHERE m.id=?1 AND p.archived=0 AND p.deleted=0 ORDER BY t.rowid",
        )?;
        let rows = stmt.query_map([milestone_id], |row| {
            Ok(Task {
                id: row.get(0)?,
                milestone_id: row.get(1)?,
                name: row.get(2)?,
                requirements: row.get(3)?,
                status: row.get(4)?,
                claimed_by: row.get(5)?,
                evidence: row.get(6)?,
                commit_hash: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// List dependency-ready tasks for an approved, active project.
    pub fn ready_tasks(&self, project_path: &str) -> Result<Vec<Task>> {
        let path = normalize_project_path(project_path)?;
        let mut stmt = self.db.prepare(
            "SELECT t.id,t.milestone_id,t.name,t.requirements,t.status,t.claimed_by,t.evidence,t.commit_hash
             FROM ready_tasks r JOIN tasks t ON t.id=r.id
             WHERE r.project_path=?1 ORDER BY t.rowid",
        )?;
        let rows = stmt.query_map([&path], |row| {
            Ok(Task {
                id: row.get(0)?,
                milestone_id: row.get(1)?,
                name: row.get(2)?,
                requirements: row.get(3)?,
                status: row.get(4)?,
                claimed_by: row.get(5)?,
                evidence: row.get(6)?,
                commit_hash: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// List task and milestone dependencies for an active project.
    pub fn dependencies(&self, project_path: &str) -> Result<Vec<Dependency>> {
        let path = normalize_project_path(project_path)?;
        let mut stmt = self.db.prepare(
            "SELECT 'milestone',d.item_id,d.prerequisite_id
             FROM milestone_dependencies d JOIN milestones m ON m.id=d.item_id
             JOIN projects p ON p.path=m.project_path
             WHERE p.path=?1 AND p.archived=0 AND p.deleted=0
             UNION ALL
             SELECT 'task',d.item_id,d.prerequisite_id
             FROM task_dependencies d JOIN tasks t ON t.id=d.item_id
             JOIN milestones m ON m.id=t.milestone_id
             JOIN projects p ON p.path=m.project_path
             WHERE p.path=?1 AND p.archived=0 AND p.deleted=0",
        )?;
        let rows = stmt.query_map([&path], |row| {
            Ok(Dependency {
                kind: row.get(0)?,
                item_id: row.get(1)?,
                prerequisite_id: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Add a milestone to an unapproved project.
    pub fn add_milestone(&self, project_path: &str, name: &str) -> Result<String> {
        let path = normalize_project_path(project_path)?;
        nonempty(name)?;
        let id = Uuid::new_v4().to_string();
        let n = self.db.execute(
            "INSERT INTO milestones(id,project_path,name)
             SELECT ?1,path,?2 FROM projects
             WHERE path=?3 AND brief_approved=1 AND approved=0 AND archived=0 AND deleted=0",
            params![id, name.trim(), path],
        )?;
        require_changed(n, "project is unavailable or its brief is not approved")?;
        self.touch_project(&path)?;
        Ok(id)
    }

    /// Add a task and its completion requirements to a draft milestone.
    pub fn add_task(&self, milestone_id: &str, name: &str, requirements: &str) -> Result<String> {
        nonempty(name)?;
        nonempty(requirements)?;
        let id = Uuid::new_v4().to_string();
        let n = self.db.execute(
            "INSERT INTO tasks(id,milestone_id,name,requirements)
             SELECT ?1,m.id,?2,?3 FROM milestones m
             JOIN projects p ON p.path=m.project_path
             WHERE m.id=?4 AND m.status='pending'
               AND p.brief_approved=1 AND p.approved=0 AND p.archived=0 AND p.deleted=0",
            params![id, name.trim(), requirements.trim(), milestone_id],
        )?;
        require_changed(n, "milestone not found or project is not a draft")?;
        Ok(id)
    }

    /// Update a pending task in a draft plan.
    pub fn update_task(&self, task_id: &str, name: &str, requirements: &str) -> Result<()> {
        nonempty(name)?;
        nonempty(requirements)?;
        let n = self.db.execute(
            "UPDATE tasks SET name=?2,requirements=?3 WHERE id=?1 AND status='pending'
             AND EXISTS(
               SELECT 1 FROM milestones m JOIN projects p ON p.path=m.project_path
               WHERE m.id=tasks.milestone_id AND m.status='pending'
                 AND p.brief_approved=1 AND p.approved=0 AND p.archived=0 AND p.deleted=0
             )",
            params![task_id, name.trim(), requirements.trim()],
        )?;
        require_changed(
            n,
            "task is unavailable or not pending, its brief is not approved, or the plan is not a draft",
        )
    }

    /// Add a same-project dependency, rejecting cycles and changes to approved plans.
    pub fn add_dependency(
        &mut self,
        kind: DependencyKind,
        item: &str,
        prerequisite: &str,
    ) -> Result<()> {
        let (table, owner_query, status_query) = match kind {
            DependencyKind::Milestone => (
                "milestone_dependencies",
                "SELECT project_path FROM milestones WHERE id=?1",
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM tasks t WHERE t.milestone_id=milestones.id AND t.status='completed') THEN 'completed' ELSE status END FROM milestones WHERE id=?1",
            ),
            DependencyKind::Task => (
                "task_dependencies",
                "SELECT m.project_path FROM tasks t JOIN milestones m ON m.id=t.milestone_id WHERE t.id=?1",
                "SELECT status FROM tasks WHERE id=?1",
            ),
        };
        let tx = self.db.savepoint()?;
        let owner = |id: &str| -> rusqlite::Result<Option<String>> {
            tx.query_row(owner_query, [id], |r| r.get(0)).optional()
        };
        let project = owner(item)?.ok_or(Error::Invalid("item not found"))?;
        if owner(prerequisite)?.as_deref() != Some(project.as_str()) {
            return Err(Error::Invalid("dependency must belong to the same project"));
        }
        let draft: bool = tx.query_row(
            "SELECT brief_approved=1 AND approved=0 AND archived=0 AND deleted=0 FROM projects WHERE path=?1",
            [&project],
            |r| r.get(0),
        )?;
        if !draft {
            return Err(Error::Invalid("project is not a draft"));
        }
        let status: String = tx.query_row(status_query, [item], |row| row.get(0))?;
        if status != "pending" {
            return Err(Error::Invalid(
                "completed or claimed work cannot be changed",
            ));
        }
        let cyclic: bool = tx.query_row(
            &format!(
                "WITH RECURSIVE ancestors(id) AS (
                   SELECT ?1 UNION SELECT d.prerequisite_id FROM {table} d JOIN ancestors a ON d.item_id=a.id
                 ) SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)"
            ),
            params![prerequisite, item],
            |r| r.get(0),
        )?;
        if cyclic {
            return Err(Error::Invalid("dependency would create a cycle"));
        }
        tx.execute(
            &format!("INSERT INTO {table}(item_id,prerequisite_id) VALUES (?1,?2)"),
            params![item, prerequisite],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Remove a dependency from pending work in a draft plan.
    pub fn remove_dependency(
        &self,
        kind: DependencyKind,
        item: &str,
        prerequisite: &str,
    ) -> Result<()> {
        let (table, check) = match kind {
            DependencyKind::Milestone => (
                "milestone_dependencies",
                "SELECT 1 FROM milestones m JOIN projects p ON p.path=m.project_path
                 WHERE m.id=?1 AND m.status='pending'
                   AND NOT EXISTS(SELECT 1 FROM tasks t WHERE t.milestone_id=m.id AND t.status='completed')
                   AND p.brief_approved=1 AND p.approved=0 AND p.archived=0 AND p.deleted=0",
            ),
            DependencyKind::Task => (
                "task_dependencies",
                "SELECT 1 FROM tasks t JOIN milestones m ON m.id=t.milestone_id
                 JOIN projects p ON p.path=m.project_path
                 WHERE t.id=?1 AND t.status='pending' AND m.status='pending'
                   AND p.brief_approved=1 AND p.approved=0 AND p.archived=0 AND p.deleted=0",
            ),
        };
        let n = self.db.execute(
            &format!(
                "DELETE FROM {table} WHERE item_id=?1 AND prerequisite_id=?2 AND EXISTS({check})"
            ),
            params![item, prerequisite],
        )?;
        require_changed(n, "dependency not found or work cannot be changed")
    }

    /// Reopen an approved plan for changes after active tasks have been released.
    pub fn revise_plan(&self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self.db.execute(
            "UPDATE projects SET approved=0, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND approved=1 AND archived=0 AND deleted=0
             AND NOT EXISTS(
               SELECT 1 FROM milestones m JOIN tasks t ON t.milestone_id=m.id
               WHERE m.project_path=projects.path AND t.status='in_progress'
             )",
            [&path],
        )?;
        require_changed(n, "project is unavailable or has claimed tasks")
    }

    /// Record agent-reported approval for a complete draft plan.
    pub fn approve(&self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self.db.execute(
            &format!(
                "UPDATE projects SET approved=1, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND deleted=0 AND archived=0 AND approved=0 AND brief_approved=1
               AND EXISTS(SELECT 1 FROM milestones WHERE project_path=projects.path)
               AND NOT EXISTS(
                 SELECT 1 FROM milestones m WHERE m.project_path=projects.path
                 AND NOT EXISTS(SELECT 1 FROM tasks t WHERE t.milestone_id=m.id)
               )
               AND NOT ({})",
                portability::DEPENDENCY_CYCLE_SQL
            ),
            [&path],
        )?;
        require_changed(
            n,
            "project must be a draft with tasks in every milestone and no dependency cycles",
        )
    }

    /// Change the commit policy before the plan is approved or any task is completed.
    pub fn set_commit_requirement(&self, project_path: &str, required: bool) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self.db.execute(
            "UPDATE projects SET require_commit=?2, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND deleted=0 AND archived=0 AND approved=0
             AND NOT EXISTS(
               SELECT 1 FROM milestones m JOIN tasks t ON t.milestone_id=m.id
               WHERE m.project_path=projects.path AND t.status!='pending'
             )",
            params![path, required],
        )?;
        require_changed(
            n,
            "commit policy cannot be changed while the plan is approved or work is completed or claimed",
        )
    }

    /// Atomically claim a pending task whose dependencies are complete.
    pub fn claim_task(&self, task_id: &str, agent: &str) -> Result<ItemEventInfo> {
        nonempty(agent)?;
        let n = self.db.execute(
            "UPDATE tasks SET status='in_progress', claimed_by=?2
             WHERE id=?1 AND id IN (SELECT id FROM ready_tasks)",
            params![task_id, agent.trim()],
        )?;
        require_changed(n, "task is unavailable, blocked, or already claimed")?;
        let info = self.task_event_info(task_id)?;
        self.touch_project(&info.project_path)?;
        Ok(info)
    }

    /// Release a claim held by the named agent.
    pub fn release_task(&self, task_id: &str, agent: &str) -> Result<ItemEventInfo> {
        let n = self.db.execute(
            "UPDATE tasks SET status='pending', claimed_by=NULL
             WHERE id=?1 AND status='in_progress' AND claimed_by=?2
               AND EXISTS(SELECT 1 FROM milestones m JOIN projects p ON p.path=m.project_path
                          WHERE m.id=tasks.milestone_id AND p.archived=0 AND p.deleted=0)",
            params![task_id, agent],
        )?;
        require_changed(n, "task is not claimed by this agent")?;
        let info = self.task_event_info(task_id)?;
        self.touch_project(&info.project_path)?;
        Ok(info)
    }

    /// Release a claimed task through an administrative action.
    pub fn force_release_task(&self, task_id: &str) -> Result<ItemEventInfo> {
        let n = self.db.execute(
            "UPDATE tasks SET status='pending', claimed_by=NULL
             WHERE id=?1 AND status='in_progress'",
            [task_id],
        )?;
        require_changed(n, "task is not claimed")?;
        let info = self.task_event_info(task_id)?;
        self.touch_project(&info.project_path)?;
        Ok(info)
    }

    /// Complete a claimed task with evidence and, if required, a commit identifier.
    pub fn complete_task(
        &self,
        task_id: &str,
        agent: &str,
        evidence: &str,
        commit_hash: Option<&str>,
    ) -> Result<ItemEventInfo> {
        nonempty(evidence)?;
        let commit = commit_hash.map(str::trim).filter(|s| !s.is_empty());
        if let Some(hash) = commit {
            if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err(Error::Invalid(
                    "commit identifier must be a full Git object ID",
                ));
            }
        }
        let n = self.db.execute(
            "UPDATE tasks SET status='completed', evidence=?3, commit_hash=?4, claimed_by=NULL
             WHERE id=?1 AND status='in_progress' AND claimed_by=?2
               AND EXISTS(SELECT 1 FROM milestones m JOIN projects p ON p.path=m.project_path
                          WHERE m.id=tasks.milestone_id AND p.archived=0 AND p.deleted=0
                            AND (p.require_commit=0 OR ?4 IS NOT NULL))",
            params![task_id, agent, evidence.trim(), commit],
        )?;
        if n == 0 {
            let missing_commit: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks t
                 JOIN milestones m ON m.id=t.milestone_id
                 JOIN projects p ON p.path=m.project_path
                 WHERE t.id=?1 AND t.status='in_progress' AND t.claimed_by=?2
                   AND p.archived=0 AND p.deleted=0 AND p.require_commit=1 AND ?3 IS NULL)",
                params![task_id, agent, commit],
                |row| row.get(0),
            )?;
            return Err(Error::Invalid(if missing_commit {
                "this project requires a full commit object ID"
            } else {
                "task is unavailable or not claimed by this agent"
            }));
        }
        let info = self.task_event_info(task_id)?;
        self.touch_project(&info.project_path)?;
        Ok(info)
    }

    /// Complete a milestone after every task has completed.
    pub fn complete_milestone(&self, milestone_id: &str) -> Result<ItemEventInfo> {
        let n = self.db.execute(
            "UPDATE milestones SET status='completed'
             WHERE id=?1 AND status='pending'
               AND EXISTS(SELECT 1 FROM projects p WHERE p.path=milestones.project_path AND p.approved=1 AND p.archived=0 AND p.deleted=0)
               AND EXISTS(SELECT 1 FROM tasks t WHERE t.milestone_id=milestones.id)
               AND NOT EXISTS(SELECT 1 FROM tasks t WHERE t.milestone_id=milestones.id AND t.status!='completed')
               AND NOT EXISTS(
                 SELECT 1 FROM milestone_dependencies d JOIN milestones pre ON pre.id=d.prerequisite_id
                 WHERE d.item_id=milestones.id AND pre.status!='completed'
               )",
            [milestone_id],
        )?;
        require_changed(
            n,
            "milestone is unavailable or has incomplete tasks or dependencies",
        )?;
        let info = self.milestone_event_info(milestone_id)?;
        self.touch_project(&info.project_path)?;
        Ok(info)
    }

    /// Archive a project if no tasks are currently claimed.
    pub fn archive(&self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self.db.execute(
            "UPDATE projects SET archived=1, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND archived=0 AND deleted=0
             AND NOT EXISTS(
               SELECT 1 FROM milestones m JOIN tasks t ON t.milestone_id=m.id
               WHERE m.project_path=projects.path AND t.status='in_progress'
             )",
            [&path],
        )?;
        require_changed(
            n,
            "project not found, already archived, or has claimed tasks",
        )
    }

    /// Restore an archived project to active status.
    pub fn unarchive(&self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self.db.execute(
            "UPDATE projects SET archived=0, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND archived=1 AND deleted=0",
            [&path],
        )?;
        require_changed(n, "project not found or not archived")
    }

    /// Soft-delete a project (moves it to Trash; releases any in-progress claims).
    /// Agents can only soft-delete; permanent removal requires an admin action.
    pub fn soft_delete_project(&mut self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let tx = self.db.savepoint()?;
        let n = tx.execute(
            "UPDATE projects
             SET deleted=1,
                 deleted_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND deleted=0",
            [&path],
        )?;
        require_changed(n, "project not found or already deleted")?;
        tx.execute(
            "UPDATE tasks SET status='pending', claimed_by=NULL
             WHERE status='in_progress'
               AND milestone_id IN (SELECT id FROM milestones WHERE project_path=?1)",
            [&path],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Restore a soft-deleted project from Trash (admin only).
    pub fn restore_project(&self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self.db.execute(
            "UPDATE projects
             SET deleted=0, deleted_at=NULL, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE path=?1 AND deleted=1",
            [&path],
        )?;
        require_changed(n, "project not found in trash")
    }

    /// Permanently delete a project and all its milestones, tasks, and dependencies (admin only).
    pub fn hard_delete_project(&self, project_path: &str) -> Result<()> {
        let path = normalize_project_path(project_path)?;
        let n = self
            .db
            .execute("DELETE FROM projects WHERE path=?1", [&path])?;
        require_changed(n, "project not found")
    }

    /// Return whether a Web UI admin account has been configured.
    pub fn has_admin(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM admin_users WHERE id=1)",
            [],
            |r| r.get(0),
        )?)
    }

    /// Return the configured Web UI admin username, if any.
    pub fn admin_username(&self) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT username FROM admin_users WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Create the initial Web UI admin account on first visit.
    pub fn setup_admin(&mut self, username: &str, password: &str) -> Result<()> {
        let username = validate_username(username)?;
        validate_password(password)?;
        let hash = auth::hash_password(password)?;
        let tx = self.db.savepoint()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM admin_users WHERE id=1)",
            [],
            |r| r.get(0),
        )?;
        if exists {
            return Err(Error::Invalid("admin account is already configured"));
        }
        tx.execute(
            "INSERT INTO admin_users(id,username,password_hash) VALUES (1,?1,?2)",
            params![username, hash],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Verify Web UI admin credentials.
    pub fn authenticate_admin(&self, username: &str, password: &str) -> Result<bool> {
        let row: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT username, password_hash FROM admin_users WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((stored_user, stored_hash)) = row else {
            return Ok(false);
        };
        let password_ok = auth::verify_password(password, &stored_hash);
        let user_ok = auth::constant_time_eq(username.trim().as_bytes(), stored_user.as_bytes());
        Ok(user_ok && password_ok)
    }

    /// Change the Web UI admin password and revoke all existing sessions.
    pub fn change_admin_password(
        &mut self,
        current_password: &str,
        new_password: &str,
    ) -> Result<()> {
        validate_password(new_password)?;
        let stored_hash: Option<String> = self
            .db
            .query_row(
                "SELECT password_hash FROM admin_users WHERE id=1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(stored_hash) = stored_hash else {
            return Err(Error::Invalid("admin account is not configured"));
        };
        if !auth::verify_password(current_password, &stored_hash) {
            return Err(Error::Invalid("current password is incorrect"));
        }
        let new_hash = auth::hash_password(new_password)?;
        let tx = self.db.savepoint()?;
        tx.execute(
            "UPDATE admin_users
             SET password_hash=?1, updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE id=1",
            [new_hash],
        )?;
        tx.execute("DELETE FROM admin_sessions", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Reset the Web UI admin account and clear all active sessions (CLI recovery).
    pub fn reset_admin(&mut self) -> Result<()> {
        let tx = self.db.savepoint()?;
        tx.execute("DELETE FROM admin_sessions", [])?;
        tx.execute("DELETE FROM admin_users", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Create a new authenticated Web UI session and return its opaque cookie token.
    pub fn create_session(&self, ttl_secs: i64) -> Result<String> {
        let now = unix_now();
        let expires_at = now.saturating_add(ttl_secs.max(60));
        let token = auth::generate_session_token()?;
        let token_hash = auth::hash_token(&token);
        self.db
            .execute("DELETE FROM admin_sessions WHERE expires_at<=?1", [now])?;
        self.db.execute(
            "INSERT INTO admin_sessions(token_hash,expires_at,created_at) VALUES (?1,?2,?3)",
            params![token_hash.as_slice(), expires_at, now],
        )?;
        Ok(token)
    }

    /// Check whether a session cookie token is valid and unexpired.
    pub fn validate_session(&self, token: &str) -> Result<bool> {
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(false);
        }
        let now = unix_now();
        let token_hash = auth::hash_token(token);
        let valid: bool = self.db.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM admin_sessions s
               JOIN admin_users u ON u.id=1
               WHERE s.token_hash=?1 AND s.expires_at>?2
             )",
            params![token_hash.as_slice(), now],
            |r| r.get(0),
        )?;
        Ok(valid)
    }

    /// Delete a specific Web UI session on logout.
    pub fn delete_session(&self, token: &str) -> Result<()> {
        let token_hash = auth::hash_token(token);
        self.db.execute(
            "DELETE FROM admin_sessions WHERE token_hash=?1",
            [token_hash.as_slice()],
        )?;
        Ok(())
    }

    /// Create a named MCP bearer token and return it with its one-time plaintext secret.
    pub fn create_mcp_token(&self, name: &str) -> Result<(McpToken, String)> {
        let name = validate_token_name(name)?;
        let secret = auth::generate_mcp_token()?;
        let token_hash = auth::hash_token(&secret);
        let prefix = &secret[..auth::MCP_TOKEN_DISPLAY_LEN];
        self.db.execute(
            "INSERT INTO mcp_tokens(name,token_hash,prefix) VALUES (?1,?2,?3)",
            params![name, token_hash.as_slice(), prefix],
        )?;
        let id = self.db.last_insert_rowid();
        let token = self.db.query_row(
            "SELECT id,name,prefix,created_at,last_used_at FROM mcp_tokens WHERE id=?1",
            [id],
            mcp_token_row,
        )?;
        Ok((token, secret))
    }

    /// List all MCP bearer tokens, oldest first. Secrets are never included.
    pub fn mcp_tokens(&self) -> Result<Vec<McpToken>> {
        let mut stmt = self
            .db
            .prepare("SELECT id,name,prefix,created_at,last_used_at FROM mcp_tokens ORDER BY id")?;
        let tokens = stmt
            .query_map([], mcp_token_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tokens)
    }

    /// Count MCP bearer tokens, used to warn at startup when none exist.
    pub fn mcp_token_count(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT COUNT(*) FROM mcp_tokens", [], |r| r.get(0))?)
    }

    /// Revoke an MCP bearer token immediately by deleting its hash.
    pub fn revoke_mcp_token(&self, id: i64) -> Result<()> {
        let n = self
            .db
            .execute("DELETE FROM mcp_tokens WHERE id=?1", [id])?;
        require_changed(n, "token not found")
    }

    /// Check a presented bearer token and record its use when it is valid.
    pub fn authenticate_mcp_token(&self, token: &str) -> Result<bool> {
        if !auth::is_mcp_token_format(token) {
            return Ok(false);
        }
        let token_hash = auth::hash_token(token);
        let n = self.db.execute(
            "UPDATE mcp_tokens SET last_used_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE token_hash=?1",
            [token_hash.as_slice()],
        )?;
        Ok(n > 0)
    }

    fn touch_project(&self, project_path: &str) -> Result<()> {
        self.db.execute(
            "UPDATE projects SET updated_at=strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE path=?1",
            [project_path],
        )?;
        Ok(())
    }

    fn task_event_info(&self, task_id: &str) -> Result<ItemEventInfo> {
        Ok(self.db.query_row(
            "SELECT p.path, p.name, t.name
             FROM tasks t
             JOIN milestones m ON m.id=t.milestone_id
             JOIN projects p ON p.path=m.project_path
             WHERE t.id=?1",
            [task_id],
            |row| {
                Ok(ItemEventInfo {
                    project_path: row.get(0)?,
                    project_name: row.get(1)?,
                    item_name: row.get(2)?,
                })
            },
        )?)
    }

    fn milestone_event_info(&self, milestone_id: &str) -> Result<ItemEventInfo> {
        Ok(self.db.query_row(
            "SELECT p.path, p.name, m.name
             FROM milestones m
             JOIN projects p ON p.path=m.project_path
             WHERE m.id=?1",
            [milestone_id],
            |row| {
                Ok(ItemEventInfo {
                    project_path: row.get(0)?,
                    project_name: row.get(1)?,
                    item_name: row.get(2)?,
                })
            },
        )?)
    }
}

fn validate_username(username: &str) -> Result<&str> {
    let trimmed = username.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_USERNAME_LEN {
        return Err(Error::Invalid(
            "username must be between 1 and 64 characters",
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "username must not contain control characters",
        ));
    }
    Ok(trimmed)
}

fn validate_token_name(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_TOKEN_NAME_LEN {
        return Err(Error::Invalid(
            "token name must be between 1 and 64 characters",
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "token name must not contain control characters",
        ));
    }
    Ok(trimmed)
}

fn mcp_token_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<McpToken> {
    Ok(McpToken {
        id: row.get(0)?,
        name: row.get(1)?,
        prefix: row.get(2)?,
        created_at: row.get(3)?,
        last_used_at: row.get(4)?,
    })
}

fn validate_password(password: &str) -> Result<()> {
    if password.len() < MIN_PASSWORD_LEN {
        return Err(Error::Invalid("password must be at least 8 characters"));
    }
    if password.len() > 256 {
        return Err(Error::Invalid("password must be at most 256 characters"));
    }
    Ok(())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn nonempty(value: &str) -> Result<()> {
    if value.trim().is_empty() {
        Err(Error::Invalid("value must not be empty"))
    } else {
        Ok(())
    }
}

fn require_changed(count: usize, message: &'static str) -> Result<()> {
    if count == 0 {
        Err(Error::Invalid(message))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_unix_and_windows_project_paths() {
        assert_eq!(
            normalize_project_path(" /workspace/my-app/// ").unwrap(),
            "/workspace/my-app"
        );
        assert_eq!(normalize_project_path("/").unwrap(), "/");
        assert_eq!(
            normalize_project_path("~/code/project/").unwrap(),
            "~/code/project"
        );
        assert_eq!(
            normalize_project_path("C:\\work\\app\\").unwrap(),
            "C:\\work\\app"
        );
        assert_eq!(normalize_project_path("C:\\").unwrap(), "C:\\");
        assert_eq!(normalize_project_path("/a//b///c/").unwrap(), "/a/b/c");
        assert!(normalize_project_path("   ").is_err());
        assert!(normalize_project_path("/bad\0path").is_err());
    }
}
