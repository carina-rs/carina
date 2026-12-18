//! The required function table crosses the sole typed core/protocol seam.

use carina_core::protocol_convert::{
    protocol_to_provider_schema_witness, provider_schema_to_protocol, resource_schema_to_protocol,
};
use carina_core::schema::{
    AttributeType, FunctionDeclaration, ProviderSchemaValidationError, ResourceSchema,
    ValidatedConfigSchema, ValidatedProviderSchemaWitness,
};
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
        registry.functions("example").unwrap()[0].name(),
        "kms.decrypt"
    );
    registry
        .supplement_provider_witness("example", &admit(envelope(json!([]))).unwrap())
        .unwrap();
    assert_eq!(
        registry.functions("example").unwrap()[0].name(),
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

#[test]
fn round4_function_collection_returns_must_be_string() {
    for (returns, type_name) in [
        (
            json!({"type": "list", "element_type": string_type(), "ordered": true, "elements": "allow_duplicates"}),
            "List<String>",
        ),
        (
            json!({"type": "map", "inner": string_type(), "key": string_type()}),
            "Map<String>",
        ),
        (
            json!({"type": "struct", "name": "Result", "fields": [], "field_groups": [], "input_rules": []}),
            "Struct(Result)",
        ),
    ] {
        let mut declaration = function("kms.decrypt");
        declaration["returns"]["type"] = returns.clone();
        let error = admit(envelope(json!([declaration])))
            .expect_err("non-String function return must fail declaration admission");
        assert_eq!(
            error,
            format!(
                "function kms.decrypt must declare a String secret return type, got {type_name}"
            ),
            "{returns}"
        );
    }
}

fn reject_function_return(
    returns: AttributeType,
    type_name: &str,
) -> ProviderSchemaValidationError {
    let error = ValidatedProviderSchemaWitness::new_with_functions(
        Vec::new(),
        ValidatedConfigSchema::default(),
        Default::default(),
        Vec::new(),
        vec![FunctionDeclaration::new("kms.decrypt", returns)],
    )
    .expect_err("only String-returning functions can be admitted");
    assert_eq!(
        error.to_string(),
        format!("function kms.decrypt must declare a String secret return type, got {type_name}")
    );
    assert_eq!(
        error,
        ProviderSchemaValidationError::FunctionReturnType {
            function: "kms.decrypt".into(),
            declared_type: type_name.into(),
        }
    );
    error
}

#[test]
fn round4_function_returns_reject_int() {
    reject_function_return(AttributeType::int(), "Int");
}

#[test]
fn round4_function_returns_reject_bool() {
    reject_function_return(AttributeType::bool(), "Bool");
}

#[test]
fn round4_function_returns_reject_float() {
    reject_function_return(AttributeType::float(), "Float");
}

#[test]
fn round2_function_parameter_names_must_be_lower_snake_case() {
    for name in [
        "",
        "Ciphertext",
        "cipher-text",
        "cipher.text",
        "1cipher",
        "_cipher",
        "cipher_",
        "cipher__text",
        "ciphér",
    ] {
        let mut declaration = function("kms.decrypt");
        declaration["params"][0]["name"] = json!(name);
        let error = admit(envelope(json!([declaration])))
            .expect_err("invalid parameter name must fail admission");
        assert!(
            error.contains("invalid parameter name") && error.contains("kms.decrypt"),
            "{name:?}: {error}"
        );
    }
}

#[test]
fn round2_function_parameter_names_accept_lower_snake_case_words() {
    for name in ["x", "ciphertext", "cipher_text", "key1_id2"] {
        let mut declaration = function("kms.decrypt");
        declaration["params"][0]["name"] = json!(name);
        admit(envelope(json!([declaration]))).unwrap();
    }
}

#[test]
fn round2_function_builders_and_read_only_parts_preserve_admitted_metadata() {
    use carina_core::schema::{
        AttributeType, FunctionDeclaration, FunctionDeclarationParts, FunctionParameter,
        FunctionParameterParts,
    };
    let declaration = FunctionDeclaration::new("kms.decrypt", AttributeType::string())
        .parameter(FunctionParameter::required(
            "ciphertext",
            AttributeType::string(),
        ))
        .parameter(FunctionParameter::optional(
            "key_id",
            AttributeType::string(),
        ));
    let witness = ValidatedProviderSchemaWitness::new_with_functions(
        vec![],
        ValidatedConfigSchema::default(),
        Default::default(),
        vec![],
        vec![declaration],
    )
    .unwrap();
    let FunctionDeclarationParts {
        name,
        params,
        returns,
    } = witness.functions()[0].parts();
    assert_eq!(name, "kms.decrypt");
    assert_eq!(returns.type_name(), "String");
    let FunctionParameterParts {
        name,
        attr_type,
        optional,
    } = params[0].parts();
    assert_eq!(name, "ciphertext");
    assert_eq!(attr_type.type_name(), "String");
    assert!(!optional);
    assert_eq!(params[1].name(), "key_id");
    assert!(params[1].is_optional());
    let wire = serde_json::to_value(provider_schema_to_protocol(&witness).unwrap()).unwrap();
    assert_eq!(wire["functions"][0]["params"][1]["optional"], true);
    admit(wire).unwrap();
}
