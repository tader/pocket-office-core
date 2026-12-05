//! Stable identities and per-document move intentions for additional agendas.
//! Event membership is represented separately so provider projections stay immutable.
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

type Result<T> = std::result::Result<T, String>;
fn err(e: impl ToString) -> String {
    e.to_string()
}

pub(crate) fn secondary_id(c: &Connection, doc: i64) -> Result<String> {
    let key = format!("agenda-document:{doc}");
    if let Some(id) = c
        .query_row("SELECT entity FROM office_map WHERE local=?", [&key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .map_err(err)?
    {
        if id == "agenda-document:primary" {
            return Err("Primary agenda cannot be assigned a second identity".into());
        }
        return Ok(id);
    }
    // Two upgraded devices may already hold the same legacy agenda. A shared
    // event gives them a deterministic initial identity without relying on
    // device-local numeric document IDs. Empty agendas remain distinct.
    let body: Option<String> = c
        .query_row(
            "SELECT body FROM documents WHERE id=? AND kind='agenda'",
            [doc],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)?;
    let anchor = body
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
        .and_then(|entries| {
            entries
                .into_iter()
                .filter_map(|v| {
                    v["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .min()
        });
    let identity = if let Some(anchor) = anchor {
        let mut hash = Sha256::new();
        hash.update(b"pocket-office:agenda-document:v1\0");
        hash.update(anchor.as_bytes());
        let digest = hash.finalize();
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex = bytes.iter().map(|v| format!("{v:02x}")).collect::<String>();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
    } else {
        crate::sync::uuid(c)?
    };
    let id = format!("agenda-document:{identity}");
    crate::sync::mapped(c, &key, Some(&id))
}

pub(crate) fn pending(c: &Connection, doc: i64) -> Result<bool> {
    Ok(crate::sync::state(c, &format!("agenda_location_pending:{doc}"))? == "1")
}

pub(crate) fn set_pending(c: &Connection, doc: i64, value: bool) -> Result<()> {
    crate::sync::set(
        c,
        &format!("agenda_location_pending:{doc}"),
        if value { "1" } else { "0" },
    )
}

fn canonical(c:&Connection,id:&str)->Result<String>{
    let mut current=id.to_owned();let mut seen=HashSet::new();
    loop{
        if !seen.insert(current.clone()){return Err("Cyclische agenda-identiteit".into())}
        let next:Option<String>=c.query_row("SELECT winner FROM office_agenda_alias WHERE loser=?",[&current],|r|r.get(0)).optional().map_err(err)?;
        match next{Some(value)=>current=value,None=>return Ok(current)}
    }
}

fn prune_deleted(c:&Connection)->Result<()> {
    let mut q=c.prepare("SELECT m.local FROM office_map m JOIN office_entities e ON e.id=m.entity WHERE e.kind='agenda-document' AND e.id!='agenda-document:primary' AND e.deleted=1").map_err(err)?;
    let keys=q.query_map([],|r|r.get::<_,String>(0)).map_err(err)?.collect::<std::result::Result<Vec<_>,_>>().map_err(err)?;
    for key in keys{
        let Some(doc)=key.strip_prefix("agenda-document:").and_then(|v|v.parse::<i64>().ok()) else{continue};
        if pending(c,doc)?{continue}
        let live:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM office_map m JOIN office_entities e ON e.id=m.entity WHERE m.local LIKE ? AND e.kind='agenda-item' AND e.deleted=0)",[format!("agenda:{doc}:%")],|r|r.get(0)).map_err(err)?;
        if !live{c.execute("DELETE FROM documents WHERE id=? AND kind='agenda'",[doc]).map_err(err)?;c.execute("DELETE FROM system_items WHERE key=?",[format!("doc:{doc}")]).map_err(err)?;}
    }
    Ok(())
}

fn tombstone_aliases(c:&Connection)->Result<()> {
    let mut q=c.prepare("SELECT e.id,e.payload FROM office_agenda_alias a JOIN office_entities e ON e.id=a.loser WHERE e.kind='agenda-document' AND e.deleted=0").map_err(err)?;
    let rows=q.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(err)?.collect::<std::result::Result<Vec<_>,_>>().map_err(err)?;
    for(id,raw) in rows{crate::sync::upsert(c,&id,"agenda-document",&serde_json::from_str::<Value>(&raw).map_err(err)?,true)?;}
    Ok(())
}

/// Preserve a late, live appointment targeting an agenda already deleted on
/// another device. Only decide after the complete server page sequence: an
/// earlier page can still be followed by the appointment's own tombstone.
fn rescue_late_members(c:&Connection,records:&[(String,String,String,bool)])->Result<()> {
    if crate::sync::state(c,"sync_page_more")?=="1" {return Ok(())}
    let mut rescued=HashSet::new();
    for(member_id,kind,raw,deleted) in records{
        if kind!="agenda-membership"||*deleted{continue}
        let member:Value=serde_json::from_str(raw).map_err(err)?;
        let Some(event)=member["eventId"].as_str() else{continue};
        let Some(original)=member["documentId"].as_str() else{continue};
        let document=canonical(c,original)?;
        if document!=original||!rescued.insert(document.clone()){continue}
        let live:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM office_entities WHERE id=? AND kind='agenda-item' AND deleted=0)",[event],|r|r.get(0)).map_err(err)?;
        if !live{rescued.remove(&document);continue}
        let stored:Option<(String,bool)>=c.query_row("SELECT payload,deleted FROM office_entities WHERE id=? AND kind='agenda-document'",[&document],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(err)?;
        let Some((raw,true))=stored else{continue};
        let mut payload:Value=serde_json::from_str(&raw).map_err(err)?;
        if let Some(cutoff)=payload["seenThrough"].as_i64() {
            // Members already seen by the deleting device are still being
            // removed in subsequent batches. Only an unseen or locally edited
            // appointment should revive its agenda.
            let known:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM office_entity_cursor WHERE entity=? AND cursor>?) OR EXISTS(SELECT 1 FROM office_entity_cursor WHERE entity=? AND cursor>?) OR EXISTS(SELECT 1 FROM office_entities WHERE id IN (?,?) AND dirty=1 AND deleted=0)",params![member_id,cutoff,event,cutoff,member_id,event],|r|r.get(0)).map_err(err)?;
            if !known {rescued.remove(&document);continue}
        }
        payload.as_object_mut().ok_or("Invalid agenda payload")?.remove("seenThrough");
        let title=payload["title"].as_str().filter(|v|!v.trim().is_empty()).ok_or("Invalid agenda title")?;
        let doc=match crate::sync::local(c,&document)? {
            Some(key)=>key.strip_prefix("agenda-document:").and_then(|v|v.parse::<i64>().ok()).ok_or("Invalid agenda mapping")?,
            None=>{let doc=crate::sync::next_doc(c)?;c.execute("INSERT INTO office_map VALUES(?,?)",params![format!("agenda-document:{doc}"),document]).map_err(err)?;doc}
        };
        c.execute("INSERT OR IGNORE INTO documents VALUES(?,'agenda',?,'[]')",params![doc,title]).map_err(err)?;
        let parent=payload["parent"].as_str().unwrap_or("");
        let parent_key=if parent.is_empty(){String::new()}else{
            let mapped=match crate::sync::local(c,parent)?{Some(key)=>key,None=>{let key=format!("system:item:sync:{parent}");crate::sync::mapped(c,&key,Some(parent))?;key}};
            mapped.strip_prefix("system:").ok_or("Invalid agenda parent")?.to_owned()
        };
        if !pending(c,doc)?{c.execute("INSERT INTO system_items VALUES(?,?,'document',?,'') ON CONFLICT(key) DO UPDATE SET parent=excluded.parent",params![format!("doc:{doc}"),parent_key,title]).map_err(err)?;}
        crate::sync::upsert(c,&document,"agenda-document",&payload,false)?;
    }
    Ok(())
}

/// Move an event's local projection to its own agenda without modifying its payload.
pub(crate) fn move_projection(c: &Connection, event: &str, doc: i64) -> Result<Option<i64>> {
    let Some(old) = crate::sync::local(c, event)? else {
        return Ok(None);
    };
    let Some(rest) = old.strip_prefix("agenda:") else {
        return Err("Event identity is mapped to a non-agenda item".into());
    };
    let previous = rest
        .split(':')
        .next()
        .ok_or("Missing agenda identity")?
        .parse::<i64>()
        .map_err(err)?;
    if previous != doc {
        c.execute(
            "UPDATE office_map SET local=? WHERE entity=?",
            params![format!("agenda:{doc}:{event}"), event],
        )
        .map_err(err)?;
        Ok(Some(previous))
    } else {
        Ok(None)
    }
}

/// Establish secondary local documents before assigning their event projections.
/// During a full-history bootstrap, wait until all pages have arrived so an older
/// local document can be matched by its already-known event identities.
pub(crate) fn materialize(
    c: &Connection,
    records: &[(String, String, String, bool)],
) -> Result<HashSet<i64>> {
    let mut affected = HashSet::new();
    if crate::sync::state(c, "agenda_membership")? != "1"
        || crate::sync::state(c, "agenda_location_bootstrap")? == "1"
    {
        return Ok(affected);
    }
    let primary = crate::sync::existing_agenda_doc(c)?;
    tombstone_aliases(c)?;
    rescue_late_members(c,records)?;
    prune_deleted(c)?;
    for (id, kind, raw, deleted) in records {
        if kind != "agenda-document" || id == "agenda-document:primary" || *deleted {
            continue;
        }
        if canonical(c,id)? != *id { continue; }
        let payload: Value = serde_json::from_str(raw).map_err(err)?;
        let title = payload["title"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or("Invalid agenda title")?;
        if let Some(key) = crate::sync::local(c, id)? {
            let doc = key
                .strip_prefix("agenda-document:")
                .and_then(|v| v.parse::<i64>().ok())
                .ok_or("Invalid agenda mapping")?;
            c.execute(
                "INSERT OR IGNORE INTO documents VALUES(?,'agenda',?,'[]')",
                params![doc, title],
            )
            .map_err(err)?;
            let valid: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM documents WHERE id=? AND kind='agenda')",
                    [doc],
                    |r| r.get(0),
                )
                .map_err(err)?;
            if !valid {
                return Err("Agenda-identiteit verwijst naar een ander document".into());
            }
            continue;
        }
        let mut candidates = HashSet::new();
        for (_, member_kind, member_raw, member_deleted) in records {
            if member_kind != "agenda-membership" || *member_deleted {
                continue;
            }
            let member: Value = serde_json::from_str(member_raw).map_err(err)?;
            if member["documentId"] != id.as_str() {
                continue;
            }
            let Some(event) = member["eventId"].as_str() else {
                continue;
            };
            let Some(key) = crate::sync::local(c, event)? else {
                continue;
            };
            let Some(doc) = key
                .strip_prefix("agenda:")
                .and_then(|s| s.split(':').next())
                .and_then(|s| s.parse::<i64>().ok())
            else {
                continue;
            };
            if Some(doc) == primary {
                continue;
            }
            let local_title: Option<String> = c
                .query_row(
                    "SELECT title FROM documents WHERE id=? AND kind='agenda'",
                    [doc],
                    |r| r.get(0),
                )
                .optional()
                .map_err(err)?;
            let mapped:Option<String>=c.query_row("SELECT entity FROM office_map WHERE local=?",[format!("agenda-document:{doc}")],|r|r.get(0)).optional().map_err(err)?;
            // The same globally identified event and title provide evidence
            // that two legacy identities describe the same agenda.
            if local_title.as_deref()==Some(title)&&mapped.as_deref()!=Some("agenda-document:primary") {
                candidates.insert(doc);
            }
        }
        let doc = if candidates.len() == 1 {
            *candidates.iter().next().unwrap()
        } else {
            crate::sync::next_doc(c)?
        };
        c.execute(
            "INSERT OR IGNORE INTO documents VALUES(?,'agenda',?,'[]')",
            params![doc, title],
        )
        .map_err(err)?;
        let key=format!("agenda-document:{doc}");
        let previous:Option<String>=c.query_row("SELECT entity FROM office_map WHERE local=?",[&key],|r|r.get(0)).optional().map_err(err)?;
        if let Some(previous)=previous {
            if previous!=*id {
                let raw:Option<String>=c.query_row("SELECT payload FROM office_entities WHERE id=? AND kind='agenda-document'",[&previous],|r|r.get(0)).optional().map_err(err)?;
                let Some(raw)=raw else{return Err("Ontbrekende agenda-identiteit".into())};
                c.execute("INSERT OR REPLACE INTO office_agenda_alias VALUES(?,?)",params![previous,id]).map_err(err)?;
                crate::sync::upsert(c,&previous,"agenda-document",&serde_json::from_str::<Value>(&raw).map_err(err)?,true)?;
                c.execute("UPDATE office_map SET entity=? WHERE local=?",params![id,key]).map_err(err)?;
            }
        }else{c.execute("INSERT INTO office_map VALUES(?,?)",params![key,id]).map_err(err)?;}
    }
    for (membership_id, kind, raw, deleted) in records {
        if kind != "agenda-membership" {
            continue;
        }
        let mut member: Value = serde_json::from_str(raw).map_err(err)?;
        let Some(event) = member["eventId"].as_str() else {
            continue;
        };
        let event=event.to_owned();
        let Some(original)=member["documentId"].as_str() else{continue};
        let document=canonical(c,original)?;
        if !*deleted&&document!=original {
            member["documentId"]=Value::String(document.clone());
            crate::sync::upsert(c,membership_id,"agenda-membership",&member,false)?;
        }
        let target = if *deleted {
            let doc_deleted = member["documentId"].as_str().is_some_and(|id| {
                records.iter().any(|(entity, kind, _, deleted)| {
                    entity == id && kind == "agenda-document" && *deleted
                })
            });
            if doc_deleted {
                None
            } else {
                primary
            }
        } else {
            crate::sync::local(c, &document).ok().flatten()
                .and_then(|key| {
                    key.strip_prefix("agenda-document:")
                        .and_then(|v| v.parse::<i64>().ok())
                })
        };
        if let Some(doc) = target {
            if let Some(old) = move_projection(c, &event, doc)? {
                affected.insert(old);
                affected.insert(doc);
            }
        }
    }
    prune_deleted(c)?;
    let mut q=c.prepare("SELECT f.id,f.payload,e.payload FROM office_conflicts f JOIN office_entities e ON e.id=f.entity WHERE e.kind='agenda-membership' AND f.id NOT IN (SELECT id FROM office_conflict_decisions)").map_err(err)?;
    let conflicts=q.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).map_err(err)?.collect::<std::result::Result<Vec<_>,_>>().map_err(err)?;
    for(id,local,current) in conflicts{
        let local:Value=serde_json::from_str(&local).map_err(err)?;let current:Value=serde_json::from_str(&current).map_err(err)?;
        if let(Some(a),Some(b))=(local["documentId"].as_str(),current["documentId"].as_str()){
            if canonical(c,a)?==canonical(c,b)?{c.execute("INSERT OR IGNORE INTO office_conflict_decisions VALUES(?,'server',?)",params![id,chrono::Utc::now().timestamp_millis()]).map_err(err)?;}
        }
    }
    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secondary_identity_is_stable_and_projection_keeps_entity() {
        let c = Connection::open_in_memory().unwrap();
        crate::sync::init(&c).unwrap();
        c.execute_batch("CREATE TABLE documents(id INTEGER PRIMARY KEY,kind TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL)").unwrap();
        let id = secondary_id(&c, 42).unwrap();
        assert!(id.starts_with("agenda-document:"));
        assert_eq!(secondary_id(&c, 42).unwrap(), id);
        assert_ne!(secondary_id(&c, 43).unwrap(), id);
        crate::sync::mapped(&c, "agenda:1:event-a", Some("event-a")).unwrap();
        assert_eq!(move_projection(&c, "event-a", 42).unwrap(), Some(1));
        assert_eq!(
            crate::sync::local(&c, "event-a").unwrap().unwrap(),
            "agenda:42:event-a"
        );
        set_pending(&c, 42, true).unwrap();
        assert!(pending(&c, 42).unwrap());
        assert!(!pending(&c, 43).unwrap());
    }
}
