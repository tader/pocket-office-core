//! Durable publication deadlines; immutable outbox payloads are never rewritten.
use rusqlite::{params, Connection, OptionalExtension};
type Result<T> = std::result::Result<T, String>;
fn err(e: impl ToString) -> String {
    e.to_string()
}
pub fn init(c: &Connection) -> Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS office_publication(entity TEXT PRIMARY KEY,first_edit INTEGER NOT NULL,last_edit INTEGER NOT NULL,after_send INTEGER NOT NULL DEFAULT 0,forced INTEGER NOT NULL DEFAULT 0,force_after_send INTEGER NOT NULL DEFAULT 0)").map_err(err)?;
    let mut q = c
        .prepare("PRAGMA table_info(office_publication)")
        .map_err(err)?;
    let names = q
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(err)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(err)?;
    drop(q);
    if !names.iter().any(|s| s == "force_after_send") {
        c.execute_batch(
            "ALTER TABLE office_publication ADD COLUMN force_after_send INTEGER NOT NULL DEFAULT 0",
        )
        .map_err(err)?;
    }
    Ok(())
}
pub fn frozen(c: &Connection, id: &str) -> Result<()> {
    c.execute(
        "UPDATE office_publication SET force_after_send=0 WHERE entity=?",
        [id],
    )
    .map_err(err)?;
    Ok(())
}

