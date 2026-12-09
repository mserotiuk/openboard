use std::collections::{BTreeMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::db;
use crate::error::CoreError;
use crate::github;
use crate::model::{
    Cycle, DEFAULT_PROJECT_ICON, Lane, Module, PROJECT_COLORS, Pin, Project, TaskChange, TaskItem, TaskLabel,
    normalized_key, normalized_theme_colors, required_text, suggested_key, validate_cycle_dates, validate_date,
};

const FORMAT: &str = "openboard";
/// Version 2 added lanes, version 3 project keys, task numbers, labels, and five priorities,
/// version 4 task types, cycles, and modules, version 5 project themes, version 6 sidebar pins, version 7 task history, version 8 archived tasks,
/// version 9 GitHub sync state, and version 10 the fields sent with an unconfirmed issue creation.
/// Version 11 preserves task creation authority and stable history event IDs. Version 12 keeps the GitHub field revisions.
/// Older files still import:
/// tasks land in lanes by status and get keys and numbers on the way in, and projects get the
/// default theme.
const VERSION: u32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    /// Deletes everything in the store, then loads the file.
    Replace,
    /// Adds items from the file and overwrites items that have the same id.
    Merge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct ImportSummary {
    pub projects: u32,
    pub tasks: u32,
}

#[derive(Serialize, Deserialize)]
struct ExportFile {
    format: String,
    version: u32,
    exported_at: i64,
    projects: Vec<Project>,
    #[serde(default)]
    lanes: Vec<Lane>,
    #[serde(default)]
    labels: Vec<TaskLabel>,
    #[serde(default)]
    cycles: Vec<Cycle>,
    #[serde(default)]
    modules: Vec<Module>,
    tasks: Vec<TaskItem>,
    #[serde(default)]
    pins: Vec<Pin>,
    #[serde(default)]
    history: Vec<HistoryEvent>,
    #[serde(default)]
    task_owners: BTreeMap<String, String>,
    #[serde(default)]
    github: github::Export,
}

#[derive(Serialize, Deserialize)]
struct HistoryEvent {
    #[serde(default)]
    event_id: Option<String>,
    #[serde(flatten)]
    change: TaskChange,
}

pub(crate) fn export(connection: &Connection) -> Result<String, CoreError> {
    export_projects(connection, None)
}

/// Writes the same file shape with only `project_id` in it, so it imports like any other export.
pub(crate) fn export_project(connection: &Connection, project_id: &str) -> Result<String, CoreError> {
    db::project(connection, project_id)?;
    export_projects(connection, Some(project_id))
}

fn export_projects(connection: &Connection, only: Option<&str>) -> Result<String, CoreError> {
    let keep = |id: &str| only.is_none_or(|only| only == id);
    let file = ExportFile {
        github: github::export(connection, only)?,
        format: FORMAT.into(),
        version: VERSION,
        exported_at: db::now_millis(),
        projects: db::projects(connection, true)?.into_iter().filter(|p| keep(&p.id)).collect(),
        lanes: db::all_lanes(connection)?.into_iter().filter(|l| keep(&l.project_id)).collect(),
        labels: db::all_labels(connection)?.into_iter().filter(|l| keep(&l.project_id)).collect(),
        cycles: db::cycles(connection, only)?,
        modules: db::modules(connection, only)?,
        tasks: db::all_tasks(connection)?.into_iter().filter(|t| keep(&t.project_id)).collect(),
        pins: db::pins(connection, only)?,
        task_owners: connection
            .prepare("SELECT id,peer_owner FROM task WHERE ?1 IS NULL OR project_id=?1")?
            .query_map([only], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?,
        history: connection
            .prepare(
                "SELECT event_id,task_id,at,field,old_value,new_value FROM task_change
            JOIN task ON task.id=task_change.task_id WHERE ?1 IS NULL OR task.project_id=?1 ORDER BY at,event_id",
            )?
            .query_map([only], |r| {
                Ok(HistoryEvent {
                    event_id: Some(r.get(0)?),
                    change: TaskChange {
                        task_id: r.get(1)?,
                        at: r.get(2)?,
                        field: r.get(3)?,
                        old_value: r.get(4)?,
                        new_value: r.get(5)?,
                    },
                })
            })?
            .collect::<Result<_, _>>()?,
    };
    serde_json::to_string_pretty(&file).map_err(|error| CoreError::Storage { message: error.to_string() })
}

pub(crate) fn import(connection: &mut Connection, json: &str, mode: ImportMode) -> Result<ImportSummary, CoreError> {
    let file: ExportFile = serde_json::from_str(json)
        .map_err(|error| CoreError::import(format!("This is not an OpenBoard export file ({error}).")))?;
    validate(&file)?;

    let transaction = connection.transaction()?;
    let mut owners = file.task_owners;
    let task_ids: HashSet<_> = file.tasks.iter().map(|t| t.id.as_str()).collect();
    if owners.iter().any(|(id, owner)| !task_ids.contains(id.as_str()) || uuid::Uuid::parse_str(owner).is_err()) {
        return Err(CoreError::import("Invalid task owner in export."));
    }
    // Read before Replace removes the rows. A legacy file contains no grant of
    // POST authority. Keep established ownership across both import modes.
    for task in &file.tasks {
        let known = transaction
            .query_row("SELECT peer_owner FROM task WHERE id=?1", [&task.id], |r| r.get::<_, String>(0))
            .optional()?;
        if let Some(owner) = known {
            if owner == github::UNASSIGNED {
                owners.entry(task.id.clone()).or_insert(owner);
            } else {
                owners.insert(task.id.clone(), owner);
            }
        }
    }
    if mode == ImportMode::Replace {
        transaction.execute_batch(
            "DELETE FROM task_change; DELETE FROM pin; DELETE FROM task; DELETE FROM label; DELETE FROM cycle; DELETE FROM module; \
             DELETE FROM lane; DELETE FROM project;",
        )?;
    }
    for (index, project) in file.projects.iter().enumerate() {
        let wanted = normalized_key(&project.key).unwrap_or_else(|_| suggested_key(&project.name));
        let placed = Project {
            key: db::unique_key(&transaction, &wanted, &project.id)?,
            // Version 8 files can mean no icon by an empty one; older ones never left it empty on purpose.
            icon: if file.version >= 8 {
                project.icon.trim().to_string()
            } else {
                non_empty_or(&project.icon, DEFAULT_PROJECT_ICON)
            },
            color: non_empty_or(&project.color, PROJECT_COLORS[index % PROJECT_COLORS.len()]),
            theme_colors: normalized_theme_colors(&project.theme_colors)
                .map_err(|_| CoreError::import(format!("Project '{}' has an invalid theme.", project.name)))?,
            theme_intensity: project.theme_intensity.clamp(0, 100),
            theme_grain: project.theme_grain.clamp(0, 100),
            ..project.clone()
        };
        db::upsert_project(&transaction, &placed)?;
    }
    for lane in &file.lanes {
        if !db::project_exists(&transaction, &lane.project_id)? {
            return Err(CoreError::import(format!(
                "Lane '{}' belongs to a project that is not in the file.",
                lane.name
            )));
        }
        db::upsert_lane(&transaction, lane)?;
    }
    for label in &file.labels {
        if !db::project_exists(&transaction, &label.project_id)? {
            return Err(CoreError::import(format!(
                "Label '{}' belongs to a project that is not in the file.",
                label.name
            )));
        }
        db::upsert_label(&transaction, label)?;
    }
    for cycle in &file.cycles {
        if !db::project_exists(&transaction, &cycle.project_id)? {
            return Err(CoreError::import(format!(
                "Cycle '{}' belongs to a project that is not in the file.",
                cycle.name
            )));
        }
        db::upsert_cycle(&transaction, cycle)?;
    }
    for module in &file.modules {
        if !db::project_exists(&transaction, &module.project_id)? {
            return Err(CoreError::import(format!(
                "Module '{}' belongs to a project that is not in the file.",
                module.name
            )));
        }
        db::upsert_module(&transaction, module)?;
    }
    for project in &file.projects {
        if db::lanes(&transaction, &project.id)?.is_empty() {
            db::insert_default_lanes(&transaction, &project.id)?;
        }
    }

    // Numbered tasks first, so tasks from older files get numbers above every number already in use.
    let (numbered, unnumbered): (Vec<&TaskItem>, Vec<&TaskItem>) = file.tasks.iter().partition(|t| t.number > 0);
    for task in &numbered {
        place_task(&transaction, task, task.number)?;
    }
    let project_ids: HashSet<&str> = file.tasks.iter().map(|task| task.project_id.as_str()).collect();
    for project_id in &project_ids {
        db::sync_next_number(&transaction, project_id)?;
    }
    for task in &unnumbered {
        let number = db::take_task_number(&transaction, &task.project_id)?;
        place_task(&transaction, task, number)?;
    }
    let mut occurrences = BTreeMap::new();
    for event in file.history {
        let c = event.change;
        if db::task(&transaction, &c.task_id).is_err() {
            continue;
        }
        let id = match event.event_id {
            Some(id) => id,
            None => {
                let content = serde_json::to_string(&c).expect("history serializes");
                let n = occurrences.entry(content.clone()).or_insert(0);
                *n += 1;
                uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, format!("{content}/{n}").as_bytes()).to_string()
            }
        };
        transaction.execute(
            "INSERT INTO task_change(event_id,task_id,at,field,old_value,new_value)
            VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(event_id) DO NOTHING",
            rusqlite::params![id, c.task_id, c.at, c.field, c.old_value, c.new_value],
        )?;
    }
    // A pin whose item is missing or in another project is dropped, not an error. A pin for an item
    // that already has one replaces it.
    for pin in &file.pins {
        if db::project_of_item(&transaction, pin.kind, &pin.item_id).is_ok_and(|project| project == pin.project_id) {
            if let Some(existing) = db::pin_for_item(&transaction, pin.kind, &pin.item_id)?
                && existing.id != pin.id
            {
                db::delete_pin_for_item(&transaction, pin.kind, &pin.item_id)?;
            }
            db::upsert_pin(&transaction, pin)?;
        }
    }
    github::import(&transaction, file.github)?;
    for task in &file.tasks {
        if let Some(owner) = owners.get(&task.id) {
            set_import_owner(&transaction, &task.id, owner)?;
        } else if transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_task WHERE task_id=?1 AND number IS NULL)",
            [&task.id],
            |r| r.get::<_, bool>(0),
        )? {
            set_import_owner(&transaction, &task.id, github::UNASSIGNED)?;
        }
    }
    transaction.commit()?;

    Ok(ImportSummary { projects: file.projects.len() as u32, tasks: file.tasks.len() as u32 })
}

