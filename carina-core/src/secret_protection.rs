//! The one owner of authored-secret projection onto observations.
use super::*;
use crate::resource::{PathSegment, SameContent, Subscript};
use std::collections::BTreeMap;

#[derive(Clone, PartialEq)]
pub(crate) struct SecretProtection {
    shape: ProtectionShape,
    source: ProjectionSource,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectionSource {
    Observation,
    PersistedBinding,
    DispatchRuleInput,
    ResolvedInput,
    Annotations,
}
#[derive(Clone, PartialEq)]
enum ProtectionShape {
    Public,
    Whole(Option<RedactedSecretHash>),
    Pending,
    Map(IndexMap<String, SecretProtection>),
    List(Vec<SecretProtection>),
}
impl std::fmt::Debug for SecretProtection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretProtection(..)")
    }
}
impl SecretProtection {
    pub(crate) fn attributes<P: ValueKind>(
        attributes: &IndexMap<String, Value<P>>,
    ) -> IndexMap<String, Self> {
        attributes
            .iter()
            .map(|(key, value)| (key.clone(), Self::for_output(value)))
            .collect()
    }
    pub(crate) fn is_secret(&self) -> bool {
        !matches!(self.shape, ProtectionShape::Public)
    }
    pub(crate) fn for_output<P: ValueKind>(value: &Value<P>) -> Self {
        Self::from_shape_inner(value, ProjectionSource::Observation)
    }
    // Input and output projection retain their distinct correspondence policies.
    pub(crate) fn for_dispatch_rule_input<P: ValueKind>(value: &Value<P>) -> Self {
        Self::from_shape_inner(value, ProjectionSource::DispatchRuleInput)
    }

