use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::*;

#[derive(Default)]
pub(super) struct Gh {
    path: Option<PathBuf>,
    http: Option<Box<dyn GitHubHttp>>,
    catalog: BTreeMap<String, Catalog>,
}

#[derive(Default)]
struct Catalog {
    labels: Option<BTreeMap<String, String>>,
    milestones: Option<BTreeMap<String, i64>>,
}

#[derive(Deserialize)]
struct Repo {
    full_name: String,
    has_issues: bool,
}

#[derive(Deserialize)]
struct GitHubLabel {
    name: String,
    color: String,
}

#[derive(Deserialize)]
struct GitHubMilestone {
    number: i64,
    title: String,
    description: Option<String>,
}

#[derive(Deserialize)]
struct GitHubIssue {
    number: i64,
    title: String,
    body: Option<String>,
    state: String,
    labels: Vec<GitHubLabel>,
    milestone: Option<GitHubMilestone>,
    pull_request: Option<Value>,
    updated_at: String,
    repository_url: String,
}

#[derive(Deserialize)]
struct User {
    login: String,
}

#[derive(Deserialize)]
struct Comment {
    id: i64,
    body: Option<String>,
    user: Option<User>,
    created_at: String,
    html_url: String,
}

#[derive(Deserialize)]
struct CommentUpdate {
    issue_url: String,
}

const MARKER: &str = "<!-- openboard-task: ";

impl GitHubIssue {
    fn into_issue(self, repo: &str) -> Result<Issue, CoreError> {
        if !self
            .repository_url
            .strip_prefix("https://api.github.com/repos/")
            .is_some_and(|slug| slug.eq_ignore_ascii_case(repo))
        {
            return Err(CoreError::invalid(format!(
                "Issue #{0} is no longer in {repo}. Run sync again to reconcile it.",
                self.number
            )));
        }
        let body = self.body.unwrap_or_default();
        let (notes, marker) = split_marker(&body);
        let mut labels: Vec<_> =
            self.labels.into_iter().map(|label| Label { name: label.name, color: label.color }).collect();
        sort_labels(&mut labels);
        Ok(Issue {
            number: self.number,
            updated_at: self.updated_at,
            fields: Fields {
                title: self.title,
                notes: notes.into(),
                closed: self.state == "closed",
                labels,
                milestone: self
                    .milestone
                    .map(|m| Milestone { title: m.title, description: m.description.unwrap_or_default() }),
            },
            marker: marker.map(str::to_owned),
            is_pull_request: self.pull_request.is_some(),
        })
    }
}

fn split_marker(body: &str) -> (&str, Option<&str>) {
    if let Some((notes, suffix)) = body.rsplit_once(&format!("\n\n{MARKER}"))
        && let Some(id) = suffix.strip_suffix(" -->")
        && uuid::Uuid::parse_str(id).is_ok()
    {
        return (notes, Some(id));
    }
    (body, None)
}

fn issue_body(notes: &str, marker: Option<&str>) -> String {
    if let Some(id) = marker { format!("{notes}\n\n{MARKER}{id} -->") } else { notes.into() }
}

impl Gh {
    pub(super) fn with_http(http: Box<dyn GitHubHttp>) -> Self {
        Self { http: Some(http), ..Self::default() }
    }

