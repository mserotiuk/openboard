use super::schema::{TABLES, Table};
use crate::CoreError;
use rusqlite::Connection;

/// Parents precede children. A missing parent keeps the unprojected child cells in
/// the feed so a later or forwarded packet can supply the parent.
pub(super) fn materialize(c: &Connection) -> Result<(), CoreError> {
    for table in TABLES {
        project(c, table)?;
    }
    c.execute_batch("UPDATE project SET next_number=max(next_number,COALESCE((SELECT MAX(number)+1 FROM task WHERE project_id=project.id AND number<4503599627370496),1));")?;
    Ok(())
}

fn project(c: &Connection, t: &Table) -> Result<(), CoreError> {
    let name = t.name;
    let mut pivot = Vec::new();
    for (i, key) in t.keys.iter().enumerate() {
        pivot.push(format!("json_extract(k,'$[{i}]') AS {key}"));
    }
    for col in t.columns {
        pivot.push(format!("json_extract(MAX(CASE WHEN f='{col}' THEN v END),'$') AS {col}"));
    }
    pivot.push("MAX(CASE WHEN f='is_default' THEN tick ELSE 0 END) AS default_tick".into());
    if name == "task" {
        // A marked issue supplies open/closed independently of its provisional lane.
        pivot.push(
            "(MAX(CASE WHEN f='status' THEN tick END) > MAX(CASE WHEN f='lane_id' THEN tick END)) AS newer_state"
                .into(),
        );
    }
    let keys = if name == "github_task" { "task_id".into() } else { t.keys.join(",") };
    c.execute_batch(&format!(
        "CREATE TEMP TABLE peer_stage AS SELECT {} FROM peer_cell WHERE tbl='{name}' GROUP BY k
        HAVING MAX(CASE WHEN f='alive' THEN v END)='1' AND COUNT(*)={};",
        pivot.join(","),
        t.columns.len() + 1
    ))?;
    c.execute_batch(&format!("CREATE UNIQUE INDEX peer_stage_key ON peer_stage({})", t.keys.join(",")))?;
    let has = |col: &str| t.columns.contains(&col) || t.keys.contains(&col);
    for (field, parent) in [
        ("project_id", "project"),
        ("lane_id", "lane"),
        ("task_id", "task"),
        ("label_id", "label"),
        ("cycle_id", "cycle"),
        ("module_id", "module"),
    ] {
        if !has(field) {
            continue;
        }
        let missing = format!("{field} IS NOT NULL AND {field} NOT IN (SELECT id FROM {parent})");
        if name == "task" && field == "lane_id" {
            // A task can be created or moved offline into a lane another device removed.
            c.execute_batch("UPDATE peer_stage SET lane_id=COALESCE(
                (SELECT id FROM lane WHERE project_id=peer_stage.project_id AND status=peer_stage.status ORDER BY sort_order,id LIMIT 1),
                (SELECT id FROM lane WHERE project_id=peer_stage.project_id ORDER BY sort_order,id LIMIT 1))
                WHERE lane_id NOT IN (SELECT id FROM lane);
                DELETE FROM peer_stage WHERE lane_id IS NULL;")?;
        } else if name == "task" && matches!(field, "module_id" | "cycle_id") {
            c.execute_batch(&format!("UPDATE peer_stage SET {field}=NULL WHERE {missing}"))?;
        } else {
            c.execute_batch(&format!("DELETE FROM peer_stage WHERE {missing}"))?;
        }
    }
    match name {
        "github_task" => c.execute_batch(
            "DELETE FROM peer_stage WHERE repo IS NOT (SELECT peer_repo FROM task WHERE id=peer_stage.task_id);",
        )?,
        "project" => resolve_keys(c)?,
        "github_repo" => c.execute_batch(
            "UPDATE peer_stage SET is_default=0 WHERE rowid IN (
            SELECT r FROM (SELECT rowid r,row_number() OVER(PARTITION BY project_id ORDER BY default_tick DESC,repo) n
            FROM peer_stage WHERE is_default) WHERE n>1);
            UPDATE github_repo SET is_default=0 WHERE is_default;",
        )?,
        "pin" => c.execute_batch(
            "DELETE FROM peer_stage WHERE id NOT IN
            (SELECT MIN(id) FROM peer_stage GROUP BY COALESCE(task_id,cycle_id,module_id));",
        )?,
        "task" => c.execute_batch(
            "WITH ranked AS (SELECT id,project_id,number,
            row_number() OVER(PARTITION BY project_id,number ORDER BY id) same,
            max(number) OVER(PARTITION BY project_id) highest FROM peer_stage),
            collisions AS (SELECT id, highest+row_number() OVER(PARTITION BY project_id ORDER BY number,id) assigned
            FROM ranked WHERE same>1)
            UPDATE peer_stage SET number=(SELECT assigned FROM collisions WHERE collisions.id=peer_stage.id)
            WHERE id IN (SELECT id FROM collisions);
            UPDATE peer_stage SET lane_id=coalesce((
                SELECT l.id FROM lane l WHERE l.project_id=peer_stage.project_id AND (l.status='done')=(peer_stage.status='done')
                ORDER BY (l.status='todo') DESC,l.sort_order,l.id LIMIT 1),lane_id)
            WHERE newer_state AND (status='done')!=(SELECT status='done' FROM lane WHERE id=peer_stage.lane_id);
            UPDATE peer_stage SET status=(SELECT status FROM lane WHERE lane.id=peer_stage.lane_id);
            UPDATE peer_stage SET completed_at=CASE WHEN status='done' THEN coalesce(completed_at,created_at) END;",
        )?,
        _ => {}
    }
    let keep = t.keys.iter().map(|k| format!("s.{k}={name}.{k}")).collect::<Vec<_>>().join(" AND ");
    let cols = t.keys.iter().chain(t.columns).copied().collect::<Vec<_>>().join(",");
    let conflict = if t.columns.is_empty() {
        "NOTHING".into()
    } else {
        let mut writable = t.columns.to_vec();
        if name == "github_task" {
            writable.push("repo");
        }
        let assignments = writable.iter().map(|k| format!("{k}=excluded.{k}")).collect::<Vec<_>>().join(",");
        let diff = writable.iter().map(|k| format!("{name}.{k} IS NOT excluded.{k}")).collect::<Vec<_>>().join(" OR ");
        format!("UPDATE SET {assignments} WHERE {diff}")
    };
    c.execute_batch(&format!(
        "DELETE FROM {name} WHERE NOT EXISTS(SELECT 1 FROM peer_stage s WHERE {keep});
        INSERT INTO {name}({cols}) SELECT {cols} FROM peer_stage WHERE true ON CONFLICT({keys}) DO {conflict};
        DROP TABLE peer_stage;"
    ))?;
    Ok(())
}

fn resolve_keys(c: &Connection) -> Result<(), CoreError> {
    use std::collections::BTreeSet;
    let mut statement = c.prepare("SELECT id,key FROM peer_stage ORDER BY key,id")?;
    let rows = statement
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut used: BTreeSet<_> = rows.iter().map(|(_, key)| key.clone()).collect();
    let mut previous = None;
    for (id, key) in rows {
        if previous.as_ref() == Some(&key) {
            for suffix in 2u32.. {
                let digits = suffix.to_string();
                let base: String = key.chars().take(5usize.saturating_sub(digits.len())).collect();
                let free = format!("{base}{digits}");
                if used.insert(free.clone()) {
                    c.execute("UPDATE peer_stage SET key=?1 WHERE id=?2", rusqlite::params![free, id])?;
                    break;
                }
            }
        }
        previous = Some(key);
    }
    Ok(())
}
