use apm::{DependencyKind, Store};
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

#[test]
fn project_path_is_uid_and_get_project_returns_none_when_missing_or_deleted() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path().join("apm.db")).unwrap();

    assert!(store.get_project("/workspace/alpha").unwrap().is_none());

    let path = store
        .create_project(" /workspace/alpha/// ", "Alpha", "Build Alpha", false)
        .unwrap();
    assert_eq!(path, "/workspace/alpha");

    // Trailing slash normalizes to the same UID and prevents duplicates.
    assert!(store
        .create_project("/workspace/alpha/", "Dup", "Brief", false)
        .is_err());

    let detail = store.get_project("/workspace/alpha/").unwrap().unwrap();
    assert_eq!(detail.project.path, "/workspace/alpha");
    assert_eq!(detail.project.name, "Alpha");
    assert!(!detail.project.brief_approved);
    assert!(!detail.project.approved);

    // Soft-delete hides it from get_project and projects(), and blocks re-creating same path.
    store.soft_delete_project("/workspace/alpha").unwrap();
    assert!(store.get_project("/workspace/alpha").unwrap().is_none());
    assert!(store.projects(true).unwrap().is_empty());
    assert!(store
        .create_project("/workspace/alpha", "New", "Brief", false)
        .is_err());

    // Admin restore makes it visible again.
    store.restore_project("/workspace/alpha").unwrap();
    assert!(store.get_project("/workspace/alpha").unwrap().is_some());

    // Admin hard-delete permanently removes it so the path can be reused.
    store.hard_delete_project("/workspace/alpha").unwrap();
    assert!(store.get_project("/workspace/alpha").unwrap().is_none());
    assert!(store.admin_snapshot().unwrap().projects.is_empty());
    let recreated = store
        .create_project("/workspace/alpha", "Alpha v2", "Fresh start", false)
        .unwrap();
    assert_eq!(recreated, "/workspace/alpha");
}

#[test]
fn plan_requires_tasks_locks_after_approval_and_enforces_dependencies() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path().join("apm.db")).unwrap();
    let project = store
        .create_project("/workspace/plan", "Plan", "Brief", true)
        .unwrap();

    // Cannot add milestones before brief approval.
    assert!(store.add_milestone(&project, "M1").is_err());
    store.approve_brief(&project).unwrap();
    assert!(store.approve(&project).is_err());

    let m1 = store.add_milestone(&project, "M1").unwrap();
    let m2 = store.add_milestone(&project, "M2").unwrap();
    assert!(store.approve(&project).is_err());

    let t1 = store.add_task(&m1, "T1", "Pass unit tests").unwrap();
    let t2 = store.add_task(&m1, "T2", "Pass integration tests").unwrap();
    let t3 = store.add_task(&m2, "T3", "Deploy").unwrap();

    store
        .add_dependency(DependencyKind::Task, &t2, &t1)
        .unwrap();
    store
        .add_dependency(DependencyKind::Milestone, &m2, &m1)
        .unwrap();

    // Reject direct cycles.
    assert!(store
        .add_dependency(DependencyKind::Task, &t1, &t2)
        .is_err());
    assert!(store
        .add_dependency(DependencyKind::Milestone, &m1, &m2)
        .is_err());

    store.approve(&project).unwrap();

    // Locked after approval.
    assert!(store.add_milestone(&project, "M3").is_err());
    assert!(store.set_commit_requirement(&project, false).is_err());

    // Only T1 is ready.
    let ready = store.ready_tasks(&project).unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, t1);

    // Cannot claim blocked task T2 or T3.
    assert!(store.claim_task(&t2, "agent-1").is_err());
    assert!(store.claim_task(&t3, "agent-1").is_err());

    // Claim and complete T1; commit hash is required.
    store.claim_task(&t1, "agent-1").unwrap();
    assert!(store.complete_task(&t1, "agent-1", "Passed", None).is_err());
    assert!(store
        .complete_task(&t1, "agent-1", "Passed", Some("short"))
        .is_err());
    let hash = "a".repeat(40);
    store
        .complete_task(&t1, "agent-1", "Passed", Some(&hash))
        .unwrap();

    // Now T2 is ready; T3 is still blocked by M1.
    let ready = store.ready_tasks(&project).unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, t2);

    store.claim_task(&t2, "agent-1").unwrap();
    store
        .complete_task(&t2, "agent-1", "Passed", Some(&hash))
        .unwrap();
    assert!(store.complete_milestone(&m2).is_err());
    store.complete_milestone(&m1).unwrap();

    // Now T3 is ready.
    let ready = store.ready_tasks(&project).unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, t3);
}

