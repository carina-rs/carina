use carina_core::schema::{AttributeType, SecretRequirement, ValidatedConfigSchema};
use carina_plugin_host::AgreedCredentialDeclaration;
use carina_provider_resolver::{
    ProviderLoadIdentity, ProviderTrustClass, VerifiedCredentialDeclaration, VerifiedLoad,
};
use std::borrow::Cow;
use wasm_encoder::{Component, CustomSection};

fn declaration(attribute: &str) -> VerifiedCredentialDeclaration {
    let mut component = Component::new();
    component.section(&CustomSection {
        name: Cow::Borrowed("carina:credentials"),
        data: Cow::Owned(
            serde_json::to_vec(
                &serde_json::json!({"version":1,"attributes":{attribute:{"env":["ACME_TOKEN"]}}}),
            )
            .unwrap(),
        ),
    });
    let load = VerifiedLoad::for_test(
        component.finish(),
        ProviderLoadIdentity::for_test("acme", ProviderTrustClass::Untrusted),
    );
    VerifiedCredentialDeclaration::read(&load).unwrap()
}
fn schema() -> ValidatedConfigSchema {
    ValidatedConfigSchema::builder()
        .attribute("region", AttributeType::string())
        .secret_attribute(
            "api_token",
            AttributeType::string(),
            SecretRequirement::Required,
        )
        .secret_attribute(
            "opt_token",
            AttributeType::string(),
            SecretRequirement::Optional,
        )
        .build()
        .unwrap()
}
#[test]
fn credential_section_unknown_attribute_is_load_error() {
    assert_eq!(
        AgreedCredentialDeclaration::check(declaration("api_tokn"), schema())
            .unwrap_err()
            .to_string(),
        "provider acme declares a default environment variable for api_tokn, which is not in its configuration schema"
    );
}
#[test]
fn credential_section_public_attribute_is_load_error() {
    assert_eq!(
        AgreedCredentialDeclaration::check(declaration("region"), schema())
            .unwrap_err()
            .to_string(),
        "provider acme declares a default environment variable for region, which is not a secret configuration attribute"
    );
}
#[test]
fn secret_without_section_entry_is_valid() {
    let agreed = AgreedCredentialDeclaration::check(declaration("api_token"), schema()).unwrap();
    assert_eq!(agreed.attributes()["api_token"], ["ACME_TOKEN"]);
    assert!(!agreed.attributes().contains_key("opt_token"));
}
