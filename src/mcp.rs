use apm::{events::EventBus, normalize_project_path, DependencyKind, ProjectDetail, Store};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ErrorData, ServerHandler,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct ApmServer {
    store: Arc<Mutex<Store>>,
    events: EventBus,
    allow_list_projects: bool,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ProjectPathInput {
    /// Absolute or canonical folder path of the project on the user's machine.
    project_path: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ListProjectsInput {
    /// Include archived projects in the listing (defaults to false).
    #[serde(default)]
    include_archived: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct CreateProjectInput {
    /// Folder path of the project on the user's machine (used as the unique project ID).
    project_path: String,
    /// Human-readable project name.
    name: String,
    /// Approved or proposed project brief.
    brief: String,
    /// Require a full Git commit object ID when completing tasks.
    #[serde(default)]
    require_commit: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct UpdateBriefInput {
    /// Project folder path.
    project_path: String,
    /// Updated project brief.
    brief: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct SetCommitPolicyInput {
    /// Project folder path.
    project_path: String,
    /// Whether completed tasks must include a full Git commit object ID.
    require_commit: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct MilestoneIdInput {
    milestone_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct AddMilestoneInput {
    /// Project folder path.
    project_path: String,
    /// Milestone name.
    name: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct AddTaskInput {
    milestone_id: String,
    name: String,
    /// Concrete outcomes or checks required to complete the task.
    requirements: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct UpdateTaskInput {
    task_id: String,
    name: String,
    requirements: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct DependencyInput {
    /// Either "task" or "milestone".
    kind: String,
    /// The task or milestone that must wait.
    item_id: String,
    /// The task or milestone that must be completed first.
    prerequisite_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct TaskClaimInput {
    task_id: String,
    /// Identifier for the agent claiming, releasing, or completing the task.
    agent: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct CompleteTaskInput {
    task_id: String,
    agent: String,
    /// Evidence demonstrating the task's completion requirements were met.
    evidence: String,
    /// Full 40- or 64-character Git object ID, if required by the project.
    commit_hash: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ImportProjectsInput {
    /// Portable APM JSON document produced by export_project or export_all_projects.
    document: String,
}

#[derive(Serialize)]
struct GetProjectResponse {
    exists: bool,
    project_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<ProjectDetail>,
}

impl ApmServer {
    pub fn new(store: Arc<Mutex<Store>>, events: EventBus, allow_list_projects: bool) -> Self {
        Self {
            store,
            events,
            allow_list_projects,
            tool_router: Self::tool_router(),
        }
    }

    async fn run_store<T, F>(&self, operation: F) -> Result<CallToolResult, ErrorData>
    where
        T: Serialize + Send + 'static,
        F: FnOnce(&mut Store) -> apm::Result<T> + Send + 'static,
    {
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut store = store
                .lock()
                .map_err(|_| ErrorData::internal_error("database lock poisoned", None))?;
            Ok::<_, ErrorData>(operation(&mut store))
        })
        .await
        .map_err(|_| ErrorData::internal_error("database task failed", None))??;

        match result {
            Ok(value) => {
                let json = serde_json::to_string(&value)
                    .map_err(|_| ErrorData::internal_error("result serialization failed", None))?;
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            Err(error) => Ok(CallToolResult::error(vec![ContentBlock::text(
                error.to_string(),
            )])),
        }
    }

    async fn run_raw<F>(&self, operation: F) -> Result<CallToolResult, ErrorData>
    where
        F: FnOnce(&mut Store) -> apm::Result<String> + Send + 'static,
    {
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut store = store
                .lock()
                .map_err(|_| ErrorData::internal_error("database lock poisoned", None))?;
            Ok::<_, ErrorData>(operation(&mut store))
        })
        .await
        .map_err(|_| ErrorData::internal_error("database task failed", None))??;

        match result {
            Ok(text) => Ok(CallToolResult::success(vec![ContentBlock::text(text)])),
            Err(error) => Ok(CallToolResult::error(vec![ContentBlock::text(
                error.to_string(),
            )])),
        }
    }
}

#[tool_router]
impl ApmServer {
    #[tool(
        description = "Look up a project by its folder path. Returns full project details (brief, milestones, tasks, dependencies) when found, or { exists: false } when no project exists at that path."
    )]
    async fn get_project(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run_store(move |store| {
            let normalized = normalize_project_path(&input.project_path)?;
            let detail = store.get_project(&normalized)?;
            Ok(GetProjectResponse {
                exists: detail.is_some(),
                project_path: normalized,
                project: detail,
            })
        })
        .await
    }

    #[tool(
        description = "List all non-deleted projects (optionally including archived projects), if project listing is enabled on the server."
    )]
    async fn list_projects(
        &self,
        Parameters(input): Parameters<ListProjectsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        if !self.allow_list_projects {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "project listing is disabled by server configuration; call get_project with the project's folder path instead",
            )]));
        }
        self.run_store(move |store| store.projects(input.include_archived))
            .await
    }

    #[tool(
        description = "Create a draft project keyed by its folder path on the user's machine. Each path has one project. If the path has a project in Trash or archived, this fails: ask the user to restore it instead of creating a new one. Present the brief for user approval in your harness."
    )]
    async fn create_project(
        &self,
        Parameters(input): Parameters<CreateProjectInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        let name = input.name.clone();
        self.run_store(move |store| {
            let path = store.create_project(
                &input.project_path,
                &input.name,
                &input.brief,
                input.require_commit,
            )?;
            events.emit(
                "project_created",
                Some(path.clone()),
                "Project created",
                format!("{} ({})", name.trim(), path),
            );
            Ok(path)
        })
        .await
    }

    #[tool(
        description = "Record brief approval only after the user has explicitly approved the brief in your harness."
    )]
    async fn record_brief_approval(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.approve_brief(&path)?;
            events.emit("brief_approved", Some(path.clone()), "Brief approved", path);
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Update an unapproved brief before any work has been completed; user approval must be recorded again."
    )]
    async fn update_brief(
        &self,
        Parameters(input): Parameters<UpdateBriefInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.update_brief(&path, &input.brief)?;
            events.emit("brief_updated", Some(path.clone()), "Brief updated", path);
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Update whether completed tasks require a full Git commit object ID (allowed only in a draft before work starts)."
    )]
    async fn set_commit_policy(
        &self,
        Parameters(input): Parameters<SetCommitPolicyInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.set_commit_requirement(&path, input.require_commit)?;
            events.emit(
                "project_updated",
                Some(path.clone()),
                "Commit policy updated",
                if input.require_commit {
                    "Commits required".to_owned()
                } else {
                    "Commits optional".to_owned()
                },
            );
            Ok(())
        })
        .await
    }

    #[tool(description = "List milestones for an active project.")]
    async fn list_milestones(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run_store(move |store| store.milestones(&input.project_path))
            .await
    }

    #[tool(
        description = "List a milestone's tasks, completion requirements, status, and evidence."
    )]
    async fn list_tasks(
        &self,
        Parameters(input): Parameters<MilestoneIdInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run_store(move |store| store.tasks(&input.milestone_id))
            .await
    }

    #[tool(
        description = "List pending tasks in an approved project whose dependencies have completed."
    )]
    async fn list_ready_tasks(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run_store(move |store| store.ready_tasks(&input.project_path))
            .await
    }

    #[tool(description = "List task and milestone dependencies for an active project.")]
    async fn list_dependencies(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run_store(move |store| store.dependencies(&input.project_path))
            .await
    }

    #[tool(description = "Add a milestone to an unapproved project.")]
    async fn add_milestone(
        &self,
        Parameters(input): Parameters<AddMilestoneInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        let name = input.name.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            let id = store.add_milestone(&path, &input.name)?;
            events.emit(
                "plan_updated",
                Some(path),
                "Milestone added",
                name.trim().to_owned(),
            );
            Ok(id)
        })
        .await
    }

    #[tool(description = "Add a task with completion requirements to a draft milestone.")]
    async fn add_task(
        &self,
        Parameters(input): Parameters<AddTaskInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        let name = input.name.clone();
        self.run_store(move |store| {
            let id = store.add_task(&input.milestone_id, &input.name, &input.requirements)?;
            events.emit("plan_updated", None, "Task added", name.trim().to_owned());
            Ok(id)
        })
        .await
    }

    #[tool(
        description = "Update a pending task's name and completion requirements in a draft plan."
    )]
    async fn update_task(
        &self,
        Parameters(input): Parameters<UpdateTaskInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        let name = input.name.clone();
        self.run_store(move |store| {
            store.update_task(&input.task_id, &input.name, &input.requirements)?;
            events.emit("plan_updated", None, "Task updated", name.trim().to_owned());
            Ok(())
        })
        .await
    }

    #[tool(description = "Add a same-project task or milestone dependency to a draft plan.")]
    async fn add_dependency(
        &self,
        Parameters(input): Parameters<DependencyInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let kind = match input.kind.as_str() {
            "task" => DependencyKind::Task,
            "milestone" => DependencyKind::Milestone,
            _ => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "kind must be task or milestone",
                )]))
            }
        };
        let events = self.events.clone();
        self.run_store(move |store| {
            store.add_dependency(kind, &input.item_id, &input.prerequisite_id)?;
            events.emit("plan_updated", None, "Dependency added", input.kind);
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Remove a task or milestone dependency from pending work in a draft plan."
    )]
    async fn remove_dependency(
        &self,
        Parameters(input): Parameters<DependencyInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let kind = match input.kind.as_str() {
            "task" => DependencyKind::Task,
            "milestone" => DependencyKind::Milestone,
            _ => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "kind must be task or milestone",
                )]))
            }
        };
        let events = self.events.clone();
        self.run_store(move |store| {
            store.remove_dependency(kind, &input.item_id, &input.prerequisite_id)?;
            events.emit("plan_updated", None, "Dependency removed", input.kind);
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Reopen an approved plan for revision after releasing all claimed tasks. Present the revised plan for user approval before recording approval again."
    )]
    async fn revise_plan(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.revise_plan(&path)?;
            events.emit(
                "plan_reopened",
                Some(path.clone()),
                "Plan reopened for revision",
                path,
            );
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Record approval only after the user has explicitly approved the complete plan in your harness."
    )]
    async fn record_plan_approval(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.approve(&path)?;
            events.emit("plan_approved", Some(path.clone()), "Plan approved", path);
            Ok(())
        })
        .await
    }

    #[tool(description = "Claim an available dependency-ready task before starting work.")]
    async fn claim_task(
        &self,
        Parameters(input): Parameters<TaskClaimInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        let agent = input.agent.clone();
        self.run_store(move |store| {
            let info = store.claim_task(&input.task_id, &input.agent)?;
            events.emit(
                "task_claimed",
                Some(info.project_path),
                format!("{}: task claimed", info.project_name),
                format!("{} (by {})", info.item_name, agent.trim()),
            );
            Ok(())
        })
        .await
    }

    #[tool(description = "Stop work and release a task claimed by this agent.")]
    async fn release_task(
        &self,
        Parameters(input): Parameters<TaskClaimInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let info = store.release_task(&input.task_id, &input.agent)?;
            events.emit(
                "task_released",
                Some(info.project_path),
                format!("{}: task released", info.project_name),
                info.item_name,
            );
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Complete a claimed task with evidence and any required full Git commit object ID."
    )]
    async fn complete_task(
        &self,
        Parameters(input): Parameters<CompleteTaskInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let info = store.complete_task(
                &input.task_id,
                &input.agent,
                &input.evidence,
                input.commit_hash.as_deref(),
            )?;
            events.emit(
                "task_completed",
                Some(info.project_path),
                format!("{}: task completed", info.project_name),
                info.item_name,
            );
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Complete a milestone once all its tasks and prerequisite milestones are completed."
    )]
    async fn complete_milestone(
        &self,
        Parameters(input): Parameters<MilestoneIdInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let info = store.complete_milestone(&input.milestone_id)?;
            events.emit(
                "milestone_completed",
                Some(info.project_path),
                format!("{}: milestone completed", info.project_name),
                info.item_name,
            );
            Ok(())
        })
        .await
    }

    #[tool(description = "Archive a project when no tasks are actively claimed.")]
    async fn archive_project(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.archive(&path)?;
            events.emit(
                "project_archived",
                Some(path.clone()),
                "Project archived",
                path,
            );
            Ok(())
        })
        .await
    }

    #[tool(description = "Restore an archived project back to active status.")]
    async fn unarchive_project(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.unarchive(&path)?;
            events.emit(
                "project_unarchived",
                Some(path.clone()),
                "Project restored from archive",
                path,
            );
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Soft-delete a project (moves it to Trash; only an admin in the Web UI can permanently delete it)."
    )]
    async fn delete_project(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let path = normalize_project_path(&input.project_path)?;
            store.soft_delete_project(&path)?;
            events.emit(
                "project_deleted",
                Some(path.clone()),
                "Project moved to Trash",
                path,
            );
            Ok(())
        })
        .await
    }

    #[tool(
        description = "Export a single project (brief, plan, tasks, and evidence) as portable JSON."
    )]
    async fn export_project(
        &self,
        Parameters(input): Parameters<ProjectPathInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run_raw(move |store| store.export_projects(Some(&input.project_path)))
            .await
    }

    #[tool(
        description = "Export all non-deleted projects as portable JSON (requires project listing to be enabled)."
    )]
    async fn export_all_projects(&self) -> Result<CallToolResult, ErrorData> {
        if !self.allow_list_projects {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "export_all_projects requires project listing to be enabled; use export_project with a specific project_path",
            )]));
        }
        self.run_raw(|store| store.export_projects(None)).await
    }

    #[tool(
        description = "Import one or more projects from a portable APM JSON document. Existing project paths and IDs are never overwritten."
    )]
    async fn import_projects(
        &self,
        Parameters(input): Parameters<ImportProjectsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let events = self.events.clone();
        self.run_store(move |store| {
            let paths = store.import_projects(&input.document)?;
            events.emit(
                "projects_imported",
                paths.first().cloned(),
                "Projects imported",
                format!("Imported {} project(s)", paths.len()),
            );
            Ok(paths)
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ApmServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_instructions(
                "Identify each project by its folder path on the user's machine (project_path). Call get_project first to check whether a project exists for the current workspace. Present briefs and complete plans to the user in your harness and record approval only after explicit confirmation. Claim a dependency-ready task before working on it and provide completion evidence. Agent deletions are soft-deletions; only the Web UI admin can permanently delete projects."
                    .to_owned(),
            )
    }
}
