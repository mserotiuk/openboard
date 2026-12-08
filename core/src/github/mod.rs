//! GitHub is an optional peer. The SQLite copy and its history work without the transport.
mod gh;
mod state;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::db;
use crate::error::CoreError;
use crate::model::{Lane, Priority, TaskChange, TaskItem, TaskKind, TaskStatus};
use crate::store::ProjectStore;

pub(crate) use state::{Export, export, import, migrate};

// An ownerless import cannot authorize any installation to send an issue POST.
pub(crate) const UNASSIGNED: &str = "00000000-0000-0000-0000-000000000000";

/// A native client supplies authenticated HTTPS and pagination. The core owns
/// mapping, creation authority, durable recovery and three-way merge.
#[uniffi::export(callback_interface)]
pub trait GitHubHttp: Send + Sync {
    fn request(&self, method: String, endpoint: String, body: Option<String>, paginate: bool) -> GitHubReply;
}
#[derive(uniffi::Record)]
pub struct GitHubReply {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct GitHubRepo {
    pub project_id: String,
    pub repo: String,
    pub is_default: bool,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct GitHubComment {
    pub id: i64,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct GitHubTask {
    pub repo: Option<String>,
    pub number: Option<i64>,
    pub missing: bool,
    pub comments: Vec<GitHubComment>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
pub struct GitHubSyncResult {
    pub project_id: String,
    pub repo: String,
    pub pulled: u32,
    pub pushed: u32,
    pub archived: u32,
    pub conflicts: u32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Label {
    name: String,
    color: String,
}

impl PartialEq for Label {
    fn eq(&self, other: &Self) -> bool {
        name_key(&self.name) == name_key(&other.name)
    }
}
impl Eq for Label {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Milestone {
    title: String,
    description: String,
}

impl PartialEq for Milestone {
    fn eq(&self, other: &Self) -> bool {
        name_key(&self.title) == name_key(&other.title)
    }
}
impl Eq for Milestone {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Fields {
    title: String,
    notes: String,
    closed: bool,
    labels: Vec<Label>,
    milestone: Option<Milestone>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Snapshot {
    #[serde(flatten)]
    fields: Fields,
    // Older snapshots start with an empty predecessor for each field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    field_revisions: BTreeMap<String, String>,
}

impl Snapshot {
    fn observe(&mut self, next: &Fields) {
        // Hash only values that the GitHub merge compares (label names and milestone title).
        fn advance<T: Serialize + PartialEq>(revisions: &mut BTreeMap<String, String>, field: &str, from: &T, to: &T) {
            if from != to {
                let key = serde_json::to_string(&(revisions.get(field), from, to)).expect("fields serialize");
                revisions.insert(field.into(), remote_id("github-field", field, &key));
            }
        }
        let labels = |fields: &Fields| fields.labels.iter().map(|label| name_key(&label.name)).collect::<Vec<_>>();
        let module = |fields: &Fields| fields.milestone.as_ref().map(|m| name_key(&m.title));
        let revisions = &mut self.field_revisions;
        advance(revisions, "title", &self.fields.title, &next.title);
        advance(revisions, "notes", &self.fields.notes, &next.notes);
        advance(revisions, "status", &self.fields.closed, &next.closed);
        advance(revisions, "labels", &labels(&self.fields), &labels(next));
        advance(revisions, "module", &module(&self.fields), &module(next));
        self.fields = next.clone();
    }
}

#[derive(Debug, Clone)]
struct Issue {
    number: i64,
    updated_at: String,
    fields: Fields,
    marker: Option<String>,
    is_pull_request: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Times {
    title: i64,
    notes: i64,
    closed: i64,
    labels: i64,
    milestone: i64,
}

impl Times {
    fn with_fallback(mut self, updated: i64) -> Self {
        for time in [&mut self.title, &mut self.notes, &mut self.closed, &mut self.labels, &mut self.milestone] {
            // A newer timeline event may have arrived after the REST issue was read.
            if *time == 0 || *time > updated {
                *time = updated;
            }
        }
        self
    }

    fn at(self, field: &str, updated: i64) -> i64 {
        match field {
            "title" | "title_at" => self.title,
            "notes" | "notes_at" => self.notes,
            "module" | "module_id" | "milestone_at" => self.milestone,
            "labels" | "labels_at" => self.labels,
            "lane_id" | "status" | "closed_at" | "completed_at" | "sort_order" => self.closed,
            _ => updated,
        }
    }
}

struct IssueSummary {
    updated_at: String,
    comments: i64,
}

struct Changes {
    issues: Vec<Issue>,
    present: BTreeMap<i64, IssueSummary>,
    comment_updates: BTreeSet<i64>,
}

/// The engine operates on issue fields. Authentication, API pagination, and GitHub's IDs for
/// labels and milestones belong to the transport.
trait Transport {
    fn validate(&mut self, repo: &str) -> Result<String, CoreError>;
    fn changes(&mut self, repo: &str, since: Option<&str>) -> Result<Changes, CoreError>;
    fn issue(&mut self, repo: &str, number: i64) -> Result<Issue, CoreError>;
    fn comments(&mut self, repo: &str, number: i64) -> Result<Vec<GitHubComment>, CoreError>;
    fn field_times(&mut self, repo: &str, issue: &Issue) -> Result<Times, CoreError>;
    fn prepare_create(&mut self, _repo: &str, _fields: &Fields) -> Result<(), CoreError> {
        Ok(())
    }
    fn create(&mut self, repo: &str, marker: &str, fields: &Fields) -> Result<Issue, CoreError>;
    fn update(&mut self, repo: &str, issue: &Issue, fields: &Fields) -> Result<Issue, CoreError>;
}

#[uniffi::export]
impl ProjectStore {
    pub fn github_repos(&self, project_id: String) -> Result<Vec<GitHubRepo>, CoreError> {
        db::project(&self.connection(), &project_id)?;
        state::repos(&self.connection(), Some(&project_id))
    }

    pub fn link_github_repo(
        &self,
        project_id: String,
        repo: String,
        make_default: bool,
    ) -> Result<GitHubRepo, CoreError> {
        self.link_repo_with(&project_id, &repo, make_default, &mut gh::Gh::default())
    }

    pub fn set_default_github_repo(&self, project_id: String, repo: String) -> Result<(), CoreError> {
        let repo = normalize_repo(&repo)?;
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        state::set_default(&transaction, &project_id, &repo)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn unlink_github_repo(&self, project_id: String, repo: String) -> Result<(), CoreError> {
        let _sync = self.github_lock()?;
        let repo = normalize_repo(&repo)?;
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        state::unlink(&transaction, &project_id, &repo)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn github_task(&self, task_id: String) -> Result<GitHubTask, CoreError> {
        Ok(state::binding(&self.connection(), &task_id)?.map(|binding| binding.details()).unwrap_or_default())
    }

    pub fn set_task_github_repo(&self, task_id: String, repo: Option<String>) -> Result<GitHubTask, CoreError> {
        let _sync = self.github_lock()?;
        let repo = repo.as_deref().map(normalize_repo).transpose()?;
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = db::task(&transaction, &task_id)?;
        let old = state::binding(&transaction, &task_id)?;
        if repo.is_some() {
            transaction.execute(
                "UPDATE task SET peer_owner=(SELECT device FROM peer_clock) WHERE id=?1 AND peer_owner=?2",
                params![task_id, UNASSIGNED],
            )?;
        }
        if old.as_ref().map(|b| &b.repo) == repo.as_ref() {
            transaction.commit()?;
            return Ok(old.map(|b| b.details()).unwrap_or_default());
        }
        if let Some(repo) = &repo {
            state::require_repo(&transaction, &task.project_id, repo)?;
        }
        transaction.execute("DELETE FROM github_task WHERE task_id = ?1", [&task_id])?;
        if let Some(repo) = &repo {
            state::insert_pending(&transaction, &task, repo)?;
        }
        record(
            &transaction,
            &task_id,
            "GitHub repository",
            old.as_ref().map_or("Local only", |b| &b.repo),
            repo.as_deref().unwrap_or("Local only"),
        )?;
        transaction.commit()?;
        Ok(GitHubTask { repo, ..GitHubTask::default() })
    }

    pub fn sync_github_http(
        &self,
        project_id: Option<String>,
        http: Box<dyn GitHubHttp>,
    ) -> Result<Vec<GitHubSyncResult>, CoreError> {
        self.sync_with(project_id.as_deref(), &mut gh::Gh::with_http(http))
    }
    pub fn link_github_repo_http(
        &self,
        project_id: String,
        repo: String,
        make_default: bool,
        http: Box<dyn GitHubHttp>,
    ) -> Result<GitHubRepo, CoreError> {
        self.link_repo_with(&project_id, &repo, make_default, &mut gh::Gh::with_http(http))
    }
    pub fn sync_github(&self, project_id: Option<String>) -> Result<Vec<GitHubSyncResult>, CoreError> {
        if let Some(id) = &project_id {
            db::project(&self.connection(), id)?;
        }
        self.sync_with(project_id.as_deref(), &mut gh::Gh::default())
    }
}

impl ProjectStore {
    fn link_repo_with(
        &self,
        project_id: &str,
        repo: &str,
        make_default: bool,
        remote: &mut impl Transport,
    ) -> Result<GitHubRepo, CoreError> {
        let _sync = self.github_lock()?;
        let repo = normalize_repo(repo)?;
        db::project(&self.connection(), project_id)?;
        let repo = normalize_repo(&remote.validate(&repo)?)?;
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let linked = state::link(&transaction, project_id, &repo, make_default)?;
        transaction.commit()?;
        Ok(linked)
    }

    fn sync_with(
        &self,
        project_id: Option<&str>,
        remote: &mut impl Transport,
    ) -> Result<Vec<GitHubSyncResult>, CoreError> {
        let repos = state::repos(&self.connection(), project_id)?;
        if repos.is_empty() {
            return Ok(Vec::new());
        }
        let _sync = self.github_lock()?;
        let repos = state::repos(&self.connection(), project_id)?;
        let mut results = Vec::new();
        for link in &repos {
            if db::project(&self.connection(), &link.project_id)?.archived {
                continue;
            }
            let mut result = GitHubSyncResult {
                project_id: link.project_id.clone(),
                repo: link.repo.clone(),
                ..GitHubSyncResult::default()
            };
            // Start the overlap before the pull so edits made while this run pages are seen again.
            let started = db::now_millis();
            if let Err(error) = self.sync_repo(link, remote, &mut result) {
                result.error = Some(error.to_string());
            }
            state::record_result(&self.connection(), link, started, result.error.as_deref())?;
            results.push(result);
        }
        Ok(results)
    }

    fn sync_repo(
        &self,
        link: &GitHubRepo,
        remote: &mut impl Transport,
        result: &mut GitHubSyncResult,
    ) -> Result<(), CoreError> {
        let since = link
            .last_sync_at
            .map(|at| {
                self.connection().query_row(
                    "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', ?1, 'unixepoch')",
                    [at / 1000 - 60],
                    |row| row.get::<_, String>(0),
                )
            })
            .transpose()?;
        let change = remote.changes(&link.repo, since.as_deref())?;
        let mut issues: BTreeMap<_, _> = change
            .issues
            .into_iter()
            .filter(|issue| !issue.is_pull_request && change.present.contains_key(&issue.number))
            .map(|issue| (issue.number, issue))
            .collect();
        let mut bound = state::bindings(&self.connection(), link)?;
        let ids: BTreeMap<_, _> = bound.iter().filter_map(|b| b.number.map(|n| (n, b.task_id.clone()))).collect();
        let mut first_error = None;
        let ignored = state::ignored_numbers(&self.connection(), link)?;
        for (&number, summary) in &change.present {
            let newer_than_delta = issues.get(&number).is_some_and(|issue| issue.updated_at < summary.updated_at);
            let missing_from_delta = !issues.contains_key(&number)
                && (!ids.contains_key(&number) || since.as_ref().is_none_or(|since| since < &summary.updated_at));
            if !ignored.contains(&number) && (newer_than_delta || missing_from_delta) {
                match remote.issue(&link.repo, number) {
                    Ok(issue) if !issue.is_pull_request => {
                        issues.insert(number, issue);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }

        for (&number, issue) in &issues {
            let outcome = if let Some(id) = ids.get(&number) {
                self.merge_issue(link, id, issue, remote, result)
            } else {
                // A fresh marked import can meet its source task later. Read the upstream
                // revisions before opening the import transaction, just as for an existing task.
                let known_marker = bound.iter().any(|binding| issue.marker.as_ref() == Some(&binding.task_id));
                let times =
                    if issue.marker.is_some() && !known_marker && !state::ignored(&self.connection(), link, issue)? {
                        remote.field_times(&link.repo, issue).unwrap_or_default()
                    } else {
                        Times::default()
                    };
                self.receive_new(link, issue, &mut bound, times, result).and_then(|recovered| {
                    if let Some(id) = recovered {
                        self.merge_issue(link, &id, issue, remote, result)?;
                    }
                    Ok(())
                })
            };
            if let Err(error) = outcome {
                first_error.get_or_insert(error);
            }
        }
        let pull_succeeded = first_error.is_none();
        // Refresh from SQLite after imports and recovery of any earlier issue creations.
        let bindings = state::bindings(&self.connection(), link)?;
        for binding in bindings {
            let outcome = if let Some(number) = binding.number {
                if !change.present.contains_key(&number) {
                    self.archive_missing(link, &binding, result)
                } else {
                    let comment_count = change.present[&number].comments;
                    let refresh_comments =
                        comment_count != binding.comments.len() as i64 || change.comment_updates.contains(&number);
                    // If the issue was absent from the delta, its snapshot supplies the remote
                    // fields. Independent comment changes still use the repository comment cursor.
                    let work = if !issues.contains_key(&number) {
                        self.push_unchanged(link, &binding, remote, result)
                    } else {
                        Ok(())
                    };
                    if work.is_ok() && refresh_comments {
                        self.refresh_comments(link, &binding, number, remote)
                    } else {
                        work
                    }
                }
            } else if !binding.attempted && pull_succeeded {
                self.push_new(link, &binding, remote, result)
            } else {
                // A missing marker is not a negative acknowledgement. An accepted POST can
                // still be in flight or absent from an eventually consistent issue inventory.
                if pull_succeeded {
                    first_error.get_or_insert_with(|| {
                        CoreError::invalid(
                            "Waiting for GitHub to confirm an earlier issue creation. No second request was sent.",
                        )
                    });
                }
                continue;
            };
            if let Err(error) = outcome {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn receive_new(
        &self,
        link: &GitHubRepo,
        issue: &Issue,
        bindings: &mut [state::Binding],
        times: Times,
        result: &mut GitHubSyncResult,
    ) -> Result<Option<String>, CoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if state::ignored(&transaction, link, issue)? {
            state::ignore_number(&transaction, link, issue.number)?;
            transaction.commit()?;
            return Ok(None);
        }
        if state::task_for_issue(&transaction, link, issue.number)?.is_some() {
            return Ok(None);
        }
        // A known pending task can be waiting for its creator's peer receipt.
        if let Some(marker) = &issue.marker
            && let Some(candidate) = bindings.iter().find(|b| b.task_id == *marker && b.number.is_none())
        {
            let expected_peer: bool = transaction.query_row(
                "SELECT peer_owner NOT IN ((SELECT device FROM peer_clock),?2) FROM task WHERE id=?1",
                params![marker, UNASSIGNED],
                |r| r.get(0),
            )?;
            if !candidate.attempted && expected_peer {
                return Ok(None);
            }
        }
        let recovered = if let Some(binding) = bindings
            .iter_mut()
            .find(|binding| binding.number.is_none() && issue.marker.as_ref() == Some(&binding.task_id))
        {
            // Preserve the POST as the base so edits after creation can merge in both directions.
            let fields = if let Some(fields) = &binding.snapshot {
                fields.fields.clone()
            } else {
                // Older attempts have no saved payload. Pull differences into History.
                let local = state::fields(&transaction, &db::task(&transaction, &binding.task_id)?)?;
                Fields { closed: false, ..local }
            };
            let base = Issue { fields, ..issue.clone() };
            binding.number = Some(issue.number);
            if state::save_issue(&transaction, link, &binding.task_id, &base)? {
                Some(binding.task_id.clone())
            } else {
                state::ignore_number(&transaction, link, issue.number)?;
                None
            }
        } else {
            let start: i64 = transaction.query_row("SELECT COALESCE(MAX(seq),0) FROM peer_cell", [], |r| r.get(0))?;
            let observed = state::timestamp(&transaction, &issue.updated_at)?;
            let lane = lane_for(&transaction, &link.project_id, issue.fields.closed)?;
            // The marker is the original UUID. Preserve it so a later peer batch
            // joins this row. An occupied UUID belongs to a different binding.
            let marker = issue.marker.as_ref().filter(|id| uuid::Uuid::parse_str(id).is_ok());
            let free_marker = match marker {
                Some(id)
                    if !transaction.query_row("SELECT EXISTS(SELECT 1 FROM task WHERE id=?1)", [id], |r| {
                        r.get::<_, bool>(0)
                    })? =>
                {
                    Some(id)
                }
                _ => None,
            };
            let task = TaskItem {
                id: free_marker.cloned().unwrap_or_else(|| {
                    remote_id(&link.project_id, "issue", &format!("{}#{}", link.repo, issue.number))
                }),
                project_id: link.project_id.clone(),
                lane_id: lane.id.clone(),
                number: db::take_task_number(&transaction, &link.project_id)?,
                title: issue.fields.title.clone(),
                notes: issue.fields.notes.clone(),
                kind: TaskKind::Task,
                status: TaskStatus::Todo,
                priority: Priority::NoPriority,
                due_date: None,
                sort_order: last_order(&transaction, &lane.id)?,
                created_at: observed,
                completed_at: None,
                label_ids: Vec::new(),
                cycle_id: None,
                module_id: state::module_id(&transaction, &link.project_id, issue.fields.milestone.as_ref())?,
                archived_at: None,
            }
            .with_status(lane.status);
            db::upsert_task(&transaction, &task)?;
            db::set_task_labels(
                &transaction,
                &task.id,
                &state::label_ids(&transaction, &link.project_id, &issue.fields.labels)?,
            )?;
            // The new-task trigger may have assigned the default repo first.
            transaction.execute("DELETE FROM github_task WHERE task_id = ?1", [&task.id])?;
            state::insert_pending(&transaction, &task, &link.repo)?;
            state::save_issue(&transaction, link, &task.id, issue)?;
            let event_id = remote_id(&task.id, "history", "GitHub: created");
            transaction.execute(
                "INSERT INTO task_change(event_id,task_id,at,field,new_value) VALUES(?1,?2,?3,'GitHub: created',?4)",
                params![event_id, task.id, observed, format!("{}#{}", link.repo, issue.number)],
            )?;
            // Independent imports of the same upstream revision are observations of
            // that revision. Reading the issue later must not outrank an offline edit.
            transaction.execute(
                "UPDATE task SET peer_owner=(SELECT writer FROM peer_cell WHERE
                tbl='project' AND k=json_array(?2) AND f='alive') WHERE id=?1",
                params![task.id, link.project_id],
            )?;
            let clocks = times.with_fallback(observed);
            if free_marker.is_some() {
                transaction.execute("UPDATE github_task SET title_at=?2,notes_at=?3,closed_at=?4,labels_at=?5,milestone_at=?6 WHERE task_id=?1",
                    params![task.id,clocks.title,clocks.notes,clocks.closed,clocks.labels,clocks.milestone])?;
            }
            crate::peer::pull::stamp(&transaction, start, |field| clocks.at(field, observed))?;
            if free_marker.is_some() {
                crate::peer::pull::observe_import(&transaction, &task.id)?;
                super::transfer::set_import_owner(&transaction, &task.id, UNASSIGNED)?;
                // GitHub cannot supply these board fields. Their placeholders
                // must yield to the originating task even after a later issue edit.
                transaction.execute(
                    "UPDATE peer_cell SET tick=1,writer=?2 WHERE tbl='task' AND k=json_array(?1)
                    AND f NOT IN ('title','notes','status','module_id')",
                    params![task.id, UNASSIGNED],
                )?;
            }
            transaction.execute(
                "UPDATE peer_clock SET tick=max(tick,coalesce((SELECT max(tick) FROM peer_cell WHERE seq>?1),0))",
                [start],
            )?;
            None
        };
        transaction.commit()?;
        result.pulled += 1;
        Ok(recovered)
    }

    fn merge_issue(
        &self,
        link: &GitHubRepo,
        id: &str,
        issue: &Issue,
        remote: &mut impl Transport,
        result: &mut GitHubSyncResult,
    ) -> Result<(), CoreError> {
        let updated = state::timestamp(&self.connection(), &issue.updated_at)?;
        let mut revisions = None;
        let outgoing = loop {
            let mut connection = self.connection();
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(binding) = state::binding(&transaction, id)? else { return Ok(()) };
            let Some(mut observed) = binding.snapshot else { return Ok(()) };
            let changed = observed.fields != issue.fields;
            let task = db::task(&transaction, id)?;
            let local = state::fields(&transaction, &task)?;
            if changed && revisions.is_none() {
                // Resolve only actual upstream changes, outside the write transaction.
                drop(transaction);
                drop(connection);
                revisions = Some(remote.field_times(&link.repo, issue).unwrap_or_default().with_fallback(updated));
                continue;
            }
            let clocks = revisions.unwrap_or_default();
            let merged = merge(&observed.fields, &local, &issue.fields, binding.times, clocks);
            if changed {
                observed.observe(&issue.fields);
            }
            let revision = IssueRevision { repo: &link.repo, number: issue.number, observed: &observed, clocks };
            if merged.fields != local {
                crate::peer::pull::apply(
                    &transaction,
                    id,
                    |field| clocks.at(field, updated),
                    || apply_fields(&transaction, &task, &local, &merged.fields, &revision),
                )?;
                result.pulled += 1;
            }
            for (field, loser, winner) in &merged.conflicts {
                revision.record(&transaction, id, field, loser, winner, true)?;
            }
            result.conflicts += merged.conflicts.len() as u32;
            // Save what we actually observed on GitHub. If a PATCH fails, the difference between
            // this base and the local fields remains dirty and can be retried.
            if changed || binding.missing || merged.fields != issue.fields {
                state::save_snapshot(&transaction, link, id, issue.number, &observed)?;
            }
            transaction.commit()?;
            break (task.archived_at.is_none() && merged.fields != issue.fields).then_some(merged.fields);
        };
        if let Some(fields) = outgoing {
            self.push_update(link, id, issue, &fields, remote, result)?;
        }
        Ok(())
    }

    fn push_unchanged(
        &self,
        link: &GitHubRepo,
        binding: &state::Binding,
        remote: &mut impl Transport,
        result: &mut GitHubSyncResult,
    ) -> Result<(), CoreError> {
        let Some(base) = &binding.snapshot else { return Ok(()) };
        let fields = {
            let connection = self.connection();
            match db::task(&connection, &binding.task_id) {
                Ok(task) if task.archived_at.is_none() => state::fields(&connection, &task)?,
                Ok(_) | Err(CoreError::NotFound { .. }) => return Ok(()),
                Err(error) => return Err(error),
            }
        };
        if fields != base.fields {
            let number = binding.number.expect("only bound issues can be updated");
            let issue = remote.issue(&link.repo, number)?;
            if issue.is_pull_request {
                return Err(CoreError::invalid(format!("{}#{number} is a pull request.", link.repo)));
            }
            self.merge_issue(link, &binding.task_id, &issue, remote, result)?;
        }
        Ok(())
    }

    fn push_update(
        &self,
        link: &GitHubRepo,
        id: &str,
        previous: &Issue,
        fields: &Fields,
        remote: &mut impl Transport,
        result: &mut GitHubSyncResult,
    ) -> Result<(), CoreError> {
        if !self.can_push(id, link)? {
            return Ok(());
        }
        let issue = remote.update(&link.repo, previous, fields)?;
        // A PATCH response may include a concurrent edit to a field we left out. Keep that
        // field's earlier base so the next incremental pull also considers the concurrent edit.
        let written = Fields {
            title: if previous.fields.title == fields.title { fields.title.clone() } else { issue.fields.title },
            notes: if previous.fields.notes == fields.notes { fields.notes.clone() } else { issue.fields.notes },
            closed: if previous.fields.closed == fields.closed { fields.closed } else { issue.fields.closed },
            labels: if previous.fields.labels == fields.labels { fields.labels.clone() } else { issue.fields.labels },
            milestone: if previous.fields.milestone == fields.milestone {
                fields.milestone.clone()
            } else {
                issue.fields.milestone
            },
        };
        if &written != fields {
            return Err(CoreError::invalid(format!(
                "GitHub did not apply all changes to {}#{}. Check Issues write access.",
                link.repo, issue.number
            )));
        }
        state::save_issue(&self.connection(), link, id, &Issue { fields: written, ..issue })?;
        result.pushed += 1;
        Ok(())
    }

    fn push_new(
        &self,
        link: &GitHubRepo,
        binding: &state::Binding,
        remote: &mut impl Transport,
        result: &mut GitHubSyncResult,
    ) -> Result<(), CoreError> {
        let fields = {
            let connection = self.connection();
            let task = match db::task(&connection, &binding.task_id) {
                Ok(task) if task.archived_at.is_none() => task,
                Ok(_) | Err(CoreError::NotFound { .. }) => return Ok(()),
                Err(error) => return Err(error),
            };
            let (owner, device): (String, String) =
                connection.query_row("SELECT peer_owner,device FROM task,peer_clock WHERE id=?1", [&task.id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            if owner == UNASSIGNED {
                return Err(CoreError::invalid(format!(
                    "Select {} for this task on one device to publish the imported issue.",
                    link.repo
                )));
            }
            if owner != device {
                return Ok(());
            }
            state::fields(&connection, &task)?
        };
        // Finish label/milestone creation before reserving the one allowed issue POST.
        remote.prepare_create(&link.repo, &fields)?;
        if !self.can_push(&binding.task_id, link)? {
            return Ok(());
        }
        {
            let mut connection = self.connection();
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let sent = Fields { closed: false, ..fields.clone() };
            // Retain the owner's reservation independently of import Replace and binding resets.
            let fresh = tx.execute(
                "INSERT INTO peer_post(task_id,repo,payload) VALUES(?1,?2,?3)
                ON CONFLICT(task_id,repo) DO NOTHING",
                params![binding.task_id, link.repo, serde_json::to_string(&sent).expect("fields serialize")],
            )? > 0;
            let reserved: Option<String> = tx.query_row(
                "SELECT payload FROM peer_post WHERE task_id=?1 AND repo=?2",
                params![binding.task_id, link.repo],
                |r| r.get(0),
            )?;
            let base = reserved
                .map(|json| serde_json::from_str(&json))
                .transpose()
                .map_err(|e| CoreError::invalid(e.to_string()))?
                .unwrap_or(sent);
            state::mark_attempted(&tx, link, &binding.task_id, &base)?;
            tx.commit()?;
            if !fresh {
                return Ok(());
            }
        }
        let issue = remote.create(&link.repo, &binding.task_id, &fields)?;
        {
            let mut connection = self.connection();
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !state::save_issue(&transaction, link, &binding.task_id, &issue)? {
                state::ignore_number(&transaction, link, issue.number)?;
            }
            transaction.commit()?;
        }
        result.pushed += 1;
        if fields.closed != issue.fields.closed {
            let closed = Fields { closed: fields.closed, ..issue.fields.clone() };
            self.push_update(link, &binding.task_id, &issue, &closed, remote, result)?;
        }
        Ok(())
    }

    fn can_push(&self, id: &str, link: &GitHubRepo) -> Result<bool, CoreError> {
        Ok(self.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM github_task g JOIN task t ON t.id=g.task_id
             JOIN project p ON p.id=g.project_id JOIN github_repo r ON r.project_id=g.project_id AND r.repo=g.repo
             WHERE g.task_id=?1 AND g.project_id=?2 AND g.repo=?3 AND t.archived_at IS NULL AND p.archived=0)",
            params![id, link.project_id, link.repo],
            |row| row.get(0),
        )?)
    }

    fn archive_missing(
        &self,
        link: &GitHubRepo,
        binding: &state::Binding,
        result: &mut GitHubSyncResult,
    ) -> Result<(), CoreError> {
        if binding.missing {
            return Ok(());
        }
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if transaction.execute("UPDATE github_task SET missing=1 WHERE task_id=?1", [&binding.task_id])? != 0 {
            transaction.execute(
                "UPDATE task SET archived_at=COALESCE(archived_at, ?2) WHERE id=?1",
                params![binding.task_id, db::now_millis()],
            )?;
            record(
                &transaction,
                &binding.task_id,
                "GitHub: archived",
                "",
                &format!("{}#{} was deleted or transferred on GitHub", link.repo, binding.number.unwrap_or_default()),
            )?;
            result.archived += 1;
        }
        transaction.commit()?;
        Ok(())
    }

    fn refresh_comments(
        &self,
        link: &GitHubRepo,
        binding: &state::Binding,
        number: i64,
        remote: &mut impl Transport,
    ) -> Result<(), CoreError> {
        let comments = remote.comments(&link.repo, number)?;
        if comments != binding.comments {
            state::save_comments(&self.connection(), link, &binding.task_id, number, &comments)?;
        }
        Ok(())
    }
}

fn normalize_repo(repo: &str) -> Result<String, CoreError> {
    let repo = repo.trim();
    let valid = repo.split_once('/').is_some_and(|(owner, name)| {
        !owner.is_empty()
            && !name.is_empty()
            && name != "."
            && name != ".."
            && owner.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    });
    if valid {
        Ok(repo.to_ascii_lowercase())
    } else {
        Err(CoreError::invalid("Enter a GitHub repository as owner/name."))
    }
}

fn remote_id(project: &str, kind: &str, key: &str) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        &serde_json::to_vec(&(project, kind, key)).expect("strings serialize"),
    )
    .to_string()
}

fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn sort_labels(labels: &mut Vec<Label>) {
    labels.sort_by_cached_key(|label| name_key(&label.name));
    labels.dedup_by(|a, b| a == b);
}

struct Merge {
    fields: Fields,
    conflicts: Vec<(&'static str, String, String)>,
}

fn merge(base: &Fields, local: &Fields, remote: &Fields, local_at: Times, remote_at: Times) -> Merge {
    let mut conflicts = Vec::new();
    macro_rules! field {
        ($field:ident, $name:literal, $display:expr) => {{
            let (before, left, right) = (&base.$field, &local.$field, &remote.$field);
            if left == right || right == before {
                left.clone()
            } else if left == before {
                right.clone()
            } else {
                // An exact timestamp tie goes to GitHub.
                let (winner, loser) = if local_at.$field > remote_at.$field { (left, right) } else { (right, left) };
                conflicts.push(($name, $display(loser), $display(winner)));
                winner.clone()
            }
        }};
    }
    let fields = Fields {
        title: field!(title, "title", |text: &String| text.clone()),
        notes: field!(notes, "notes", |text: &String| text.clone()),
        closed: field!(closed, "status", status_text),
        labels: field!(labels, "labels", label_text),
        milestone: field!(milestone, "module", milestone_text),
    };
    Merge { fields, conflicts }
}

fn status_text(closed: &bool) -> String {
    if *closed { "Closed" } else { "Open" }.into()
}

fn label_text(labels: &[Label]) -> String {
    labels.iter().map(|label| label.name.as_str()).collect::<Vec<_>>().join(", ")
}

fn milestone_text(milestone: &Option<Milestone>) -> String {
    milestone.as_ref().map(|m| m.title.clone()).unwrap_or_default()
}

fn record(connection: &Connection, task_id: &str, field: &str, old: &str, new: &str) -> Result<(), CoreError> {
    db::record_change(
        connection,
        &TaskChange {
            task_id: task_id.into(),
            at: db::now_millis(),
            field: field.into(),
            old_value: old.into(),
            new_value: new.into(),
        },
    )
}

fn lane_for(connection: &Connection, project: &str, closed: bool) -> Result<Lane, CoreError> {
    let status = if closed { TaskStatus::Done } else { TaskStatus::Todo };
    if let Some(lane) = db::first_lane_with_status(connection, project, status)? {
        return Ok(lane);
    }
    let name = db::DEFAULT_LANES.iter().find(|(_, kind)| *kind == status).map(|(name, _)| *name).unwrap_or_default();
    let lanes = db::lanes(connection, project)?;
    let lane = Lane {
        id: remote_id(project, "lane", name),
        project_id: project.into(),
        name: name.into(),
        status,
        sort_order: 0,
    };
    let index = if closed {
        lanes.len()
    } else {
        lanes.iter().position(|lane| lane.status == TaskStatus::Done).unwrap_or(lanes.len())
    };
    let mut order: Vec<_> = lanes.into_iter().map(|lane| lane.id).collect();
    order.insert(index, lane.id.clone());
    db::upsert_lane(connection, &lane)?;
    db::set_lane_order(connection, &order)?;
    db::lane(connection, &lane.id)
}

fn last_order(connection: &Connection, lane: &str) -> Result<i64, CoreError> {
    Ok(connection
        .query_row("SELECT COALESCE(MAX(sort_order), 0)+1 FROM task WHERE lane_id=?1", [lane], |row| row.get(0))?)
}

struct IssueRevision<'a> {
    observed: &'a Snapshot,
    repo: &'a str,
    number: i64,
    clocks: Times,
}

impl IssueRevision<'_> {
    fn record(
        &self,
        c: &Connection,
        task: &str,
        field: &str,
        old: &str,
        new: &str,
        conflict: bool,
    ) -> Result<(), CoreError> {
        let at = self.clocks.at(field, 0);
        // A field revision advances only when its upstream value changes. The
        // predecessor distinguishes A→B→A→B and survives peer sync and export.
        let key = serde_json::to_string(&(
            self.repo,
            self.number,
            field,
            &self.observed.field_revisions[field],
            conflict.then_some((old, new)),
        ))
        .expect("history key serializes");
        // Local edits later in the same millisecond sort above imported events.
        let event = format!("0000000000000000-{}", remote_id(task, "github-field", &key));
        let suffix = if conflict { " conflict" } else { "" };
        c.execute(
            "INSERT INTO task_change(event_id,task_id,at,field,old_value,new_value)
            VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(event_id) DO NOTHING",
            params![event, task, at.min(db::now_millis()), format!("GitHub: {field}{suffix}"), old, new],
        )?;
        Ok(())
    }
}

fn apply_fields(
    connection: &Connection,
    task: &TaskItem,
    before: &Fields,
    after: &Fields,
    revision: &IssueRevision,
) -> Result<(), CoreError> {
    let record = |field: &str, old: &str, new: &str| revision.record(connection, &task.id, field, old, new, false);
    let mut edited = task.clone();
    if before.title != after.title {
        edited.title = after.title.clone();
        record("title", &before.title, &after.title)?;
    }
    if before.notes != after.notes {
        edited.notes = after.notes.clone();
        record("notes", &before.notes, &after.notes)?;
    }
    if before.closed != after.closed {
        let lane = lane_for(connection, &task.project_id, after.closed)?;
        edited.lane_id = lane.id.clone();
        edited.sort_order = last_order(connection, &lane.id)?;
        edited = edited.with_status(lane.status);
        record("status", &db::lane(connection, &task.lane_id)?.name, &lane.name)?;
    }
    if before.milestone != after.milestone {
        edited.module_id = state::module_id(connection, &task.project_id, after.milestone.as_ref())?;
        record("module", &milestone_text(&before.milestone), &milestone_text(&after.milestone))?;
    }
    if before.labels != after.labels {
        db::set_task_labels(connection, &task.id, &state::label_ids(connection, &task.project_id, &after.labels)?)?;
        record("labels", &label_text(&before.labels), &label_text(&after.labels))?;
    }
    db::upsert_task(connection, &edited)?;
    // Local-edit triggers use the device clock. Replace it for exactly the fields pulled.
    let times = revision.clocks;
    connection.execute(
        "UPDATE github_task SET
         title_at=CASE WHEN ?2 THEN ?7 ELSE title_at END,notes_at=CASE WHEN ?3 THEN ?8 ELSE notes_at END,
         closed_at=CASE WHEN ?4 THEN ?9 ELSE closed_at END,labels_at=CASE WHEN ?5 THEN ?10 ELSE labels_at END,
         milestone_at=CASE WHEN ?6 THEN ?11 ELSE milestone_at END WHERE task_id=?1",
        params![
            task.id,
            before.title != after.title,
            before.notes != after.notes,
            before.closed != after.closed,
            before.labels != after.labels,
            before.milestone != after.milestone,
            times.title,
            times.notes,
            times.closed,
            times.labels,
            times.milestone
        ],
    )?;
    Ok(())
}
