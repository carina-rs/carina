//! Provider configuration keeps public expressions and protected sources disjoint.
use crate::resource::{
    AbsoluteBindingAddress, BindingAddress, NoPlaceholder, ProviderEnvSecret, PublicValue,
    SecretInPublicPosition, SecretPayload, SnapshotLeaf, Value, ValueKind,
};
use crate::validation::provider_secrets::AuthoredProviderSecret;

/// Provider sources and saved markers are separate from resolved protected values.
///
/// cannot_store_public_value_in_secret_config_slot:
/// ```compile_fail,E0308
/// use carina_core::parser::ProviderConfigValue;
/// use carina_core::resource::{PublicValue, Value, ConcreteValue};
/// let public: PublicValue = PublicValue::admit(Value::Concrete(ConcreteValue::Bool(true))).unwrap();
/// let _: ProviderConfigValue = ProviderConfigValue::secret(public);
/// ```
///
/// cannot_extract_provider_secret_as_public:
/// ```compile_fail,E0308
/// use carina_core::parser::ProviderConfigValue;
/// use carina_core::resource::{PublicValue, SecretPayload};
/// let config: ProviderConfigValue = ProviderConfigValue::secret(SecretPayload::from_provider_env("TOKEN".into(), "private".into()));
/// let _: &PublicValue = config.secret_payload().unwrap();
/// ```
///
/// Protected construction is available without environment-read authority:
/// ```
/// use carina_core::parser::ProviderConfigValue;
/// use carina_core::resource::{PublicValue, SecretPayload};
/// let config: ProviderConfigValue = ProviderConfigValue::secret(SecretPayload::from_provider_env("TOKEN".into(), "private".into()));
/// let ProviderConfigValue::Resolved(config) = config else { unreachable!() };
/// assert!(PublicValue::admit(config.as_value().clone()).is_err());
/// ```
/// An unresolved recipe has no value projection:
/// ```compile_fail,E0599
/// use carina_core::{parser::ProviderConfigValue, resource::Value};
/// fn unresolved_recipe_cannot_expose_value(config: &ProviderConfigValue) -> &Value {
///     config.as_value()
/// }
/// ```
///
/// A saved marker is not a resolved Value:
/// ```compile_fail,E0308
/// use carina_core::{parser::ProviderConfigValue, resource::{SnapshotLeaf, Value}};
/// fn saved_marker_cannot_deref_to_value(config: &ProviderConfigValue<SnapshotLeaf>) -> &Value<SnapshotLeaf> {
///     config
/// }
/// ```
///
/// Only a provider-env mint can populate a secret config slot:
/// ```compile_fail,E0308
/// use carina_core::{parser::ProviderConfigValue, resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress}};
/// fn resource_secret_cannot_populate_provider_config(payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) -> ProviderConfigValue {
///     ProviderConfigValue::secret(payload)
/// }
/// ```

#[derive(Debug, Clone)]
pub enum ProviderConfigValue<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    Resolved(ResolvedProviderConfigValue<P, B>),
    Authored(AuthoredProviderSecret),
    Saved(SecretEnvMarker),
    /// Syntax retained before the source directory has established ownership.
    Unjudged,
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for ProviderConfigValue<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Resolved(left_0), Self::Resolved(right_0)) => {
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            (Self::Authored(left_0), Self::Authored(right_0)) => left_0 == right_0,
            (Self::Saved(left_0), Self::Saved(right_0)) => left_0 == right_0,
            (Self::Unjudged, Self::Unjudged) => true,
            (Self::Resolved(_left_0), Self::Authored(_right_0)) => false,
            (Self::Resolved(_left_0), Self::Saved(_right_0)) => false,
            (Self::Resolved(_left_0), Self::Unjudged) => false,
            (Self::Authored(_left_0), Self::Resolved(_right_0)) => false,
            (Self::Authored(_left_0), Self::Saved(_right_0)) => false,
            (Self::Authored(_left_0), Self::Unjudged) => false,
            (Self::Saved(_left_0), Self::Resolved(_right_0)) => false,
            (Self::Saved(_left_0), Self::Authored(_right_0)) => false,
            (Self::Saved(_left_0), Self::Unjudged) => false,
            (Self::Unjudged, Self::Resolved(_right_0)) => false,
            (Self::Unjudged, Self::Authored(_right_0)) => false,
            (Self::Unjudged, Self::Saved(_right_0)) => false,
        }
    }
}