pub(crate) fn set_import_owner(c: &Connection, id: &str, owner: &str) -> Result<(), CoreError> {
    c.execute("UPDATE task SET peer_owner=?2 WHERE id=?1 AND peer_owner!=?2", params![id, owner])?;
    if owner == github::UNASSIGNED {
        // Every real ownership grant outranks an absent one, irrespective of import time.
        c.execute(
            "UPDATE peer_cell SET tick=1,writer=?2 WHERE tbl='task' AND k=json_array(?1) AND f='peer_owner'",
            params![id, owner],
        )?;
    }
    Ok(())
}

fn place_task(connection: &Connection, task: &TaskItem, number: i64) -> Result<(), CoreError> {
    if !db::project_exists(connection, &task.project_id)? {
        return Err(CoreError::import(format!(
            "Task '{}' belongs to a project that is not in the file or the store.",
            task.title
        )));
    }
    let lane = lane_for(connection, task)?;
    let in_project = |project_id: &str| project_id == task.project_id;
    let cycle_id =
        task.cycle_id.clone().filter(|id| db::cycle(connection, id).is_ok_and(|c| in_project(&c.project_id)));
    let module_id =
        task.module_id.clone().filter(|id| db::module(connection, id).is_ok_and(|m| in_project(&m.project_id)));
    let placed = TaskItem { lane_id: lane.id, number, cycle_id, module_id, ..task.clone() }.with_status(lane.status);
    let already_exists = connection
        .query_row("SELECT EXISTS(SELECT 1 FROM task WHERE id=?1)", [&task.id], |row| row.get::<_, bool>(0))?;
    db::upsert_task(connection, &placed)?;
    if !already_exists {
        // Imports are restored data. Only an explicit binding in the file joins the sync queue.
        connection.execute("DELETE FROM github_task WHERE task_id=?1", [&task.id])?;
    }
    let label_ids: Vec<String> = task
        .label_ids
        .iter()
        .filter(|id| db::label(connection, id).is_ok_and(|label| label.project_id == task.project_id))
        .cloned()
        .collect();
    db::set_task_labels(connection, &task.id, &label_ids)
}

