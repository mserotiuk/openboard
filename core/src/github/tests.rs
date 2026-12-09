use super::*;

#[test]
fn merge_uses_the_field_base_and_keeps_the_conflict_loser() {
    let base = Fields { title: "Base".into(), notes: "Base notes".into(), ..Fields::default() };
    let local = Fields { title: "Local".into(), notes: "Local notes".into(), ..base.clone() };
    let remote = Fields { title: "GitHub".into(), closed: true, ..base.clone() };
    let result = merge(
        &base,
        &local,
        &remote,
        Times { title: 100, ..Times::default() },
        Times { title: 200, ..Times::default() },
    );
    assert_eq!(result.fields.title, "GitHub");
    assert_eq!(result.fields.notes, "Local notes");
    assert!(result.fields.closed);
    assert_eq!(result.conflicts, vec![("title", "Local".into(), "GitHub".into())]);
    let result = merge(
        &base,
        &local,
        &remote,
        Times { title: 300, ..Times::default() },
        Times { title: 200, ..Times::default() },
    );
    assert_eq!(result.fields.title, "Local");
    assert_eq!(result.conflicts, vec![("title", "GitHub".into(), "Local".into())]);
}

#[derive(Default)]
struct FakeGitHub {
    repos: BTreeMap<String, FakeRepo>,
    offline: bool,
    lose_create_response: bool,
    cursors: Vec<(String, Option<String>)>,
    field_time_reads: usize,
}

#[derive(Default)]
struct FakeRepo {
    issues: BTreeMap<i64, Issue>,
    issue_comments: BTreeMap<i64, Vec<GitHubComment>>,
    labels: BTreeMap<String, String>,
    milestones: BTreeSet<String>,
    times: BTreeMap<i64, Times>,
    next_number: i64,
    omit_from_delta: BTreeSet<i64>,
    fail_issue_lookup: bool,
}

impl FakeRepo {
    fn add(&mut self, fields: Fields, marker: Option<String>) -> Issue {
        self.next_number += 1;
        let number = self.next_number;
        let issue = Issue { number, fields, marker, updated_at: "2026-12-01T10:00:00Z".into(), is_pull_request: false };
        self.issues.insert(number, issue.clone());
        issue
    }

    fn write_definitions(&mut self, fields: &Fields) {
        for label in &fields.labels {
            self.labels.entry(label.name.clone()).or_insert_with(|| label.color.clone());
        }
        if let Some(milestone) = &fields.milestone {
            self.milestones.insert(milestone.title.clone());
        }
    }
}

impl Transport for FakeGitHub {
    fn validate(&mut self, repo: &str) -> Result<String, CoreError> {
        if self.repos.contains_key(repo) { Ok(repo.into()) } else { Err(CoreError::not_found(repo)) }
    }

    fn changes(&mut self, repo: &str, since: Option<&str>) -> Result<Changes, CoreError> {
        self.cursors.push((repo.into(), since.map(str::to_owned)));
        if self.offline {
            return Err(CoreError::invalid("Offline"));
        }
        let repo = self.repos.get(repo).ok_or_else(|| CoreError::invalid("No repo access"))?;
        Ok(Changes {
            issues: repo
                .issues
                .values()
                .filter(|issue| {
                    !repo.omit_from_delta.contains(&issue.number)
                        && since.is_none_or(|since| issue.updated_at.as_str() >= since)
                })
                .cloned()
                .collect(),
            present: repo
                .issues
                .iter()
                .filter(|(_, issue)| !issue.is_pull_request)
                .map(|(number, issue)| {
                    (
                        *number,
                        IssueSummary {
                            updated_at: issue.updated_at.clone(),
                            comments: repo.issue_comments.get(number).map_or(0, |comments| comments.len() as i64),
                        },
                    )
                })
                .collect(),
            comment_updates: repo.issue_comments.keys().copied().collect(),
        })
    }

    fn issue(&mut self, repo: &str, number: i64) -> Result<Issue, CoreError> {
        let repo = &self.repos[repo];
        if repo.fail_issue_lookup {
            return Err(CoreError::invalid("Issue lookup failed"));
        }
        Ok(repo.issues[&number].clone())
    }

    fn comments(&mut self, repo: &str, number: i64) -> Result<Vec<GitHubComment>, CoreError> {
        Ok(self.repos[repo].issue_comments.get(&number).cloned().unwrap_or_default())
    }

    fn field_times(&mut self, repo: &str, issue: &Issue) -> Result<Times, CoreError> {
        self.field_time_reads += 1;
        self.repos[repo].times.get(&issue.number).copied().ok_or_else(|| CoreError::invalid("Timeline unavailable"))
    }

    fn create(&mut self, repo: &str, marker: &str, fields: &Fields) -> Result<Issue, CoreError> {
        let repo = self.repos.get_mut(repo).unwrap();
        repo.write_definitions(fields);
        let issue = repo.add(Fields { closed: false, ..fields.clone() }, Some(marker.into()));
        if std::mem::take(&mut self.lose_create_response) {
            return Err(CoreError::invalid("Lost response after creation"));
        }
        Ok(issue)
    }