pub fn changed(c: &Connection, id: &str, now: i64) -> Result<()> {
    c.execute("INSERT INTO office_publication(entity,first_edit,last_edit) VALUES(?,?,?) ON CONFLICT(entity) DO UPDATE SET last_edit=excluded.last_edit,after_send=CASE WHEN after_send=0 AND EXISTS(SELECT 1 FROM office_outbox WHERE entity=excluded.entity) THEN excluded.last_edit ELSE after_send END",params![id,now,now]).map_err(err)?;
    Ok(())
}
pub fn deadline(c: &Connection, id: &str) -> Result<i64> {
    Ok(c.query_row("SELECT CASE WHEN forced=1 THEN 0 ELSE min(last_edit+10000,first_edit+60000) END FROM office_publication WHERE entity=?",[id],|r|r.get(0)).optional().map_err(err)?.unwrap_or(0))
}
pub fn eligible(
    c: &Connection,
    id: &str,
    kind: &str,
    deleted: bool,
    enabled: bool,
    now: i64,
) -> Result<bool> {
    Ok(!enabled || deleted || !matches!(kind, "word" | "sheet") || deadline(c, id)? <= now)
}
pub fn force(c: &Connection, id: Option<&str>) -> Result<()> {
    if let Some(id) = id {
        c.execute(
            "UPDATE office_publication SET forced=1,force_after_send=CASE WHEN EXISTS(SELECT 1 FROM office_outbox WHERE entity=office_publication.entity) THEN 1 ELSE 0 END WHERE entity=?",
            [id],
        )
        .map_err(err)?;
    } else {
        c.execute("UPDATE office_publication SET forced=1,force_after_send=CASE WHEN EXISTS(SELECT 1 FROM office_outbox WHERE entity=office_publication.entity) THEN 1 ELSE 0 END", [])
            .map_err(err)?;
    }
    Ok(())
}
pub fn acknowledged(c: &Connection, id: &str, unchanged: bool) -> Result<bool> {
    let requested: bool = c
        .query_row(
            "SELECT force_after_send=1 FROM office_publication WHERE entity=?",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)?
        .unwrap_or(false);
    if unchanged && !requested {
        c.execute("DELETE FROM office_publication WHERE entity=?", [id])
            .map_err(err)?;
    } else {
        c.execute("UPDATE office_publication SET first_edit=CASE WHEN after_send>0 THEN after_send ELSE first_edit END,after_send=0,forced=force_after_send,force_after_send=0 WHERE entity=?",[id]).map_err(err)?;
    }
    Ok(unchanged && requested)
}
pub fn next(c: &Connection, now: i64) -> Result<Option<i64>> {
    c.query_row("SELECT min(min(p.last_edit+10000,p.first_edit+60000)) FROM office_publication p JOIN office_entities e ON e.id=p.entity WHERE e.dirty=1 AND e.blocked=0 AND e.kind IN ('word','sheet') AND e.deleted=0 AND p.forced=0 AND NOT EXISTS(SELECT 1 FROM office_outbox b WHERE b.entity=p.entity) AND min(p.last_edit+10000,p.first_edit+60000)>?",[now],|r|r.get(0)).map_err(err)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE office_outbox(entity TEXT);CREATE TABLE office_entities(id TEXT,dirty INTEGER,blocked INTEGER,kind TEXT,deleted INTEGER)").unwrap();
        init(&c).unwrap();
        c
    }
    #[test]
    fn quiet_period_and_maximum_deadline() {
        let c = db();
        changed(&c, "a", 1000).unwrap();
        assert_eq!(deadline(&c, "a").unwrap(), 11000);
        for t in [9000, 17000, 25000, 33000, 41000, 49000, 57000] {
            changed(&c, "a", t).unwrap();
        }
        assert_eq!(deadline(&c, "a").unwrap(), 61000);
        assert!(!eligible(&c, "a", "word", false, true, 60999).unwrap());
        assert!(eligible(&c, "a", "word", false, true, 61000).unwrap());
    }
    #[test]
    fn newer_edits_survive_lost_response_and_ack() {
        let c = db();
        changed(&c, "a", 1000).unwrap();
        c.execute("INSERT INTO office_outbox VALUES('a')", [])
            .unwrap();
        changed(&c, "a", 12000).unwrap();
        changed(&c, "a", 15000).unwrap();
        acknowledged(&c, "a", false).unwrap();
        assert_eq!(deadline(&c, "a").unwrap(), 25000);
        changed(&c, "a", 69000).unwrap();
        assert_eq!(deadline(&c, "a").unwrap(), 72000);
        acknowledged(&c, "a", true).unwrap();
        assert_eq!(deadline(&c, "a").unwrap(), 0);
    }
    #[test]
    fn force_is_per_document_and_commands_are_immediate() {
        let c = db();
        changed(&c, "a", 1000).unwrap();
        changed(&c, "b", 2000).unwrap();
        force(&c, Some("a")).unwrap();
        assert!(eligible(&c, "a", "word", false, true, 3000).unwrap());
        assert!(!eligible(&c, "b", "sheet", false, true, 3000).unwrap());
        assert!(eligible(&c, "b", "calendar-command", false, true, 3000).unwrap());
        assert!(eligible(&c, "b", "sheet", true, true, 3000).unwrap());
        assert!(eligible(&c, "b", "sheet", false, false, 3000).unwrap());
    }
    #[test]
    fn deadlines_are_durable_and_blocked_rows_do_not_spin() {
        let c = db();
        changed(&c, "a", 1000).unwrap();
        c.execute("INSERT INTO office_entities VALUES('a',1,0,'word',0)", [])
            .unwrap();
        assert_eq!(next(&c, 5000).unwrap(), Some(11000));
        c.execute("UPDATE office_entities SET blocked=1", [])
            .unwrap();
        assert_eq!(next(&c, 5000).unwrap(), None);
    }
    #[test]
    fn prepare_batches_waiting_documents_without_starving_deletion() {
        use serde_json::json;
        let file = std::env::temp_dir().join(format!("publication-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let db = file.to_str().unwrap();
        for id in 1..=21 {
            crate::request(&json!({"db":db,"op":"save","id":id,"kind":"word","title":format!("Document {id}"),"body":{"text":"draft","styles":[]}})).unwrap();
        }
        let prepared=crate::request(&json!({"db":db,"op":"office_prepare","peer":"https://test.invalid","publicationPolicy":true})).unwrap();
        assert_eq!(prepared["operations"].as_array().unwrap().len(), 0);
        assert!(prepared["nextPublishAt"].as_i64().unwrap() > 0);
        crate::request(&json!({"db":db,"op":"delete","id":21})).unwrap();
        let ready =
            crate::request(&json!({"db":db,"op":"office_prepare","peer":"https://test.invalid"}))
                .unwrap();
        assert_eq!(ready["operations"].as_array().unwrap().len(), 1);
        assert_eq!(ready["operations"][0]["deleted"], true);
        crate::request(&json!({"db":db,"op":"office_flush","documentId":1})).unwrap();
        let flushed =
            crate::request(&json!({"db":db,"op":"office_prepare","peer":"https://test.invalid"}))
                .unwrap();
        assert_eq!(flushed["operations"].as_array().unwrap().len(), 2);
        let retry =
            crate::request(&json!({"db":db,"op":"office_prepare","peer":"https://test.invalid"}))
                .unwrap();
        assert_eq!(flushed["operations"], retry["operations"]);
        let _ = std::fs::remove_file(file);
    }
    #[test]
    fn explicit_flush_does_not_make_later_autosaves_always_immediate() {
        let c = db();
        changed(&c, "a", 1000).unwrap();
        force(&c, Some("a")).unwrap();
        c.execute("INSERT INTO office_outbox VALUES('a')", [])
            .unwrap();
        frozen(&c, "a").unwrap();
        changed(&c, "a", 2000).unwrap();
        acknowledged(&c, "a", false).unwrap();
        assert_eq!(deadline(&c, "a").unwrap(), 12000);
        force(&c, Some("a")).unwrap();
        acknowledged(&c, "a", false).unwrap();
        assert_eq!(deadline(&c, "a").unwrap(), 0);
    }
}
