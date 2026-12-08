//! A GitHub read observes an upstream revision. Remember its predecessor on the
//! mapped task field so peer reconciliation can distinguish a fork from a replay.
use super::{Cell, invalid, revision};
use crate::CoreError;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Observation {
    at: i64,
    tick: i64,
    writer: String,
    before: Value,
    parent_tick: i64,
    parent_writer: String,
}

pub(crate) fn migrate(c: &Connection) -> Result<(), CoreError> {
    c.execute_batch("ALTER TABLE peer_cell ADD COLUMN observation TEXT DEFAULT NULL;")?;
    Ok(())
}

/// Stamp new cells (including label memberships and newly created definitions)
/// before applying the causal floor to fields with an existing predecessor.
pub(crate) fn stamp(c: &Connection, start: i64, revision_at: impl Fn(&str) -> i64) -> Result<(), CoreError> {
    let mut changed =
        c.prepare_cached("SELECT seq,tbl,f FROM peer_cell WHERE seq>?1 AND tbl NOT IN ('project','task_change')")?;
    let mut update = c.prepare_cached("UPDATE peer_cell SET tick=?2 WHERE seq=?1")?;
    let mut rows = changed.query([start])?;
    while let Some(row) = rows.next()? {
        let table: String = row.get(1)?;
        let field: String = row.get(2)?;
        let upstream = match table.as_str() {
            "label" | "task_label" => "labels",
            "module" => "module",
            "lane" => "status",
            _ => &field,
        };
        update.execute(params![row.get::<_, i64>(0)?, revision_at(upstream).saturating_mul(1000).max(1)])?;
    }
    Ok(())
}

/// A first import knows the upstream value but has no common field predecessor
/// until the originating device arrives. Preserve a competing value in History.
pub(crate) fn observe_import(c: &Connection, task: &str) -> Result<(), CoreError> {
    c.execute(
        "UPDATE peer_cell SET observation=json_object('at',tick/1000,'writer',writer,'tick',tick,
        'before',NULL,'parent_tick',0,'parent_writer','')
        WHERE tbl='task' AND k=json_array(?1) AND f IN ('title','notes','module_id')",
        [task],
    )?;
    Ok(())
}

pub(crate) fn apply(
    c: &Connection,
    id: &str,
    revision_at: impl Fn(&str) -> i64,
    write: impl FnOnce() -> Result<(), CoreError>,
) -> Result<(), CoreError> {
    // Capture only the affected task. Local edits keep the last observation on
    // UPDATE, including after a sequence of offline edits to the same field.
    let mut before = c.prepare_cached(
        "SELECT tbl,k,f,v,tick,writer FROM peer_cell
        WHERE (tbl='task' AND k=json_array(?1))
        OR (tbl='task_label' AND json_extract(k,'$[0]')=?1)
        OR (tbl='github_task' AND json_extract(k,'$[0]')=?1 AND f GLOB '*_at')",
    )?;
    let fields = before
        .query_map([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let start = revision(c)?;
    write()?;
    stamp(c, start, &revision_at)?;
    let mut stamp=c.prepare_cached("UPDATE peer_cell SET tick=max(?4,?5+1),
        observation=CASE WHEN tbl='task' AND f IN ('title','notes','lane_id','module_id') THEN
        json_object('at',?6,'writer',writer,'tick',max(?4,?5+1),'before',json(?7),'parent_tick',?5,'parent_writer',?8) END
        WHERE tbl=?1 AND k=?2 AND f=?3 AND seq>?9")?;
    for (table, key, field, old, parent_tick, parent_writer) in fields {
        let at = revision_at(if table == "task_label" { "labels" } else { &field });
        let tick = at.saturating_mul(1000).max(1);
        stamp.execute(params![table, key, field, tick, parent_tick, at, old, parent_writer, start])?;
    }
    c.execute(
        "UPDATE peer_clock SET tick=max(tick,coalesce((SELECT max(tick) FROM peer_cell WHERE seq>?1),0))",
        [start],
    )?;
    Ok(())
}

pub(super) struct Conflict {
    id: String,
    task: String,
    field: String,
    at: i64,
    loser: Value,
    winner: Value,
}

pub(super) fn conflict(c: &Connection, incoming: &Cell, key: &str) -> Result<Option<Conflict>, CoreError> {
    if incoming.table != "task" || !matches!(incoming.field.as_str(), "title" | "notes" | "lane_id" | "module_id") {
        return Ok(None);
    }
    let existing = c
        .query_row(
            "SELECT v,tick,writer,observation FROM peer_cell WHERE tbl='task' AND k=?1 AND f=?2",
            params![key, incoming.field],
            |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get::<_, Option<String>>(3)?)),
        )
        .optional()?;
    let Some((value, tick, writer, info)) = existing else { return Ok(None) };
    let current = Cell {
        table: "task".into(),
        key: incoming.key.clone(),
        field: incoming.field.clone(),
        value: serde_json::from_str(&value).map_err(invalid)?,
        tick,
        writer,
        observation: info.map(|v| serde_json::from_str(&v)).transpose().map_err(invalid)?,
    };
    if current.value == incoming.value {
        return Ok(None);
    }
    let upstream = |v: &Cell| v.observation.as_ref().is_some_and(|o| o.writer == v.writer && o.tick == v.tick);
    let (observed, local) = match (upstream(incoming), upstream(&current)) {
        (true, false) => (incoming, &current),
        (false, true) => (&current, incoming),
        _ => return Ok(None),
    };
    let o = observed.observation.as_ref().expect("identified upstream field");
    if (o.parent_tick > 0 && local.value == o.before && local.tick <= o.parent_tick)
        || (local.writer == o.parent_writer && local.tick <= o.parent_tick)
        || local
            .observation
            .as_ref()
            .is_some_and(|known| known.at > o.at || (known.at == o.at && known.before == o.before))
    {
        return Ok(None);
    }
    let (loser, winner) = if (local.tick, &local.writer) > (observed.tick, &observed.writer) {
        (observed, local)
    } else {
        (local, observed)
    };
    let identity = serde_json::to_vec(&(key, &incoming.field, o.at, &observed.value, local.tick, &local.writer))
        .map_err(invalid)?;
    Ok(Some(Conflict {
        id: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, &identity).to_string(),
        task: incoming.key[0].clone(),
        field: incoming.field.clone(),
        at: winner.tick / 1000,
        loser: loser.value.clone(),
        winner: winner.value.clone(),
    }))
}

impl Conflict {
    pub fn record(self, c: &Connection) -> Result<(), CoreError> {
        let display = |v: &Value| -> Result<String, CoreError> {
            let raw = v.as_str().unwrap_or("");
            let table = match self.field.as_str() {
                "lane_id" => "lane",
                "module_id" => "module",
                _ => return Ok(raw.into()),
            };
            Ok(c.query_row(&format!("SELECT name FROM {table} WHERE id=?1"), [raw], |r| r.get(0))
                .optional()?
                .unwrap_or_else(|| raw.into()))
        };
        let field = match self.field.as_str() {
            "lane_id" => "status",
            "module_id" => "module",
            name => name,
        };
        c.execute(
            "INSERT INTO task_change(event_id,task_id,at,field,old_value,new_value)
            SELECT ?1,id,?3,?4,?5,?6 FROM task WHERE id=?2 ON CONFLICT(event_id) DO NOTHING",
            params![
                self.id,
                self.task,
                self.at,
                format!("GitHub: {field} conflict"),
                display(&self.loser)?,
                display(&self.winner)?
            ],
        )?;
        Ok(())
    }
}
