//! #1238: stream group derivation and find-or-create tests.

use super::*;
use rsi_common::types::NewIssue;

fn issue_with(store: &Store, project: Uuid, labels: &[&str]) -> Uuid {
    store
        .create_issue(&NewIssue {
            project_id: project,
            title: "stream issue".to_string(),
            body: String::new(),
            priority: None,
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            created_by_session_id: None,
            assignee: None,
            idea_id: None,
            source_event_id: None,
            source_finding_ref: None,
        })
        .expect("create issue")
        .id
}

#[test]
fn mapping_picks_the_topical_stream_over_kaizen_and_ignores_unknown_labels() {
    let name = |labels: &[&str]| stream_for_issue_labels(labels).map(|s| s.name);
    assert_eq!(name(&["operator-request", "manager", "tui"]), Some("tui"));
    assert_eq!(name(&["kaizen", "desktop"]), Some("desktop"));
    assert_eq!(name(&["Kaizen"]), Some("kaizen"));
    assert_eq!(name(&["merge-queue"]), Some("gate & queue"));
    assert_eq!(name(&["lander", "disk"]), Some("gate & queue"));
}

#[test]
fn mapping_falls_back_to_no_stream() {
    assert_eq!(stream_for_issue_labels::<&str>(&[]), None);
    assert_eq!(
        stream_for_issue_labels(&["bug", "hub-5907", "chronic"]),
        None
    );
}

#[test]
fn find_or_create_is_idempotent_and_scoped_to_the_project() {
    let store = Store::open_in_memory().expect("store");
    let project = rsid_store::store::d04_test_project_id();
    let other = Uuid::new_v4();
    let stream = stream_for_issue_labels(&["tui"]).expect("tui stream");

    let first = store
        .find_or_create_stream_group(project, stream)
        .expect("create");
    let second = store
        .find_or_create_stream_group(project, stream)
        .expect("find");
    assert_eq!(first, second);
    let elsewhere = store
        .find_or_create_stream_group(other, stream)
        .expect("other project");
    assert_ne!(first, elsewhere);

    let labels = store.load_labels().expect("labels");
    assert_eq!(labels.iter().filter(|l| l.name == "tui").count(), 2);
    let row = labels.iter().find(|l| l.id == first).expect("row");
    assert_eq!(row.project_id, Some(project));
    assert_eq!(row.color, stream.color);
}

#[test]
fn issue_worker_group_is_derived_from_the_issue_labels() {
    let store = Store::open_in_memory().expect("store");
    let project = rsid_store::store::d04_test_project_id();
    let issue = issue_with(&store, project, &["operator-request", "tui"]);
    let again = issue_with(&store, project, &["tui", "kaizen"]);
    let plain = issue_with(&store, project, &["bug"]);

    let group = store
        .issue_worker_stream_group(project, issue)
        .expect("derive")
        .expect("a tui group");
    assert_eq!(
        store
            .issue_worker_stream_group(project, again)
            .expect("again"),
        Some(group)
    );
    assert_eq!(
        store.get_label(group).expect("get").expect("row").name,
        "tui"
    );
    // Fallback paths: no stream label, unknown Issue, foreign project.
    assert_eq!(
        store
            .issue_worker_stream_group(project, plain)
            .expect("plain"),
        None
    );
    assert_eq!(
        store
            .issue_worker_stream_group(project, Uuid::new_v4())
            .expect("missing"),
        None
    );
    assert_eq!(
        store
            .issue_worker_stream_group(Uuid::new_v4(), issue)
            .expect("foreign"),
        None
    );
    assert_eq!(store.load_labels().expect("labels").len(), 1);
}

#[test]
fn a_session_filed_in_a_stream_group_keeps_it_and_old_rows_stay_ungrouped() {
    let store = Store::open_in_memory().expect("store");
    let project = rsid_store::store::d04_test_project_id();
    let mut old = rsid_store::test_support::make_test_session();
    store.insert_session(&old).expect("insert old");
    let group = store
        .find_or_create_stream_group(project, stream_for_issue_labels(&["disk"]).expect("disk"))
        .expect("group");
    old.id = Uuid::new_v4();
    old.group_id = Some(group);
    let grouped = old.id;
    store.insert_session(&old).expect("insert grouped");
    let loaded = store.get_session(grouped).expect("get").expect("row");
    assert_eq!(loaded.group_id, Some(group));
    let untouched = store
        .load_sessions()
        .expect("load")
        .into_iter()
        .filter(|s| s.id != grouped)
        .all(|s| s.group_id.is_none());
    assert!(untouched);
}
