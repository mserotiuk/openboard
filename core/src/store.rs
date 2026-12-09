use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, TransactionBehavior};

use crate::db;
use crate::error::CoreError;
use crate::model::{
    Cycle, Lane, Module, NewProject, PROJECT_COLORS, Pin, PinKind, Priority, Project, TaskChange, TaskItem, TaskKind,
    TaskLabel, TaskStatus, normalized_key, normalized_theme_colors, required_text, suggested_key, validate_cycle_dates,
    validate_date,
};
use crate::search::{SearchIndex, SearchResults};
use crate::transfer::{self, ImportMode, ImportSummary};

pub const IN_MEMORY: &str = ":memory:";

#[derive(uniffi::Object)]
pub struct ProjectStore {
    connection: Mutex<Connection>,
    search_index: Mutex<SearchIndex>,
    github_lock: Mutex<()>,
    github_lock_path: Option<PathBuf>,
}

#[uniffi::export]
impl ProjectStore {
    #[uniffi::constructor]
    pub fn open(path: String) -> Result<Arc<Self>, CoreError> {
        let connection = if path == IN_MEMORY {
            Connection::open_in_memory()?
        } else {
            if let Some(parent) = Path::new(&path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            Connection::open(&path)?
        };
        db::prepare(&connection)?;
        let github_lock_path = if path == IN_MEMORY {
            None
        } else {
            let mut lock_path = std::fs::canonicalize(&path)?.into_os_string();
            lock_path.push(".github-sync.lock");
            Some(lock_path.into())
        };
        Ok(Arc::new(Self {
            connection: Mutex::new(connection),
            search_index: Mutex::default(),
            github_lock: Mutex::default(),
            github_lock_path,
        }))
    }

    pub fn projects(&self, include_archived: bool) -> Result<Vec<Project>, CoreError> {
        db::projects(&self.connection(), include_archived)
    }

    pub fn create_project(&self, name: String) -> Result<Project, CoreError> {
        self.create_project_from(NewProject::named(name))
    }

    pub fn create_project_from(&self, draft: NewProject) -> Result<Project, CoreError> {
        let name = required_text(&draft.name, "Project name")?;
        let theme_colors = normalized_theme_colors(&draft.theme_colors)?;
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let id = db::new_id();
        let key = if draft.key.trim().is_empty() {
            db::unique_key(&transaction, &suggested_key(&name), &id)?
        } else {
            let key = normalized_key(&draft.key)?;
            if db::key_is_taken(&transaction, &key, &id)? {
                return Err(CoreError::invalid(format!("Another project already uses the key {key}.")));
            }
            key
        };
        let icon = draft.icon.trim();
        let color = draft.color.trim();
        let project = Project {
            key,
            // An empty icon is no icon (a dot), as with `update_project`.
            icon: icon.to_string(),
            color: if color.is_empty() {
                PROJECT_COLORS[db::project_count(&transaction)? % PROJECT_COLORS.len()].to_string()
            } else {
                color.to_string()
            },
            id,
            name,
            notes: String::new(),
            archived: false,
            sort_order: db::next_project_order(&transaction)?,
            created_at: db::now_millis(),
            theme_colors,
            theme_mode: draft.theme_mode,
            theme_intensity: draft.theme_intensity.clamp(0, 100),
            theme_grain: draft.theme_grain.clamp(0, 100),
        };
        db::upsert_project(&transaction, &project)?;
        db::insert_default_lanes(&transaction, &project.id)?;
        transaction.commit()?;
        Ok(project)
    }

    /// The key a new project with this name would get, for the New Project form's preview.
    pub fn suggest_project_key(&self, name: String) -> Result<String, CoreError> {
        db::unique_key(&self.connection(), &suggested_key(&name), "")
    }

    pub fn rename_project(&self, id: String, name: String) -> Result<Project, CoreError> {
        let name = required_text(&name, "Project name")?;
        let connection = self.connection();
        let project = Project { name, ..db::project(&connection, &id)? };
        db::upsert_project(&connection, &project)?;
        Ok(project)
    }

    /// Saves name, notes, key, icon, color, and theme. The key must be unique; existing task ids
    /// follow it. Theme intensity and grain are clamped to 0...100.
    pub fn update_project(&self, project: Project) -> Result<Project, CoreError> {
        let name = required_text(&project.name, "Project name")?;
        let key = normalized_key(&project.key)?;
        let connection = self.connection();
        let saved = db::project(&connection, &project.id)?;
        if db::key_is_taken(&connection, &key, &project.id)? {
            return Err(CoreError::invalid(format!("Another project already uses the key {key}.")));
        }
        let updated = Project {
            name,
            key,
            notes: project.notes,
            // An empty icon is no icon: the app shows a dot, like Arc's spaces without one.
            icon: project.icon.trim().to_string(),
            color: if project.color.trim().is_empty() { saved.color.clone() } else { project.color },
            theme_colors: normalized_theme_colors(&project.theme_colors)?,
            theme_mode: project.theme_mode,
            theme_intensity: project.theme_intensity.clamp(0, 100),
            theme_grain: project.theme_grain.clamp(0, 100),
            ..saved
        };
        db::upsert_project(&connection, &updated)?;
        Ok(updated)
    }

    /// Moves an active project to `index` among the active projects. Archived projects keep
    /// their place after them.
    pub fn move_project(&self, id: String, index: u32) -> Result<Vec<Project>, CoreError> {
        let mut connection = self.connection();
        let project = db::project(&connection, &id)?;
        if project.archived {
            return Err(CoreError::invalid("Archived projects are not in the sidebar."));
        }
        let (archived, mut active): (Vec<Project>, Vec<Project>) =
            db::projects(&connection, true)?.into_iter().partition(|project| project.archived);
        active.retain(|other| other.id != id);
        active.insert((index as usize).min(active.len()), project);
        let order: Vec<String> = active.into_iter().chain(archived).map(|project| project.id).collect();

        let transaction = connection.transaction()?;
        db::set_project_order(&transaction, &order)?;
        let projects = db::projects(&transaction, false)?;
        transaction.commit()?;
        Ok(projects)
    }

    pub fn labels(&self, project_id: String) -> Result<Vec<TaskLabel>, CoreError> {
        db::labels(&self.connection(), &project_id)
    }

    pub fn create_label(&self, project_id: String, name: String, color: String) -> Result<TaskLabel, CoreError> {
        let name = required_text(&name, "Label name")?;
        let connection = self.connection();
        if !db::project_exists(&connection, &project_id)? {
            return Err(CoreError::not_found(&project_id));
        }
        let label = TaskLabel {
            id: db::new_id(),
            sort_order: db::next_label_order(&connection, &project_id)?,
            project_id,
            name,
            color,
        };
        db::upsert_label(&connection, &label)?;
        Ok(label)
    }

    /// Saves a label's name and color.
    pub fn update_label(&self, label: TaskLabel) -> Result<TaskLabel, CoreError> {
        let name = required_text(&label.name, "Label name")?;
        let connection = self.connection();
        let updated = TaskLabel { name, color: label.color, ..db::label(&connection, &label.id)? };
        db::upsert_label(&connection, &updated)?;
        Ok(updated)
    }

    pub fn delete_label(&self, id: String) -> Result<(), CoreError> {
        let deleted = self.connection().execute("DELETE FROM label WHERE id = ?1", [&id])?;
        if deleted == 0 {
            return Err(CoreError::not_found(&id));
        }
        Ok(())
    }

    /// Replaces the task's labels. Every label must belong to the task's project.
    pub fn set_task_labels(&self, task_id: String, label_ids: Vec<String>) -> Result<TaskItem, CoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = set_task_labels(&transaction, &task_id, &label_ids)?;
        transaction.commit()?;
        Ok(updated)
    }

    pub fn set_project_archived(&self, id: String, archived: bool) -> Result<Project, CoreError> {
        let connection = self.connection();
        let project = Project { archived, ..db::project(&connection, &id)? };
        db::upsert_project(&connection, &project)?;
        Ok(project)
    }

    pub fn delete_project(&self, id: String) -> Result<(), CoreError> {
        let deleted = self.connection().execute("DELETE FROM project WHERE id = ?1", [&id])?;
        if deleted == 0 {
            return Err(CoreError::not_found(&id));
        }
        Ok(())
    }

    /// The project's lanes in board order; the backlog comes first.
    pub fn lanes(&self, project_id: String) -> Result<Vec<Lane>, CoreError> {
        db::lanes(&self.connection(), &project_id)
    }

