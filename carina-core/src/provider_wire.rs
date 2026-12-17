//! The immutable proof that a complete provider input has a wire representation.

use std::fmt;
use std::sync::Arc;

use carina_provider_protocol::types as protocol;
use indexmap::IndexMap;

use crate::protocol_convert::{ProtocolConvertError, WirePathSegment, try_core_to_protocol_value};
use crate::provider::{PatchOp, UpdatePatch};
use crate::resource::{
    ConcreteValue, DeferredValue, ProviderModuleSource, ResolvedDataSource, ResolvedResource,
    ResourceId, Value,
};

/// The owner of an input that failed wire preparation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderWireTarget {
    Resource(ResourceId),
    Configuration { provider: String },
}

impl fmt::Display for ProviderWireTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resource(id) => crate::provider_text::DiagnosticText::new(id.to_string()).fmt(f),
            Self::Configuration { provider } => write!(
                f,
                "provider {} configuration",
                crate::provider_text::DiagnosticText::new(provider)
            ),
        }
    }
}

/// A terminal diagnostic: the conversion reason is rendered exactly once.
///
/// Accessors retain the typed reason and path without exposing input values.
pub struct ProviderWireError {
    target: Box<ProviderWireTarget>,
    attribute: crate::parser::AttributeKey,
    path: Vec<WirePathSegment>,
    error: Box<ProtocolConvertError>,
}

impl fmt::Debug for ProviderWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderWireError")
            .field("target", &self.target.to_string())
            .field("attribute_path", &self.attribute_path())
            .field(
                "error",
                &crate::provider_text::DiagnosticText::new(self.error.to_string()),
            )
            .finish()
    }
}

impl ProviderWireError {
    fn new(
        target: &ProviderWireTarget,
        attribute: &crate::parser::AttributeKey,
        error: ProtocolConvertError,
    ) -> Self {
        let path = error.value_path();
        Self {
            target: Box::new(target.clone()),
            attribute: attribute.clone(),
            path,
            error: Box::new(error.into_leaf_error()),
        }
    }

    pub fn target(&self) -> &ProviderWireTarget {
        &self.target
    }
    pub fn attribute(&self) -> &crate::parser::AttributeKey {
        &self.attribute
    }
    pub fn path(&self) -> &[WirePathSegment] {
        &self.path
    }
    pub fn conversion_error(&self) -> &ProtocolConvertError {
        self.error.as_ref()
    }

    /// Restore diagnostic protection after preparation removes annotations.
    /// Follow only the failing path, using the existing leaf lookup; never
    /// project the protected source a second time.
    pub(crate) fn with_diagnostic_source(mut self, source: &Value) -> Self {
        use crate::resource::InsideSecret;
        use crate::schema::{LeafPath, LeafPathSegment};

        let mut value = source;
        for index in 0..=self.path.len() {
            if matches!(value, Value::Deferred(DeferredValue::Secret(_))) {
                self.path.truncate(index);
                self.path.push(WirePathSegment::Secret);
                self.error = Box::new(self.error.inside_secret().into_leaf_error());
                break;
            }
            let Some(segment) = self.path.get(index) else {
                break;
            };
            let segment = match segment {
                WirePathSegment::Key(key) => LeafPathSegment::MapKey(key.lookup_key().into()),
                WirePathSegment::Index(index) => LeafPathSegment::ListIndex(*index),
                WirePathSegment::Secret => break,
            };
            let Some(child) =
                crate::resource::value_at_leaf(value, &LeafPath::from_segments([segment]))
            else {
                break;
            };
            value = child;
        }
        self
    }

    pub fn attribute_path(&self) -> crate::provider_text::DiagnosticText {
        fn append_key(path: &mut String, key: &str) {
            let mut chars = key.chars();
            let identifier = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if identifier {
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(key);
            } else {
                path.push('[');
                path.push_str(
                    &serde_json::to_string(key).expect("map keys serialize as JSON strings"),
                );
                path.push(']');
            }
        }
        let mut path = String::new();
        append_key(&mut path, &self.attribute.to_string());
        for segment in &self.path {
            use std::fmt::Write;
            match segment {
                WirePathSegment::Key(key) => {
                    append_key(&mut path, key.lookup_key());
                }
                WirePathSegment::Index(index) => {
                    let _ = write!(path, "[{index}]");
                }
                WirePathSegment::Secret => path.push_str(crate::schema::SECRET_VALUE_MASK),
            }
        }
        crate::provider_text::DiagnosticText::new(path)
    }
}

