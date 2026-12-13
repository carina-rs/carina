//! Provider configuration keeps public expressions and protected sources disjoint.
use crate::resource::{
    AbsoluteBindingAddress, BindingAddress, DeferredValue, NoPlaceholder, PublicValue,
    SecretInPublicPosition, SecretPayload, SnapshotLeaf, Value, ValueKind,
};
use crate::validation::provider_secrets::AuthoredProviderSecret;

/// A configuration value whose protected branch accepts only a SecretPayload.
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
/// assert!(PublicValue::admit(config.as_value().clone()).is_err());
/// ```
#[derive(Debug, Clone)]
pub struct ProviderConfigValue<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    content: Content<P, B>,
}
#[derive(Debug, Clone)]
enum Content<P: ValueKind, B: BindingAddress> {
    Public(PublicValue<P, B>),
    Secret(Value<P, B>),
    Authored {
        recipe: AuthoredProviderSecret,
        pending: Value<P, B>,
    },
    Saved {
        marker: SecretEnvMarker,
        pending: Value<P, B>,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SecretEnvMarker {
    pub variable: String,
    pub hash: crate::resource::RedactedSecretHash,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretEnvWire {
    #[serde(rename = "SecretEnv")]
    marker: SecretEnvMarker,
}

impl<P: ValueKind, B: BindingAddress> ProviderConfigValue<P, B> {
    pub fn public(value: PublicValue<P, B>) -> Self {
        Self {
            content: Content::Public(value),
        }
    }
    pub fn secret(payload: SecretPayload<P, B>) -> Self {
        Self {
            content: Content::Secret(Value::Deferred(DeferredValue::Secret(payload))),
        }
    }
    pub(crate) fn authored(recipe: AuthoredProviderSecret) -> Self {
        let pending = Value::Deferred(DeferredValue::Secret(SecretPayload::from_provider_env(
            recipe.variable().to_owned(),
            String::new(),
        )));
        Self {
            content: Content::Authored { recipe, pending },
        }
    }
    fn saved(marker: SecretEnvMarker) -> Self {
        let pending = Value::Deferred(DeferredValue::Secret(SecretPayload::from_provider_env(
            marker.variable.clone(),
            String::new(),
        )));
        Self {
            content: Content::Saved { marker, pending },
        }
    }
    /// The protected wrapper is retained; this projection grants no public admission.
    pub fn as_value(&self) -> &Value<P, B> {
        match &self.content {
            Content::Public(value) => value.as_value(),
            Content::Secret(value) => value,
            Content::Authored { pending, .. } | Content::Saved { pending, .. } => pending,
        }
    }
    pub fn as_public(&self) -> Option<&PublicValue<P, B>> {
        match &self.content {
            Content::Public(value) => Some(value),
            _ => None,
        }
    }
    pub fn secret_payload(&self) -> Option<&SecretPayload<P, B>> {
        match &self.content {
            Content::Secret(Value::Deferred(DeferredValue::Secret(payload))) => Some(payload),
            _ => None,
        }
    }
    pub(crate) fn recipe(&self) -> Option<&AuthoredProviderSecret> {
        match &self.content {
            Content::Authored { recipe, .. } => Some(recipe),
            _ => None,
        }
    }
    pub(crate) fn is_saved_secret(&self) -> bool {
        matches!(self.content, Content::Saved { .. })
    }
    pub(crate) fn is_resolved(&self) -> bool {
        matches!(self.content, Content::Public(_) | Content::Secret(_))
    }
    pub(crate) fn into_scoped_value(self) -> Value<P, B> {
        match self.content {
            Content::Public(value) => value.into_value(),
            Content::Secret(value) => value,
            Content::Authored { pending, .. } | Content::Saved { pending, .. } => pending,
        }
    }
    pub(crate) fn try_map_stage<Q: ValueKind, E: From<SecretInPublicPosition>>(
        &self,
        map: &mut impl FnMut(&Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<ProviderConfigValue<Q, B>, E> {
        Ok(match &self.content {
            Content::Public(value) => ProviderConfigValue::public(PublicValue::admit(map(value)?)?),
            Content::Secret(value) => match map(value)? {
                Value::Deferred(DeferredValue::Secret(payload)) => {
                    ProviderConfigValue::secret(payload)
                }
                _ => return Err(SecretInPublicPosition.into()),
            },
            Content::Authored { recipe, .. } => ProviderConfigValue::authored(recipe.clone()),
            Content::Saved { marker, .. } => ProviderConfigValue::saved(marker.clone()),
        })
    }
    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> ProviderConfigValue<P, C> {
        match self.content {
            Content::Public(value) => ProviderConfigValue::public(value.map_bindings(map)),
            Content::Secret(value) => {
                let Value::Deferred(DeferredValue::Secret(payload)) = value.map_bindings(map)
                else {
                    unreachable!("secret mapping preserves protection")
                };
                ProviderConfigValue::secret(payload)
            }
            Content::Authored { recipe, .. } => ProviderConfigValue::authored(recipe),
            Content::Saved { marker, .. } => ProviderConfigValue::saved(marker),
        }
    }
}
impl<P: crate::resource::StateValueLeaf> ProviderConfigValue<P> {
    pub(crate) fn redact(
        &self,
    ) -> Result<ProviderConfigValue<SnapshotLeaf>, crate::value::SerializationError> {
        Ok(match &self.content {
            Content::Public(value) => ProviderConfigValue::public(PublicValue::admit(
                crate::value::redact_state_snapshot_value(&crate::resource::state_value_snapshot(
                    value,
                ))?,
            )?),
            Content::Secret(_) => {
                let payload = self
                    .secret_payload()
                    .expect("protected configuration storage");
                let variable = payload.selected_provider_variable().ok_or_else(|| {
                    crate::value::SerializationError::SavedPlanFieldSecretNotAllowed {
                        location: "provider configuration without environment provenance".into(),
                    }
                })?;
                ProviderConfigValue::saved(SecretEnvMarker {
                    variable: variable.into(),
                    hash: payload.provider_env_scalar()?.hash(None)?,
                })
            }
            Content::Authored { .. } => {
                return Err(
                    crate::value::SerializationError::SavedPlanFieldSecretNotAllowed {
                        location: "unresolved provider secret".into(),
                    },
                );
            }
            Content::Saved { marker, .. } => ProviderConfigValue::saved(marker.clone()),
        })
    }
    pub(crate) fn rehydrate(
        &self,
        candidate: Option<&Self>,
        provider: &str,
        attribute: &str,
    ) -> Result<ProviderConfigValue<NoPlaceholder>, crate::value::SecretRehydrationSiteError> {
        let location = format!("provider {provider}.{attribute}");
        if let Content::Saved { marker, .. } = &self.content {
            let payload = candidate.and_then(Self::secret_payload);
            let verified = payload.is_some_and(|payload| {
                payload.selected_provider_variable() == Some(marker.variable.as_str())
                    && payload
                        .provider_env_scalar()
                        .and_then(|payload| payload.verify_hash(&marker.hash))
                        .unwrap_or(false)
            });
            if !verified {
                return Err(crate::value::SecretRehydrationSiteError::new(location, crate::value::SecretRehydrationError::ProviderSecret(crate::validation::provider_secrets::ProviderSecretResolutionError::Changed { provider: provider.into(), attribute: attribute.into() })));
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
impl<P: ValueKind, B: BindingAddress> std::ops::Deref for ProviderConfigValue<P, B> {
    type Target = Value<P, B>;
    fn deref(&self) -> &Self::Target {
        self.as_value()
    }
}
impl<P: ValueKind, B: BindingAddress> From<PublicValue<P, B>> for ProviderConfigValue<P, B> {
    fn from(value: PublicValue<P, B>) -> Self {
        Self::public(value)
    }
}
impl<P: ValueKind, B: BindingAddress> TryFrom<Value<P, B>> for ProviderConfigValue<P, B> {
    type Error = SecretInPublicPosition;
    fn try_from(value: Value<P, B>) -> Result<Self, Self::Error> {
        PublicValue::admit(value).map(Self::public)
    }
}
impl<P: ValueKind, B: BindingAddress> PartialEq for ProviderConfigValue<P, B> {
    fn eq(&self, other: &Self) -> bool {
        match (&self.content, &other.content) {
            (Content::Public(a), Content::Public(b)) => a == b,
            (Content::Secret(a), Content::Secret(b)) => {
                a == b
                    && self
                        .secret_payload()
                        .and_then(SecretPayload::selected_provider_variable)
                        == other
                            .secret_payload()
                            .and_then(SecretPayload::selected_provider_variable)
            }
            (Content::Authored { recipe: a, .. }, Content::Authored { recipe: b, .. }) => a == b,
            (Content::Saved { marker: a, .. }, Content::Saved { marker: b, .. }) => a == b,
            _ => false,
        }
    }
}
impl<P: ValueKind + serde::Serialize, B: BindingAddress + serde::Serialize> serde::Serialize
    for ProviderConfigValue<P, B>
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.content {
            Content::Public(value) => value.serialize(serializer),
            Content::Saved { marker, .. } => SecretEnvWire {
                marker: marker.clone(),
            }
            .serialize(serializer),
            Content::Secret(_) => {
                let payload = self.secret_payload().expect("protected storage");
                let variable = payload.selected_provider_variable().ok_or_else(|| {
                    serde::ser::Error::custom("provider secret lacks environment provenance")
                })?;
                let hash = payload
                    .provider_env_scalar()
                    .and_then(|payload| payload.hash(None))
                    .map_err(serde::ser::Error::custom)?;
                SecretEnvWire {
                    marker: SecretEnvMarker {
                        variable: variable.into(),
                        hash,
                    },
                }
                .serialize(serializer)
            }
            Content::Authored { .. } => {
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
impl<P: ValueKind, B: BindingAddress> PartialEq<Value<P, B>> for ProviderConfigValue<P, B> {
    fn eq(&self, other: &Value<P, B>) -> bool {
        self.as_value() == other
    }
}