    fn call<T: DeserializeOwned>(
        &mut self,
        method: &str,
        endpoint: &str,
        data: Option<&Value>,
        paginated: bool,
    ) -> Result<T, CoreError> {
        if let Some(http) = &self.http {
            let reply = http.request(method.into(), endpoint.into(), data.map(Value::to_string), paginated);
            if !(200..300).contains(&reply.status) {
                return Err(CoreError::invalid(format!("GitHub HTTP request failed (status {}).", reply.status)));
            }
            return serde_json::from_str(&reply.body)
                .map_err(|e| CoreError::invalid(format!("Unexpected GitHub response: {e}")));
        }
        let path = self.path.get_or_insert_with(resolve_gh);
        let mut command = Command::new(path);
        command
            .args(["api", "--hostname", "github.com", "--method", method, endpoint])
            .args(["-H", "X-GitHub-Api-Version: 2022-11-28"])
            .env("GH_PROMPT_DISABLED", "1")
            .env_remove("GH_DEBUG")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if paginated {
            command.args(["--paginate", "--slurp"]);
        }
        let body = if endpoint == "graphql" {
            if let Some(data) = data {
                command.args(["-f", &format!("query={}", data["query"].as_str().unwrap_or_default())]);
                if let Some(variables) = data["variables"].as_object() {
                    for (key, value) in variables {
                        if let Some(text) = value.as_str() {
                            command.args(["-f", &format!("{key}={text}")]);
                        } else {
                            command.args(["-F", &format!("{key}={value}")]);
                        }
                    }
                }
            }
            None
        } else {
            data
        };
        if body.is_some() {
            command.args(["--input", "-"]).stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CoreError::invalid("GitHub CLI (gh) was not found. Install gh and run `gh auth login`.")
            } else {
                CoreError::invalid(format!("Could not start GitHub CLI: {error}"))
            }
        })?;
        let write_result = if let Some(data) = body {
            child.stdin.take().expect("piped stdin").write_all(data.to_string().as_bytes())
        } else {
            Ok(())
        };
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.lines().find(|line| !line.trim().is_empty()).unwrap_or("gh api failed");
            return Err(CoreError::invalid(format!(
                "GitHub sync could not complete: {}",
                message.chars().take(400).collect::<String>()
            )));
        }
        write_result?;
        serde_json::from_slice(&output.stdout)
            .map_err(|error| CoreError::invalid(format!("GitHub returned an unexpected response: {error}")))
    }

    fn pages<T: DeserializeOwned>(&mut self, endpoint: &str) -> Result<Vec<T>, CoreError> {
        Ok(self.call::<Vec<Vec<T>>>("GET", endpoint, None, true)?.into_iter().flatten().collect())
    }

    fn graphql<T: DeserializeOwned>(&mut self, data: &Value, paginate: bool) -> Result<T, CoreError> {
        self.call("POST", "graphql", Some(data), paginate)
    }

    fn labels(&mut self, repo: &str, labels: &[Label]) -> Result<Vec<String>, CoreError> {
        if labels.is_empty() {
            return Ok(Vec::new());
        }
        let mut catalog = self.catalog.remove(repo).unwrap_or_default();
        let endpoint = format!("repos/{repo}/labels");
        if catalog.labels.is_none() {
            let labels = self.pages::<GitHubLabel>(&format!("{endpoint}?per_page=100"))?;
            catalog.labels = Some(labels.into_iter().map(|label| (name_key(&label.name), label.name)).collect());
        }
        let names = catalog.labels.as_mut().expect("label catalog loaded");
        let result = labels
            .iter()
            .map(|label| {
                let key = name_key(&label.name);
                if let Some(name) = names.get(&key) {
                    return Ok(name.clone());
                }
                let made: GitHubLabel =
                    self.call("POST", &endpoint, Some(&json!({"name": label.name, "color": label.color})), false)?;
                names.insert(key, made.name.clone());
                Ok(made.name)
            })
            .collect();
        self.catalog.insert(repo.into(), catalog);
        result
    }

    fn milestone(&mut self, repo: &str, milestone: Option<&Milestone>) -> Result<Option<i64>, CoreError> {
        let Some(milestone) = milestone else { return Ok(None) };
        let mut catalog = self.catalog.remove(repo).unwrap_or_default();
        let endpoint = format!("repos/{repo}/milestones");
        if catalog.milestones.is_none() {
            let milestones = self.pages::<GitHubMilestone>(&format!("{endpoint}?state=all&per_page=100"))?;
            catalog.milestones = Some(milestones.into_iter().map(|m| (name_key(&m.title), m.number)).collect());
        }
        let milestones = catalog.milestones.as_mut().expect("milestone catalog loaded");
        let key = name_key(&milestone.title);
        let number = if let Some(number) = milestones.get(&key) {
            *number
        } else {
            let made: GitHubMilestone = self.call(
                "POST",
                &endpoint,
                Some(&json!({"title": milestone.title, "description": milestone.description})),
                false,
            )?;
            milestones.insert(key, made.number);
            made.number
        };
        self.catalog.insert(repo.into(), catalog);
        Ok(Some(number))
    }
}

fn resolve_gh() -> PathBuf {
    let executable = if cfg!(windows) { "gh.exe" } else { "gh" };
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(executable))
        .chain([PathBuf::from("/opt/homebrew/bin/gh"), PathBuf::from("/usr/local/bin/gh")])
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(executable))
}

