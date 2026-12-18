//! Required wire surface for carina#4233 stage A. No core API is needed to
//! demonstrate the missing-field and protocol-version failures on main.

use carina_provider_protocol::types::ProviderSchemaEnvelope;

#[test]
fn assignability_edges_constructor_rejects_self_edges() {
    assert!(
        carina_provider_protocol::types::AssignabilityEdgeDeclaration::new(
            "semantic.Bucket.Name",
            "semantic.Bucket.Name",
        )
        .is_err()
    );
}

#[test]
fn assignability_edges_deserialization_cannot_bypass_constructor_validation() {
    assert!(
        serde_json::from_value::<ProviderSchemaEnvelope>(serde_json::json!({
            "resources": [],
            "functions": [],
            "assignability_edges": [{
                "source": "semantic.Bucket.Name",
                "sink": "semantic.Bucket.Name",
            }],
        }))
        .is_err()
    );
}

#[test]
fn assignability_edges_field_is_required_even_when_empty() {
    let error = serde_json::from_value::<ProviderSchemaEnvelope>(serde_json::json!({
        "resources": [],
        "functions": [],
    }))
    .expect_err("omitting assignability_edges must not silently mean no edges");
    assert!(error.to_string().contains("assignability_edges"), "{error}");
}

#[test]
fn assignability_edges_wire_json_round_trip_retains_declarations() {
    let json = serde_json::json!({
        "resources": [],
        "functions": [],
        "assignability_edges": [
            {"source": "semantic.Bucket.NewName", "sink": "semantic.Bucket.Name"},
            {"source": "semantic.Bucket.Name", "sink": "semantic.Bucket.Reference"},
        ],
    });
    let envelope: ProviderSchemaEnvelope = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(envelope).unwrap(), json);
}

#[test]
fn assignability_edges_protocol_version_is_current() {
    assert_eq!(carina_provider_protocol::PROTOCOL_VERSION, 30);
}

#[test]
fn assignability_edges_min_supported_protocol_version_is_current() {
    assert_eq!(carina_provider_protocol::MIN_SUPPORTED_PROTOCOL_VERSION, 30);
}

#[test]
fn provider_schema_envelope_requires_known_fields_and_accepts_unknown_fields() {
    let complete = serde_json::json!({
        "resources": [],
        "assignability_edges": [],
        "functions": [],
    });
    for field in ["resources", "assignability_edges", "functions"] {
        let mut incomplete = complete.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        let error = serde_json::from_value::<ProviderSchemaEnvelope>(incomplete).unwrap_err();
        assert!(error.to_string().contains(field), "{error}");
    }
    let mut extended = complete.clone();
    extended["unexpected"] = serde_json::json!([]);
    let envelope = serde_json::from_value::<ProviderSchemaEnvelope>(extended)
        .expect("unknown envelope fields are accepted");
    assert_eq!(serde_json::to_value(envelope).unwrap(), complete);
}