impl<P: ValueKind + Eq, B: BindingAddress> crate::resource::SameContent
    for ProviderConfigValue<P, B>
{
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Resolved(left_0), Self::Resolved(right_0)) => {
                crate::resource::SameContent::same_content(left_0, right_0)
            }
            (Self::Authored(left_0), Self::Authored(right_0)) => left_0 == right_0,
            (Self::Saved(left_0), Self::Saved(right_0)) => left_0 == right_0,
            (Self::Unjudged, Self::Unjudged) => true,
            (Self::Resolved(_left_0), Self::Authored(_right_0)) => false,
            (Self::Resolved(_left_0), Self::Saved(_right_0)) => false,
            (Self::Resolved(_left_0), Self::Unjudged) => false,
            (Self::Authored(_left_0), Self::Resolved(_right_0)) => false,
            (Self::Authored(_left_0), Self::Saved(_right_0)) => false,
            (Self::Authored(_left_0), Self::Unjudged) => false,
            (Self::Saved(_left_0), Self::Resolved(_right_0)) => false,
            (Self::Saved(_left_0), Self::Authored(_right_0)) => false,
            (Self::Saved(_left_0), Self::Unjudged) => false,
            (Self::Unjudged, Self::Resolved(_right_0)) => false,
            (Self::Unjudged, Self::Authored(_right_0)) => false,
            (Self::Unjudged, Self::Saved(_right_0)) => false,
        }
    }
}

/// A recipe or saved marker has not produced an executable configuration value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("provider configuration source has not been resolved")]
pub struct UnresolvedProviderConfigValue;

/// Only this state can expose a configuration value to an execution consumer.
#[derive(Debug, Clone)]
pub struct ResolvedProviderConfigValue<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    content: ResolvedContent<P, B>,
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq
    for ResolvedProviderConfigValue<P, B>
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self { content: left } = self;
        let Self { content: right } = other;
        match (left, right) {
            (ResolvedContent::Public(left), ResolvedContent::Public(right)) => {
                crate::resource::DifferEq::differ_eq(left, right)
            }
            (ResolvedContent::Secret(left), ResolvedContent::Secret(right)) => {
                crate::resource::DifferEq::differ_eq(left, right)
            }
            (ResolvedContent::Public(_left), ResolvedContent::Secret(_right)) => false,
            (ResolvedContent::Secret(_left), ResolvedContent::Public(_right)) => false,
        }
    }
}

impl<P: ValueKind + Eq, B: BindingAddress> crate::resource::SameContent
    for ResolvedProviderConfigValue<P, B>
{
    fn same_content(&self, other: &Self) -> bool {
        let Self { content: a } = self;
        let Self { content: b } = other;
        match (a, b) {
            (ResolvedContent::Public(a), ResolvedContent::Public(b)) => a.same_content(b),
            (ResolvedContent::Secret(a), ResolvedContent::Secret(b)) => a.same_content(b),
            (ResolvedContent::Public(_a), ResolvedContent::Secret(_b)) => false,
            (ResolvedContent::Secret(_a), ResolvedContent::Public(_b)) => false,
        }
    }
}

#[derive(Debug, Clone)]
enum ResolvedContent<P: ValueKind, B: BindingAddress> {
    Public(PublicValue<P, B>),
    Secret(ProviderEnvSecret<P, B>),
}

