use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::de::DeserializeOwned;

use super::*;
use crate::model::{Module, TaskLabel};

pub(crate) fn migrate(connection: &Connection) -> Result<(), CoreError> {
    connection.execute_batch(r"
        CREATE TABLE github_repo (
            project_id   TEXT NOT NULL REFERENCES project(id) ON DELETE CASCADE,
            repo         TEXT NOT NULL,
            is_default   INTEGER NOT NULL DEFAULT 0,
            last_sync_at INTEGER,
            last_error   TEXT,
            PRIMARY KEY (project_id, repo)
        );
        CREATE UNIQUE INDEX github_default_repo ON github_repo(project_id) WHERE is_default;
        CREATE TABLE github_task (
            task_id      TEXT PRIMARY KEY REFERENCES task(id) ON DELETE CASCADE,
            project_id   TEXT NOT NULL REFERENCES project(id) ON DELETE CASCADE,
            repo         TEXT NOT NULL,
            number       INTEGER,
            snapshot     TEXT,
            attempted    INTEGER NOT NULL DEFAULT 0,
            missing      INTEGER NOT NULL DEFAULT 0,
            comments     TEXT NOT NULL DEFAULT '[]',
            title_at     INTEGER NOT NULL DEFAULT 0,
            notes_at     INTEGER NOT NULL DEFAULT 0,
            closed_at    INTEGER NOT NULL DEFAULT 0,
            labels_at    INTEGER NOT NULL DEFAULT 0,
            milestone_at INTEGER NOT NULL DEFAULT 0,
            UNIQUE (project_id, repo, number)
        );
        CREATE TABLE github_ignored (
            project_id TEXT NOT NULL REFERENCES project(id) ON DELETE CASCADE,
            repo TEXT NOT NULL,
            issue TEXT NOT NULL,
            PRIMARY KEY (project_id, repo, issue)
        );
        CREATE TRIGGER github_assign_new_task AFTER INSERT ON task BEGIN
            INSERT INTO github_task(task_id, project_id, repo)
                SELECT NEW.id, NEW.project_id, repo FROM github_repo WHERE project_id=NEW.project_id AND is_default;
        END;
        CREATE TRIGGER github_forget_task AFTER DELETE ON github_task BEGIN
            INSERT OR IGNORE INTO github_ignored(project_id, repo, issue)
                SELECT OLD.project_id, OLD.repo,
                    CASE WHEN OLD.number IS NOT NULL THEN 'issue:' || OLD.number ELSE 'task:' || OLD.task_id END
                WHERE (OLD.number IS NOT NULL OR OLD.attempted)
                  AND EXISTS (SELECT 1 FROM project WHERE id=OLD.project_id);
        END;
        CREATE TRIGGER github_track_task_fields AFTER UPDATE OF title, notes, status, module_id ON task
        WHEN NEW.title IS NOT OLD.title OR NEW.notes IS NOT OLD.notes OR NEW.module_id IS NOT OLD.module_id
          OR (NEW.status='done') IS NOT (OLD.status='done') BEGIN
            UPDATE github_task SET
                title_at = CASE WHEN NEW.title IS NOT OLD.title THEN CAST(unixepoch('subsec')*1000 AS INTEGER) ELSE title_at END,
                notes_at = CASE WHEN NEW.notes IS NOT OLD.notes THEN CAST(unixepoch('subsec')*1000 AS INTEGER) ELSE notes_at END,
                closed_at = CASE WHEN (NEW.status='done') IS NOT (OLD.status='done') THEN CAST(unixepoch('subsec')*1000 AS INTEGER) ELSE closed_at END,
                milestone_at = CASE WHEN NEW.module_id IS NOT OLD.module_id THEN CAST(unixepoch('subsec')*1000 AS INTEGER) ELSE milestone_at END
            WHERE task_id=NEW.id;
        END;
        CREATE TRIGGER github_track_label_assignment AFTER INSERT ON task_label BEGIN
            UPDATE github_task SET labels_at=CAST(unixepoch('subsec')*1000 AS INTEGER) WHERE task_id=NEW.task_id;
        END;
        CREATE TRIGGER github_track_label_removal AFTER DELETE ON task_label BEGIN
            UPDATE github_task SET labels_at=CAST(unixepoch('subsec')*1000 AS INTEGER) WHERE task_id=OLD.task_id;
        END;
        CREATE TRIGGER github_track_label_name AFTER UPDATE OF name ON label WHEN OLD.name IS NOT NEW.name BEGIN
            UPDATE github_task SET labels_at=CAST(unixepoch('subsec')*1000 AS INTEGER)
            WHERE task_id IN (SELECT task_id FROM task_label WHERE label_id=NEW.id);
        END;
        CREATE TRIGGER github_track_module_name AFTER UPDATE OF name ON module WHEN OLD.name IS NOT NEW.name BEGIN
            UPDATE github_task SET milestone_at=CAST(unixepoch('subsec')*1000 AS INTEGER)
            WHERE task_id IN (SELECT id FROM task WHERE module_id=NEW.id);
        END;
    ")?;
    Ok(())
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String, CoreError> {
    serde_json::to_string(value).map_err(|error| CoreError::Storage { message: error.to_string() })
}

fn decode<T: DeserializeOwned>(column: usize, json: String) -> rusqlite::Result<T> {
    serde_json::from_str(&json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn read_repo(row: &Row<'_>) -> rusqlite::Result<GitHubRepo> {
    Ok(GitHubRepo {
        project_id: row.get(0)?,
        repo: row.get(1)?,
        is_default: row.get(2)?,
        last_sync_at: row.get(3)?,
        last_error: row.get(4)?,
    })
}

pub(super) fn repos(connection: &Connection, project: Option<&str>) -> Result<Vec<GitHubRepo>, CoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT r.project_id, r.repo, r.is_default, r.last_sync_at, r.last_error
         FROM github_repo r JOIN project p ON p.id=r.project_id
         WHERE (?1 IS NULL AND p.archived=0) OR r.project_id=?1
         ORDER BY p.sort_order, r.is_default DESC, r.repo",
    )?;
    Ok(statement.query_map([project], read_repo)?.collect::<Result<_, _>>()?)
}

pub(super) fn require_repo(connection: &Connection, project: &str, repo: &str) -> Result<(), CoreError> {
    if linked_repo(connection, project, repo)?.is_none() {
        return Err(CoreError::invalid(format!("{repo} is not linked to this project.")));
    }
    Ok(())
}

fn linked_repo(connection: &Connection, project: &str, repo: &str) -> Result<Option<GitHubRepo>, CoreError> {
    Ok(connection.query_row(
        "SELECT project_id, repo, is_default, last_sync_at, last_error FROM github_repo WHERE project_id=?1 AND repo=?2",
        params![project, repo], read_repo,
    ).optional()?)
}

pub(super) fn link(
    connection: &Connection,
    project: &str,
    repo: &str,
    make_default: bool,
) -> Result<GitHubRepo, CoreError> {
    connection
        .execute("INSERT OR IGNORE INTO github_repo(project_id, repo) VALUES (?1, ?2)", params![project, repo])?;
    let default_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_repo WHERE project_id=?1 AND is_default)",
        [project],
        |row| row.get(0),
    )?;
    if make_default || !default_exists {
        set_default(connection, project, repo)?;
    }
    linked_repo(connection, project, repo)?.ok_or_else(|| CoreError::not_found(repo))
}

