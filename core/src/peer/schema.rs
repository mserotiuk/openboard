use crate::{CoreError, db};
use rusqlite::Connection;

pub(super) struct Table {
    pub name: &'static str,
    pub keys: &'static [&'static str],
    pub columns: &'static [&'static str],
}

macro_rules! table {
    ($name:literal, [$($key:literal),+], [$($col:literal),*]) => {
        Table {name:$name,keys:&[$($key),+],columns:&[$($col),*]}
    };
}
pub(super) const TABLES: &[Table] = &[
    table!(
        "project",
        ["id"],
        [
            "name",
            "notes",
            "archived",
            "sort_order",
            "created_at",
            "key",
            "icon",
            "color",
            "theme_colors",
            "theme_mode",
            "theme_intensity",
            "theme_grain",
            "next_number"
        ]
    ),
    table!("lane", ["id"], ["project_id", "name", "status", "sort_order"]),
    table!("label", ["id"], ["project_id", "name", "color", "sort_order"]),
    table!("module", ["id"], ["project_id", "name", "description", "sort_order"]),
    table!("cycle", ["id"], ["project_id", "name", "start_date", "end_date", "sort_order"]),
    table!(
        "task",
        ["id"],
        [
            "project_id",
            "lane_id",
            "title",
            "notes",
            "status",
            "priority",
            "due_date",
            "sort_order",
            "created_at",
            "completed_at",
            "number",
            "kind",
            "cycle_id",
            "module_id",
            "archived_at",
            "peer_owner",
            "peer_repo"
        ]
    ),
    table!("task_label", ["task_id", "label_id"], []),
    table!("task_change", ["event_id"], ["task_id", "at", "field", "old_value", "new_value"]),
    table!("pin", ["id"], ["project_id", "task_id", "cycle_id", "module_id", "sort_order"]),
    table!("github_repo", ["project_id", "repo"], ["is_default"]),
    table!(
        "github_task",
        ["task_id", "repo"],
        [
            "project_id",
            "number",
            "snapshot",
            "attempted",
            "missing",
            "comments",
            "title_at",
            "notes_at",
            "closed_at",
            "labels_at",
            "milestone_at"
        ]
    ),
    table!("github_ignored", ["project_id", "repo", "issue"], []),
];

impl Table {
    pub fn key(&self, prefix: &str) -> String {
        format!("json_array({})", self.keys.iter().map(|k| format!("{prefix}.{k}")).collect::<Vec<_>>().join(","))
    }
}
const TICK: &str = "UPDATE peer_clock SET tick=MAX(tick+1,CAST(unixepoch('subsec')*1000 AS INTEGER)*1000);";
const ENABLED: &str = "(SELECT applying=0 FROM peer_clock)";