    /// Adds a board lane. Lanes that are not Done go in front of the first Done lane.
    pub fn create_lane(&self, project_id: String, name: String, status: TaskStatus) -> Result<Lane, CoreError> {
        let name = required_text(&name, "Lane name")?;
        if status == TaskStatus::Backlog {
            return Err(CoreError::invalid("A project has a single backlog."));
        }
        let mut connection = self.connection();
        if !db::project_exists(&connection, &project_id)? {
            return Err(CoreError::not_found(&project_id));
        }
        let lanes = db::lanes(&connection, &project_id)?;
        let position = match status {
            TaskStatus::Done => lanes.len(),
            _ => lanes.iter().position(|lane| lane.status == TaskStatus::Done).unwrap_or(lanes.len()),
        };
        let mut order: Vec<String> = lanes.into_iter().map(|lane| lane.id).collect();
        let lane = Lane { id: db::new_id(), project_id, name, status, sort_order: 0 };
        order.insert(position, lane.id.clone());

        let transaction = connection.transaction()?;
        db::upsert_lane(&transaction, &lane)?;
        db::set_lane_order(&transaction, &order)?;
        let created = db::lane(&transaction, &lane.id)?;
        transaction.commit()?;
        Ok(created)
    }

    pub fn rename_lane(&self, id: String, name: String) -> Result<Lane, CoreError> {
        let name = required_text(&name, "Lane name")?;
        let connection = self.connection();
        let lane = Lane { name, ..db::lane(&connection, &id)? };
        db::upsert_lane(&connection, &lane)?;
        Ok(lane)
    }

    /// Changes what a lane means (To Do, In Progress, Done) and updates every task in it.
    pub fn set_lane_status(&self, id: String, status: TaskStatus) -> Result<Lane, CoreError> {
        let mut connection = self.connection();
        let lane = db::lane(&connection, &id)?;
        if lane.status == TaskStatus::Backlog || status == TaskStatus::Backlog {
            return Err(CoreError::invalid(
                "The backlog stays the backlog. Other lanes can be To Do, In Progress, or Done.",
            ));
        }
        let lane = Lane { status, ..lane };
        let transaction = connection.transaction()?;
        db::upsert_lane(&transaction, &lane)?;
        for task_id in db::task_ids_in_lane(&transaction, &lane.id)? {
            let task = db::task(&transaction, &task_id)?.with_status(status);
            db::upsert_task(&transaction, &task)?;
        }
        transaction.commit()?;
        Ok(lane)
    }

    /// Moves a board lane to `index` among the board lanes (the backlog is not counted).
    pub fn move_lane(&self, id: String, index: u32) -> Result<Vec<Lane>, CoreError> {
        let mut connection = self.connection();
        let lane = db::lane(&connection, &id)?;
        if lane.status == TaskStatus::Backlog {
            return Err(CoreError::invalid("The backlog is not on the board."));
        }
        let lanes = db::lanes(&connection, &lane.project_id)?;
        let (backlog, board): (Vec<Lane>, Vec<Lane>) =
            lanes.into_iter().partition(|lane| lane.status == TaskStatus::Backlog);
        let mut board: Vec<String> = board.into_iter().map(|lane| lane.id).filter(|other| *other != id).collect();
        board.insert((index as usize).min(board.len()), id);
        let order: Vec<String> = backlog.into_iter().map(|lane| lane.id).chain(board).collect();

        let transaction = connection.transaction()?;
        db::set_lane_order(&transaction, &order)?;
        let lanes = db::lanes(&transaction, &lane.project_id)?;
        transaction.commit()?;
        Ok(lanes)
    }

    /// Deletes a board lane after moving its tasks to the end of `move_tasks_to`.
    pub fn delete_lane(&self, id: String, move_tasks_to: String) -> Result<(), CoreError> {
        let mut connection = self.connection();
        let lane = db::lane(&connection, &id)?;
        if lane.status == TaskStatus::Backlog {
            return Err(CoreError::invalid("The backlog can't be deleted."));
        }
        let target = db::lane(&connection, &move_tasks_to)?;
        if target.id == lane.id || target.project_id != lane.project_id {
            return Err(CoreError::invalid("Choose another lane in the same project for its tasks."));
        }
        let moving = db::task_ids_in_lane(&connection, &lane.id)?;
        let order: Vec<String> =
            db::task_ids_in_lane(&connection, &target.id)?.into_iter().chain(moving.clone()).collect();

        let transaction = connection.transaction()?;
        for task_id in &moving {
            let task = db::task(&transaction, task_id)?;
            let moved = TaskItem { lane_id: target.id.clone(), ..task }.with_status(target.status);
            db::upsert_task(&transaction, &moved)?;
            record(&transaction, task_id, "status", &lane.name, &target.name)?;
        }
        db::set_task_order(&transaction, &order)?;
        transaction.execute("DELETE FROM lane WHERE id = ?1", [&lane.id])?;
        transaction.commit()?;
        Ok(())
    }

    /// Every task in the project, ordered within its lane.
    pub fn tasks(&self, project_id: String) -> Result<Vec<TaskItem>, CoreError> {
        db::tasks_in_project(&self.connection(), &project_id)
    }

    /// Adds a task to the top or the bottom of `lane_id` and gives it the project's next number.
    pub fn create_task(&self, lane_id: String, title: String, at_top: bool) -> Result<TaskItem, CoreError> {
        let title = required_text(&title, "Task title")?;
        let mut connection = self.connection();
        let lane = db::lane(&connection, &lane_id)?;
        let mut order = db::task_ids_in_lane(&connection, &lane.id)?;

        let transaction = connection.transaction()?;
        let task = TaskItem {
            id: db::new_id(),
            number: db::take_task_number(&transaction, &lane.project_id)?,
            project_id: lane.project_id,
            lane_id: lane.id,
            title,
            notes: String::new(),
            status: TaskStatus::Todo,
            priority: Priority::NoPriority,
            due_date: None,
            sort_order: 0,
            created_at: db::now_millis(),
            completed_at: None,
            label_ids: Vec::new(),
            kind: TaskKind::Task,
            cycle_id: None,
            module_id: None,
            archived_at: None,
        }
        .with_status(lane.status);
        if at_top {
            order.insert(0, task.id.clone());
        } else {
            order.push(task.id.clone());
        }
        db::upsert_task(&transaction, &task)?;
        db::set_task_order(&transaction, &order)?;
        record(&transaction, &task.id, "created", "", &lane.name)?;
        let created = db::task(&transaction, &task.id)?;
        transaction.commit()?;
        Ok(created)
    }

    /// Saves title, notes, type, priority, due date, cycle, and module. Lanes change through `move_task`,
    /// labels through `set_task_labels`.
    pub fn update_task(&self, task: TaskItem) -> Result<TaskItem, CoreError> {
        update_task_fields(&self.connection(), task)
    }

    /// Applies changes relative to the editor's starting values. Reads and updates the current
    /// row in one transaction so changes made while the editor was open are preserved.
    pub fn update_task_from(&self, original: TaskItem, task: TaskItem) -> Result<TaskItem, CoreError> {
        if original.id != task.id {
            return Err(CoreError::invalid("The edit must be for the original task."));
        }
        let mut connection = self.connection();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = db::task(&transaction, &task.id)?;
        let mut updated = TaskItem {
            title: edited_value(&current.title, &original.title, task.title),
            notes: edited_value(&current.notes, &original.notes, task.notes),
            kind: edited_value(&current.kind, &original.kind, task.kind),
            priority: edited_value(&current.priority, &original.priority, task.priority),
            due_date: edited_value(&current.due_date, &original.due_date, task.due_date),
            cycle_id: edited_value(&current.cycle_id, &original.cycle_id, task.cycle_id),
            module_id: edited_value(&current.module_id, &original.module_id, task.module_id),
            ..current.clone()
        };
        if updated != current {
            updated = update_task_fields(&transaction, updated)?;
        }
        if original.label_ids != task.label_ids && updated.label_ids != task.label_ids {
            updated = set_task_labels(&transaction, &updated.id, &task.label_ids)?;
        }
        if original.lane_id != task.lane_id && updated.lane_id != task.lane_id {
            updated = move_task(&transaction, &updated.id, &task.lane_id, 0)?;
        }
        transaction.commit()?;
        Ok(updated)
    }

    pub fn search(&self, query: String, limit: u32) -> Result<SearchResults, CoreError> {
        let connection = self.connection();
        self.search_index.lock().unwrap_or_else(|error| error.into_inner()).search(&connection, &query, limit)
    }

    pub fn search_tasks(&self, query: String, limit: u32) -> Result<Vec<TaskItem>, CoreError> {
        Ok(self.search(query, limit)?.tasks)
    }

    pub fn cycles(&self, project_id: String) -> Result<Vec<Cycle>, CoreError> {
        db::cycles(&self.connection(), Some(&project_id))
    }