    pub(crate) fn from_resolved_shape<P: ValueKind>(value: &Value<P>) -> Self {
        Self::from_shape_inner(value, ProjectionSource::ResolvedInput)
    }
    fn from_annotations<P: ValueKind>(value: &Value<P>) -> Self {
        Self::from_shape_inner(value, ProjectionSource::Annotations)
    }
    fn from_shape_inner<P: ValueKind>(value: &Value<P>, source: ProjectionSource) -> Self {
        let shape = match value {
            Value::Deferred(DeferredValue::Secret(_)) => ProtectionShape::Whole(None),
            Value::Deferred(DeferredValue::Placeholder(leaf))
                if leaf.redacted_secret_hash().is_some() =>
            {
                ProtectionShape::Whole(leaf.redacted_secret_hash().cloned())
            }
            _ if !contains_secret(value) => ProtectionShape::Public,
            Value::Concrete(ConcreteValue::Map(values)) => ProtectionShape::Map(
                values
                    .iter()
                    .map(|(key, value)| (key.clone(), Self::from_shape_inner(value, source)))
                    .collect(),
            ),
            Value::Concrete(ConcreteValue::List(values)) => ProtectionShape::List(
                values
                    .iter()
                    .map(|value| Self::from_shape_inner(value, source))
                    .collect(),
            ),
            _ if matches!(
                source,
                ProjectionSource::Annotations | ProjectionSource::DispatchRuleInput
            ) =>
            {
                ProtectionShape::Public
            }
            _ => ProtectionShape::Pending,
        };
        Self { shape, source }
    }
    pub(super) fn from_persisted(value: PersistedView<'_>) -> Self {
        let source = ProjectionSource::Observation;
        value.decode_value().as_ref().map_or(
            Self {
                shape: ProtectionShape::Public,
                source,
            },
            |value| Self::from_shape_inner(value, source),
        )
    }
    pub(crate) fn for_persisted_binding<P: ValueKind>(value: &Value<P>) -> Self {
        Self::from_shape_inner(value, ProjectionSource::PersistedBinding)
    }
    /// Previous hashes supply reusable evidence only; they never add sensitivity
    /// to a freshly authored public value.
    pub(super) fn desired(value: &Value, previous: &Self) -> Self {
        let mut protection = Self::from_annotations(value);
        protection.reuse_previous(previous);
        protection
    }
    fn reuse_previous(&mut self, previous: &Self) {
        match (&mut self.shape, &previous.shape) {
            (ProtectionShape::Whole(hash), ProtectionShape::Whole(previous)) => {
                *hash = previous.clone()
            }
            (ProtectionShape::Map(values), ProtectionShape::Map(previous)) => {
                for (key, value) in values {
                    if let Some(previous) = previous.get(key) {
                        value.reuse_previous(previous);
                    }
                }
            }
            (ProtectionShape::List(values), ProtectionShape::List(previous)) => {
                for (value, previous) in values.iter_mut().zip(previous) {
                    value.reuse_previous(previous);
                }
            }
            _ => {}
        }
    }
    /// Shape correspondence is decided only here. Renderers and hashers supply
    /// terminal operations, without independently matching observed containers.
    fn project<P: ValueKind, Q: ValueKind, E>(
        &self,
        source: &Value<P>,
        whole: &mut impl FnMut(&Value<P>, Option<&RedactedSecretHash>) -> Result<Value<Q>, E>,
        public: &mut impl FnMut(&Value<P>) -> Result<Value<Q>, E>,
    ) -> Result<Value<Q>, E> {
        if matches!(source, Value::Deferred(DeferredValue::Placeholder(leaf)) if leaf.redacted_secret_hash().is_some())
        {
            return public(source);
        }
        let previous = match &self.shape {
            ProtectionShape::Whole(hash) => hash.as_ref(),
            _ => None,
        };
        if matches!(source, Value::Deferred(DeferredValue::Secret(_))) {
            return whole(source, previous);
        }
        match &self.shape {
            ProtectionShape::Public => public(source),
            ProtectionShape::Whole(previous) => whole(source, previous.as_ref()),
            ProtectionShape::Pending
                if self.source == ProjectionSource::ResolvedInput
                    && matches!(source, Value::Concrete(_)) =>
            {
                public(source)
            }
            ProtectionShape::Pending => whole(source, None),
            ProtectionShape::Map(shapes) => {
                let Value::Concrete(ConcreteValue::Map(values)) = source else {
                    return if matches!(
                        self.source,
                        ProjectionSource::PersistedBinding | ProjectionSource::DispatchRuleInput
                    ) {
                        public(source)
                    } else {
                        whole(source, None)
                    };
                };
                Ok(Value::Concrete(ConcreteValue::Map(
                    values
                        .iter()
                        .map(|(key, value)| {
                            let value = match shapes.get(key) {
                                Some(shape) => shape.project(value, whole, public)?,
                                None => public(value)?,
                            };
                            Ok((key.clone(), value))
                        })
                        .collect::<Result<_, E>>()?,
                )))
            }
            ProtectionShape::List(shapes) => {
                let values = match source {
                    Value::Concrete(ConcreteValue::List(values))
                        if values.len() == shapes.len()
                            || self.source != ProjectionSource::Observation =>
                    {
                        values
                            .iter()
                            .enumerate()
                            .map(|(index, value)| match shapes.get(index) {
                                Some(shape) => shape.project(value, whole, public),
                                None => public(value),
                            })
                            .collect::<Result<Vec<_>, E>>()?
                    }
                    Value::Concrete(ConcreteValue::StringList(values))
                        if !matches!(
                            self.source,
                            ProjectionSource::PersistedBinding
                                | ProjectionSource::DispatchRuleInput
                        ) && (values.len() == shapes.len()
                            || self.source != ProjectionSource::Observation) =>
                    {
                        let values = values
                            .iter()
                            .enumerate()
                            .map(|(index, value)| {
                                let value = Value::Concrete(ConcreteValue::String(value.clone()));
                                match shapes.get(index) {
                                    Some(shape) => shape.project(&value, whole, public),
                                    None => public(&value),
                                }
                            })
                            .collect::<Result<Vec<_>, E>>()?;
                        return Ok(rebuild_projected_string_list(values));
                    }
                    _ if matches!(
                        self.source,
                        ProjectionSource::PersistedBinding | ProjectionSource::DispatchRuleInput
                    ) =>
                    {
                        return public(source);
                    }
                    _ => return whole(source, None),
                };
                Ok(Value::Concrete(ConcreteValue::List(values)))
            }
        }
    }
    /// Reconcile a post-operation value with protection from the last apply.
    /// Configured, unignored updates without keyed partial updates release
    /// historical protection, including unsent attributes, except for protected
    /// map keys absent from configuration. Creates supply no historical
    /// protection. The caller still masks the result with configured secrets.
    pub(crate) fn project_applied<P: ValueKind>(
        &self,
        observed: &Value<P>,
        desired: Option<&Value<P>>,
        provider_value_stands: bool,
    ) -> (Option<Value<P>>, Option<Self>) {
        if !self.is_secret() {
            return (Some(observed.clone()), None);
        }
        if let (ProtectionShape::Map(shapes), Value::Concrete(ConcreteValue::Map(values))) =
            (&self.shape, observed)
        {
            let desired = match desired {
                Some(Value::Concrete(ConcreteValue::Map(values))) => Some(values),
                _ => None,
            };
            let mut projected = IndexMap::new();
            let mut remaining = shapes.clone();
            remaining.retain(|_, shape| !provider_value_stands && shape.is_secret());
            for (key, value) in values {
                let Some(shape) = shapes.get(key) else {
                    projected.insert(key.clone(), value.clone());
                    continue;
                };
                let (value, protection) = shape.project_applied(
                    value,
                    desired.and_then(|values| values.get(key)),
                    provider_value_stands,
                );
                if let Some(value) = value {
                    projected.insert(key.clone(), value);
                }
                if let Some(protection) = protection {
                    remaining.insert(key.clone(), protection);
                } else {
                    remaining.shift_remove(key);
                }
            }
            let remaining = (!remaining.is_empty()).then_some(Self {
                shape: ProtectionShape::Map(remaining),
                source: self.source,
            });
            return (
                Some(Value::Concrete(ConcreteValue::Map(projected))),
                remaining,
            );
        }
        if provider_value_stands && desired.is_some() {
            return (Some(observed.clone()), None);
        }
        // Lists cannot be matched by position: services can reorder them or
        // retain omitted elements. Whole protection and shape mismatches have
        // the same configured-value fallback.
        (desired.cloned(), Some(self.clone()))
    }