impl fmt::Display for ProviderWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: attribute `{}` cannot cross the provider wire: {}",
            self.target,
            self.attribute_path(),
            self.conversion_error()
        )
    }
}

impl std::error::Error for ProviderWireError {}

/// A projected value with its top-level secret annotation retained for WIT.
#[derive(Clone)]
pub struct WireValue {
    value: protocol::Value,
    secret: bool,
}

impl WireValue {
    pub fn value(&self) -> &protocol::Value {
        &self.value
    }
    pub fn is_secret(&self) -> bool {
        self.secret
    }
}

impl fmt::Debug for WireValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireValue { .. }")
    }
}

/// Checked attributes. Neither entries nor projected values can be replaced.
#[derive(Debug, Clone)]
pub struct WireAttributes(Arc<crate::parser::ConfigurationAttributes<WireValue>>);

impl WireAttributes {
    pub fn iter(&self) -> impl Iterator<Item = (&crate::parser::AttributeKey, &WireValue)> {
        self.0.iter()
    }
    pub fn transport_iter(&self) -> impl Iterator<Item = (&str, &WireValue)> {
        self.0
            .iter()
            .map(|(key, value)| (key.transport_identity(), value))
    }
    pub fn get(&self, attribute: &str) -> Option<&WireValue> {
        self.0.get(attribute)
    }
}

/// An update operation whose sent value has already passed the wire check.
#[derive(Debug, Clone)]
pub enum WirePatchOp {
    Add { key: String, value: WireValue },
    Replace { key: String, value: WireValue },
    Reassert { key: String, value: WireValue },
    Remove { key: String },
}

mod sealed {
    pub trait Sealed {}

    /// Only the wire gate can authorize payload projection.
    pub struct ProjectionToken {
        _private: (),
    }

    impl ProjectionToken {
        pub(super) fn new() -> Self {
            Self { _private: () }
        }
    }
}

/// The closed set of payloads admitted by [`WireReady`].
///
/// Projection is internal to the wire gate; callers cannot mint a projection
/// directly from raw configuration attributes:
///
/// ```compile_fail,E0603
/// use carina_core::provider::{ProviderWirePayload, ProviderWireTarget};
/// use carina_core::resource::Value;
/// use indexmap::IndexMap;
/// let attributes = IndexMap::<String, Value>::new();
/// let target = ProviderWireTarget::Configuration { provider: "test".into() };
/// let token = carina_core::provider_wire::sealed::ProjectionToken::new();
/// let _ = attributes.project(&target, token);
/// ```
pub trait ProviderWirePayload: sealed::Sealed {
    #[doc(hidden)]
    type Projection: Clone;
    #[doc(hidden)]
    fn project(
        &self,
        target: &ProviderWireTarget,
        token: sealed::ProjectionToken,
    ) -> Result<Self::Projection, ProviderWireError>;
}

/// Managed and data-source payloads accepted by the shared SDK input view.
pub trait ResourceWirePayload: ProviderWirePayload<Projection = WireAttributes> {
    fn resource_id(&self) -> &ResourceId;
    fn attributes(&self) -> &IndexMap<String, Value>;
}

/// An owned input paired with the exact checked projection used for dispatch.
///
/// The only constructor runs the complete wire projection. There is no mutable
/// access, unchecked conversion, default, or deserialization path.
///
/// ```compile_fail,E0277
/// use carina_core::provider::{WireReady, UpdatePatch};
/// fn bypass(raw: UpdatePatch) -> WireReady<UpdatePatch> { raw.into() }
/// ```
///
/// ```compile_fail,E0451
/// use carina_core::provider::{WireReady, UpdatePatch};
/// fn forge(raw: UpdatePatch) -> WireReady<UpdatePatch> {
///     WireReady { value: raw, wire: Vec::new() }
/// }
/// ```
///
/// ```compile_fail,E0594
/// use carina_core::provider::{WireReady, UpdatePatch};
/// fn mutate(ready: &mut WireReady<UpdatePatch>, replacement: UpdatePatch) {
///     *ready.as_inner() = replacement;
/// }
/// ```
#[derive(Clone)]
pub struct WireReady<T: ProviderWirePayload> {
    value: T,
    wire: T::Projection,
}