fn timestamp_ms(text: &str) -> Result<i64, CoreError> {
    // As with the local clock, retain fractional seconds when the server includes them.
    state::timestamp(&Connection::open_in_memory()?, text)
}

impl Transport for Gh {
    fn validate(&mut self, repo: &str) -> Result<String, CoreError> {
        let result: Repo = self.call("GET", &format!("repos/{repo}"), None, false)?;
        if !result.has_issues {
            return Err(CoreError::invalid(format!("{} has GitHub Issues disabled.", result.full_name)));
        }
        Ok(result.full_name)
    }

    fn changes(&mut self, repo: &str, since: Option<&str>) -> Result<Changes, CoreError> {
        let since_query = since.map_or_else(String::new, |time| format!("&since={time}"));
        let endpoint = format!("repos/{repo}/issues?state=all&sort=updated&direction=asc&per_page=100{since_query}");
        let issues: Vec<_> = self
            .pages::<GitHubIssue>(&endpoint)?
            .into_iter()
            .map(|issue| issue.into_issue(repo))
            .collect::<Result<_, _>>()?;
        // GitHub omits deleted and transferred issues from its incremental feed. The separate
        // inventory only fetches issue numbers and comment counts, and excludes pull requests.
        let present = {
            let (owner, name) = repo.split_once('/').expect("validated repository name");
            let pages: Vec<InventoryPage> = self.graphql(&json!({
                "query": "query($owner:String!,$name:String!,$endCursor:String){ repository(owner:$owner,name:$name){ issues(first:100,after:$endCursor){ nodes{ number updatedAt comments{totalCount} } pageInfo{hasNextPage endCursor} } } }",
                "variables": {"owner": owner, "name": name}
            }), true)?;
            let mut inventory = BTreeMap::new();
            for page in pages {
                let repository = page
                    .data
                    .repository
                    .ok_or_else(|| CoreError::invalid(format!("GitHub could no longer read {repo}.")))?;
                inventory.extend(repository.issues.nodes.into_iter().map(|node| {
                    (node.number, IssueSummary { updated_at: node.updated_at, comments: node.comments.total_count })
                }));
            }
            inventory
        };
        let comment_updates = if since.is_some() {
            let endpoint = format!("repos/{repo}/issues/comments?sort=updated&direction=asc&per_page=100{since_query}");
            let prefix = format!("https://api.github.com/repos/{repo}/issues/");
            self.pages::<CommentUpdate>(&endpoint)?
                .into_iter()
                .filter_map(|comment| comment.issue_url.to_ascii_lowercase().strip_prefix(&prefix)?.parse::<i64>().ok())
                .collect()
        } else {
            BTreeSet::new()
        };
        Ok(Changes { issues, present, comment_updates })
    }

    fn issue(&mut self, repo: &str, number: i64) -> Result<Issue, CoreError> {
        self.call::<GitHubIssue>("GET", &format!("repos/{repo}/issues/{number}"), None, false)?.into_issue(repo)
    }

    fn comments(&mut self, repo: &str, number: i64) -> Result<Vec<GitHubComment>, CoreError> {
        Ok(self
            .pages::<Comment>(&format!("repos/{repo}/issues/{number}/comments?per_page=100"))?
            .into_iter()
            .map(|comment| GitHubComment {
                id: comment.id,
                author: comment.user.map_or_else(|| "Deleted account".into(), |user| user.login),
                body: comment.body.unwrap_or_default(),
                created_at: comment.created_at,
                url: comment.html_url,
            })
            .collect())
    }

