//! The only access boundary for a secret's value.
use super::{BindingAddress, DiagnosticScope, InsideSecret, Value, ValueKind, ValueShape};

mod scalar_read {
    pub trait Sealed {}
    impl Sealed for () {}
    impl Sealed for bool {}
    impl Sealed for usize {}
    impl Sealed for i64 {}
    impl<T: Sealed> Sealed for Option<T> {}
    impl<P: super::ValueKind, B: super::BindingAddress> Sealed for super::SecretPayload<P, B> {}
    impl Sealed for super::super::RedactedSecretHash {}
}
pub(crate) use scalar_read::Sealed as SealedSecretReadResult;

/// Scalar and protected results permitted by [`SecretPayload::visit`] and
/// [`SecretPayload::try_inspect`]. Plaintext requires a named projection.
pub trait SecretReadResult: scalar_read::Sealed {}
impl SecretReadResult for () {}
impl SecretReadResult for bool {}
impl SecretReadResult for usize {}
impl SecretReadResult for i64 {}
impl<T: SecretReadResult> SecretReadResult for Option<T> {}
impl<P: ValueKind, B: BindingAddress> SecretReadResult for SecretPayload<P, B> {}
impl SecretReadResult for super::RedactedSecretHash {}

/// A value walker cannot implicitly read or discard the secret wrapper.
///
/// ```compile_fail
/// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress, Value};
/// fn walk(payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
///     let _: &Value = &payload;
/// }
/// ```
///
/// Unprotected errors cannot cross the transformation boundary.
///
/// ```compile_fail
/// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress, Value};
/// struct UnprotectedError(String);
/// fn walk(payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
///     let _: Result<SecretPayload<NoPlaceholder, AbsoluteBindingAddress>, UnprotectedError> =
///         payload.try_map(|value| Err(UnprotectedError(format!("{value:?}"))));
/// }
/// ```
/// Raw construction and the former blanket conversion are unavailable.
///
/// ```compile_fail
/// use carina_core::resource::{SecretPayload, Value, ConcreteValue, NoPlaceholder, AbsoluteBindingAddress};
/// let raw: Value = Value::Concrete(ConcreteValue::Bool(true));
/// let payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> = Box::new(raw).into();
/// ```
#[derive(Clone)]
pub struct SecretPayload<P: ValueShape, B: BindingAddress> {
    content: SecretContent<P, B>,
    provider_variable: Option<String>,
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for SecretPayload<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            content: a,
            provider_variable: _a_variable,
        } = self;
        let Self {
            content: b,
            provider_variable: _b_variable,
        } = other;
        fn value<P: ValueShape, B: BindingAddress>(content: &SecretContent<P, B>) -> &Value<P, B> {
            match content {
                SecretContent::Sealed(value) => value.as_ref(),
                SecretContent::Pending(PendingSecretPayload {
                    value,
                    position: _position,
                    intrinsic: _intrinsic,
                }) => value.as_ref(),
            }
        }
        value(a).differ_eq(value(b))
    }
}

/// A resolved provider environment secret with mandatory selected-name provenance.
/// Its value is always protected. Construction cannot read the environment.
#[derive(Clone, Debug)]
pub struct ProviderEnvSecret<
    P: ValueKind = super::NoPlaceholder,
    B: BindingAddress = super::AbsoluteBindingAddress,
> {
    selected_variable: String,
    value: Value<P, B>,
}

impl<P: ValueKind + Eq, B: BindingAddress> crate::resource::SameContent
    for ProviderEnvSecret<P, B>
{
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            selected_variable: left_selected_variable,
            value: left_value,
        } = self;
        let Self {
            selected_variable: right_selected_variable,
            value: right_value,
        } = other;
        left_selected_variable == right_selected_variable
            && crate::resource::SameContent::same_content(left_value, right_value)
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for ProviderEnvSecret<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            selected_variable: left_selected_variable,
            value: left_value,
        } = self;
        let Self {
            selected_variable: right_selected_variable,
            value: right_value,
        } = other;
        left_selected_variable == right_selected_variable
            && crate::resource::DifferEq::differ_eq(left_value, right_value)
    }
}