    fn update(&mut self, repo: &str, issue: &Issue, fields: &Fields) -> Result<Issue, CoreError> {
        let repo = self.repos.get_mut(repo).unwrap();
        assert_eq!(repo.issues[&issue.number].fields, issue.fields);
        repo.write_definitions(fields);
        let issue = repo.issues.get_mut(&issue.number).unwrap();
        issue.fields = fields.clone();
        Ok(issue.clone())
    }
}

const FIRST: &str = "owner/first";
const SECOND: &str = "owner/second";

fn setup() -> (std::sync::Arc<ProjectStore>, String, FakeGitHub) {
    let store = ProjectStore::open(":memory:".into()).unwrap();
    let project = store.create_project("GitHub sync".into()).unwrap();
    let mut github = FakeGitHub {
        repos: BTreeMap::from([(FIRST.into(), FakeRepo::default()), (SECOND.into(), FakeRepo::default())]),
        ..FakeGitHub::default()
    };
    store.link_repo_with(&project.id, "Owner/First", false, &mut github).unwrap();
    (store, project.id, github)
}

fn sync(store: &ProjectStore, github: &mut FakeGitHub) -> Vec<GitHubSyncResult> {
    let results = store.sync_with(None, github).unwrap();
    assert!(results.iter().all(|result| result.error.is_none()), "{results:?}");
    results
}

fn add_local(store: &ProjectStore, project: &str, title: &str) -> TaskItem {
    let todo = store.lanes(project.into()).unwrap().into_iter().find(|lane| lane.status == TaskStatus::Todo).unwrap();
    store.create_task(todo.id, title.into(), false).unwrap()
}

fn remote_fields(title: &str) -> Fields {
    Fields {
        title: title.into(),
        notes: "## Markdown\n\n- [ ] Review".into(),
        closed: true,
        labels: vec![Label { name: "Finding".into(), color: "ff3b30".into() }],
        milestone: Some(Milestone { title: "First release".into(), description: "Release notes".into() }),
    }
}

#[test]
fn pulls_each_mapped_field_and_read_only_comments_and_skips_pull_requests() {
    let (store, project, mut github) = setup();
    let remote = github.repos.get_mut(FIRST).unwrap();
    let issue = remote.add(remote_fields("Issue from GitHub"), None);
    remote.issue_comments.insert(
        issue.number,
        vec![GitHubComment {
            id: 20,
            author: "reviewer".into(),
            body: "Looks good".into(),
            created_at: issue.updated_at.clone(),
            url: "https://github.com/owner/first/issues/1#issuecomment-20".into(),
        }],
    );
    let pull = remote.add(remote_fields("A pull request"), None);
    remote.issues.get_mut(&pull.number).unwrap().is_pull_request = true;
    sync(&store, &mut github);
    let tasks = store.tasks(project.clone()).unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.title, issue.fields.title);
    assert_eq!(task.notes, issue.fields.notes);
    assert_eq!(task.status, TaskStatus::Done);
    assert_eq!(store.labels(project.clone()).unwrap()[0].color, "red");
    assert_eq!(store.labels(project.clone()).unwrap()[0].name, "Finding");
    assert_eq!(task.label_ids, vec![store.labels(project.clone()).unwrap()[0].id.clone()]);
    assert_eq!(store.modules(project.clone()).unwrap()[0].name, "First release");
    assert_eq!(task.module_id.as_deref(), Some(store.modules(project.clone()).unwrap()[0].id.as_str()));
    assert_eq!(store.github_task(task.id.clone()).unwrap().comments[0].body, "Looks good");

    let remote = github.repos.get_mut(FIRST).unwrap();
    let changed = remote.issues.get_mut(&issue.number).unwrap();
    changed.updated_at = "2099-01-01T01:00:00Z".into();
    changed.fields.closed = false;
    changed.fields.labels.clear();
    changed.fields.milestone = None;
    remote.issue_comments.clear();
    sync(&store, &mut github);
    let task = &store.tasks(project.clone()).unwrap()[0];
    assert_eq!(task.status, TaskStatus::Todo);
    assert_eq!(
        task.lane_id,
        store.lanes(project).unwrap().into_iter().find(|lane| lane.status == TaskStatus::Todo).unwrap().id
    );
    assert!(task.label_ids.is_empty());
    assert_eq!(task.module_id, None);
    assert!(store.github_task(task.id.clone()).unwrap().comments.is_empty());
    assert!(store.task_history(task.id.clone()).unwrap().iter().any(|change| change.field == "GitHub: status"));
    assert!(github.cursors[1].1.is_some());
}

