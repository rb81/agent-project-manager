use crate::{nonempty, normalize_project_path, Dependency, Error, Result, Store};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

const FORMAT_VERSION: u32 = 2;
const MAX_IMPORT_BYTES: usize = 10 * 1024 * 1024;

pub(crate) const DEPENDENCY_CYCLE_SQL: &str = "WITH RECURSIVE edges(src,dst) AS (
  SELECT m.id,t.id FROM milestones m JOIN tasks t ON t.milestone_id=m.id WHERE m.project_path=?1
  UNION SELECT d.item_id,d.prerequisite_id FROM milestone_dependencies d
    JOIN milestones m ON m.id=d.item_id WHERE m.project_path=?1
  UNION SELECT t.id,d.prerequisite_id FROM tasks t JOIN milestones m ON m.id=t.milestone_id
    JOIN milestone_dependencies d ON d.item_id=m.id WHERE m.project_path=?1
  UNION SELECT d.item_id,d.prerequisite_id FROM task_dependencies d
    JOIN tasks t ON t.id=d.item_id JOIN milestones m ON m.id=t.milestone_id WHERE m.project_path=?1
), reachable(src,dst) AS (
  SELECT src,dst FROM edges
  UNION SELECT r.src,e.dst FROM reachable r JOIN edges e ON e.src=r.dst
) SELECT EXISTS(SELECT 1 FROM reachable WHERE src=dst)";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    format_version: u32,
    projects: Vec<PortableProject>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableProject {
    path: String,
    name: String,
    brief: String,
    brief_approved: bool,
    approved: bool,
    archived: bool,
    require_commit: bool,
    milestones: Vec<PortableMilestone>,
    dependencies: Vec<Dependency>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableMilestone {
    id: String,
    name: String,
    status: String,
    tasks: Vec<PortableTask>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableTask {
    id: String,
    name: String,
    requirements: String,
    status: String,
    evidence: Option<String>,
    commit_hash: Option<String>,
}

impl Store {
    /// Export one or all non-deleted projects (including archived projects) without active claims.
    pub fn export_projects(&mut self, project_path: Option<&str>) -> Result<String> {
        let normalized = project_path.map(normalize_project_path).transpose()?;
        let tx = self.db.savepoint()?;
        let mut projects = {
            let mut query = tx.prepare(
                "SELECT path,name,brief,brief_approved,approved,archived,require_commit
                 FROM projects
                 WHERE deleted=0 AND (?1 IS NULL OR path=?1)
                 ORDER BY rowid",
            )?;
            let rows = query.query_map([normalized.as_deref()], |row| {
                Ok(PortableProject {
                    path: row.get(0)?,
                    name: row.get(1)?,
                    brief: row.get(2)?,
                    brief_approved: row.get(3)?,
                    approved: row.get(4)?,
                    archived: row.get(5)?,
                    require_commit: row.get(6)?,
                    milestones: Vec::new(),
                    dependencies: Vec::new(),
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if normalized.is_some() && projects.is_empty() {
            return Err(Error::Invalid("project not found"));
        }
        for project in &mut projects {
            let mut milestones = {
                let mut query = tx.prepare(
                    "SELECT id,name,status FROM milestones WHERE project_path=?1 ORDER BY rowid",
                )?;
                let rows = query.query_map([&project.path], |row| {
                    Ok(PortableMilestone {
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
                    "SELECT id,name,requirements,status,evidence,commit_hash
                     FROM tasks WHERE milestone_id=?1 ORDER BY rowid",
                )?;
                let rows = query.query_map([&milestone.id], |row| {
                    let status: String = row.get(3)?;
                    Ok(PortableTask {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        requirements: row.get(2)?,
                        status: if status == "in_progress" {
                            "pending".to_owned()
                        } else {
                            status
                        },
                        evidence: row.get(4)?,
                        commit_hash: row.get(5)?,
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
        Ok(serde_json::to_string_pretty(&Export {
            format_version: FORMAT_VERSION,
            projects,
        })?)
    }

    /// Import projects atomically; existing project paths and object IDs are never overwritten.
    pub fn import_projects(&mut self, document: &str) -> Result<Vec<String>> {
        if document.len() > MAX_IMPORT_BYTES {
            return Err(Error::Invalid("import document exceeds maximum size"));
        }
        let export: Export = serde_json::from_str(document)?;
        if export.format_version != FORMAT_VERSION {
            return Err(Error::Invalid("unsupported export format version"));
        }
        self.db.execute_batch("SAVEPOINT apm_import")?;
        let result = self.import_export(export);
        match result {
            Ok(paths) => {
                self.db.execute_batch("RELEASE apm_import")?;
                Ok(paths)
            }
            Err(error) => {
                self.db
                    .execute_batch("ROLLBACK TO apm_import; RELEASE apm_import")?;
                Err(error)
            }
        }
    }

    fn import_export(&mut self, export: Export) -> Result<Vec<String>> {
        let mut imported = Vec::with_capacity(export.projects.len());
        for project in export.projects {
            let path = normalize_project_path(&project.path)?;
            nonempty(&project.name)?;
            nonempty(&project.brief)?;
            if project.approved && !project.brief_approved {
                return Err(Error::Invalid("approved project has an unapproved brief"));
            }
            self.db.execute(
                "INSERT INTO projects(path,name,brief,brief_approved,require_commit) VALUES (?1,?2,?3,?4,?5)",
                params![path, project.name.trim(), project.brief.trim(), project.brief_approved, project.require_commit],
            )?;
            let mut milestones = HashSet::new();
            let mut tasks = HashSet::new();
            for milestone in &project.milestones {
                validate_id(&milestone.id)?;
                nonempty(&milestone.name)?;
                if !matches!(milestone.status.as_str(), "pending" | "completed") {
                    return Err(Error::Invalid("invalid milestone status"));
                }
                milestones.insert(milestone.id.as_str());
                self.db.execute(
                    "INSERT INTO milestones(id,project_path,name,status) VALUES (?1,?2,?3,?4)",
                    params![milestone.id, path, milestone.name.trim(), milestone.status],
                )?;
                for task in &milestone.tasks {
                    validate_id(&task.id)?;
                    nonempty(&task.name)?;
                    nonempty(&task.requirements)?;
                    match task.status.as_str() {
                        "pending" if task.evidence.is_none() && task.commit_hash.is_none() => {}
                        "completed"
                            if task
                                .evidence
                                .as_deref()
                                .is_some_and(|e| !e.trim().is_empty()) => {}
                        _ => {
                            return Err(Error::Invalid(
                                "invalid task status or completion evidence",
                            ))
                        }
                    }
                    if let Some(hash) = &task.commit_hash {
                        if !matches!(hash.len(), 40 | 64)
                            || !hash.bytes().all(|c| c.is_ascii_hexdigit())
                        {
                            return Err(Error::Invalid("invalid commit identifier"));
                        }
                    } else if task.status == "completed" && project.require_commit {
                        return Err(Error::Invalid(
                            "completed task is missing a required commit",
                        ));
                    }
                    tasks.insert(task.id.as_str());
                    self.db.execute(
                        "INSERT INTO tasks(id,milestone_id,name,requirements,status,evidence,commit_hash)
                         VALUES (?1,?2,?3,?4,?5,?6,?7)",
                        params![
                            task.id,
                            milestone.id,
                            task.name.trim(),
                            task.requirements.trim(),
                            task.status,
                            task.evidence,
                            task.commit_hash
                        ],
                    )?;
                }
            }
            for dependency in &project.dependencies {
                let (table, ids) = match dependency.kind.as_str() {
                    "milestone" => ("milestone_dependencies", &milestones),
                    "task" => ("task_dependencies", &tasks),
                    _ => return Err(Error::Invalid("invalid dependency kind")),
                };
                if !ids.contains(dependency.item_id.as_str())
                    || !ids.contains(dependency.prerequisite_id.as_str())
                {
                    return Err(Error::Invalid("dependency refers outside its project"));
                }
                self.db.execute(
                    &format!("INSERT INTO {table}(item_id,prerequisite_id) VALUES (?1,?2)"),
                    params![dependency.item_id, dependency.prerequisite_id],
                )?;
            }
            if has_dependency_cycle(&self.db, &path)? {
                return Err(Error::Invalid("imported plan contains a dependency cycle"));
            }
            let invalid_completion: bool = self.db.query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM milestones m
                   WHERE m.project_path=?1 AND m.status='completed'
                     AND (NOT EXISTS(SELECT 1 FROM tasks t WHERE t.milestone_id=m.id)
                       OR EXISTS(SELECT 1 FROM tasks t WHERE t.milestone_id=m.id AND t.status!='completed')
                       OR EXISTS(SELECT 1 FROM milestone_dependencies d JOIN milestones pre ON pre.id=d.prerequisite_id
                                 WHERE d.item_id=m.id AND pre.status!='completed'))
                   UNION ALL
                   SELECT 1 FROM tasks t JOIN milestones m ON m.id=t.milestone_id
                   WHERE m.project_path=?1 AND t.status='completed'
                     AND (EXISTS(SELECT 1 FROM task_dependencies d JOIN tasks pre ON pre.id=d.prerequisite_id
                                 WHERE d.item_id=t.id AND pre.status!='completed')
                       OR EXISTS(SELECT 1 FROM milestone_dependencies d JOIN milestones pre ON pre.id=d.prerequisite_id
                                 WHERE d.item_id=m.id AND pre.status!='completed'))
                 )",
                [&path],
                |row| row.get(0),
            )?;
            if invalid_completion {
                return Err(Error::Invalid(
                    "imported completion conflicts with dependencies or tasks",
                ));
            }
            if project.approved {
                self.approve(&path)?;
            }
            if project.archived {
                self.archive(&path)?;
            }
            imported.push(path);
        }
        Ok(imported)
    }
}

fn validate_id(id: &str) -> Result<()> {
    Uuid::parse_str(id).map_err(|_| Error::Invalid("invalid object identifier"))?;
    Ok(())
}

fn has_dependency_cycle(db: &Connection, project_path: &str) -> Result<bool> {
    Ok(db.query_row(DEPENDENCY_CYCLE_SQL, [project_path], |row| row.get(0))?)
}
