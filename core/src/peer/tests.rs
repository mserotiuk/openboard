use super::*;
use crate::{ImportMode, TaskStatus};
use std::sync::Arc;

fn fresh() -> Arc<ProjectStore> {
    ProjectStore::open(":memory:".into()).unwrap()
}

pub(crate) fn send(a: &ProjectStore, b: &ProjectStore) {
    let source = a.peer_device_id().unwrap();
    let cursor = b.peer_cursor(source.clone()).unwrap();
    let batch = a.peer_changes_since(cursor).unwrap();
    b.peer_apply(source.clone(), batch.clone()).unwrap();
    let after = b.peer_revision().unwrap();
    b.peer_apply(source, batch).unwrap();
    assert_eq!(b.peer_revision().unwrap(), after);
}

#[test]
fn three_stores_merge_edits_forward_deletions_and_ignore_a_late_batch() {
    let stores = [fresh(), fresh(), fresh()];
    let a = &stores[0];
    let project = a.create_project("Offline".into()).unwrap();
    let lane = a.lanes(project.id.clone()).unwrap()[0].id.clone();
    let task = a.create_task(lane, "One".into(), false).unwrap();
    send(a, &stores[1]);
    send(&stores[1], &stores[2]);
    for (i, s) in stores.iter().enumerate() {
        let mut edited = s.tasks(project.id.clone()).unwrap().remove(0);
        match i {
            0 => edited.title = "Mac title".into(),
            1 => edited.notes = "Phone notes".into(),
            _ => {
                s.set_task_status(task.id.clone(), TaskStatus::Done).unwrap();
                continue;
            }
        }
        s.update_task(edited).unwrap();
    }
    let mut seed = 42u32;
    for _ in 0..24 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let i = (seed as usize >> 8) % 3;
        let j = (i + 1 + seed as usize % 2) % 3;
        send(&stores[i], &stores[j]);
    }
    for s in &stores {
        let t = s.tasks(project.id.clone()).unwrap().remove(0);
        assert_eq!((t.title.as_str(), t.notes.as_str(), t.status), ("Mac title", "Phone notes", TaskStatus::Done));
        assert_eq!(s.task_history(task.id.clone()).unwrap().len(), a.task_history(task.id.clone()).unwrap().len());
    }
    let old = stores[2].peer_changes_since(0).unwrap();
    a.delete_task(task.id.clone()).unwrap();
    send(a, &stores[1]);
    send(&stores[1], &stores[2]);
    a.peer_apply(stores[2].peer_device_id().unwrap(), old).unwrap();
    for s in stores {
        assert!(s.tasks(project.id.clone()).unwrap().is_empty());
    }
}

#[test]
fn import_and_future_clock_are_forwarded() {
    let (a, b) = (fresh(), fresh());
    a.import_json(include_str!("../../../samples/sample-data.json").into(), ImportMode::Replace).unwrap();
    a.connection().execute("UPDATE peer_clock SET tick=tick+86400000000", []).unwrap();
    let p = a.projects(false).unwrap().remove(0);
    a.rename_project(p.id.clone(), "Future".into()).unwrap();
    send(&a, &b);
    b.rename_project(p.id.clone(), "After observing future".into()).unwrap();
    send(&b, &a);
    assert_eq!(a.projects(false).unwrap()[0].name, "After observing future");
    assert_eq!(a.tasks(p.id.clone()).unwrap().len(), b.tasks(p.id).unwrap().len());
}

#[test]
fn seeded_offline_actions_converge_for_every_exported_collection() {
    let stores = [fresh(), fresh(), fresh()];
    let a = &stores[0];
    a.import_json(include_str!("../../../samples/sample-data.json").into(), ImportMode::Replace).unwrap();
    let p = a.projects(false).unwrap().remove(0).id;
    let label = a.create_label(p.clone(), "Peer label".into(), "blue".into()).unwrap();
    let module = a.create_module(p.clone(), "Peer module".into(), "".into()).unwrap();
    send(a, &stores[1]);
    send(a, &stores[2]);
    let mut random = 91u32;
    for round in 0..60 {
        random = random.wrapping_mul(1664525).wrapping_add(1013904223);
        let i = ((random >> 16) % 3) as usize;
        let s = &stores[i];
        let tasks = s.tasks(p.clone()).unwrap();
        let lane = s.lanes(p.clone()).unwrap()[1].id.clone();
        let Some(mut item) = tasks.get((random as usize >> 8) % tasks.len().max(1)).cloned() else {
            s.create_task(lane, format!("Offline {round}"), false).unwrap();
            continue;
        };
        match (random >> 12) % 10 {
            0 => {
                s.archive_task(item.id).unwrap();
            }
            1 => {
                s.delete_task(item.id).unwrap();
            }
            2 => {
                s.set_task_labels(item.id, vec![label.id.clone()]).unwrap();
            }
            3 => {
                item.module_id = Some(module.id.clone());
                s.update_task(item).unwrap();
            }
            4 => {
                s.set_task_status(item.id, TaskStatus::Doing).unwrap();
            }
            5 => {
                s.create_task(lane, format!("Offline {round}"), false).unwrap();
            }
            6 => {
                s.import_json(s.export_project_json(p.clone()).unwrap(), ImportMode::Merge).unwrap();
            }
            7 => {
                s.rename_project(p.clone(), format!("Workspace {round}")).unwrap();
            }
            _ => send(s, &stores[(i + 1) % 3]),
        }
    }
    for i in [0, 1, 2, 0, 1, 2] {
        send(&stores[i], &stores[(i + 1) % 3]);
    }
    fn normalized(s: &ProjectStore) -> serde_json::Value {
        let mut f: serde_json::Value = serde_json::from_str(&s.export_json().unwrap()).unwrap();
        f.as_object_mut().unwrap().remove("exported_at");
        for value in f.as_object_mut().unwrap().values_mut() {
            if let Some(items) = value.as_array_mut() {
                items.sort_by_cached_key(|v| v.to_string());
            }
        }
        f
    }
    assert_eq!(normalized(a), normalized(&stores[1]));
    assert_eq!(normalized(a), normalized(&stores[2]));
}

