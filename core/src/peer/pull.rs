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

pub(crate) fn apply(
    c: &Connection,
    id: &str,
    at: i64,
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
    let tick = at.saturating_mul(1000).max(1);
    // New membership and definition cells have no predecessor on this device.
    c.execute("UPDATE peer_cell SET tick=?1 WHERE seq>?2 AND tbl!='task_change'", params![tick, start])?;
    let mut stamp=c.prepare_cached("UPDATE peer_cell SET tick=max(?4,?5+1),
        observation=CASE WHEN tbl='task' AND f IN ('title','notes','lane_id','module_id') THEN
        json_object('at',?6,'writer',writer,'tick',max(?4,?5+1),'before',json(?7),'parent_tick',?5,'parent_writer',?8) END
        WHERE tbl=?1 AND k=?2 AND f=?3 AND seq>?9")?;
    for (table, key, field, old, parent_tick, parent_writer) in fields {
        stamp.execute(params![table, key, field, tick, parent_tick, at, old, parent_writer, start])?;
    }
    c.execute("UPDATE peer_clock SET tick=max(tick,?1)", [tick])?;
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
    if local.value == o.before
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
    let identity = serde_json::to_vec(&(key, &incoming.field, loser.tick, &loser.writer, winner.tick, &winner.writer))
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