pub(super) fn set_default(connection: &Connection, project: &str, repo: &str) -> Result<(), CoreError> {
    require_repo(connection, project, repo)?;
    connection.execute("UPDATE github_repo SET is_default=0 WHERE project_id=?1 AND is_default", [project])?;
    connection
        .execute("UPDATE github_repo SET is_default=1 WHERE project_id=?1 AND repo=?2", params![project, repo])?;
    Ok(())
}

pub(super) fn unlink(connection: &Connection, project: &str, repo: &str) -> Result<(), CoreError> {
    let linked = linked_repo(connection, project, repo)?
        .ok_or_else(|| CoreError::invalid(format!("{repo} is not linked to this project.")))?;
    connection.execute("DELETE FROM github_repo WHERE project_id=?1 AND repo=?2", params![project, repo])?;
    if linked.is_default {
        connection.execute("UPDATE github_repo SET is_default=1 WHERE project_id=?1 AND repo=(SELECT MIN(repo) FROM github_repo WHERE project_id=?1)", [project])?;
    }
    Ok(())
}

pub(super) fn record_result(
    connection: &Connection,
    link: &GitHubRepo,
    started: i64,
    error: Option<&str>,
) -> Result<(), CoreError> {
    connection.execute(
        "UPDATE github_repo SET last_sync_at=CASE WHEN ?4 IS NULL THEN ?3 ELSE last_sync_at END, last_error=?4
         WHERE project_id=?1 AND repo=?2",
        params![link.project_id, link.repo, started, error],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Binding {
    pub task_id: String,
    pub project_id: String,
    pub repo: String,
    pub number: Option<i64>,
    /// The last synced fields, or the fields sent in an unconfirmed POST.
    pub snapshot: Option<Snapshot>,
    pub attempted: bool,
    pub missing: bool,
    pub comments: Vec<GitHubComment>,
    pub times: Times,
}

impl Binding {
    pub(super) fn details(self) -> GitHubTask {
        GitHubTask { repo: Some(self.repo), number: self.number, missing: self.missing, comments: self.comments }
    }
}

const BINDING_COLS: &str = "task_id, project_id, repo, number, snapshot, attempted, missing, comments, title_at, notes_at, closed_at, labels_at, milestone_at";

fn read_binding(row: &Row<'_>) -> rusqlite::Result<Binding> {
    Ok(Binding {
        task_id: row.get(0)?,
        project_id: row.get(1)?,
        repo: row.get(2)?,
        number: row.get(3)?,
        snapshot: row.get::<_, Option<String>>(4)?.map(|value| decode(4, value)).transpose()?,
        attempted: row.get(5)?,
        missing: row.get(6)?,
        comments: decode(7, row.get(7)?)?,
        times: Times {
            title: row.get(8)?,
            notes: row.get(9)?,
            closed: row.get(10)?,
            labels: row.get(11)?,
            milestone: row.get(12)?,
        },
    })
}

pub(super) fn bindings(connection: &Connection, link: &GitHubRepo) -> Result<Vec<Binding>, CoreError> {
    let sql = format!("SELECT {BINDING_COLS} FROM github_task WHERE project_id=?1 AND repo=?2 ORDER BY task_id");
    Ok(connection
        .prepare_cached(&sql)?
        .query_map(params![link.project_id, link.repo], read_binding)?
        .collect::<Result<_, _>>()?)
}

pub(super) fn binding(connection: &Connection, id: &str) -> Result<Option<Binding>, CoreError> {
    let sql = format!("SELECT {BINDING_COLS} FROM github_task WHERE task_id=?1");
    Ok(connection.query_row(&sql, [id], read_binding).optional()?)
}

pub(super) fn task_for_issue(
    connection: &Connection,
    link: &GitHubRepo,
    number: i64,
) -> Result<Option<String>, CoreError> {
    Ok(connection
        .query_row(
            "SELECT task_id FROM github_task WHERE project_id=?1 AND repo=?2 AND number=?3",
            params![link.project_id, link.repo, number],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn ignored_numbers(connection: &Connection, link: &GitHubRepo) -> Result<BTreeSet<i64>, CoreError> {
    Ok(connection.prepare_cached("SELECT CAST(substr(issue, 7) AS INTEGER) FROM github_ignored WHERE project_id=?1 AND repo=?2 AND issue LIKE 'issue:%'")?
        .query_map(params![link.project_id, link.repo], |row| row.get(0))?.collect::<Result<_, _>>()?)
}

pub(super) fn ignored(connection: &Connection, link: &GitHubRepo, issue: &Issue) -> Result<bool, CoreError> {
    let number = format!("issue:{}", issue.number);
    let marker = issue.marker.as_ref().map(|id| format!("task:{id}"));
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_ignored WHERE project_id=?1 AND repo=?2 AND issue IN (?3,?4))",
        params![link.project_id, link.repo, number, marker],
        |row| row.get(0),
    )?)
}

pub(super) fn ignore_number(connection: &Connection, link: &GitHubRepo, number: i64) -> Result<(), CoreError> {
    connection.execute(
        "INSERT OR IGNORE INTO github_ignored(project_id, repo, issue) SELECT id, ?2, ?3 FROM project WHERE id=?1",
        params![link.project_id, link.repo, format!("issue:{number}")],
    )?;
    Ok(())
}

pub(super) fn insert_pending(connection: &Connection, task: &TaskItem, repo: &str) -> Result<(), CoreError> {
    connection.execute(
        "INSERT INTO github_task(task_id, project_id, repo) VALUES (?1, ?2, ?3)",
        params![task.id, task.project_id, repo],
    )?;
    Ok(())
}

pub(super) fn mark_attempted(
    connection: &Connection,
    link: &GitHubRepo,
    id: &str,
    fields: &Fields,
) -> Result<(), CoreError> {
    connection.execute(
        "UPDATE github_task SET attempted=1, snapshot=?4 WHERE task_id=?1 AND project_id=?2 AND repo=?3",
        params![id, link.project_id, link.repo, encode(fields)?],
    )?;
    Ok(())
}

pub(super) fn save_issue(
    connection: &Connection,
    link: &GitHubRepo,
    id: &str,
    issue: &Issue,
) -> Result<bool, CoreError> {
    let mut snapshot = binding(connection, id)?
        .and_then(|b| b.snapshot)
        .unwrap_or_else(|| Snapshot { fields: issue.fields.clone(), field_revisions: BTreeMap::new() });
    snapshot.observe(&issue.fields);
    save_snapshot(connection, link, id, issue.number, &snapshot)
}

pub(super) fn save_snapshot(
    connection: &Connection,
    link: &GitHubRepo,
    id: &str,
    number: i64,
    snapshot: &Snapshot,
) -> Result<bool, CoreError> {
    Ok(connection.execute(
        "UPDATE github_task SET number=?4, snapshot=?5, attempted=0, missing=0
         WHERE task_id=?1 AND project_id=?2 AND repo=?3 AND (number IS NULL OR number=?4)",
        params![id, link.project_id, link.repo, number, encode(snapshot)?],
    )? != 0)
}

pub(super) fn save_comments(
    connection: &Connection,
    link: &GitHubRepo,
    id: &str,
    number: i64,
    comments: &[GitHubComment],
) -> Result<(), CoreError> {
    connection.execute(
        "UPDATE github_task SET comments=?5 WHERE task_id=?1 AND project_id=?2 AND repo=?3 AND number=?4",
        params![id, link.project_id, link.repo, number, encode(comments)?],
    )?;
    Ok(())
}

pub(super) fn timestamp(connection: &Connection, text: &str) -> Result<i64, CoreError> {
    connection
        .query_row("SELECT CAST(unixepoch(?1, 'subsec')*1000 AS INTEGER)", [text], |row| row.get(0))
        .map_err(|_| CoreError::invalid("GitHub supplied an invalid timestamp."))
}

pub(super) fn fields(connection: &Connection, task: &TaskItem) -> Result<Fields, CoreError> {
    let mut labels = task
        .label_ids
        .iter()
        .map(|id| {
            let label = db::label(connection, id)?;
            Ok(Label { name: label.name, color: color_hex(&label.color).into() })
        })
        .collect::<Result<Vec<_>, CoreError>>()?;
    sort_labels(&mut labels);
    let milestone = task
        .module_id
        .as_deref()
        .map(|id| db::module(connection, id))
        .transpose()?
        .map(|module| Milestone { title: module.name, description: module.description });
    Ok(Fields {
        title: task.title.clone(),
        notes: task.notes.clone(),
        closed: task.status == TaskStatus::Done,
        labels,
        milestone,
    })
}

pub(super) fn label_ids(connection: &Connection, project: &str, labels: &[Label]) -> Result<Vec<String>, CoreError> {
    let existing = db::labels(connection, project)?;
    labels
        .iter()
        .map(|label| {
            if let Some(found) = existing.iter().find(|item| name_key(&item.name) == name_key(&label.name)) {
                return Ok(found.id.clone());
            }
            let created = TaskLabel {
                id: remote_id(project, "label", &name_key(&label.name)),
                project_id: project.into(),
                name: label.name.clone(),
                color: nearest_color(&label.color).into(),
                sort_order: db::next_label_order(connection, project)?,
            };
            db::upsert_label(connection, &created)?;
            Ok(created.id)
        })
        .collect()
}

pub(super) fn module_id(
    connection: &Connection,
    project: &str,
    milestone: Option<&Milestone>,
) -> Result<Option<String>, CoreError> {
    let Some(milestone) = milestone else { return Ok(None) };
    if let Some(found) = db::modules(connection, Some(project))?
        .into_iter()
        .find(|item| name_key(&item.name) == name_key(&milestone.title))
    {
        return Ok(Some(found.id));
    }
    let module = Module {
        id: remote_id(project, "module", &name_key(&milestone.title)),
        project_id: project.into(),
        name: milestone.title.clone(),
        description: milestone.description.clone(),
        sort_order: db::next_order(connection, "module", project)?,
    };
    db::upsert_module(connection, &module)?;
    Ok(Some(module.id))
}

// sRGB approximations of the app's system color tokens. Color is copied when creating a label.
const COLORS: &[(&str, &str, [i32; 3])] = &[
    ("indigo", "5856d6", [88, 86, 214]),
    ("blue", "007aff", [0, 122, 255]),
    ("teal", "30b0c7", [48, 176, 199]),
    ("green", "34c759", [52, 199, 89]),
    ("yellow", "ffcc00", [255, 204, 0]),
    ("orange", "ff9500", [255, 149, 0]),
    ("red", "ff3b30", [255, 59, 48]),
    ("pink", "ff2d55", [255, 45, 85]),
    ("purple", "af52de", [175, 82, 222]),
    ("gray", "8e8e93", [142, 142, 147]),
];

fn color_hex(token: &str) -> &str {
    COLORS.iter().find(|(name, _, _)| *name == token).map_or("8e8e93", |(_, hex, _)| *hex)
}

fn nearest_color(hex: &str) -> &'static str {
    let Ok(value) = u32::from_str_radix(hex, 16) else { return "gray" };
    let rgb = [(value >> 16 & 255) as i32, (value >> 8 & 255) as i32, (value & 255) as i32];
    COLORS
        .iter()
        .min_by_key(|(_, _, color)| color.iter().zip(rgb).map(|(a, b)| (a - b).pow(2)).sum::<i32>())
        .map_or("gray", |(token, _, _)| *token)
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Export {
    #[serde(default)]
    repos: Vec<GitHubRepo>,
    #[serde(default)]
    bindings: Vec<Binding>,
    #[serde(default)]
    ignored: Vec<(String, String, String)>,
}

pub(crate) fn export(connection: &Connection, project: Option<&str>) -> Result<Export, CoreError> {
    let repos = connection.prepare(
        "SELECT project_id, repo, is_default, last_sync_at, last_error FROM github_repo WHERE ?1 IS NULL OR project_id=?1 ORDER BY project_id, repo",
    )?.query_map([project], read_repo)?.collect::<Result<_, _>>()?;
    let bindings = connection
        .prepare(&format!("SELECT {BINDING_COLS} FROM github_task WHERE ?1 IS NULL OR project_id=?1 ORDER BY task_id"))?
        .query_map([project], read_binding)?
        .collect::<Result<_, _>>()?;
    let ignored = connection.prepare("SELECT project_id, repo, issue FROM github_ignored WHERE ?1 IS NULL OR project_id=?1 ORDER BY project_id, repo, issue")?
        .query_map([project], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect::<Result<_, _>>()?;
    Ok(Export { repos, bindings, ignored })
}

pub(crate) fn import(connection: &Connection, data: Export) -> Result<(), CoreError> {
    for link in data.repos {
        let repo = normalize_repo(&link.repo)?;
        let merged = self::link(connection, &link.project_id, &repo, link.is_default)?;
        // Replay remote changes from the earlier cursor when merging two stores.
        let cursor = match (merged.last_sync_at, link.last_sync_at) {
            (Some(current), Some(saved)) => Some(current.min(saved)),
            (None, saved) => saved,
            (Some(_), None) => None,
        };
        connection.execute(
            "UPDATE github_repo SET last_sync_at=?3, last_error=?4 WHERE project_id=?1 AND repo=?2",
            params![link.project_id, repo, cursor, link.last_error],
        )?;
    }
    for binding in data.bindings {
        let repo = normalize_repo(&binding.repo)?;
        if db::task(connection, &binding.task_id)?.project_id != binding.project_id
            || binding.number.is_some_and(|number| number <= 0)
            || (binding.number.is_some() && binding.snapshot.is_none())
            || (binding.number.is_none() && binding.snapshot.is_some() && !binding.attempted)
        {
            return Err(CoreError::import("An invalid GitHub issue link was found in the export."));
        }
        // Keep the more advanced binding when importing a task for the same project and repo.
        connection.execute(
            "INSERT INTO github_task(task_id,project_id,repo,number,snapshot,attempted,missing,comments,title_at,notes_at,closed_at,labels_at,milestone_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
             ON CONFLICT(task_id) DO UPDATE SET project_id=excluded.project_id, repo=excluded.repo, number=excluded.number,
                 snapshot=excluded.snapshot, attempted=excluded.attempted, missing=excluded.missing,
                 comments=excluded.comments, title_at=excluded.title_at, notes_at=excluded.notes_at, closed_at=excluded.closed_at,
                 labels_at=excluded.labels_at, milestone_at=excluded.milestone_at
             WHERE excluded.number IS NOT NULL
                OR (github_task.number IS NULL AND (excluded.attempted OR NOT github_task.attempted))
                OR github_task.repo != excluded.repo OR github_task.project_id != excluded.project_id",
            params![binding.task_id, binding.project_id, repo, binding.number, binding.snapshot.as_ref().map(encode).transpose()?,
                binding.attempted, binding.missing, encode(&binding.comments)?, binding.times.title, binding.times.notes,
                binding.times.closed, binding.times.labels, binding.times.milestone],
        )?;
    }
    for (project, repo, issue) in data.ignored {
        connection.execute(
            "INSERT OR IGNORE INTO github_ignored(project_id, repo, issue) VALUES (?1,?2,?3)",
            params![project, normalize_repo(&repo)?, issue],
        )?;
    }
    Ok(())
}
