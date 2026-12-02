use apm::{DependencyKind, Store};
use serde_json::Value;
use tempfile::tempdir;

#[test]
fn export_import_preserves_projects_and_excludes_soft_deleted() {
    let dir = tempdir().unwrap();
    let mut source = Store::open(dir.path().join("source.db")).unwrap();

    let active = source
        .create_project("/workspace/active", "Active", "Brief", true)
        .unwrap();
    source.approve_brief(&active).unwrap();
    let milestone = source.add_milestone(&active, "Milestone").unwrap();
    let first = source.add_task(&milestone, "First", "Done").unwrap();
    let second = source.add_task(&milestone, "Second", "Done").unwrap();
    source
        .add_dependency(DependencyKind::Task, &second, &first)
        .unwrap();
    source.approve(&active).unwrap();
    source.claim_task(&first, "agent-a").unwrap();
    let hash = "a".repeat(40);
    source
        .complete_task(&first, "agent-a", "Passed", Some(&hash))
        .unwrap();
    source.claim_task(&second, "agent-b").unwrap();

    let archived = source
        .create_project("/workspace/archived", "Archived", "Brief", false)
        .unwrap();
    source.archive(&archived).unwrap();

    let deleted = source
        .create_project("/workspace/deleted", "Deleted", "Brief", false)
        .unwrap();
    source.soft_delete_project(&deleted).unwrap();

    let export = source.export_projects(None).unwrap();
    assert!(!export.contains("/workspace/deleted"));

    let mut target = Store::open(dir.path().join("target.db")).unwrap();
    let imported = target.import_projects(&export).unwrap();
    assert_eq!(imported.len(), 2);

    let active_projects = target.projects(false).unwrap();
    assert_eq!(active_projects.len(), 1);
    assert_eq!(active_projects[0].path, active);
    assert!(active_projects[0].approved);

    let tasks = target.tasks(&milestone).unwrap();
    assert_eq!(tasks[0].evidence.as_deref(), Some("Passed"));
    assert_eq!(tasks[0].commit_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(tasks[1].status, "pending");
    assert!(tasks[1].claimed_by.is_none());
    assert_eq!(target.ready_tasks(&active).unwrap()[0].id, second);
    assert_eq!(target.dependencies(&active).unwrap().len(), 1);

    target.unarchive(&archived).unwrap();
    assert_eq!(target.projects(false).unwrap().len(), 2);
}

#[test]
fn duplicate_import_rolls_back_all_projects() {
    let dir = tempdir().unwrap();
    let mut source = Store::open(dir.path().join("source.db")).unwrap();
    let first = source
        .create_project("/workspace/first", "First", "Brief", false)
        .unwrap();
    let second = source
        .create_project("/workspace/second", "Second", "Brief", false)
        .unwrap();
    let one = source.export_projects(Some(&second)).unwrap();
    let all = source.export_projects(None).unwrap();

    let mut target = Store::open(dir.path().join("target.db")).unwrap();
    target.import_projects(&one).unwrap();
    assert!(target.import_projects(&all).is_err());
    assert_eq!(target.projects(true).unwrap().len(), 1);
    assert_ne!(target.projects(true).unwrap()[0].path, first);
}

#[test]
fn invalid_imports_do_not_change_the_database() {
    let dir = tempdir().unwrap();
    let mut source = Store::open(dir.path().join("source.db")).unwrap();
    let project = source
        .create_project("/workspace/valid", "Project", "Brief", false)
        .unwrap();
    source.approve_brief(&project).unwrap();
    let milestone = source.add_milestone(&project, "Milestone").unwrap();
    let task = source.add_task(&milestone, "Task", "Done").unwrap();
    source.approve(&project).unwrap();

    let mut document: Value = serde_json::from_str(&source.export_projects(None).unwrap()).unwrap();
    let mut target = Store::open(dir.path().join("target.db")).unwrap();

    document["format_version"] = 99.into();
    assert!(target.import_projects(&document.to_string()).is_err());

    document["format_version"] = 2.into();
    document["projects"][0]["milestones"][0]["tasks"][0]["status"] = "completed".into();
    assert!(target.import_projects(&document.to_string()).is_err());

    document["projects"][0]["milestones"][0]["tasks"][0]["status"] = "pending".into();
    document["projects"][0]["dependencies"] = serde_json::json!([{
        "kind": "task", "item_id": task, "prerequisite_id": task
    }]);
    assert!(target.import_projects(&document.to_string()).is_err());
    assert!(target.projects(true).unwrap().is_empty());
}