#[test]
fn mixed_milestone_and_task_dependencies_cannot_deadlock_an_approved_plan() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path().join("apm.db")).unwrap();
    let project = store
        .create_project("/workspace/cycle", "Cycle", "Brief", false)
        .unwrap();
    store.approve_brief(&project).unwrap();
    let m1 = store.add_milestone(&project, "M1").unwrap();
    let m2 = store.add_milestone(&project, "M2").unwrap();
    let t1 = store.add_task(&m1, "T1", "Done").unwrap();
    let t2 = store.add_task(&m2, "T2", "Done").unwrap();
    store
        .add_dependency(DependencyKind::Milestone, &m2, &m1)
        .unwrap();
    store
        .add_dependency(DependencyKind::Task, &t1, &t2)
        .unwrap();
    assert!(store.approve(&project).is_err());
}

#[test]
fn changing_brief_invalidates_approval_and_revisions_preserve_completed_work() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path().join("apm.db")).unwrap();
    let project = store
        .create_project("/workspace/revise", "Revise", "Brief v1", false)
        .unwrap();
    store.approve_brief(&project).unwrap();
    store.update_brief(&project, "Brief v2").unwrap();
    assert!(store.add_milestone(&project, "M1").is_err());

    store.approve_brief(&project).unwrap();
    let m1 = store.add_milestone(&project, "M1").unwrap();
    let t1 = store.add_task(&m1, "T1", "Done").unwrap();
    let t2 = store.add_task(&m1, "T2", "Done").unwrap();
    store.approve(&project).unwrap();

    store.claim_task(&t1, "agent").unwrap();
    store.complete_task(&t1, "agent", "OK", None).unwrap();
    store.claim_task(&t2, "agent").unwrap();

    // Cannot revise while a task is claimed.
    assert!(store.revise_plan(&project).is_err());
    store.release_task(&t2, "agent").unwrap();
    store.revise_plan(&project).unwrap();

    // Completed task cannot be modified, pending task can.
    assert!(store.update_task(&t1, "Changed", "No").is_err());
    store.update_task(&t2, "T2 updated", "New reqs").unwrap();
    store.approve(&project).unwrap();
}

#[test]
fn only_one_agent_can_claim_a_task_concurrently() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("apm.db");
    let store = Store::open(&path).unwrap();
    let project = store
        .create_project("/workspace/race", "Race", "Brief", false)
        .unwrap();
    store.approve_brief(&project).unwrap();
    let m = store.add_milestone(&project, "M").unwrap();
    let task = store.add_task(&m, "T", "Done").unwrap();
    store.approve(&project).unwrap();

    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for i in 0..4 {
        let p = path.clone();
        let t = task.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let s = Store::open(&p).unwrap();
            b.wait();
            s.claim_task(&t, &format!("agent-{i}")).is_ok()
        }));
    }
    let winners: usize = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&ok| ok)
        .count();
    assert_eq!(winners, 1);
}

#[test]
fn soft_delete_releases_claims_and_hard_delete_cascades() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path().join("apm.db")).unwrap();
    let project = store
        .create_project("/workspace/del", "Delete Me", "Brief", false)
        .unwrap();
    store.approve_brief(&project).unwrap();
    let m = store.add_milestone(&project, "M").unwrap();
    let t = store.add_task(&m, "T", "Done").unwrap();
    store.approve(&project).unwrap();
    store.claim_task(&t, "agent-1").unwrap();

    // Archive fails while claimed, soft-delete succeeds and releases the claim.
    assert!(store.archive(&project).is_err());
    store.soft_delete_project(&project).unwrap();

    let snap = store.admin_snapshot().unwrap();
    assert_eq!(snap.projects.len(), 1);
    assert!(snap.projects[0].deleted);
    assert!(snap.projects[0].deleted_at.is_some());
    assert_eq!(snap.projects[0].milestones[0].tasks[0].status, "pending");
    assert!(snap.projects[0].milestones[0].tasks[0].claimed_by.is_none());

    // Hard delete cascades everything cleanly.
    store.hard_delete_project(&project).unwrap();
    assert!(store.admin_snapshot().unwrap().projects.is_empty());
}

