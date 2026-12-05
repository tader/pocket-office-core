//! Calendar intents and view-only overlays. Provider projections are never edited locally.
use crate::sync;
use chrono::{DateTime, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
type Result<T> = std::result::Result<T, String>;
fn err(e: impl ToString) -> String {
    e.to_string()
}
fn objects(c: &Connection, kind: &str) -> Result<Vec<(String, Value)>> {
    let mut q = c
        .prepare("SELECT id,payload FROM office_entities WHERE kind=? AND deleted=0 ORDER BY rowid")
        .map_err(err)?;
    let rows = q
        .query_map([kind], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(err)?;
    rows.map(|r| {
        let (id, raw) = r.map_err(err)?;
        Ok((id, serde_json::from_str(&raw).map_err(err)?))
    })
    .collect()
}
fn source(c: &Connection, id: &str) -> Result<Value> {
    objects(c, "calendar-source")?
        .into_iter()
        .map(|(_, p)| p)
        .find(|p| p["sourceId"] == id)
        .ok_or("Kalenderbron is niet meer beschikbaar".into())
}
fn bounded<'a>(p: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    p[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= max)
        .ok_or_else(|| format!("Ongeldig veld: {key}"))
}
fn keys(v: &Value, allowed: &[&str]) -> Result<()> {
    if v.as_object()
        .is_none_or(|o| o.keys().any(|k| !allowed.contains(&k.as_str())))
    {
        Err("Niet-ondersteund opdrachtveld".into())
    } else {
        Ok(())
    }
}
fn event(v: &Value, partial: bool) -> Result<()> {
    keys(v, &["title", "start", "end", "description", "location"])?;
    if v.as_object().unwrap().is_empty() {
        return Err("Lege wijziging".into());
    }
    for (field, max) in [
        ("title", 65536),
        ("description", 262144),
        ("location", 65536),
    ] {
        if let Some(v) = v.get(field) {
            if v.as_str().is_none_or(|s| s.len() > max) {
                return Err("Ongeldige afspraaktekst".into());
            }
        }
    }
    if !partial && !v["title"].is_string() {
        return Err("Ontbrekende afspraaktekst".into());
    }
    let time = |v: &Value| -> Result<(bool, i64)> {
        if let Some(date) = v["date"].as_str() {
            keys(v, &["date"])?;
            let date = date.parse::<NaiveDate>().map_err(err)?;
            return Ok((
                true,
                date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp(),
            ));
        }
        keys(v, &["dateTime", "timeZone"])?;
        bounded(v, "timeZone", 2048)?
            .parse::<chrono_tz::Tz>()
            .map_err(err)?;
        Ok((
            false,
            DateTime::parse_from_rfc3339(bounded(v, "dateTime", 2048)?)
                .map_err(err)?
                .timestamp(),
        ))
    };
    let start = v.get("start").map(time).transpose()?;
    let end = v.get("end").map(time).transpose()?;
    if !partial && (start.is_none() || end.is_none()) {
        return Err("Ontbrekende begin- of eindtijd".into());
    }
    if let (Some((all, s)), Some((other, e))) = (start, end) {
        if all != other || e <= s {
            return Err("Eindtijd moet na begintijd liggen".into());
        }
    }
    Ok(())
}
fn immutable(mut p: Value) -> Value {
    if let Some(o) = p.as_object_mut() {
        o.remove("status");
        o.remove("outcome");
    }
    p
}
pub(crate) fn validate_receipt(sent: &Value, record: &Value, revision: i64) -> Result<()> {
    if record["entityId"] != sent["entityId"]
        || record["kind"] != "calendar-command"
        || record["deleted"] != false
        || record["revision"] != revision
        || immutable(record["payload"].clone()) != immutable(sent["payload"].clone())
        || !matches!(
            record["payload"]["status"].as_str(),
            Some(
                "pending"
                    | "sending"
                    | "accepted"
                    | "confirmed"
                    | "rejected"
                    | "conflict"
                    | "uncertain"
            )
        )
    {
        return Err("Ongeldig canoniek opdrachtbewijs".into());
    }
    Ok(())
}
fn submit(c: &Connection, r: &Value) -> Result<Value> {
    let payload = &r["payload"];
    keys(
        payload,
        &[
            "sourceId", "action", "target", "version", "event", "changes", "resolves",
        ],
    )?;
    let id = r["id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or(sync::uuid(c)?);
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err("Ongeldige opdrachtidentiteit".into());
    }
    let input = payload.to_string();
    if let Some(prior) = c
        .query_row(
            "SELECT input FROM office_calendar_intents WHERE id=?",
            [&id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(err)?
    {
        if prior != input {
            return Err("Opdrachtidentiteit hergebruikt met andere inhoud".into());
        }
        let raw: String = c
            .query_row(
                "SELECT payload FROM office_entities WHERE id=?",
                [&id],
                |r| r.get(0),
            )
            .map_err(err)?;
        return Ok(
            json!({"id":id,"status":serde_json::from_str::<Value>(&raw).map_err(err)?["status"]}),
        );
    }
    if sync::state(c, "calendar_protocol")? != "1" {
        return Err("Deze server ondersteunt agenda-opdrachten nog niet".into());
    }
    let source_id = bounded(payload, "sourceId", 128)?;
    let s = source(c, source_id)?;
    if s["canWrite"] != true {
        return Err("Schrijven is niet toegestaan voor deze kalender".into());
    }
    match bounded(payload, "action", 16)? {
        "create" => {
            if payload.get("target").is_some()
                || payload.get("version").is_some()
                || payload.get("changes").is_some()
            {
                return Err("Ongeldige nieuwe afspraak".into());
            }
            event(&payload["event"], false)?;
        }
        action @ ("update" | "delete") => {
            let target = bounded(payload, "target", 128)?;
            bounded(payload, "version", 2048)?;
            if payload.get("event").is_some()
                || action == "delete" && payload.get("changes").is_some()
            {
                return Err("Ongeldige wijziging".into());
            }
            let raw: String = c
                .query_row(
                    "SELECT payload FROM office_entities WHERE id=? AND kind='agenda-item'",
                    [target],
                    |r| r.get(0),
                )
                .map_err(err)?;
            let old: Value = serde_json::from_str(&raw).map_err(err)?;
            if old["external"]["sourceId"] != source_id {
                return Err("Afspraak hoort bij een andere kalender".into());
            }
            if objects(c, "calendar-command")?.iter().any(|(_, p)| {
                p["target"] == target
                    && matches!(
                        p["status"].as_str(),
                        Some("pending" | "sending" | "accepted" | "uncertain")
                    )
            }) {
                return Err(
                    "Er staat al een opdracht voor deze afspraak. Bekijk eerst de opdrachtstatus."
                        .into(),
                );
            }
            if action == "update" {
                event(&payload["changes"], true)?;
            }
        }
        _ => return Err("Onbekende agenda-actie".into()),
    }
    if let Some(prior) = payload.get("resolves") {
        let id = prior.as_str().ok_or("Ongeldige conflictreferentie")?;
        let prior = objects(c, "calendar-command")?
            .into_iter()
            .find(|(key, _)| key == id)
            .map(|(_, p)| p)
            .ok_or("Onbekende conflictreferentie")?;
        if prior["sourceId"] != payload["sourceId"]
            || prior["target"] != payload["target"]
            || !matches!(prior["status"].as_str(), Some("conflict" | "rejected"))
        {
            return Err("Ongeldige conflictreferentie".into());
        }
    }
    let exists: bool = c
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM office_entities WHERE id=?)",
            [&id],
            |r| r.get(0),
        )
        .map_err(err)?;
    if exists {
        return Err("Opdrachtidentiteit bestaat al".into());
    }
    let mut stored = payload.clone();
    stored["status"] = json!("pending");
    c.execute(
        "INSERT INTO office_calendar_intents VALUES(?,?)",
        params![id, input],
    )
    .map_err(err)?;
    sync::upsert(c, &id, "calendar-command", &stored, false)?;
    Ok(json!({"id":id,"status":"pending"}))
}
fn preview(event: &Value, zone: &str) -> Result<Value> {
    let tz: chrono_tz::Tz = zone.parse().map_err(err)?;
    let start = &event["start"];
    let end = &event["end"];
    let (date, time, duration) = if let Some(date) = start["date"].as_str() {
        (date.to_owned(), String::new(), 0)
    } else {
        let s = DateTime::parse_from_rfc3339(
            start["dateTime"].as_str().ok_or("Ontbrekende begintijd")?,
        )
        .map_err(err)?;
        let e =
            DateTime::parse_from_rfc3339(end["dateTime"].as_str().ok_or("Ontbrekende eindtijd")?)
                .map_err(err)?;
        (
            s.with_timezone(&tz).format("%Y-%m-%d").to_string(),
            s.with_timezone(&tz).format("%H:%M").to_string(),
            (e - s).num_minutes(),
        )
    };
    Ok(
        json!({"title":event["title"],"date":date,"time":time,"duration":duration,"task":false,"done":false}),
    )
}
fn view(c: &Connection, requested: Option<i64>, include_offline:bool) -> Result<Value> {
    let document = requested;
    let mut entries:Vec<Value> = if let Some(doc)=document {
        let raw:String=c.query_row("SELECT body FROM documents WHERE id=? AND kind='agenda'",[doc],|r|r.get(0)).map_err(err)?;
        serde_json::from_str::<Vec<Value>>(&raw).map_err(err)?.into_iter().filter(|e|e.get("external").is_none()).collect()
    }else{
        objects(c,"agenda-item")?.into_iter().filter(|(_,p)|p.get("external").is_some()).map(|(id,mut p)|{p["id"]=json!(id);p}).collect()
    };
    let marks=objects(c,"agenda-mark")?;
    for e in &mut entries{if let Some((_,mark))=marks.iter().find(|(_,m)|m["eventId"]==e["id"]){e["done"]=mark["done"].clone();}}
    let mut q=c.prepare("SELECT id,title FROM documents WHERE kind='agenda' ORDER BY title,id").map_err(err)?;
    let docs=q.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?))).map_err(err)?.collect::<std::result::Result<Vec<_>,_>>().map_err(err)?;
    let mut offline=Vec::new();
    for(doc,title)in docs{
        let local=format!("agenda-document:{doc}");
        let key:Option<String>=c.query_row("SELECT entity FROM office_map WHERE local=?",[local],|r|r.get(0)).optional().map_err(err)?;
        let key=match key{Some(key)=>key,None=>crate::agenda_documents::secondary_id(c,doc)?};
        offline.push(json!({"documentId":doc,"label":title,"calendarKey":key}));
    }
    let appearances=objects(c,"calendar-appearance")?.into_iter().map(|(_,p)|p).collect::<Vec<_>>();
    if let Some(doc)=document{
        let key=offline.iter().find(|d|d["documentId"]==doc).map(|d|d["calendarKey"].clone()).unwrap_or(Value::Null);
        for e in &mut entries{e["calendarKey"]=key.clone();e["offlineDocumentId"]=json!(doc);}
        return Ok(json!({"documentId":doc,"entries":entries,"sources":[],"commands":[],"offlineCalendars":offline,"appearances":appearances}));
    }
    if include_offline{
        for doc in &offline{
            let raw:String=c.query_row("SELECT body FROM documents WHERE id=?",[doc["documentId"].as_i64().unwrap()],|r|r.get(0)).map_err(err)?;
            for mut entry in serde_json::from_str::<Vec<Value>>(&raw).map_err(err)?.into_iter().filter(|e|e.get("external").is_none()){
                entry["calendarKey"]=doc["calendarKey"].clone();entry["offlineDocumentId"]=doc["documentId"].clone();entries.push(entry);
            }
        }
    }
    let enabled = sync::state(c, "calendar_protocol")? == "1";
    let sources: Vec<Value> = objects(c, "calendar-source")?
        .into_iter()
        .map(|(_, mut p)| {
            if !enabled {
                p["canWrite"] = json!(false);
            }
            p
        })
        .collect();
    let commands = objects(c, "calendar-command")?;
    let resolved: std::collections::HashSet<String> = commands
        .iter()
        .filter(|(_, p)| p["status"] == "confirmed")
        .filter_map(|(_, p)| p["resolves"].as_str().map(str::to_owned))
        .collect();
    for (id, p) in &commands {
        if resolved.contains(id) {
            continue;
        }
        if !matches!(
            p["status"].as_str(),
            Some("pending" | "sending" | "accepted" | "uncertain" | "conflict")
        ) {
            continue;
        }
        let zone = sources
            .iter()
            .find(|s| s["sourceId"] == p["sourceId"])
            .and_then(|s| s["timezone"].as_str())
            .unwrap_or("Europe/Amsterdam");
        let index = if p["action"] == "create" {
            if let Some(remote) = p["outcome"]["resourceId"].as_str() {
                entries.retain(|e| {
                    !(e["external"]["sourceId"] == p["sourceId"]
                        && e["external"]["eventId"] == remote)
                });
            }
            let mut entry = preview(&p["event"], zone)?;
            entry["id"] = json!(format!("calendar-command:{id}"));
            entries.push(entry);
            Some(entries.len() - 1)
        } else {
            entries.iter().position(|e| e["id"] == p["target"])
        };
        if let Some(index) = index {
            if p["action"] == "update" {
                let old = &entries[index];
                let mut event = json!({"title":old["title"],"start":old["external"]["start"],"end":old["external"]["end"]});
                if let Some(changes) = p["changes"].as_object() {
                    for (k, v) in changes {
                        event[k] = v.clone();
                    }
                }
                let fields = preview(&event, zone)?;
                for field in ["title", "date", "time", "duration"] {
                    entries[index][field] = fields[field].clone();
                }
            }
            entries[index]["calendarCommand"] = json!(id);
            entries[index]["commandStatus"] = p["status"].clone();
            entries[index]["commandAction"] = p["action"].clone();
        }
    }
    for e in &mut entries{
        if e.get("offlineDocumentId").is_some(){continue}
        e["calendarKey"]=e.get("calendarCommand").and_then(|id|commands.iter().find(|(key,_)|id==key).map(|(_,p)|p["sourceId"].clone())).unwrap_or_else(||e["external"]["sourceId"].clone());
    }
    Ok(
        json!({"entries":entries,"sources":sources,"offlineCalendars":offline,"appearances":appearances,"commands":commands.into_iter().map(|(id,p)|json!({"id":id,"payload":p,"resolved":resolved.contains(&id)})).collect::<Vec<_>>()}),
    )
}
pub(crate) fn command(c: &Connection, r: &Value) -> Result<Value> {
    match r["op"].as_str().unwrap_or("") {
        "office_calendar_appearance_capability" => {sync::set(c,"calendar_appearance",if r["enabled"]==true{"1"}else{"0"})?;Ok(json!(true))}
        "office_calendar_capabilities" => {
            let enabled = r["enabled"] == true;
            let prior = sync::state(c, "calendar_protocol")?;
            if enabled && prior != "1" {
                sync::set(c, "cursor", "0")?;
            }
            sync::set(c, "calendar_protocol", if enabled { "1" } else { "0" })?;
            Ok(json!(true))
        }
        "office_calendar_color" => {
            let key=r["calendarKey"].as_str().filter(|k|!k.is_empty()&&k.len()<=256).ok_or("Invalid calendar identity")?;
            let color=r["color"].as_str().ok_or("Missing color")?;
            if !color.is_empty()&&!(color.len()==7&&color.starts_with('#')&&color[1..].bytes().all(|b|b.is_ascii_hexdigit())){return Err("Invalid calendar color".into())}
            sync::upsert(c,&format!("calendar-appearance:{key}"),"calendar-appearance",&json!({"calendarKey":key,"color":color}),false)?;
            Ok(json!(true))
        }
        "office_calendar_mark" => {
            let id=r["eventId"].as_str().ok_or("Missing event")?;
            let event=objects(c,"agenda-item")?.into_iter().find(|(key,p)|key==id&&p.get("external").is_some()).ok_or("Unknown provider event")?;
            let _=event;
            let done=r["done"].as_bool().ok_or("Missing mark")?;
            sync::upsert(c,&format!("agenda-mark:{id}"),"agenda-mark",&json!({"eventId":id,"done":done}),false)?;Ok(json!(true))
        }
        "office_calendar_create_local" => {
            let title=r["title"].as_str().filter(|s|!s.trim().is_empty()&&s.chars().count()<=100).ok_or("Invalid calendar name")?;
            let doc=c.query_row("SELECT COALESCE(MIN(id),0)-1 FROM documents",[],|r|r.get::<_,i64>(0)).map_err(err)?;
            c.execute("INSERT INTO documents VALUES(?,'agenda',?,'[]')",params![doc,title]).map_err(err)?;
            crate::agenda_documents::secondary_id(c,doc)?;
            Ok(json!({"documentId":doc}))
        }
        "office_calendar_submit" => submit(c, r),
        "office_calendar_view" => view(c, r["documentId"].as_i64(),r["includeOffline"]==true),
        _ => Err("Onbekende agenda-opdracht".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_workspace_requires_no_document_and_colors_are_revisioned_entities(){
        let path=std::env::temp_dir().join(format!("agenda-independent-{}.sqlite",std::process::id()));let path=path.to_str().unwrap();let _=std::fs::remove_file(path);
        let view=call(path,json!({"op":"office_calendar_view"}));assert!(view["entries"].as_array().unwrap().is_empty());assert!(view.get("documentId").is_none());
        call(path,json!({"op":"office_calendar_color","calendarKey":"source-a","color":"#0072B2"}));
        let view=call(path,json!({"op":"office_calendar_view"}));assert_eq!(view["appearances"][0]["color"],"#0072B2");
        let db=Connection::open(path).unwrap();assert_eq!(db.query_row("SELECT count(*) FROM documents",[],|r|r.get::<_,i64>(0)).unwrap(),0);drop(db);
        call(path,json!({"op":"office_calendar_create_local","title":"Offline"}));let view=call(path,json!({"op":"office_calendar_view"}));assert_eq!(view["offlineCalendars"].as_array().unwrap().len(),1);
        let doc=view["offlineCalendars"][0]["documentId"].clone();let local=call(path,json!({"op":"office_calendar_view","documentId":doc}));assert_eq!(local["documentId"],doc);
        let _=std::fs::remove_file(path);
    }
    #[test]
    fn imported_events_and_personal_marks_survive_without_documents(){
        let path=setup();let db=Connection::open(&path).unwrap();assert_eq!(db.query_row("SELECT count(*) FROM documents",[],|r|r.get::<_,i64>(0)).unwrap(),0);drop(db);
        call(&path,json!({"op":"office_calendar_mark","eventId":"provider-event","done":true}));
        let view=call(&path,json!({"op":"office_calendar_view"}));assert_eq!(view["entries"][0]["done"],true);assert_eq!(view["entries"][0]["calendarKey"],"fixture");
        call(&path,json!({"op":"office_apply","response":{"receipts":[],"changes":[{"entityId":"calendar-appearance:fixture","kind":"calendar-appearance","revision":1,"deleted":false,"payload":{"calendarKey":"fixture","color":"#D55E00"}}],"cursor":3,"hasMore":false}}));
        assert_eq!(call(&path,json!({"op":"office_calendar_view"}))["appearances"][0]["color"],"#D55E00");
        let db=Connection::open(&path).unwrap();assert_eq!(db.query_row("SELECT count(*) FROM documents",[],|r|r.get::<_,i64>(0)).unwrap(),0);drop(db);let _=std::fs::remove_file(path);
    }
    #[test]
    fn explicit_personal_mark_wins_over_stale_legacy_document() {
        let path = setup();
        let db = Connection::open(&path).unwrap();
        let raw: String = db.query_row("SELECT payload FROM office_entities WHERE id='provider-event'", [], |r| r.get(0)).unwrap();
        let mut entry: Value = serde_json::from_str(&raw).unwrap();
        entry["id"] = json!("provider-event");
        db.execute("INSERT INTO documents VALUES(123,'agenda','Legacy',?)", [json!([entry]).to_string()]).unwrap();
        db.execute("INSERT INTO office_map VALUES('agenda:123:provider-event','provider-event')", []).unwrap();
        drop(db);
        call(&path, json!({"op":"office_calendar_mark","eventId":"provider-event","done":true}));
        call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        assert_eq!(call(&path, json!({"op":"office_calendar_view"}))["entries"][0]["done"], true);
        // A later user action can clear the mark without resurrecting the legacy copy.
        call(&path, json!({"op":"office_calendar_mark","eventId":"provider-event","done":false}));
        call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        assert_eq!(call(&path, json!({"op":"office_calendar_view"}))["entries"][0]["done"], false);
        let _ = std::fs::remove_file(path);
    }
    fn call(path: &str, mut r: Value) -> Value {
        r["db"] = json!(path);
        crate::request(&r).unwrap()
    }
    fn setup() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!(
                "native-calendar-{}-{}-{}.sqlite",
                nonce,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .to_str()
            .unwrap()
            .to_owned();
        call(
            &path,
            json!({"op":"office_calendar_capabilities","enabled":true}),
        );
        call(
            &path,
            json!({"op":"office_apply","response":{"receipts":[],"changes":[
            {"entityId":"calendar-source:fixture","kind":"calendar-source","revision":1,"deleted":false,"payload":{"sourceId":"fixture","label":"Calendar","timezone":"Europe/Amsterdam","canWrite":true}},
            {"entityId":"provider-event","kind":"agenda-item","revision":1,"deleted":false,"payload":{"title":"Original","date":"2026-11-04","time":"10:00","duration":60,"task":false,"done":false,"external":{"sourceId":"fixture","calendarId":"cal","eventId":"upstream-event","version":"v1","readOnly":true,"start":{"dateTime":"2026-11-04T09:00:00Z","timeZone":"UTC"},"end":{"dateTime":"2026-11-04T10:00:00Z","timeZone":"UTC"}}}}
        ],"cursor":2,"hasMore":false}}),
        );
        path
    }
    fn payload() -> Value {
        json!({"sourceId":"fixture","action":"update","target":"provider-event","version":"v1","changes":{"title":"Desired"}})
    }
    #[test]
    fn overlays_never_modify_projection_and_intents_replay() {
        let path = setup();
        let id = "01234567-1234-4567-a123-0123456789ab";
        let submit = json!({"op":"office_calendar_submit","id":id,"payload":payload()});
        assert_eq!(call(&path, submit.clone())["status"], "pending");
        assert_eq!(call(&path, submit.clone())["id"], id);
        let view = call(&path, json!({"op":"office_calendar_view"}));
        assert_eq!(view["entries"][0]["title"], "Desired");
        assert_eq!(view["entries"][0]["calendarCommand"], id);
        let db=Connection::open(&path).unwrap();
        let raw:String=db.query_row("SELECT payload FROM office_entities WHERE id='provider-event'",[],|r|r.get(0)).unwrap();let original:Value=serde_json::from_str(&raw).unwrap();
        assert_eq!(original["title"], "Original");
        assert!(original.get("calendarCommand").is_none());drop(db);
        let first = call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        assert_eq!(first["operations"].as_array().unwrap().len(), 1);
        assert_eq!(first["operations"][0]["kind"], "calendar-command");
        call(&path, json!({"op":"office_calendar_view"}));
        let second = call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        assert_eq!(first["operations"], second["operations"]);
        let mut changed = submit;
        changed["payload"]["changes"]["title"] = json!("Other");
        changed["db"] = json!(path);
        assert!(crate::request(&changed).is_err());
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn canonical_rejection_applies_without_waiting_for_change_pagination() {
        let path = setup();
        let id = "01234567-1234-4567-a123-0123456789ab";
        call(
            &path,
            json!({"op":"office_calendar_submit","id":id,"payload":payload()}),
        );
        let prepared = call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        let sent = &prepared["operations"][0];
        let mut denied = sent["payload"].clone();
        denied["status"] = json!("rejected");
        denied["outcome"] = json!({"status":"rejected","code":"write_permission_revoked"});
        let receipt = json!({"opId":sent["opId"],"status":"accepted","revision":1,"record":{"entityId":id,"kind":"calendar-command","revision":1,"payload":denied,"deleted":false}});
        let mut bad = receipt.clone();
        bad["record"]["payload"]["target"] = json!("wrong");
        assert!(crate::request(&json!({"db":path,"op":"office_apply","response":{"receipts":[bad],"changes":[],"cursor":2,"hasMore":false}})).is_err());
        call(
            &path,
            json!({"op":"office_apply","response":{"receipts":[receipt],"changes":[],"cursor":2,"hasMore":false}}),
        );
        let view = call(&path, json!({"op":"office_calendar_view"}));
        assert_eq!(view["entries"][0]["title"], "Original");
        assert_eq!(view["commands"][0]["payload"]["status"], "rejected");
        assert_eq!(
            call(&path, json!({"op":"office_prepare","peer":"fixture"}))["operations"],
            json!([])
        );
        assert_eq!(
            call(
                &path,
                json!({"op":"office_calendar_submit","id":id,"payload":payload()})
            )["status"],
            "rejected"
        );
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn confirmed_review_removes_old_conflict_overlay_without_erasing_history() {
        let path = setup();
        let old = "01234567-1234-4567-a123-0123456789ab";
        let child = "11234567-1234-4567-a123-0123456789ab";
        let mut failed = payload();
        failed["status"] = json!("conflict");
        call(
            &path,
            json!({"op":"office_apply","response":{"receipts":[],"changes":[{"entityId":old,"kind":"calendar-command","revision":2,"deleted":false,"payload":failed}],"cursor":3,"hasMore":false}}),
        );
        assert_eq!(
            call(&path, json!({"op":"office_calendar_view"}))["entries"][0]["title"],
            "Desired"
        );
        let mut reviewed = payload();
        reviewed["resolves"] = json!(old);
        reviewed["status"] = json!("confirmed");
        reviewed["changes"] = json!({"title":"Original"});
        call(
            &path,
            json!({"op":"office_apply","response":{"receipts":[],"changes":[{"entityId":child,"kind":"calendar-command","revision":4,"deleted":false,"payload":reviewed}],"cursor":4,"hasMore":false}}),
        );
        let view = call(&path, json!({"op":"office_calendar_view"}));
        assert_eq!(view["entries"][0]["title"], "Original");
        assert!(view["entries"][0].get("calendarCommand").is_none());
        assert_eq!(view["commands"][0]["payload"]["status"], "conflict");
        assert_eq!(view["commands"][0]["resolved"], true);
        assert_eq!(
            call(&path, json!({"op":"office_prepare","peer":"fixture"}))["operations"],
            json!([])
        );
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn capability_upgrade_resets_filtered_cursor_once_and_holds_commands_on_downgrade() {
        let path = setup();
        call(
            &path,
            json!({"op":"office_calendar_submit","id":"01234567-1234-4567-a123-0123456789ab","payload":payload()}),
        );
        let prepared = call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        assert_eq!(prepared["cursor"], 2);
        call(
            &path,
            json!({"op":"office_calendar_capabilities","enabled":true}),
        );
        assert_eq!(
            call(&path, json!({"op":"office_prepare","peer":"fixture"}))["cursor"],
            2
        );
        call(
            &path,
            json!({"op":"office_calendar_capabilities","enabled":false}),
        );
        let held = call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        assert_eq!(held["operations"], json!([]));
        assert_eq!(held["pending"], 1);
        let result = call(
            &path,
            json!({"op":"office_apply","response":{"receipts":[],"changes":[],"cursor":2,"hasMore":false}}),
        );
        assert_eq!(result["again"], false);
        assert_eq!(
            call(&path, json!({"op":"office_calendar_view"}))["sources"][0]["canWrite"],
            false
        );
        call(
            &path,
            json!({"op":"office_calendar_capabilities","enabled":true}),
        );
        let resumed = call(&path, json!({"op":"office_prepare","peer":"fixture"}));
        assert_eq!(resumed["cursor"], 0);
        assert_eq!(resumed["operations"], prepared["operations"]);
        let _ = std::fs::remove_file(path);
    }
}
