//! The C ABI the Windows app (C#, `windows/src/OpenBoard.Core/Native.cs`) uses to reach the store.
//!
//! The Swift app goes through UniFFI. C# has no UniFFI generator that keeps up with it, so this is a
//! small, fixed C surface instead, with JSON as the wire format: every model already serializes with
//! serde, so a new store method needs one line in [`dispatch`] and nothing else changes shape.
//!
//! Safety rules, kept by every function here:
//! - No panic crosses the boundary: each entry point runs inside `catch_unwind` and reports a panic
//!   as an error value.
//! - Null pointers and strings that aren't UTF-8 are errors, never undefined behavior.
//! - Strings returned to the caller are owned by Rust and must go back through [`ob_string_free`];
//!   a store handle from [`ob_store_open`] goes back through [`ob_store_close`], once.
//!
//! A call answers `{"ok": <value>}` or `{"error": {"kind": "...", "message": "..."}}`. Kinds are
//! `storage`, `not_found`, `invalid_input`, `import` (the [`CoreError`] cases), and `bad_call` for a
//! method or argument the bridge doesn't know.

use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::error::CoreError;
use crate::model::{Cycle, Module, NewProject, PinKind, Project, TaskItem, TaskLabel, TaskStatus};
use crate::store::ProjectStore;
use crate::transfer::ImportMode;

/// Bumped when a function here changes signature or a call changes meaning.
pub const ABI_VERSION: u32 = 1;

/// An open store, as the caller holds it.
pub struct StoreHandle {
    store: Arc<ProjectStore>,
}

#[unsafe(no_mangle)]
pub extern "C" fn ob_abi_version() -> u32 {
    ABI_VERSION
}

/// Opens or creates the store at `path`. Returns null and sets `*error` (when `error` isn't null) to
/// an owned message on failure.
///
/// # Safety
/// `path` must be null or a NUL-terminated string; `error` must be null or point to writable memory
/// for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ob_store_open(path: *const c_char, error: *mut *mut c_char) -> *mut StoreHandle {
    let opened = catch_unwind(|| {
        // SAFETY: the caller passes null or a NUL-terminated string.
        let path = unsafe { text(path) }.map_err(|message| CoreError::InvalidInput { message })?;
        ProjectStore::open(path)
    });
    let failure = match opened {
        Ok(Ok(store)) => return Box::into_raw(Box::new(StoreHandle { store })),
        Ok(Err(error)) => error.to_string(),
        Err(_) => "The store panicked while opening.".to_string(),
    };
    if !error.is_null() {
        // SAFETY: the caller passes null or a pointer to writable memory for one pointer.
        unsafe { *error = owned(failure) };
    }
    std::ptr::null_mut()
}

/// Closes a store from [`ob_store_open`]. Null is ignored.
///
/// # Safety
/// `handle` must be null or a handle from [`ob_store_open`] that hasn't been closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ob_store_close(handle: *mut StoreHandle) {
    if !handle.is_null() {
        // SAFETY: the handle came from `Box::into_raw` in `ob_store_open` and is closed once.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(handle) })));
    }
}

/// Runs one store method with JSON arguments (an object, or null for none) and returns the JSON
/// answer described in the module docs. Never returns null.
///
/// # Safety
/// `handle` must be null or a live handle from [`ob_store_open`]; `method` and `arguments` must be
/// null or NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ob_store_call(
    handle: *const StoreHandle,
    method: *const c_char,
    arguments: *const c_char,
) -> *mut c_char {
    let answer = catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return bad_call("The store is not open.");
        }
        // SAFETY: a non-null handle is live, per the contract above.
        let store = unsafe { &(*handle).store };
        // SAFETY: the caller passes null or NUL-terminated strings.
        let (method, arguments) = match unsafe { (text(method), optional_text(arguments)) } {
            (Ok(method), Ok(arguments)) => (method, arguments),
            (Err(message), _) | (_, Err(message)) => return bad_call(&message),
        };
        let arguments = match arguments.map(|raw| serde_json::from_str::<Value>(&raw)).transpose() {
            Ok(value) => value.unwrap_or(Value::Null),
            Err(error) => return bad_call(&format!("The arguments are not JSON: {error}")),
        };
        call(store, &method, &arguments)
    }))
    .unwrap_or_else(|_| json!({ "error": { "kind": "panic", "message": "The store panicked." } }));
    owned(answer.to_string())
}

