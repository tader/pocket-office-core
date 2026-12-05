mod agenda_documents;
mod agenda_sets;
mod calendar;
mod formula;
mod publication;
mod sync;
use chrono::{Datelike, Duration, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
pub fn request(r: &Value) -> Result<Value, String> {
    let db = r["db"].as_str().ok_or("Missing database")?;
    let c = Connection::open(db).map_err(|e| e.to_string())?;
    c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS documents(id INTEGER PRIMARY KEY,kind TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL);").map_err(|e|e.to_string())?;
    c.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    sync::init(&c)?;
    let initialized: i64 = c
        .query_row(
            "SELECT count(*) FROM office_state WHERE key='migrated'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if initialized == 0 {
        c.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
        let migration = sync::capture(&c).and_then(|_| {
            c.execute("INSERT INTO office_state VALUES('migrated','1')", [])
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        if let Err(e) = migration {
            let _ = c.execute_batch("ROLLBACK");
            return Err(e);
        }
        c.execute_batch("PRAGMA user_version=2;COMMIT")
            .map_err(|e| e.to_string())?;
    }
    let op = r["op"].as_str().unwrap_or("");
    let mutation = op.starts_with("office_")
        || op.starts_with("system_")
        || matches!(
            op,
            "save" | "delete" | "agenda_put" | "agenda_delete" | "document_rename"
        );
    if mutation {
        c.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
    }
    let result = execute(&c, r).and_then(|value| {
        if mutation && !op.starts_with("office_") {
            sync::capture(&c)?;
        }
        Ok(value)
    });
    if mutation {
        match &result {
            Ok(_) => c.execute_batch("COMMIT"),
            Err(_) => c.execute_batch("ROLLBACK"),
        }
        .map_err(|e| e.to_string())?;
    }
    result
}
fn execute(c: &Connection, r: &Value) -> Result<Value, String> {
    let op = r["op"].as_str().unwrap_or("");
    if op.starts_with("office_agenda_") {
        return agenda_sets::command(c, r);
    }
    if op.starts_with("office_calendar_") {
        return calendar::command(c, r);
    }
    if op.starts_with("office_") {
        return sync::command(c, r);
    }
    if op.starts_with("system_") {
        return system_request(&c, r);
    }
    match op {
        "backup" => {
            let path = std::path::Path::new(r["db"].as_str().unwrap());
            let folder = path
                .parent()
                .ok_or("Invalid database path")?
                .join("backups");
            std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
            let target = folder.join(format!(
                "office-{}.sqlite",
                chrono::Utc::now().timestamp_millis()
            ));
            c.execute(
                "VACUUM INTO ?",
                [target.to_str().ok_or("Invalid backup path")?],
            )
            .map_err(|e| e.to_string())?;
            Ok(json!({"path":target.to_str()}))
        }
        "agenda_put" | "agenda_delete" => {
            let doc = r["documentId"].as_i64().ok_or("Missing agenda document")?;
            let raw: Option<String> = c
                .query_row(
                    "SELECT body FROM documents WHERE id=? AND kind='agenda'",
                    [doc],
                    |v| v.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let mut entries: Vec<Value> =
                serde_json::from_str(raw.as_deref().unwrap_or("[]")).map_err(|e| e.to_string())?;
            let mut item = r["entry"].clone();
            let id = item["id"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| String::new());
            let index = entries.iter().position(|e| e["id"].as_str() == Some(&id));
            let mut conflict = false;
            if let Some(index) = index {
                if entries[index].get("external").is_some() {
                    if op == "agenda_delete" {
                        return Err("Geïmporteerde afspraken zijn alleen-lezen".into());
                    }
                    let mut comparable = item.clone();
                    comparable["done"] = entries[index]["done"].clone();
                    if comparable != entries[index] {
                        return Err("Geïmporteerde afspraken zijn alleen-lezen".into());
                    }
                }
                if op == "agenda_delete" {
                    if r.get("baseline").is_some_and(|b| b != &entries[index]) {
                        return Err(
                            "De afspraak is intussen gewijzigd; vernieuw en probeer opnieuw".into(),
                        );
                    }
                    entries.remove(index);
                } else if r.get("baseline").is_some_and(|b| b != &entries[index])
                    && entries[index].get("external").is_none()
                {
                    item["id"] = json!(fresh_id(c)?);
                    item["title"] = json!(format!(
                        "{} (conflict lokaal)",
                        item["title"].as_str().unwrap_or("Afspraak")
                    ));
                    entries.push(item.clone());
                    conflict = true;
                } else {
                    entries[index] = item.clone();
                }
            } else if op != "agenda_delete" {
                if item.get("external").is_some() {
                    return Err("Geïmporteerde afspraak is inmiddels verwijderd".into());
                }
                if item["id"].as_str().is_none() {
                    item["id"] = json!(fresh_id(c)?)
                }
                entries.push(item.clone());
            }
            c.execute("INSERT INTO documents VALUES(?,'agenda','Persoonlijk',?) ON CONFLICT(id) DO UPDATE SET body=excluded.body",params![doc,json!(entries).to_string()]).map_err(|e|e.to_string())?;
            Ok(json!({"entry":item,"conflict":conflict}))
        }
        "get" => {
            use rusqlite::OptionalExtension;
            c.query_row("SELECT id,kind,title,body FROM documents WHERE id=?1",[r["id"].as_i64().ok_or("Missing id")?], |row| Ok(json!({"id":row.get::<_,i64>(0)?,"kind":row.get::<_,String>(1)?,"title":row.get::<_,String>(2)?,"body":serde_json::from_str::<Value>(&row.get::<_,String>(3)?).unwrap_or(Value::Null)}))).optional().map(|row|row.unwrap_or(Value::Null)).map_err(|e|e.to_string())
        }
        "list" => {
            let mut st = c
                .prepare("SELECT id,kind,title,body FROM documents ORDER BY id DESC")
                .map_err(|e| e.to_string())?;
            let rows=st.query_map([],|row|Ok(json!({"id":row.get::<_,i64>(0)?,"kind":row.get::<_,String>(1)?,"title":row.get::<_,String>(2)?,"body":serde_json::from_str::<Value>(&row.get::<_,String>(3)?).unwrap_or(Value::Null)}))).map_err(|e|e.to_string())?;
            Ok(Value::Array(
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?,
            ))
        }
        "document_rename" => {
            let id = r["id"].as_i64().ok_or("Missing document id")?;
            let title = r["title"].as_str().ok_or("Missing title")?.trim();
            if title.is_empty() {
                return Err("Vul een naam in".into());
            }
            let old: String = c
                .query_row(
                    "SELECT title FROM documents WHERE id=? AND kind IN ('word','sheet')",
                    [id],
                    |v| v.get(0),
                )
                .map_err(|_| "Document bestaat niet of kan niet worden hernoemd")?;
            if Some(old.as_str()) != r["expectedTitle"].as_str() {
                return Err(
                    "De naam is intussen gewijzigd. Vernieuw de lijst en probeer opnieuw.".into(),
                );
            }
            c.execute(
                "UPDATE documents SET title=? WHERE id=?",
                params![title, id],
            )
            .map_err(|e| e.to_string())?;
            let table: i64 = c
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name='system_items'",
                    [],
                    |v| v.get(0),
                )
                .map_err(|e| e.to_string())?;
            if table > 0 {
                c.execute(
                    "UPDATE system_items SET name=? WHERE key=?",
                    params![title, format!("doc:{id}")],
                )
                .map_err(|e| e.to_string())?;
            }
            Ok(json!({"id":id,"title":title}))
        }
        "save" => {
            let kind = r["kind"].as_str().ok_or("Missing kind")?;
            let mut title = r["title"].as_str().ok_or("Missing title")?.to_string();
            let body = r["body"].to_string();
            let mut id = r["id"].as_i64().unwrap_or(0);
            let mut conflict = false;
            if let Some(baseline) = r.get("baseline") {
                let previous: Option<(String, String)> = c
                    .query_row("SELECT title,body FROM documents WHERE id=?", [id], |v| {
                        Ok((v.get(0)?, v.get(1)?))
                    })
                    .optional()
                    .map_err(|e| e.to_string())?;
                let writer: Option<String> = c
                    .query_row(
                        "SELECT editor FROM document_versions WHERE id=?",
                        [id],
                        |v| v.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                if r["editor"].as_str().is_some() {
                    if let Some(previous) = &previous {
                        title = previous.0.clone();
                    }
                }
                let changed = previous.as_ref().is_some_and(|v| {
                    serde_json::from_str::<Value>(&v.1).ok().as_ref() != baseline.get("body")
                });
                let deleted = previous.is_none()
                    && c.query_row(
                        "SELECT count(*) FROM office_map WHERE local=?",
                        [format!("doc:{id}")],
                        |v| v.get::<_, i64>(0),
                    )
                    .map_err(|e| e.to_string())?
                        > 0;
                if (changed || deleted) && writer.as_deref() != r["editor"].as_str() {
                    id = c
                        .query_row(
                            "SELECT COALESCE(MIN(CASE WHEN id<0 THEN id END),0)-1 FROM documents",
                            [],
                            |v| v.get(0),
                        )
                        .map_err(|e| e.to_string())?;
                    title += " (conflict lokaal)";
                    conflict = true;
                }
            }
            if id == 0 {
                id=c.query_row("SELECT COALESCE(MAX(id),0)+1 FROM (SELECT id FROM documents WHERE id>0 UNION ALL SELECT id FROM document_versions WHERE id>0 UNION ALL SELECT CAST(substr(local,5) AS INTEGER) FROM office_map WHERE local LIKE 'doc:%' AND CAST(substr(local,5) AS INTEGER)>0)",[],|v|v.get(0)).map_err(|e|e.to_string())?;
            }
            c.execute("INSERT INTO documents(title,body,id,kind) VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET title=excluded.title,body=excluded.body",params![title,body,id,kind]).map_err(|e|e.to_string())?;
            c.execute("INSERT INTO document_versions VALUES(?,?) ON CONFLICT(id) DO UPDATE SET editor=excluded.editor",params![id,r["editor"].as_str().unwrap_or("local")]).map_err(|e|e.to_string())?;
            Ok(json!({"id":id,"title":title,"conflict":conflict}))
        }
        "delete" => {
            ensure_deletable(c, r["id"].as_i64().ok_or("Missing id")?)?;
            c.execute(
                "DELETE FROM documents WHERE id=?1",
                [r["id"].as_i64().ok_or("Missing id")?],
            )
            .map_err(|e| e.to_string())?;
            let has_system: i64 = c
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='system_items'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if has_system > 0 {
                c.execute(
                    "DELETE FROM system_items WHERE key=?1",
                    [format!("doc:{}", r["id"].as_i64().unwrap())],
                )
                .map_err(|e| e.to_string())?;
            }
            Ok(json!(true))
        }
        "week" => {
            let d =
                NaiveDate::parse_from_str(r["date"].as_str().ok_or("Missing date")?, "%Y-%m-%d")
                    .map_err(|e| e.to_string())?;
            let start = d - Duration::days(d.weekday().num_days_from_monday() as i64);
            Ok(json!((0..7)
                .map(|n| (start + Duration::days(n)).to_string())
                .collect::<Vec<_>>()))
        }
        "calculate_many" => Ok(Value::Object(formula::evaluate_all(
            &r["cells"],
            r["typed"].as_bool().unwrap_or(false),
        ))),
        "calculate" => Ok(json!(formula::evaluate(
            &r["cells"],
            r["cell"].as_str().unwrap_or("A1")
        )
        .display())),
        _ => Err("Unknown operation".into()),
    }
}
fn ensure_deletable(c: &Connection, id: i64) -> Result<(), String> {
    let raw: Option<String> = c
        .query_row(
            "SELECT body FROM documents WHERE id=? AND kind='agenda'",
            [id],
            |v| v.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if raw
        .and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .and_then(|v| v.as_array().cloned())
        .is_some_and(|items| items.iter().any(|e| e.get("external").is_some()))
    {
        return Err(
            "Deze agenda bevat geïmporteerde afspraken. Beheer de koppeling op de server.".into(),
        );
    }
    Ok(())
}
fn fresh_id(c: &Connection) -> Result<String, String> {
    let raw: String = c
        .query_row("SELECT lower(hex(randomblob(16)))", [], |v| v.get(0))
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "{}-{}-4{}-a{}-{}",
        &raw[..8],
        &raw[8..12],
        &raw[13..16],
        &raw[17..20],
        &raw[20..]
    ))
}
// Workspace metadata is separate from document bodies, so editors cannot overwrite folders.
fn system_request(c: &Connection, r: &Value) -> Result<Value, String> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS system_items(key TEXT PRIMARY KEY, parent TEXT NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, target TEXT NOT NULL);
    INSERT OR IGNORE INTO system_items VALUES('app:Word','','app','Word','Word');
    INSERT OR IGNORE INTO system_items VALUES('app:Sheet','','app','Sheet','Sheet');
    INSERT OR IGNORE INTO system_items VALUES('app:Agenda','','app','Agenda','Agenda'); INSERT OR IGNORE INTO system_items VALUES('app:Chat','','app','Chat','Chat'); INSERT OR IGNORE INTO system_items VALUES('app:Email','','app','Email','Email');").map_err(|e| e.to_string())?;
    let key = r["key"].as_str().unwrap_or("");
    let parent = r["parent"].as_str().unwrap_or("");
    let validate_parent = || -> Result<(), String> {
        let mut next = parent.to_string();
        let mut seen = std::collections::HashSet::new();
        while !next.is_empty() {
            if next == key || !seen.insert(next.clone()) {
                return Err("Een map kan niet in zichzelf of een submap worden geplaatst".into());
            }
            next = c
                .query_row(
                    "SELECT parent FROM system_items WHERE key=?1 AND kind='folder'",
                    [&next],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|_| "Doelmap bestaat niet")?;
        }
        Ok(())
    };
    match r["op"].as_str().unwrap_or("") {
        "system_list" => {
            let mut st = c
                .prepare(
                    "SELECT key,parent,kind,name,target FROM system_items WHERE kind NOT IN ('document','hidden') AND NOT (kind='app' AND target='Feedback')",
                )
                .map_err(|e| e.to_string())?;
            let mut items = st.query_map([], |row| Ok(json!({"key":row.get::<_,String>(0)?,"parent":row.get::<_,String>(1)?,"kind":row.get::<_,String>(2)?,"name":row.get::<_,String>(3)?,"target":row.get::<_,String>(4)?,"modified":Value::Null}))).map_err(|e|e.to_string())?.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string())?;
            // "modified" (epoch ms, null when unknown) reuses existing timestamps, so no schema change:
            // the last local edit that sync capture records in office_publication (Word/Sheet), else the
            // document id when it is a creation time in epoch ms (ids from the apps), else null.
            let mut docs = c.prepare("SELECT d.id,d.kind,d.title,CASE WHEN d.kind='agenda' THEN '[]' ELSE d.body END,COALESCE(s.parent,''),COALESCE(p.last_edit,CASE WHEN d.id>=1000000000000 THEN d.id END) FROM documents d LEFT JOIN system_items s ON s.key='doc:'||d.id LEFT JOIN office_map m ON m.local='doc:'||d.id LEFT JOIN office_publication p ON p.entity=m.entity ORDER BY d.id DESC").map_err(|e|e.to_string())?;
            let rows = docs.query_map([], |row| {let id=row.get::<_,i64>(0)?;let title=row.get::<_,String>(2)?;Ok(json!({"key":format!("doc:{id}"),"parent":row.get::<_,String>(4)?,"kind":"document","name":title,"modified":row.get::<_,Option<i64>>(5)?,"document":{"id":id,"kind":row.get::<_,String>(1)?,"title":title,"body":serde_json::from_str::<Value>(&row.get::<_,String>(3)?).unwrap_or(Value::Null)}}))}).map_err(|e|e.to_string())?;
            items.extend(
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?,
            );
            Ok(json!(items))
        }
        "system_save" => {
            let kind = r["kind"].as_str().unwrap_or("");
            let name = r["name"].as_str().unwrap_or("").trim();
            if !key.starts_with("item:") || !["folder", "launch"].contains(&kind) || name.is_empty()
            {
                return Err("Ongeldig map- of snelkoppelingsitem".into());
            }
            validate_parent()?;
            let existing: Option<String> = c
                .query_row("SELECT kind FROM system_items WHERE key=?1", [key], |row| {
                    row.get(0)
                })
                .ok();
            if existing.is_some_and(|k| k != kind) {
                return Err("Het itemtype kan niet worden gewijzigd".into());
            }
            c.execute("INSERT INTO system_items VALUES(?1,?2,?3,?4,?5) ON CONFLICT(key) DO UPDATE SET name=excluded.name,parent=excluded.parent,target=excluded.target",params![key,parent,kind,name,r["target"].as_str().unwrap_or("")]).map_err(|e|e.to_string())?;
            Ok(json!(true))
        }
        "system_move" => {
            validate_parent()?;
            let previous_parent: Option<String> = c
                .query_row(
                    "SELECT parent FROM system_items WHERE key=?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(id) = key.strip_prefix("doc:").and_then(|s| s.parse::<i64>().ok()) {
                let title: String = c
                    .query_row("SELECT title FROM documents WHERE id=?1", [id], |row| {
                        row.get(0)
                    })
                    .map_err(|_| "Document bestaat niet")?;
                c.execute(
                    "INSERT OR IGNORE INTO system_items VALUES(?1,'','document',?2,'')",
                    params![key, title],
                )
                .map_err(|e| e.to_string())?;
            }
            let count = c
                .execute(
                    "UPDATE system_items SET parent=?1 WHERE key=?2",
                    params![parent, key],
                )
                .map_err(|e| e.to_string())?;
            if count == 0 {
                return Err("Item bestaat niet".into());
            }
            if let Some(id) = key.strip_prefix("doc:").and_then(|s| s.parse::<i64>().ok()) {
                let primary = sync::existing_agenda_doc(c)?;
                if previous_parent.as_deref().unwrap_or("") != parent {
                    if primary == Some(id) {
                        sync::set(c, "agenda_location_pending", "1")?;
                    } else {
                        let secondary: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM documents WHERE id=? AND kind='agenda')",[id],|row|row.get(0)).map_err(|e|e.to_string())?;
                        if secondary {
                            agenda_documents::set_pending(c, id, true)?;
                        }
                    }
                }
            }
            Ok(json!(true))
        }
        "system_restore_app" => {
            let target = r["target"].as_str().unwrap_or("");
            if !["Word", "Sheet", "Agenda", "Chat", "Email", "SSH"].contains(&target)
                || key != format!("app:{target}")
            {
                return Err("Onbekende app-snelkoppeling".into());
            }
            validate_parent()?;
            c.execute("INSERT INTO system_items VALUES(?1,?2,'app',?3,?3) ON CONFLICT(key) DO UPDATE SET kind='app',parent=excluded.parent,name=excluded.name,target=excluded.target",params![key,parent,target]).map_err(|e|e.to_string())?;
            Ok(json!(true))
        }
        "system_delete" => {
            if let Some(id) = key.strip_prefix("doc:").and_then(|s| s.parse::<i64>().ok()) {
                ensure_deletable(c, id)?;
                let count = c
                    .execute("DELETE FROM documents WHERE id=?1", [id])
                    .map_err(|e| e.to_string())?;
                c.execute("DELETE FROM system_items WHERE key=?1", [key])
                    .map_err(|e| e.to_string())?;
                if count == 0 {
                    return Err("Document bestaat niet".into());
                }
                return Ok(json!(true));
            }
            let children: i64 = c
                .query_row(
                    "SELECT count(*) FROM system_items WHERE parent=?1 AND kind!='hidden'",
                    [key],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if children > 0 {
                return Err(
                    "Deze map is niet leeg. Verplaats of verwijder eerst de inhoud.".into(),
                );
            }
            let hidden = c
                .execute(
                    "UPDATE system_items SET kind='hidden',parent='' WHERE key=?1 AND kind='app'",
                    [key],
                )
                .map_err(|e| e.to_string())?;
            let removed = if hidden == 0 {
                c.execute(
                    "DELETE FROM system_items WHERE key=?1 AND kind IN ('folder','launch')",
                    [key],
                )
                .map_err(|e| e.to_string())?
            } else {
                hidden
            };
            if removed == 0 {
                return Err("Item bestaat niet".into());
            }
            Ok(json!(true))
        }
        _ => Err("Onbekende System-opdracht".into()),
    }
}
/// Legacy numeric view of one cell (used by tests): numbers and empty cells as `f64`,
/// everything else as its display text (error code, text or TRUE/FALSE).
#[cfg(test)]
fn calculate(cells: &Value, key: &str, _seen: &mut Vec<String>) -> Result<f64, String> {
    match formula::evaluate(cells, key) {
        formula::Val::Num(n) => Ok(n),
        formula::Val::Empty => Ok(0.),
        v => Err(v.display()),
    }
}
#[no_mangle]
pub unsafe extern "C" fn pocket_request(input: *const c_char) -> *mut c_char {
    let reply = std::panic::catch_unwind(|| {
        if input.is_null() {
            return Err("Null request".into());
        }
        let r: Value =
            serde_json::from_str(CStr::from_ptr(input).to_str().map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        request(&r)
    });
    let v = match reply {
        Ok(Ok(v)) => json!({"ok":true,"value":v}),
        Ok(Err(e)) => json!({"ok":false,"error":e}),
        Err(_) => json!({"ok":false,"error":"Core failure"}),
    };
    CString::new(v.to_string()).unwrap().into_raw()
}
#[no_mangle]
pub unsafe extern "C" fn pocket_free(p: *mut c_char) {
    if !p.is_null() {
        drop(CString::from_raw(p))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formulas() {
        let cells =
            json!({"A1":"2","A2":"3","A3":"=SUM(A1:A2)","B1":"=A3*2+1","C1":"=C1","D1":"=1/0"});
        assert_eq!(calculate(&cells, "B1", &mut vec![]), Ok(11.));
        assert_eq!(calculate(&cells, "C1", &mut vec![]), Err("#CYCLUS".into()));
        assert_eq!(calculate(&cells, "D1", &mut vec![]), Err("#GETAL".into()));
    }
    #[test]
    fn batch_recalculation() {
        let db = std::env::temp_dir().join(format!("pocket-batch-{}.db", std::process::id()));
        let call = |cells: Value| {
            request(&json!({"db":db.to_str().unwrap(),"op":"calculate_many","cells":cells}))
                .unwrap()
        };
        assert_eq!(
            call(json!({"A1":"1","A2":"2","A3":"4","A4":"=SUM(A1:A3)","B1":"=A4*2","C1":"=C1"})),
            json!({"A4":"7","B1":"14","C1":"#CYCLUS"})
        );
        assert_eq!(
            call(json!({"A1":"3","A2":"2","A3":"4","A4":"=SUM(A1:A3)"}))["A4"],
            "9"
        );
        std::fs::remove_file(db).unwrap();
    }
    #[test]
    fn primary_agenda_identity_does_not_shift_when_another_document_is_added() {
        let path =
            std::env::temp_dir().join(format!("pocket-primary-stable-{}.db", std::process::id()));
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r).unwrap()
        };
        call(json!({"op":"save","id":100,"kind":"agenda","title":"Persoonlijk","body":[]}));
        call(json!({"op":"office_location_capability","enabled":true}));
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[],"cursor":0,"hasMore":false}}),
        );
        call(json!({"op":"save","id":200,"kind":"agenda","title":"Werk","body":[]}));
        let db = Connection::open(&path).unwrap();
        assert_eq!(sync::existing_agenda_doc(&db).unwrap(), Some(100));
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn secondary_agenda_captures_a_distinct_document_and_membership_after_bootstrap() {
        let path = std::env::temp_dir().join(format!(
            "pocket-secondary-capture-{}.db",
            std::process::id()
        ));
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r).unwrap()
        };
        call(json!({"op":"save","id":100,"kind":"agenda","title":"Persoonlijk","body":[]}));
        call(json!({"op":"office_location_capability","enabled":true}));
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[],"cursor":0,"hasMore":false}}),
        );
        call(
            json!({"op":"save","id":200,"kind":"agenda","title":"Werk","body":[{"id":"event-1","title":"Afspraak"}]}),
        );
        call(json!({"op":"office_location_membership_capability","enabled":true}));
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[],"cursor":0,"hasMore":false}}),
        );
        let prepared = call(json!({"op":"office_prepare","peer":"fixture"}));
        let ops = prepared["operations"].as_array().unwrap();
        let doc = ops
            .iter()
            .find(|v| v["kind"] == "agenda-document" && v["payload"]["title"] == "Werk")
            .expect("secondary metadata");
        let membership = ops
            .iter()
            .find(|v| v["kind"] == "agenda-membership")
            .expect("event membership");
        assert_eq!(membership["payload"]["eventId"], "event-1");
        assert_eq!(membership["payload"]["documentId"], doc["entityId"]);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn secondary_membership_waits_for_all_bootstrap_pages() {
        let path=std::env::temp_dir().join(format!("pocket-secondary-pages-{}.db",std::process::id()));
        let call=|mut r:Value|{r["db"]=json!(path.to_str().unwrap());request(&r).unwrap()};
        call(json!({"op":"save","id":100,"kind":"agenda","title":"Persoonlijk","body":[]}));
        call(json!({"op":"office_location_capability","enabled":true}));
        call(json!({"op":"office_location_membership_capability","enabled":true}));
        let doc="agenda-document:45568065-ecee-4ad5-88bd-f9bd9b44df44";
        call(json!({"op":"office_apply","response":{"receipts":[],"changes":[
            {"entityId":"agenda-membership:event-1","kind":"agenda-membership","revision":1,"deleted":false,"payload":{"eventId":"event-1","documentId":doc}},
            {"entityId":"event-1","kind":"agenda-item","revision":1,"deleted":false,"payload":{"title":"Werkafspraak","date":"2026-11-10","time":""}}
        ],"cursor":2,"hasMore":true}}));
        call(json!({"op":"office_prepare","peer":"fixture"}));
        call(json!({"op":"office_apply","response":{"receipts":[],"changes":[
            {"entityId":doc,"kind":"agenda-document","revision":1,"deleted":false,"payload":{"title":"Werk","parent":""}}
        ],"cursor":3,"hasMore":false}}));
        let docs=call(json!({"op":"list"}));let docs=docs.as_array().unwrap();
        let primary=docs.iter().find(|v|v["id"]==100).unwrap();let secondary=docs.iter().find(|v|v["title"]=="Werk").unwrap();
        assert!(primary["body"].as_array().unwrap().iter().all(|v|v["id"]!="event-1"));
        assert!(secondary["body"].as_array().unwrap().iter().any(|v|v["id"]=="event-1"));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn secondary_deletion_does_not_revive_before_later_event_tombstones() {
        let path=std::env::temp_dir().join(format!("pocket-secondary-delete-pages-{}.db",std::process::id()));
        let call=|mut r:Value|{r["db"]=json!(path.to_str().unwrap());request(&r).unwrap()};
        call(json!({"op":"save","id":100,"kind":"agenda","title":"Persoonlijk","body":[]}));
        call(json!({"op":"office_location_capability","enabled":true}));call(json!({"op":"office_location_membership_capability","enabled":true}));
        let doc="agenda-document:45568065-ecee-4ad5-88bd-f9bd9b44df44";
        let metadata=json!({"title":"Werk","parent":""});let event=json!({"title":"Afspraak","date":"2026-11-10","time":""});let membership=json!({"eventId":"event-1","documentId":doc});
        call(json!({"op":"office_apply","response":{"receipts":[],"changes":[
            {"entityId":doc,"kind":"agenda-document","revision":1,"deleted":false,"payload":metadata},
            {"entityId":"event-1","kind":"agenda-item","revision":1,"deleted":false,"payload":event},
            {"entityId":"agenda-membership:event-1","kind":"agenda-membership","revision":1,"deleted":false,"payload":membership}
        ],"cursor":3,"hasMore":false}}));
        call(json!({"op":"office_apply","response":{"receipts":[],"changes":[{"entityId":doc,"kind":"agenda-document","revision":2,"deleted":true,"payload":metadata}],"cursor":4,"hasMore":true}}));
        let prepared=call(json!({"op":"office_prepare","peer":"fixture"}));
        assert!(!prepared["operations"].as_array().unwrap().iter().any(|v|v["entityId"]==doc&&v["deleted"]==false));
        call(json!({"op":"office_apply","response":{"receipts":[],"changes":[
            {"entityId":"event-1","kind":"agenda-item","revision":2,"deleted":true,"payload":event},
            {"entityId":"agenda-membership:event-1","kind":"agenda-membership","revision":2,"deleted":true,"payload":membership}
        ],"cursor":6,"hasMore":false}}));
        let docs=call(json!({"op":"list"}));assert!(!docs.as_array().unwrap().iter().any(|v|v["title"]=="Werk"));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn secondary_migration_matches_existing_events_and_preserves_offline_move() {
        let path=std::env::temp_dir().join(format!("pocket-secondary-migrate-{}.db",std::process::id()));
        let call=|mut r:Value|{r["db"]=json!(path.to_str().unwrap());request(&r).unwrap()};
        call(json!({"op":"save","id":100,"kind":"agenda","title":"Persoonlijk","body":[]}));
        call(json!({"op":"office_location_capability","enabled":true}));
        call(json!({"op":"office_apply","response":{"receipts":[],"changes":[],"cursor":0,"hasMore":false}}));
        call(json!({"op":"save","id":200,"kind":"agenda","title":"Werk","body":[{"id":"event-1","title":"Werkafspraak","date":"2026-11-10","time":""}]}));
        call(json!({"op":"system_save","key":"item:local","kind":"folder","name":"Lokaal"}));
        call(json!({"op":"system_move","key":"doc:200","parent":"item:local"}));
        call(json!({"op":"office_location_membership_capability","enabled":true}));
        let doc="agenda-document:45568065-ecee-4ad5-88bd-f9bd9b44df44";
        call(json!({"op":"office_apply","response":{"receipts":[],"changes":[
            {"entityId":"event-1","kind":"agenda-item","revision":1,"deleted":false,"payload":{"title":"Werkafspraak","date":"2026-11-10","time":""}},
            {"entityId":"agenda-membership:event-1","kind":"agenda-membership","revision":1,"deleted":false,"payload":{"eventId":"event-1","documentId":doc}},
            {"entityId":doc,"kind":"agenda-document","revision":1,"deleted":false,"payload":{"title":"Werk","parent":""}}
        ],"cursor":3,"hasMore":false}}));
        let docs=call(json!({"op":"list"}));assert_eq!(docs.as_array().unwrap().iter().filter(|v|v["kind"]=="agenda").count(),2);
        let list=call(json!({"op":"system_list"}));assert_eq!(list.as_array().unwrap().iter().find(|v|v["key"]=="doc:200").unwrap()["parent"],"item:local");
        let prepared=call(json!({"op":"office_prepare","peer":"fixture"}));let op=prepared["operations"].as_array().unwrap().iter().find(|v|v["entityId"]==doc).unwrap();
        assert_eq!(op["baseRevision"],1);assert_ne!(op["payload"]["parent"],"");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn agenda_location_survives_when_agenda_is_created_after_sync() {
        let path =
            std::env::temp_dir().join(format!("pocket-agenda-late-{}.db", std::process::id()));
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r).unwrap()
        };
        let folder = "20c607e8-264f-41d8-b3be-556d675d95fb";
        call(json!({"op":"office_location_capability","enabled":true}));
        call(json!({"op":"office_prepare","peer":"fixture"}));
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[
          {"entityId":"agenda-document:primary","kind":"agenda-document","revision":1,"deleted":false,"payload":{"parent":folder}},
          {"entityId":folder,"kind":"folder","revision":1,"deleted":false,"payload":{"name":"Werk","parent":"","kind":"folder","target":""}}
        ],"cursor":2,"hasMore":false}}),
        );
        assert!(call(json!({"op":"list"}))
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["kind"] != "agenda"));
        call(json!({"op":"save","id":123,"kind":"agenda","title":"Persoonlijk","body":[]}));
        let list = call(json!({"op":"system_list"}));
        let folder_key = list
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "Werk")
            .unwrap()["key"]
            .as_str()
            .unwrap();
        assert_eq!(
            list.as_array()
                .unwrap()
                .iter()
                .find(|v| v["key"] == "doc:123")
                .unwrap()["parent"],
            folder_key
        );
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn agenda_location_bootstraps_across_pages_and_rebases_offline_moves() {
        let path =
            std::env::temp_dir().join(format!("pocket-agenda-location-{}.db", std::process::id()));
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r).unwrap()
        };
        call(json!({"op":"save","id":123,"kind":"agenda","title":"Persoonlijk","body":[]}));
        call(json!({"op":"office_location_capability","enabled":true}));
        let prepared = call(json!({"op":"office_prepare","peer":"fixture"}));
        assert!(!prepared["operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["kind"] == "agenda-document"));
        let folder = "b9748c7c-9f71-4d0a-9edb-304395fbc749";
        let location = |revision, parent| json!({"entityId":"agenda-document:primary","kind":"agenda-document","revision":revision,"deleted":false,"payload":{"parent":parent}});
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[location(1,folder)],"cursor":1,"hasMore":true}}),
        );
        let list = call(json!({"op":"system_list"}));
        assert_eq!(
            list.as_array()
                .unwrap()
                .iter()
                .find(|v| v["key"] == "doc:123")
                .unwrap()["parent"],
            ""
        );
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[{"entityId":folder,"kind":"folder","revision":1,"deleted":false,"payload":{"name":"Werk","parent":"","kind":"folder","target":""}}],"cursor":2,"hasMore":false}}),
        );
        let list = call(json!({"op":"system_list"}));
        let folder_key = list
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "Werk")
            .unwrap()["key"]
            .as_str()
            .unwrap();
        assert_eq!(
            list.as_array()
                .unwrap()
                .iter()
                .find(|v| v["key"] == "doc:123")
                .unwrap()["parent"],
            folder_key
        );
        call(json!({"op":"system_move","key":"doc:123","parent":""}));
        // An older pending server location must not undo an offline local move.
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[location(2,folder)],"cursor":3,"hasMore":false}}),
        );
        let list = call(json!({"op":"system_list"}));
        assert_eq!(
            list.as_array()
                .unwrap()
                .iter()
                .find(|v| v["key"] == "doc:123")
                .unwrap()["parent"],
            ""
        );
        let prepared = call(json!({"op":"office_prepare","peer":"fixture"}));
        let operation = prepared["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["kind"] == "agenda-document")
            .unwrap();
        assert_eq!(operation["baseRevision"], 2);
        assert_eq!(operation["payload"]["parent"], "");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn agenda_location_waits_for_server_history_after_cursor_reset() {
        let path =
            std::env::temp_dir().join(format!("pocket-agenda-reset-{}.db", std::process::id()));
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r).unwrap()
        };
        call(json!({"op":"save","id":123,"kind":"agenda","title":"Persoonlijk","body":[]}));
        call(json!({"op":"office_location_capability","enabled":true}));
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[],"cursor":0,"hasMore":false}}),
        );
        call(json!({"op":"office_prepare","peer":"fixture"}));
        call(json!({"op":"office_reset_cursor"}));
        let held = call(json!({"op":"office_prepare","peer":"fixture"}));
        assert!(!held["operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["kind"] == "agenda-document"));
        call(
            json!({"op":"office_apply","response":{"receipts":[],"changes":[],"cursor":0,"hasMore":false}}),
        );
        let resumed = call(json!({"op":"office_prepare","peer":"fixture"}));
        assert!(resumed["operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["kind"] == "agenda-document"));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn moving_agenda_with_external_entries_preserves_content_and_delete_protection() {
        let path =
            std::env::temp_dir().join(format!("pocket-agenda-move-{}.db", std::process::id()));
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r)
        };
        call(json!({"op":"list"})).unwrap();
        let db = Connection::open(&path).unwrap();
        let body = json!([{"id":"external-event","done":false,"external":{"sourceId":"calendar"}}])
            .to_string();
        db.execute(
            "INSERT INTO documents(id,kind,title,body) VALUES(123,'agenda','Agenda',?)",
            [&body],
        )
        .unwrap();
        drop(db);
        call(json!({"op":"system_save","key":"item:folder","kind":"folder","name":"Map"})).unwrap();
        call(json!({"op":"system_move","key":"doc:123","parent":"item:folder"})).unwrap();
        let list = call(json!({"op":"system_list"})).unwrap();
        assert_eq!(
            list.as_array()
                .unwrap()
                .iter()
                .find(|x| x["key"] == "doc:123")
                .unwrap()["parent"],
            "item:folder"
        );
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.query_row("SELECT body FROM documents WHERE id=123", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            body
        );
        drop(db);
        assert!(call(json!({"op":"system_delete","key":"doc:123"})).is_err());
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn system_folders_and_launchers() {
        let path = std::env::temp_dir().join(format!("pocket-system-{}.db", std::process::id()));
        let db = path.to_str().unwrap();
        let call = |mut r: Value| {
            r["db"] = json!(db);
            request(&r)
        };
        let doc =
            call(json!({"op":"save","kind":"word","title":"Keep","body":{"text":"untouched"}}))
                .unwrap();
        for (key, parent) in [("item:a", ""), ("item:b", "item:a")] {
            call(json!({"op":"system_save","key":key,"parent":parent,"kind":"folder","name":key}))
                .unwrap();
        }
        call(json!({"op":"system_save","key":"item:launch","parent":"item:b","kind":"launch","name":"Settings","target":"com.android.settings/.Settings"})).unwrap();
        let key = format!("doc:{}", doc["id"]);
        call(json!({"op":"system_move","key":key,"parent":"item:b"})).unwrap();
        assert!(call(json!({"op":"system_move","key":"item:a","parent":"item:b"})).is_err());
        assert!(call(json!({"op":"system_move","key":key,"parent":"missing"})).is_err());
        assert!(call(json!({"op":"system_delete","key":"item:b"})).is_err());
        let items = call(json!({"op":"system_list"})).unwrap();
        let moved = items
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["key"] == key)
            .unwrap();
        assert_eq!(moved["parent"], "item:b");
        assert_eq!(moved["document"]["body"]["text"], "untouched");
        call(json!({"op":"system_move","key":key,"parent":""})).unwrap();
        for k in ["item:launch", "item:b", "item:a"] {
            call(json!({"op":"system_delete","key":k})).unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn system_deletes_documents_and_shortcuts() {
        let path = std::env::temp_dir().join(format!("pocket-delete-{}.db", std::process::id()));
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r)
        };
        let doc = call(
            json!({"op":"save","kind":"word","title":"Delete me","body":{"text":"temporary"}}),
        )
        .unwrap();
        call(json!({"op":"system_save","key":"item:folder","kind":"folder","name":"Folder"}))
            .unwrap();
        let key = format!("doc:{}", doc["id"]);
        call(json!({"op":"system_move","key":key,"parent":"item:folder"})).unwrap();
        assert!(call(json!({"op":"system_delete","key":"item:folder"})).is_err());
        call(json!({"op":"system_delete","key":key})).unwrap();
        assert!(call(json!({"op":"list"}))
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty());
        call(json!({"op":"system_delete","key":"item:folder"})).unwrap();
        call(json!({"op":"system_delete","key":"app:Word"})).unwrap();
        for _ in 0..2 {
            assert!(call(json!({"op":"system_list"}))
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["key"] != "app:Word"));
        }
        call(json!({"op":"system_restore_app","key":"app:Word","target":"Word"})).unwrap();
        call(json!({"op":"system_restore_app","key":"app:SSH","target":"SSH"})).unwrap();
        assert!(call(json!({"op":"system_list"}))
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["key"] == "app:SSH"));
        assert!(call(json!({"op":"system_list"}))
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["key"] == "app:Word"));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn system_list_reports_modified_epoch_ms() {
        let path = std::env::temp_dir().join(format!("pocket-modified-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let call = |mut r: Value| {
            r["db"] = json!(path.to_str().unwrap());
            request(&r)
        };
        let find = |key: &str| -> Value {
            call(json!({"op":"system_list"}))
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["key"] == key)
                .cloned()
                .unwrap()
        };
        let before = chrono::Utc::now().timestamp_millis();
        // A Word save is captured for sync, which records the edit time.
        let word =
            call(json!({"op":"save","kind":"word","title":"Edited","body":{"text":"a"}})).unwrap();
        let edited = find(&format!("doc:{}", word["id"]))["modified"]
            .as_i64()
            .unwrap();
        assert!(edited >= before && edited <= chrono::Utc::now().timestamp_millis());
        // Without an edit record an epoch-ms id (creation time from the apps) is used.
        let created = 1_793_839_622_634_i64;
        call(json!({"op":"save","kind":"agenda","title":"Persoonlijk","body":[],"id":created}))
            .unwrap();
        assert_eq!(find(&format!("doc:{created}"))["modified"], json!(created));
        // Apps and folders have no timestamp.
        assert!(find("app:Word")["modified"].is_null());
        std::fs::remove_file(&path).unwrap();
    }
    #[test]
    fn persistence() {
        let path = std::env::temp_dir().join(format!("pocket-test-{}.db", std::process::id()));
        let db = path.to_str().unwrap();
        let r = request(
            &json!({"db":db,"op":"save","kind":"word","title":"Emoji 📝","body":{"text":"hé 👋"}}),
        )
        .unwrap();
        let docs = request(&json!({"db":db,"op":"list"})).unwrap();
        assert_eq!(docs[0]["body"]["text"], "hé 👋");
        assert_eq!(
            request(&json!({"db":db,"op":"get","id":r["id"]})).unwrap(),
            docs[0]
        );
        request(&json!({"db":db,"op":"delete","id":r["id"]})).unwrap();
        assert_eq!(
            request(&json!({"db":db,"op":"get","id":r["id"]})).unwrap(),
            Value::Null
        );
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod recovery_tests;
