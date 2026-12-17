//! The required function table crosses the sole typed core/protocol seam.

use carina_core::protocol_convert::{
    protocol_to_provider_schema_witness, provider_schema_to_protocol, resource_schema_to_protocol,
};
use carina_core::schema::{ResourceSchema, ValidatedConfigSchema, ValidatedProviderSchemaWitness};
use carina_provider_protocol::types::ProviderSchemaEnvelope;
use serde_json::{Value, json};

fn string_type() -> Value {
    json!({"type": "String", "identity_layer": {}, "member_layer": {}})
}

fn function(name: &str) -> Value {
    json!({
        "name": name,
        "params": [
            {"name": "ciphertext", "type": string_type(), "optional": false},
            {"name": "key_id", "type": string_type(), "optional": true}
        ],
        "returns": {"kind": "secret", "type": string_type()}
    })
}

fn envelope(functions: Value) -> Value {
    json!({
        "resources": [], "reference_forms": [], "assignability_edges": [],
        "functions": functions
    })
}

fn admit(value: Value) -> Result<ValidatedProviderSchemaWitness, String> {
    let wire: ProviderSchemaEnvelope =
        serde_json::from_value(value).map_err(|error| error.to_string())?;
    protocol_to_provider_schema_witness(&wire, ValidatedConfigSchema::default())
        .map_err(|error| error.to_string())
}

fn functions_by_name(wire: &Value) -> Vec<Value> {
    let mut declarations = wire["functions"].as_array().unwrap().clone();
    declarations.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    declarations
}

#[test]
fn provider_functions_schema_requires_the_functions_field() {
    let mut wire = envelope(json!([]));
    wire.as_object_mut().unwrap().remove("functions");
    assert!(
        serde_json::from_value::<ProviderSchemaEnvelope>(wire).is_err(),
        "protocol 30 must reject an omitted function table, even for a provider with none"
    );
}

#[test]
fn provider_functions_schema_emits_an_explicit_empty_table() {
    let witness = admit(envelope(json!([]))).unwrap();
    let wire = serde_json::to_value(provider_schema_to_protocol(&witness).unwrap()).unwrap();
    assert_eq!(wire["functions"], json!([]));
}

#[test]
fn provider_functions_supplement_retains_the_complete_function_table() {
    let mut registry = carina_core::schema::SchemaRegistry::new();
    let declared = admit(envelope(json!([function("kms.decrypt")]))).unwrap();
    registry
        .supplement_provider_witness("example", &declared)
        .unwrap();
    assert_eq!(
        registry.functions("example").unwrap()[0].name,
        "kms.decrypt"
    );
    registry
        .supplement_provider_witness("example", &admit(envelope(json!([]))).unwrap())
        .unwrap();
    assert_eq!(
        registry.functions("example").unwrap()[0].name,
        "kms.decrypt"
    );
}

#[test]
fn provider_functions_supplement_preserves_an_existing_explicit_empty_table() {
    let mut registry = carina_core::schema::SchemaRegistry::new();
    registry
        .insert_provider_witness("example", &admit(envelope(json!([]))).unwrap())
        .unwrap();
    let declared = admit(envelope(json!([function("kms.decrypt")]))).unwrap();
    registry
        .supplement_provider_witness("example", &declared)
        .unwrap();
    assert!(registry.functions("example").unwrap().is_empty());
}

#[test]
fn provider_functions_schema_round_trip_preserves_names_params_optionality_and_returns() {
    let functions = json!([
        function("kms.decrypt"),
        function("decrypt"),
        function("key_store.decrypt_value")
    ]);
    let mut wire = envelope(functions);
    // Compare the admitted protocol representation: scalar defaults may become explicit.
    let decoded: ProviderSchemaEnvelope = serde_json::from_value(wire.clone()).unwrap();
    wire = serde_json::to_value(decoded).unwrap();
    assert!(
        wire["functions"].is_array(),
        "function declarations were discarded"
    );
    let witness = admit(wire.clone()).unwrap();
    let encoded = serde_json::to_value(provider_schema_to_protocol(&witness).unwrap()).unwrap();
    // Function-table order is immaterial; positional parameter order is not.
    assert_eq!(functions_by_name(&encoded), functions_by_name(&wire));
    let second = admit(encoded.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(provider_schema_to_protocol(&second).unwrap()).unwrap(),
        encoded
    );
}

macro_rules! invalid_name {
    ($name:ident, $spelling:literal) => {
        #[test]
        fn $name() {
            assert!(admit(envelope(json!([function($spelling)]))).is_err());
        }
    };
}

invalid_name!(provider_functions_schema_rejects_empty_name, "");
invalid_name!(provider_functions_schema_rejects_uppercase, "kms.Decrypt");
invalid_name!(
    provider_functions_schema_rejects_hyphen,
    "kms.decrypt-value"
);
invalid_name!(provider_functions_schema_rejects_leading_digit, "1decrypt");
invalid_name!(
    provider_functions_schema_rejects_three_words,
    "a.kms.decrypt"
);
invalid_name!(
    provider_functions_schema_rejects_empty_segment,
    "kms..decrypt"
);
invalid_name!(provider_functions_schema_rejects_missing_group, ".decrypt");
invalid_name!(provider_functions_schema_rejects_missing_member, "kms.");

#[test]
fn provider_functions_schema_rejects_duplicate_functions() {
    assert!(
        admit(envelope(json!([
            function("kms.decrypt"),
            function("kms.decrypt")
        ])))
        .is_err()
    );
}

#[test]
fn provider_functions_schema_rejects_duplicate_params() {
    let mut declaration = function("kms.decrypt");
    declaration["params"][1]["name"] = json!("ciphertext");
    assert!(admit(envelope(json!([declaration]))).is_err());
}

#[test]
fn provider_functions_schema_rejects_required_param_after_optional() {
    let mut declaration = function("kms.decrypt");
    declaration["params"][0]["optional"] = json!(true);
    declaration["params"][1]["optional"] = json!(false);
    assert!(admit(envelope(json!([declaration]))).is_err());
}

#[test]
fn provider_functions_schema_rejects_non_secret_return_kind() {
    for kind in ["public", "value", "Secret", ""] {
        let mut declaration = function("kms.decrypt");
        declaration["returns"]["kind"] = json!(kind);
        assert!(
            admit(envelope(json!([declaration]))).is_err(),
            "kind={kind:?}"
        );
    }
}

#[test]
fn provider_functions_schema_rejects_resource_type_collision() {
    let resource = ResourceSchema::new("test.resource").validate().unwrap();
    let mut wire = envelope(json!([function("test.resource")]));
    wire["resources"] = json!([resource_schema_to_protocol(&resource).unwrap()]);
    assert!(admit(wire).is_err());
}