#[cfg(test)]
thread_local! {
    static PROJECTION_COUNTS: std::cell::RefCell<std::collections::HashMap<ResourceId, usize>> = Default::default();
}
#[cfg(test)]
pub(crate) fn projection_count_for_test(id: &ResourceId) -> usize {
    PROJECTION_COUNTS.with(|counts| counts.borrow().get(id).copied().unwrap_or(0))
}

impl<T: ProviderWirePayload> WireReady<T> {
    pub(crate) fn try_new(value: T, target: ProviderWireTarget) -> Result<Self, ProviderWireError> {
        #[cfg(test)]
        if let ProviderWireTarget::Resource(id) = &target {
            PROJECTION_COUNTS
                .with(|counts| *counts.borrow_mut().entry(id.clone()).or_default() += 1);
        }
        let wire = value.project(&target, sealed::ProjectionToken::new())?;
        Ok(Self { value, wire })
    }
    pub fn as_inner(&self) -> &T {
        &self.value
    }
    pub fn wire(&self) -> &T::Projection {
        &self.wire
    }
}

impl<T: ProviderWirePayload + PartialEq> PartialEq for WireReady<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: ProviderWirePayload> fmt::Debug for WireReady<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WireReady { .. }")
    }
}

// Check the transport projection while retaining original annotations in core.
// Every recursive secret conversion protects errors at its own payload boundary.
pub(crate) fn project_plaintext(value: &Value) -> Result<protocol::Value, ProtocolConvertError> {
    match value {
        Value::Deferred(DeferredValue::Secret(payload)) => payload
            .value()
            .map_err(|_| ProtocolConvertError::NonWireValue {
                variant: "provider call",
            })?
            .try_project_plaintext(project_plaintext),
        Value::Concrete(ConcreteValue::List(values)) => values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                project_plaintext(value)
                    .map_err(|error| error.at_value_path(WirePathSegment::Index(index)))
            })
            .collect::<Result<_, _>>()
            .map(protocol::Value::List),
        Value::Concrete(ConcreteValue::Map(values)) => values
            .iter()
            .map(|(key, value)| {
                project_plaintext(value)
                    .map(|value| (key.clone(), value))
                    .map_err(|error| error.at_value_path(WirePathSegment::Key(key.clone().into())))
            })
            .collect::<Result<_, _>>()
            .map(protocol::Value::Map),
        value => try_core_to_protocol_value(&crate::protocol_convert::require_known_for_protocol(
            value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .map_err(crate::protocol_convert::protocol_knowledge_error)?,
        )?),
    }
}

fn project_value(
    value: &Value,
    target: &ProviderWireTarget,
    attribute: &str,
) -> Result<WireValue, ProviderWireError> {
    let projected = project_plaintext(value).map_err(|error| {
        ProviderWireError::new(
            target,
            &crate::parser::AttributeKey::literal(attribute.to_owned()),
            error,
        )
    })?;
    Ok(WireValue {
        value: projected,
        secret: matches!(value, Value::Deferred(DeferredValue::Secret(_))),
    })
}

fn project_attributes(
    attributes: &IndexMap<String, Value>,
    target: &ProviderWireTarget,
) -> Result<WireAttributes, ProviderWireError> {
    attributes
        .iter()
        .map(|(key, value)| {
            project_value(value, target, key)
                .map(|value| (crate::parser::AttributeKey::literal(key.clone()), value))
        })
        .collect::<Result<_, _>>()
        .map(
            |mut attributes: crate::parser::ConfigurationAttributes<_>| {
                attributes.sort_keys();
                WireAttributes(Arc::new(attributes))
            },
        )
}

