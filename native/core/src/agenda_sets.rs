//! Calendar view sets are preferences, independent of event projections and writes.
use rusqlite::{params, Connection};
use serde_json::{json, Value};
pub fn command(c: &Connection, r: &Value) -> Result<Value, String> {
    match r["op"].as_str().unwrap_or("") {
        "office_agenda_sets" => {
            let mut q=c.prepare("SELECT id,payload FROM office_entities WHERE kind='agenda-view-set' AND deleted=0 ORDER BY rowid").map_err(|e|e.to_string())?;
            let rows = q
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            let mut out = vec![];
            for row in rows {
                let (id, p) = row.map_err(|e| e.to_string())?;
                out.push(json!({"id":id,"payload":serde_json::from_str::<Value>(&p).map_err(|e|e.to_string())?}));
            }
            Ok(json!(out))
        }
        "office_agenda_set" => {
            let id = r["id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or(crate::sync::uuid(c)?);
            if id == "all" || id.is_empty() {
                return Err("Ongeldige setidentiteit".into());
            }
            let p = &r["payload"];
            let title = p["title"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.chars().count() <= 100)
                .ok_or("Ongeldige setnaam")?;
            let members = p["members"]
                .as_array()
                .filter(|m| m.len() <= 500)
                .ok_or("Ongeldige kalenderselectie")?;
            if members
                .iter()
                .any(|v| v.as_str().is_none_or(|s| s.is_empty() || s.len() > 128))
            {
                return Err("Ongeldige kalenderbron".into());
            }
            crate::sync::upsert(
                c,
                &id,
                "agenda-view-set",
                &json!({"title":title.trim(),"members":members}),
                r["deleted"] == true,
            )?;
            Ok(json!({"id":id}))
        }
        "office_agenda_sets_capability" => {
            let enabled = r["enabled"] == true;
            if enabled && crate::sync::state(c, "agenda_sets")? != "1" {
                crate::sync::set(c, "cursor", "0")?;
            }
            crate::sync::set(c, "agenda_sets", if enabled { "1" } else { "0" })?;
            Ok(json!(true))
        }
        _ => Err("Onbekende kalendersetactie".into()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sets_survive_capture_and_do_not_change_events() {
        let c = Connection::open_in_memory().unwrap();
        crate::sync::init(&c).unwrap();
        c.execute_batch(
            "CREATE TABLE documents(id INTEGER PRIMARY KEY,kind TEXT,title TEXT,body TEXT)",
        )
        .unwrap();
        let set=command(&c,&json!({"op":"office_agenda_set","payload":{"title":"Familie","members":["local","calendar-a"]}})).unwrap();
        crate::sync::capture(&c).unwrap();
        let all = command(&c, &json!({"op":"office_agenda_sets"})).unwrap();
        assert_eq!(all[0]["payload"]["members"], json!(["local", "calendar-a"]));
        command(&c,&json!({"op":"office_agenda_set","id":set["id"],"payload":{"title":"Mijn","members":[]},"deleted":true})).unwrap();
        assert_eq!(
            command(&c, &json!({"op":"office_agenda_sets"})).unwrap(),
            json!([])
        );
    }
}
