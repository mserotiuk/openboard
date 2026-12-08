//! Versioned cells form the replicated state. Local SQLite triggers and remote apply
//! both publish winners into the same compact, monotonically numbered feed.
use crate::{CoreError, ProjectStore};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

mod projection;
pub(crate) mod pull;
mod schema;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) use schema::migrate;

#[derive(Debug, Serialize, Deserialize)]
struct Cell {
    table: String,
    key: Vec<String>,
    field: String,
    value: serde_json::Value,
    tick: i64,
    writer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observation: Option<pull::Observation>,
}

#[derive(Serialize, Deserialize)]
struct Batch {
    version: u8,
    source: String,
    from: i64,
    through: i64,
    cells: Vec<Cell>,
}

fn invalid(error: impl std::fmt::Display) -> CoreError {
    CoreError::invalid(format!("Invalid peer batch: {error}"))
}

fn revision(c: &Connection) -> Result<i64, CoreError> {
    Ok(c.query_row("SELECT COALESCE(MAX(seq),0) FROM peer_cell", [], |r| r.get(0))?)
}
fn device(c: &Connection) -> Result<String, CoreError> {
    Ok(c.query_row("SELECT device FROM peer_clock", [], |r| r.get(0))?)
}
fn cursor(c: &Connection, source: &str) -> Result<i64, CoreError> {
    Ok(c.query_row("SELECT COALESCE((SELECT through FROM peer_cursor WHERE source=?1),0)", [source], |r| r.get(0))?)
}

#[uniffi::export]
impl ProjectStore {
    pub fn peer_device_id(&self) -> Result<String, CoreError> {
        device(&self.connection())
    }
    pub fn peer_revision(&self) -> Result<i64, CoreError> {
        revision(&self.connection())
    }
    pub fn peer_cursor(&self, source: String) -> Result<i64, CoreError> {
        cursor(&self.connection(), &source)
    }

    pub fn peer_changes_since(&self, cursor: i64) -> Result<String, CoreError> {
        let mut c = self.connection();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let through = revision(&tx)?;
        if !(0..=through).contains(&cursor) {
            return Err(invalid("cursor outside this store"));
        }
        let mut cells = Vec::new();
        {
            let mut query =
                tx.prepare_cached("SELECT tbl,k,f,v,tick,writer,observation FROM peer_cell WHERE seq>?1 ORDER BY seq")?;
            let mut rows = query.query([cursor])?;
            while let Some(row) = rows.next()? {
                cells.push(Cell {
                    table: row.get(0)?,
                    key: serde_json::from_str(&row.get::<_, String>(1)?).map_err(invalid)?,
                    field: row.get(2)?,
                    value: serde_json::from_str(&row.get::<_, String>(3)?).map_err(invalid)?,
                    tick: row.get(4)?,
                    writer: row.get(5)?,
                    observation: row
                        .get::<_, Option<String>>(6)?
                        .map(|s| serde_json::from_str(&s))
                        .transpose()
                        .map_err(invalid)?,
                });
            }
        }
        let batch = Batch { version: 1, source: device(&tx)?, from: cursor, through, cells };
        tx.execute("UPDATE peer_clock SET published=?1 WHERE published<?1", [through])?;
        tx.commit()?;
        serde_json::to_string(&batch).map_err(invalid)
    }

    pub fn peer_apply(&self, source: String, batch: String) -> Result<i64, CoreError> {
        let _sync = self.github_lock()?;
        let b: Batch = serde_json::from_str(&batch).map_err(invalid)?;
        if b.version != 1
            || b.source != source
            || uuid::Uuid::parse_str(&source).is_err()
            || b.from < 0
            || b.through < b.from
        {
            return Err(invalid("version, sender or range"));
        }
        let mut c = self.connection();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if device(&tx)? == source {
            return Err(invalid("stores have the same device identity"));
        }
        let seen = cursor(&tx, &source)?;
        if b.through <= seen {
            return Ok(seen);
        }
        let mut conflicts = Vec::new();
        let mut changed = false;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO peer_cell(tbl,k,f,v,tick,writer,observation)
                SELECT ?1,?2,?3,?4,?5,?6,?7 WHERE NOT EXISTS(SELECT 1 FROM peer_cell
                WHERE tbl=?1 AND k=?2 AND f=?3 AND (tick,writer)>=(?5,?6))",
            )?;
            for cell in b.cells {
                let t = schema::TABLES.iter().find(|t| t.name == cell.table).ok_or_else(|| invalid("unknown table"))?;
                if cell.key.len() != t.keys.len()
                    || (cell.field != "alive" && !t.columns.contains(&cell.field.as_str()))
                    || cell.tick <= 0
                    || cell.tick >= i64::MAX / 2
                    || uuid::Uuid::parse_str(&cell.writer).is_err()
                    || !matches!(
                        cell.value,
                        serde_json::Value::String(_) | serde_json::Value::Number(_) | serde_json::Value::Null
                    )
                {
                    return Err(invalid("invalid cell"));
                }
                let key = serde_json::to_string(&cell.key).map_err(invalid)?;
                if let Some(conflict) = pull::conflict(&tx, &cell, &key)? {
                    conflicts.push(conflict);
                }
                changed |= insert.execute(params![
                    cell.table,
                    key,
                    cell.field,
                    cell.value.to_string(),
                    cell.tick,
                    cell.writer,
                    cell.observation.map(|o| serde_json::to_string(&o)).transpose().map_err(invalid)?
                ])? > 0;
            }
        }
        if changed {
            tx.execute_batch("UPDATE peer_clock SET applying=1,tick=MAX(tick,(SELECT MAX(tick) FROM peer_cell));")?;
            projection::materialize(&tx)?;
            tx.execute_batch("UPDATE peer_clock SET applying=0;")?;
        }
        for conflict in conflicts {
            conflict.record(&tx)?;
        }
        // Out-of-order packets can contribute winners, but cannot acknowledge a gap.
        let through = if b.from <= seen { seen.max(b.through) } else { seen };
        if through > seen {
            tx.execute(
                "INSERT INTO peer_cursor VALUES(?1,?2) ON CONFLICT(source) DO UPDATE SET through=excluded.through",
                params![source, through],
            )?;
        }
        tx.commit()?;
        Ok(through)
    }
}