#[test]
fn pushes_pending_and_offline_edits_to_the_assigned_repos() {
    let (store, project, mut github) = setup();
    let first = add_local(&store, &project, "First queued task");
    store.link_repo_with(&project, SECOND, true, &mut github).unwrap();
    let second = add_local(&store, &project, "Second queued task");
    let local = add_local(&store, &project, "Local notes only");
    store.set_task_github_repo(local.id, None).unwrap();
    let label = store.create_label(project.clone(), "Local label".into(), "teal".into()).unwrap();
    let module = store.create_module(project.clone(), "Local module".into(), "Description".into()).unwrap();
    store.set_task_labels(first.id.clone(), vec![label.id.clone()]).unwrap();
    store
        .update_task(TaskItem { notes: "**Local Markdown**".into(), module_id: Some(module.id), ..first.clone() })
        .unwrap();
    store.set_task_status(first.id.clone(), TaskStatus::Done).unwrap();

    github.offline = true;
    let failures = store.sync_with(None, &mut github).unwrap();
    assert!(failures.iter().all(|failure| failure.error.as_deref() == Some("Offline")));
    assert!(
        store
            .github_repos(project.clone())
            .unwrap()
            .iter()
            .all(|repo| repo.last_sync_at.is_none() && repo.last_error.is_some())
    );
    assert_eq!(store.github_task(first.id.clone()).unwrap().number, None);
    github.offline = false;
    sync(&store, &mut github);
    assert_eq!(github.repos[FIRST].issues[&1].fields.notes, "**Local Markdown**");
    assert!(github.repos[FIRST].issues[&1].fields.closed);
    assert_eq!(github.repos[FIRST].labels["Local label"], "30b0c7");
    assert!(github.repos[FIRST].milestones.contains("Local module"));
    assert_eq!(github.repos[SECOND].issues[&1].fields.title, second.title);
    assert_eq!(github.repos[SECOND].issues.len(), 1);
    assert_eq!(store.github_task(first.id.clone()).unwrap().repo.as_deref(), Some(FIRST));
    assert_eq!(store.github_task(second.id.clone()).unwrap().repo.as_deref(), Some(SECOND));
    let task = store.set_task_status(first.id, TaskStatus::Todo).unwrap();
    store.update_task(TaskItem { title: "After offline change".into(), ..task }).unwrap();
    sync(&store, &mut github);
    assert!(!github.repos[FIRST].issues[&1].fields.closed);
    assert_eq!(github.repos[FIRST].issues[&1].fields.title, "After offline change");
}

#[test]
fn merges_independent_fields_and_records_each_conflict_with_its_loser() {
    let (store, project, mut github) = setup();
    github.repos.get_mut(FIRST).unwrap().add(remote_fields("Base title"), None);
    sync(&store, &mut github);
    let task = &store.tasks(project.clone()).unwrap()[0];
    store
        .update_task(TaskItem { title: "Local title".into(), notes: "Independent local notes".into(), ..task.clone() })
        .unwrap();
    let remote = github.repos.get_mut(FIRST).unwrap();
    let issue = remote.issues.get_mut(&1).unwrap();
    issue.fields.title = "Remote title".into();
    issue.updated_at = "2099-01-01T00:00:00Z".into();
    remote.times.insert(
        1,
        Times { title: state::timestamp(&store.connection(), &issue.updated_at).unwrap(), ..Times::default() },
    );
    assert_eq!(sync(&store, &mut github)[0].conflicts, 1);
    let saved = &store.tasks(project).unwrap()[0];
    assert_eq!(saved.title, "Remote title");
    assert_eq!(saved.notes, "Independent local notes");
    assert_eq!(github.repos[FIRST].issues[&1].fields.notes, "Independent local notes");
    assert!(store.task_history(task.id.clone()).unwrap().iter().any(|change| change.field == "GitHub: title conflict"
        && change.old_value == "Local title"
        && change.new_value == "Remote title"));
    assert_eq!(sync(&store, &mut github)[0].conflicts, 0);
}

#[test]
fn local_archive_and_delete_leave_github_alone_and_a_missing_issue_archives_locally() {
    let (store, project, mut github) = setup();
    let first = add_local(&store, &project, "Archive locally");
    sync(&store, &mut github);
    let number = store.github_task(first.id.clone()).unwrap().number.unwrap();
    let archived = store.archive_task(first.id).unwrap();
    store.update_task(TaskItem { title: "Dirty archived title".into(), ..archived.clone() }).unwrap();
    sync(&store, &mut github);
    assert_eq!(github.repos[FIRST].issues[&number].fields.title, "Archive locally");
    store.delete_task(archived.id).unwrap();
    store.unlink_github_repo(project.clone(), FIRST.into()).unwrap();
    store.link_repo_with(&project, FIRST, false, &mut github).unwrap();
    sync(&store, &mut github);
    assert!(store.tasks(project.clone()).unwrap().is_empty());
    assert!(store.archived_tasks(project.clone()).unwrap().is_empty());
    assert!(github.repos[FIRST].issues.contains_key(&number));

    let task = add_local(&store, &project, "Removed on GitHub");
    sync(&store, &mut github);
    let number = store.github_task(task.id.clone()).unwrap().number.unwrap();
    github.repos.get_mut(FIRST).unwrap().issues.remove(&number);
    assert_eq!(sync(&store, &mut github)[0].archived, 1);
    assert_eq!(store.archived_tasks(project).unwrap()[0].id, task.id);
    assert!(store.task_history(task.id).unwrap()[0].new_value.contains("deleted or transferred"));
}

#[test]
fn recovers_an_issue_when_the_create_response_was_lost_and_export_keeps_the_binding() {
    let (store, project, mut github) = setup();
    let task = add_local(&store, &project, "Create once");
    github.lose_create_response = true;
    assert!(store.sync_with(None, &mut github).unwrap()[0].error.is_some());
    assert!(store.github_task(task.id.clone()).unwrap().number.is_none());
    let restored = ProjectStore::open(":memory:".into()).unwrap();
    restored.import_json(store.export_project_json(project.clone()).unwrap(), crate::ImportMode::Replace).unwrap();
    sync(&restored, &mut github);
    assert_eq!(github.repos[FIRST].issues.len(), 1);
    assert_eq!(restored.tasks(project).unwrap().len(), 1);
    assert_eq!(restored.github_task(task.id).unwrap().number, Some(1));
}