    pub fn create_cycle(
        &self,
        project_id: String,
        name: String,
        start_date: String,
        end_date: String,
    ) -> Result<Cycle, CoreError> {
        let name = required_text(&name, "Cycle name")?;
        validate_cycle_dates(&start_date, &end_date)?;
        let connection = self.connection();
        if !db::project_exists(&connection, &project_id)? {
            return Err(CoreError::not_found(&project_id));
        }
        let cycle = Cycle {
            id: db::new_id(),
            sort_order: db::next_order(&connection, "cycle", &project_id)?,
            project_id,
            name,
            start_date,
            end_date,
        };
        db::upsert_cycle(&connection, &cycle)?;
        Ok(cycle)
    }

    /// Saves a cycle's name and dates.
    pub fn update_cycle(&self, cycle: Cycle) -> Result<Cycle, CoreError> {
        let name = required_text(&cycle.name, "Cycle name")?;
        validate_cycle_dates(&cycle.start_date, &cycle.end_date)?;
        let connection = self.connection();
        let updated = Cycle {
            name,
            start_date: cycle.start_date,
            end_date: cycle.end_date,
            ..db::cycle(&connection, &cycle.id)?
        };
        db::upsert_cycle(&connection, &updated)?;
        Ok(updated)
    }

    /// Deletes the cycle; its tasks stay and leave the cycle.
    pub fn delete_cycle(&self, id: String) -> Result<(), CoreError> {
        let deleted = self.connection().execute("DELETE FROM cycle WHERE id = ?1", [&id])?;
        if deleted == 0 {
            return Err(CoreError::not_found(&id));
        }
        Ok(())
    }

    pub fn modules(&self, project_id: String) -> Result<Vec<Module>, CoreError> {
        db::modules(&self.connection(), Some(&project_id))
    }

    pub fn create_module(&self, project_id: String, name: String, description: String) -> Result<Module, CoreError> {
        let name = required_text(&name, "Module name")?;
        let connection = self.connection();
        if !db::project_exists(&connection, &project_id)? {
            return Err(CoreError::not_found(&project_id));
        }
        let module = Module {
            id: db::new_id(),
            sort_order: db::next_order(&connection, "module", &project_id)?,
            project_id,
            name,
            description: description.trim().to_string(),
        };
        db::upsert_module(&connection, &module)?;
        Ok(module)
    }

    /// Saves a module's name and description.
    pub fn update_module(&self, module: Module) -> Result<Module, CoreError> {
        let name = required_text(&module.name, "Module name")?;
        let connection = self.connection();
        let updated =
            Module { name, description: module.description.trim().to_string(), ..db::module(&connection, &module.id)? };
        db::upsert_module(&connection, &updated)?;
        Ok(updated)
    }

    /// Deletes the module; its tasks stay and leave the module.
    pub fn delete_module(&self, id: String) -> Result<(), CoreError> {
        let deleted = self.connection().execute("DELETE FROM module WHERE id = ?1", [&id])?;
        if deleted == 0 {
            return Err(CoreError::not_found(&id));
        }
        Ok(())
    }

