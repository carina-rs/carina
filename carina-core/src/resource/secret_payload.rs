//! The only access boundary for a secret's value.
use super::{BindingAddress, DiagnosticScope, InsideSecret, Value, ValueKind, ValueShape};
use crate::provider_text::{Bound, RedactionSet, TextState, Unbound};

/// A provider result has no ordinary read or display projection. Only the
/// host boundary can register it and only its authored position can seal it.
///
/// ```compile_fail,E0308
/// use carina_core::{resource::{ProviderFunctionOutput, Value, ConcreteValue}, provider_text::Bound};
/// let _: ProviderFunctionOutput<Bound> = ProviderFunctionOutput::new(Value::Concrete(ConcreteValue::Bool(true)));
/// ```
pub struct ProviderFunctionOutput<S: TextState = Unbound> {
    value: Value,
    state: std::marker::PhantomData<S>,
}

impl ProviderFunctionOutput {
    pub fn new(value: Value) -> Self {
        Self {
            value,
            state: std::marker::PhantomData,
        }
    }

    pub(crate) fn register(
        self,
        _boundary: crate::provider_text::boundary::FunctionResultRegistration,
        secrets: &RedactionSet,
    ) -> ProviderFunctionOutput<Bound> {
        secrets.extend(&RedactionSet::collect_secret(std::iter::once(&self.value)));
        ProviderFunctionOutput {
            value: self.value,
            state: std::marker::PhantomData,
        }
    }
}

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

/// Scalar and protected results permitted by [`SecretValueRef::visit`] and
/// [`SecretValueRef::try_inspect`]. Plaintext requires a named projection.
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
    provenance: SecretProvenance,
}

/// In-memory provenance travels with the protected value through every rewrite.
/// It is neither secret hash material nor part of provider/state transport.
#[derive(Clone)]
enum SecretProvenance {
    Value,
    ProviderEnvironment(String),
    ProviderFunction(String),
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for SecretPayload<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        self.compare_content(other, crate::resource::DifferEq::differ_eq)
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
        payload.provenance = SecretProvenance::ProviderEnvironment(selected_variable.clone());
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
            .ok_or(super::SecretInPublicPosition::ProtectedValue)?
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
            _ => Err(super::SecretInPublicPosition::ProtectedValue.into()),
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

/// An ordinary authored value awaiting its position's scalar check.
#[derive(Clone)]
struct PendingSecretPayload<P: ValueShape, B: BindingAddress> {
    value: Box<Value<P, B>>,
    position: crate::validation::secret_uses::AllowedSecretPosition,
}

/// A read capability over protected material. Provider invocations have a
/// separate recipe type and cannot appear in this value-bearing payload.
pub struct SecretValueRef<'a, P: ValueShape, B: BindingAddress> {
    value: &'a Value<P, B>,
    position: Option<&'a crate::validation::secret_uses::AllowedSecretPosition>,
    provenance: &'a SecretProvenance,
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
            provenance: SecretProvenance::Value,
            content: SecretContent::Pending(PendingSecretPayload {
                value: Box::new(value),
                position: self.clone(),
            }),
        })
    }

    /// The sole runtime Q3 decision. Structural rewrites preserve pending
    /// authority; runtime resolution must come back through this function.
    pub fn seal<P: super::PlaceholderKind, B: BindingAddress>(
        &self,
        value: super::PublicValue<P, B>,
    ) -> Result<SecretPayload<P, B>, CollectionPayload> {
        self.seal_value(value.into_value())
    }

    /// Registered output bypasses public admission, without bypassing the
    /// authored position's runtime collection check.
    pub(super) fn seal_provider_result(
        &self,
        output: ProviderFunctionOutput<Bound>,
        declaration: &crate::schema::FunctionDeclaration<crate::schema::Compiled>,
        call: &super::ProviderFunctionCall,
    ) -> Result<
        SecretPayload<super::NoPlaceholder, super::AbsoluteBindingAddress>,
        crate::resolver::ResolutionError,
    > {
        let mut value = output.value;
        while let Value::Deferred(super::DeferredValue::Secret(payload)) = value {
            value = payload.value().expose_plaintext().clone();
        }
        declaration.check_result(&value).map_err(|message| {
            super::ProviderFunctionFailure::from(crate::provider::HostError::invalid_input(message))
        })?;
        let mut payload = self.seal_value(value)?;
        payload.provenance = SecretProvenance::ProviderFunction(call.identity_label());
        Ok(payload)
    }

    fn seal_value<P: super::PlaceholderKind, B: BindingAddress>(
        &self,
        value: Value<P, B>,
    ) -> Result<SecretPayload<P, B>, CollectionPayload> {
        if matches!(
            &value,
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
        let mut value = value;
        mark_strings(&mut value);
        Ok(SecretPayload {
            provenance: SecretProvenance::Value,
            content: if pending {
                SecretContent::Pending(PendingSecretPayload {
                    value: Box::new(value),
                    position: self.clone(),
                })
            } else {
                SecretContent::Sealed(Box::new(value))
            },
        })
    }
}