#[test]
fn backfills_issues_that_the_issue_inventory_sees_before_the_incremental_feed() {
    let (store, project, mut github) = setup();
    sync(&store, &mut github);
    let remote = github.repos.get_mut(FIRST).unwrap();
    let issue = remote.add(remote_fields("Issue missing from delta"), None);
    remote.omit_from_delta.insert(issue.number);
    sync(&store, &mut github);
    let task = &store.tasks(project.clone()).unwrap()[0];
    assert_eq!(task.title, "Issue missing from delta");
    assert_eq!(store.github_task(task.id.clone()).unwrap().number, Some(issue.number));
    let changed = github.repos.get_mut(FIRST).unwrap().issues.get_mut(&issue.number).unwrap();
    changed.updated_at = "2099-01-01T00:00:00Z".into();
    changed.fields.title = "Edit missing from delta".into();
    sync(&store, &mut github);
    assert_eq!(store.tasks(project).unwrap()[0].title, "Edit missing from delta");
}

#[test]
fn a_failed_recovery_lookup_does_not_retry_the_create() {
    let (store, project, mut github) = setup();
    let task = add_local(&store, &project, "Create once");
    github.lose_create_response = true;
    assert!(store.sync_with(None, &mut github).unwrap()[0].error.is_some());

    let remote = github.repos.get_mut(FIRST).unwrap();
    remote.omit_from_delta.insert(1);
    remote.fail_issue_lookup = true;
    let result = &store.sync_with(None, &mut github).unwrap()[0];
    assert_eq!(result.error.as_deref(), Some("Issue lookup failed"));
    assert_eq!(github.repos[FIRST].issues.len(), 1);
    assert_eq!(store.github_task(task.id.clone()).unwrap().number, None);

    github.repos.get_mut(FIRST).unwrap().fail_issue_lookup = false;
    sync(&store, &mut github);
    assert_eq!(store.github_task(task.id).unwrap().number, Some(1));
    assert_eq!(github.repos[FIRST].issues.len(), 1);
}

#[test]
fn recovery_merges_github_body_edits_against_the_body_sent_in_the_create() {
    let (store, project, mut github) = setup();
    let task = add_local(&store, &project, "Create once");
    let task = store.update_task(TaskItem { notes: "Sent body".into(), ..task }).unwrap();
    github.lose_create_response = true;
    assert!(store.sync_with(None, &mut github).unwrap()[0].error.is_some());

    store.update_task(TaskItem { notes: "Local edit after POST".into(), ..task.clone() }).unwrap();
    let repo = github.repos.get_mut(FIRST).unwrap();
    let remote = repo.issues.get_mut(&1).unwrap();
    assert_eq!(remote.fields.notes, "Sent body");
    remote.fields.notes = "Edited on GitHub".into();
    remote.updated_at = "2099-01-01T00:00:00Z".into();
    let notes = state::timestamp(&store.connection(), &remote.updated_at).unwrap();
    repo.times.insert(1, Times { notes, ..Times::default() });
    let reopened = ProjectStore::open(":memory:".into()).unwrap();
    reopened.import_json(store.export_json().unwrap(), crate::ImportMode::Replace).unwrap();

    assert_eq!(sync(&reopened, &mut github)[0].conflicts, 1);
    assert_eq!(reopened.tasks(project).unwrap()[0].notes, "Edited on GitHub");
    assert_eq!(github.repos[FIRST].issues[&1].fields.notes, "Edited on GitHub");
    assert!(reopened.task_history(task.id).unwrap().iter().any(|change| {
        change.field == "GitHub: notes conflict"
            && change.old_value == "Local edit after POST"
            && change.new_value == "Edited on GitHub"
    }));
}

#[test]
fn merging_a_pending_export_preserves_an_established_binding_for_that_repo() {
    let (store, project, mut github) = setup();
    let task = add_local(&store, &project, "Create once");
    let pending = store.export_json().unwrap();
    sync(&store, &mut github);

    store.import_json(pending, crate::ImportMode::Merge).unwrap();
    assert_eq!(store.github_task(task.id).unwrap().number, Some(1));
    sync(&store, &mut github);
    assert_eq!(github.repos[FIRST].issues.len(), 1);
    assert_eq!(store.tasks(project).unwrap().len(), 1);
}

#[test]
fn merging_a_pre_attempt_export_still_recovers_a_lost_post_reply() {
    let (store, project, mut github) = setup();
    let task = add_local(&store, &project, "Create once");
    let pending = store.export_json().unwrap();
    github.lose_create_response = true;
    assert_eq!(store.sync_with(None, &mut github).unwrap()[0].error.as_deref(), Some("Lost response after creation"));

    store.import_json(pending, crate::ImportMode::Merge).unwrap();
    sync(&store, &mut github);
    assert_eq!(github.repos[FIRST].issues.len(), 1);
    assert_eq!(store.tasks(project).unwrap().len(), 1);
    assert_eq!(store.github_task(task.id).unwrap().number, Some(1));
}