    pub(crate) fn protects_reference(&self, path: &[PathSegment]) -> bool {
        let (ProtectionShape::Map(shapes), Some((segment, rest))) =
            (&self.shape, path.split_first())
        else {
            return self.is_secret();
        };
        let key = match segment {
            PathSegment::Field { name } => name.as_str(),
            PathSegment::Subscript {
                index: Subscript::Str { key },
            } => key.expose_plaintext(),
            _ => return false,
        };
        shapes
            .get(key)
            .is_some_and(|shape| shape.protects_reference(rest))
    }

    pub(crate) fn mask<P: ValueKind>(&self, source: &Value<P>) -> Value<P> {
        self.project(
            source,
            &mut |value, _| {
                Ok::<_, std::convert::Infallible>(
                    if matches!(value, Value::Deferred(DeferredValue::Secret(_))) {
                        value.clone()
                    } else {
                        Value::Deferred(DeferredValue::Secret(
                            crate::resource::SecretPayload::from_observation(value.clone()),
                        ))
                    },
                )
            },
            &mut |value| Ok(value.clone()),
        )
        .unwrap_or_else(|never| match never {})
    }
    pub(crate) fn redact<P: crate::resource::StateValueLeaf>(
        &self,
        source: &Value<P>,
    ) -> Result<SnapshotValue, SerializationError> {
        self.project(
            source,
            &mut |value, previous| {
                // Canonical hash material recursively removes Secret metadata,
                // including inner wrappers added by the persisted-shape pass.
                let hash = crate::resource::SecretPayload::from_observation(
                    crate::resource::state_value_snapshot(value),
                )
                .value()
                .try_project_plaintext(|value| {
                    hash_secret_value(&value.to_value_at("state")?, previous)
                })?;
                Ok(SnapshotValue::redacted(hash))
            },
            &mut |value| redact_snapshot_secrets(&crate::resource::state_value_snapshot(value)),
        )
    }
}

