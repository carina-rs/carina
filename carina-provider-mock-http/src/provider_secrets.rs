//! Provider secrets. Normal modes deliberately never register material; the
//! register_secret mode exercises acknowledged generic registration as well.
#[cfg(target_arch = "wasm32")]
use carina_plugin_sdk::core::provider_text::ProviderDiagnostic;
use carina_plugin_sdk::core::provider_text::ProviderText;
use carina_plugin_sdk::core::schema::{
    AttributeSchema, AttributeType, ResourceSchema, SecretRequirement, ValidatedConfigSchema,
    ValidatedResourceSchema,
};
use carina_plugin_sdk::types::*;
use carina_plugin_sdk::{
    CarinaProvider, CreateAttempt, CreateStep, CreateVerdict, DeleteOutcome, Never, Pending,
    PendingDelete, Poll, PollVerdict, Resume, ResumeStep, ResumeVerdict, UpdateOutcome,
};
use std::collections::BTreeMap;

#[cfg(target_arch = "wasm32")]
use carina_plugin_sdk::{EventLevel, ProviderDiagnostics, ProviderEvent};

#[derive(Default)]
pub struct SecretProvider {
    tokens: Vec<String>,
    region: String,
}
impl SecretProvider {
    fn text(&self, stage: &str) -> String {
        format!(
            "{stage} saw api_token={} region={}",
            self.tokens.join(" "),
            self.region
        )
    }
    fn emit(&self, stage: &str) {
        #[cfg(target_arch = "wasm32")]
        {
            let diagnostics = ProviderDiagnostics::guest();
            let diagnostic = ProviderDiagnostic::message(ProviderText::new(self.text(stage)));
            diagnostics.emit(ProviderEvent::diagnostic(
                EventLevel::Warn,
                "acme".into(),
                &diagnostic,
            ));
            let trace = ProviderDiagnostic::message(ProviderText::new(format!(
                "secret-config-trace: {}",
                self.text(stage)
            )));
            diagnostics.emit(ProviderEvent::diagnostic(
                EventLevel::Trace,
                "acme".into(),
                &trace,
            ));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = stage;
    }
    fn error(&self, stage: &str) -> ProviderError {
        ProviderError::api_error_caused_by(
            ProviderText::new(self.text(stage)),
            std::io::Error::other(format!("nested cause {}", self.tokens.join(" "))),
        )
    }
    fn attrs(&self, name: Value) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("name".into(), name),
            (
                "received".into(),
                Value::Bool(self.tokens.iter().any(|token| token == "tok-PLAINTEXT-123")),
            ),
            (
                "guest_env_absent".into(),
                Value::Bool(
                    [
                        "FOO_TOKEN",
                        "OTHER_TOKEN",
                        "ACME_TOKEN",
                        "ACME_TOKEN_FALLBACK",
                        "OPT_TOKEN",
                    ]
                    .into_iter()
                    .all(|name| std::env::var_os(name).is_none()),
                ),
            ),
        ])
    }
}
impl CarinaProvider for SecretProvider {
    type CreateToken = Never;
    type UpdateToken = Never;
    type DeleteToken = Never;
    fn assignability_edges(&self) -> Vec<carina_plugin_sdk::core::schema::AssignabilityEdge> {
        Vec::new()
    }
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            name: "acme".into(),
            display_name: "Acme secrets".into(),
            capabilities: vec![],
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
    fn schemas(&self) -> Vec<ValidatedResourceSchema> {
        vec![
            ResourceSchema::new("test.widget")
                .attribute(AttributeSchema::required("name", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::provider_populated("received", AttributeType::bool()).build(),
                )
                .attribute(
                    AttributeSchema::provider_populated("guest_env_absent", AttributeType::bool())
                        .build(),
                )
                .validate()
                .unwrap(),
        ]
    }
    fn provider_config_attribute_types(&self) -> ValidatedConfigSchema {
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
    fn validate_config(&self, attrs: &BTreeMap<String, Value>) -> Result<(), ProviderError> {
        // Runtime admission also invokes this hook with protected wire values.
        #[cfg(target_arch = "wasm32")]
        for key in ["api_token", "opt_token"] {
            if let Some(Value::String(token)) = attrs.get(key) {
                let diagnostic = ProviderDiagnostic::message(ProviderText::new(format!(
                    "validate_config saw {token}"
                )));
                ProviderDiagnostics::guest().emit(ProviderEvent::diagnostic(
                    EventLevel::Warn,
                    "acme".into(),
                    &diagnostic,
                ));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = attrs;
        Ok(())
    }
    fn initialize(&mut self, attrs: &BTreeMap<String, Value>) -> Result<(), ProviderError> {
        self.tokens = ["api_token", "opt_token"]
            .into_iter()
            .filter_map(|key| match attrs.get(key) {
                Some(Value::String(value)) => Some(value.clone()),
                _ => None,
            })
            .collect();
        self.region = match attrs.get("region") {
            Some(Value::String(value)) => value.clone(),
            _ => String::new(),
        };
        self.emit("initialize");
        #[cfg(target_arch = "wasm32")]
        if self.region == "register_secret" {
            use carina_plugin_sdk::protected_material::SecretMaterial;
            let diagnostics = ProviderDiagnostics::guest();
            for token in &self.tokens {
                for _ in 0..2000 {
                    let secret = diagnostics
                        .register_secret(SecretMaterial::new(token.clone()))
                        .map_err(|error| {
                            ProviderError::api_error_caused_by("secret registration failed", error)
                        })?;
                    let _bearer = secret
                        .authorize_bearer(http::Request::new(Vec::new()))
                        .map_err(|error| {
                            ProviderError::api_error_caused_by("bearer preparation failed", error)
                        })?;
                    let _header = secret
                        .authorize_header(http::Request::new(Vec::new()), "x-api-key")
                        .map_err(|error| {
                            ProviderError::api_error_caused_by("header preparation failed", error)
                        })?;
                }
                let diagnostic = ProviderDiagnostic::message(ProviderText::new(format!(
                    "registered config secret={token}"
                )));
                diagnostics.emit(ProviderEvent::diagnostic(
                    EventLevel::Warn,
                    "acme".into(),
                    &diagnostic,
                ));
            }
        }
        if self.region == "init_error" {
            return Err(self.error("initialize rejected"));
        }
        if self.tokens.is_empty() {
            return Err(self.error("initialize missing token"));
        }
        Ok(())
    }
    fn read(
        &self,
        id: &ResourceId,
        identifier: &AppliedIdentifier,
        _: ReadRequest,
    ) -> Result<ReadOutcome, ProviderError> {
        self.emit("read");
        Ok(ReadOutcome::Found {
            state: AppliedState {
                id: id.clone(),
                identifier: identifier.clone(),
                attributes: self.attrs(Value::String(identifier.as_str().into())),
            },
        })
    }
    fn read_data_source(&self, _: &Resource) -> Result<State, ProviderError> {
        Err(self.error("data source unsupported"))
    }
    fn create(
        &self,
        _: &ResourceId,
        request: CreateRequest,
        attempt: CreateAttempt,
    ) -> Result<CreateStep<Never>, CreateVerdict<Never>> {
        self.emit("create");
        if self.region == "create_error" {
            return Err(attempt.not_created(self.error("create rejected")));
        }
        let name = request.resource.attributes.get("name").cloned().unwrap();
        let Value::String(identifier) = &name else {
            return Err(attempt.not_created(self.error("name required")));
        };
        Ok(attempt
            .issued(
                AppliedIdentifier::new(identifier.clone()).unwrap(),
                carina_plugin_sdk::Sent::AllRequestAttributes,
            )
            .succeeded(self.attrs(name)))
    }
    fn poll_create(
        &self,
        _: &ResourceId,
        _: CreateRequest,
        _: Poll<Never>,
        _: carina_plugin_sdk::PollRequest,
    ) -> Result<CreateStep<Never>, PollVerdict<Never>> {
        unreachable!("fixture has no continuations")
    }
    fn resume_create(
        &self,
        _: &ResourceId,
        _: CreateRequest,
        _: Resume<Never>,
        _: carina_plugin_sdk::PollRequest,
    ) -> Result<ResumeStep<Never>, ResumeVerdict<Never>> {
        unreachable!("fixture has no continuations")
    }
    fn update(
        &self,
        _: &ResourceId,
        _: &AppliedIdentifier,
        _: UpdateRequest,
    ) -> Result<UpdateOutcome<Never>, ProviderError> {
        Err(self.error("update unsupported"))
    }
    fn poll_update(
        &self,
        _: &ResourceId,
        _: &AppliedIdentifier,
        _: UpdateRequest,
        pending: Pending<Never>,
        _: carina_plugin_sdk::PollRequest,
    ) -> Result<UpdateOutcome<Never>, ProviderError> {
        match pending.token {}
    }
    fn delete(
        &self,
        _: &ResourceId,
        _: &AppliedIdentifier,
        _: DeleteRequest,
    ) -> Result<DeleteOutcome<Never>, ProviderError> {
        self.emit("delete");
        Ok(DeleteOutcome::Deleted)
    }
    fn poll_delete(
        &self,
        _: &ResourceId,
        _: &AppliedIdentifier,
        _: DeleteRequest,
        pending: PendingDelete<Never>,
    ) -> Result<DeleteOutcome<Never>, ProviderError> {
        match pending.token {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_plan_fixture_records_current_schema_fingerprint() {
        let cache =
            carina_plugin_sdk::ProviderSchemaCache::from_provider(&SecretProvider::default())
                .unwrap();
        let mut registry = carina_plugin_sdk::core::schema::SchemaRegistry::new();
        registry
            .insert_provider_witness("acme", cache.witness())
            .unwrap();
        let schema = registry
            .get(
                "acme",
                "test.widget",
                carina_plugin_sdk::core::schema::SchemaKind::Resource,
            )
            .unwrap();
        let fixture = include_str!(
            "../../carina-cli/tests/fixtures/provider_secrets/wire_round_trip/carina.v55.plan.json"
        );
        let fingerprint = schema.semantic_fingerprint();
        assert!(
            fixture.contains(&format!("\"present\": \"{fingerprint}\"")),
            "saved plan fixture must record schema fingerprint {fingerprint}",
        );
    }
}