#[test]
fn saving_priority_from_a_stale_editor_preserves_pulled_notes() {
    let (store, project, mut github) = setup();
    let task = add_local(&store, &project, "Edit priority");
    sync(&store, &mut github);
    let original = store.tasks(project.clone()).unwrap().into_iter().next().unwrap();
    let remote = github.repos.get_mut(FIRST).unwrap().issues.get_mut(&1).unwrap();
    remote.fields.notes = "Pulled from GitHub".into();
    remote.updated_at = "2099-01-01T00:00:00Z".into();
    sync(&store, &mut github);

    let edited = TaskItem { priority: Priority::High, ..original.clone() };
    let saved = store.update_task_from(original, edited).unwrap();
    assert_eq!(saved.priority, Priority::High);
    assert_eq!(saved.notes, "Pulled from GitHub");
    assert_eq!(store.task_history(task.id).unwrap()[0].field, "priority");
    sync(&store, &mut github);
    assert_eq!(github.repos[FIRST].issues[&1].fields.notes, "Pulled from GitHub");
}

#[test]
fn peer_and_github_orders_preserve_creation_and_independent_fields() {
    use crate::peer::tests::send;
    for seed in 0..6 {
        let (a, project, mut github) = setup();
        let b = ProjectStore::open(":memory:".into()).unwrap();
        let task = add_local(&a, &project, "First");
        send(&a, &b);
        sync(&b, &mut github);
        assert!(github.repos[FIRST].issues.is_empty());
        // The creator may lose its reply while the other device sees the issue first.
        github.lose_create_response = true;
        assert!(a.sync_with(None, &mut github).unwrap()[0].error.is_some());
        sync(&b, &mut github);
        sync(&a, &mut github);
        send(&a, &b);
        send(&b, &a);
        assert_eq!(b.tasks(project.clone()).unwrap().len(), 1);
        let mut on_a = a.tasks(project.clone()).unwrap().remove(0);
        on_a.title = "New title".into();
        a.update_task(on_a).unwrap();
        let mut on_b = b.tasks(project.clone()).unwrap().remove(0);
        on_b.notes = "New notes".into();
        b.update_task(on_b).unwrap();
        let mut n = seed + 1u32;
        for _ in 0..16 {
            n = n.wrapping_mul(1664525).wrapping_add(1013904223);
            match (n >> 16) % 4 {
                0 => send(&a, &b),
                1 => send(&b, &a),
                2 => {
                    sync(&a, &mut github);
                }
                _ => {
                    sync(&b, &mut github);
                }
            }
        }
        send(&a, &b);
        send(&b, &a);
        sync(&a, &mut github);
        sync(&b, &mut github);
        assert_eq!(github.repos[FIRST].issues.len(), 1);
        assert_eq!(github.repos[FIRST].issues[&1].fields.title, "New title");
        assert_eq!(github.repos[FIRST].issues[&1].fields.notes, "New notes");
        assert_eq!(a.github_task(task.id.clone()).unwrap().number, Some(1));
    }
}

#[test]
fn two_independent_imports_of_one_issue_keep_an_intervening_offline_edit() {
    use crate::peer::tests::send;
    let (a, p, mut gh) = setup();
    let b = ProjectStore::open(":memory:".into()).unwrap();
    send(&a, &b);
    gh.repos.get_mut(FIRST).unwrap().add(remote_fields("Existing issue"), None);
    sync(&a, &mut gh);
    let mut task = a.tasks(p.clone()).unwrap().remove(0);
    task.notes = "Edited offline".into();
    a.update_task(task).unwrap();
    sync(&b, &mut gh);
    send(&b, &a);
    send(&a, &b);
    for store in [&a, &b] {
        let tasks = store.tasks(p.clone()).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].notes, "Edited offline");
        assert_eq!(
            store.task_history(tasks[0].id.clone()).unwrap().iter().filter(|h| h.field == "GitHub: created").count(),
            1
        );
    }
    sync(&b, &mut gh);
    assert_eq!(gh.repos[FIRST].issues[&1].fields.notes, "Edited offline");
}

#[test]
fn an_invisible_accepted_post_is_never_retried() {
    let (a, p, mut gh) = setup();
    add_local(&a, &p, "Once");
    gh.lose_create_response = true;
    assert!(a.sync_with(None, &mut gh).unwrap()[0].error.is_some());
    let accepted = gh.repos.get_mut(FIRST).unwrap().issues.remove(&1).unwrap();
    assert!(a.sync_with(None, &mut gh).unwrap()[0].error.is_some());
    assert_eq!(gh.repos[FIRST].next_number, 1);
    gh.repos.get_mut(FIRST).unwrap().issues.insert(1, accepted);
    sync(&a, &mut gh);
    assert_eq!(gh.repos[FIRST].issues.len(), 1);
}

