use super::*;
fn path() -> String {
    std::env::temp_dir()
        .join(format!(
            "recovery-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
        .to_str()
        .unwrap()
        .to_owned()
}
fn call(p: &str, mut r: Value) -> Value {
    r["db"] = json!(p);
    request(&r).unwrap()
}
#[test]
fn binding_requires_review_and_never_merges_independent_datasets() {
    let p = path();
    let identity = json!({"datasetId":"11111111-1111-4111-a111-111111111111","generation":"22222222-2222-4222-a222-222222222222"});
    call(&p, json!({"op":"office_prepare","peer":"https://old"}));
    assert!(request(
        &json!({"db":p,"op":"office_rebind","peer":"https://new","identity":identity})
    )
    .is_err());
    assert_eq!(
        call(
            &p,
            json!({"op":"office_dataset","peer":"https://old","identity":identity})
        )["reviewRequired"],
        false
    );
    let mut foreign = identity.clone();
    foreign["datasetId"] = json!("33333333-3333-4333-a333-333333333333");
    assert!(
        request(&json!({"db":p,"op":"office_rebind","peer":"https://new","identity":foreign}))
            .is_err()
    );
    assert_eq!(
        call(
            &p,
            json!({"op":"office_dataset","peer":"https://new","identity":identity})
        )["reviewRequired"],
        true
    );
    call(
        &p,
        json!({"op":"office_rebind","peer":"https://new","identity":identity}),
    );
    call(&p, json!({"op":"office_prepare","peer":"https://new"}));
    let mut restored = identity.clone();
    restored["generation"] = json!("44444444-4444-4444-a444-444444444444");
    assert_eq!(
        call(
            &p,
            json!({"op":"office_dataset","peer":"https://new","identity":restored})
        )["reviewRequired"],
        true
    );
    let backup = call(&p, json!({"op":"backup"}));
    let backup = backup["path"].as_str().unwrap();
    let db = Connection::open(backup).unwrap();
    let id: String = db
        .query_row(
            "SELECT value FROM office_state WHERE key='dataset_id'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(id, identity["datasetId"]);
    drop(db);
    std::fs::remove_file(backup).unwrap();
    std::fs::remove_file(p).unwrap();
}
#[test]
fn conflict_resolution_checks_payload_not_just_revision() {
    let p = path();
    call(&p, json!({"op":"list"}));
    let c = Connection::open(&p).unwrap();
    let local = json!({"title":"Draft","body":{"text":"local"}});
    let remote = json!({"title":"Draft","body":{"text":"remote"}});
    c.execute(
        "INSERT INTO office_entities(id,kind,payload,revision) VALUES('entity','word',?,5)",
        [serde_json::to_string_pretty(&remote).unwrap()],
    )
    .unwrap();
    c.execute(
        "INSERT INTO office_conflicts VALUES('conflict','entity',?)",
        [local.to_string()],
    )
    .unwrap();
    drop(c);
    assert_eq!(
        call(&p, json!({"op":"office_conflicts"}))
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(request(&json!({"db":p,"op":"office_conflict_resolve","id":"conflict","action":"local","revision":5,"current":local})).is_err());
    call(
        &p,
        json!({"op":"office_conflict_resolve","id":"conflict","action":"local","revision":5,"current":remote}),
    );
    assert_eq!(call(&p, json!({"op":"office_conflicts"})), json!([]));
    let batch = call(
        &p,
        json!({"op":"office_prepare","peer":"https://server","publicationPolicy":true}),
    );
    assert!(batch["operations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["entityId"] == "entity" && v["payload"]["body"]["text"] == "local"));
    std::fs::remove_file(p).unwrap();
}

#[test]
fn dataset_check_never_enrolls_and_reports_prior_identity() {
    let p=path();
    let identity=json!({"datasetId":"11111111-1111-4111-a111-111111111111","generation":"22222222-2222-4222-a222-222222222222"});
    call(&p,json!({"op":"office_prepare","peer":"https://old"}));
    let first=call(&p,json!({"op":"office_dataset_check","peer":"https://old","identity":identity}));
    assert_eq!(first["previousIdentityVerified"],false);
    let db=Connection::open(&p).unwrap();
    assert_eq!(sync::state(&db,"dataset_id").unwrap(),"");
    drop(db);
    let mut other=identity.clone();other["datasetId"]=json!("33333333-3333-4333-a333-333333333333");
    assert!(request(&json!({"db":p,"op":"office_dataset_check","peer":"https://old","identity":other})).is_ok());
    call(&p,json!({"op":"office_dataset","peer":"https://old","identity":identity}));
    let verified=call(&p,json!({"op":"office_dataset_check","peer":"https://old","identity":identity}));
    assert_eq!(verified["previousIdentityVerified"],false);
    assert!(request(&json!({"db":p,"op":"office_dataset_check","peer":"https://old","identity":other})).is_err());
    let mut restored=identity.clone();restored["generation"]=json!("44444444-4444-4444-a444-444444444444");
    let proof=call(&p,json!({"op":"office_dataset_check","peer":"https://old","identity":restored}));
    assert_eq!(proof["reviewRequired"],true);assert_eq!(proof["previousIdentityVerified"],false);
    let db=Connection::open(&p).unwrap();assert_eq!(sync::state(&db,"dataset_generation").unwrap(),identity["generation"].as_str().unwrap());drop(db);
    std::fs::remove_file(p).unwrap();
}

#[test]
fn office_setup_cannot_launder_unknown_chat_provenance() {
 let p=path();let peer="https://same";
 let identity=json!({"datasetId":"11111111-1111-4111-a111-111111111111","generation":"22222222-2222-4222-a222-222222222222"});
 call(&p,json!({"op":"office_prepare","peer":peer}));
 call(&p,json!({"op":"office_rebind","peer":peer,"identity":identity}));
 assert_eq!(call(&p,json!({"op":"office_dataset_check","peer":peer,"identity":identity}))["previousIdentityVerified"],false);
 std::fs::remove_file(p).unwrap();
}
#[test]
fn restore_retains_preexisting_chat_generation_even_after_office_confirmation() {
 let p=path();let peer="https://same";
 let identity=json!({"datasetId":"11111111-1111-4111-a111-111111111111","generation":"22222222-2222-4222-a222-222222222222"});
 call(&p,json!({"op":"office_prepare","peer":peer}));
 let db=Connection::open(&p).unwrap();sync::set(&db,"dataset_id",identity["datasetId"].as_str().unwrap()).unwrap();sync::set(&db,"dataset_generation",identity["generation"].as_str().unwrap()).unwrap();drop(db);
 assert_eq!(call(&p,json!({"op":"office_dataset_check","peer":peer,"identity":identity}))["previousIdentityVerified"],true);
 let mut restored=identity.clone();restored["generation"]=json!("44444444-4444-4444-a444-444444444444");
 call(&p,json!({"op":"office_rebind","peer":peer,"identity":restored}));
 let proof=call(&p,json!({"op":"office_dataset_check","peer":peer,"identity":restored}));
 assert_eq!(proof["reviewRequired"],false);assert_eq!(proof["previousIdentityVerified"],false);
 std::fs::remove_file(p).unwrap();
}