fn non_empty_or(value: &str, fallback: &str) -> String {
    if value.trim().is_empty() { fallback.to_string() } else { value.to_string() }
}

/// The task's own lane when it exists in the same project, else the first lane with the task's status.
fn lane_for(connection: &Connection, task: &TaskItem) -> Result<Lane, CoreError> {
    if let Ok(lane) = db::lane(connection, &task.lane_id)
        && lane.project_id == task.project_id
    {
        return Ok(lane);
    }
    if let Some(lane) = db::first_lane_with_status(connection, &task.project_id, task.status)? {
        return Ok(lane);
    }
    let lanes = match db::lanes(connection, &task.project_id)? {
        lanes if lanes.is_empty() => db::insert_default_lanes(connection, &task.project_id)?,
        lanes => lanes,
    };
    let fallback = lanes.iter().find(|lane| lane.status == task.status).unwrap_or(&lanes[0]);
    Ok(fallback.clone())
}

fn validate(file: &ExportFile) -> Result<(), CoreError> {
    // Files exported under the app's previous name still import.
    if file.format != FORMAT && file.format != crate::previous::EXPORT_FORMAT {
        return Err(CoreError::import(format!("Unknown file format '{}'.", file.format)));
    }
    if file.version > VERSION {
        return Err(CoreError::import(format!(
            "This file was exported by a newer OpenBoard (format version {}).",
            file.version
        )));
    }
    let mut project_ids = HashSet::new();
    for project in &file.projects {
        required_text(&project.name, "Project name").map_err(as_import_error)?;
        if !project_ids.insert(project.id.as_str()) {
            return Err(CoreError::import(format!("Project id {} appears twice.", project.id)));
        }
    }
    let mut lane_ids = HashSet::new();
    for lane in &file.lanes {
        required_text(&lane.name, "Lane name").map_err(as_import_error)?;
        if !lane_ids.insert(lane.id.as_str()) {
            return Err(CoreError::import(format!("Lane id {} appears twice.", lane.id)));
        }
    }
    let mut label_ids = HashSet::new();
    for label in &file.labels {
        required_text(&label.name, "Label name").map_err(as_import_error)?;
        if !label_ids.insert(label.id.as_str()) {
            return Err(CoreError::import(format!("Label id {} appears twice.", label.id)));
        }
    }
    for cycle in &file.cycles {
        required_text(&cycle.name, "Cycle name").map_err(as_import_error)?;
        validate_cycle_dates(&cycle.start_date, &cycle.end_date).map_err(as_import_error)?;
    }
    for module in &file.modules {
        required_text(&module.name, "Module name").map_err(as_import_error)?;
    }
    let mut task_ids = HashSet::new();
    for task in &file.tasks {
        required_text(&task.title, "Task title").map_err(as_import_error)?;
        if let Some(due_date) = &task.due_date {
            validate_date(due_date).map_err(as_import_error)?;
        }
        if !task_ids.insert(task.id.as_str()) {
            return Err(CoreError::import(format!("Task id {} appears twice.", task.id)));
        }
    }
    Ok(())
}