#[test]
fn http_callback_uses_the_existing_issue_mapper_without_a_gh_executable() {
    struct OfflineHttp;
    impl GitHubHttp for OfflineHttp {
        fn request(&self, method: String, endpoint: String, _body: Option<String>, paginate: bool) -> GitHubReply {
            assert_eq!(method, "GET");
            let (status, body) = if endpoint == "repos/owner/first" {
                assert!(!paginate);
                (200, r#"{"full_name":"owner/first","has_issues":true}"#)
            } else {
                assert!(paginate && endpoint.starts_with("repos/owner/first/issues?"));
                (503, "")
            };
            GitHubReply { status, body: body.into() }
        }
    }
    let store = ProjectStore::open(":memory:".into()).unwrap();
    let p = store.create_project("Mobile".into()).unwrap();
    store.link_github_repo_http(p.id.clone(), FIRST.into(), true, Box::new(OfflineHttp)).unwrap();
    assert!(
        store.sync_github_http(Some(p.id), Box::new(OfflineHttp)).unwrap()[0].error.as_ref().unwrap().contains("503")
    );
}

#[test]
fn clearing_a_concurrent_repo_selection_does_not_restore_the_losing_route() {
    use crate::peer::tests::send;
    let (a, p, mut gh) = setup();
    a.link_repo_with(&p, SECOND, false, &mut gh).unwrap();
    let t = add_local(&a, &p, "Routes");
    let b = ProjectStore::open(":memory:".into()).unwrap();
    a.set_task_github_repo(t.id.clone(), None).unwrap();
    send(&a, &b);
    a.set_task_github_repo(t.id.clone(), Some(FIRST.into())).unwrap();
    b.set_task_github_repo(t.id.clone(), Some(SECOND.into())).unwrap();
    send(&a, &b);
    send(&b, &a);
    a.set_task_github_repo(t.id.clone(), None).unwrap();
    send(&a, &b);
    send(&b, &a);
    for s in [&a, &b] {
        assert_eq!(s.github_task(t.id.clone()).unwrap().repo, None);
    }
}

#[test]
fn replacing_from_a_pre_post_backup_cannot_issue_another_post() {
    let (a, p, mut gh) = setup();
    let t = add_local(&a, &p, "Once");
    let backup = a.export_json().unwrap();
    sync(&a, &mut gh);
    a.import_json(backup, crate::ImportMode::Replace).unwrap();
    let accepted = gh.repos.get_mut(FIRST).unwrap().issues.remove(&1).unwrap();
    a.sync_with(None, &mut gh).unwrap();
    assert_eq!(gh.repos[FIRST].next_number, 1);
    gh.repos.get_mut(FIRST).unwrap().issues.insert(1, accepted);
    sync(&a, &mut gh);
    assert_eq!(a.github_task(t.id).unwrap().number, Some(1));
}

#[test]
fn later_github_label_does_not_override_an_offline_title() {
    use crate::peer::tests::send;
    for (phone_first, timeline) in [(true, true), (false, true), (true, false), (false, false)] {
        let (mac, p, mut gh) = setup();
        let phone = ProjectStore::open(":memory:".into()).unwrap();
        let repo = gh.repos.get_mut(FIRST).unwrap();
        repo.add(remote_fields("Base"), None);
        repo.issues.get_mut(&1).unwrap().updated_at = "2000-01-01T10:00:00Z".into();
        sync(&mac, &mut gh);
        send(&mac, &phone);
        let remote = gh.repos.get_mut(FIRST).unwrap().issues.get_mut(&1).unwrap();
        remote.fields.title = "GitHub edit".into();
        remote.updated_at = "2000-01-01T10:01:00Z".into();
        let mut task = mac.tasks(p.clone()).unwrap().remove(0);
        let id = task.id.clone();
        task.title = "Later Mac edit".into();
        mac.update_task(task).unwrap();
        let local_time = state::binding(&mac.connection(), &id).unwrap().unwrap().times.title;
        let repo = gh.repos.get_mut(FIRST).unwrap();
        let issue = repo.issues.get_mut(&1).unwrap();
        issue.fields.labels.clear();
        issue.updated_at = "2099-01-01T10:00:00Z".into();
        let title_at = state::timestamp(&mac.connection(), "2000-01-01T10:01:00Z").unwrap();
        let labels_at = state::timestamp(&mac.connection(), &issue.updated_at).unwrap();
        if timeline {
            repo.times.insert(1, Times { title: title_at, labels: labels_at, ..Times::default() });
        }
        let (winner, loser, winning_time, remote_title_time) = if timeline {
            ("Later Mac edit", "GitHub edit", local_time, title_at)
        } else {
            ("GitHub edit", "Later Mac edit", labels_at, labels_at)
        };
        // Pull the earlier edit after the Mac has written, even on a clock well ahead of it.
        phone.connection().execute("UPDATE peer_clock SET tick=?1", [db::now_millis() * 1000 + 60_000_000]).unwrap();
        sync(&phone, &mut gh);
        assert_eq!(phone.tasks(p.clone()).unwrap()[0].title, "GitHub edit");
        let binding = state::binding(&phone.connection(), &id).unwrap().unwrap();
        assert_eq!((binding.times.title, binding.times.labels), (remote_title_time, labels_at));
        if phone_first {
            send(&phone, &mac)
        } else {
            send(&mac, &phone)
        }
        send(&phone, &mac);
        send(&mac, &phone);
        send(&phone, &mac);
        for s in [&mac, &phone] {
            assert_eq!(s.tasks(p.clone()).unwrap()[0].title, winner);
            assert_eq!(state::binding(&s.connection(), &id).unwrap().unwrap().times.title, winning_time);
            let h = s.task_history(id.clone()).unwrap();
            let conflicts: Vec<_> = h.iter().filter(|c| c.field == "GitHub: title conflict").collect();
            assert_eq!(conflicts.len(), 1);
            assert_eq!((&*conflicts[0].old_value, &*conflicts[0].new_value), (loser, winner));
        }
        sync(&phone, &mut gh);
        assert_eq!(gh.repos[FIRST].issues[&1].fields.title, winner);
    }
}

#[test]
fn legacy_pending_import_requires_one_explicit_publisher() {
    use crate::peer::tests::send;
    let (source, p, mut gh) = setup();
    let t = add_local(&source, &p, "Imported once");
    let mut legacy: serde_json::Value = serde_json::from_str(&source.export_json().unwrap()).unwrap();
    legacy["version"] = 10.into();
    legacy.as_object_mut().unwrap().remove("task_owners");
    let (a, b) = (ProjectStore::open(":memory:".into()).unwrap(), ProjectStore::open(":memory:".into()).unwrap());
    for store in [&a, &b] {
        store.import_json(legacy.to_string(), crate::ImportMode::Replace).unwrap();
        store.sync_with(None, &mut gh).unwrap();
    }
    assert_eq!(gh.repos[FIRST].next_number, 0);
    a.set_task_github_repo(t.id.clone(), Some(FIRST.into())).unwrap();
    a.import_json(legacy.to_string(), crate::ImportMode::Replace).unwrap();
    sync(&a, &mut gh);
    let hidden = gh.repos.get_mut(FIRST).unwrap().issues.remove(&1).unwrap();
    b.sync_with(None, &mut gh).unwrap();
    send(&b, &a);
    send(&a, &b);
    gh.repos.get_mut(FIRST).unwrap().issues.insert(1, hidden);
    sync(&b, &mut gh);
    sync(&a, &mut gh);
    assert_eq!(gh.repos[FIRST].next_number, 1);
    for store in [&a, &b] {
        assert_eq!(store.github_task(t.id.clone()).unwrap().number, Some(1));
    }
}

#[test]
fn fresh_link_imports_marked_issue_and_converges_with_its_source() {
    use crate::peer::tests::send;
    let (mac, p, mut gh) = setup();
    let phone = ProjectStore::open(":memory:".into()).unwrap();
    send(&mac, &phone);
    let mut t = add_local(&mac, &p, "Already published");
    t.priority = Priority::High;
    mac.update_task(t.clone()).unwrap();
    sync(&mac, &mut gh);
    // The later upstream revision carries no information about board priority.
    gh.repos.get_mut(FIRST).unwrap().issues.get_mut(&1).unwrap().updated_at = "2099-01-01T10:01:00Z".into();
    sync(&phone, &mut gh);
    assert_eq!(phone.tasks(p.clone()).unwrap().len(), 1);
    assert_eq!(phone.github_task(t.id.clone()).unwrap().number, Some(1));
    send(&phone, &mac);
    send(&mac, &phone);
    sync(&phone, &mut gh);
    for store in [&mac, &phone] {
        let tasks = store.tasks(p.clone()).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].priority, Priority::High);
    }
    assert_eq!(gh.repos[FIRST].next_number, 1);
}