    /// Puts the task at `index` in `lane_id` (counted without the task itself); its status follows the lane.
    pub fn move_task(&self, id: String, lane_id: String, index: u32) -> Result<TaskItem, CoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let moved = move_task(&transaction, &id, &lane_id, index)?;
        transaction.commit()?;
        Ok(moved)
    }

    /// Moves the task to the top of the first lane with `status` in its project.
    pub fn set_task_status(&self, id: String, status: TaskStatus) -> Result<TaskItem, CoreError> {
        let mut connection = self.connection();
        let task = db::task(&connection, &id)?;
        if task.status == status {
            return Ok(task);
        }
        let lane = db::first_lane_with_status(&connection, &task.project_id, status)?
            .ok_or_else(|| CoreError::invalid(format!("This project has no {} lane.", status.label())))?;
        let transaction = connection.transaction()?;
        let moved = move_task(&transaction, &id, &lane.id, 0)?;
        transaction.commit()?;
        Ok(moved)
    }

    pub fn delete_task(&self, id: String) -> Result<(), CoreError> {
        let deleted = self.connection().execute("DELETE FROM task WHERE id = ?1", [&id])?;
        if deleted == 0 {
            return Err(CoreError::not_found(&id));
        }
        Ok(())
    }

    /// The project's pins, in sidebar order.
    pub fn pins(&self, project_id: String) -> Result<Vec<Pin>, CoreError> {
        db::pins(&self.connection(), Some(&project_id))
    }

    /// Pins a task, cycle, or module to the end of its project's pins. Pinning twice keeps one pin.
    pub fn pin_item(&self, kind: PinKind, item_id: String) -> Result<Pin, CoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        if let Some(pin) = db::pin_for_item(&transaction, kind, &item_id)? {
            return Ok(pin);
        }
        let project_id = db::project_of_item(&transaction, kind, &item_id)?;
        let sort_order =
            db::pins(&transaction, Some(&project_id))?.iter().map(|pin| pin.sort_order + 1).max().unwrap_or(0);
        let pin = Pin { id: db::new_id(), project_id, kind, item_id, sort_order };
        db::upsert_pin(&transaction, &pin)?;
        transaction.commit()?;
        Ok(pin)
    }

    pub fn unpin_item(&self, kind: PinKind, item_id: String) -> Result<(), CoreError> {
        db::delete_pin_for_item(&self.connection(), kind, &item_id)?;
        Ok(())
    }

    /// Moves a pin to `index` among its project's pins and returns them in the new order.
    pub fn move_pin(&self, id: String, index: u32) -> Result<Vec<Pin>, CoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let all = db::pins(&transaction, None)?;
        let pin = all.iter().find(|pin| pin.id == id).cloned().ok_or_else(|| CoreError::not_found(&id))?;
        let mut order: Vec<String> = all
            .iter()
            .filter(|other| other.project_id == pin.project_id && other.id != id)
            .map(|other| other.id.clone())
            .collect();
        order.insert((index as usize).min(order.len()), id);
        db::set_pin_order(&transaction, &order)?;
        let pins = db::pins(&transaction, Some(&pin.project_id))?;
        transaction.commit()?;
        Ok(pins)
    }

    /// Hides a task from the board, lists, and search without deleting it. Its pins go; its history
    /// stays and notes the archive.
    pub fn archive_task(&self, id: String) -> Result<TaskItem, CoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let task = db::task(&transaction, &id)?;
        if task.archived_at.is_some() {
            return Ok(task);
        }
        let archived = TaskItem { archived_at: Some(db::now_millis()), ..task };
        db::upsert_task(&transaction, &archived)?;
        db::delete_pin_for_item(&transaction, PinKind::Task, &id)?;
        record(&transaction, &id, "archived", "", "")?;
        transaction.commit()?;
        Ok(archived)
    }

    /// Puts an archived task back on the board, in the lane it left.
    pub fn restore_task(&self, id: String) -> Result<TaskItem, CoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let task = db::task(&transaction, &id)?;
        if task.archived_at.is_none() {
            return Ok(task);
        }
        let restored = TaskItem { archived_at: None, ..task };
        db::upsert_task(&transaction, &restored)?;
        record(&transaction, &id, "restored", "", "")?;
        transaction.commit()?;
        Ok(restored)
    }

    /// The project's archived tasks, most recently archived first.
    pub fn archived_tasks(&self, project_id: String) -> Result<Vec<TaskItem>, CoreError> {
        db::archived_tasks_in_project(&self.connection(), &project_id)
    }

    /// The task's changes, newest first.
    pub fn task_history(&self, task_id: String) -> Result<Vec<TaskChange>, CoreError> {
        db::task_changes(&self.connection(), Some(&task_id))
    }

    /// Changes whenever another connection (the `openboard` command, an agent) commits to the store,
    /// so the app knows to reload. Its own writes don't change it.
    pub fn data_version(&self) -> Result<i64, CoreError> {
        Ok(self.connection().query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    pub fn export_json(&self) -> Result<String, CoreError> {
        transfer::export(&self.connection())
    }

    /// One project with its lanes, labels, cycles, modules, and tasks, in the export file format.
    pub fn export_project_json(&self, project_id: String) -> Result<String, CoreError> {
        transfer::export_project(&self.connection(), &project_id)
    }

    pub fn import_json(&self, json: String, mode: ImportMode) -> Result<ImportSummary, CoreError> {
        let _sync = self.github_lock()?;
        transfer::import(&mut self.connection(), &json, mode)
    }
}

impl ProjectStore {
    pub(crate) fn github_lock(&self) -> Result<(MutexGuard<'_, ()>, Option<File>), CoreError> {
        let busy = || CoreError::invalid("GitHub sync is already running for this store.");
        let guard = self.github_lock.try_lock().map_err(|_| busy())?;
        let file = self
            .github_lock_path
            .as_ref()
            .map(|path| {
                let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
                match file.try_lock() {
                    Ok(()) => Ok(file),
                    Err(TryLockError::WouldBlock) => Err(busy()),
                    Err(TryLockError::Error(error)) => Err(error.into()),
                }
            })
            .transpose()?;
        Ok((guard, file))
    }

    pub(crate) fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn edited_value<T: Clone + PartialEq>(current: &T, original: &T, edited: T) -> T {
    if &edited == original { current.clone() } else { edited }
}

fn update_task_fields(connection: &Connection, task: TaskItem) -> Result<TaskItem, CoreError> {
    let title = required_text(&task.title, "Task title")?;
    if let Some(due_date) = &task.due_date {
        validate_date(due_date)?;
    }
    let saved = db::task(connection, &task.id)?;
    if let Some(cycle_id) = &task.cycle_id
        && db::cycle(connection, cycle_id)?.project_id != saved.project_id
    {
        return Err(CoreError::invalid("A task can only join a cycle of its own project."));
    }
    if let Some(module_id) = &task.module_id
        && db::module(connection, module_id)?.project_id != saved.project_id
    {
        return Err(CoreError::invalid("A task can only join a module of its own project."));
    }
    let edited = TaskItem {
        title,
        notes: task.notes,
        kind: task.kind,
        priority: task.priority,
        due_date: task.due_date,
        cycle_id: task.cycle_id,
        module_id: task.module_id,
        ..saved.clone()
    };
    db::upsert_task(connection, &edited)?;
    record_edits(connection, &saved, &edited)?;
    Ok(edited)
}

fn set_task_labels(connection: &Connection, task_id: &str, label_ids: &[String]) -> Result<TaskItem, CoreError> {
    let task = db::task(connection, task_id)?;
    for label_id in label_ids {
        if db::label(connection, label_id)?.project_id != task.project_id {
            return Err(CoreError::invalid("A task can only use labels from its own project."));
        }
    }
    db::set_task_labels(connection, task_id, label_ids)?;
    let updated = db::task(connection, task_id)?;
    let names = |ids: &[String]| -> Result<String, CoreError> {
        let mut names =
            ids.iter().map(|id| db::label(connection, id).map(|label| label.name)).collect::<Result<Vec<_>, _>>()?;
        names.sort();
        Ok(names.join(", "))
    };
    let (before, after) = (names(&task.label_ids)?, names(&updated.label_ids)?);
    if before != after {
        record(connection, task_id, "labels", &before, &after)?;
    }
    Ok(updated)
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

/// One history entry per field that changed.
/// How long after a title or notes change the next one to the same field still counts as the same edit.
const TEXT_EDIT_WINDOW_MS: i64 = 60_000;

/// Typing reaches the store as several saves. A title or notes change that follows the task's latest
/// change, to the same field, within `TEXT_EDIT_WINDOW_MS` extends that entry instead of adding one,
/// so History shows "before → after" once. Typed back to where it began, the entry goes away.
fn record_text(connection: &Connection, task_id: &str, field: &str, old: &str, new: &str) -> Result<(), CoreError> {
    let now = db::now_millis();
    if let Some((seq, at, last_field, first_value)) = db::latest_change(connection, task_id)?
        && last_field == field
        && connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_change h JOIN peer_cell c
                ON c.tbl='task_change' AND c.k=json_array(h.event_id) AND c.f='alive'
                JOIN peer_clock p ON p.device=c.writer WHERE h.seq=?1 AND c.seq>p.published)",
            [seq],
            |r| r.get::<_, bool>(0),
        )?
        && now - at < TEXT_EDIT_WINDOW_MS
    {
        return if first_value == new {
            db::delete_change(connection, seq)
        } else {
            db::extend_change(connection, seq, new, now)
        };
    }
    record(connection, task_id, field, old, new)
}

fn record_edits(connection: &Connection, saved: &TaskItem, edited: &TaskItem) -> Result<(), CoreError> {
    let id = &edited.id;
    if saved.title != edited.title {
        record_text(connection, id, "title", &saved.title, &edited.title)?;
    }
    if saved.notes != edited.notes {
        record_text(connection, id, "notes", &saved.notes, &edited.notes)?;
    }
    if saved.kind != edited.kind {
        record(connection, id, "type", saved.kind.display(), edited.kind.display())?;
    }
    if saved.priority != edited.priority {
        record(connection, id, "priority", saved.priority.display(), edited.priority.display())?;
    }
    if saved.due_date != edited.due_date {
        record(
            connection,
            id,
            "due date",
            saved.due_date.as_deref().unwrap_or(""),
            edited.due_date.as_deref().unwrap_or(""),
        )?;
    }
    if saved.module_id != edited.module_id {
        let name = |id: &Option<String>| {
            id.as_deref().and_then(|id| db::module(connection, id).ok()).map(|m| m.name).unwrap_or_default()
        };
        record(connection, id, "module", &name(&saved.module_id), &name(&edited.module_id))?;
    }
    if saved.cycle_id != edited.cycle_id {
        let name = |id: &Option<String>| {
            id.as_deref().and_then(|id| db::cycle(connection, id).ok()).map(|c| c.name).unwrap_or_default()
        };
        record(connection, id, "cycle", &name(&saved.cycle_id), &name(&edited.cycle_id))?;
    }
    Ok(())
}

fn move_task(connection: &Connection, id: &str, lane_id: &str, index: u32) -> Result<TaskItem, CoreError> {
    let task = db::task(connection, id)?;
    let lane = db::lane(connection, lane_id)?;
    if lane.project_id != task.project_id {
        return Err(CoreError::invalid("A task can only move to a lane in its own project."));
    }
    let mut order: Vec<String> =
        db::task_ids_in_lane(connection, &lane.id)?.into_iter().filter(|other| other != id).collect();
    order.insert((index as usize).min(order.len()), id.to_string());
    let from = task.lane_id.clone();
    let moved = TaskItem { lane_id: lane.id.clone(), ..task }.with_status(lane.status);
    db::upsert_task(connection, &moved)?;
    db::set_task_order(connection, &order)?;
    if from != lane.id {
        let old = db::lane(connection, &from).map(|lane| lane.name).unwrap_or_default();
        record(connection, id, "status", &old, &lane.name)?;
    }
    db::task(connection, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ThemeMode;

    fn store() -> Arc<ProjectStore> {
        ProjectStore::open(IN_MEMORY.into()).unwrap()
    }

    fn lane(store: &ProjectStore, project: &Project, status: TaskStatus) -> Lane {
        store.lanes(project.id.clone()).unwrap().into_iter().find(|lane| lane.status == status).unwrap()
    }

    fn titles_in(store: &ProjectStore, lane: &Lane) -> Vec<String> {
        store
            .tasks(lane.project_id.clone())
            .unwrap()
            .into_iter()
            .filter(|task| task.lane_id == lane.id)
            .map(|task| task.title)
            .collect()
    }

    fn lane_names(store: &ProjectStore, project: &Project) -> Vec<String> {
        store.lanes(project.id.clone()).unwrap().into_iter().map(|lane| lane.name).collect()
    }

    #[test]
    fn creates_and_lists_projects_in_order() {
        let store = store();
        store.create_project("  Website ".into()).unwrap();
        store.create_project("Book".into()).unwrap();
        let names: Vec<_> = store.projects(false).unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Website", "Book"]);
    }

    #[test]
    fn new_project_gets_default_lanes() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let lanes = store.lanes(project.id).unwrap();
        let shape: Vec<_> = lanes.iter().map(|lane| (lane.name.as_str(), lane.status)).collect();
        assert_eq!(
            shape,
            [
                ("Backlog", TaskStatus::Backlog),
                ("To Do", TaskStatus::Todo),
                ("In Progress", TaskStatus::Doing),
                ("Done", TaskStatus::Done)
            ]
        );
    }

    #[test]
    fn rejects_blank_names_and_titles() {
        let store = store();
        assert!(matches!(store.create_project("  ".into()), Err(CoreError::InvalidInput { .. })));
        let project = store.create_project("Website".into()).unwrap();
        let todo = lane(&store, &project, TaskStatus::Todo);
        assert!(matches!(store.create_task(todo.id.clone(), "".into(), true), Err(CoreError::InvalidInput { .. })));
        assert!(matches!(store.rename_lane(todo.id, " ".into()), Err(CoreError::InvalidInput { .. })));
        assert!(matches!(store.rename_project(project.id, " ".into()), Err(CoreError::InvalidInput { .. })));
    }

    #[test]
    fn new_tasks_go_on_top_with_the_lane_status() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let backlog = lane(&store, &project, TaskStatus::Backlog);
        let first = store.create_task(backlog.id.clone(), "First".into(), true).unwrap();
        store.create_task(backlog.id.clone(), "Second".into(), true).unwrap();
        assert_eq!(first.status, TaskStatus::Backlog);
        assert_eq!(first.priority, Priority::NoPriority);
        assert_eq!(titles_in(&store, &backlog), ["Second", "First"]);
    }

    #[test]
    fn create_task_in_unknown_lane_fails() {
        let store = store();
        assert!(matches!(store.create_task("missing".into(), "Task".into(), true), Err(CoreError::NotFound { .. })));
    }

    #[test]
    fn moving_a_task_sets_status_order_and_completion() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let todo = lane(&store, &project, TaskStatus::Todo);
        let done = lane(&store, &project, TaskStatus::Done);
        let a = store.create_task(todo.id.clone(), "A".into(), true).unwrap();
        store.create_task(done.id.clone(), "Shipped".into(), true).unwrap();

        let moved = store.move_task(a.id.clone(), done.id.clone(), 1).unwrap();
        assert_eq!(moved.status, TaskStatus::Done);
        assert!(moved.completed_at.is_some());
        assert_eq!(titles_in(&store, &done), ["Shipped", "A"]);

        let back = store.move_task(a.id, todo.id.clone(), 0).unwrap();
        assert_eq!(back.status, TaskStatus::Todo);
        assert_eq!(back.completed_at, None);
        assert_eq!(titles_in(&store, &todo), ["A"]);
    }

    #[test]
    fn reorders_within_a_lane() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let todo = lane(&store, &project, TaskStatus::Todo);
        for title in ["C", "B", "A"] {
            store.create_task(todo.id.clone(), title.into(), true).unwrap();
        }
        let a = store.tasks(project.id.clone()).unwrap().into_iter().find(|t| t.title == "A").unwrap();
        store.move_task(a.id.clone(), todo.id.clone(), 2).unwrap();
        assert_eq!(titles_in(&store, &todo), ["B", "C", "A"]);
        store.move_task(a.id, todo.id.clone(), 99).unwrap();
        assert_eq!(titles_in(&store, &todo), ["B", "C", "A"]);
    }

    #[test]
    fn tasks_cannot_move_to_another_projects_lane() {
        let store = store();
        let website = store.create_project("Website".into()).unwrap();
        let book = store.create_project("Book".into()).unwrap();
        let task = store.create_task(lane(&store, &website, TaskStatus::Todo).id, "A".into(), true).unwrap();
        let result = store.move_task(task.id, lane(&store, &book, TaskStatus::Todo).id, 0);
        assert!(matches!(result, Err(CoreError::InvalidInput { .. })));
    }

    #[test]
    fn set_task_status_moves_to_the_first_matching_lane() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let task = store.create_task(lane(&store, &project, TaskStatus::Backlog).id, "A".into(), true).unwrap();
        let done = store.set_task_status(task.id.clone(), TaskStatus::Done).unwrap();
        assert_eq!(done.lane_id, lane(&store, &project, TaskStatus::Done).id);
        assert!(done.completed_at.is_some());

        let in_progress = lane(&store, &project, TaskStatus::Doing);
        store.delete_lane(in_progress.id, lane(&store, &project, TaskStatus::Todo).id).unwrap();
        let result = store.set_task_status(task.id, TaskStatus::Doing);
        assert!(matches!(result, Err(CoreError::InvalidInput { .. })));
    }

    #[test]
    fn new_lanes_go_before_done_and_never_become_a_second_backlog() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        store.create_lane(project.id.clone(), "Review".into(), TaskStatus::Doing).unwrap();
        store.create_lane(project.id.clone(), "Released".into(), TaskStatus::Done).unwrap();
        assert_eq!(lane_names(&store, &project), ["Backlog", "To Do", "In Progress", "Review", "Done", "Released"]);
        let result = store.create_lane(project.id.clone(), "Ideas".into(), TaskStatus::Backlog);
        assert!(matches!(result, Err(CoreError::InvalidInput { .. })));
        let backlog = lane(&store, &project, TaskStatus::Backlog);
        assert!(matches!(store.set_lane_status(backlog.id, TaskStatus::Todo), Err(CoreError::InvalidInput { .. })));
    }

    #[test]
    fn moving_a_lane_keeps_the_backlog_first() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let done = lane(&store, &project, TaskStatus::Done);
        store.move_lane(done.id, 0).unwrap();
        assert_eq!(lane_names(&store, &project), ["Backlog", "Done", "To Do", "In Progress"]);
        let backlog = lane(&store, &project, TaskStatus::Backlog);
        assert!(matches!(store.move_lane(backlog.id, 2), Err(CoreError::InvalidInput { .. })));
    }

    #[test]
    fn lane_status_change_updates_its_tasks() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let review = store.create_lane(project.id.clone(), "Review".into(), TaskStatus::Doing).unwrap();
        let task = store.create_task(review.id.clone(), "A".into(), true).unwrap();
        assert_eq!(task.status, TaskStatus::Doing);
        store.set_lane_status(review.id, TaskStatus::Done).unwrap();
        let updated = store.tasks(project.id).unwrap().remove(0);
        assert_eq!(updated.status, TaskStatus::Done);
        assert!(updated.completed_at.is_some());
    }

    #[test]
    fn deleting_a_lane_moves_its_tasks() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let todo = lane(&store, &project, TaskStatus::Todo);
        let doing = lane(&store, &project, TaskStatus::Doing);
        store.create_task(todo.id.clone(), "Planned".into(), true).unwrap();
        store.create_task(doing.id.clone(), "Started".into(), true).unwrap();

        store.delete_lane(doing.id.clone(), todo.id.clone()).unwrap();

        assert_eq!(titles_in(&store, &todo), ["Planned", "Started"]);
        assert!(store.tasks(project.id.clone()).unwrap().iter().all(|t| t.status == TaskStatus::Todo));
        assert_eq!(lane_names(&store, &project), ["Backlog", "To Do", "Done"]);
        let backlog = lane(&store, &project, TaskStatus::Backlog);
        assert!(matches!(store.delete_lane(backlog.id.clone(), todo.id.clone()), Err(CoreError::InvalidInput { .. })));
        assert!(matches!(store.delete_lane(todo.id.clone(), todo.id), Err(CoreError::InvalidInput { .. })));
    }

    #[test]
    fn deleting_a_project_deletes_its_lanes_and_tasks() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let task = store.create_task(lane(&store, &project, TaskStatus::Todo).id, "Draft".into(), true).unwrap();
        store.delete_project(project.id.clone()).unwrap();
        assert!(store.projects(true).unwrap().is_empty());
        assert!(store.lanes(project.id).unwrap().is_empty());
        assert!(matches!(store.delete_task(task.id), Err(CoreError::NotFound { .. })));
    }

    #[test]
    fn update_task_saves_edits_but_not_lane_or_status() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let task = store.create_task(lane(&store, &project, TaskStatus::Todo).id, "Draft".into(), true).unwrap();
        let edited = TaskItem {
            title: " Final copy ".into(),
            notes: "Two pages".into(),
            priority: Priority::High,
            due_date: Some("2026-11-20".into()),
            status: TaskStatus::Done,
            lane_id: "elsewhere".into(),
            ..task.clone()
        };
        let saved = store.update_task(edited).unwrap();
        assert_eq!(saved.title, "Final copy");
        assert_eq!(saved.priority, Priority::High);
        assert_eq!((saved.status, saved.lane_id.as_str()), (TaskStatus::Todo, task.lane_id.as_str()));
        let invalid = TaskItem { due_date: Some("2026-02-30".into()), ..task };
        assert!(matches!(store.update_task(invalid), Err(CoreError::InvalidInput { .. })));
    }

    #[test]
    fn archived_projects_are_listed_only_when_asked() {
        let store = store();
        store.create_project("Active".into()).unwrap();
        let archived = store.create_project("Archived".into()).unwrap();
        store.set_project_archived(archived.id, true).unwrap();
        assert_eq!(store.projects(false).unwrap().len(), 1);
        assert_eq!(store.projects(true).unwrap().len(), 2);
    }

    #[test]
    fn data_survives_reopening_the_file() {
        let dir = std::env::temp_dir().join(format!("openboard-test-{}", db::new_id()));
        let path = dir.join("store.sqlite").to_string_lossy().into_owned();
        let task = {
            let store = ProjectStore::open(path.clone()).unwrap();
            let project = store.create_project("Website".into()).unwrap();
            store.create_task(lane(&store, &project, TaskStatus::Todo).id, "Draft".into(), true).unwrap()
        };
        let reopened = ProjectStore::open(path).unwrap();
        let project = reopened.projects(false).unwrap().remove(0);
        assert_eq!(reopened.tasks(project.id).unwrap(), vec![task]);
        // Windows can't delete a file that's still open.
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upgrading_a_version_one_store_puts_tasks_in_matching_lanes() {
        let dir = std::env::temp_dir().join(format!("openboard-test-{}", db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.sqlite").to_string_lossy().into_owned();
        {
            let connection = Connection::open(&path).unwrap();
            db::create_version_one_schema(&connection).unwrap();
            connection
                .execute_batch(
                    "INSERT INTO project VALUES ('p1', 'Old', '', 0, 1, 1);
                     INSERT INTO task VALUES ('t1', 'p1', 'Plan', '', 'todo', 'normal', NULL, 1, 1, NULL);
                     INSERT INTO task VALUES ('t2', 'p1', 'Build', '', 'doing', 'high', '2026-11-20', 2, 1, NULL);
                     INSERT INTO task VALUES ('t3', 'p1', 'Ship', '', 'done', 'low', NULL, 3, 1, 5);",
                )
                .unwrap();
        }
        let store = ProjectStore::open(path).unwrap();
        let project = store.projects(false).unwrap().remove(0);
        assert_eq!(lane_names(&store, &project), ["Backlog", "To Do", "In Progress", "Done"]);
        assert_eq!(titles_in(&store, &lane(&store, &project, TaskStatus::Todo)), ["Plan"]);
        assert_eq!(titles_in(&store, &lane(&store, &project, TaskStatus::Doing)), ["Build"]);
        let shipped = store.tasks(project.id.clone()).unwrap().into_iter().find(|t| t.id == "t3").unwrap();
        assert_eq!((shipped.status, shipped.completed_at), (TaskStatus::Done, Some(5)));

        assert_eq!((project.key.as_str(), project.icon.as_str()), ("OLD", crate::model::DEFAULT_PROJECT_ICON));
        let tasks = store.tasks(project.id.clone()).unwrap();
        let by_id = |id: &str| tasks.iter().find(|t| t.id == id).unwrap().clone();
        assert_eq!([by_id("t1").number, by_id("t2").number, by_id("t3").number], [1, 2, 3]);
        assert_eq!(by_id("t1").priority, Priority::NoPriority);
        assert_eq!(by_id("t2").priority, Priority::High);
        let next = store.create_task(lane(&store, &project, TaskStatus::Todo).id, "Next".into(), true).unwrap();
        assert_eq!(next.number, 4);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn projects_get_unique_keys_and_task_numbers_are_never_reused() {
        let store = store();
        let first = store.create_project("Website".into()).unwrap();
        let second = store.create_project("Web".into()).unwrap();
        assert_eq!((first.key.as_str(), second.key.as_str()), ("WEB", "WEB2"));
        assert_ne!(first.color, second.color);

        let todo = lane(&store, &first, TaskStatus::Todo);
        let one = store.create_task(todo.id.clone(), "One".into(), false).unwrap();
        let two = store.create_task(todo.id.clone(), "Two".into(), false).unwrap();
        assert_eq!((one.number, two.number), (1, 2));
        assert_eq!(titles_in(&store, &todo), ["One", "Two"]);
        store.delete_task(two.id).unwrap();
        assert_eq!(store.create_task(todo.id, "Three".into(), true).unwrap().number, 3);
    }

    #[test]
    fn update_project_validates_and_normalizes_the_key() {
        let store = store();
        let website = store.create_project("Website".into()).unwrap();
        let book = store.create_project("Book".into()).unwrap();
        let updated = store
            .update_project(Project {
                key: " site ".into(),
                icon: "globe".into(),
                color: "teal".into(),
                ..website.clone()
            })
            .unwrap();
        assert_eq!((updated.key.as_str(), updated.icon.as_str(), updated.color.as_str()), ("SITE", "globe", "teal"));
        assert!(store.update_project(Project { key: "boo".into(), ..book.clone() }).is_ok());
        assert!(matches!(
            store.update_project(Project { key: "SITE".into(), ..book }),
            Err(CoreError::InvalidInput { .. })
        ));
        assert!(matches!(
            store.update_project(Project { key: "1X".into(), ..website }),
            Err(CoreError::InvalidInput { .. })
        ));
    }

    #[test]
    fn project_theme_is_saved_and_clamped() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        assert!(project.theme_colors.is_empty());
        assert_eq!((project.theme_mode, project.theme_intensity, project.theme_grain), (ThemeMode::Auto, 50, 0));
        let updated = store
            .update_project(Project {
                theme_colors: vec![" #a1b2c3 ".into(), "#000000".into()],
                theme_mode: ThemeMode::Dark,
                theme_intensity: 140,
                theme_grain: -3,
                ..project.clone()
            })
            .unwrap();
        assert_eq!(updated.theme_colors, ["#A1B2C3", "#000000"]);
        assert_eq!((updated.theme_mode, updated.theme_intensity, updated.theme_grain), (ThemeMode::Dark, 100, 0));
        let listed = store.projects(false).unwrap().remove(0);
        assert_eq!((listed.theme_colors, listed.theme_mode), (updated.theme_colors, ThemeMode::Dark));
    }

    #[test]
    fn theme_colors_must_be_hex_and_at_most_three() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let with = |colors: &[&str]| Project {
            theme_colors: colors.iter().map(|c| c.to_string()).collect(),
            ..project.clone()
        };
        for bad in [&["red"][..], &["#12345"], &["#12345G"], &["#111111", "#222222", "#333333", "#444444"]] {
            assert!(matches!(store.update_project(with(bad)), Err(CoreError::InvalidInput { .. })), "{bad:?}");
        }
        assert!(store.update_project(with(&["#111111", "#222222", "#333333"])).is_ok());
    }

    #[test]
    fn projects_move_among_active_projects() {
        let store = store();
        let a = store.create_project("A".into()).unwrap();
        let b = store.create_project("B".into()).unwrap();
        let c = store.create_project("C".into()).unwrap();
        let archived = store.create_project("Old".into()).unwrap();
        store.set_project_archived(archived.id.clone(), true).unwrap();

        let names = |projects: Vec<Project>| projects.into_iter().map(|p| p.name).collect::<Vec<_>>();
        assert_eq!(names(store.move_project(c.id.clone(), 0).unwrap()), ["C", "A", "B"]);
        assert_eq!(names(store.move_project(c.id.clone(), 9).unwrap()), ["A", "B", "C"]);
        assert_eq!(names(store.move_project(a.id.clone(), 1).unwrap()), ["B", "A", "C"]);
        assert_eq!(names(store.projects(true).unwrap()), ["B", "A", "C", "Old"]);
        assert!(matches!(store.move_project(archived.id, 0), Err(CoreError::InvalidInput { .. })));
        let _ = b;
    }

    #[test]
    fn labels_belong_to_one_project() {
        let store = store();
        let website = store.create_project("Website".into()).unwrap();
        let book = store.create_project("Book".into()).unwrap();
        let bug = store.create_label(website.id.clone(), "Bug".into(), "red".into()).unwrap();
        let idea = store.create_label(website.id.clone(), "Idea".into(), "yellow".into()).unwrap();
        let other = store.create_label(book.id.clone(), "Chapter".into(), "blue".into()).unwrap();
        let task = store.create_task(lane(&store, &website, TaskStatus::Todo).id, "Fix".into(), true).unwrap();

        let labeled = store.set_task_labels(task.id.clone(), vec![idea.id.clone(), bug.id.clone()]).unwrap();
        let mut expected = vec![bug.id.clone(), idea.id.clone()];
        expected.sort();
        assert_eq!(labeled.label_ids, expected);
        assert!(matches!(store.set_task_labels(task.id.clone(), vec![other.id]), Err(CoreError::InvalidInput { .. })));

        let renamed = store.update_label(TaskLabel { name: "Defect".into(), ..bug.clone() }).unwrap();
        assert_eq!(renamed.name, "Defect");
        store.delete_label(bug.id).unwrap();
        assert_eq!(store.tasks(website.id.clone()).unwrap()[0].label_ids, vec![idea.id]);
        assert_eq!(store.labels(website.id).unwrap().len(), 1);
    }

    #[test]
    fn update_task_keeps_labels() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let label = store.create_label(project.id.clone(), "Bug".into(), "red".into()).unwrap();
        let task = store.create_task(lane(&store, &project, TaskStatus::Todo).id, "Fix".into(), true).unwrap();
        let labeled = store.set_task_labels(task.id, vec![label.id.clone()]).unwrap();
        let saved = store.update_task(TaskItem { priority: Priority::Urgent, label_ids: vec![], ..labeled }).unwrap();
        assert_eq!((saved.priority, saved.label_ids), (Priority::Urgent, vec![label.id]));
    }

    #[test]
    fn tasks_join_cycles_and_modules_of_their_own_project() {
        let store = store();
        let website = store.create_project("Website".into()).unwrap();
        let book = store.create_project("Book".into()).unwrap();
        let sprint = store
            .create_cycle(website.id.clone(), "Sprint 1".into(), "2026-11-16".into(), "2026-11-29".into())
            .unwrap();
        let launch = store.create_module(website.id.clone(), " Launch ".into(), "First release".into()).unwrap();
        let other = store.create_module(book.id.clone(), "Draft".into(), String::new()).unwrap();
        let task = store.create_task(lane(&store, &website, TaskStatus::Todo).id, "Copy".into(), true).unwrap();
        assert_eq!(launch.name, "Launch");

        let planned = store
            .update_task(TaskItem {
                kind: TaskKind::Feature,
                cycle_id: Some(sprint.id.clone()),
                module_id: Some(launch.id.clone()),
                ..task.clone()
            })
            .unwrap();
        assert_eq!((planned.kind, planned.cycle_id.clone()), (TaskKind::Feature, Some(sprint.id.clone())));
        let wrong = store.update_task(TaskItem { module_id: Some(other.id), ..planned.clone() });
        assert!(matches!(wrong, Err(CoreError::InvalidInput { .. })));

        store.delete_cycle(sprint.id).unwrap();
        store.delete_module(launch.id).unwrap();
        let kept = store.tasks(website.id).unwrap().remove(0);
        assert_eq!((kept.cycle_id, kept.module_id, kept.kind), (None, None, TaskKind::Feature));
    }

    #[test]
    fn cycles_need_a_name_and_ordered_dates() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let backwards =
            store.create_cycle(project.id.clone(), "Sprint".into(), "2026-11-20".into(), "2026-11-10".into());
        assert!(matches!(backwards, Err(CoreError::InvalidInput { .. })));
        let cycle =
            store.create_cycle(project.id.clone(), "Sprint".into(), "2026-11-10".into(), "2026-11-10".into()).unwrap();
        let renamed =
            store.update_cycle(Cycle { name: "Week 46".into(), end_date: "2026-11-16".into(), ..cycle }).unwrap();
        assert_eq!((renamed.name.as_str(), renamed.end_date.as_str()), ("Week 46", "2026-11-16"));
        assert_eq!(store.cycles(project.id).unwrap(), vec![renamed]);
    }

    #[test]
    fn search_finds_titles_and_ids_in_active_projects() {
        let store = store();
        let website = store.create_project("Website".into()).unwrap();
        let archived = store.create_project("Old".into()).unwrap();
        let todo = lane(&store, &website, TaskStatus::Todo);
        store.create_task(todo.id.clone(), "Write 100% better copy".into(), true).unwrap();
        store.create_task(todo.id.clone(), "Fix the header".into(), true).unwrap();
        store.create_task(lane(&store, &archived, TaskStatus::Todo).id, "Fix old header".into(), true).unwrap();
        store.set_project_archived(archived.id, true).unwrap();

        let titles = |query: &str| -> Vec<String> {
            store.search_tasks(query.into(), 10).unwrap().into_iter().map(|t| t.title).collect()
        };
        assert_eq!(titles("header"), ["Fix the header"]);
        assert_eq!(titles("web-2"), ["Fix the header"]);
        assert_eq!(titles("100%"), ["Write 100% better copy"]);
        assert!(titles("  ").is_empty());
    }

    #[test]
    fn search_index_refreshes_after_local_and_external_edits() {
        let path = std::env::temp_dir().join(format!("openboard-search-{}.sqlite", uuid::Uuid::new_v4()));
        let path = path.to_string_lossy().into_owned();
        let reader = ProjectStore::open(path.clone()).unwrap();
        let project = reader.create_project("Website".into()).unwrap();
        let todo = lane(&reader, &project, TaskStatus::Todo);
        let task = reader.create_task(todo.id, "First title".into(), false).unwrap();
        assert_eq!(reader.search_tasks("first title".into(), 10).unwrap(), vec![task.clone()]);

        let task = reader.update_task(TaskItem { title: "Local edit".into(), ..task }).unwrap();
        assert!(reader.search_tasks("first title".into(), 10).unwrap().is_empty());
        assert_eq!(reader.search_tasks("local edit".into(), 10).unwrap(), vec![task.clone()]);

        let writer = ProjectStore::open(path.clone()).unwrap();
        let task = writer.update_task(TaskItem { title: "External edit".into(), ..task }).unwrap();
        assert!(reader.search_tasks("local edit".into(), 10).unwrap().is_empty());
        assert_eq!(reader.search_tasks("external edit".into(), 10).unwrap(), vec![task]);
        drop(writer);
        drop(reader);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn quick_text_edits_make_one_history_entry() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let task =
            store.create_task(lane(&store, &project, TaskStatus::Todo).id, "Contact page".into(), false).unwrap();
        let mut edited = task.clone();
        for title in ["Contact page c", "Contact page co", "Contact page copy"] {
            edited = store.update_task(TaskItem { title: title.into(), ..edited }).unwrap();
        }
        edited = store.update_task(TaskItem { priority: Priority::High, ..edited }).unwrap();
        edited = store.update_task(TaskItem { notes: "Short".into(), ..edited }).unwrap();
        store.update_task(TaskItem { notes: "".into(), ..edited }).unwrap();

        let history: Vec<(String, String, String)> =
            store.task_history(task.id).unwrap().into_iter().map(|c| (c.field, c.old_value, c.new_value)).collect();
        let row = |f: &str, o: &str, n: &str| (f.to_string(), o.to_string(), n.to_string());
        // Newest first: the notes typed and erased leave nothing; the title is one change.
        assert_eq!(history[0], row("priority", "No priority", "High"));
        assert_eq!(history[1], row("title", "Contact page", "Contact page copy"));
        assert_eq!(history[2].0, "created");
        assert_eq!(history.len(), 3);
    }

    #[test]
    fn search_matches_every_word_anywhere_and_ranks_ids_and_titles_first() {
        let store = store();
        let website = store.create_project("Website".into()).unwrap();
        let book = store.create_project("Book".into()).unwrap();
        let todo = lane(&store, &website, TaskStatus::Todo);
        let about = store.create_task(todo.id.clone(), "Write the About page".into(), false).unwrap();
        let post = store.create_task(todo.id.clone(), "Post about the move".into(), false).unwrap();
        let notes = store.create_task(todo.id.clone(), "Polish".into(), false).unwrap();
        store.update_task(TaskItem { notes: "Mention the about page".into(), ..notes }).unwrap();
        let label = store.create_label(website.id.clone(), "Design".into(), "pink".into()).unwrap();
        store.set_task_labels(post.id.clone(), vec![label.id]).unwrap();
        let chapter =
            store.create_task(lane(&store, &book, TaskStatus::Todo).id, "Пишу главу о Токио".into(), false).unwrap();
        store.create_module(book.id.clone(), "Draft".into(), "First pass".into()).unwrap();

        let titles = |query: &str| -> Vec<String> {
            store.search(query.into(), 10).unwrap().tasks.into_iter().map(|t| t.title).collect()
        };
        // Word order doesn't matter; titles beat notes.
        assert_eq!(titles("page about"), ["Write the About page", "Polish"]);
        // A word may match a label or the project name, but one has to hit the task itself.
        assert_eq!(titles("design move"), ["Post about the move"]);
        // Equal matches: newer first.
        assert_eq!(titles("website about"), ["Post about the move", "Write the About page", "Polish"]);
        assert!(titles("website").is_empty());
        // Case-insensitive beyond ASCII, across projects.
        assert_eq!(titles("токио"), [chapter.title.as_str()]);
        // Exact ids win.
        assert_eq!(titles(&format!("{}-{}", website.key.to_lowercase(), about.number))[0], "Write the About page");

        let results = store.search("book".into(), 10).unwrap();
        assert_eq!(results.projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Book"]);
        assert_eq!(store.search("draft".into(), 10).unwrap().modules.len(), 1);
        assert_eq!(store.search("book draft".into(), 10).unwrap().modules.len(), 1);
        assert!(store.search("website draft".into(), 10).unwrap().modules.is_empty());
    }

    #[test]
    fn new_project_form_creates_everything_at_once() {
        let store = store();
        let first = store.create_project("Website".into()).unwrap();
        assert_eq!(store.suggest_project_key("Web stuff".into()).unwrap(), "WS");
        assert_eq!(store.suggest_project_key("Website".into()).unwrap(), "WEB2");

        let draft = NewProject {
            name: "  Garden  ".into(),
            key: "grd".into(),
            icon: "leaf".into(),
            color: "green".into(),
            theme_colors: vec!["#aabbcc".into(), "#112233".into()],
            theme_mode: ThemeMode::Dark,
            theme_intensity: 140,
            theme_grain: -3,
        };
        let project = store.create_project_from(draft.clone()).unwrap();
        assert_eq!(
            (project.name.as_str(), project.key.as_str(), project.icon.as_str(), project.color.as_str()),
            ("Garden", "GRD", "leaf", "green")
        );
        assert_eq!(project.theme_colors, vec!["#AABBCC".to_string(), "#112233".to_string()]);
        assert_eq!((project.theme_mode, project.theme_intensity, project.theme_grain), (ThemeMode::Dark, 100, 0));
        assert_eq!(store.lanes(project.id.clone()).unwrap().len(), store.lanes(first.id.clone()).unwrap().len());

        // A taken key, a bad key, a bad theme, or no name is refused and creates nothing.
        let count = store.projects(true).unwrap().len();
        assert!(store.create_project_from(NewProject { name: "Other".into(), ..draft.clone() }).is_err());
        assert!(store.create_project_from(NewProject { key: "9X".into(), ..draft.clone() }).is_err());
        assert!(
            store
                .create_project_from(NewProject {
                    key: String::new(),
                    theme_colors: vec!["red".into()],
                    ..draft.clone()
                })
                .is_err()
        );
        assert!(
            store.create_project_from(NewProject { name: " ".into(), key: String::new(), ..draft.clone() }).is_err()
        );
        assert_eq!(store.projects(true).unwrap().len(), count);

        // An emoji is a fine icon and survives a round trip.
        let rocket = store
            .create_project_from(NewProject {
                name: "Rockets".into(),
                icon: "🚀".into(),
                key: String::new(),
                ..draft.clone()
            })
            .unwrap();
        assert_eq!(store.projects(false).unwrap().iter().find(|p| p.id == rocket.id).unwrap().icon, "🚀");

        // An empty key and color fall back to the defaults; an empty icon means no icon.
        let plain = store.create_project_from(NewProject::named("Garden".into())).unwrap();
        assert_eq!((plain.key.as_str(), plain.icon.as_str()), ("GAR", ""));
        assert!(!plain.color.is_empty());
    }

    #[test]
    fn removing_a_project_icon_leaves_none_and_survives_export() {
        let store = store();
        let mut project = store.create_project_from(NewProject::named("Garden".into())).unwrap();
        project.icon = String::new();
        assert_eq!(store.update_project(project.clone()).unwrap().icon, "");
        let exported = store.export_json().unwrap();
        store.import_json(exported, ImportMode::Replace).unwrap();
        assert_eq!(store.projects(false).unwrap().iter().find(|p| p.id == project.id).unwrap().icon, "");
    }

    #[test]
    fn pins_keep_their_order_and_go_with_their_items() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let other = store.create_project("Book".into()).unwrap();
        let todo = lane(&store, &project, TaskStatus::Todo);
        let task = store.create_task(todo.id.clone(), "Fix the header".into(), false).unwrap();
        let cycle = store
            .create_cycle(project.id.clone(), "Sprint 1".into(), "2026-12-01".into(), "2026-12-14".into())
            .unwrap();
        let module = store.create_module(project.id.clone(), "Launch".into(), String::new()).unwrap();

        let task_pin = store.pin_item(PinKind::Task, task.id.clone()).unwrap();
        assert_eq!(store.pin_item(PinKind::Task, task.id.clone()).unwrap().id, task_pin.id);
        store.pin_item(PinKind::Cycle, cycle.id.clone()).unwrap();
        let module_pin = store.pin_item(PinKind::Module, module.id.clone()).unwrap();
        assert!(store.pin_item(PinKind::Task, "missing".into()).is_err());
        assert_eq!(store.pins(other.id.clone()).unwrap(), vec![]);

        let kinds = |pins: Vec<Pin>| pins.into_iter().map(|pin| pin.kind).collect::<Vec<_>>();
        assert_eq!(kinds(store.pins(project.id.clone()).unwrap()), [PinKind::Task, PinKind::Cycle, PinKind::Module]);
        assert_eq!(
            kinds(store.move_pin(module_pin.id.clone(), 0).unwrap()),
            [PinKind::Module, PinKind::Task, PinKind::Cycle]
        );

        store.unpin_item(PinKind::Cycle, cycle.id.clone()).unwrap();
        store.delete_task(task.id.clone()).unwrap();
        assert_eq!(kinds(store.pins(project.id.clone()).unwrap()), [PinKind::Module]);

        // Pins travel in the export file and land back in place.
        let json = store.export_json().unwrap();
        let copy = ProjectStore::open(IN_MEMORY.into()).unwrap();
        copy.import_json(json, ImportMode::Replace).unwrap();
        assert_eq!(copy.pins(project.id.clone()).unwrap(), store.pins(project.id.clone()).unwrap());
        store.delete_module(module.id.clone()).unwrap();
        assert!(store.pins(project.id.clone()).unwrap().is_empty());
    }

    #[test]
    fn task_history_lists_each_change_newest_first() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let todo = lane(&store, &project, TaskStatus::Todo);
        let doing = lane(&store, &project, TaskStatus::Doing);
        let label = store.create_label(project.id.clone(), "Bug".into(), "red".into()).unwrap();
        let task = store.create_task(todo.id.clone(), "Fix header".into(), false).unwrap();

        store
            .update_task(TaskItem { title: "Fix the header".into(), priority: Priority::High, ..task.clone() })
            .unwrap();
        store.move_task(task.id.clone(), doing.id.clone(), 0).unwrap();
        store.move_task(task.id.clone(), doing.id.clone(), 0).unwrap();
        store.set_task_labels(task.id.clone(), vec![label.id.clone()]).unwrap();
        let unchanged = store.tasks(project.id.clone()).unwrap().into_iter().find(|t| t.id == task.id).unwrap();
        store.update_task(unchanged).unwrap();

        let history = store.task_history(task.id.clone()).unwrap();
        let rows: Vec<(String, String, String)> =
            history.iter().map(|c| (c.field.clone(), c.old_value.clone(), c.new_value.clone())).collect();
        let row = |f: &str, o: &str, n: &str| (f.to_string(), o.to_string(), n.to_string());
        let mut expected = [
            row("created", "", &todo.name),
            row("title", "Fix header", "Fix the header"),
            row("priority", "No priority", "High"),
            row("status", &todo.name, &doing.name),
            row("labels", "", "Bug"),
        ];
        expected.reverse();
        // Same-millisecond entries keep their order; the newest comes first.
        assert_eq!(rows.len(), expected.len());
        assert_eq!(rows.first(), expected.first());
        assert!(expected.iter().all(|e| rows.contains(e)));

        // History travels in the export file and goes with the task.
        let copy = ProjectStore::open(IN_MEMORY.into()).unwrap();
        copy.import_json(store.export_json().unwrap(), ImportMode::Replace).unwrap();
        assert_eq!(copy.task_history(task.id.clone()).unwrap(), history);
        store.delete_task(task.id.clone()).unwrap();
        assert!(store.task_history(task.id.clone()).unwrap().is_empty());
    }

    #[test]
    fn archived_tasks_leave_the_board_and_come_back() {
        let store = store();
        let project = store.create_project("Website".into()).unwrap();
        let todo = lane(&store, &project, TaskStatus::Todo);
        let task = store.create_task(todo.id.clone(), "Old idea".into(), false).unwrap();
        store.create_task(todo.id.clone(), "Keep".into(), false).unwrap();
        store.pin_item(PinKind::Task, task.id.clone()).unwrap();

        let archived = store.archive_task(task.id.clone()).unwrap();
        assert!(archived.archived_at.is_some());
        assert_eq!(store.archive_task(task.id.clone()).unwrap().archived_at, archived.archived_at);
        let titles = |tasks: Vec<TaskItem>| tasks.into_iter().map(|t| t.title).collect::<Vec<_>>();
        assert_eq!(titles(store.tasks(project.id.clone()).unwrap()), ["Keep"]);
        assert_eq!(titles(store.archived_tasks(project.id.clone()).unwrap()), ["Old idea"]);
        assert!(store.search("old idea".into(), 10).unwrap().tasks.is_empty());
        assert!(store.pins(project.id.clone()).unwrap().is_empty());

        // Archived tasks travel in the export file.
        let copy = ProjectStore::open(IN_MEMORY.into()).unwrap();
        copy.import_json(store.export_json().unwrap(), ImportMode::Replace).unwrap();
        assert_eq!(titles(copy.archived_tasks(project.id.clone()).unwrap()), ["Old idea"]);

        let restored = store.restore_task(task.id.clone()).unwrap();
        assert_eq!((restored.archived_at, restored.lane_id.clone()), (None, todo.id.clone()));
        assert_eq!(titles(store.tasks(project.id.clone()).unwrap()), ["Old idea", "Keep"]);
        let fields: Vec<String> = store.task_history(task.id.clone()).unwrap().into_iter().map(|c| c.field).collect();
        assert_eq!(&fields[..2], ["restored", "archived"]);
    }
}