#[test]
fn admin_auth_setup_sessions_password_change_and_reset() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("apm.db");
    let mut store = Store::open(&path).unwrap();

    assert!(!store.has_admin().unwrap());
    assert!(store.setup_admin("admin", "short").is_err());
    store.setup_admin("admin", "super-secret-pass").unwrap();
    assert!(store.has_admin().unwrap());
    assert_eq!(store.admin_username().unwrap().as_deref(), Some("admin"));

    // Setup cannot be run twice.
    assert!(store.setup_admin("other", "another-secret").is_err());

    // Plaintext password is never stored in the database.
    let raw = std::fs::read(&path).unwrap();
    assert!(!raw
        .windows("super-secret-pass".len())
        .any(|w| w == b"super-secret-pass"));

    assert!(store
        .authenticate_admin("admin", "super-secret-pass")
        .unwrap());
    assert!(!store.authenticate_admin("admin", "wrong-pass").unwrap());
    assert!(!store
        .authenticate_admin("other", "super-secret-pass")
        .unwrap());

    let token = store.create_session(3600).unwrap();
    assert!(store.validate_session(&token).unwrap());
    assert!(!store.validate_session("invalid").unwrap());

    // Password change invalidates existing sessions.
    assert!(store
        .change_admin_password("wrong-pass", "new-secret-pass")
        .is_err());
    store
        .change_admin_password("super-secret-pass", "new-secret-pass")
        .unwrap();
    assert!(!store.validate_session(&token).unwrap());
    assert!(store
        .authenticate_admin("admin", "new-secret-pass")
        .unwrap());

    let token2 = store.create_session(3600).unwrap();
    assert!(store.validate_session(&token2).unwrap());

    // CLI reset clears admin account and sessions.
    store.reset_admin().unwrap();
    assert!(!store.has_admin().unwrap());
    assert!(!store.validate_session(&token2).unwrap());
}

#[test]
fn one_project_per_path_until_it_is_permanently_deleted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("apm.db");
    let mut store = Store::open(&path).unwrap();
    let project = "/workspace/lifecycle";

    store
        .create_project(project, "Life", "Brief", false)
        .unwrap();

    // Archived paths block a new plan and point the agent at unarchive.
    store.archive(project).unwrap();
    let err = store
        .create_project(project, "Again", "Brief", false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("archived"), "{err}");
    store.unarchive(project).unwrap();

    // Trashed paths block a new plan and point the agent at restore.
    store.soft_delete_project(project).unwrap();
    let err = store
        .create_project(project, "Again", "Brief", false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("Trash"), "{err}");
    store.restore_project(project).unwrap();
    assert!(store
        .create_project(project, "Dup", "Brief", false)
        .is_err());

    // Permanent deletion frees the path for a fresh plan.
    store.soft_delete_project(project).unwrap();
    store.hard_delete_project(project).unwrap();
    store
        .create_project(project, "Fresh", "Brief", false)
        .unwrap();
}

#[test]
fn mcp_tokens_are_hashed_listed_authenticated_and_revocable() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("apm.db");
    let store = Store::open(&path).unwrap();

    assert_eq!(store.mcp_token_count().unwrap(), 0);
    assert!(store.create_mcp_token("   ").is_err());
    assert!(store.create_mcp_token(&"x".repeat(65)).is_err());
    assert!(store.create_mcp_token("bad\nname").is_err());

    let (token, secret) = store.create_mcp_token("  laptop agent  ").unwrap();
    assert_eq!(token.name, "laptop agent");
    assert!(secret.starts_with("apm_"));
    assert_eq!(secret.len(), 68);
    assert_eq!(token.prefix, &secret[..12]);
    assert!(token.last_used_at.is_none());

    // The listing exposes the prefix but never the secret.
    let listed = store.mcp_tokens().unwrap();
    assert_eq!(listed, vec![token.clone()]);
    assert_eq!(store.mcp_token_count().unwrap(), 1);

    // Only the SHA-256 hash of the secret reaches the database file.
    drop(store);
    let raw = std::fs::read(&path).unwrap();
    assert!(!raw.windows(secret.len()).any(|w| w == secret.as_bytes()));

    let store = Store::open(&path).unwrap();
    assert!(store.authenticate_mcp_token(&secret).unwrap());
    assert!(store.mcp_tokens().unwrap()[0].last_used_at.is_some());
    assert!(!store
        .authenticate_mcp_token("apm_not-a-real-token")
        .unwrap());
    assert!(!store.authenticate_mcp_token(&format!("{secret}0")).unwrap());

    store.revoke_mcp_token(token.id).unwrap();
    assert!(!store.authenticate_mcp_token(&secret).unwrap());
    assert!(store.revoke_mcp_token(token.id).is_err());
    assert!(store.mcp_tokens().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn new_database_is_not_readable_by_other_users() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let path = dir.path().join("apm.db");
    Store::open(&path).unwrap();
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
        0
    );
}