// Use the production GraphQL decoder: a successful empty timeline is distinct
// from a failed lookup, which the regular fake represents by absent field times.
struct EmptyTimeline;

impl GitHubHttp for EmptyTimeline {
    fn request(&self, _: String, endpoint: String, body: Option<String>, _: bool) -> GitHubReply {
        assert_eq!(endpoint, "graphql");
        let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
        let mut issue = serde_json::json!({
            "lastEditedAt": null, "title": {"nodes":[]}, "closed": {"nodes":[]},
            "labels": {"nodes":[{"createdAt":"2099-01-01T10:00:00Z"}]}, "milestone": {"nodes":[]}
        });
        if body["query"].as_str().unwrap().lines().any(|line| line.trim() == "createdAt") {
            issue["createdAt"] = "2000-01-01T10:00:00Z".into();
        }
        GitHubReply { status: 200, body: serde_json::json!({"data":{"repository":{"issue":issue}}}).to_string() }
    }
}

fn labeled_issue_with_empty_timeline(repo: &mut FakeRepo) {
    let issue = repo.issues.get_mut(&1).unwrap();
    issue.updated_at = "2099-01-01T10:00:00Z".into();
    issue.fields.labels.push(Label { name: "remote".into(), color: "ff0000".into() });
    let times = gh::Gh::with_http(Box::new(EmptyTimeline)).field_times(FIRST, issue).unwrap();
    repo.times.insert(1, times);
}

#[test]
fn never_renamed_title_yields_to_an_offline_edit_after_a_github_label() {
    use crate::peer::tests::send;
    let (mac, p, mut gh) = setup();
    let phone = ProjectStore::open(":memory:".into()).unwrap();
    send(&mac, &phone);
    let mut task = add_local(&mac, &p, "Original title");
    sync(&mac, &mut gh);
    task.title = "Offline title".into();
    mac.update_task(task).unwrap();
    labeled_issue_with_empty_timeline(gh.repos.get_mut(FIRST).unwrap());
    sync(&phone, &mut gh);
    send(&phone, &mac);
    send(&mac, &phone);
    for store in [&mac, &phone] {
        assert_eq!(store.tasks(p.clone()).unwrap()[0].title, "Offline title");
    }
}