impl<P: ValueShape, B: BindingAddress> SecretPayload<P, B> {
    /// Borrow protected material. Provider call recipes have a separate type.
    pub fn value(&self) -> SecretValueRef<'_, P, B> {
        let (value, position) = match &self.content {
            SecretContent::Sealed(value) => (value.as_ref(), None),
            SecretContent::Pending(pending) => (pending.value.as_ref(), Some(&pending.position)),
        };
        SecretValueRef {
            value,
            position,
            provenance: &self.provenance,
        }
    }

    /// Function identity is independent of resolution timing and protected
    /// content. Only the provider-result mint can attach this provenance.
    pub(crate) fn provider_function_identity_label(&self) -> Option<&str> {
        match &self.provenance {
            SecretProvenance::ProviderFunction(label) => Some(label),
            SecretProvenance::Value | SecretProvenance::ProviderEnvironment(_) => None,
        }
    }

    pub(super) fn compare_content(
        &self,
        other: &Self,
        compare: impl FnOnce(&Value<P, B>, &Value<P, B>) -> bool,
    ) -> bool {
        use SecretContent::{Pending, Sealed};
        match (&self.content, &other.content) {
            (Sealed(a), Sealed(b)) => compare(a, b),
            (Pending(a), Pending(b)) => compare(&a.value, &b.value),
            (Sealed(a), Pending(b)) => compare(a, &b.value),
            (Pending(a), Sealed(b)) => compare(&a.value, b),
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
                provenance: SecretProvenance::Value,
                content: SecretContent::Sealed(Box::new(Value::Concrete(
                    super::ConcreteValue::String(text),
                ))),
            },
        )
    }

    pub fn selected_provider_variable(&self) -> Option<&str> {
        match &self.provenance {
            SecretProvenance::ProviderEnvironment(variable) => Some(variable),
            SecretProvenance::Value | SecretProvenance::ProviderFunction(_) => None,
        }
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
                    provenance: SecretProvenance::Value,
                    content: SecretContent::Sealed(Box::new(value)),
                }
            }
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        match &self.content {
            SecretContent::Sealed(_) => false,
            SecretContent::Pending(_) => true,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> SecretValueRef<'_, P, B> {
    fn preserve<Q: ValueKind, C: BindingAddress>(
        &self,
        mut value: Value<Q, C>,
    ) -> SecretPayload<Q, C> {
        mark_strings(&mut value);
        let mut mapped = match self.position {
            Some(position) => SecretPayload {
                content: SecretContent::Pending(PendingSecretPayload {
                    value: Box::new(value),
                    position: position.clone(),
                }),
                provenance: SecretProvenance::Value,
            },
            None => SecretPayload::raw(value),
        };
        match self.provenance {
            SecretProvenance::Value => {}
            provenance @ (SecretProvenance::ProviderEnvironment(_)
            | SecretProvenance::ProviderFunction(_)) => {
                mapped.provenance = provenance.clone();
            }
        }
        mapped
    }
}