/// Frees a string this library returned. Null is ignored.
///
/// # Safety
/// `value` must be null or a string from this library that hasn't been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ob_string_free(value: *mut c_char) {
    if !value.is_null() {
        // SAFETY: the string came from `CString::into_raw` in `owned` and is freed once.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { CString::from_raw(value) })));
    }
}

/// The store the app and the `openboard` command use when no other is given, for this platform.
#[unsafe(no_mangle)]
pub extern "C" fn ob_default_store_path() -> *mut c_char {
    owned(crate::cli::default_store_path().to_string_lossy().into_owned())
}

/// Copies data kept under the app's previous name next to `path` when there is no store there yet.
/// Returns 1 when it copied, 0 otherwise (including on any error).
///
/// # Safety
/// `path` must be null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ob_adopt_previous_data(path: *const c_char) -> i32 {
    catch_unwind(|| {
        // SAFETY: the caller passes null or a NUL-terminated string.
        match unsafe { text(path) } {
            Ok(path) => i32::from(crate::previous::adopt_data(std::path::Path::new(&path)).unwrap_or(false)),
            Err(_) => 0,
        }
    })
    .unwrap_or(0)
}

/// The agent guide (`openboard help`), for the app's Help menu.
#[unsafe(no_mangle)]
pub extern "C" fn ob_guide() -> *mut c_char {
    owned(crate::agent::guide().to_string())
}

/// Runs `method` on `store`: the same answer [`ob_store_call`] returns, as a value.
pub fn call(store: &Arc<ProjectStore>, method: &str, arguments: &Value) -> Value {
    match dispatch(store, method, arguments) {
        Ok(Ok(value)) => json!({ "ok": value }),
        Ok(Err(error)) => {
            let kind = match &error {
                CoreError::Storage { .. } => "storage",
                CoreError::NotFound { .. } => "not_found",
                CoreError::InvalidInput { .. } => "invalid_input",
                CoreError::Import { .. } => "import",
            };
            json!({ "error": { "kind": kind, "message": error.to_string() } })
        }
        Err(message) => bad_call(&message),
    }
}