#[test]
fn marked_issue_preserves_the_source_lane_within_the_github_state() {
    use crate::peer::tests::send;
    for (closed, offline_close) in [(false, false), (true, false), (false, true)] {
        let (mac, p, mut gh) = setup();
        let phone = ProjectStore::open(":memory:".into()).unwrap();
        send(&mac, &phone);
        let task = add_local(&mac, &p, "On the board");
        let doing = mac.lanes(p.clone()).unwrap().into_iter().find(|l| l.status == TaskStatus::Doing).unwrap();
        mac.move_task(task.id.clone(), doing.id.clone(), 0).unwrap();
        sync(&mac, &mut gh);
        if offline_close {
            let done = mac.lanes(p.clone()).unwrap().into_iter().find(|l| l.status == TaskStatus::Done).unwrap();
            mac.move_task(task.id.clone(), done.id, 0).unwrap();
            // The newer issue-wide update below is unrelated to the original open state.
            labeled_issue_with_empty_timeline(gh.repos.get_mut(FIRST).unwrap());
        }
        if !closed && !offline_close {
            let repo = gh.repos.get_mut(FIRST).unwrap();
            let title_at = state::timestamp(&mac.connection(), "2000-01-02T10:00:00Z").unwrap();
            repo.times.insert(1, Times { title: title_at, ..Times::default() });
            repo.issues.get_mut(&1).unwrap().fields.title = "Upstream title".into();
            let mut local = mac.tasks(p.clone()).unwrap().remove(0);
            local.title = "Later local title".into();
            mac.update_task(local).unwrap();
        }
        let issue = gh.repos.get_mut(FIRST).unwrap().issues.get_mut(&1).unwrap();
        issue.fields.closed = closed;
        issue.updated_at = "2099-01-01T10:00:00Z".into();
        sync(&phone, &mut gh);
        send(&phone, &mac);
        send(&mac, &phone);
        for store in [&mac, &phone] {
            let t = store.tasks(p.clone()).unwrap().remove(0);
            if closed || offline_close {
                assert_eq!(t.status, TaskStatus::Done);
            } else {
                assert_eq!(t.lane_id, doing.id);
                assert_eq!(t.title, "Later local title");
                assert!(
                    store
                        .task_history(t.id)
                        .unwrap()
                        .iter()
                        .any(|e| e.field == "GitHub: title conflict" && e.old_value == "Upstream title")
                );
            }
        }
        sync(&mac, &mut gh);
        assert_eq!(gh.repos[FIRST].issues[&1].fields.closed, closed || offline_close);
    }
}

#[test]
fn timeline_and_fallback_pulls_of_one_revision_leave_one_history_entry() {
    use crate::peer::tests::send;
    let (a, p, mut gh) = setup();
    let b = ProjectStore::open(":memory:".into()).unwrap();
    gh.repos.get_mut(FIRST).unwrap().add(remote_fields("Base"), None);
    sync(&a, &mut gh);
    send(&a, &b);
    let issue = gh.repos.get_mut(FIRST).unwrap().issues.get_mut(&1).unwrap();
    issue.fields.title = "Renamed".into();
    issue.updated_at = "2099-01-01T10:00:00Z".into();
    let field_at = state::timestamp(&a.connection(), "2001-01-01T00:00:00Z").unwrap();
    gh.repos.get_mut(FIRST).unwrap().times.insert(1, Times { title: field_at, ..Times::default() });
    sync(&a, &mut gh);
    let repo = gh.repos.get_mut(FIRST).unwrap();
    repo.times.clear();
    // Same title change, seen after another issue-wide update on the fallback device.
    let issue = repo.issues.get_mut(&1).unwrap();
    issue.updated_at = "2099-01-02T10:00:00Z".into();
    issue.fields.labels.clear();
    sync(&b, &mut gh);
    assert_eq!(gh.field_time_reads, 2);
    sync(&b, &mut gh);
    assert_eq!(gh.field_time_reads, 2, "unchanged fields require no timeline query");
    send(&a, &b);
    send(&b, &a);
    for store in [&a, &b] {
        let task = store.tasks(p.clone()).unwrap().remove(0);
        let history = store.task_history(task.id).unwrap();
        assert_eq!(history.iter().filter(|e| e.field == "GitHub: title" && e.new_value == "Renamed").count(), 1);
    }
    b.import_json(b.export_json().unwrap(), crate::ImportMode::Replace).unwrap();
    // A genuine repetition of Base → Renamed must still get its own event after restore.
    for title in ["Base", "Renamed"] {
        gh.repos.get_mut(FIRST).unwrap().issues.get_mut(&1).unwrap().fields.title = title.into();
        sync(&a, &mut gh);
        sync(&b, &mut gh);
    }
    send(&a, &b);
    send(&b, &a);
    for store in [&a, &b] {
        let task = store.tasks(p.clone()).unwrap().remove(0);
        let history = store.task_history(task.id).unwrap();
        assert_eq!(history.iter().filter(|e| e.field == "GitHub: title" && e.new_value == "Renamed").count(), 2);
    }
}
