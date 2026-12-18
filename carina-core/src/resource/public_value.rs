//! Admission to expression positions which cannot contain protected values.

use super::{BindingAddress, ConcreteValue, DeferredValue, Value, ValueKind, ValueShape};

/// A value admitted to an ordinary expression boundary.
///
/// ```compile_fail
/// use carina_core::resource::{PublicValue, Value, ConcreteValue};
/// let value: Value = Value::Concrete(ConcreteValue::Bool(true));
/// let public = PublicValue(value);
/// ```
#[derive(Debug, Clone)]
pub struct PublicValue<
    P: ValueShape = super::NoPlaceholder,
    B: BindingAddress = super::AbsoluteBindingAddress,
>(Value<P, B>);

impl<P: ValueKind + Eq, B: BindingAddress> crate::resource::SameContent for PublicValue<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self(left_0) = self;
        let Self(right_0) = other;
        crate::resource::SameContent::same_content(left_0, right_0)
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for PublicValue<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self(left_0) = self;
        let Self(right_0) = other;
        crate::resource::DifferEq::differ_eq(left_0, right_0)
    }
}

/// Contains neither the rejected value nor a rendering of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("secret-reference: a protected value cannot be used in a public expression")]
pub struct SecretInPublicPosition;

impl<P: ValueShape, B: BindingAddress> PublicValue<P, B> {
    pub fn admit(value: Value<P, B>) -> Result<Self, SecretInPublicPosition> {
        inspect(&value)?;
        Ok(Self(value))
    }

    pub fn as_value(&self) -> &Value<P, B> {
        &self.0
    }

    /// One-way embedding into an attribute or a fallible transformation.
    pub fn into_value(self) -> Value<P, B> {
        self.0
    }
}

impl<P: ValueShape, B: BindingAddress> std::ops::Deref for PublicValue<P, B> {
    type Target = Value<P, B>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn inspect<P: ValueShape, B: BindingAddress>(
    value: &Value<P, B>,
) -> Result<(), SecretInPublicPosition> {
    match value {
        Value::Deferred(DeferredValue::Secret(_) | DeferredValue::ProviderFunction(_)) => {
            return Err(SecretInPublicPosition);
        }
        Value::Concrete(ConcreteValue::List(values)) => {
            for value in values {
                inspect(value)?;
            }
        }
        Value::Concrete(ConcreteValue::Map(values)) => {
            for value in values.values() {
                inspect(value)?;
            }
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            inspect(value)?;
            inspect(default)?;
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expr)) => {
            for operand in expr.admission_operands() {
                inspect(operand)?;
            }
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            for part in parts {
                if let super::InterpolationPart::Expr(value) = part {
                    inspect(value)?;
                }
            }
        }
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. } | DeferredValue::Unavailable { args, .. },
        ) => {
            for arg in args {
                inspect_argument(arg)?;
            }
        }
        Value::Deferred(DeferredValue::ResolvedFunctionCall { args, .. }) => {
            for arg in args {
                inspect_argument(arg)?;
            }
            // Definition defaults, locals and bodies are already PublicValue.
            // Re-entering their shared graph would repeat admission on every use.
        }
        Value::Deferred(DeferredValue::Access(access)) => inspect(access.admission_base())?,
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            inspect(&deferred.condition.value)?;
            inspect(&deferred.then_value)?;
            inspect(&deferred.else_value)?;
        }
        Value::Concrete(_)
        | Value::Deferred(
            DeferredValue::ResourceRef { .. }
            | DeferredValue::BindingRef { .. }
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        ) => {}
        Value::Reference(reference) => P::admit_reference(reference)?,
        Value::Conversion(conversion) => P::admit_conversion(conversion)?,
    }
    Ok(())
}

fn inspect_argument<P: ValueShape, B: BindingAddress>(
    argument: &super::FunctionArgument<P, B>,
) -> Result<(), SecretInPublicPosition> {
    match &argument.operand {
        super::StructuralOperand::Value { value, access_base } => {
            inspect(value)?;
            if let Some(base) = access_base {
                inspect(base)?;
            }
        }
        super::StructuralOperand::Handle { access_base, .. }
        | super::StructuralOperand::Parameter { access_base, .. } => inspect(access_base)?,
    }
    Ok(())
}

impl<P: ValueKind, B: BindingAddress> PublicValue<P, B> {
    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> PublicValue<P, C> {
        self.map_bindings_in(&mut super::BindingMapper::new(map))
    }

