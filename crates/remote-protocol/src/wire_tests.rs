use crate::wire::*;
use serde_json::{Value, json};

const OPERATION: &str = r#"{
  "protocol_version":{"major":1,"minor":0},"asset_build_id":"build-a",
  "server_epoch":"epoch-a","writer_lease":"lease-a","operation_seq":"9007199254740993",
  "document_id":"doc-a","expected_revision":"18446744073709551615","snapshot_id":"snap-a",
  "action":{"kind":"ui_intent","intent":{"node":"tool/field",
    "instance":{"module":"tool","instance":"9007199254740994"},
    "act":{"gesture":{"update":{"dt_ms":"9007199254740995"}}},"phase":"live"}}
}"#;

const SNAPSHOT: &str = r#"{
  "snapshot_id":"s1","server_epoch":"e1","document_id":"d1","document_revision":"9007199254740993",
  "persistence":{"dirty":true,"saved_revision":"3","recovery_available":false},
  "capabilities":{"edit":false,"writer_lease":false,"snapshots":false,"scenes":false,"cancel_running_operation":false},
  "scene":null,"effect_cursor":"4",
  "frame":{"modules":[{"module":"tool","role":"tool_panel",
    "instance":{"module":"tool","instance":"9007199254740995"},
    "root":{"id":"tool","kind":{"group":{"purpose":"section","label":null,"children":[
      {"id":"tool/value","kind":{"value":{"label":null,"ty":"text","value":{"text":"hi"},
        "revision":"9007199254740997","availability":"enabled","commit":"on_submit","help":null}}},
      {"id":"tool/notice","kind":{"notice":{"severity":"info","text":{"user":"notice"},"actions":[],"lifetime":{"timed":{"ms":"9007199254740999"}}}}},
      {"id":"tool/canvas","kind":{"canvas":{"kind":"view_navigator","data":{"revision":99,"instance":42,"ms":5},"fallback":{"id":"tool/fallback","kind":"separator"}}}}
    ]}}}}
  ]}
}"#;

#[test]
fn canonical_counters_and_strict_operation_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let op: OperationRequest = serde_json::from_str(OPERATION)?;
    assert_eq!(op.operation_seq, Counter(9_007_199_254_740_993));
    assert_eq!(op.expected_revision, Counter(u64::MAX));
    let Action::UiIntent { intent } = op.action else { return Err("wrong action".into()) };
    assert_eq!(intent.instance.instance, Counter(9_007_199_254_740_994));
    let native: solidcraft_ui_intent::Intent = intent.into();
    assert_eq!(native.instance.instance, 9_007_199_254_740_994);
    assert_eq!(serde_json::to_string(&Counter(u64::MAX))?, "\"18446744073709551615\"");
    for input in ["0", "-1", "1.0", "\"\"", "\"01\"", "\"+1\"", "\"-1\"", "\" 1\"", "\"18446744073709551616\""] {
        assert!(serde_json::from_str::<Counter>(input).is_err(), "accepted {input}");
    }
    let value: Value = serde_json::from_str(OPERATION)?;
    for (field, bad) in [
        ("operation_seq", json!(3)),
        ("expected_revision", json!("03")),
        ("action", json!({"kind":"command","name":"x"})),
        ("action", json!({"kind":"undo","extra":true})),
    ] {
        let mut malformed = value.clone();
        malformed[field] = bad;
        assert!(serde_json::from_value::<OperationRequest>(malformed).is_err(), "accepted {field}");
    }
    let mut extra = value;
    extra["unknown"] = json!(true);
    assert!(serde_json::from_value::<OperationRequest>(extra).is_err());
    Ok(())
}

#[test]
fn lease_schema_is_flat_and_strict() -> Result<(), Box<dyn std::error::Error>> {
    let raw = r#"{"protocol_version":{"major":1,"minor":0},"asset_build_id":"build-a","server_epoch":"epoch-a","page_id":"page-a","action":{"kind":"release","writer_lease":"lease-a"}}"#;
    let request: LeaseRequest = serde_json::from_str(raw)?;
    assert!(matches!(request.action, LeaseAction::Release { .. }));
    assert_eq!(serde_json::to_value(&request)?, serde_json::from_str::<Value>(raw)?);
    let resume: LeaseRequest = serde_json::from_str(&raw.replace("\"release\"", "\"resume\""))?;
    assert!(matches!(&resume.action, LeaseAction::Resume { writer_lease } if writer_lease.0 == "lease-a"));
    assert!(!format!("{resume:?}").contains("lease-a"));
    assert!(serde_json::from_str::<LeaseRequest>(&raw.replace("\"kind\":\"release\"", "\"kind\":\"release\",\"other\":1")).is_err());
    assert!(serde_json::from_str::<LeaseRequest>(&raw.replace("\"release\"", "\"unknown\"")).is_err());
    let bad_acquire = raw.replace("\"kind\":\"release\",\"writer_lease\":\"lease-a\"", "\"kind\":\"acquire\",\"extra\":1");
    assert!(serde_json::from_str::<LeaseRequest>(&bad_acquire).is_err());
    Ok(())
}