fn as_import_error(error: CoreError) -> CoreError {
    CoreError::import(error.to_string())
}

#[cfg(test)]
mod tests {
    use crate::model::{Priority, TaskStatus};
    use crate::store::{IN_MEMORY, ProjectStore};

    use super::*;

    fn lane(store: &ProjectStore, project_id: &str, status: TaskStatus) -> Lane {
        store.lanes(project_id.into()).unwrap().into_iter().find(|lane| lane.status == status).unwrap()
    }

    fn seeded_store() -> std::sync::Arc<ProjectStore> {
        let store = ProjectStore::open(IN_MEMORY.into()).unwrap();
        let website = store.create_project("Website".into()).unwrap();
        let book = store.create_project("Book".into()).unwrap();
        let review = store.create_lane(website.id.clone(), "Review".into(), TaskStatus::Doing).unwrap();
        let task = store.create_task(review.id, "Draft homepage".into(), true).unwrap();
        let label = store.create_label(website.id.clone(), "Design".into(), "pink".into()).unwrap();
        let task = store.set_task_labels(task.id, vec![label.id]).unwrap();
        store
            .update_task(TaskItem {
                notes: "Hero and pricing".into(),
                priority: Priority::High,
                due_date: Some("2026-11-20".into()),
                ..task
            })
            .unwrap();
        let cycle = store
            .create_cycle(website.id.clone(), "Sprint 1".into(), "2026-11-16".into(), "2026-11-29".into())
            .unwrap();
        let module = store.create_module(website.id.clone(), "Launch".into(), "First release".into()).unwrap();
        let homepage = store.tasks(website.id.clone()).unwrap().remove(0);
        store.update_task(TaskItem { cycle_id: Some(cycle.id), module_id: Some(module.id), ..homepage }).unwrap();
        store.create_task(lane(&store, &book.id, TaskStatus::Done).id, "Outline".into(), true).unwrap();
        store.set_project_archived(book.id, true).unwrap();
        store
    }

