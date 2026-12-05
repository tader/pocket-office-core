//! Durable per-entity outbox. Network transport stays outside the Rust core.
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
type Result<T> = std::result::Result<T, String>;
fn err(e: impl ToString) -> String {
    e.to_string()
}
pub(crate) fn uuid(c: &Connection) -> Result<String> {
    let h: String = c
        .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
        .map_err(err)?;
    Ok(format!(
        "{}-{}-4{}-a{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..]
    ))
}
pub(crate) fn state(c: &Connection, key: &str) -> Result<String> {
    Ok(
        c.query_row("SELECT value FROM office_state WHERE key=?", [key], |r| {
            r.get(0)
        })
        .optional()
        .map_err(err)?
        .unwrap_or_default(),
    )
}
pub(crate) fn set(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO office_state VALUES(?,?)",
        params![key, value],
    )
    .map_err(err)?;
    Ok(())
}
pub fn init(c: &Connection) -> Result<()> {
    crate::publication::init(c)?;
    c.execute_batch("CREATE TABLE IF NOT EXISTS document_versions(id INTEGER PRIMARY KEY,editor TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS office_calendar_intents(id TEXT PRIMARY KEY,input TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS office_state(key TEXT PRIMARY KEY,value TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS office_map(local TEXT PRIMARY KEY,entity TEXT UNIQUE NOT NULL);
 CREATE TABLE IF NOT EXISTS office_agenda_alias(loser TEXT PRIMARY KEY,winner TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS office_agenda_delete_children(document TEXT NOT NULL,entity TEXT NOT NULL,PRIMARY KEY(document,entity));
 CREATE TABLE IF NOT EXISTS office_entity_cursor(entity TEXT PRIMARY KEY,revision INTEGER NOT NULL,cursor INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS office_entities(id TEXT PRIMARY KEY,kind TEXT NOT NULL,payload TEXT NOT NULL,revision INTEGER NOT NULL DEFAULT 0,dirty INTEGER NOT NULL DEFAULT 0,deleted INTEGER NOT NULL DEFAULT 0,blocked INTEGER NOT NULL DEFAULT 0);
 CREATE TABLE IF NOT EXISTS office_outbox(op TEXT PRIMARY KEY,entity TEXT UNIQUE NOT NULL,wire TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS office_inbox(entity TEXT PRIMARY KEY,record TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS office_conflicts(id TEXT PRIMARY KEY,entity TEXT NOT NULL,payload TEXT NOT NULL);CREATE TABLE IF NOT EXISTS office_conflict_meta(id TEXT PRIMARY KEY,deleted INTEGER NOT NULL);CREATE TABLE IF NOT EXISTS office_conflict_decisions(id TEXT PRIMARY KEY,decision TEXT NOT NULL,created INTEGER NOT NULL);").map_err(err)?;
    Ok(())
}
pub(crate) fn mapped(c: &Connection, local: &str, preferred: Option<&str>) -> Result<String> {
    if let Some(id) = c
        .query_row(
            "SELECT entity FROM office_map WHERE local=?",
            [local],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)?
    {
        return Ok(id);
    }
    let id = match preferred {
        Some(id) => id.to_string(),
        None => uuid(c)?,
    };
    c.execute("INSERT INTO office_map VALUES(?,?)", params![local, id])
        .map_err(err)?;
    Ok(id)
}
pub(crate) fn local(c: &Connection, id: &str) -> Result<Option<String>> {
    c.query_row("SELECT local FROM office_map WHERE entity=?", [id], |r| {
        r.get(0)
    })
    .optional()
    .map_err(err)
}
pub(crate) fn next_doc(c: &Connection) -> Result<i64> {
    c.query_row(
        "SELECT COALESCE(MIN(CASE WHEN id<0 THEN id END),0)-1 FROM documents",
        [],
        |r| r.get(0),
    )
    .map_err(err)
}
pub(crate) fn existing_agenda_doc(c: &Connection) -> Result<Option<i64>> {
    if let Some(key) = local(c, "agenda-document:primary")? {
        if let Some(id) = key
            .strip_prefix("agenda-document:")
            .and_then(|v| v.parse::<i64>().ok())
        {
            let exists: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM documents WHERE id=? AND kind='agenda')",
                    [id],
                    |r| r.get(0),
                )
                .map_err(err)?;
            if exists {
                return Ok(Some(id));
            }
        }
    }
    c.query_row(
        "SELECT id FROM documents d WHERE kind='agenda' AND NOT EXISTS(SELECT 1 FROM office_map m WHERE m.local='agenda-document:'||d.id) ORDER BY id DESC LIMIT 1",
        [],
        |r| r.get(0),
    )
    .optional()
    .map_err(err)
}
pub(crate) fn agenda_doc(c: &Connection) -> Result<i64> {
    let id = existing_agenda_doc(c)?;
    if let Some(id) = id {
        return Ok(id);
    }
    let id = next_doc(c)?;
    c.execute(
        "INSERT INTO documents VALUES(?,'agenda','Persoonlijk','[]')",
        [id],
    )
    .map_err(err)?;
    Ok(id)
}
fn map_primary_agenda(c: &Connection, doc: i64) -> Result<String> {
    let id = "agenda-document:primary";
    let key = format!("agenda-document:{doc}");
    match local(c, id)? {
        Some(existing) if existing != key => {
            c.execute(
                "UPDATE office_map SET local=? WHERE entity=?",
                params![key, id],
            )
            .map_err(err)?;
            Ok(id.into())
        }
        Some(_) => Ok(id.into()),
        None => mapped(c, &key, Some(id)),
    }
}
pub(crate) fn upsert(
    c: &Connection,
    id: &str,
    kind: &str,
    payload: &Value,
    deleted: bool,
) -> Result<()> {
    let old: Option<(String, bool)> = c
        .query_row(
            "SELECT payload,deleted FROM office_entities WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(err)?;
    let raw = payload.to_string();
    if old.as_ref().is_some_and(|v| v.0 == raw && v.1 == deleted) {
        return Ok(());
    }
    c.execute("INSERT INTO office_entities(id,kind,payload,dirty,deleted) VALUES(?,?,?,1,?) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload,dirty=1,deleted=excluded.deleted",params![id,kind,raw,deleted]).map_err(err)?;
    if matches!(kind, "word" | "sheet") {
        crate::publication::changed(c, id, chrono::Utc::now().timestamp_millis())?;
    }
    Ok(())
}
fn parent_id(c: &Connection, key: &str) -> Result<String> {
    if key.is_empty() {
        Ok(String::new())
    } else {
        mapped(c, &format!("system:{key}"), None)
    }
}
fn stable_parent(c: &Connection, id: &str, parent: &str) -> Result<String> {
    if !parent.is_empty() {
        return parent_id(c, parent);
    }
    let raw: Option<String> = c
        .query_row(
            "SELECT payload FROM office_entities WHERE id=?",
            [id],
            |v| v.get(0),
        )
        .optional()
        .map_err(err)?;
    if let Some(prior) = raw
        .and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .and_then(|v| v["parent"].as_str().map(str::to_string))
        .filter(|v| !v.is_empty())
    {
        let known: i64 = c
            .query_row(
                "SELECT count(*) FROM office_entities WHERE id=?",
                [&prior],
                |v| v.get(0),
            )
            .map_err(err)?;
        if known == 0 {
            return Ok(prior);
        }
    }
    Ok(String::new())
}
/// Capture only changed contents; op identities are frozen separately until acknowledged.
pub fn capture(c: &Connection) -> Result<()> {
    let mut seen = HashSet::new();
    let has_system: i64 = c
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='system_items'",
            [],
            |r| r.get(0),
        )
        .map_err(err)?;
    let mut parents = HashMap::new();
    if has_system > 0 {
        let mut s = c
            .prepare("SELECT key,parent,kind,name,target FROM system_items")
            .map_err(err)?;
        let rows = s
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .map_err(err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(err)?;
        for (key, parent, kind, name, target) in rows {
            if key.starts_with("doc:") {
                parents.insert(key, parent);
                continue;
            }
            if kind == "hidden" {
                continue;
            }
            let preferred = if kind == "app" {
                Some(format!("suite-shortcut:{target}"))
            } else {
                None
            };
            let id = mapped(c, &format!("system:{key}"), preferred.as_deref())?;
            seen.insert(id.clone());
            upsert(
                c,
                &id,
                if kind == "folder" {
                    "folder"
                } else {
                    "shortcut"
                },
                &json!({"name":name,"parent":stable_parent(c,&id,&parent)?,"kind":kind,"target":target}),
                false,
            )?;
        }
    }
    let mut s = c
        .prepare("SELECT id,kind,title,body FROM documents")
        .map_err(err)?;
    let docs = s
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(err)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(err)?;
    let primary = existing_agenda_doc(c)?;
    let secondary_enabled = state(c, "agenda_membership")? == "1"
        && state(c, "agenda_location")? == "1"
        && state(c, "agenda_location_bootstrap")? != "1";
    let mut secondary_ids = HashMap::<i64, String>::new();
    if secondary_enabled {
        for (doc, kind, title, _) in &docs {
            if kind != "agenda" || Some(*doc) == primary {
                continue;
            }
            let id = crate::agenda_documents::secondary_id(c, *doc)?;
            let remote_deleted:bool=c.query_row("SELECT COALESCE((SELECT deleted FROM office_entities WHERE id=?),0)",[&id],|r|r.get(0)).map_err(err)?;
            if remote_deleted && !crate::agenda_documents::pending(c,*doc)? {continue}
            let key = format!("doc:{doc}");
            let parent = parents.get(&key).map(String::as_str).unwrap_or("");
            let parent = if crate::agenda_documents::pending(c, *doc)? {
                parent_id(c, parent)?
            } else {
                stable_parent(c, &id, parent)?
            };
            upsert(
                c,
                &id,
                "agenda-document",
                &json!({"parent":parent,"title":title}),
                false,
            )?;
            if crate::agenda_documents::pending(c, *doc)? {
                let acknowledged: bool = c.query_row("SELECT revision>0 AND dirty=0 AND blocked=0 AND NOT EXISTS(SELECT 1 FROM office_outbox WHERE entity=?1) FROM office_entities WHERE id=?1",[&id],|r|r.get(0)).map_err(err)?;
                if acknowledged { crate::agenda_documents::set_pending(c, *doc, false)?; }
            }
            seen.insert(id.clone());
            secondary_ids.insert(*doc, id);
        }
        // A locally deleted secondary agenda must not reappear on another
        // device. Only identities already mapped on this device are considered.
        let mut stale=c.prepare("SELECT e.id,e.payload FROM office_map m JOIN office_entities e ON e.id=m.entity WHERE m.local LIKE 'agenda-document:%' AND e.kind='agenda-document' AND e.id!='agenda-document:primary' AND e.deleted=0 AND NOT EXISTS(SELECT 1 FROM documents d WHERE d.kind='agenda' AND m.local='agenda-document:'||d.id)").map_err(err)?;
        let stale=stale.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(err)?.collect::<std::result::Result<Vec<_>,_>>().map_err(err)?;
        for(id,raw) in stale {
            let mut deleted:Value=serde_json::from_str(&raw).map_err(err)?;
            deleted["seenThrough"]=json!(state(c,"cursor")?.parse::<i64>().unwrap_or(0));
            upsert(c,&id,"agenda-document",&deleted,true)?;
            let mut members=c.prepare("SELECT id,payload FROM office_entities WHERE kind='agenda-membership' AND deleted=0 AND json_extract(payload,'$.documentId')=?").map_err(err)?;
            let members=members.query_map([&id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(err)?.collect::<std::result::Result<Vec<_>,_>>().map_err(err)?;
            for(member,payload) in members {
                let value:Value=serde_json::from_str(&payload).map_err(err)?;
                for child in [Some(member.as_str()),value["eventId"].as_str()].into_iter().flatten() {
                    c.execute("INSERT OR IGNORE INTO office_agenda_delete_children VALUES(?,?)",params![id,child]).map_err(err)?;
                }
                upsert(c,&member,"agenda-membership",&value,true)?;
            }
        }
    }
    for (doc, kind, title, body) in docs {
        let mut body: Value = serde_json::from_str(&body).map_err(err)?;
        if kind == "word" || kind == "sheet" {
            let key = format!("doc:{doc}");
            let id = mapped(c, &key, None)?;
            seen.insert(id.clone());
            upsert(
                c,
                &id,
                &kind,
                &json!({"title":title,"body":body,"parent":stable_parent(c,&id,parents.get(&key).map(String::as_str).unwrap_or(""))?}),
                false,
            )?;
        } else if kind == "agenda" {
            let entries = body.as_array_mut().ok_or("Invalid legacy agenda")?;
            let mut changed = false;
            for entry in entries.iter_mut() {
                let entry_id = match entry
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    Some(id) => id.to_string(),
                    None => uuid(c)?,
                };
                if entry
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .is_none()
                {
                    entry["id"] = json!(entry_id);
                    changed = true
                }
                let id = mapped(c, &format!("agenda:{doc}:{entry_id}"), Some(&entry_id))?;
                seen.insert(id.clone());
                if let Some(document) = secondary_ids.get(&doc) {
                    if id.len() > 128 {
                        return Err(
                            "Afspraakidentiteit is te lang om deze agenda te synchroniseren".into(),
                        );
                    }
                    let membership = format!("agenda-membership:{id}");
                    upsert(
                        c,
                        &membership,
                        "agenda-membership",
                        &json!({"eventId":id,"documentId":document}),
                        false,
                    )?;
                    seen.insert(membership);
                }
                let mut payload = entry.clone();
                payload
                    .as_object_mut()
                    .ok_or("Invalid agenda entry")?
                    .remove("id");
                if payload.get("external").is_some() {
                    // Provider data remains immutable. Completion is a separate synchronizable annotation.
                    let previous: Option<String> = c
                        .query_row(
                            "SELECT payload FROM office_entities WHERE id=?",
                            [&id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(err)?;
                    if let Some(previous) = previous {
                        let old: Value = serde_json::from_str(&previous).map_err(err)?;
                        let mut check = payload.clone();
                        check["done"] = old.get("done").cloned().unwrap_or(json!(false));
                        if check != old {
                            return Err("Geïmporteerde afspraken zijn alleen-lezen; doorstrepen blijft mogelijk".into());
                        }
                        let mark_id = format!("agenda-mark:{id}");
                        let mark: Option<String> = c
                            .query_row(
                                "SELECT payload FROM office_entities WHERE id=?",
                                [&mark_id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(err)?;
                        // An explicit mark is authoritative over stale legacy document copies.
                        let has_mark = mark.is_some();
                        let done = payload["done"].as_bool().unwrap_or(false);
                        let prior = mark
                            .and_then(|v| serde_json::from_str::<Value>(&v).ok())
                            .map(|v| v["done"].as_bool().unwrap_or(false))
                            .unwrap_or_else(|| old["done"].as_bool().unwrap_or(false));
                        if !has_mark && done != prior {
                            upsert(
                                c,
                                &mark_id,
                                "agenda-mark",
                                &json!({"eventId":id,"done":done}),
                                false,
                            )?
                        }
                        seen.insert(mark_id);
                        continue;
                    }
                }
                upsert(c, &id, "agenda-item", &payload, false)?;
            }
            if changed {
                c.execute(
                    "UPDATE documents SET body=? WHERE id=?",
                    params![body.to_string(), doc],
                )
                .map_err(err)?;
            }
        }
    }
    // The current Agenda UI exposes one shared agenda. Its location is a separate
    // entity: older clients keep synchronizing appointments without rewriting it.
    // Wait for the complete initial server history before publishing any local
    // default, otherwise a newly installed client could move an existing agenda.
    if state(c, "agenda_location")? == "1" && state(c, "agenda_location_bootstrap")? != "1" {
        let doc = existing_agenda_doc(c)?;
        if let Some(doc) = doc {
            let key = format!("doc:{doc}");
            let previous = local(c, "agenda-document:primary")?;
            let id = map_primary_agenda(c, doc)?;
            seen.insert(id.clone());
            if previous.as_deref() != Some(format!("agenda-document:{doc}").as_str())
                && state(c, "agenda_location_pending")? != "1"
            {
                materialize(c)?;
            }
            let current_parent: Option<String> = c
                .query_row("SELECT parent FROM system_items WHERE key=?", [&key], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(err)?;
            let parent = current_parent
                .as_deref()
                .or_else(|| parents.get(&key).map(String::as_str))
                .unwrap_or("");
            let parent = if state(c, "agenda_location_pending")? == "1" {
                parent_id(c, parent)?
            } else {
                stable_parent(c, &id, parent)?
            };
            upsert(c, &id, "agenda-document", &json!({"parent":parent}), false)?;
            if state(c, "agenda_location_pending")? == "1" {
                let acknowledged: bool = c.query_row(
                    "SELECT revision>0 AND dirty=0 AND blocked=0 AND NOT EXISTS(SELECT 1 FROM office_outbox WHERE entity=?1) FROM office_entities WHERE id=?1",
                    [&id], |r| r.get(0),
                ).map_err(err)?;
                if acknowledged {
                    set(c, "agenda_location_pending", "0")?;
                }
            }
        }
    }
    let mut s = c
        .prepare("SELECT id,kind,payload FROM office_entities WHERE deleted=0")
        .map_err(err)?;
    let rows = s
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(err)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(err)?;
    for (id, kind, payload) in rows {
        if !seen.contains(&id)
            && ![
                "agenda-mark",
                "calendar-source",
                "calendar-command",
                "agenda-view-set",
                "calendar-appearance",
                "agenda-document",
                "agenda-membership",
            ]
            .contains(&kind.as_str())
        {
            let p: Value = serde_json::from_str(&payload).map_err(err)?;
            if p.get("external").is_some() {
                continue;
            }
            upsert(c, &id, &kind, &p, true)?
        }
    }
    Ok(())
}
fn protected(record: &Value, keys: &HashSet<String>, c: &Connection) -> Result<bool> {
    Ok(
        local(c, record["entityId"].as_str().ok_or("Missing entity")?)?
            .is_some_and(|key| keys.contains(&key)),
    )
}
fn remote(c: &Connection, r: &Value, keys: &HashSet<String>, changed: &mut Vec<i64>) -> Result<()> {
    let id = r["entityId"].as_str().ok_or("Missing remote identity")?;
    let kind = r["kind"].as_str().ok_or("Missing remote kind")?;
    if ![
        "word",
        "sheet",
        "agenda-item",
        "agenda-mark",
        "calendar-source",
        "calendar-command",
        "agenda-view-set",
                "calendar-appearance",
        "agenda-document",
        "agenda-membership",
        "folder",
        "shortcut",
    ]
    .contains(&kind)
    {
        return Ok(());
    }
    let rev = r["revision"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or("Invalid remote revision")?;
    if let Some(cursor)=r["cursor"].as_i64().filter(|v|*v>0) {
        c.execute("INSERT INTO office_entity_cursor VALUES(?,?,?) ON CONFLICT(entity) DO UPDATE SET revision=excluded.revision,cursor=excluded.cursor WHERE excluded.revision>=office_entity_cursor.revision",params![id,rev,cursor]).map_err(err)?;
    }
    let mut old: Option<(i64, bool, String, bool)> = c
        .query_row(
            "SELECT revision,dirty,payload,deleted FROM office_entities WHERE id=?",
            [id],
            |v| Ok((v.get(0)?, v.get(1)?, v.get(2)?, v.get(3)?)),
        )
        .optional()
        .map_err(err)?;
    if old.as_ref().is_some_and(|v| v.0 >= rev) {
        return Ok(());
    }
    if protected(r, keys, c)? {
        c.execute("INSERT INTO office_inbox VALUES(?,?) ON CONFLICT(entity) DO UPDATE SET record=excluded.record WHERE json_extract(excluded.record,'$.revision')>json_extract(office_inbox.record,'$.revision')",params![id,r.to_string()]).map_err(err)?;
        return Ok(());
    }
    // A concurrent agenda move expresses an intent to keep its contents.
    // Preserve locally owned appointments if a remote deletion arrives while
    // that move is still unacknowledged, using the ordinary conflict-copy path.
    if kind=="agenda-item"&&r["deleted"]==true {
        if let Some((_,dirty,payload,deleted))=old.as_mut(){
            if !*dirty&&!*deleted&&serde_json::from_str::<Value>(payload).map_err(err)?.get("external").is_none(){
                let doc=local(c,id)?.and_then(|key|key.strip_prefix("agenda:").and_then(|s|s.split(':').next()).and_then(|s|s.parse::<i64>().ok()));
                if let Some(doc)=doc {
                    let primary=existing_agenda_doc(c)?;
                    let moving=if primary==Some(doc){state(c,"agenda_location_pending")?=="1"}else{crate::agenda_documents::pending(c,doc)?};
                    if moving{*dirty=true;}
                }
            }
        }
    }
    if let Some((_, true, payload, deleted)) = old.as_ref().filter(|_| kind != "agenda-document") {
        if payload != &r["payload"].to_string()
            || *deleted != r["deleted"].as_bool().unwrap_or(false)
        {
            let conflict_id = uuid(c)?;
            c.execute(
                "INSERT INTO office_conflicts VALUES(?,?,?)",
                params![conflict_id, id, payload],
            )
            .map_err(err)?;
            c.execute(
                "INSERT INTO office_conflict_meta VALUES(?,?)",
                params![conflict_id, deleted],
            )
            .map_err(err)?;
            if !deleted
                && ["word", "sheet", "agenda-item", "folder", "shortcut"].contains(&kind)
                && r["payload"].get("external").is_none()
                && !(kind == "shortcut"
                    && serde_json::from_str::<Value>(payload)
                        .ok()
                        .is_some_and(|p| p["kind"] == "app"))
            {
                let mut copy: Value = serde_json::from_str(payload).map_err(err)?;
                let name = if kind == "folder" || kind == "shortcut" {
                    "name"
                } else {
                    "title"
                };
                copy[name] = json!(format!(
                    "{} (conflict lokaal)",
                    copy[name].as_str().unwrap_or("Kopie")
                ));
                let fork = uuid(c)?;
                if kind=="agenda-item" {
                    if let Some(doc)=local(c,id)?.and_then(|key|key.strip_prefix("agenda:").and_then(|s|s.split(':').next()).and_then(|s|s.parse::<i64>().ok())) {
                        mapped(c,&format!("agenda:{doc}:{fork}"),Some(&fork))?;
                    }
                }
                upsert(c, &fork, kind, &copy, false)?;
            }
        }
    }
    c.execute("DELETE FROM office_outbox WHERE entity=?", [id])
        .map_err(err)?;
    c.execute("DELETE FROM office_publication WHERE entity=?", [id])
        .map_err(err)?;
    c.execute("INSERT INTO office_entities(id,kind,payload,revision,deleted) VALUES(?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload,revision=excluded.revision,dirty=0,deleted=excluded.deleted,blocked=0",params![id,kind,r["payload"].to_string(),rev,r["deleted"].as_bool().unwrap_or(false)]).map_err(err)?;
    c.execute("DELETE FROM office_inbox WHERE entity=?", [id])
        .map_err(err)?;
    if let Some(key) = local(c, id)? {
        if let Some(doc) = key.strip_prefix("doc:").and_then(|s| s.parse::<i64>().ok()) {
            changed.push(doc)
        }
    }
    Ok(())
}
/// Rebuild local projections after a page. Agenda is still one local document, never one sync entity.
fn materialize(c: &Connection) -> Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS system_items(key TEXT PRIMARY KEY,parent TEXT NOT NULL,kind TEXT NOT NULL,name TEXT NOT NULL,target TEXT NOT NULL)").map_err(err)?;
    let mut s = c
        .prepare("SELECT id,kind,payload,deleted FROM office_entities ORDER BY CASE WHEN kind='folder' THEN 0 WHEN kind='agenda-document' THEN 2 ELSE 1 END,rowid")
        .map_err(err)?;
    let records = s
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, bool>(3)?,
            ))
        })
        .map_err(err)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(err)?;
    if records
        .iter()
        .any(|(id, _, _, _)| id == "agenda-document:primary")
    {
        let doc = existing_agenda_doc(c)?;
        if let Some(doc) = doc {
            map_primary_agenda(c, doc)?;
        }
    }
    for (id, kind, raw, _) in &records {
        if local(c, id)?.is_none() {
            let p: Value = serde_json::from_str(raw).map_err(err)?;
            let key = match kind.as_str() {
                "word" | "sheet" => format!("doc:{}", next_doc(c)?),
                "agenda-item" if p.get("external").is_some() => continue,
                "agenda-item" => format!("agenda:{}:{id}", agenda_doc(c)?),
                "agenda-document" if id == "agenda-document:primary" => continue,
                "folder" | "shortcut" => {
                    if p["kind"] == "app" {
                        format!(
                            "system:app:{}",
                            p["target"].as_str().ok_or("Invalid app shortcut")?
                        )
                    } else {
                        format!("system:item:sync:{id}")
                    }
                }
                _ => continue,
            };
            c.execute("INSERT INTO office_map VALUES(?,?)", params![key, id])
                .map_err(err)?;
            // Reserve new negative document IDs before allocating the next one.
            if let Some(doc) = key.strip_prefix("doc:") {
                c.execute(
                    "INSERT OR IGNORE INTO documents VALUES(?,?,'','{}')",
                    params![doc.parse::<i64>().map_err(err)?, kind],
                )
                .map_err(err)?;
            }
        }
    }
    // An agenda-item above may have created the first local projection.
    if records
        .iter()
        .any(|(id, _, _, _)| id == "agenda-document:primary")
    {
        let doc = existing_agenda_doc(c)?;
        if let Some(doc) = doc {
            map_primary_agenda(c, doc)?;
        }
    }
    let affected = crate::agenda_documents::materialize(c, &records)?;
    let mut agenda = HashMap::<i64, Vec<Value>>::new();
    for doc in affected { agenda.entry(doc).or_default(); }
    let mut marks = HashMap::<String, bool>::new();
    for (_, kind, raw, deleted) in &records {
        if kind == "agenda-mark" && !deleted {
            let p: Value = serde_json::from_str(raw).map_err(err)?;
            if let Some(id) = p["eventId"].as_str() {
                marks.insert(id.into(), p["done"].as_bool().unwrap_or(false));
            }
        }
    }
    for (id, kind, raw, deleted) in &records {
        let p: Value = serde_json::from_str(raw).map_err(err)?;
        let Some(key) = local(c, id)? else { continue };
        let parent = p["parent"]
            .as_str()
            .filter(|v| !v.is_empty())
            .and_then(|v| local(c, v).ok().flatten())
            .and_then(|k| k.strip_prefix("system:").map(str::to_string))
            .unwrap_or_default();
        if let Some(doc) = key.strip_prefix("doc:") {
            let doc = doc.parse::<i64>().map_err(err)?;
            if *deleted {
                c.execute("DELETE FROM documents WHERE id=?", [doc])
                    .map_err(err)?;
                c.execute("DELETE FROM system_items WHERE key=?", [&key])
                    .map_err(err)?;
            } else {
                let title = p["title"].as_str().unwrap_or("Document");
                let body = p.get("body").cloned().unwrap_or_else(|| {
                    let mut p = p.clone();
                    if let Some(o) = p.as_object_mut() {
                        o.remove("title");
                        o.remove("parent");
                    }
                    p
                });
                let previous: Option<(String, String)> = c
                    .query_row("SELECT title,body FROM documents WHERE id=?", [doc], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()
                    .map_err(err)?;
                if previous
                    .as_ref()
                    .is_none_or(|v| v.0 != title || v.1 != body.to_string())
                {
                    c.execute("INSERT INTO document_versions VALUES(?,'server') ON CONFLICT(id) DO UPDATE SET editor='server'",[doc]).map_err(err)?;
                }
                c.execute("INSERT INTO documents VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET title=excluded.title,body=excluded.body",params![doc,kind,title,body.to_string()]).map_err(err)?;
                c.execute("INSERT INTO system_items VALUES(?,?,'document',?,'') ON CONFLICT(key) DO UPDATE SET parent=excluded.parent,name=excluded.name",params![key,parent,title]).map_err(err)?;
            }
        } else if let Some(doc) = key.strip_prefix("agenda-document:") {
            let doc = doc.parse::<i64>().map_err(err)?;
            let pending=if id=="agenda-document:primary" {state(c,"agenda_location_pending")?=="1"} else {crate::agenda_documents::pending(c,doc)?};
            if !deleted && !pending {
                let parent_id = p["parent"].as_str().unwrap_or("");
                // Folder and location can arrive on different pages. Never
                // temporarily move the agenda to root for an unknown folder.
                let folder_exists = !parent.is_empty()
                    && c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM system_items WHERE key=? AND kind='folder')",
                        [&parent],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(err)?;
                if parent_id.is_empty() || folder_exists {
                    let title: Option<String> = c
                        .query_row(
                            "SELECT title FROM documents WHERE id=? AND kind='agenda'",
                            [doc],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(err)?;
                    let Some(title) = title else { continue };
                    c.execute("INSERT INTO system_items VALUES(?,?,'document',?,'') ON CONFLICT(key) DO UPDATE SET parent=excluded.parent", params![format!("doc:{doc}"),parent,title]).map_err(err)?;
                }
            }
        } else if let Some(key) = key.strip_prefix("system:") {
            if *deleted {
                if key.starts_with("app:") {
                    c.execute("INSERT INTO system_items VALUES(?,'','hidden','','') ON CONFLICT(key) DO UPDATE SET kind='hidden'",[key]).map_err(err)?;
                } else {
                    c.execute("DELETE FROM system_items WHERE key=?", [key])
                        .map_err(err)?;
                }
            } else {
                c.execute("INSERT INTO system_items VALUES(?,?,?,?,?) ON CONFLICT(key) DO UPDATE SET parent=excluded.parent,kind=excluded.kind,name=excluded.name,target=excluded.target",params![key,parent,if kind=="folder"{"folder"}else{p["kind"].as_str().unwrap_or("launch")},p["name"].as_str().unwrap_or("Item"),p["target"].as_str().unwrap_or("")]).map_err(err)?;
            }
        } else if let Some(rest) = key.strip_prefix("agenda:") {
            if p.get("external").is_some(){continue}
            let doc = rest
                .split(':')
                .next()
                .ok_or("Missing agenda document")?
                .parse::<i64>()
                .map_err(err)?;
            let items = agenda.entry(doc).or_default();
            if !deleted {
                let mut p = p.clone();
                p["id"] = json!(id);
                if let Some(done) = marks.get(id) {
                    p["done"] = json!(done)
                }
                items.push(p);
            }
        }
    }
    for (doc, items) in agenda {
        let exists:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM documents WHERE id=? AND kind='agenda')",[doc],|r|r.get(0)).map_err(err)?;
        if !exists {continue}
        c.execute(
            "INSERT INTO documents(id,kind,title,body) VALUES(?,'agenda','Persoonlijk',?) ON CONFLICT(id) DO UPDATE SET body=excluded.body WHERE documents.kind='agenda'",
            params![doc,json!(items).to_string()],
        )
        .map_err(err)?;
    }
    Ok(())
}
pub fn command(c: &Connection, r: &Value) -> Result<Value> {
    match r["op"].as_str().unwrap_or("") {
        "office_conflicts" => {
            let mut q=c.prepare("SELECT f.id,f.entity,f.payload,e.kind,e.payload,e.revision,e.deleted FROM office_conflicts f JOIN office_entities e ON e.id=f.entity WHERE f.id NOT IN (SELECT id FROM office_conflict_decisions) ORDER BY f.rowid").map_err(err)?;
            let rows = q
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, bool>(6)?,
                    ))
                })
                .map_err(err)?;
            let mut out = vec![];
            for row in rows {
                let (id, entity, local, kind, current, revision, deleted) = row.map_err(err)?;
                let local:Value=serde_json::from_str(&local).map_err(err)?;
                let current:Value=serde_json::from_str(&current).map_err(err)?;
                let mut record=json!({"id":id,"entityId":entity,"local":local,"kind":kind,"current":current,"revision":revision,"deleted":deleted});
                if kind=="agenda-membership" {
                    for (source,destination) in [("local","localAgenda"),("current","currentAgenda")] {
                        if let Some(document)=record[source]["documentId"].as_str(){
                            let name:Option<String>=c.query_row("SELECT json_extract(payload,'$.title') FROM office_entities WHERE id=? AND kind='agenda-document'",[document],|r|r.get(0)).optional().map_err(err)?.flatten();
                            record[destination]=json!(name.unwrap_or_else(||"Agenda".into()));
                        }
                    }
                }
                out.push(record);
            }
            Ok(json!(out))
        }
        "office_conflict_resolve" => {
            let id = r["id"].as_str().ok_or("Missing conflict")?;
            let action = r["action"].as_str().ok_or("Missing choice")?;
            if !matches!(action, "server" | "local" | "copy") {
                return Err("Invalid conflict choice".into());
            }
            let decided: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM office_conflict_decisions WHERE id=?)",
                    [id],
                    |r| r.get(0),
                )
                .map_err(err)?;
            if decided {
                return Ok(json!({"resolved":true}));
            }
            let(entity,raw,kind,current,revision,dirty):(String,String,String,String,i64,bool)=c.query_row("SELECT f.entity,f.payload,e.kind,e.payload,e.revision,e.dirty FROM office_conflicts f JOIN office_entities e ON e.id=f.entity WHERE f.id=?",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).map_err(err)?;
            if r["revision"].as_i64() != Some(revision)
                || r["current"] != serde_json::from_str::<Value>(&current).map_err(err)?
            {
                return Err(
                    "Het item is opnieuw gewijzigd. Vergelijk eerst de actuele inhoud.".into(),
                );
            }
            if !matches!(kind.as_str(), "word" | "sheet" | "agenda-item" | "agenda-membership") {
                return Err("Gebruik de oorspronkelijke applicatie voor dit conflict".into());
            }
            let locally_deleted: bool = c
                .query_row(
                    "SELECT deleted FROM office_conflict_meta WHERE id=?",
                    [id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(err)?
                .unwrap_or(false);
            if action == "copy" && locally_deleted {
                return Err(
                    "Een verwijderde lokale versie kan niet als kopie worden bewaard".into(),
                );
            }
            let mut payload: Value = serde_json::from_str(&raw).map_err(err)?;
            if payload.get("external").is_some() {
                return Err("Gebruik agenda-opdrachten voor gekoppelde afspraken".into());
            }
            if kind == "agenda-membership" {
                if action == "copy" {return Err("Kies in welke agenda de afspraak moet staan".into())}
                if dirty {return Err("Bewaar en synchroniseer eerst nieuwere lokale wijzigingen".into())}
                if action == "local" {
                    let target=payload["documentId"].as_str().ok_or("Ontbrekende agenda-identiteit")?;
                    let exists:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM office_map m JOIN documents d ON m.local='agenda-document:'||d.id WHERE m.entity=? AND d.kind='agenda')",[target],|r|r.get(0)).map_err(err)?;
                    if !exists&&!locally_deleted{return Err("De gekozen agenda bestaat niet meer".into())}
                    upsert(c,&entity,&kind,&payload,locally_deleted)?;
                }
                c.execute("INSERT INTO office_conflict_decisions VALUES(?,?,?)",params![id,action,chrono::Utc::now().timestamp_millis()]).map_err(err)?;
                materialize(c)?;
                return Ok(json!({"resolved":true,"refresh":true}));
            }
            if action == "local" {
                if dirty {
                    return Err("Bewaar en synchroniseer eerst nieuwere lokale wijzigingen".into());
                }
                if let Some(key) = local(c, &entity)? {
                    if r["protected"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|v| key == format!("doc:{}", v)))
                    {
                        return Err("Sluit eerst de actieve editor".into());
                    }
                }
                upsert(c, &entity, &kind, &payload, locally_deleted)?;
                crate::publication::force(c, Some(&entity))?;
            } else if action == "copy" {
                let title = payload["title"].as_str().unwrap_or("Kopie").to_owned();
                payload["title"] = json!(format!("{} (bewaarde kopie)", title));
                upsert(c, &uuid(c)?, &kind, &payload, false)?;
            }
            c.execute(
                "INSERT INTO office_conflict_decisions VALUES(?,?,?)",
                params![id, action, chrono::Utc::now().timestamp_millis()],
            )
            .map_err(err)?;
            materialize(c)?;
            Ok(json!({"resolved":true,"refresh":true}))
        }
        "office_dataset" | "office_rebind" | "office_dataset_check" => {
            let peer = r["peer"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Missing server")?;
            let identity = &r["identity"];
            let id = identity["datasetId"]
                .as_str()
                .filter(|s| s.len() == 36)
                .ok_or("Missing dataset identity")?;
            let generation = identity["generation"]
                .as_str()
                .filter(|s| s.len() == 36)
                .ok_or("Missing restore generation")?;
            let old = state(c, "dataset_id")?;
            let old_generation = state(c, "dataset_generation")?;
            let previous = state(c, "peer")?;
            if old.is_empty() && !previous.is_empty() && previous != peer {
                return Err("Controleer eerst de oorspronkelijke server om de dataset-identiteit vast te leggen. De verbinding blijft ongewijzigd.".into());
            }
            if !old.is_empty() && old != id {
                return Err("Deze server bevat een andere dataset. Onafhankelijke servers worden niet samengevoegd.".into());
            }
            let review = (!previous.is_empty() && previous != peer)
                || (!old_generation.is_empty() && old_generation != generation);
            // Capture pre-enrollment provenance once; later Office confirmation must not
            // turn an unknown legacy Chat store into implicitly verified data.
            let chat_provenance=state(c,"chat_legacy_provenance")?;
            let prior=if chat_provenance.is_empty(){json!({"datasetId":old,"generation":old_generation,"peer":previous})}else{serde_json::from_str::<Value>(&chat_provenance).map_err(err)?};
            let chat_verified=prior["datasetId"].as_str()==Some(id)&&prior["generation"].as_str()==Some(generation)&&prior["peer"].as_str()==Some(peer);
            if r["op"]!="office_dataset_check"&&chat_provenance.is_empty(){set(c,"chat_legacy_provenance",&prior.to_string())?;}
            let pending: i64 = c
                .query_row(
                    "SELECT count(*) FROM office_entities WHERE dirty=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(err)?;
            if r["op"] == "office_rebind" {
                let frozen: i64 = c
                    .query_row("SELECT count(*) FROM office_outbox", [], |r| r.get(0))
                    .map_err(err)?;
                let commands:i64=c.query_row("SELECT count(*) FROM office_entities WHERE kind='calendar-command' AND (dirty=1 OR json_extract(payload,'$.status') IN ('pending','sending','accepted','uncertain'))",[],|r|r.get(0)).map_err(err)?;
                if review && (frozen > 0 || commands > 0) {
                    return Err("Los eerst wachtende of onzekere verzendopdrachten op bij de oorspronkelijke server. De binding is niet gewijzigd.".into());
                }
                set(c, "previous_peer", &previous)?;
                if !old_generation.is_empty() && old_generation != generation {
                    c.execute("UPDATE office_entities SET revision=0,dirty=CASE WHEN kind IN ('word','sheet','agenda-item','agenda-mark','agenda-view-set','agenda-document','agenda-membership','folder','shortcut') THEN 1 ELSE 0 END,blocked=0",[]).map_err(err)?;
                    c.execute("DELETE FROM office_inbox", []).map_err(err)?;
                    c.execute("DELETE FROM office_entity_cursor", []).map_err(err)?;
                    if state(c, "agenda_location")? == "1" {
                        set(c, "agenda_location_bootstrap", "1")?;
                    }
                }
                set(c, "cursor", "0")?;
                set(c, "peer", peer)?;
            }
            if (!review && r["op"] != "office_dataset_check") || r["op"] == "office_rebind" {
                set(c, "dataset_id", id)?;
                set(c, "dataset_generation", generation)?;
            }
            Ok(
                json!({"reviewRequired":review,"pending":pending,"previousServer":previous,"identity":identity,"previousIdentityVerified":chat_verified}),
            )
        }
        "office_checkpoint_capability" => {
            set(
                c,
                "document_checkpoints",
                if r["enabled"] == true { "1" } else { "0" },
            )?;
            Ok(json!(true))
        }
        "office_location_capability" => {
            let enabled = r["enabled"] == true;
            if enabled && state(c, "agenda_location")? != "1" {
                set(c, "cursor", "0")?;
                set(c, "agenda_location_bootstrap", "1")?;
            }
            set(c, "agenda_location", if enabled { "1" } else { "0" })?;
            Ok(json!(true))
        }
        "office_location_membership_capability" => {
            let enabled = r["enabled"] == true;
            if enabled && state(c, "agenda_membership")? != "1" {
                set(c, "cursor", "0")?;
                set(c, "agenda_location_bootstrap", "1")?;
            }
            set(c, "agenda_membership", if enabled { "1" } else { "0" })?;
            Ok(json!(true))
        }
        "office_flush" => {
            capture(c)?;
            if let Some(doc) = r["documentId"].as_i64() {
                let id: Option<String> = c
                    .query_row(
                        "SELECT entity FROM office_map WHERE local=?",
                        [format!("doc:{doc}")],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(err)?;
                if let Some(id) = id {
                    let kind: Option<String> = c
                        .query_row("SELECT kind FROM office_entities WHERE id=?", [&id], |r| {
                            r.get(0)
                        })
                        .optional()
                        .map_err(err)?;
                    if kind
                        .as_deref()
                        .is_some_and(|k| matches!(k, "word" | "sheet"))
                        && state(c, "document_checkpoints")? == "1"
                    {
                        crate::publication::changed(c, &id, chrono::Utc::now().timestamp_millis())?;
                        c.execute("UPDATE office_entities SET dirty=1 WHERE id=?", [&id])
                            .map_err(err)?;
                    }
                    crate::publication::force(c, Some(&id))?;
                }
            } else {
                crate::publication::force(c, None)?;
            }
            Ok(json!({"ok":true}))
        }

        "office_prepare" => {
            let peer = r["peer"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Missing server")?;
            let prior = state(c, "peer")?;
            if !prior.is_empty() && prior != peer {
                return Err("Deze database is aan een andere server gekoppeld; maak eerst een back-up en migreer expliciet".into());
            }
            set(c, "peer", peer)?;
            capture(c)?;
            if r["publicationPolicy"] == true {
                set(c, "publication_policy", "1")?;
            }
            if r["force"] == true {
                crate::publication::force(c, None)?;
            }
            let now = chrono::Utc::now().timestamp_millis();
            let publication = state(c, "publication_policy")? == "1";
            let keys = r["protected"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_i64)
                        .map(|v| format!("doc:{v}"))
                        .collect()
                })
                .unwrap_or_default();
            let mut s = c.prepare("SELECT record FROM office_inbox").map_err(err)?;
            let pending = s
                .query_map([], |v| v.get::<_, String>(0))
                .map_err(err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(err)?;
            let mut changed = vec![];
            for p in pending {
                remote(
                    c,
                    &serde_json::from_str::<Value>(&p).map_err(err)?,
                    &keys,
                    &mut changed,
                )?
            }
            materialize(c)?;
            let mut s=c.prepare("SELECT id,kind,payload,revision,deleted FROM office_entities WHERE dirty=1 AND blocked=0 AND (kind!='calendar-command' OR (SELECT value FROM office_state WHERE key='calendar_protocol')='1') AND (kind!='calendar-appearance' OR (SELECT value FROM office_state WHERE key='calendar_appearance')='1') AND (kind!='agenda-view-set' OR (SELECT value FROM office_state WHERE key='agenda_sets')='1') AND (kind!='agenda-document' OR ((SELECT value FROM office_state WHERE key='agenda_location')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (kind!='agenda-membership' OR ((SELECT value FROM office_state WHERE key='agenda_membership')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (kind!='agenda-document' OR id='agenda-document:primary' OR (SELECT value FROM office_state WHERE key='agenda_membership')='1') AND id NOT IN(SELECT entity FROM office_outbox) AND NOT (deleted=1 AND EXISTS(SELECT 1 FROM office_agenda_delete_children d JOIN office_entities parent ON parent.id=d.document WHERE d.entity=office_entities.id AND (parent.deleted=0 OR parent.dirty=1 OR parent.blocked=1))) AND (?1=0 OR kind NOT IN ('word','sheet') OR deleted=1 OR NOT EXISTS(SELECT 1 FROM office_publication p WHERE p.entity=office_entities.id) OR EXISTS(SELECT 1 FROM office_publication p WHERE p.entity=office_entities.id AND (p.forced=1 OR min(p.last_edit+10000,p.first_edit+60000)<=?2))) LIMIT 20").map_err(err)?;
            let rows = s
                .query_map(params![publication, now], |v| {
                    Ok((
                        v.get::<_, String>(0)?,
                        v.get::<_, String>(1)?,
                        v.get::<_, String>(2)?,
                        v.get::<_, i64>(3)?,
                        v.get::<_, bool>(4)?,
                    ))
                })
                .map_err(err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(err)?;
            for (id, kind, payload, rev, deleted) in rows {
                if deleted && c.query_row("SELECT EXISTS(SELECT 1 FROM office_agenda_delete_children d JOIN office_entities parent ON parent.id=d.document WHERE d.entity=? AND (parent.deleted=0 OR parent.dirty=1 OR parent.blocked=1))",[&id],|r|r.get::<_,bool>(0)).map_err(err)? { continue; }
                if !crate::publication::eligible(c, &id, &kind, deleted, publication, now)? {
                    continue;
                }
                crate::publication::frozen(c, &id)?;
                let op = uuid(c)?;
                let mut wire = json!({"opId":op,"entityId":id,"kind":kind,"payload":serde_json::from_str::<Value>(&payload).map_err(err)?,"baseRevision":rev,"deleted":deleted});
                if deleted {
                    let parent:Option<(String,i64)>=c.query_row("SELECT p.id,p.revision FROM office_agenda_delete_children d JOIN office_entities p ON p.id=d.document WHERE d.entity=? AND p.deleted=1 AND p.dirty=0 AND p.blocked=0 LIMIT 1",[&id],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
                    if let Some((document,revision))=parent {wire["payload"]["_agendaDelete"]=json!({"document":document,"revision":revision});}
                }
                if state(c, "document_checkpoints")? == "1"
                    && matches!(kind.as_str(), "word" | "sheet")
                    && crate::publication::deadline(c, &id)? == 0
                {
                    wire["checkpointReason"] = json!("save");
                }
                c.execute(
                    "INSERT INTO office_outbox VALUES(?,?,?)",
                    params![op, id, wire.to_string()],
                )
                .map_err(err)?;
            }
            let mut s = c
                .prepare("SELECT wire FROM office_outbox WHERE (json_extract(wire,'$.kind')!='calendar-command' OR (SELECT value FROM office_state WHERE key='calendar_protocol')='1') AND (json_extract(wire,'$.kind')!='agenda-view-set' OR (SELECT value FROM office_state WHERE key='agenda_sets')='1') AND (json_extract(wire,'$.kind')!='agenda-document' OR ((SELECT value FROM office_state WHERE key='agenda_location')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (json_extract(wire,'$.kind')!='agenda-membership' OR ((SELECT value FROM office_state WHERE key='agenda_membership')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (json_extract(wire,'$.kind')!='agenda-document' OR json_extract(wire,'$.entityId')='agenda-document:primary' OR (SELECT value FROM office_state WHERE key='agenda_membership')='1') ORDER BY rowid LIMIT 20")
                .map_err(err)?;
            let raw = s
                .query_map([], |v| v.get::<_, String>(0))
                .map_err(err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(err)?;
            let mut ops = Vec::new();
            let mut bytes = 0;
            for wire in raw {
                if !ops.is_empty() && bytes + wire.len() > 3 * 1024 * 1024 {
                    break;
                }
                if wire.len() > 4 * 1024 * 1024 {
                    return Err("Een document is te groot voor deze sync-route; de lokale versie blijft bewaard".into());
                }
                bytes += wire.len();
                ops.push(serde_json::from_str::<Value>(&wire).map_err(err)?);
            }
            let pending: i64 = c
                .query_row(
                    "SELECT count(*) FROM office_entities WHERE dirty=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(err)?;
            Ok(
                json!({"cursor":state(c,"cursor")?.parse::<i64>().unwrap_or(0),"operations":ops,"refresh":!changed.is_empty(),"changedDocuments":changed,"pending":pending,"nextPublishAt":crate::publication::next(c,now)?}),
            )
        }
        "office_apply" => {
            let response = &r["response"];
            let mut restart = false;
            for receipt in response["receipts"].as_array().ok_or("Missing receipts")? {
                let op = receipt["opId"].as_str().ok_or("Missing receipt identity")?;
                let wire: String = c
                    .query_row("SELECT wire FROM office_outbox WHERE op=?", [op], |v| {
                        v.get(0)
                    })
                    .map_err(err)?;
                let mut sent: Value = serde_json::from_str(&wire).map_err(err)?;
                let id = sent["entityId"].as_str().ok_or("Missing sent identity")?;
                let id=id.to_owned();
                let guard=sent["payload"].get("_agendaDelete").cloned();
                if let Some(payload)=sent["payload"].as_object_mut(){payload.remove("_agendaDelete");}
                let id=id.as_str();
                if receipt["status"] == "accepted" {
                    let current: (String, bool, i64) = c
                        .query_row(
                            "SELECT payload,deleted,revision FROM office_entities WHERE id=?",
                            [id],
                            |v| Ok((v.get(0)?, v.get(1)?, v.get(2)?)),
                        )
                        .map_err(err)?;
                    let unchanged = current.0 == sent["payload"].to_string()
                        && current.1 == sent["deleted"].as_bool().unwrap_or(false);
                    if sent["kind"] == "agenda-document" && unchanged {
                        if id == "agenda-document:primary" {
                            set(c, "agenda_location_pending", "0")?;
                        } else if let Some(doc) = local(c,id)?.and_then(|key|key.strip_prefix("agenda-document:").and_then(|v|v.parse::<i64>().ok())) {
                            crate::agenda_documents::set_pending(c,doc,false)?;
                        }
                    }
                    let revision = receipt["revision"]
                        .as_i64()
                        .filter(|v| *v > 0)
                        .ok_or("Invalid receipt revision")?;
                    let checkpoint_pending = crate::publication::acknowledged(c, id, unchanged)?;
                    if sent["kind"] == "calendar-command" {
                        let record = &receipt["record"];
                        crate::calendar::validate_receipt(&sent, record, revision)?;
                        if current.2 <= revision {
                            c.execute("UPDATE office_entities SET payload=?,revision=?,dirty=0,blocked=0 WHERE id=?",params![record["payload"].to_string(),revision,id]).map_err(err)?;
                        }
                    } else if current.2 <= revision {
                        c.execute(
                            "UPDATE office_entities SET revision=?,dirty=?,blocked=0 WHERE id=?",
                            params![
                                receipt["revision"]
                                    .as_i64()
                                    .ok_or("Missing receipt revision")?,
                                !unchanged || checkpoint_pending,
                                id
                            ],
                        )
                        .map_err(err)?;
                    }
                    if sent["deleted"] == true && unchanged {
                        c.execute("DELETE FROM office_agenda_delete_children WHERE entity=?",[id]).map_err(err)?;
                    }
                } else if receipt["status"] == "agenda_delete_cancelled" {
                    let document=guard.as_ref().and_then(|v|v["document"].as_str()).ok_or("Missing agenda deletion guard")?;
                    c.execute("UPDATE office_entities SET deleted=0,dirty=1,blocked=0 WHERE id IN (SELECT entity FROM office_agenda_delete_children WHERE document=?)",[document]).map_err(err)?;
                    c.execute("DELETE FROM office_agenda_delete_children WHERE document=?",[document]).map_err(err)?;
                    c.execute("UPDATE office_entities SET deleted=0,dirty=0,blocked=1 WHERE id=?",[document]).map_err(err)?;
                    restart=true;
                } else if receipt["status"] == "conflict" {
                    if sent["kind"] == "agenda-document" && sent["deleted"] == true {
                        // The server changed the agenda after this deletion was
                        // prepared. Keep all its appointments until the user
                        // has seen the server's surviving agenda.
                        c.execute("UPDATE office_entities SET deleted=0,dirty=1,blocked=0 WHERE id IN (SELECT entity FROM office_agenda_delete_children WHERE document=?)",[id]).map_err(err)?;
                        c.execute("DELETE FROM office_agenda_delete_children WHERE document=?",[id]).map_err(err)?;
                        c.execute("UPDATE office_entities SET deleted=0,dirty=0 WHERE id=?",[id]).map_err(err)?;
                    }
                    c.execute("UPDATE office_entities SET blocked=1 WHERE id=?", [id])
                        .map_err(err)?;
                    restart = true;
                } else {
                    return Err("Unknown receipt status".into());
                }
                c.execute("DELETE FROM office_outbox WHERE op=?", [op])
                    .map_err(err)?;
            }
            let keys = r["protected"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_i64)
                        .map(|v| format!("doc:{v}"))
                        .collect()
                })
                .unwrap_or_default();
            let mut changed = vec![];
            for change in response["changes"].as_array().ok_or("Missing changes")? {
                remote(c, change, &keys, &mut changed)?
            }
            set(c,"sync_page_more",if restart||response["hasMore"]==true{"1"}else{"0"})?;
            materialize(c)?;
            if state(c, "agenda_location_bootstrap")? == "1"
                && state(c, "agenda_location")? == "1"
                && response["hasMore"] != true
                && !restart
            {
                set(c, "agenda_location_bootstrap", "0")?;
                materialize(c)?;
                capture(c)?;
            } else if state(c, "agenda_location_bootstrap")? != "1"
                && (state(c, "agenda_location_pending")? == "1" || c.query_row("SELECT EXISTS(SELECT 1 FROM office_state WHERE key LIKE 'agenda_location_pending:%' AND value='1')",[],|r|r.get::<_,bool>(0)).map_err(err)?)
            {
                // Rebase a move made offline after receiving a newer server
                // revision; the move stays local until acknowledged.
                capture(c)?;
            }
            set(
                c,
                "cursor",
                &if restart {
                    "0".into()
                } else {
                    response["cursor"]
                        .as_i64()
                        .filter(|v| *v >= 0)
                        .ok_or("Invalid cursor")?
                        .to_string()
                },
            )?;
            let mut waiting: i64 = c
                .query_row(
                    "SELECT count(*) FROM office_entities WHERE dirty=1 AND blocked=0 AND (kind!='calendar-command' OR (SELECT value FROM office_state WHERE key='calendar_protocol')='1') AND (kind!='calendar-appearance' OR (SELECT value FROM office_state WHERE key='calendar_appearance')='1') AND (kind!='agenda-view-set' OR (SELECT value FROM office_state WHERE key='agenda_sets')='1') AND (kind!='agenda-document' OR ((SELECT value FROM office_state WHERE key='agenda_location')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (kind!='agenda-membership' OR ((SELECT value FROM office_state WHERE key='agenda_membership')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (kind!='agenda-document' OR id='agenda-document:primary' OR (SELECT value FROM office_state WHERE key='agenda_membership')='1')",
                    [],
                    |v| v.get(0),
                )
                .map_err(err)?;
            if state(c, "publication_policy")? == "1" {
                let now = chrono::Utc::now().timestamp_millis();
                let mut q=c.prepare("SELECT id,kind,deleted FROM office_entities WHERE dirty=1 AND blocked=0 AND (kind!='calendar-command' OR (SELECT value FROM office_state WHERE key='calendar_protocol')='1') AND (kind!='calendar-appearance' OR (SELECT value FROM office_state WHERE key='calendar_appearance')='1') AND (kind!='agenda-view-set' OR (SELECT value FROM office_state WHERE key='agenda_sets')='1') AND (kind!='agenda-document' OR ((SELECT value FROM office_state WHERE key='agenda_location')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (kind!='agenda-membership' OR ((SELECT value FROM office_state WHERE key='agenda_membership')='1' AND COALESCE((SELECT value FROM office_state WHERE key='agenda_location_bootstrap'),'0')!='1')) AND (kind!='agenda-document' OR id='agenda-document:primary' OR (SELECT value FROM office_state WHERE key='agenda_membership')='1')").map_err(err)?;
                let candidates = q
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, bool>(2)?,
                        ))
                    })
                    .map_err(err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(err)?;
                waiting = 0;
                for (id, kind, deleted) in candidates {
                    if crate::publication::eligible(c, &id, &kind, deleted, true, now)? {
                        waiting += 1;
                    }
                }
            }
            let mut s=c.prepare("SELECT local FROM office_map JOIN office_inbox ON office_map.entity=office_inbox.entity WHERE local LIKE 'doc:%'").map_err(err)?;
            let deferred = s
                .query_map([], |v| v.get::<_, String>(0))
                .map_err(err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(err)?
                .iter()
                .filter_map(|s| s[4..].parse::<i64>().ok())
                .collect::<Vec<_>>();
            let total_pending: i64 = c
                .query_row(
                    "SELECT count(*) FROM office_entities WHERE dirty=1",
                    [],
                    |v| v.get(0),
                )
                .map_err(err)?;
            let conflicts: i64 = c
                .query_row("SELECT count(*) FROM office_conflicts WHERE id NOT IN (SELECT id FROM office_conflict_decisions)", [], |v| v.get(0))
                .map_err(err)?;
            Ok(
                json!({"again":restart||response["hasMore"]==true||waiting>0,"refresh":!changed.is_empty()||response["changes"].as_array().is_some_and(|v|!v.is_empty()),"changedDocuments":changed,"deferredDocuments":deferred,"conflicts":conflicts,"pending":total_pending}),
            )
        }
        "office_reset_cursor" => {
            set(c, "cursor", "0")?;
            if state(c, "agenda_location")? == "1" {
                set(c, "agenda_location_bootstrap", "1")?;
            }
            Ok(json!(true))
        }
        "office_status" => {
            let count: i64 = c
                .query_row(
                    "SELECT count(*) FROM office_entities WHERE dirty=1",
                    [],
                    |v| v.get(0),
                )
                .map_err(err)?;
            let deferred: i64 = c
                .query_row("SELECT count(*) FROM office_inbox", [], |v| v.get(0))
                .map_err(err)?;
            Ok(json!({"pending":count,"deferred":deferred,"peer":state(c,"peer")?}))
        }
        _ => Err("Unknown sync operation".into()),
    }
}