/// The outer `Result` is a bad call (unknown method, missing or malformed argument); the inner one is
/// the store's own answer.
fn dispatch(store: &ProjectStore, method: &str, args: &Value) -> Result<Result<Value, CoreError>, String> {
    let a = Args(args);
    Ok(match method {
        "peer_device_id" => to_json(store.peer_device_id()),
        "peer_cursor" => to_json(store.peer_cursor(a.get("source")?)),
        "peer_revision" => to_json(store.peer_revision()),
        "peer_changes_since" => to_json(store.peer_changes_since(a.get("cursor")?)),
        "peer_apply" => to_json(store.peer_apply(a.get("source")?, a.get("batch")?)),
        "projects" => to_json(store.projects(a.get("include_archived")?)),
        "create_project" => to_json(store.create_project(a.get("name")?)),
        "create_project_from" => to_json(store.create_project_from(a.get::<NewProject>("draft")?)),
        "suggest_project_key" => to_json(store.suggest_project_key(a.get("name")?)),
        "rename_project" => to_json(store.rename_project(a.get("id")?, a.get("name")?)),
        "update_project" => to_json(store.update_project(a.get::<Project>("project")?)),
        "move_project" => to_json(store.move_project(a.get("id")?, a.get("index")?)),
        "set_project_archived" => to_json(store.set_project_archived(a.get("id")?, a.get("archived")?)),
        "delete_project" => to_json(store.delete_project(a.get("id")?)),

        "labels" => to_json(store.labels(a.get("project_id")?)),
        "create_label" => to_json(store.create_label(a.get("project_id")?, a.get("name")?, a.get("color")?)),
        "update_label" => to_json(store.update_label(a.get::<TaskLabel>("label")?)),
        "delete_label" => to_json(store.delete_label(a.get("id")?)),
        "set_task_labels" => to_json(store.set_task_labels(a.get("task_id")?, a.get("label_ids")?)),

        "lanes" => to_json(store.lanes(a.get("project_id")?)),
        "create_lane" => {
            to_json(store.create_lane(a.get("project_id")?, a.get("name")?, a.get::<TaskStatus>("status")?))
        }
        "rename_lane" => to_json(store.rename_lane(a.get("id")?, a.get("name")?)),
        "set_lane_status" => to_json(store.set_lane_status(a.get("id")?, a.get::<TaskStatus>("status")?)),
        "move_lane" => to_json(store.move_lane(a.get("id")?, a.get("index")?)),
        "delete_lane" => to_json(store.delete_lane(a.get("id")?, a.get("move_tasks_to")?)),

        "tasks" => to_json(store.tasks(a.get("project_id")?)),
        "create_task" => to_json(store.create_task(a.get("lane_id")?, a.get("title")?, a.get("at_top")?)),
        "update_task" => to_json(store.update_task(a.get::<TaskItem>("task")?)),
        "update_task_from" => to_json(store.update_task_from(a.get("original")?, a.get("task")?)),
        "move_task" => to_json(store.move_task(a.get("id")?, a.get("lane_id")?, a.get("index")?)),
        "set_task_status" => to_json(store.set_task_status(a.get("id")?, a.get::<TaskStatus>("status")?)),
        "delete_task" => to_json(store.delete_task(a.get("id")?)),
        "archive_task" => to_json(store.archive_task(a.get("id")?)),
        "restore_task" => to_json(store.restore_task(a.get("id")?)),
        "archived_tasks" => to_json(store.archived_tasks(a.get("project_id")?)),
        "task_history" => to_json(store.task_history(a.get("task_id")?)),
        "github_repos" => to_json(store.github_repos(a.get("project_id")?)),
        "link_github_repo" => {
            to_json(store.link_github_repo(a.get("project_id")?, a.get("repo")?, a.get("make_default")?))
        }
        "set_default_github_repo" => to_json(store.set_default_github_repo(a.get("project_id")?, a.get("repo")?)),
        "unlink_github_repo" => to_json(store.unlink_github_repo(a.get("project_id")?, a.get("repo")?)),
        "github_task" => to_json(store.github_task(a.get("task_id")?)),
        "set_task_github_repo" => to_json(store.set_task_github_repo(a.get("task_id")?, a.get("repo")?)),
        "sync_github" => to_json(store.sync_github(a.get("project_id")?)),

        "search" => to_json(store.search(a.get("query")?, a.get("limit")?)),
        "search_tasks" => to_json(store.search_tasks(a.get("query")?, a.get("limit")?)),

        "cycles" => to_json(store.cycles(a.get("project_id")?)),
        "create_cycle" => {
            to_json(store.create_cycle(a.get("project_id")?, a.get("name")?, a.get("start_date")?, a.get("end_date")?))
        }
        "update_cycle" => to_json(store.update_cycle(a.get::<Cycle>("cycle")?)),
        "delete_cycle" => to_json(store.delete_cycle(a.get("id")?)),

        "modules" => to_json(store.modules(a.get("project_id")?)),
        "create_module" => to_json(store.create_module(a.get("project_id")?, a.get("name")?, a.get("description")?)),
        "update_module" => to_json(store.update_module(a.get::<Module>("module")?)),
        "delete_module" => to_json(store.delete_module(a.get("id")?)),

        "pins" => to_json(store.pins(a.get("project_id")?)),
        "pin_item" => to_json(store.pin_item(a.get::<PinKind>("kind")?, a.get("item_id")?)),
        "unpin_item" => to_json(store.unpin_item(a.get::<PinKind>("kind")?, a.get("item_id")?)),
        "move_pin" => to_json(store.move_pin(a.get("id")?, a.get("index")?)),

        "data_version" => to_json(store.data_version()),
        "export_json" => to_json(store.export_json()),
        "export_project_json" => to_json(store.export_project_json(a.get("project_id")?)),
        "import_json" => to_json(store.import_json(a.get("json")?, a.get::<ImportMode>("mode")?)),
        _ => return Err(format!("Unknown store method '{method}'.")),
    })
}