impl<P: ValueKind, B: BindingAddress> ProviderEnvSecret<P, B> {
    fn from_parts(selected_variable: String, mut payload: SecretPayload<P, B>) -> Self {
        payload.provider_variable = Some(selected_variable.clone());
        Self {
            selected_variable,
            value: Value::Deferred(super::DeferredValue::Secret(payload)),
        }
    }
    pub fn selected_variable(&self) -> &str {
        &self.selected_variable
    }
    pub fn as_value(&self) -> &Value<P, B> {
        &self.value
    }
    pub(crate) fn payload(&self) -> &SecretPayload<P, B> {
        match &self.value {
            Value::Deferred(super::DeferredValue::Secret(payload)) => payload,
            _ => unreachable!("provider environment mint retains protection"),
        }
    }
    pub(crate) fn into_scoped_value(self) -> Value<P, B> {
        self.value
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn from_payload(
        payload: SecretPayload<P, B>,
    ) -> Result<Self, super::SecretInPublicPosition> {
        let selected_variable = payload
            .selected_provider_variable()
            .ok_or(super::SecretInPublicPosition)?
            .to_owned();
        Ok(Self::from_parts(selected_variable, payload))
    }
    pub(crate) fn try_map_stage<Q: ValueKind, E: From<super::SecretInPublicPosition>>(
        &self,
        map: &mut impl FnMut(&Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<ProviderEnvSecret<Q, B>, E> {
        match map(&self.value)? {
            Value::Deferred(super::DeferredValue::Secret(payload)) => Ok(
                ProviderEnvSecret::from_parts(self.selected_variable.clone(), payload),
            ),
            _ => Err(super::SecretInPublicPosition.into()),
        }
    }
    pub(crate) fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> ProviderEnvSecret<P, C> {
        match self.value.map_bindings(map) {
            Value::Deferred(super::DeferredValue::Secret(payload)) => {
                ProviderEnvSecret::from_parts(self.selected_variable, payload)
            }
            _ => unreachable!("binding mapping preserves provider environment protection"),
        }
    }
}

#[derive(Clone)]
enum SecretContent<P: ValueShape, B: BindingAddress> {
    Sealed(Box<Value<P, B>>),
    Pending(PendingSecretPayload<P, B>),
}

/// An authored payload whose own type has not yet been resolved. Its position
/// authority survives all structural rewrites until the resolver seals it.
#[derive(Clone)]
struct PendingSecretPayload<P: ValueShape, B: BindingAddress> {
    value: Box<Value<P, B>>,
    position: crate::validation::secret_uses::AllowedSecretPosition,
    intrinsic: PendingIntrinsic,
}

#[derive(Clone, Copy)]
enum PendingIntrinsic {
    Secret,
    Decrypt,
}

/// No payload or value description can escape a failed authored mint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionPayload {
    location: crate::parser::DeclarationLocation,
}

impl crate::validation::secret_uses::AllowedSecretPosition {
    /// Parsing may run while only provider/backend inputs are demanded. Keep
    /// an authored payload pending until its own public type has been admitted
    /// at resource resolution; known scalars can already be sealed.
    pub(crate) fn prepare<P: super::PlaceholderKind, B: BindingAddress>(
        &self,
        value: super::PublicValue<P, B>,
    ) -> Result<SecretPayload<P, B>, CollectionPayload> {
        if matches!(
            value.as_value(),
            Value::Concrete(
                super::ConcreteValue::String(_)
                    | super::ConcreteValue::EnumIdentifier(_)
                    | super::ConcreteValue::CanonicalEnum(_)
                    | super::ConcreteValue::Int(_)
                    | super::ConcreteValue::Float(_)
                    | super::ConcreteValue::Bool(_)
                    | super::ConcreteValue::Duration(_)
            )
        ) {
            return self.seal(value);
        }
        let mut value = value.into_value();
        mark_strings(&mut value);
        Ok(SecretPayload {
            provider_variable: None,
            content: SecretContent::Pending(PendingSecretPayload {
                value: Box::new(value),
                position: self.clone(),
                intrinsic: PendingIntrinsic::Secret,
            }),
        })
    }

    /// The sole runtime Q3 decision. Structural rewrites preserve pending
    /// authority; runtime resolution must come back through this function.
    pub fn seal<P: super::PlaceholderKind, B: BindingAddress>(
        &self,
        value: super::PublicValue<P, B>,
    ) -> Result<SecretPayload<P, B>, CollectionPayload> {
        if matches!(
            value.as_value(),
            Value::Concrete(
                super::ConcreteValue::Map(_)
                    | super::ConcreteValue::List(_)
                    | super::ConcreteValue::StringList(_)
            )
        ) {
            return Err(CollectionPayload {
                location: self.location().clone(),
            });
        }
        let pending = !value
            .knowledge(&super::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .is_ok_and(|classification| {
                matches!(classification, super::knowledge::Classification::Known(_))
            });
        let mut value = value.into_value();
        mark_strings(&mut value);
        Ok(SecretPayload {
            provider_variable: None,
            content: if pending {
                SecretContent::Pending(PendingSecretPayload {
                    value: Box::new(value),
                    position: self.clone(),
                    intrinsic: PendingIntrinsic::Secret,
                })
            } else {
                SecretContent::Sealed(Box::new(value))
            },
        })
    }
}

impl crate::validation::secret_uses::AllowedSecretPosition {
    pub(crate) fn decrypt<P: super::PlaceholderKind, B: BindingAddress>(
        &self,
        args: Vec<super::PublicValue<P, B>>,
        config: &crate::parser::ProviderContext,
    ) -> Result<SecretPayload<P, B>, crate::resolver::ResolutionError> {
        use super::ConcreteValue;
        if !(1..=2).contains(&args.len()) {
            return Err("decrypt() expects 1 or 2 arguments".into());
        }
        if args.iter().any(|arg| {
            arg.knowledge(&super::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .is_ok_and(|known| !known.permits_static_evaluation())
        }) {
            let mut value = Value::Concrete(ConcreteValue::List(
                args.into_iter()
                    .map(super::PublicValue::into_value)
                    .collect(),
            ));
            mark_strings(&mut value);
            return Ok(SecretPayload {
                provider_variable: None,
                content: SecretContent::Pending(PendingSecretPayload {
                    value: Box::new(value),
                    position: self.clone(),
                    intrinsic: PendingIntrinsic::Decrypt,
                }),
            });
        }
        let strings = args
            .iter()
            .map(|arg| match arg.as_value() {
                Value::Concrete(ConcreteValue::String(text)) => Ok(text.expose_plaintext()),
                _ => Err(crate::resolver::ResolutionError::from(
                    "decrypt() arguments must be strings",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let decryptor = config.decryptor.as_ref().ok_or_else(|| {
            crate::resolver::ResolutionError::from(
                "decrypt() requires a configured provider with encryption support",
            )
        })?;
        let plaintext = decryptor(strings[0], strings.get(1).copied())
            .map_err(crate::resolver::ResolutionError::Decrypt)?;
        self.seal(super::PublicValue::admit(Value::Concrete(
            ConcreteValue::String(plaintext.into()),
        ))?)
        .map_err(Into::into)
    }
}

impl<P: ValueShape, B: BindingAddress> SecretPayload<P, B> {
    fn value(&self) -> &Value<P, B> {
        match &self.content {
            SecretContent::Sealed(value) => value,
            SecretContent::Pending(pending) => &pending.value,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> SecretPayload<P, B> {
    /// Seal a provider environment value without admitting a public expression.
    /// The selected name is metadata retained through every value stage.
    pub fn from_provider_env(
        selected_variable: String,
        plaintext: String,
    ) -> ProviderEnvSecret<P, B> {
        let mut text: super::ValueString = plaintext.into();
        text.diagnostic_sensitive = true;
        ProviderEnvSecret::from_parts(
            selected_variable,
            Self {
                provider_variable: None,
                content: SecretContent::Sealed(Box::new(Value::Concrete(
                    super::ConcreteValue::String(text),
                ))),
            },
        )
    }

    pub fn selected_provider_variable(&self) -> Option<&str> {
        self.provider_variable.as_deref()
    }

    /// Provider-env payloads are scalar strings in every parser/saved stage.
    /// Keep this projection protected while reusing the existing hash boundary.
    pub(crate) fn provider_env_scalar(
        &self,
    ) -> Result<
        SecretPayload<super::NoPlaceholder, super::AbsoluteBindingAddress>,
        crate::value::SerializationError,
    > {
        self.try_map(|value| match value {
            Value::Concrete(super::ConcreteValue::String(value)) => {
                Ok(Value::Concrete(super::ConcreteValue::String(value.clone())))
            }
            _ => Err(crate::value::SerializationError::NullProviderSecret),
        })
    }

    /// Persisted/observed protection: state decoding, provider transport,
    /// refresh, and restoration from an existing protection annotation.
    pub fn from_observation(value: Value<P, B>) -> Self {
        Self::raw(value)
    }

    fn raw(value: Value<P, B>) -> Self {
        match value {
            Value::Deferred(super::DeferredValue::Secret(payload)) => payload,
            mut value => {
                mark_strings(&mut value);
                Self {
                    provider_variable: None,
                    content: SecretContent::Sealed(Box::new(value)),
                }
            }
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        matches!(self.content, SecretContent::Pending(_))
    }

    fn value_mut(&mut self) -> &mut Value<P, B> {
        match &mut self.content {
            SecretContent::Sealed(value) => value,
            SecretContent::Pending(pending) => &mut pending.value,
        }
    }

    fn preserve<Q: ValueKind, C: BindingAddress>(
        &self,
        mut value: Value<Q, C>,
    ) -> SecretPayload<Q, C> {
        mark_strings(&mut value);
        SecretPayload {
            provider_variable: self.provider_variable.clone(),
            content: match &self.content {
                SecretContent::Pending(pending) => SecretContent::Pending(PendingSecretPayload {
                    value: Box::new(value),
                    position: pending.position.clone(),
                    intrinsic: pending.intrinsic,
                }),
                SecretContent::Sealed(_) => {
                    let mut mapped = SecretPayload::raw(value);
                    if self.provider_variable.is_some() {
                        mapped.provider_variable = self.provider_variable.clone();
                    }
                    return mapped;
                }
            },
        }
    }
}

impl<P: super::PlaceholderKind, B: BindingAddress> SecretPayload<P, B> {
    pub(crate) fn resolve(
        &self,
        config: &crate::parser::ProviderContext,
        resolve: impl FnOnce(&Value<P, B>) -> Result<Value<P, B>, crate::resolver::ResolutionError>,
    ) -> Result<Self, crate::resolver::ResolutionError> {
        let resolved = resolve(self.value()).map_err(InsideSecret::inside_secret)?;
        match &self.content {
            SecretContent::Pending(pending) => match pending.intrinsic {
                PendingIntrinsic::Secret => pending
                    .position
                    .seal(super::PublicValue::admit(resolved)?)
                    .map_err(Into::into),
                PendingIntrinsic::Decrypt => {
                    let Value::Concrete(super::ConcreteValue::List(args)) = resolved else {
                        unreachable!("decrypt argument tuple")
                    };
                    let args = args
                        .into_iter()
                        .map(super::PublicValue::admit)
                        .collect::<Result<Vec<_>, _>>()?;
                    pending.position.decrypt(args, config)
                }
            },
            SecretContent::Sealed(_) => Ok(self.preserve(resolved)),
        }
    }
}

/// Attach the secret mechanism's diagnostic marking once, without evaluating or
/// changing value shapes.
fn mark_strings<P: ValueKind, B: BindingAddress>(value: &mut Value<P, B>) {
    use super::{ConcreteValue, DeferredValue, InterpolationPart, PathSegment, Subscript};
    fn mark_step(step: &mut PathSegment) {
        if let PathSegment::Subscript {
            index: Subscript::Str { key },
        } = step
        {
            key.diagnostic_sensitive = true;
        }
    }
    match value {
        Value::Concrete(ConcreteValue::String(text)) => text.diagnostic_sensitive = true,
        Value::Concrete(ConcreteValue::StringList(texts)) => {
            for text in texts {
                text.diagnostic_sensitive = true;
            }
        }
        Value::Concrete(ConcreteValue::List(values)) => {
            for value in values {
                mark_strings(value);
            }
        }
        Value::Concrete(ConcreteValue::Map(values)) => {
            for value in values.values_mut() {
                mark_strings(value);
            }
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            for part in parts {
                match part {
                    InterpolationPart::Literal(text) => text.diagnostic_sensitive = true,
                    InterpolationPart::Expr(value) => mark_strings(value),
                }
            }
        }
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. },
        ) => {
            for arg in args {
                *arg = arg
                    .try_map_value(|value| {
                        let mut value = value.clone();
                        mark_strings(&mut value);
                        Ok::<_, super::SecretInPublicPosition>(value)
                    })
                    .expect("diagnostic marking preserves public argument shape");
            }
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            mark_strings(value);
            mark_strings(default);
        }
        Value::Deferred(DeferredValue::Access(access)) => {
            mark_strings(&mut access.base);
            mark_step(&mut access.step);
        }
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            for step in &mut path.segments {
                mark_step(step);
            }
        }
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            **deferred = deferred.map(|value| {
                let mut value = value.clone();
                mark_strings(&mut value);
                value
            });
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            *expression = expression
                .clone()
                .try_map_stage(|mut value| {
                    mark_strings(&mut value);
                    Ok::<_, std::convert::Infallible>(value)
                })
                .unwrap();
        }
        // A nested payload has already crossed this constructor.
        Value::Deferred(
            DeferredValue::Secret(_)
            | DeferredValue::BindingRef { .. }
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        )
        | Value::Concrete(
            ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_),
        ) => {}
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
}

impl<P: ValueKind, B: BindingAddress> SecretPayload<P, B> {
    /// Schema alias normalization mutates the payload without copying recursive
    /// subtrees or removing its protection wrapper.
    pub(crate) fn canonicalize_schema_aliases(
        &mut self,
        canonicalize: impl FnOnce(&mut Value<P, B>),
    ) {
        canonicalize(self.value_mut());
    }
    /// Transform the inner value, protecting errors and collapsing repeated wrappers.
    pub fn try_map<Q: ValueKind, C: BindingAddress, E: InsideSecret>(
        &self,
        map: impl FnOnce(&Value<P, B>) -> Result<Value<Q, C>, E>,
    ) -> Result<SecretPayload<Q, C>, E> {
        map(self.value())
            .map(|value| self.preserve(value))
            .map_err(InsideSecret::inside_secret)
    }

    /// Inspect a value, protecting every error at the boundary.
    ///
    /// Plaintext cannot leave through the success channel, either borrowed or owned.
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.try_inspect(|value| Ok::<_, std::convert::Infallible>(value));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.try_inspect(|value| Ok::<_, std::convert::Infallible>(value.clone()));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.try_inspect(|_| Ok::<_, std::convert::Infallible>("plaintext".to_owned()));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.try_inspect(|_| Ok::<_, std::convert::Infallible>(serde_json::json!("plaintext")));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// struct UnprotectedError(String);
    /// fn walk(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.try_inspect(|value| Err::<(), _>(UnprotectedError(format!("{value:?}"))));
    /// }
    /// ```
    pub fn try_inspect<'a, R: SecretReadResult, E: InsideSecret>(
        &'a self,
        inspect: impl FnOnce(&'a Value<P, B>) -> Result<R, E>,
    ) -> Result<R, E> {
        inspect(self.value()).map_err(InsideSecret::inside_secret)
    }

    /// Project plaintext JSON for a transport boundary, protecting conversion errors.
    /// The returned JSON contains secret material and must go only to that transport.
    pub fn project_plaintext_json_for_transport<E: InsideSecret>(
        &self,
        project: impl FnOnce(&Value<P, B>) -> Result<serde_json::Value, E>,
    ) -> Result<serde_json::Value, E> {
        self.try_project_plaintext(project)
    }

    /// Explicit plaintext boundary for core serialization, evaluation and schema proofs.
    /// Each caller owns the resulting material and its protection or rewrapping.
    pub(crate) fn try_project_plaintext<'a, R, E: InsideSecret>(
        &'a self,
        project: impl FnOnce(&'a Value<P, B>) -> Result<R, E>,
    ) -> Result<R, E> {
        project(self.value()).map_err(InsideSecret::inside_secret)
    }

    /// Read a scalar without exposing an error channel.
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn walk(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     payload.visit(|value| Err::<(), _>(format!("{value:?}")));
    /// }
    /// ```
    pub fn visit<'a, R: SecretReadResult>(&'a self, visit: impl FnOnce(&'a Value<P, B>) -> R) -> R {
        visit(self.value())
    }

    /// Populate a reference inventory with the scope required by each finding.
    pub(crate) fn visit_plaintext_reference_inventory<'a>(
        &'a self,
        visit: impl FnOnce(&'a Value<P, B>, DiagnosticScope),
    ) {
        visit(self.value(), DiagnosticScope::Secret);
    }

    /// Feed plaintext into the internal comparison hasher without exposing a value.
    pub(crate) fn hash_plaintext_into(&self, hasher: &mut impl std::hash::Hasher) {
        self.value().hash_into(hasher);
    }

    /// Explicit escape hatch for transport and persistence.
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.expose_plaintext();
    /// }
    /// ```
    pub(crate) fn expose_plaintext(&self) -> &Value<P, B> {
        self.value()
    }

    /// Inspect runtime shapes in cross-crate test fixtures.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn plaintext_for_test(&self) -> &Value<P, B> {
        self.expose_plaintext()
    }
}

impl<P: super::PlaceholderKind> SecretPayload<P, super::AbsoluteBindingAddress> {
    /// Hash protected material, reusing a matching digest when available.
    pub fn hash(
        &self,
        previous: Option<&super::RedactedSecretHash>,
    ) -> Result<super::RedactedSecretHash, crate::value::SerializationError> {
        #[cfg(feature = "test-utils")]
        let _recording = crate::identity_recording::payload_hash_context();
        self.try_inspect(|value| {
            crate::value::canonical_secret_hash_material(value)
                .map(|material| super::RedactedSecretHash::reuse_or_generate(&material, previous))
        })
    }

    /// Verify protected material without exposing serialization diagnostics.
    pub fn verify_hash(
        &self,
        hash: &super::RedactedSecretHash,
    ) -> Result<bool, crate::value::SerializationError> {
        self.try_inspect(|value| {
            crate::value::canonical_secret_hash_material(value)
                .map(|material| hash.verify(material))
        })
    }
}

impl<P: ValueShape, B: BindingAddress> std::fmt::Debug for SecretPayload<P, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(crate::schema::SECRET_VALUE_MASK)
    }
}

#[cfg(feature = "test-utils")]
impl<P: ValueShape, B: BindingAddress> SecretPayload<P, B> {
    pub(super) fn visit_storage<'a>(&'a self, mut visit: impl FnMut(&'a Value<P, B>)) {
        match &self.content {
            SecretContent::Sealed(value) => visit(value),
            SecretContent::Pending(pending) => visit(&pending.value),
        }
    }

    pub(crate) fn copy_storage<Q: ValueShape>(
        &self,
        map: &mut impl FnMut(&Value<P, B>) -> Value<Q, B>,
    ) -> SecretPayload<Q, B> {
        let content = match &self.content {
            SecretContent::Sealed(value) => SecretContent::Sealed(Box::new(map(value))),
            SecretContent::Pending(pending) => SecretContent::Pending(PendingSecretPayload {
                value: Box::new(map(&pending.value)),
                position: pending.position.clone(),
                intrinsic: pending.intrinsic,
            }),
        };
        SecretPayload {
            content,
            provider_variable: self.provider_variable.clone(),
        }
    }

    pub(crate) fn same_storage(
        &self,
        other: &Self,
        compare: impl FnOnce(&Value<P, B>, &Value<P, B>) -> bool,
    ) -> bool {
        compare(self.value(), other.value())
    }
}

impl std::fmt::Display for CollectionPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        crate::parser::Located::new(
            self.location.clone(),
            format!(
                "secret-position: {}",
                crate::validation::secret_uses::SecretUseCode::SecretPosition.message()
            ),
        )
        .fmt(f)
    }
}
impl std::error::Error for CollectionPayload {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::{AbsoluteBindingAddress, ConcreteValue, DeferredValue, NoPlaceholder};
    #[test]
    fn authored_pending_payloads_seal_only_after_runtime_resolution() {
        let inventory = crate::parser::parse_syntax_inventory(
            "mock.Resource { comment = secret(public_input) }",
            std::path::Path::new("authored.crn"),
        )
        .unwrap();
        let position = &inventory.syntax().secret_uses().allowed_positions()[0];
        let pending = position
            .seal(
                super::super::PublicValue::admit(Value::root_resource_ref(
                    "source",
                    "value",
                    vec![],
                ))
                .unwrap(),
            )
            .unwrap();
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for collection in [
            Value::Concrete(ConcreteValue::List(vec![])),
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::new())),
        ] {
            let error = pending.resolve(&config, |_| Ok(collection)).unwrap_err();
            assert!(matches!(
                error,
                crate::resolver::ResolutionError::CollectionPayload(_)
            ));
            let rendered = error.to_string();
            assert!(rendered.contains("authored.crn:1:"));
            assert!(rendered.contains("secret-position"));
        }
    }

    #[test]
    fn secret_origin_4275_inspection_returns_only_scalars_or_protected_values() {
        let payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> =
            crate::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("private-transport".into()),
            ));
        let protected: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> = payload
            .try_inspect(|value| {
                Ok::<_, std::convert::Infallible>(crate::resource::SecretPayload::from_observation(
                    value.clone(),
                ))
            })
            .unwrap();
        crate::assert_differ_eq!(protected, payload);
        assert_eq!(format!("{protected:?}"), "(secret)");
        assert!(
            payload
                .try_inspect(|value| Ok::<_, String>(matches!(
                    (value)
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification()),
                    Ok(crate::resource::knowledge::Classification::Known(_))
                )))
                .unwrap()
        );
        assert_eq!(
            payload
                .try_inspect(|_| Ok::<_, String>(Some(2_usize)))
                .unwrap(),
            Some(2)
        );
        assert_eq!(
            payload
                .project_plaintext_json_for_transport(crate::value::value_to_json)
                .unwrap(),
            serde_json::json!("private-transport")
        );
        let error = payload
            .project_plaintext_json_for_transport(|_| {
                Err::<serde_json::Value, _>("private-error".to_string())
            })
            .unwrap_err();
        assert_eq!(error, super::super::INSIDE_SECRET_MESSAGE);
    }
    #[test]
    fn review3_payload_marking_preserves_equality_hash_material_and_wire() {
        use std::hash::{Hash, Hasher};
        let plain: Value = Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
            (
                "text".into(),
                Value::Concrete(ConcreteValue::String("private-runtime".into())),
            ),
            (
                "list".into(),
                Value::Concrete(ConcreteValue::StringList(vec!["second".into()])),
            ),
        ])));
        let payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> =
            crate::resource::SecretPayload::from_observation(plain.clone());
        let marked = payload.expose_plaintext();
        crate::assert_differ_eq!(marked, &plain);
        let Value::Concrete(ConcreteValue::Map(marked_map)) = marked else {
            panic!("map")
        };
        let Value::Concrete(ConcreteValue::Map(plain_map)) = &plain else {
            panic!("map")
        };
        let hash_string = |value: &Value| {
            let Value::Concrete(ConcreteValue::String(text)) = value else {
                panic!("string")
            };
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(
            hash_string(&marked_map["text"]),
            hash_string(&plain_map["text"])
        );
        let material = crate::value::canonical_secret_hash_material(&plain).unwrap();
        assert_eq!(material, br#"{"list":["second"],"text":"private-runtime"}"#);
        assert_eq!(
            crate::value::canonical_secret_hash_material(marked).unwrap(),
            material
        );
        let digest = payload.hash(None).unwrap();
        assert!(digest.verify(&material));
        assert_eq!(payload.hash(Some(&digest)).unwrap(), digest);
        assert_eq!(
            crate::value::value_to_json(marked).unwrap(),
            crate::value::value_to_json(&plain).unwrap()
        );
        assert_eq!(
            crate::protocol_convert::try_core_to_protocol_value(
                &(marked)
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .unwrap()
                    .into_known()
                    .unwrap()
            )
            .unwrap(),
            crate::protocol_convert::try_core_to_protocol_value(
                &plain
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .unwrap()
                    .into_known()
                    .unwrap()
            )
            .unwrap()
        );
    }

    #[test]
    fn review3_payload_marks_all_string_leaves_at_construction() {
        use crate::resource::InterpolationPart;
        let value: Value = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("private-leaf".into())),
            Value::Concrete(ConcreteValue::StringList(vec!["private-list".into()])),
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                "key".into(),
                Value::Deferred(DeferredValue::Interpolation(vec![
                    InterpolationPart::Literal("private-literal".into()),
                    InterpolationPart::Expr(Value::Concrete(ConcreteValue::String(
                        "private-expr".into(),
                    ))),
                ])),
            )]))),
        ]));
        let payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> =
            crate::resource::SecretPayload::from_observation(value.clone());
        let exposed = payload.expose_plaintext();
        crate::assert_differ_eq!(exposed, &value);
        assert!(!format!("{exposed:?}").contains("private-"));
        assert!(exposed.contains_diagnostic_sensitive_string());
    }

    #[test]
    fn review2_f2_payload_collapses_constructor_and_mapping_secrets_with_main_hash_bytes() {
        let value: Value = Value::Concrete(ConcreteValue::String("t".into()));
        let payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> =
            crate::resource::SecretPayload::from_observation(value.clone());
        let wrapped = Value::Deferred(DeferredValue::Secret(payload.clone()));
        let constructed: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> =
            crate::resource::SecretPayload::from_observation(wrapped.clone());
        crate::assert_differ_eq!(constructed.expose_plaintext(), &value);
        let mapped = payload
            .try_map(|_| Ok::<_, std::convert::Infallible>(wrapped))
            .unwrap();
        crate::assert_differ_eq!(mapped.expose_plaintext(), &value);
        // origin/main hashes the canonical JSON string, without wrapper tags.
        let hash = payload.hash(None).unwrap();
        assert!(hash.verify(br#""t""#));
        assert!(constructed.verify_hash(&hash).unwrap());
        assert_eq!(mapped.hash(Some(&hash)).unwrap(), hash);
    }

    #[test]
    fn secret_origin_4275_payload_protects_errors_and_normalizes_depth() {
        let value: Value = Value::Concrete(ConcreteValue::String("private-payload".into()));
        let inner = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(value),
        ));
        let payload: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> =
            crate::resource::SecretPayload::from_observation(inner);
        let error = payload
            .try_map::<NoPlaceholder, AbsoluteBindingAddress, String>(|value| {
                Err(format!("{value:?} private-error"))
            })
            .unwrap_err();
        assert!(!error.contains("private-"), "{error}");
        let mapped = payload
            .try_map(|value| Ok::<_, std::convert::Infallible>(value.clone()))
            .unwrap();
        assert!(matches!(
            mapped.expose_plaintext(),
            Value::Concrete(ConcreteValue::String(_))
        ));
        payload.visit_plaintext_reference_inventory(|_, scope| {
            assert_eq!(scope, DiagnosticScope::Secret)
        });
        let error = payload
            .try_inspect(|value| Err::<(), _>(format!("{value:?} private-error")))
            .unwrap_err();
        assert_eq!(error, crate::resource::INSIDE_SECRET_MESSAGE);
        assert!(payload.visit(|value| matches!(value, Value::Concrete(ConcreteValue::String(_)))));
        assert_eq!(
            payload.try_inspect(|_| Ok::<_, String>(42_i64)).unwrap(),
            42
        );
    }
}