    pub(crate) fn map_bindings_in<C: BindingAddress>(
        self,
        map: &mut super::BindingMapper<'_, B, C>,
    ) -> PublicValue<P, C> {
        PublicValue::admit(self.0.map_bindings_in(map))
            .expect("binding identity mapping preserves public shape")
    }
}
impl<P: ValueKind + serde::Serialize, B: BindingAddress + serde::Serialize> serde::Serialize
    for PublicValue<P, B>
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}
impl<'de, P: ValueKind + serde::Deserialize<'de>, B: BindingAddress + serde::Deserialize<'de>>
    serde::Deserialize<'de> for PublicValue<P, B>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::admit(Value::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl<B: BindingAddress> PublicValue<super::ParserPlaceholder, B> {
    pub(crate) fn into_expanded(
        self,
    ) -> Result<PublicValue<super::NoPlaceholder, B>, super::LeftoverPlaceholder> {
        self.0.into_expanded().map(|value| {
            PublicValue::admit(value).expect("placeholder removal preserves public shape")
        })
    }
}
impl From<SecretInPublicPosition> for () {
    fn from(_: SecretInPublicPosition) {}
}

impl From<SecretInPublicPosition> for String {
    fn from(error: SecretInPublicPosition) -> Self {
        error.to_string()
    }
}

impl super::InsideSecret for SecretInPublicPosition {
    fn inside_secret(self) -> Self {
        self
    }
}
impl<P: ValueKind> PublicValue<P, super::RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(super::RelativeBindingName) -> super::AbsoluteBindingAddress,
    ) -> PublicValue<P> {
        self.map_bindings(resolve)
    }
    pub fn resolve_module(self, scope: &super::ModuleInstanceScope) -> PublicValue<P> {
        self.map_bindings(&mut |binding| scope.resolve(binding))
    }
}
impl<P: ValueKind> PublicValue<P> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&super::AbsoluteBindingAddress) -> super::AbsoluteBindingAddress,
    ) {
        *self = self.clone().map_bindings(&mut |binding| map(&binding));
    }
}

impl<P: ValueKind, B: BindingAddress> From<PublicValue<P, B>> for Value<P, B> {
    fn from(value: PublicValue<P, B>) -> Self {
        value.into_value()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        AccessMissPolicy, FunctionArgument, InterpolationPart, PathSegment, SecretPayload,
    };
    use super::*;
    use indexmap::IndexMap;

    fn protected() -> Value {
        Value::Deferred(DeferredValue::Secret(SecretPayload::from_observation(
            Value::Concrete(ConcreteValue::Bool(true)),
        )))
    }

    #[test]
    fn public_admission_checks_deferred_and_collection_subtrees() {
        let values = [
            protected(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "field".into(),
                protected(),
            )]))),
            Value::Concrete(ConcreteValue::List(vec![protected()])),
            Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(Value::Concrete(ConcreteValue::Bool(false))),
                default: Box::new(protected()),
            }),
            Value::Deferred(DeferredValue::Interpolation(vec![InterpolationPart::Expr(
                protected(),
            )])),
        ];
        for value in values {
            assert_eq!(
                PublicValue::admit(value).unwrap_err(),
                SecretInPublicPosition
            );
        }
    }

    #[test]
    fn public_deserialization_and_argument_deserialization_check_admission() {
        let wire = serde_json::json!({"Secret": {"Bool": true}});
        let raw: Value = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(
            raw,
            Value::Deferred(DeferredValue::Secret(_) | DeferredValue::ProviderFunction(_))
        ));
        assert!(serde_json::from_value::<PublicValue>(wire.clone()).is_err());
        assert!(serde_json::from_value::<FunctionArgument>(wire).is_err());
    }

    #[test]
    fn historical_hash_placeholders_still_admit_unchanged() {
        let hash = crate::value::redact_secrets_in_value(&protected()).unwrap();
        assert!(crate::value::contains_redacted_secret(&hash));
        crate::assert_differ_eq!(PublicValue::admit(hash.clone()).unwrap().into_value(), hash);
    }

    #[test]
    fn public_binding_projection_selects_the_complete_path_before_admission() {
        let binding = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("protected".into(), protected()),
            ("public".into(), Value::Concrete(ConcreteValue::Bool(false))),
        ])));
        let project = |name: &str| {
            crate::resolver::project_public_binding_read(
                &binding,
                &[PathSegment::Field { name: name.into() }],
                AccessMissPolicy::Error,
            )
        };
        crate::assert_differ_eq!(
            project("public").unwrap().into_value(),
            Value::Concrete(ConcreteValue::Bool(false))
        );
        assert!(matches!(
            project("protected"),
            Err(crate::resolver::ResolutionError::SecretInPublicPosition(_))
        ));
    }
}