/// Saved metadata is data for verification, never a value or environment-read authority.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SecretEnvMarker {
    variable: String,
    hash: crate::resource::RedactedSecretHash,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretEnvWire {
    #[serde(rename = "SecretEnv")]
    marker: SecretEnvMarker,
}
impl SecretEnvMarker {
    pub fn variable(&self) -> &str {
        &self.variable
    }
}
impl<P: ValueKind, B: BindingAddress> ResolvedProviderConfigValue<P, B> {
    pub fn public(value: PublicValue<P, B>) -> Self {
        Self {
            content: ResolvedContent::Public(value),
        }
    }
    pub fn secret(value: ProviderEnvSecret<P, B>) -> Self {
        Self {
            content: ResolvedContent::Secret(value),
        }
    }
    pub fn as_value(&self) -> &Value<P, B> {
        match &self.content {
            ResolvedContent::Public(value) => value.as_value(),
            ResolvedContent::Secret(value) => value.as_value(),
        }
    }
    pub fn as_public(&self) -> Option<&PublicValue<P, B>> {
        match &self.content {
            ResolvedContent::Public(value) => Some(value),
            ResolvedContent::Secret(_) => None,
        }
    }
    pub fn secret_payload(&self) -> Option<&SecretPayload<P, B>> {
        self.env_secret().map(ProviderEnvSecret::payload)
    }
    fn env_secret(&self) -> Option<&ProviderEnvSecret<P, B>> {
        match &self.content {
            ResolvedContent::Public(_) => None,
            ResolvedContent::Secret(value) => Some(value),
        }
    }
    pub(crate) fn into_scoped_value(self) -> Value<P, B> {
        match self.content {
            ResolvedContent::Public(value) => value.into_value(),
            ResolvedContent::Secret(value) => value.into_scoped_value(),
        }
    }
    pub(crate) fn try_map_stage<Q: ValueKind, E: From<SecretInPublicPosition>>(
        &self,
        map: &mut impl FnMut(&Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<ResolvedProviderConfigValue<Q, B>, E> {
        Ok(match &self.content {
            ResolvedContent::Public(value) => {
                ResolvedProviderConfigValue::public(PublicValue::admit(map(value)?)?)
            }
            ResolvedContent::Secret(value) => {
                ResolvedProviderConfigValue::secret(value.try_map_stage(map)?)
            }
        })
    }
    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> ResolvedProviderConfigValue<P, C> {
        match self.content {
            ResolvedContent::Public(value) => {
                ResolvedProviderConfigValue::public(value.map_bindings(map))
            }
            ResolvedContent::Secret(value) => {
                ResolvedProviderConfigValue::secret(value.map_bindings(map))
            }
        }
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn from_scoped_value(value: Value<P, B>) -> Result<Self, SecretInPublicPosition> {
        match value {
            Value::Deferred(crate::resource::DeferredValue::Secret(payload)) => {
                ProviderEnvSecret::from_payload(payload).map(Self::secret)
            }
            value => PublicValue::admit(value).map(Self::public),
        }
    }
}
impl<P: ValueKind, B: BindingAddress> std::ops::Deref for ResolvedProviderConfigValue<P, B> {
    type Target = Value<P, B>;
    fn deref(&self) -> &Self::Target {
        self.as_value()
    }
}

impl<P: ValueKind, B: BindingAddress> ProviderConfigValue<P, B> {
    pub fn public(value: PublicValue<P, B>) -> Self {
        Self::Resolved(ResolvedProviderConfigValue::public(value))
    }
    pub fn secret(value: ProviderEnvSecret<P, B>) -> Self {
        Self::Resolved(ResolvedProviderConfigValue::secret(value))
    }
    pub(crate) fn authored(recipe: AuthoredProviderSecret) -> Self {
        Self::Authored(recipe)
    }
    fn saved(marker: SecretEnvMarker) -> Self {
        Self::Saved(marker)
    }
    pub fn as_public(&self) -> Option<&PublicValue<P, B>> {
        match self {
            Self::Resolved(value) => value.as_public(),
            Self::Authored(_) | Self::Saved(_) | Self::Unjudged => None,
        }
    }
    pub fn secret_payload(&self) -> Option<&SecretPayload<P, B>> {
        match self {
            Self::Resolved(value) => value.secret_payload(),
            Self::Authored(_) | Self::Saved(_) | Self::Unjudged => None,
        }
    }
    pub(crate) fn env_secret(&self) -> Option<&ProviderEnvSecret<P, B>> {
        match self {
            Self::Resolved(value) => value.env_secret(),
            Self::Authored(_) | Self::Saved(_) | Self::Unjudged => None,
        }
    }
    pub fn into_resolved(
        self,
    ) -> Result<ResolvedProviderConfigValue<P, B>, UnresolvedProviderConfigValue> {
        match self {
            Self::Resolved(value) => Ok(value),
            Self::Authored(_) | Self::Saved(_) | Self::Unjudged => {
                Err(UnresolvedProviderConfigValue)
            }
        }
    }
    pub(crate) fn try_map_stage<Q: ValueKind, E: From<SecretInPublicPosition>>(
        &self,
        map: &mut impl FnMut(&Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<ProviderConfigValue<Q, B>, E> {
        Ok(match self {
            Self::Resolved(value) => ProviderConfigValue::Resolved(value.try_map_stage(map)?),
            Self::Authored(recipe) => ProviderConfigValue::Authored(recipe.clone()),
            Self::Saved(marker) => ProviderConfigValue::Saved(marker.clone()),
            Self::Unjudged => ProviderConfigValue::Unjudged,
        })
    }
    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> ProviderConfigValue<P, C> {
        match self {
            Self::Resolved(value) => ProviderConfigValue::Resolved(value.map_bindings(map)),
            Self::Authored(recipe) => ProviderConfigValue::Authored(recipe),
            Self::Saved(marker) => ProviderConfigValue::Saved(marker),
            Self::Unjudged => ProviderConfigValue::Unjudged,
        }
    }
}
impl<P: crate::resource::StateValueLeaf> ProviderConfigValue<P> {
    pub(crate) fn redact(
        &self,
    ) -> Result<ProviderConfigValue<SnapshotLeaf>, crate::value::SerializationError> {
        Ok(match self {
            Self::Resolved(value) => match &value.content {
                ResolvedContent::Public(value) => ProviderConfigValue::public(PublicValue::admit(
                    crate::value::redact_state_snapshot_value(
                        &crate::resource::state_value_snapshot(value),
                    )?,
                )?),
                ResolvedContent::Secret(value) => ProviderConfigValue::saved(SecretEnvMarker {
                    variable: value.selected_variable().into(),
                    hash: value.payload().provider_env_scalar()?.hash(None)?,
                }),
            },
            Self::Authored(_) | Self::Unjudged => {
                return Err(
                    crate::value::SerializationError::SavedPlanFieldSecretNotAllowed {
                        location: "unresolved provider secret".into(),
                    },
                );
            }
            Self::Saved(marker) => ProviderConfigValue::saved(marker.clone()),
        })
    }
    pub(crate) fn rehydrate(
        &self,
        candidate: Option<&Self>,
        provider: &str,
        attribute: &str,
    ) -> Result<ProviderConfigValue<NoPlaceholder>, crate::value::SecretRehydrationSiteError> {
        let location = format!("provider {provider}.{attribute}");
        if let Self::Saved(marker) = self {
            let payload = candidate.and_then(Self::env_secret);
            let verified = payload.is_some_and(|value| {
                value.selected_variable() == marker.variable
                    && value
                        .payload()
                        .provider_env_scalar()
                        .and_then(|payload| payload.verify_hash(&marker.hash))
                        .unwrap_or(false)
            });
            if !verified {
                return Err(crate::value::SecretRehydrationSiteError::new(location,
                    crate::value::SecretRehydrationError::ProviderSecret(
                        crate::validation::provider_secrets::ProviderSecretResolutionError::Changed {
                            provider: provider.into(), attribute: attribute.into(),
                        }
                    )
                ));
            }
            return candidate
                .expect("verified candidate")
                .try_map_stage(&mut |value| {
                    crate::resource::state_value_snapshot(value)
                        .to_value_at(&location)
                        .map_err(Into::into)
                });
        }
        self.try_map_stage(&mut |value| {
            crate::resource::state_value_snapshot(value)
                .to_value_at(&location)
                .map_err(Into::into)
        })
    }
}
impl<B: BindingAddress> ProviderConfigValue<crate::resource::ParserPlaceholder, B> {
    pub(crate) fn into_expanded(
        self,
    ) -> Result<ProviderConfigValue<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        self.try_map_stage(&mut |value| value.clone().into_expanded())
    }
}
impl<P: ValueKind, B: BindingAddress> From<PublicValue<P, B>> for ProviderConfigValue<P, B> {
    fn from(value: PublicValue<P, B>) -> Self {
        Self::public(value)
    }
}
impl<P: ValueKind, B: BindingAddress> From<ResolvedProviderConfigValue<P, B>>
    for ProviderConfigValue<P, B>
{
    fn from(value: ResolvedProviderConfigValue<P, B>) -> Self {
        Self::Resolved(value)
    }
}
impl<P: ValueKind, B: BindingAddress> TryFrom<Value<P, B>> for ProviderConfigValue<P, B> {
    type Error = SecretInPublicPosition;
    fn try_from(value: Value<P, B>) -> Result<Self, Self::Error> {
        PublicValue::admit(value).map(Self::public)
    }
}

impl<P: ValueKind + serde::Serialize, B: BindingAddress + serde::Serialize> serde::Serialize
    for ResolvedProviderConfigValue<P, B>
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.content {
            ResolvedContent::Public(value) => value.serialize(serializer),
            ResolvedContent::Secret(value) => SecretEnvWire {
                marker: SecretEnvMarker {
                    variable: value.selected_variable().into(),
                    hash: value
                        .payload()
                        .provider_env_scalar()
                        .and_then(|payload| payload.hash(None))
                        .map_err(serde::ser::Error::custom)?,
                },
            }
            .serialize(serializer),
        }
    }
}
impl<P: ValueKind + serde::Serialize, B: BindingAddress + serde::Serialize> serde::Serialize
    for ProviderConfigValue<P, B>
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Resolved(value) => value.serialize(serializer),
            Self::Saved(marker) => SecretEnvWire {
                marker: marker.clone(),
            }
            .serialize(serializer),
            Self::Authored(_) | Self::Unjudged => {
                Err(serde::ser::Error::custom("unresolved provider secret"))
            }
        }
    }
}
impl<'de, P: ValueKind + serde::Deserialize<'de>, B: BindingAddress + serde::Deserialize<'de>>
    serde::Deserialize<'de> for ProviderConfigValue<P, B>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(
            bound(
                deserialize = "P: ValueKind + serde::Deserialize<'de>, B: BindingAddress + serde::Deserialize<'de>"
            ),
            untagged
        )]
        enum Wire<P: ValueKind, B: BindingAddress> {
            Secret(SecretEnvWire),
            Public(PublicValue<P, B>),
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Secret(wire) => Self::saved(wire.marker),
            Wire::Public(value) => Self::public(value),
        })
    }
}
impl<P: ValueKind> ProviderConfigValue<P, crate::resource::RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        map: &mut impl FnMut(crate::resource::RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> ProviderConfigValue<P> {
        self.map_bindings(map)
    }
}
impl<P: ValueKind> ProviderConfigValue<P> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        *self = self.clone().map_bindings(&mut |binding| map(&binding));
    }
}

impl<P: ValueKind, B: BindingAddress> From<PublicValue<P, B>>
    for ResolvedProviderConfigValue<P, B>
{
    fn from(value: PublicValue<P, B>) -> Self {
        Self::public(value)
    }
}