impl sealed::Sealed for ResolvedResource<ProviderModuleSource> {}
impl ProviderWirePayload for ResolvedResource<ProviderModuleSource> {
    type Projection = WireAttributes;
    fn project(
        &self,
        target: &ProviderWireTarget,
        _token: sealed::ProjectionToken,
    ) -> Result<Self::Projection, ProviderWireError> {
        project_attributes(&self.as_resource().attributes, target)
    }
}
impl ResourceWirePayload for ResolvedResource<ProviderModuleSource> {
    fn resource_id(&self) -> &ResourceId {
        &self.as_resource().id
    }
    fn attributes(&self) -> &IndexMap<String, Value> {
        &self.as_resource().attributes
    }
}

impl sealed::Sealed for ResolvedDataSource<ProviderModuleSource> {}
impl ProviderWirePayload for ResolvedDataSource<ProviderModuleSource> {
    type Projection = WireAttributes;
    fn project(
        &self,
        target: &ProviderWireTarget,
        _token: sealed::ProjectionToken,
    ) -> Result<Self::Projection, ProviderWireError> {
        project_attributes(&self.as_inner().attributes, target)
    }
}
impl ResourceWirePayload for ResolvedDataSource<ProviderModuleSource> {
    fn resource_id(&self) -> &ResourceId {
        &self.as_inner().id
    }
    fn attributes(&self) -> &IndexMap<String, Value> {
        &self.as_inner().attributes
    }
}

impl sealed::Sealed for crate::parser::ConfigurationAttributes<Value> {}
impl ProviderWirePayload for crate::parser::ConfigurationAttributes<Value> {
    type Projection = WireAttributes;
    fn project(
        &self,
        target: &ProviderWireTarget,
        _token: sealed::ProjectionToken,
    ) -> Result<Self::Projection, ProviderWireError> {
        self.iter()
            .map(|(key, value)| {
                let projected = project_plaintext(value)
                    .map_err(|error| ProviderWireError::new(target, key, error))?;
                Ok((
                    key.clone(),
                    WireValue {
                        value: projected,
                        secret: matches!(value, Value::Deferred(DeferredValue::Secret(_))),
                    },
                ))
            })
            .collect::<Result<_, _>>()
            .map(
                |mut attributes: crate::parser::ConfigurationAttributes<_>| {
                    attributes.sort_keys();
                    WireAttributes(Arc::new(attributes))
                },
            )
    }
}

impl sealed::Sealed for IndexMap<String, Value> {}
impl ProviderWirePayload for IndexMap<String, Value> {
    type Projection = WireAttributes;
    fn project(
        &self,
        target: &ProviderWireTarget,
        _token: sealed::ProjectionToken,
    ) -> Result<Self::Projection, ProviderWireError> {
        project_attributes(self, target)
    }
}