#[test]
fn handshake_is_read_only_and_refuses_incompatible_clients() {
    let handshake = Handshake {
        protocol_version: PROTOCOL_VERSION,
        asset_build_id: Some("build-a".into()),
        server_epoch: "e".into(),
        capabilities: Capabilities::default(),
    };
    let mut client = ClientIdentity { protocol_version: ProtocolVersion { major: 1, minor: 9 }, asset_build_id: Some("build-a".into()) };
    assert_eq!(handshake.check_client(&client), Ok(()));
    client.protocol_version.major = 2;
    assert_eq!(handshake.check_client(&client), Err(RefusalCode::ProtocolMismatch));
    client.protocol_version.major = 1;
    client.asset_build_id = None;
    assert_eq!(handshake.check_client(&client), Err(RefusalCode::BuildMismatch));
    client.asset_build_id = Some("other".into());
    assert_eq!(handshake.check_client(&client), Err(RefusalCode::BuildMismatch));
    let missing = Handshake { asset_build_id: None, ..handshake };
    assert_eq!(missing.check_client(&client), Err(RefusalCode::BuildMismatch));
}

#[test]
fn semantic_frame_preserves_exact_counters_and_opaque_canvas_data() -> Result<(), Box<dyn std::error::Error>> {
    let raw: Value = serde_json::from_str(SNAPSHOT)?;
    let snapshot: Snapshot = serde_json::from_value(raw.clone())?;
    assert_eq!(snapshot.frame.modules[0].instance.instance, 9_007_199_254_740_995);
    let encoded = serde_json::to_value(&snapshot)?;
    let children = &encoded["frame"]["modules"][0]["root"]["kind"]["group"]["children"];
    assert_eq!(children[0]["kind"]["value"]["revision"], "9007199254740997");
    assert_eq!(children[1]["kind"]["notice"]["lifetime"]["timed"]["ms"], "9007199254740999");
    assert_eq!(children[2]["kind"]["canvas"]["data"], json!({"revision":99,"instance":42,"ms":5}));
    let mut bad = raw.clone();
    bad["frame"]["modules"][0]["instance"]["instance"] = json!(9007199254740995_u64);
    assert!(serde_json::from_value::<Snapshot>(bad).is_err());
    let mut bad = raw;
    bad["frame"]["modules"][0]["root"]["kind"]["group"]["children"][0]["kind"]["value"]["revision"] = json!("01");
    assert!(serde_json::from_value::<Snapshot>(bad).is_err());
    Ok(())
}

#[test]
fn effects_are_not_replayed_or_applied_to_replaced_instances() -> Result<(), Box<dyn std::error::Error>> {
    let snapshot: Snapshot = serde_json::from_str(SNAPSHOT)?;
    let mut tracker = EffectTracker::attach(&snapshot);
    let mut effect: EffectEnvelope = serde_json::from_str(
        r#"{"server_epoch":"e1","effect_id":"4","snapshot_id":"s1","instance":{"module":"tool","instance":"9007199254740995"},"operation_seq":"8","effect":{"kind":"close"}}"#,
    )?;
    let instance = effect.instance.clone();
    assert!(!tracker.accept(&effect, &snapshot.snapshot_id, &instance));
    effect.effect_id = Counter(5);
    effect.server_epoch = "another-process".into();
    assert!(!tracker.accept(&effect, &snapshot.snapshot_id, &instance));
    effect.server_epoch = "e1".into();
    let replaced = UiEpoch { instance: Counter(instance.instance.0 + 1), ..instance.clone() };
    assert!(!tracker.accept(&effect, &snapshot.snapshot_id, &replaced));
    assert!(!tracker.accept(&effect, &SnapshotId("s2".into()), &instance));
    assert!(tracker.accept(&effect, &snapshot.snapshot_id, &instance));
    assert!(!tracker.accept(&effect, &snapshot.snapshot_id, &instance));
    effect.effect_id = Counter(6);
    assert!(tracker.accept(&effect, &snapshot.snapshot_id, &instance));
    effect.effect_id = Counter(5);
    assert!(!tracker.accept(&effect, &snapshot.snapshot_id, &instance));
    assert!(serde_json::from_str::<PresentationEffect>(r#"{"kind":"wake_after","ms":"10"}"#).is_err());
    Ok(())
}

#[test]
fn unadmitted_refusals_do_not_echo_request_data() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        serde_json::to_value(Refusal::unadmitted(RefusalCode::InvalidRequest))?,
        json!({"code":"invalid_request","message":"Invalid request","admitted":false})
    );
    Ok(())
}