pub(crate) fn migrate(c: &Connection) -> Result<(), CoreError> {
    c.execute_batch("CREATE TABLE peer_clock(device TEXT PRIMARY KEY,tick INTEGER NOT NULL,applying INTEGER NOT NULL,published INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE peer_post(task_id TEXT NOT NULL,repo TEXT NOT NULL,payload TEXT,PRIMARY KEY(task_id,repo));
        INSERT INTO peer_post SELECT task_id,repo,snapshot FROM github_task WHERE attempted OR number IS NOT NULL;
        CREATE TABLE peer_numbers(project_id TEXT PRIMARY KEY,last INTEGER NOT NULL);
        CREATE TABLE peer_cursor(source TEXT PRIMARY KEY, through INTEGER NOT NULL);
        CREATE TABLE peer_cell(seq INTEGER PRIMARY KEY AUTOINCREMENT,tbl TEXT NOT NULL,k TEXT NOT NULL,f TEXT NOT NULL,
            v TEXT NOT NULL,tick INTEGER NOT NULL,writer TEXT NOT NULL,UNIQUE(tbl,k,f));
        ALTER TABLE task ADD COLUMN peer_owner TEXT NOT NULL DEFAULT '';
        ALTER TABLE task ADD COLUMN peer_repo TEXT DEFAULT NULL;
        ALTER TABLE task_change RENAME TO old_history;
        CREATE TABLE task_change(seq INTEGER PRIMARY KEY AUTOINCREMENT,
            event_id TEXT UNIQUE NOT NULL DEFAULT (lower(hex(randomblob(16)))),
            task_id TEXT NOT NULL REFERENCES task(id) ON DELETE CASCADE,
            at INTEGER NOT NULL,field TEXT NOT NULL,old_value TEXT NOT NULL DEFAULT '',new_value TEXT NOT NULL DEFAULT '');
        INSERT INTO task_change(seq,event_id,task_id,at,field,old_value,new_value)
            SELECT seq,printf('%016x-legacy-%s',seq,task_id),task_id,at,field,old_value,new_value FROM old_history;
        DROP TABLE old_history;
        CREATE INDEX task_change_by_task ON task_change(task_id,at);")?;
    c.execute("INSERT INTO peer_clock(device,tick,applying) VALUES(?1,1,0)", [db::new_id()])?;
    c.execute_batch(
        "UPDATE task SET peer_owner=(SELECT device FROM peer_clock);
        CREATE TRIGGER peer_own_task AFTER INSERT ON task WHEN NEW.peer_owner='' AND (SELECT applying=0 FROM peer_clock)
        BEGIN UPDATE task SET peer_owner=(SELECT device FROM peer_clock) WHERE id=NEW.id; END;",
    )?;
    // GitHub triggers describe local intent. Replaying a task must never assign the receiver's default repo.
    let triggers = c
        .prepare("SELECT name,sql FROM sqlite_master WHERE type='trigger' AND name GLOB 'github_*'")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (name, original) in triggers {
        let (header, body) =
            original.split_once(" BEGIN").ok_or_else(|| CoreError::invalid("Unknown GitHub trigger"))?;
        let header = if let Some((head, when)) = header.split_once("WHEN ") {
            format!("{head}WHEN {ENABLED} AND ({when})")
        } else {
            format!("{header} WHEN {ENABLED}")
        };
        c.execute_batch(&format!("DROP TRIGGER {name}; {header} BEGIN{body};"))?;
    }
    c.execute_batch("UPDATE task SET peer_repo=(SELECT repo FROM github_task WHERE task_id=task.id);
        CREATE TRIGGER peer_select_repo AFTER INSERT ON github_task WHEN (SELECT applying=0 FROM peer_clock)
        BEGIN UPDATE task SET peer_repo=NEW.repo WHERE id=NEW.task_id; END;
        CREATE TRIGGER peer_change_repo AFTER UPDATE OF repo ON github_task WHEN NEW.repo IS NOT OLD.repo AND (SELECT applying=0 FROM peer_clock)
        BEGIN UPDATE task SET peer_repo=NEW.repo WHERE id=NEW.task_id; END;
        CREATE TRIGGER peer_clear_repo AFTER DELETE ON github_task WHEN (SELECT applying=0 FROM peer_clock)
        BEGIN UPDATE task SET peer_repo=NULL WHERE id=OLD.task_id; END;")?;
    for t in TABLES {
        install(c, t)?;
    }
    Ok(())
}

fn install(c: &Connection, t: &Table) -> Result<(), CoreError> {
    let name = t.name;
    let new = t.key("NEW");
    let old = t.key("OLD");
    let stored = t.key("s");
    let insert = "INSERT OR REPLACE INTO peer_cell(tbl,k,f,v,tick,writer)";
    let write = |key: &str, col: &str, value: &str, where_: &str| {
        let condition = if where_.is_empty() { "WHERE true" } else { where_ };
        format!("{insert} SELECT '{name}',{key},'{col}',{value},tick,device FROM peer_clock {condition}
            ON CONFLICT(tbl,k,f) DO UPDATE SET seq=excluded.seq,v=excluded.v,tick=excluded.tick,writer=excluded.writer;")
    };
    let mut created = write(&new, "alive", "'1'", "");
    let mut updated = String::new();
    for col in std::iter::once(&"alive").chain(t.columns) {
        let value = if *col == "alive" { "'1'".into() } else { format!("json_quote(s.{col})") };
        c.execute_batch(&format!(
            "{insert} SELECT '{name}',{stored},'{col}',{value},tick,device FROM {name} s,peer_clock;"
        ))?;
        if *col == "alive" {
            continue;
        }
        let value = if *col == "peer_owner" {
            "json_quote(COALESCE(NULLIF(NEW.peer_owner,''),device))".into()
        } else if *col == "peer_repo" {
            "json_quote((SELECT peer_repo FROM task WHERE id=NEW.id))".into()
        } else {
            format!("json_quote(NEW.{col})")
        };
        created.push_str(&write(&new, col, &value, ""));
        updated.push_str(&write(&new, col, &value, &format!("WHERE NEW.{col} IS NOT OLD.{col}")));
    }
    let removed = write(&old, "alive", "'0'", "");
    c.execute_batch(&format!(
        "CREATE TRIGGER peer_{name}_i AFTER INSERT ON {name} WHEN {ENABLED} BEGIN {TICK}{created} END;
        CREATE TRIGGER peer_{name}_d AFTER DELETE ON {name} WHEN {ENABLED} BEGIN {TICK}{removed} END;
        CREATE TRIGGER peer_{name}_key AFTER UPDATE ON {name} WHEN {ENABLED} AND {old}!={new}
            BEGIN {TICK}{removed}{created} END;"
    ))?;
    if !t.columns.is_empty() {
        let changed =
            t.columns.iter().map(|col| format!("NEW.{col} IS NOT OLD.{col}")).collect::<Vec<_>>().join(" OR ");
        c.execute_batch(&format!(
            "CREATE TRIGGER peer_{name}_u AFTER UPDATE ON {name} WHEN {ENABLED} AND {old}={new} AND ({changed})
            BEGIN {TICK}{updated} END;"
        ))?;
    }
    Ok(())
}