impl sealed::Sealed for UpdatePatch {}
impl ProviderWirePayload for UpdatePatch {
    type Projection = Vec<WirePatchOp>;
    fn project(
        &self,
        target: &ProviderWireTarget,
        _token: sealed::ProjectionToken,
    ) -> Result<Self::Projection, ProviderWireError> {
        self.ops
            .iter()
            .map(|op| {
                Ok(match op {
                    PatchOp::Add { key, value } => WirePatchOp::Add {
                        key: key.clone(),
                        value: project_value(value, target, key)?,
                    },
                    PatchOp::Replace { key, value } => WirePatchOp::Replace {
                        key: key.clone(),
                        value: project_value(value, target, key)?,
                    },
                    PatchOp::Reassert { key, value } => WirePatchOp::Reassert {
                        key: key.clone(),
                        value: project_value(value, target, key)?,
                    },
                    PatchOp::Remove { key } => WirePatchOp::Remove { key: key.clone() },
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn round7_wire_error_display_and_debug_keep_typed_source_key() {
        let parsed = crate::parser::parse_file(
            r#"provider test { "${secret('CANARY')}" = 1 }"#,
            std::path::Path::new("main.crn"),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let key = parsed.providers[0]
            .attributes
            .keys()
            .next()
            .unwrap()
            .clone();
        let values = crate::parser::ConfigurationAttributes::from_literal_map(std::iter::empty::<(
            String,
            crate::resource::Value,
        )>());
        let mut values = values;
        values.insert(
            key,
            crate::resource::Value::Concrete(crate::resource::ConcreteValue::Duration(
                std::time::Duration::from_secs(u64::MAX),
            )),
        );
        let error = super::WireReady::try_new(
            values,
            super::ProviderWireTarget::Configuration {
                provider: "test".into(),
            },
        )
        .unwrap_err();
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains("CANARY"), "{text}");
            assert!(text.contains("secret(<redacted>)"), "{text}");
        }
    }
    use super::*;

    #[test]
    fn provider_text_wire_diagnostic_path_sanitizes_c1_and_caps_complete_path() {
        for raw in ["name\u{9b}".to_string(), "x".repeat(20 * 1024)] {
            let error = ProviderWireError::new(
                &ProviderWireTarget::Configuration {
                    provider: "test".into(),
                },
                &((raw.clone()).into()),
                ProtocolConvertError::DurationOutOfRange,
            );
            let path = error.attribute_path();
            assert!(!path.contains('\u{9b}'));
            assert!(path.len() <= crate::provider_text::MAX_PROVIDER_TEXT_BYTES);
            assert!(
                format!("{error:?}").len() <= crate::provider_text::MAX_PROVIDER_TEXT_BYTES + 512
            );
            assert_eq!(error.attribute(), raw);
            if raw.contains('\u{9b}') {
                assert!(path.contains("\\u{9b}"));
            } else {
                assert!(path.contains("truncated,"));
            }
        }
    }

    #[test]
    fn wire_error_debug_contains_one_path_and_stores_the_leaf_reason() {
        let error = WireReady::try_new(
            IndexMap::from([(
                "input".into(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "only_once_in_debug".into(),
                    Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(
                        u64::MAX,
                    ))),
                )]))),
            )]),
            ProviderWireTarget::Configuration {
                provider: "test".into(),
            },
        )
        .unwrap_err();
        let debug = format!("{error:?}");
        assert_eq!(debug.matches("only_once_in_debug").count(), 1, "{debug}");
        assert_eq!(
            error.path(),
            &[WirePathSegment::Key("only_once_in_debug".into())]
        );
        assert!(matches!(
            error.error.as_ref(),
            ProtocolConvertError::DurationOutOfRange
        ));
        assert!(error.error.value_path().is_empty());
    }

    #[test]
    fn provider_text_wire_path_preserves_map_lookup_and_hides_secret_paths() {
        let value = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "\x1b[2J".into(),
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::Map(IndexMap::from([(
                        "private.key".into(),
                        Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(
                            u64::MAX,
                        ))),
                    )])),
                )),
            )),
        )])));
        let error = WireReady::try_new(
            IndexMap::from([("attr".into(), value)]),
            ProviderWireTarget::Configuration {
                provider: "test".into(),
            },
        )
        .unwrap_err();
        assert!(error.attribute_path().contains("(secret)"));
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(!rendered.contains('\x1b'));
            assert!(!rendered.contains("private.key"));
        }
    }

    #[test]
    fn wire_errors_do_not_reveal_paths_inside_secrets() {
        let secret = || {
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::Map(IndexMap::from([(
                        "private.secret.key".into(),
                        Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(
                            u64::MAX,
                        ))),
                    )])),
                )),
            ))
        };
        for (value, expected_path) in [
            (secret(), "attr(secret)"),
            (
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "public".into(),
                    Value::Concrete(ConcreteValue::List(vec![secret()])),
                )]))),
                "attr.public[0](secret)",
            ),
        ] {
            let error = WireReady::try_new(
                IndexMap::from([("attr".into(), value)]),
                ProviderWireTarget::Configuration {
                    provider: "test".into(),
                },
            )
            .unwrap_err();
            assert_eq!(error.attribute_path(), expected_path);
            assert!(matches!(
                error.conversion_error(),
                ProtocolConvertError::DurationOutOfRange
            ));
            for rendered in [
                error.to_string(),
                format!("{error:?}"),
                format!("{:?}", error.path()),
            ] {
                assert!(!rendered.contains("private.secret.key"), "{rendered}");
            }
            assert!(error.to_string().contains(expected_path));
            assert!(std::error::Error::source(&error).is_none());
        }
    }
}
