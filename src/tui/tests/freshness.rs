use super::*;
#[test]
fn delivery_fields_read_from_hubs_that_send_them_and_default_otherwise() {
    let new: Snapshot = serde_json::from_value(serde_json::json!({
        "hub_epoch": "e1",
        "capabilities": {"delivery": true},
        "roster": [{"peer_id": "pi", "push": true, "acks": true, "queued": 3}]
    }))
    .unwrap();
    assert_eq!(new.hub_epoch, "e1");
    assert!(new.capabilities.delivery);
    assert!(new.roster[0].push);
    assert_eq!(new.roster[0].queued, 3);
    let old: Snapshot =
        serde_json::from_value(serde_json::json!({"roster": [{"peer_id": "pi"}]})).unwrap();
    assert!(
        !old.capabilities.delivery,
        "an old hub says nothing about delivery"
    );
    assert!(!old.roster[0].push);
    assert_eq!(old.roster[0].queued, 0);
    assert!(old.hub_epoch.is_empty());
}