/// An observation bound to its authored and historical secret provenance.
/// Output boundaries accept this product; raw observations stay with comparison
/// and provider execution. No raw state accessor or serialization is provided.
///
/// Only the core batch builder selects per-row desired and persisted authority.
///
/// ```compile_fail,E0624
/// use carina_core::{resource::SnapshotState, value::ProtectedObservation};
/// fn bypass(raw: &SnapshotState) {
///     let _ = ProtectedObservation::from_authority(raw, None, None);
/// }
/// ```
///
/// Per-row historical constructors are unavailable to external callers.
///
/// ```compile_fail,E0599
/// use carina_core::{provider::PersistedAttributes, resource::SnapshotState, value::ProtectedObservation};
/// fn forge(raw: &SnapshotState, persisted: &PersistedAttributes) {
///     let _ = ProtectedObservation::historical(raw, persisted);
/// }
/// ```
///
/// ```compile_fail,E0624
/// use carina_core::{resource::{DataSource, SnapshotState}, value::ProtectedObservation};
/// fn forge(raw: &SnapshotState, source: &DataSource) {
///     let _ = ProtectedObservation::for_data_source(raw, source);
/// }
/// ```
///
/// ```compile_fail,E0624
/// use carina_core::{resource::{ResolvedResource, SnapshotState}, value::ProtectedObservation};
/// fn forge(raw: &SnapshotState, desired: &ResolvedResource) {
///     let _ = ProtectedObservation::for_resource(raw, desired, None);
/// }
/// ```
#[derive(Clone)]
pub struct ProtectedObservation {
    state: crate::resource::SnapshotState,
    protection: HashMap<String, SecretProtection>,
    persisted: Option<crate::provider::PersistedAttributes>,
    nested_write_only: crate::provider::NestedWriteOnlyRecord,
    snapshot: std::sync::Arc<
        std::sync::OnceLock<Result<BTreeMap<String, SnapshotValue>, SerializationError>>,
    >,
}
impl std::fmt::Debug for ProtectedObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProtectedObservation")
            .field("id", &self.state.id)
            .finish_non_exhaustive()
    }
}
impl ProtectedObservation {
    /// Persisted markers authorize historical-only observations, including
    /// orphan rows and old delete generations. The authority is mandatory.
    #[cfg(test)]
    pub(crate) fn historical(
        state: &crate::resource::SnapshotState,
        persisted: &crate::provider::PersistedAttributes,
    ) -> Self {
        Self::protect(state, None::<&IndexMap<String, Value>>, Some(persisted))
    }
    /// Only crate-owned, already classified history/fixtures may lack authority.
    pub(crate) fn classified(state: &crate::resource::SnapshotState) -> Self {
        Self::protect(state, None::<&IndexMap<String, Value>>, None)
    }
    /// Bind the exact resource identity and its immutable authored inputs.
    pub(crate) fn for_resource<S>(
        state: &crate::resource::SnapshotState,
        desired: &crate::resource::ResolvedResource<S>,
        persisted: Option<&crate::provider::PersistedAttributes>,
    ) -> Result<Self, SerializationError> {
        if state.id != desired.id {
            return Err(SerializationError::ObservationIdentityMismatch {
                expected: Box::new(desired.id.clone()),
                actual: Box::new(state.id.clone()),
            });
        }
        Ok(Self::protect(state, Some(&desired.attributes), persisted))
    }
    /// Data-source read attributes remain ordinary. Inputs authorize the
    /// identity, without propagating input secrecy onto provider outputs.
    pub(crate) fn for_data_source(
        read: crate::data_source_value::ObservedDataSourceRead<'_>,
    ) -> Result<Self, SerializationError> {
        if read.state.id != *read.id {
            return Err(SerializationError::ObservationIdentityMismatch {
                expected: Box::new(read.id.clone()),
                actual: Box::new(read.state.id.clone()),
            });
        }
        Ok(Self::classified(read.state))
    }
    fn protect<P: ValueKind>(
        state: &crate::resource::SnapshotState,
        desired: Option<&IndexMap<String, Value<P>>>,
        persisted: Option<&crate::provider::PersistedAttributes>,
    ) -> Self {
        let desired = desired.map(SecretProtection::attributes);
        Self::from_authority(state, desired.as_ref(), persisted)
    }
    pub(crate) fn from_authority(
        state: &crate::resource::SnapshotState,
        desired: Option<&IndexMap<String, SecretProtection>>,
        persisted: Option<&crate::provider::PersistedAttributes>,
    ) -> Self {
        let mut state = state.clone();
        let mut protection = HashMap::new();
        for (key, value) in &mut state.attributes {
            let previous = persisted
                .and_then(|attributes| attributes.encoded_value(key))
                .map(|value| SecretProtection::from_persisted(value.view()));
            if let Some(previous) = &previous {
                *value = previous.mask(value);
            }
            if let Some(shape) = desired.and_then(|attributes| attributes.get(key)) {
                *value = shape.mask(value);
            }
            let mut projected = SecretProtection::from_annotations(value);
            if let Some(previous) = &previous {
                projected.reuse_previous(previous);
            }
            protection.insert(key.clone(), projected);
        }
        Self {
            state,
            protection,
            persisted: persisted.cloned(),
            nested_write_only: crate::provider::NestedWriteOnlyRecord::new(),
            snapshot: std::sync::Arc::default(),
        }
    }
    /// Carry the protection of an earlier observation of this same resource.
    /// Saved-apply comparisons retain their raw operands; rendering receives
    /// only this product, including for newly added attributes.
    pub fn with_history(mut self, history: &Self) -> Result<Self, SerializationError> {
        if self.id() != history.id() {
            return Err(SerializationError::ObservationIdentityMismatch {
                expected: Box::new(history.id().clone()),
                actual: Box::new(self.id().clone()),
            });
        }
        for (key, value) in &mut self.state.attributes {
            if let Some(protection) = history.protection.get(key) {
                *value = protection.mask(value);
            }
            let mut protection = SecretProtection::from_annotations(value);
            if let Some(previous) = self.protection.get(key) {
                protection.reuse_previous(previous);
            }
            if let Some(previous) = history.protection.get(key) {
                protection.reuse_previous(previous);
            }
            self.protection.insert(key.clone(), protection);
        }
        self.snapshot = std::sync::Arc::default();
        Ok(self)
    }
    pub(crate) fn with_nested_write_only(
        mut self,
        nested: Option<&crate::provider::NestedWriteOnlyRecord>,
    ) -> Self {
        self.nested_write_only = nested.cloned().unwrap_or_default();
        self
    }
    pub fn persisted_attributes(&self) -> Option<&crate::provider::PersistedAttributes> {
        self.persisted.as_ref()
    }
    pub fn nested_write_only(&self) -> &crate::provider::NestedWriteOnlyRecord {
        &self.nested_write_only
    }
    pub fn rendered_attribute(&self, key: &str) -> Result<RenderedValue, SerializationError> {
        self.state
            .attributes
            .get(key)
            .map(render_value)
            .ok_or_else(|| SerializationError::MissingObservationAttribute {
                id: Box::new(self.id().clone()),
                attribute: key.to_owned(),
            })
    }
    pub fn id(&self) -> &crate::resource::ResourceId {
        &self.state.id
    }
    pub(crate) fn display_attributes(&self) -> &BTreeMap<String, SnapshotValue> {
        &self.state.attributes
    }
    /// The batch owner shares salts only for identical classified observations.
    /// Different recorded and refreshed views retain their own snapshots.
    pub(super) fn share_snapshot_with(&mut self, previous: &Self) -> bool {
        if self.state.id != previous.state.id
            || !self
                .state
                .attributes
                .same_content(&previous.state.attributes)
            || self.protection != previous.protection
        {
            return false;
        }
        self.snapshot = std::sync::Arc::clone(&previous.snapshot);
        true
    }
    /// Hash only the already classified units. Duplicate JSON locations use
    /// this cached result, including its freshly generated promotion salts.
    pub fn snapshot(&self) -> Result<crate::resource::SnapshotState, SerializationError> {
        let attributes = self
            .snapshot
            .get_or_init(|| {
                self.state
                    .attributes
                    .iter()
                    .map(|(key, value)| {
                        self.protection[key]
                            .redact(value)
                            .map(|value| (key.clone(), value))
                    })
                    .collect()
            })
            .clone()?;
        Ok(crate::resource::SnapshotState {
            attributes,
            ..self.state.clone()
        })
    }
}
