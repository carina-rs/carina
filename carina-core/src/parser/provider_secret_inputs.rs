//! Protected values pre-read by the resolver; this type grants no environment access.
use crate::{provider::ProviderInstanceKey, resource::ProviderEnvSecret};
use std::collections::BTreeMap;

/// Owned provider-instance/attribute handoff with mandatory selected-name provenance.
///
/// preread_batch_cannot_contain_public_values:
/// ```compile_fail,E0271
/// use carina_core::{parser::PreReadProviderSecrets, provider::ProviderInstanceKey, resource::{PublicValue, Value, ConcreteValue}};
/// let public: PublicValue = PublicValue::admit(Value::Concrete(ConcreteValue::String("plain".into()))).unwrap();
/// let _ = PreReadProviderSecrets::new([((ProviderInstanceKey::new("acme", None), "api_token".into()), public)]);
/// ```
///
/// ```
/// use carina_core::{parser::PreReadProviderSecrets, provider::ProviderInstanceKey, resource::SecretPayload};
/// let _ = PreReadProviderSecrets::new([((ProviderInstanceKey::new("acme", None), "api_token".into()), SecretPayload::from_provider_env("TOKEN".into(), "private".into()))]);
/// let _ = PreReadProviderSecrets::new([]);
/// ```
#[derive(Debug, Clone)]
pub struct PreReadProviderSecrets {
    values: BTreeMap<(ProviderInstanceKey, String), ProviderEnvSecret>,
}
impl PreReadProviderSecrets {
    pub fn new(
        values: impl IntoIterator<Item = ((ProviderInstanceKey, String), ProviderEnvSecret)>,
    ) -> Self {
        Self {
            values: values.into_iter().collect(),
        }
    }
    pub(crate) fn get(
        &self,
        provider: &ProviderInstanceKey,
        attribute: &str,
    ) -> Option<&ProviderEnvSecret> {
        self.values.get(&(provider.clone(), attribute.to_owned()))
    }
}