impl<P: super::PlaceholderKind, B: BindingAddress> SecretPayload<P, B> {
    pub(crate) fn resolve(
        &self,
        _config: &crate::parser::ProviderContext,
        resolve: impl FnOnce(&Value<P, B>) -> Result<Value<P, B>, crate::resolver::ResolutionError>,
    ) -> Result<Self, crate::resolver::ResolutionError> {
        match &self.content {
            SecretContent::Pending(pending) => {
                let resolved = resolve(&pending.value).map_err(InsideSecret::inside_secret)?;
                pending
                    .position
                    .seal(super::PublicValue::admit(resolved)?)
                    .map(|mut payload| {
                        payload.provenance = self.provenance.clone();
                        payload
                    })
                    .map_err(Into::into)
            }
            SecretContent::Sealed(value) => {
                let resolved = resolve(value).map_err(InsideSecret::inside_secret)?;
                Ok(self.value().preserve(resolved))
            }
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
            | DeferredValue::ProviderFunction(_)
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
        match &mut self.content {
            SecretContent::Sealed(value) => canonicalize(value),
            SecretContent::Pending(pending) => canonicalize(&mut pending.value),
        }
    }
    /// Transform the inner value, protecting errors and collapsing repeated wrappers.
    pub fn try_map<Q: ValueKind, C: BindingAddress, E: InsideSecret>(
        &self,
        map: impl FnOnce(&Value<P, B>) -> Result<Value<Q, C>, E>,
    ) -> Result<SecretPayload<Q, C>, E> {
        let map_value = |value, position| {
            let content = SecretValueRef {
                value,
                position,
                provenance: &self.provenance,
            };
            map(value)
                .map(|mapped| content.preserve(mapped))
                .map_err(InsideSecret::inside_secret)
        };
        match &self.content {
            SecretContent::Sealed(value) => map_value(value.as_ref(), None),
            SecretContent::Pending(pending) => {
                map_value(pending.value.as_ref(), Some(&pending.position))
            }
        }
    }
}

impl<'v, P: ValueKind, B: BindingAddress> SecretValueRef<'v, P, B> {
    /// Inspect a value, protecting every error at the boundary.
    ///
    /// Plaintext cannot leave through the success channel, either borrowed or owned.
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.value().try_inspect(|value| Ok::<_, std::convert::Infallible>(value));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.value().try_inspect(|value| Ok::<_, std::convert::Infallible>(value.clone()));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.value().try_inspect(|_| Ok::<_, std::convert::Infallible>("plaintext".to_owned()));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.value().try_inspect(|_| Ok::<_, std::convert::Infallible>(serde_json::json!("plaintext")));
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// struct UnprotectedError(String);
    /// fn walk(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.value().try_inspect(|value| Err::<(), _>(UnprotectedError(format!("{value:?}"))));
    /// }
    /// ```
    pub fn try_inspect<R: SecretReadResult, E: InsideSecret>(
        &self,
        inspect: impl FnOnce(&'v Value<P, B>) -> Result<R, E>,
    ) -> Result<R, E> {
        inspect(self.value).map_err(InsideSecret::inside_secret)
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
    pub(crate) fn try_project_plaintext<R, E: InsideSecret>(
        &self,
        project: impl FnOnce(&'v Value<P, B>) -> Result<R, E>,
    ) -> Result<R, E> {
        project(self.value).map_err(InsideSecret::inside_secret)
    }
}

impl<'v, P: ValueShape, B: BindingAddress> SecretValueRef<'v, P, B> {
    /// Read a scalar without exposing an error channel.
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn walk(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     payload.value().visit(|value| Err::<(), _>(format!("{value:?}")));
    /// }
    /// ```
    pub fn visit<R: SecretReadResult>(&self, visit: impl FnOnce(&'v Value<P, B>) -> R) -> R {
        visit(self.value)
    }
}

impl<'v, P: ValueKind, B: BindingAddress> SecretValueRef<'v, P, B> {
    /// Explicit escape hatch for transport and persistence.
    ///
    /// ```compile_fail
    /// use carina_core::resource::{SecretPayload, NoPlaceholder, AbsoluteBindingAddress};
    /// fn extract(payload: &SecretPayload<NoPlaceholder, AbsoluteBindingAddress>) {
    ///     let _ = payload.value().expose_plaintext();
    /// }
    /// ```
    pub(crate) fn expose_plaintext(&self) -> &'v Value<P, B> {
        self.value
    }

    /// Inspect runtime shapes in cross-crate test fixtures.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn plaintext_for_test(&self) -> &'v Value<P, B> {
        self.expose_plaintext()
    }
}

impl<P: ValueKind, B: BindingAddress> SecretPayload<P, B> {
    pub(crate) fn visit_plaintext_reference_inventory<'a>(
        &'a self,
        visit: impl FnOnce(&'a Value<P, B>, DiagnosticScope),
    ) {
        match &self.content {
            SecretContent::Sealed(value) => visit(value, DiagnosticScope::Secret),
            SecretContent::Pending(pending) => visit(&pending.value, DiagnosticScope::Secret),
        }
    }

    pub(crate) fn hash_content_into(&self, hasher: &mut impl std::hash::Hasher) {
        match &self.content {
            SecretContent::Sealed(value) => value.hash_into(hasher),
            SecretContent::Pending(pending) => pending.value.hash_into(hasher),
        }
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
        self.value().try_inspect(|value| {
            crate::value::canonical_secret_hash_material(value)
                .map(|material| super::RedactedSecretHash::reuse_or_generate(&material, previous))
        })
    }

    /// Verify protected material without exposing serialization diagnostics.
    pub fn verify_hash(
        &self,
        hash: &super::RedactedSecretHash,
    ) -> Result<bool, crate::value::SerializationError> {
        self.value().try_inspect(|value| {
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
            }),
        };
        SecretPayload {
            content,
            provenance: self.provenance.clone(),
        }
    }

    pub(crate) fn same_storage(
        &self,
        other: &Self,
        compare: impl FnOnce(&Value<P, B>, &Value<P, B>) -> bool,
    ) -> bool {
        self.compare_content(other, compare)
    }
}

impl std::fmt::Display for CollectionPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        crate::parser::Located::new(
            self.location.clone(),
            format!(
                "secret-position: {}",
                crate::validation::secret_uses::SecretPositionKind::CollectionPayload.message()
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

    fn function_result_fixture(
        plaintext: &str,
    ) -> (
        crate::resource::ProviderFunctionCall,
        SecretPayload<NoPlaceholder, AbsoluteBindingAddress>,
    ) {
        let inventory = crate::parser::parse_syntax_inventory(
            "provider mock {} mock.Resource { value = secret(mock.kms.decrypt('ciphertext')) }",
            std::path::Path::new("function-identity.crn"),
        )
        .unwrap();
        let position = &inventory.syntax().secret_uses().allowed_positions()[0];
        let call = position.provider_call(
            "mock".into(),
            "kms.decrypt".into(),
            Default::default(),
            None,
        );
        let witness = crate::schema::ValidatedProviderSchemaWitness::new_with_functions(
            Vec::new(),
            Default::default(),
            Vec::new(),
            vec![crate::schema::FunctionDeclaration::new(
                "kms.decrypt",
                crate::schema::AttributeType::string(),
            )],
        )
        .unwrap();
        let output = ProviderFunctionOutput::<Bound> {
            value: Value::Concrete(ConcreteValue::String(plaintext.into())),
            state: std::marker::PhantomData,
        };
        let payload = position
            .seal_provider_result(output, &witness.functions()[0], &call)
            .unwrap();
        (call, payload)
    }

    #[test]
    fn round5_function_identity_survives_sealing_and_value_rewrites() {
        let (call, payload) = function_result_fixture("PF4759_PRIVATE_RETURN");
        let expected = crate::identifier::deterministic_value_string(&Value::<
            NoPlaceholder,
            AbsoluteBindingAddress,
        >::Deferred(
            DeferredValue::ProviderFunction(call),
        ));
        let value = Value::Deferred(DeferredValue::Secret(payload.clone()));
        assert_eq!(
            crate::identifier::deterministic_value_string(&value),
            expected
        );
        let mapped: SecretPayload<NoPlaceholder, AbsoluteBindingAddress> = payload
            .try_map(|value| Ok::<_, std::convert::Infallible>(value.clone()))
            .unwrap();
        assert_eq!(
            crate::identifier::deterministic_value_string(&Value::Deferred(DeferredValue::Secret(
                mapped
            ))),
            expected
        );
        let remapped = value
            .clone()
            .map_bindings(&mut |_| crate::resource::RelativeBindingName::new("unused"));
        assert_eq!(
            crate::identifier::deterministic_value_string(&remapped),
            expected
        );
        let snapshot = crate::resource::state_value_snapshot(&value);
        assert_eq!(
            crate::identifier::deterministic_value_string(&snapshot),
            expected
        );
        let resolved = payload
            .resolve(
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                |value| Ok(value.clone()),
            )
            .unwrap();
        assert_eq!(
            crate::identifier::deterministic_value_string(&Value::Deferred(DeferredValue::Secret(
                resolved
            ))),
            expected
        );
    }

    #[test]
    fn round5_function_identity_ignores_the_returned_plaintext() {
        let (_, first) = function_result_fixture("FIRST_PRIVATE_RETURN");
        let (_, second) = function_result_fixture("SECOND_PRIVATE_RETURN");
        let first = Value::Deferred(DeferredValue::Secret(first));
        let second = Value::Deferred(DeferredValue::Secret(second));
        assert_eq!(
            crate::identifier::deterministic_value_string(&first),
            crate::identifier::deterministic_value_string(&second)
        );
        assert!(!crate::resource::DifferEq::differ_eq(&first, &second));
    }

    #[test]
    fn round5_function_identity_provenance_does_not_change_secret_hashing() {
        let (_, payload) = function_result_fixture("PF4759_PRIVATE_RETURN");
        let ordinary = SecretPayload::from_observation(Value::Concrete(ConcreteValue::String(
            "PF4759_PRIVATE_RETURN".into(),
        )));
        assert!(crate::resource::DifferEq::differ_eq(&payload, &ordinary));
        let hash = ordinary.hash(None).unwrap();
        assert!(payload.verify_hash(&hash).unwrap());
        assert!(
            crate::resource::PublicValue::admit(Value::Deferred(DeferredValue::Secret(payload)))
                .is_err()
        );
    }

    #[test]
    fn returned_material_is_sealed_without_public_admission_and_collections_fail() {
        let inventory = crate::parser::parse_syntax_inventory(
            "provider mock {} mock.Resource { value = secret(mock.kms.decrypt('ciphertext')) }",
            std::path::Path::new("provider-call.crn"),
        )
        .unwrap();
        let position = &inventory.syntax().secret_uses().allowed_positions()[0];
        let call = position.provider_call(
            "mock".into(),
            "kms.decrypt".into(),
            Default::default(),
            None,
        );
        let witness = crate::schema::ValidatedProviderSchemaWitness::new_with_functions(
            Vec::new(),
            Default::default(),
            Vec::new(),
            vec![crate::schema::FunctionDeclaration::new(
                "kms.decrypt",
                crate::schema::AttributeType::string(),
            )],
        )
        .unwrap();
        let declaration = &witness.functions()[0];
        // The result fields are private to this module. Production obtains this
        // stage only through the provider boundary's registration capability.
        let registered = |value| ProviderFunctionOutput::<Bound> {
            value,
            state: std::marker::PhantomData,
        };
        let mut text: super::super::ValueString = "PF4759_PRIVATE_RETURN".into();
        text.diagnostic_sensitive = true;
        let value: Value = Value::Concrete(ConcreteValue::String(text));
        let payload = position
            .seal_provider_result(registered(value), declaration, &call)
            .unwrap();
        assert!(
            super::super::PublicValue::admit(Value::Deferred(DeferredValue::Secret(
                payload.clone()
            )))
            .is_err()
        );
        assert_eq!(format!("{payload:?}"), "(secret)");
        assert!(payload.verify_hash(&payload.hash(None).unwrap()).unwrap());
        for value in [
            Value::Concrete(ConcreteValue::List(Vec::new())),
            Value::Concrete(ConcreteValue::Map(Default::default())),
        ] {
            assert!(matches!(
                position.seal_provider_result(registered(value), declaration, &call),
                Err(crate::resolver::ResolutionError::ProviderFunction(_))
            ));
        }
    }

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
            .value()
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
                .value()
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
                .value()
                .try_inspect(|_| Ok::<_, String>(Some(2_usize)))
                .unwrap(),
            Some(2)
        );
        assert_eq!(
            payload
                .value()
                .project_plaintext_json_for_transport(crate::value::value_to_json)
                .unwrap(),
            serde_json::json!("private-transport")
        );
        let error = payload
            .value()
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
        let marked = payload.value().expose_plaintext();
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
        let exposed = payload.value().expose_plaintext();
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
        crate::assert_differ_eq!(constructed.value().expose_plaintext(), &value);
        let mapped = payload
            .try_map(|_| Ok::<_, std::convert::Infallible>(wrapped))
            .unwrap();
        crate::assert_differ_eq!(mapped.value().expose_plaintext(), &value);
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
            mapped.value().expose_plaintext(),
            Value::Concrete(ConcreteValue::String(_))
        ));
        payload.visit_plaintext_reference_inventory(|_, scope| {
            assert_eq!(scope, DiagnosticScope::Secret)
        });
        let error = payload
            .value()
            .try_inspect(|value| Err::<(), _>(format!("{value:?} private-error")))
            .unwrap_err();
        assert_eq!(error, crate::resource::INSIDE_SECRET_MESSAGE);
        assert!(
            payload
                .value()
                .visit(|value| matches!(value, Value::Concrete(ConcreteValue::String(_))))
        );
        assert_eq!(
            payload
                .value()
                .try_inspect(|_| Ok::<_, String>(42_i64))
                .unwrap(),
            42
        );
    }
}