struct Args<'a>(&'a Value);

impl Args<'_> {
    fn get<T: DeserializeOwned>(&self, name: &str) -> Result<T, String> {
        let value = self.0.get(name).ok_or_else(|| format!("Missing argument '{name}'."))?;
        serde_json::from_value(value.clone()).map_err(|error| format!("Argument '{name}': {error}"))
    }
}

fn to_json<T: serde::Serialize>(result: Result<T, CoreError>) -> Result<Value, CoreError> {
    result.and_then(|value| {
        serde_json::to_value(value).map_err(|error| CoreError::Storage { message: error.to_string() })
    })
}

fn bad_call(message: &str) -> Value {
    json!({ "error": { "kind": "bad_call", "message": message } })
}

/// A C string handed to the caller; NUL bytes inside (impossible in JSON, possible in a path) are dropped.
fn owned(value: String) -> *mut c_char {
    let value = CString::new(value).unwrap_or_else(|error| {
        let mut bytes = error.into_vec();
        bytes.retain(|byte| *byte != 0);
        CString::new(bytes).unwrap_or_default()
    });
    value.into_raw()
}

/// # Safety
/// `value` must be null or a NUL-terminated string.
unsafe fn text(value: *const c_char) -> Result<String, String> {
    // SAFETY: forwarded from the caller.
    unsafe { optional_text(value) }?.ok_or_else(|| "A required string was null.".to_string())
}