    type Snapshot = (Vec<Project>, Vec<Lane>, Vec<TaskLabel>, Vec<Cycle>, Vec<Module>, Vec<TaskItem>);

    fn snapshot(store: &ProjectStore) -> Snapshot {
        let projects = store.projects(true).unwrap();
        let ids: Vec<String> = projects.iter().map(|project| project.id.clone()).collect();
        let lanes = ids.iter().flat_map(|id| store.lanes(id.clone()).unwrap()).collect();
        let labels = ids.iter().flat_map(|id| store.labels(id.clone()).unwrap()).collect();
        let cycles = ids.iter().flat_map(|id| store.cycles(id.clone()).unwrap()).collect();
        let modules = ids.iter().flat_map(|id| store.modules(id.clone()).unwrap()).collect();
        let tasks = ids.iter().flat_map(|id| store.tasks(id.clone()).unwrap()).collect();
        (projects, lanes, labels, cycles, modules, tasks)
    }

    #[test]
    fn export_then_replace_import_round_trips_everything() {
        let source = seeded_store();
        let target = ProjectStore::open(IN_MEMORY.into()).unwrap();
        target.create_project("Will be replaced".into()).unwrap();

        let summary = target.import_json(source.export_json().unwrap(), ImportMode::Replace).unwrap();

        assert_eq!(summary, ImportSummary { projects: 2, tasks: 2 });
        assert_eq!(snapshot(&target), snapshot(&source));
    }