    fn field_times(&mut self, repo: &str, issue: &Issue) -> Result<Times, CoreError> {
        let (owner, name) = repo.split_once('/').expect("validated repository name");
        let response: ClockResponse = self.graphql(&json!({
            "query": "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){issue(number:$number){
                createdAt
                lastEditedAt
                title: timelineItems(last:1,itemTypes:[RENAMED_TITLE_EVENT]){nodes{... on RenamedTitleEvent{createdAt}}}
                closed: timelineItems(last:1,itemTypes:[CLOSED_EVENT,REOPENED_EVENT]){nodes{... on ClosedEvent{createdAt} ... on ReopenedEvent{createdAt}}}
                labels: timelineItems(last:1,itemTypes:[LABELED_EVENT,UNLABELED_EVENT]){nodes{... on LabeledEvent{createdAt} ... on UnlabeledEvent{createdAt}}}
                milestone: timelineItems(last:1,itemTypes:[MILESTONED_EVENT,DEMILESTONED_EVENT]){nodes{... on MilestonedEvent{createdAt} ... on DemilestonedEvent{createdAt}}}
            }}}",
            "variables": {"owner": owner, "name": name, "number": issue.number}
        }), false)?;
        let issue =
            response.data.repository.and_then(|repo| repo.issue).ok_or_else(|| {
                CoreError::invalid("The issue moved while its changes were being read. Run sync again.")
            })?;
        let ClockIssue { created_at, last_edited_at, title, closed, labels, milestone } = issue;
        let event_time =
            |timeline: Timeline| timestamp_ms(timeline.nodes.first().map_or(&created_at, |node| &node.created_at));
        Ok(Times {
            title: event_time(title)?,
            notes: timestamp_ms(last_edited_at.as_deref().unwrap_or(&created_at))?,
            closed: event_time(closed)?,
            labels: event_time(labels)?,
            milestone: event_time(milestone)?,
        })
    }

    fn prepare_create(&mut self, repo: &str, fields: &Fields) -> Result<(), CoreError> {
        self.labels(repo, &fields.labels)?;
        self.milestone(repo, fields.milestone.as_ref())?;
        Ok(())
    }

    fn create(&mut self, repo: &str, marker: &str, fields: &Fields) -> Result<Issue, CoreError> {
        let payload = json!({"title": fields.title, "body": issue_body(&fields.notes, Some(marker)),
            "labels": self.labels(repo, &fields.labels)?, "milestone": self.milestone(repo, fields.milestone.as_ref())?});
        self.call::<GitHubIssue>("POST", &format!("repos/{repo}/issues"), Some(&payload), false)?.into_issue(repo)
    }

    fn update(&mut self, repo: &str, issue: &Issue, fields: &Fields) -> Result<Issue, CoreError> {
        let endpoint = format!("repos/{repo}/issues/{}", issue.number);
        // Confirm the issue still belongs to this repo and compare against the version being
        // merged. A move or edit mid-sync is reconciled on the next pull.
        let current = self.issue(repo, issue.number)?;
        if current.is_pull_request || current.fields != issue.fields {
            return Err(CoreError::invalid(format!(
                "{repo}#{} changed during sync. Run sync again to merge it.",
                issue.number
            )));
        }
        let mut patch = serde_json::Map::new();
        if current.fields.title != fields.title {
            patch.insert("title".into(), json!(fields.title));
        }
        if current.fields.notes != fields.notes {
            patch.insert("body".into(), json!(issue_body(&fields.notes, current.marker.as_deref())));
        }
        if current.fields.closed != fields.closed {
            patch.insert("state".into(), json!(if fields.closed { "closed" } else { "open" }));
        }
        if current.fields.labels != fields.labels {
            patch.insert("labels".into(), json!(self.labels(repo, &fields.labels)?));
        }
        if current.fields.milestone != fields.milestone {
            patch.insert("milestone".into(), json!(self.milestone(repo, fields.milestone.as_ref())?));
        }
        if patch.is_empty() {
            return Ok(current);
        }
        self.call::<GitHubIssue>("PATCH", &endpoint, Some(&Value::Object(patch)), false)?.into_issue(repo)
    }
}

#[derive(Deserialize)]
struct InventoryPage {
    data: InventoryData,
}
#[derive(Deserialize)]
struct InventoryData {
    repository: Option<InventoryRepo>,
}
#[derive(Deserialize)]
struct InventoryRepo {
    issues: IssueNodes,
}
#[derive(Deserialize)]
struct IssueNodes {
    nodes: Vec<IssueNode>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    number: i64,
    updated_at: String,
    comments: Count,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: i64,
}

#[derive(Deserialize)]
struct ClockResponse {
    data: ClockData,
}
#[derive(Deserialize)]
struct ClockData {
    repository: Option<ClockRepo>,
}
#[derive(Deserialize)]
struct ClockRepo {
    issue: Option<ClockIssue>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClockIssue {
    created_at: String,
    last_edited_at: Option<String>,
    title: Timeline,
    closed: Timeline,
    labels: Timeline,
    milestone: Timeline,
}
#[derive(Deserialize)]
struct Timeline {
    nodes: Vec<ClockEvent>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClockEvent {
    created_at: String,
}
