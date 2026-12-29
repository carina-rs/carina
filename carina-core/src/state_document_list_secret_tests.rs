use super::*;
use serde_json::{Value, json};

fn hash(value: &str) -> Value {
    json!({"$secret": crate::resource::RedactedSecretHash::generate(value.as_bytes()).encoded_digest()})
}

fn row(attributes: Value, write_only: Value, nested: Value) -> Value {
    json!({
        "provider": "mock", "resource_type": "test.resource", "identity": "owner",
        "current": {
            "kind": "applied", "identifier": "owner", "attributes": attributes,
            "write_only_attributes": write_only, "nested_write_only": nested,
        },
    })
}

fn decode(mut row: Value) -> Value {
    let decoded: DecodedResourceState = serde_json::from_value(row.clone()).unwrap();
    row["current"] = serde_json::to_value(decoded.current()).unwrap();
    if let Some(deposed) = row.get_mut("deposed").and_then(Value::as_array_mut) {
        for (encoded, decoded) in deposed.iter_mut().zip(decoded.deposed) {
            encoded["attributes"] = serde_json::to_value(decoded.attributes).unwrap();
        }
    }
    row
}

#[test]
fn legacy_list_hash_collapses_the_outermost_list_and_keeps_map_siblings() {
    let first = hash("first");
    let attributes = json!({"config": {
        "public": "visible", "$$secret": "ordinary escaped key",
        "rules": [{"a": first, "nested": [{"value": hash("second")}]}],
    }});
    let loaded = decode(row(attributes, json!([]), json!({})));
    assert_eq!(
        loaded["current"]["attributes"],
        json!({"config": {
            "public": "visible", "$$secret": "ordinary escaped key", "rules": first,
        }})
    );
    assert_eq!(decode(loaded.clone()), loaded, "decoding twice is stable");
}

#[test]
fn recorded_nested_write_only_hashes_keep_the_list_byte_identical() {
    let accepted = hash("accepted");
    let attributes = json!({"actions": [{"oidc": {"client_secret": {"nested": accepted}}}]});
    let nested = json!({"actions": [[[
        {"kind": "list_index", "value": 0},
        {"kind": "struct_field", "value": "oidc"},
        {"kind": "struct_field", "value": "client_secret"},
    ], {"nested": accepted}]]});
    let loaded = decode(row(attributes.clone(), json!([]), nested));
    assert_eq!(loaded["current"]["attributes"], attributes);
    assert_eq!(
        serde_json::to_vec(&loaded["current"]["attributes"]).unwrap(),
        serde_json::to_vec(&attributes).unwrap()
    );
}

#[test]
fn mixed_recorded_and_unrecorded_hashes_collapse_to_the_first_hash() {
    let first = hash("accepted");
    let nested = json!({"actions": [[[
        {"kind": "list_index", "value": 0},
        {"kind": "struct_field", "value": "a"},
    ], first]]});
    let loaded = decode(row(
        json!({"actions": [{"a": first, "z": hash("unrecorded")}]}),
        json!([]),
        nested,
    ));
    assert_eq!(loaded["current"]["attributes"]["actions"], first);
}

#[test]
fn top_level_write_only_and_hash_free_lists_remain_byte_identical() {
    let attributes = json!({
        "passwords": [{"value": hash("accepted")}],
        "rules": [{"action": "public"}, {"action": "public"}, {"$$secret": "ordinary key"}],
        "tags": {"private": hash("map leaf"), "public": "visible"},
    });
    let loaded = decode(row(attributes.clone(), json!(["passwords"]), json!({})));
    assert_eq!(loaded["current"]["attributes"], attributes);
    assert_eq!(
        serde_json::to_vec(&loaded["current"]["attributes"]).unwrap(),
        serde_json::to_vec(&attributes).unwrap()
    );
}

#[test]
fn missing_identifier_and_deposed_rows_collapse_without_write_only_evidence() {
    let marker = hash("old");
    let mut encoded = row(json!({"rules": [{"action": marker}]}), json!([]), json!({}));
    encoded["current"]["kind"] = json!("missing_identifier");
    encoded["current"]
        .as_object_mut()
        .unwrap()
        .remove("identifier");
    encoded["deposed"] = json!([{
        "key": "old", "identifier": "old-owner", "attributes": {"rules": [{"action": marker}]},
    }]);
    let loaded = decode(encoded);
    assert_eq!(loaded["current"]["attributes"]["rules"], marker);
    assert_eq!(loaded["deposed"][0]["attributes"]["rules"], marker);
}

#[test]
fn nested_write_only_map_keys_are_matched_without_persisted_key_escaping() {
    let marker = hash("accepted");
    let attributes = json!({"config": {"$$account": {
        "entries": [{"client_secret": marker}], "public": "visible",
    }}});
    let recorded = json!({"config": [[[
        {"kind": "map_key", "value": "$account"},
        {"kind": "struct_field", "value": "entries"},
        {"kind": "list_index", "value": 0},
        {"kind": "struct_field", "value": "client_secret"},
    ], marker]]});
    let loaded = decode(row(attributes.clone(), json!([]), recorded));
    assert_eq!(loaded["current"]["attributes"], attributes);
}

#[test]
fn recorded_write_only_fields_cover_other_indexes_but_not_sibling_fields() {
    let marker = hash("accepted");
    let recorded = json!({"actions": [[[
        {"kind": "list_index", "value": 0},
        {"kind": "struct_field", "value": "oidc"},
        {"kind": "struct_field", "value": "client_secret"},
    ], marker]]});
    let mut attributes = json!({"actions": [
        {"type": "forward", "target": "public"},
        {"type": "oidc", "oidc": {"issuer": "i", "client_secret": marker}},
    ]});
    let loaded = decode(row(attributes.clone(), json!([]), recorded.clone()));
    assert_eq!(loaded["current"]["attributes"], attributes);
    assert_eq!(
        serde_json::to_vec(&loaded["current"]["attributes"]).unwrap(),
        serde_json::to_vec(&attributes).unwrap()
    );

    attributes["actions"][1]["oidc"]
        .as_object_mut()
        .unwrap()
        .remove("client_secret");
    attributes["actions"][1]["oidc"]["issuer"] = marker.clone();
    let loaded = decode(row(attributes, json!([]), recorded));
    assert_eq!(loaded["current"]["attributes"]["actions"], marker);
}