#[test]
fn history_already_sent_is_append_only_and_a_later_field_edit_cannot_resurrect_a_task() {
    let (a, b) = (fresh(), fresh());
    let p = a.create_project("History".into()).unwrap();
    let t = a.create_task(a.lanes(p.id.clone()).unwrap()[1].id.clone(), "Initial".into(), false).unwrap();
    let mut first = t.clone();
    first.title = "First edit".into();
    a.update_task(first.clone()).unwrap();
    send(&a, &b);
    let mut second = first;
    second.title = "Second edit".into();
    b.update_task(second).unwrap();
    send(&b, &a);
    assert_eq!(a.task_history(t.id.clone()).unwrap().iter().filter(|c| c.field == "title").count(), 2);
    a.delete_task(t.id.clone()).unwrap();
    let mut late = b.tasks(p.id.clone()).unwrap().remove(0);
    late.notes = "After delete".into();
    b.update_task(late).unwrap();
    send(&b, &a);
    send(&a, &b);
    assert!(a.tasks(p.id.clone()).unwrap().is_empty());
    assert!(b.tasks(p.id).unwrap().is_empty());
}

#[test]
fn offline_creation_keeps_display_numbers_after_exchange_and_delete() {
    let (a, b) = (fresh(), fresh());
    let p = a.create_project("Numbers".into()).unwrap();
    let lane = a.lanes(p.id.clone()).unwrap()[1].id.clone();
    send(&a, &b);
    let first = a.create_task(lane.clone(), "Mac".into(), false).unwrap();
    let other = b.create_task(lane.clone(), "Phone".into(), false).unwrap();
    assert_ne!(first.number, other.number);
    send(&b, &a);
    send(&a, &b);
    assert_eq!(a.tasks(p.id.clone()).unwrap().iter().find(|t| t.id == other.id).unwrap().number, other.number);
    b.delete_task(other.id).unwrap();
    assert!(b.create_task(lane.clone(), "Next phone".into(), false).unwrap().number > other.number);
    assert_eq!(a.create_task(lane, "Next Mac".into(), false).unwrap().number, first.number + 1);
}

#[test]
fn task_created_in_a_concurrently_deleted_lane_stays_visible() {
    let (a, b) = (fresh(), fresh());
    let p = a.create_project("Lanes".into()).unwrap();
    let fallback = a.lanes(p.id.clone()).unwrap()[1].id.clone();
    let lane = a.create_lane(p.id.clone(), "Review".into(), TaskStatus::Todo).unwrap();
    send(&a, &b);
    a.delete_lane(lane.id.clone(), fallback.clone()).unwrap();
    let task = b.create_task(lane.id, "Offline".into(), false).unwrap();
    send(&b, &a);
    send(&a, &b);
    for s in [&a, &b] {
        let t = s.tasks(p.id.clone()).unwrap().remove(0);
        assert_eq!(t.id, task.id);
        assert_eq!(t.lane_id, fallback);
    }
}

#[test]
fn c_bridge_exchanges_the_same_batches_as_swift() {
    use serde_json::json;
    let (a, b) = (fresh(), fresh());
    a.create_project("Bridge".into()).unwrap();
    let id = crate::ffi::call(&a, "peer_device_id", &json!({}))["ok"].clone();
    let batch = crate::ffi::call(&a, "peer_changes_since", &json!({"cursor":0}))["ok"].clone();
    let applied = crate::ffi::call(&b, "peer_apply", &json!({"source":id,"batch":batch}));
    assert!(applied["ok"].as_i64().unwrap() > 0);
    assert_eq!(applied, crate::ffi::call(&b, "peer_cursor", &json!({"source":id})));
    assert_eq!(b.projects(false).unwrap()[0].name, "Bridge");
}