    #[test]
    fn merge_overwrites_same_ids_and_keeps_the_rest() {
        let source = seeded_store();
        let target = ProjectStore::open(IN_MEMORY.into()).unwrap();
        let local = target.create_project("Local only".into()).unwrap();
        target.import_json(source.export_json().unwrap(), ImportMode::Merge).unwrap();

        let website = source.projects(false).unwrap().remove(0);
        source.rename_project(website.id.clone(), "Website v2".into()).unwrap();
        target.import_json(source.export_json().unwrap(), ImportMode::Merge).unwrap();

        let names: Vec<_> = target.projects(true).unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names.len(), 3);
        assert!(names.contains(&local.name));
        assert!(names.contains(&"Website v2".to_string()));
        assert!(!names.contains(&"Website".to_string()));
    }

    #[test]
    fn bundled_sample_data_imports() {
        let store = ProjectStore::open(IN_MEMORY.into()).unwrap();
        let json = include_str!("../../samples/sample-data.json");
        let summary = store.import_json(json.into(), ImportMode::Replace).unwrap();
        assert_eq!(summary, ImportSummary { projects: 5, tasks: 56 });
        let keys: Vec<_> = store.projects(false).unwrap().into_iter().map(|p| p.key).collect();
        assert_eq!(keys, ["OB", "WEB", "HOME", "JP"]);
        let app = store.projects(false).unwrap().remove(0);
        let lane_names: Vec<_> = store.lanes(app.id.clone()).unwrap().into_iter().map(|l| l.name).collect();
        assert_eq!(lane_names, ["Backlog", "To Do", "In Progress", "Review", "Done"]);
        assert_eq!(store.labels(app.id.clone()).unwrap().len(), 5);
        assert_eq!(store.cycles(app.id.clone()).unwrap().len(), 3);
        assert_eq!(store.modules(app.id.clone()).unwrap().len(), 3);
        let tasks = store.tasks(app.id.clone()).unwrap();
        assert!(tasks.iter().any(|t| t.kind == crate::model::TaskKind::Bug));
        assert!(tasks.iter().filter(|t| t.cycle_id.is_some()).count() >= 5);
        let next = store.create_task(store.lanes(app.id).unwrap()[1].id.clone(), "New".into(), true).unwrap();
        assert_eq!(next.number, 23);
    }

    #[test]
    fn files_exported_under_the_previous_name_import() {
        let source = ProjectStore::open(IN_MEMORY.into()).unwrap();
        source.import_json(include_str!("../../samples/sample-data.json").into(), ImportMode::Replace).unwrap();
        let json = source.export_json().unwrap().replacen("\"openboard\"", "\"openagile\"", 1);
        assert!(json.contains("\"format\": \"openagile\""));
        let store = ProjectStore::open(IN_MEMORY.into()).unwrap();
        assert_eq!(store.import_json(json, ImportMode::Replace).unwrap().projects, 5);

        let other = source.export_json().unwrap().replacen("\"openboard\"", "\"somethingelse\"", 1);
        assert!(store.import_json(other, ImportMode::Replace).is_err());
    }

    #[test]
    fn version_one_files_import_into_lanes_by_status() {
        let json = r#"{
            "format": "openboard", "version": 1, "exported_at": 1,
            "projects": [{"id": "p1", "name": "Old", "sort_order": 1, "created_at": 1}],
            "tasks": [
                {"id": "t1", "project_id": "p1", "title": "Build", "status": "doing", "priority": "high",
                 "sort_order": 1, "created_at": 1},
                {"id": "t2", "project_id": "p1", "title": "Ship", "status": "done", "priority": "normal",
                 "sort_order": 2, "created_at": 1, "completed_at": 7}
            ]
        }"#;
        let store = ProjectStore::open(IN_MEMORY.into()).unwrap();
        store.import_json(json.into(), ImportMode::Replace).unwrap();

        let tasks = store.tasks("p1".into()).unwrap();
        let build = tasks.iter().find(|t| t.id == "t1").unwrap();
        let ship = tasks.iter().find(|t| t.id == "t2").unwrap();
        assert_eq!(build.lane_id, lane(&store, "p1", TaskStatus::Doing).id);
        assert_eq!((ship.status, ship.completed_at), (TaskStatus::Done, Some(7)));
        assert_eq!(store.lanes("p1".into()).unwrap().len(), 4);
        assert_eq!((build.number, ship.number), (1, 2));
        assert_eq!(ship.priority, Priority::NoPriority);
        assert_eq!(store.projects(false).unwrap()[0].key, "OLD");
        let project = store.projects(false).unwrap().remove(0);
        assert!(project.theme_colors.is_empty());
        assert_eq!(
            (project.theme_mode, project.theme_intensity, project.theme_grain),
            (crate::model::ThemeMode::Auto, 50, 0)
        );
    }

    #[test]
    fn rejected_files_change_nothing() {
        let store = seeded_store();
        let before = snapshot(&store);
        let exported = store.export_json().unwrap();
        let bad_files = [
            "not json".to_string(),
            exported.replace("\"openboard\"", "\"other\""),
            exported.replace(&format!("\"version\": {VERSION}"), "\"version\": 99"),
            exported.replace("2026-11-20", "2026-11-31"),
            exported.replace("\"Review\"", "\"  \""),
        ];
        for bad in bad_files {
            let result = store.import_json(bad, ImportMode::Replace);
            assert!(matches!(result, Err(CoreError::Import { .. })), "{result:?}");
            assert_eq!(snapshot(&store), before);
        }
    }

    #[test]
    fn task_with_unknown_project_rolls_back_the_whole_import() {
        let store = seeded_store();
        let before = snapshot(&store);
        let website_id = store.projects(true).unwrap()[0].id.clone();
        let orphaned = store.export_json().unwrap().replacen(&website_id, "missing-project", 1);
        let result = store.import_json(orphaned, ImportMode::Replace);
        assert!(matches!(result, Err(CoreError::Import { .. })), "{result:?}");
        assert_eq!(snapshot(&store), before);
    }

    #[test]
    fn one_project_exports_alone_and_imports_back() {
        let source = ProjectStore::open(IN_MEMORY.into()).unwrap();
        source.import_json(include_str!("../../samples/sample-data.json").into(), ImportMode::Replace).unwrap();
        let projects = source.projects(true).unwrap();
        let chosen = &projects[1];
        let json = source.export_project_json(chosen.id.clone()).unwrap();

        let target = ProjectStore::open(IN_MEMORY.into()).unwrap();
        let summary = target.import_json(json, ImportMode::Merge).unwrap();
        let imported = target.projects(true).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!((imported[0].id.as_str(), imported[0].name.as_str()), (chosen.id.as_str(), chosen.name.as_str()));
        assert_eq!(target.tasks(chosen.id.clone()).unwrap().len(), source.tasks(chosen.id.clone()).unwrap().len());
        assert_eq!(target.lanes(chosen.id.clone()).unwrap().len(), source.lanes(chosen.id.clone()).unwrap().len());
        assert_eq!(summary.projects, 1);
        assert!(source.export_project_json("missing".into()).is_err());
    }
}