/// # Safety
/// `value` must be null or a NUL-terminated string.
unsafe fn optional_text(value: *const c_char) -> Result<Option<String>, String> {
    if value.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller passes a NUL-terminated string.
    let value = unsafe { CStr::from_ptr(value) };
    value.to_str().map(|text| Some(text.to_string())).map_err(|_| "A string was not UTF-8.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::IN_MEMORY;

    fn store() -> Arc<ProjectStore> {
        ProjectStore::open(IN_MEMORY.to_string()).unwrap()
    }

    fn ok(answer: Value) -> Value {
        assert!(answer.get("error").is_none(), "unexpected error: {answer}");
        answer["ok"].clone()
    }

    #[test]
    fn runs_store_methods_with_json_arguments() {
        let store = store();
        let project = ok(call(&store, "create_project", &json!({ "name": "Personal Website" })));
        assert_eq!(project["key"], "PW");
        let project_id = project["id"].as_str().unwrap();

        let lanes = ok(call(&store, "lanes", &json!({ "project_id": project_id })));
        let statuses: Vec<_> = lanes.as_array().unwrap().iter().map(|lane| lane["status"].clone()).collect();
        assert_eq!(statuses, [json!("backlog"), json!("todo"), json!("doing"), json!("done")]);

        let todo = lanes[1]["id"].as_str().unwrap();
        let mut task = ok(call(&store, "create_task", &json!({ "lane_id": todo, "title": "Write", "at_top": false })));
        assert_eq!(task["priority"], "none");
        task["priority"] = json!("high");
        task["due_date"] = json!("2026-12-01");
        let saved = ok(call(&store, "update_task", &json!({ "task": task })));
        assert_eq!(saved["priority"], "high");
        assert_eq!(saved["due_date"], "2026-12-01");

        let found = ok(call(&store, "search", &json!({ "query": "write", "limit": 10 })));
        assert_eq!(found["tasks"].as_array().unwrap().len(), 1);

        let history = ok(call(&store, "task_history", &json!({ "task_id": saved["id"] })));
        assert!(history.as_array().unwrap().iter().any(|change| change["field"] == "priority"));

        let exported = ok(call(&store, "export_json", &Value::Null));
        let fresh = self::store();
        let summary = ok(call(&fresh, "import_json", &json!({ "json": exported, "mode": "replace" })));
        assert_eq!(summary, json!({ "projects": 1, "tasks": 1 }));
    }

    #[test]
    fn exposes_github_reads_and_sync_without_requiring_gh_for_an_unlinked_store() {
        let store = store();
        let project = store.create_project("GitHub".into()).unwrap();
        assert_eq!(ok(call(&store, "github_repos", &json!({"project_id": project.id}))), json!([]));
        assert_eq!(ok(call(&store, "sync_github", &json!({"project_id": project.id}))), json!([]));
        assert_eq!(
            call(&store, "unlink_github_repo", &json!({"project_id": project.id, "repo": "owner/name"}))["error"]["kind"],
            "invalid_input"
        );
    }

    #[test]
    fn creates_a_project_from_a_draft() {
        let store = store();
        let draft = json!({
            "name": "Apartment Move", "key": "", "icon": "house.fill", "color": "",
            "theme_colors": ["#f2a65a"], "theme_mode": "dark", "theme_intensity": 60, "theme_grain": 10
        });
        let project = ok(call(&store, "create_project_from", &json!({ "draft": draft })));
        assert_eq!(project["key"], "AM");
        assert_eq!(project["theme_colors"], json!(["#F2A65A"]));
        assert_eq!(project["theme_mode"], "dark");
    }

    #[test]
    fn reports_store_errors_by_kind() {
        let store = store();
        let answer = call(&store, "delete_task", &json!({ "id": "missing" }));
        assert_eq!(answer["error"]["kind"], "not_found");
        let answer = call(&store, "create_project", &json!({ "name": "  " }));
        assert_eq!(answer["error"]["kind"], "invalid_input");
    }

    #[test]
    fn refuses_unknown_methods_and_bad_arguments() {
        let store = store();
        assert_eq!(call(&store, "drop_everything", &Value::Null)["error"]["kind"], "bad_call");
        assert_eq!(call(&store, "lanes", &json!({}))["error"]["kind"], "bad_call");
        assert_eq!(
            call(&store, "move_task", &json!({ "id": "x", "lane_id": "y", "index": -1 }))["error"]["kind"],
            "bad_call"
        );
    }

    #[test]
    fn the_c_functions_round_trip_and_survive_bad_pointers() {
        unsafe {
            let path = CString::new(IN_MEMORY).unwrap();
            let mut error = std::ptr::null_mut();
            let handle = ob_store_open(path.as_ptr(), &mut error);
            assert!(!handle.is_null());
            assert!(error.is_null());

            let method = CString::new("create_project").unwrap();
            let args = CString::new(r#"{"name":"Reading List"}"#).unwrap();
            let answer = ob_store_call(handle, method.as_ptr(), args.as_ptr());
            let text = CStr::from_ptr(answer).to_str().unwrap().to_string();
            ob_string_free(answer);
            assert!(text.contains(r#""key":"RL""#), "{text}");

            let answer = ob_store_call(handle, std::ptr::null(), std::ptr::null());
            assert!(CStr::from_ptr(answer).to_str().unwrap().contains("bad_call"));
            ob_string_free(answer);

            let answer = ob_store_call(std::ptr::null(), method.as_ptr(), args.as_ptr());
            assert!(CStr::from_ptr(answer).to_str().unwrap().contains("not open"));
            ob_string_free(answer);

            let bad = CString::new("{not json").unwrap();
            let answer = ob_store_call(handle, method.as_ptr(), bad.as_ptr());
            assert!(CStr::from_ptr(answer).to_str().unwrap().contains("not JSON"));
            ob_string_free(answer);

            ob_store_close(handle);
            ob_store_close(std::ptr::null_mut());
            ob_string_free(std::ptr::null_mut());

            let handle = ob_store_open(std::ptr::null(), &mut error);
            assert!(handle.is_null());
            assert!(!error.is_null());
            ob_string_free(error);
            assert_eq!(ob_abi_version(), ABI_VERSION);
        }
    }
}
