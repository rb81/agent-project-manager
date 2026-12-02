use crate::{Dependency, Result, Store, Task};
use serde::Serialize;

/// Complete workspace snapshot served to the authenticated Web UI.
#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub projects: Vec<SnapshotProject>,
}

/// Full project record including archive and soft-delete state.
#[derive(Debug, Serialize)]
pub struct SnapshotProject {
    pub path: String,
    pub name: String,
    pub brief: String,
    pub brief_approved: bool,
    pub approved: bool,
    pub archived: bool,
    pub deleted: bool,
    pub deleted_at: Option<String>,
    pub require_commit: bool,
    pub created_at: String,
    pub updated_at: String,
    pub milestones: Vec<SnapshotMilestone>,
    pub dependencies: Vec<Dependency>,
}

/// Milestone and its tasks in the Web UI snapshot.
#[derive(Debug, Serialize)]
pub struct SnapshotMilestone {
    pub id: String,
    pub name: String,
    pub status: String,
    pub tasks: Vec<Task>,
}

impl Store {
    /// Read a consistent snapshot of all projects (active, archived, and soft-deleted).
    pub fn admin_snapshot(&mut self) -> Result<Snapshot> {
        let tx = self.db.savepoint()?;
        let mut projects = {
            let mut query = tx.prepare(
                "SELECT path,name,brief,brief_approved,approved,archived,deleted,deleted_at,
                        require_commit,created_at,updated_at
                 FROM projects
                 ORDER BY updated_at DESC, name, path",
            )?;
            let rows = query.query_map([], |row| {
                Ok(SnapshotProject {
                    path: row.get(0)?,
                    name: row.get(1)?,
                    brief: row.get(2)?,
                    brief_approved: row.get(3)?,
                    approved: row.get(4)?,
                    archived: row.get(5)?,
                    deleted: row.get(6)?,
                    deleted_at: row.get(7)?,
                    require_commit: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                    milestones: Vec::new(),
                    dependencies: Vec::new(),
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for project in &mut projects {
            let mut milestones = {
                let mut query = tx.prepare(
                    "SELECT id,name,status FROM milestones WHERE project_path=?1 ORDER BY rowid",
                )?;
                let rows = query.query_map([&project.path], |row| {
                    Ok(SnapshotMilestone {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        status: row.get(2)?,
                        tasks: Vec::new(),
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for milestone in &mut milestones {
                let mut query = tx.prepare(
                    "SELECT id,milestone_id,name,requirements,status,claimed_by,evidence,commit_hash
                     FROM tasks WHERE milestone_id=?1 ORDER BY rowid",
                )?;
                let rows = query.query_map([&milestone.id], |row| {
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
            project.milestones = milestones;
            let mut query = tx.prepare(
                "SELECT 'milestone',d.item_id,d.prerequisite_id FROM milestone_dependencies d
                 JOIN milestones m ON m.id=d.item_id WHERE m.project_path=?1
                 UNION ALL
                 SELECT 'task',d.item_id,d.prerequisite_id FROM task_dependencies d
                 JOIN tasks t ON t.id=d.item_id JOIN milestones m ON m.id=t.milestone_id
                 WHERE m.project_path=?1",
            )?;
            let rows = query.query_map([&project.path], |row| {
                Ok(Dependency {
                    kind: row.get(0)?,
                    item_id: row.get(1)?,
                    prerequisite_id: row.get(2)?,
                })
            })?;
            project.dependencies = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        }
        tx.commit()?;
        Ok(Snapshot { projects })
    }
}
