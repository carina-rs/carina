//! Resource - Representing resources and their state
//!
//! The `Value::Deferred` / `DeferredValue` representation (including
//! `DeferredValue::Unknown(ApplyTimeUnknown)`) is one of several "not determined
//! yet" forms.
//! `notes/specs/2026-10-29-unknown-forms-current-state.md` explains each form,
//! which stage produces and consumes it, and how validation treats it.
//!
//! Legacy loop addresses remain crate-private migration provenance rather than
//! public live resource identities.

pub(crate) mod binding_address;
mod binding_map;
pub(crate) use binding_map::BindingMapper;
mod dependencies;
pub use dependencies::{
    DeferredDependencyPhase, DeferredDependencyTemplate, NotAManagedRow,
    PersistedDestroyDependencies, ResolvedDependencies, SavedPlanDestroyDependencies,
    StateDependencyKind, StateDestroyDependencies, UnexpandedDependencyFields,
};
pub(crate) use dependencies::{
    DependencyRoute, ResolvedDependencyReads, SYNTHETIC_TYPE_PREFIX,
    deserialize_persisted_destroy_dependencies, deserialize_state_destroy_dependencies,
    retain_deferred_iterable_dependencies,
};
pub(crate) mod directive_expr;
pub(crate) use directive_expr::Substituted;
mod enum_value;
mod ignore_changes;
pub mod knowledge;
mod loop_origin;
#[cfg(test)]
mod move_tests;
mod public_value;
mod reference_visit;
mod secret_diagnostic;
mod secret_payload;
pub(crate) mod unchanged;
pub mod value_eq;
pub use public_value::{PublicValue, SecretInPublicPosition};
pub(crate) use reference_visit::ScopedResourceOrigin;
pub use reference_visit::{
    DependencyKey, DependencyResourceRef, ScopedBindingRef, ScopedResourceRef,
};
pub use secret_diagnostic::{
    DiagnosticPath, DiagnosticScope, INSIDE_SECRET_MESSAGE, InsideSecret, SecretDiagnosticError,
};
pub(crate) use secret_payload::SealedSecretReadResult;
mod provider_function;
pub(crate) use provider_function::ProviderFunctionSite;
pub use provider_function::{
    ProviderFunctionCall, ProviderFunctionFailure, ProviderFunctionRequest,
};
pub use secret_payload::{
    CollectionPayload, ProviderEnvSecret, ProviderFunctionOutput, SecretPayload, SecretReadResult,
    SecretValueRef,
};
pub use value_eq::{DifferEq, SameContent};

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use argon2::{Algorithm, Argon2, Params, Version};
use indexmap::IndexMap;
use password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::ValueDescription;
use crate::diff_helpers::{list_element_type, map_entry_subtype, schema_aware_equal};
use crate::differ::{ComparisonContext, CurrentMoveRoutingMismatch, ReferenceEquality};
use crate::effect::MoveAuthority;
use crate::explicit::ExplicitFieldsViewNode;
use crate::parser::display_string_literal;
use crate::provider::{AppliedIdentifier, InFlightCreate, UnknownCreateOutcome};
use crate::schema::{
    CompiledAttributeType as AttributeType, CompiledResourceSchema as ResourceSchema, DslMap,
    Shape, ShapeWalkBudget, TypeIdentity,
};

#[cfg(any(test, feature = "test-utils"))]
pub use binding_address::absolute_binding_address_for_test;
pub use binding_address::{
    AbsoluteBindingAddress, BindingAddress, BoundForAddress, CheckedBindingAddress,
    ForAddressDefer, ForKeyError, RelativeBindingName, decompose_binding_address,
};
pub(crate) use binding_address::{
    AdmittedForMember, BindingLookup, ForAddressAdmission, ForAddressMoment, ForAdmissionFailure,
    admit_bound_for_addresses, classify_for_key_type, module_argument_placeholder,
};
pub use directive_expr::{
    ArgumentValueOrigin, DirectiveExpr, DirectiveResolutionError, DirectiveResolutionErrors,
    ExpansionError, LifecycleDirective, LoopDirective, LoopDirectiveExpr, ResourceDirective,
    SerializableDirectivePhase,
};
pub use enum_value::{
    BindingShadowsEnumMemberError, CanonicalEnumValue, DslSpelling, EnumSpelling,
    EnumValueResolver, RawEnumIdentifier, RawEnumIdentifierParts,
};
pub(crate) use enum_value::{enum_value_comparison_key, enum_values_equal};
pub(crate) use ignore_changes::MaskedComparisonAttributes;
pub use ignore_changes::{
    IgnoreChangeError, ParsedIgnorePath, ParsedIgnorePathSegment, ResolvedIgnoreChanges,
    ResolvedIgnorePath, resolve_ignore_changes,
};
pub(crate) use ignore_changes::{set_leaf, value_at_leaf};
pub use loop_origin::{
    ForLoopElement, LoopElementOrigin, LoopKind, LoopOriginKind, LoopProvenance, LoopSource,
    UnboundLoopTemplate,
};
pub(crate) use loop_origin::{LegacyLoopAddress, LoopModulePrefixOrigin};

/// Resolver for names authored in the root directory.
///
/// The root adds no textual prefix, but making it explicit keeps root and
/// module resources on the same absolute-address side of the phase boundary.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RootScope {
    _private: (),
}

impl RootScope {
    pub(crate) const fn new() -> Self {
        Self { _private: () }
    }

    pub(crate) fn resolve(&self, relative: RelativeBindingName) -> AbsoluteBindingAddress {
        AbsoluteBindingAddress::from_scope(relative.into_value_string())
    }
}

pub(crate) fn map_absolute_binding_string(
    binding: &str,
    map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
) -> String {
    map(&RootScope::new().resolve(RelativeBindingName::new(binding))).to_string()
}

#[derive(Clone, Copy)]
pub struct EnumAttr<'a> {
    api_value: &'a str,
    identity: &'a TypeIdentity,
}

impl<'a> EnumAttr<'a> {
    pub fn api_value(&self) -> &'a str {
        self.api_value
    }

    pub fn identity(&self) -> &'a TypeIdentity {
        self.identity
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnumAttrError {
    #[error("resource schema has no attribute `{path}`")]
    SchemaAttributeNotFound { path: String },
    #[error("resource schema has no struct field `{path}`")]
    SchemaFieldNotFound { path: String },
    #[error("resource schema traversal is too deep at `{path}`")]
    SchemaTooDeep { path: String },
    #[error("attribute `{path}` is not enum-typed")]
    NotEnum { path: String },
    #[error("attribute `{path}` is not struct-typed")]
    NotStruct { path: String },
    #[error("struct attribute `{path}` must contain a map value")]
    StructValueNotMap { path: String },
    #[error("enum attribute `{path}` has identity `{actual}`, but the schema expects `{expected}`")]
    EnumIdentityMismatch {
        path: String,
        expected: Box<TypeIdentity>,
        actual: Box<TypeIdentity>,
    },
    #[error("invalid enum attribute `{path}`: {value} does not exactly match a declared API value")]
    NotAMember {
        path: String,
        value: ValueDescription,
    },
    #[error("invalid enum attribute `{path}`: expected a canonical enum or string, got {value}")]
    UnexpectedShape {
        path: String,
        value: ValueDescription,
    },
}

fn validate_enum_api_value<'a>(
    identity: &'a TypeIdentity,
    values: Option<&[String]>,
    value: &Value,
    api_value: &'a str,
    path: &str,
) -> Result<EnumAttr<'a>, EnumAttrError> {
    if values.is_none_or(|values| values.iter().any(|value| value == api_value)) {
        Ok(EnumAttr {
            api_value,
            identity,
        })
    } else {
        Err(EnumAttrError::NotAMember {
            path: path.to_string(),
            value: ValueDescription::of(value),
        })
    }
}

fn enum_attr_for_value<'a>(
    schema: &'a ResourceSchema,
    attr_type: &'a AttributeType,
    value: Option<&'a Value>,
    path: &str,
) -> Result<Option<EnumAttr<'a>>, EnumAttrError> {
    let Shape::Enum {
        identity, values, ..
    } = schema.shape_of(attr_type)
    else {
        return Err(EnumAttrError::NotEnum {
            path: path.to_string(),
        });
    };
    let Some(value) = value else {
        return Ok(None);
    };

    match value {
        Value::Concrete(ConcreteValue::CanonicalEnum(c)) if c.identity() == identity => {
            validate_enum_api_value(identity, values, value, c.api_value(), path).map(Some)
        }
        Value::Concrete(ConcreteValue::CanonicalEnum(c)) => {
            Err(EnumAttrError::EnumIdentityMismatch {
                path: path.to_string(),
                expected: Box::new(identity.clone()),
                actual: Box::new(c.identity().clone()),
            })
        }
        Value::Concrete(ConcreteValue::String(s)) => {
            validate_enum_api_value(identity, values, value, s.expose_plaintext(), path).map(Some)
        }
        _ => Err(EnumAttrError::UnexpectedShape {
            path: path.to_string(),
            value: ValueDescription::of(value),
        }),
    }
}

fn enum_attr_type_at_schema_path<'a>(
    schema: &'a ResourceSchema,
    root_attr: &str,
    path: &[&str],
) -> Result<(&'a AttributeType, String), EnumAttrError> {
    let mut attr_type = &schema
        .attributes
        .get(root_attr)
        .ok_or_else(|| EnumAttrError::SchemaAttributeNotFound {
            path: root_attr.to_string(),
        })?
        .attr_type;
    let mut attr_path = root_attr.to_string();
    let mut budget = ShapeWalkBudget::new(64);

    for segment in path {
        while let Shape::List { element_type, .. } = schema.shape_of(attr_type) {
            if !budget.take() {
                return Err(EnumAttrError::SchemaTooDeep { path: attr_path });
            }
            attr_type = element_type;
        }

        if !matches!(schema.shape_of(attr_type), Shape::Struct { .. }) {
            return Err(EnumAttrError::NotStruct { path: attr_path });
        }
        let fields = schema
            .struct_fields_with_budget(attr_type, &mut budget)
            .ok_or_else(|| EnumAttrError::SchemaTooDeep {
                path: attr_path.clone(),
            })?;
        attr_path.push('.');
        attr_path.push_str(segment);
        attr_type = &fields
            .iter()
            .find(|field| field.name == *segment)
            .ok_or_else(|| EnumAttrError::SchemaFieldNotFound {
                path: attr_path.clone(),
            })?
            .field_type;
    }

    Ok((attr_type, attr_path))
}

/// Project a leaf value at an enum-typed resource schema path into its provider
/// API spelling.
///
/// The path starts at `root_attr` and descends through named struct fields.
/// Ordered and unordered list element types are peeled only at intermediate
/// positions before a named segment. Map and union positions are not traversed,
/// and the leaf is validated without peeling, so a list-of-enum leaf is
/// [`EnumAttrError::NotEnum`]. `value` is the leaf value already reached by the
/// caller. `Ok(None)` is returned only when that value is absent.
pub fn enum_attr_at_schema_path<'a>(
    schema: &'a ResourceSchema,
    root_attr: &str,
    path: &[&str],
    value: Option<&'a Value>,
) -> Result<Option<EnumAttr<'a>>, EnumAttrError> {
    let (attr_type, attr_path) = enum_attr_type_at_schema_path(schema, root_attr, path)?;
    enum_attr_for_value(schema, attr_type, value, &attr_path)
}

/// Opaque resource identity.
///
/// Identity is independent from any schema `name` attribute. Empty
/// strings are not valid identities.
///
/// Runtime strings must be validated before they can enter an
/// identity-taking constructor:
///
/// ```compile_fail
/// use carina_core::resource::ResourceId;
///
/// let identity = String::from("runtime-identity");
/// let _ = ResourceId::with_identity("test.Resource", identity);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceIdentity(String);

/// Error returned when a runtime value cannot be used as a resource identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResourceIdentityError {
    #[error("resource identity cannot be empty")]
    Empty,
}

impl ResourceIdentity {
    pub(crate) fn new(s: impl Into<String>) -> Self {
        let s = s.into();
        assert!(!s.is_empty(), "resource identity cannot be empty");
        Self(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this identity is a resource address below `ancestor`.
    ///
    /// Module expansion encodes ancestry as dot-delimited identity segments.
    /// Keeping the comparison on the identity type prevents display labels or
    /// user attributes from being mistaken for graph identity, and requiring
    /// the delimiter keeps sibling prefixes such as `net` and `network`
    /// distinct.
    pub fn is_address_descendant_of(&self, ancestor: &Self) -> bool {
        self.0
            .strip_prefix(ancestor.as_str())
            .is_some_and(|suffix| suffix.starts_with('.'))
    }
}

impl From<&'static str> for ResourceIdentity {
    fn from(value: &'static str) -> Self {
        Self::new(value)
    }
}

impl TryFrom<String> for ResourceIdentity {
    type Error = ResourceIdentityError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() {
            Err(ResourceIdentityError::Empty)
        } else {
            Ok(Self(value))
        }
    }
}

impl std::fmt::Display for ResourceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ResourceIdentity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ResourceIdentity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::try_from(s).map_err(serde::de::Error::custom)
    }
}

/// Process-local identity for a resource whose persistent identity has not
/// been assigned yet.
///
/// The token deliberately has no public constructor, string projection,
/// `Display`, or serde implementation. It participates only in equality and
/// hashing while the resource remains in memory.
#[derive(Debug)]
struct PendingTokenMarker {
    _value: u8,
}

#[derive(Clone)]
pub struct PendingToken(Arc<PendingTokenMarker>);

impl PendingToken {
    fn new() -> Self {
        Self(Arc::new(PendingTokenMarker { _value: 0 }))
    }
}

impl PartialEq for PendingToken {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PendingToken {}

impl Hash for PendingToken {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

impl fmt::Debug for PendingToken {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("PendingToken")
    }
}

/// Whether a resource identity is still process-local or has been resolved to
/// its persistent value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ResourceIdentityState {
    Pending(PendingToken),
    Resolved(ResourceIdentity),
}

impl ResourceIdentityState {
    fn pending() -> Self {
        Self::Pending(PendingToken::new())
    }
}

impl Default for ResourceIdentityState {
    fn default() -> Self {
        Self::pending()
    }
}

impl Serialize for ResourceIdentityState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Pending(_) => Err(serde::ser::Error::custom(
                "pending resource identity cannot be serialized",
            )),
            Self::Resolved(identity) => identity.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ResourceIdentityState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ResourceIdentity::deserialize(deserializer).map(Self::Resolved)
    }
}

/// System-assigned key for one deposed generation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeposedKey(String);

impl DeposedKey {
    pub fn new_unique() -> Self {
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        Self(uuid[..12].to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DeposedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Unique identifier for a resource
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResourceId {
    /// Provider name (e.g., "aws", "awscc")
    pub provider: String,
    /// Resource type (e.g., "s3.Bucket", "ec2.Instance")
    pub resource_type: String,
    /// Resource identity state. Pending tokens are process-local and cannot be
    /// serialized.
    #[serde(default, alias = "name")]
    pub(crate) identity: ResourceIdentityState,
    /// Binding name of the provider instance this resource is routed
    /// to. `None` resolves to the kind's default instance.
    /// Hash/Eq include the field so two resources differing only in
    /// instance compare unequal (different infrastructure).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance: Option<String>,
}

impl ResourceId {
    pub fn pending(resource_type: impl Into<String>) -> Self {
        Self {
            provider: String::new(),
            resource_type: resource_type.into(),
            identity: ResourceIdentityState::pending(),
            provider_instance: None,
        }
    }

    pub fn with_identity(
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
    ) -> Self {
        Self {
            provider: String::new(),
            resource_type: resource_type.into(),
            identity: ResourceIdentityState::Resolved(identity.into()),
            provider_instance: None,
        }
    }

    /// Construct a `ResourceId` with explicit routing.
    ///
    /// `provider_instance` is the binding name of the routed provider
    /// instance — `None` resolves to the kind's default instance,
    /// `Some(name)` to a `let <name> = provider <kind> { ... }`
    /// declaration. Taking `Option<String>` here (instead of offering
    /// a sibling 3-arg constructor that silently sets `None`) forces
    /// every call site to consciously pick a routing target — the
    /// hidden default that caused carina#3038 is no longer expressible.
    pub fn pending_with_provider(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        provider_instance: Option<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            resource_type: resource_type.into(),
            identity: ResourceIdentityState::pending(),
            provider_instance,
        }
    }

    pub fn with_provider_identity(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
        provider_instance: Option<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            resource_type: resource_type.into(),
            identity: ResourceIdentityState::Resolved(identity.into()),
            provider_instance,
        }
    }

    pub fn identity_str(&self) -> Option<&str> {
        match &self.identity {
            ResourceIdentityState::Pending(_) => None,
            ResourceIdentityState::Resolved(identity) => Some(identity.as_str()),
        }
    }

    pub fn identity(&self) -> Option<&ResourceIdentity> {
        match &self.identity {
            ResourceIdentityState::Pending(_) => None,
            ResourceIdentityState::Resolved(identity) => Some(identity),
        }
    }

    pub fn identity_state(&self) -> &ResourceIdentityState {
        &self.identity
    }

    pub fn identity_display(&self) -> ResourceIdentityDisplay<'_> {
        ResourceIdentityDisplay(&self.identity)
    }

    pub fn set_identity(&mut self, identity: ResourceIdentity) {
        self.identity = ResourceIdentityState::Resolved(identity);
    }

    fn instantiate_pending(&self) -> Self {
        match &self.identity {
            ResourceIdentityState::Pending(_) => Self {
                provider: self.provider.clone(),
                resource_type: self.resource_type.clone(),
                identity: ResourceIdentityState::pending(),
                provider_instance: self.provider_instance.clone(),
            },
            ResourceIdentityState::Resolved(_) => self.clone(),
        }
    }

    fn instantiate_with_identity(&self, identity: ResourceIdentity) -> Self {
        Self {
            provider: self.provider.clone(),
            resource_type: self.resource_type.clone(),
            identity: ResourceIdentityState::Resolved(identity),
            provider_instance: self.provider_instance.clone(),
        }
    }

    /// Returns the display type including provider prefix if available
    pub fn display_type(&self) -> String {
        if self.provider.is_empty() {
            self.resource_type.clone()
        } else {
            format!("{}.{}", self.provider, self.resource_type)
        }
    }

    /// Borrow this id as a human-facing display value.
    ///
    /// Unlike the default `Display`, which renders the canonical dotted
    /// form (`provider.resource_type.identity`) used as a logical identifier
    /// for hashmap keys, binding fallbacks, and DSL syntax, this wrapper
    /// renders `provider.resource_type` and `identity` separated by a single
    /// space — making the type/address boundary visible to readers
    /// (carina-rs/carina#2572).
    ///
    /// Use this in progress UIs and human-readable plan/apply output;
    /// keep using `Display` for any context that round-trips through
    /// state files, lookup keys, or DSL.
    pub fn human(&self) -> ResourceIdDisplay<'_> {
        ResourceIdDisplay(self)
    }
}

/// Display-only projection of a resource identity state.
pub struct ResourceIdentityDisplay<'a>(&'a ResourceIdentityState);

impl Display for ResourceIdentityDisplay<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            ResourceIdentityState::Pending(_) => f.write_str("<pending>"),
            ResourceIdentityState::Resolved(identity) => identity.fmt(f),
        }
    }
}

/// Human-facing display wrapper for [`ResourceId`].
///
/// Construct with [`ResourceId::human`]; renders via `Display` as
/// `provider.resource_type<SPACE>identity` (or `resource_type<SPACE>identity`
/// when the provider segment is empty).
///
/// The wrapper exists as a distinct type, rather than as a second
/// inherent method that returns `String`, so the choice between
/// "human-readable display" and "canonical logical identifier" is
/// visible at every call site instead of being a string-formatting
/// convention. See carina-rs/carina#2572 for context.
pub struct ResourceIdDisplay<'a>(&'a ResourceId);

impl std::fmt::Display for ResourceIdDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = self.0;
        match id.provider.is_empty() {
            true => write!(f, "{} {}", id.resource_type, id.identity_display()),
            false => write!(
                f,
                "{}.{} {}",
                id.provider,
                id.resource_type,
                id.identity_display()
            ),
        }
    }
}

impl std::fmt::Display for ResourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.provider.is_empty() {
            true => write!(f, "{}.{}", self.resource_type, self.identity_display()),
            false => write!(
                f,
                "{}.{}.{}",
                self.provider,
                self.resource_type,
                self.identity_display()
            ),
        }
    }
}

/// A `ResourceId` whose identity has been resolved. Downstream consumers
/// (differ, scheduler, executor, state, provider) hold this type to
/// guarantee at compile time that every resource has an identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "ResourceId", into = "ResourceId")]
pub struct ResolvedResourceId(ResourceId);

impl ResolvedResourceId {
    pub fn with_identity(
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
    ) -> Self {
        Self(ResourceId::with_identity(resource_type, identity))
    }

    pub fn with_provider_identity(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
        provider_instance: Option<String>,
    ) -> Self {
        Self(ResourceId::with_provider_identity(
            provider,
            resource_type,
            identity,
            provider_instance,
        ))
    }

    /// Construct from a `ResourceId`, panicking if identity is pending.
    pub fn new(id: ResourceId) -> Self {
        assert!(
            matches!(id.identity_state(), ResourceIdentityState::Resolved(_)),
            "ResolvedResourceId requires identity"
        );
        Self(id)
    }

    /// Try to construct; returns `None` if identity is pending.
    pub fn try_new(id: ResourceId) -> Option<Self> {
        match id.identity_state() {
            ResourceIdentityState::Pending(_) => None,
            ResourceIdentityState::Resolved(_) => Some(Self(id)),
        }
    }

    /// Borrow the inner `ResourceId`.
    pub fn as_inner(&self) -> &ResourceId {
        &self.0
    }

    /// Consume and return the inner `ResourceId`.
    pub fn into_inner(self) -> ResourceId {
        self.0
    }

    /// The identity string (always present).
    pub fn identity_str(&self) -> &str {
        match self.0.identity_state() {
            ResourceIdentityState::Pending(_) => {
                unreachable!("ResolvedResourceId requires identity")
            }
            ResourceIdentityState::Resolved(identity) => identity.as_str(),
        }
    }

    /// The resolved identity (always present).
    pub fn identity(&self) -> &ResourceIdentity {
        match self.0.identity_state() {
            ResourceIdentityState::Pending(_) => {
                unreachable!("ResolvedResourceId requires identity")
            }
            ResourceIdentityState::Resolved(identity) => identity,
        }
    }

    pub(crate) fn binding_address(&self) -> AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(self.identity_str()))
    }

    pub fn display_type(&self) -> String {
        self.0.display_type()
    }

    pub fn human(&self) -> ResourceIdDisplay<'_> {
        self.0.human()
    }

    pub fn identity_display(&self) -> ResourceIdentityDisplay<'_> {
        self.0.identity_display()
    }

    pub fn provider(&self) -> &str {
        &self.0.provider
    }

    pub fn resource_type(&self) -> &str {
        &self.0.resource_type
    }

    pub fn provider_instance(&self) -> Option<&str> {
        self.0.provider_instance.as_deref()
    }

    pub(crate) fn instantiate_with_identity(&self, identity: ResourceIdentity) -> Self {
        Self(self.0.instantiate_with_identity(identity))
    }
}

impl Deref for ResolvedResourceId {
    type Target = ResourceId;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for ResolvedResourceId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<ResolvedResourceId> for ResourceId {
    fn from(r: ResolvedResourceId) -> Self {
        r.0
    }
}

impl TryFrom<ResourceId> for ResolvedResourceId {
    type Error = String;

    fn try_from(id: ResourceId) -> Result<Self, String> {
        Self::try_new(id).ok_or_else(|| "identity is required".to_string())
    }
}

impl PartialEq<ResourceId> for ResolvedResourceId {
    fn eq(&self, other: &ResourceId) -> bool {
        self.0 == *other
    }
}

impl PartialEq<ResolvedResourceId> for ResourceId {
    fn eq(&self, other: &ResolvedResourceId) -> bool {
        *self == other.0
    }
}

impl AsRef<ResourceId> for ResolvedResourceId {
    fn as_ref(&self) -> &ResourceId {
        self.as_inner()
    }
}

impl Borrow<ResourceId> for ResolvedResourceId {
    fn borrow(&self) -> &ResourceId {
        self.as_inner()
    }
}

/// A [`Resource`] whose identity has been resolved.
///
/// Downstream effect consumers hold this type to guarantee at compile
/// time that the wrapped resource has an identity. The inner field is
/// private so callers cannot bypass the constructor invariant:
///
/// ```compile_fail
/// use carina_core::resource::{ResolvedResource, Resource};
///
/// let resource = Resource::pending("test");
/// let _ = ResolvedResource(resource);
/// ```
///
/// ```compile_fail
/// use carina_core::resource::{ResolvedResource, Resource};
///
/// let resource = Resource::pending("test");
/// let _: ResolvedResource = resource.into();
/// ```
///
/// Resolved resources do not expose parser-phase dependency fields:
///
/// ```compile_fail,E0609
/// use carina_core::resource::ResolvedResource;
///
/// let resource: &ResolvedResource = unimplemented!();
/// let _ = &resource.as_inner().dependency_bindings;
/// ```
///
/// ```compile_fail,E0609
/// use carina_core::resource::ResolvedResource;
///
/// let resource: &ResolvedResource = unimplemented!();
/// let _ = &resource.as_inner().dependencies.value_bindings;
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S: Serialize + Clone, P: ValueKind + Serialize, Directives<AbsoluteBindingAddress, P>: Serialize",
    deserialize = "S: Deserialize<'de>, P: ValueKind + Deserialize<'de>, Directives<AbsoluteBindingAddress, P>: Deserialize<'de>"
))]
#[serde(
    try_from = "ResolvedResourceWire<S, P>",
    into = "ResolvedResourceWire<S, P>"
)]
pub struct ResolvedResource<S = ModuleSource, P: ValueKind = NoPlaceholder> {
    resource: Resource<S, P, AbsoluteBindingAddress, ()>,
    value_dependencies: ResolvedDependencies,
    explicit_dependencies: ResolvedDependencies,
    persisted_value_destroy_dependencies: StateDestroyDependencies,
    persisted_explicit_destroy_dependencies: StateDestroyDependencies,
    value_dependency_reads: ResolvedDependencyReads,
}

impl<S: PartialEq, P: ValueKind> crate::resource::DifferEq for ResolvedResource<S, P>
where
    Resource<S, P, AbsoluteBindingAddress, ()>: crate::resource::DifferEq,
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            resource: left_resource,
            value_dependencies: left_value_dependencies,
            explicit_dependencies: left_explicit_dependencies,
            persisted_value_destroy_dependencies: left_persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies: left_persisted_explicit_destroy_dependencies,
            value_dependency_reads: left_value_dependency_reads,
        } = self;
        let Self {
            resource: right_resource,
            value_dependencies: right_value_dependencies,
            explicit_dependencies: right_explicit_dependencies,
            persisted_value_destroy_dependencies: right_persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies: right_persisted_explicit_destroy_dependencies,
            value_dependency_reads: right_value_dependency_reads,
        } = other;
        crate::resource::DifferEq::differ_eq(left_resource, right_resource)
            && left_value_dependencies == right_value_dependencies
            && left_explicit_dependencies == right_explicit_dependencies
            && left_persisted_value_destroy_dependencies
                == right_persisted_value_destroy_dependencies
            && left_persisted_explicit_destroy_dependencies
                == right_persisted_explicit_destroy_dependencies
            && left_value_dependency_reads == right_value_dependency_reads
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S: Serialize, P: ValueKind + Serialize, Directives<AbsoluteBindingAddress, P>: Serialize",
    deserialize = "S: Deserialize<'de>, P: ValueKind + Deserialize<'de>, Directives<AbsoluteBindingAddress, P>: Deserialize<'de>"
))]
#[serde(from = "SchemaUnresolvedResource<S, P>")]
struct ResolvedResourceWire<S, P: ValueKind> {
    #[serde(flatten)]
    resource: Resource<S, P, AbsoluteBindingAddress, ()>,
    #[serde(default, skip_serializing_if = "ResolvedDependencies::is_empty")]
    value_dependencies: ResolvedDependencies,
    #[serde(default, skip_serializing_if = "ResolvedDependencies::is_empty")]
    explicit_dependencies: ResolvedDependencies,
    #[serde(
        default,
        skip_serializing_if = "PersistedDestroyDependencies::is_empty",
        deserialize_with = "deserialize_persisted_destroy_dependencies"
    )]
    persisted_value_destroy_dependencies: PersistedDestroyDependencies,
    #[serde(
        default,
        skip_serializing_if = "PersistedDestroyDependencies::is_empty",
        deserialize_with = "deserialize_persisted_destroy_dependencies"
    )]
    persisted_explicit_destroy_dependencies: PersistedDestroyDependencies,
    #[serde(default, skip_serializing_if = "ResolvedDependencyReads::is_empty")]
    value_dependency_reads: ResolvedDependencyReads,
}

/// Saved-plan resource whose identity and dependencies are resolved but whose
/// authored `ignore_changes` paths still await fingerprint-checked schemas.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S: Serialize, P: ValueKind + Serialize, Directives<AbsoluteBindingAddress, P>: Serialize",
    deserialize = "S: Deserialize<'de>, P: ValueKind + Deserialize<'de>, Directives<AbsoluteBindingAddress, P>: Deserialize<'de>"
))]
#[serde(from = "ResourceWithDependenciesWire<S, P>")]
pub struct SchemaUnresolvedResource<S = SavedModuleSource, P: ValueKind = NoPlaceholder> {
    #[serde(flatten)]
    resource: Resource<S, P, AbsoluteBindingAddress, ()>,
    #[serde(default, skip_serializing_if = "ResolvedDependencies::is_empty")]
    value_dependencies: ResolvedDependencies,
    #[serde(default, skip_serializing_if = "ResolvedDependencies::is_empty")]
    explicit_dependencies: ResolvedDependencies,
    #[serde(
        default,
        skip_serializing_if = "PersistedDestroyDependencies::is_empty",
        deserialize_with = "deserialize_persisted_destroy_dependencies"
    )]
    persisted_value_destroy_dependencies: PersistedDestroyDependencies,
    #[serde(
        default,
        skip_serializing_if = "PersistedDestroyDependencies::is_empty",
        deserialize_with = "deserialize_persisted_destroy_dependencies"
    )]
    persisted_explicit_destroy_dependencies: PersistedDestroyDependencies,
    #[serde(default, skip_serializing_if = "ResolvedDependencyReads::is_empty")]
    value_dependency_reads: ResolvedDependencyReads,
}

/// Decode resource fields directly so serde's caller can retain their paths.
/// A flattened Resource buffers its fields before decoding them, which loses
/// locations such as `Create.binding` when a checked address rejects a value.
#[derive(Deserialize)]
#[serde(bound(
    deserialize = "S: Deserialize<'de>, P: ValueKind + Deserialize<'de>, Directives<AbsoluteBindingAddress, P>: Deserialize<'de>"
))]
struct ResourceWithDependenciesWire<S, P: ValueKind> {
    id: ResourceId,
    attributes: IndexMap<String, Value<P>>,
    #[serde(default)]
    directives: Directives<AbsoluteBindingAddress, P>,
    #[serde(default)]
    prefixes: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    binding: Option<AbsoluteBindingAddress>,
    dependencies: (),
    #[serde(default)]
    module_source: Option<S>,
    #[serde(default)]
    default_tag_keys: DefaultTagKeys,
    #[serde(default)]
    loop_provenance: LoopProvenance,
    #[serde(default)]
    value_dependencies: ResolvedDependencies,
    #[serde(default)]
    explicit_dependencies: ResolvedDependencies,
    #[serde(
        default,
        deserialize_with = "deserialize_persisted_destroy_dependencies"
    )]
    persisted_value_destroy_dependencies: PersistedDestroyDependencies,
    #[serde(
        default,
        deserialize_with = "deserialize_persisted_destroy_dependencies"
    )]
    persisted_explicit_destroy_dependencies: PersistedDestroyDependencies,
    #[serde(default)]
    value_dependency_reads: ResolvedDependencyReads,
}

impl<S, P: ValueKind> From<ResourceWithDependenciesWire<S, P>> for SchemaUnresolvedResource<S, P> {
    fn from(wire: ResourceWithDependenciesWire<S, P>) -> Self {
        let ResourceWithDependenciesWire {
            id,
            attributes,
            directives,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
            value_dependency_reads,
        } = wire;
        Self {
            resource: Resource {
                id,
                attributes,
                directives,
                resolved_ignore_changes: ResolvedIgnoreChanges::default(),
                prefixes,
                binding,
                dependencies,
                module_source,
                default_tag_keys,
                loop_provenance,
                quoted_string_attrs: HashSet::new(),
                authored_slots: Default::default(),
                declaration: Default::default(),
            },
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
            value_dependency_reads,
        }
    }
}

impl<S, P: ValueKind> From<SchemaUnresolvedResource<S, P>> for ResolvedResourceWire<S, P> {
    fn from(resource: SchemaUnresolvedResource<S, P>) -> Self {
        let SchemaUnresolvedResource {
            resource,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
            value_dependency_reads,
        } = resource;
        Self {
            resource,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
            value_dependency_reads,
        }
    }
}

impl<S, P: ValueKind> From<ResolvedResource<S, P>> for SchemaUnresolvedResource<S, P> {
    fn from(resource: ResolvedResource<S, P>) -> Self {
        let (
            resource,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
            value_dependency_reads,
        ) = resource.into_parts();
        Self {
            resource,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies: persisted_value_destroy_dependencies
                .to_persisted(),
            persisted_explicit_destroy_dependencies: persisted_explicit_destroy_dependencies
                .to_persisted(),
            value_dependency_reads,
        }
    }
}

impl<S, P: ValueKind> SchemaUnresolvedResource<S, P> {
    pub fn id(&self) -> &ResourceId {
        &self.resource.id
    }

    /// Borrow the saved-plan payload without weakening the fact that its
    /// dependency addresses are already resolved.
    pub fn as_resource(&self) -> &Resource<S, P, AbsoluteBindingAddress, ()> {
        &self.resource
    }

    pub fn value_dependencies(&self) -> &ResolvedDependencies {
        &self.value_dependencies
    }
    pub fn explicit_dependencies(&self) -> &ResolvedDependencies {
        &self.explicit_dependencies
    }

    pub fn resolve_with_schemas(
        mut self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<ResolvedResource<S, P>, ResolvedResourceError> {
        if matches!(
            self.resource.id.identity_state(),
            ResourceIdentityState::Pending(_)
        ) {
            return Err(PendingResourceIdentityError::new(self.resource.id.clone()).into());
        }
        resolve_resource_ignore_changes(&mut self.resource, registry)?;
        Ok(ResolvedResource::from_resolved_parts_with_reads(
            self.resource,
            self.value_dependencies,
            self.explicit_dependencies,
            self.value_dependency_reads,
        )
        .with_persisted_destroy_dependencies(
            StateDestroyDependencies::without_recorded_kinds(
                self.persisted_value_destroy_dependencies,
            ),
            StateDestroyDependencies::without_recorded_kinds(
                self.persisted_explicit_destroy_dependencies,
            ),
        ))
    }
}

pub type SavedResolvedResource<P = NoPlaceholder> = ResolvedResource<SavedModuleSource, P>;

impl<P: ValueKind> From<ResolvedResource<ModuleSource, P>> for SavedResolvedResource<P> {
    fn from(resource: ResolvedResource<ModuleSource, P>) -> Self {
        let (
            resource,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
            value_dependency_reads,
        ) = resource.into_parts();
        Self::from_resolved_parts_with_reads(
            resource.into(),
            value_dependencies,
            explicit_dependencies,
            value_dependency_reads,
        )
        .with_persisted_destroy_dependencies(
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
        )
    }
}

/// A resource reached a resolved-only pipeline boundary before its identity
/// was assigned.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("resource '{id}' still has a pending identity")]
pub struct PendingResourceIdentityError {
    id: ResourceId,
}

impl PendingResourceIdentityError {
    pub fn new(id: ResourceId) -> Self {
        Self { id }
    }
}

/// A resource could not enter the schema-resolved planning boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedResourceError {
    Replacement(crate::plan::CreateBeforeDestroyError),
    PendingIdentity(PendingResourceIdentityError),
    MissingSchema {
        id: ResourceId,
    },
    InvalidIgnoreChanges {
        id: ResourceId,
        errors: Vec<IgnoreChangeError>,
    },
}

impl Display for ResolvedResourceError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::PendingIdentity(error) => Display::fmt(error, formatter),
            Self::Replacement(error) => Display::fmt(error, formatter),
            Self::MissingSchema { id } => write!(
                formatter,
                "resource '{id}' has ignore_changes paths but no managed resource schema"
            ),
            Self::InvalidIgnoreChanges { id, errors } => {
                write!(formatter, "resource '{id}': ")?;
                for (index, error) in errors.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str("; ")?;
                    }
                    Display::fmt(error, formatter)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ResolvedResourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PendingIdentity(error) => Some(error),
            Self::Replacement(error) => Some(error),
            Self::MissingSchema { .. } | Self::InvalidIgnoreChanges { .. } => None,
        }
    }
}

impl From<PendingResourceIdentityError> for ResolvedResourceError {
    fn from(error: PendingResourceIdentityError) -> Self {
        Self::PendingIdentity(error)
    }
}

/// Re-resolve authored resource directives that depend on the provider schema.
///
/// Deferred anonymous-loop templates intentionally still have pending identities
/// when a saved plan is loaded. Their directives must nevertheless be checked
/// against the fingerprint-validated schemas before apply; identity validation
/// remains the responsibility of [`ResolvedResource::resolve_with_schemas`]
/// after the template has been materialized.
pub(crate) fn resolve_resource_ignore_changes<S, P: ValueKind, B: BindingAddress, D>(
    resource: &mut Resource<S, P, B, D>,
    registry: &crate::schema::SchemaRegistry,
) -> Result<(), ResolvedResourceError> {
    let ignore_changes = if resource.directives.ignore_changes.is_empty() {
        ResolvedIgnoreChanges::default()
    } else {
        let schema =
            registry
                .get_for(&*resource)
                .ok_or_else(|| ResolvedResourceError::MissingSchema {
                    id: resource.id.clone(),
                })?;
        resolve_ignore_changes(resource, &schema).map_err(|errors| {
            ResolvedResourceError::InvalidIgnoreChanges {
                id: resource.id.clone(),
                errors,
            }
        })?
    };
    resource.resolved_ignore_changes = ignore_changes;
    Ok(())
}

impl<S> ResolvedResource<S> {
    #[cfg(any(test, feature = "test-utils"))]
    pub fn collect_resolved(
        resources: impl IntoIterator<Item = Resource<S>>,
    ) -> Result<Vec<Self>, crate::resolved_graph::ExpandedGraphResolutionError> {
        let resources = resources.into_iter().collect::<Vec<_>>();
        let index = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&resources)?;
        resources
            .into_iter()
            .map(|resource| index.resolve_resource(resource, &crate::schema::SchemaRegistry::new()))
            .collect()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn resolve_raw_fixture(
        resource: Resource<S>,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<Self, crate::resolved_graph::ExpandedGraphResolutionError> {
        let index = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(
            std::slice::from_ref(&resource),
        )?;
        index.resolve_resource(resource, schemas)
    }
}

impl ResolvedResource {
    /// Construct a resource from an already-resolved id.
    pub fn from_id(id: ResolvedResourceId) -> Self {
        Self::new(Resource::from_id(id.into_inner()).with_dependency_phase(()))
    }
}

impl<S, P: ValueKind> ResolvedResource<S, P> {
    /// Construct from an already schema-resolved [`Resource`].
    ///
    /// Panics if identity is pending or authored `ignore_changes` paths do not
    /// match the attached resolved metadata. Raw DSL and saved-plan resources
    /// must enter through [`Self::resolve_with_schemas`] instead.
    pub fn new(resource: Resource<S, P, AbsoluteBindingAddress, ()>) -> Self {
        assert!(
            matches!(
                resource.id.identity_state(),
                ResourceIdentityState::Resolved(_)
            ),
            "ResolvedResource requires identity"
        );
        assert!(
            resolved_ignore_changes_match(&resource),
            "ResolvedResource with ignore_changes requires schema resolution"
        );
        Self {
            resource,
            value_dependencies: ResolvedDependencies::default(),
            explicit_dependencies: ResolvedDependencies::default(),
            persisted_value_destroy_dependencies: StateDestroyDependencies::default(),
            persisted_explicit_destroy_dependencies: StateDestroyDependencies::default(),
            value_dependency_reads: ResolvedDependencyReads::default(),
        }
    }

    /// Construct the post-expansion form after every dependency operand has
    /// been resolved to a complete resource address.
    #[cfg(test)]
    pub(crate) fn from_resolved_parts(
        resource: Resource<S, P, AbsoluteBindingAddress, ()>,
        value_dependencies: ResolvedDependencies,
        explicit_dependencies: ResolvedDependencies,
    ) -> Self {
        crate::test_utils::resolved_resource_from_parts(
            resource,
            value_dependencies,
            explicit_dependencies,
        )
    }

    pub(crate) fn from_resolved_parts_with_reads(
        resource: Resource<S, P, AbsoluteBindingAddress, ()>,
        value_dependencies: ResolvedDependencies,
        explicit_dependencies: ResolvedDependencies,
        value_dependency_reads: ResolvedDependencyReads,
    ) -> Self {
        assert!(
            matches!(
                resource.id.identity_state(),
                ResourceIdentityState::Resolved(_)
            ),
            "ResolvedResource requires identity"
        );
        assert!(
            resolved_ignore_changes_match(&resource),
            "ResolvedResource with ignore_changes requires schema resolution"
        );
        Self {
            resource,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies: StateDestroyDependencies::default(),
            persisted_explicit_destroy_dependencies: StateDestroyDependencies::default(),
            value_dependency_reads,
        }
    }

    pub(crate) fn with_persisted_destroy_dependencies(
        mut self,
        value_dependencies: StateDestroyDependencies,
        explicit_dependencies: StateDestroyDependencies,
    ) -> Self {
        self.persisted_value_destroy_dependencies = value_dependencies;
        self.persisted_explicit_destroy_dependencies = explicit_dependencies;
        self
    }

    /// Restore the address-only saved projection. Its state provenance is
    /// always NotRecorded: the saved format cannot prove dependency kinds.
    pub fn with_saved_destroy_dependencies(
        self,
        value_dependencies: PersistedDestroyDependencies,
        explicit_dependencies: PersistedDestroyDependencies,
    ) -> Self {
        self.with_persisted_destroy_dependencies(
            StateDestroyDependencies::without_recorded_kinds(value_dependencies),
            StateDestroyDependencies::without_recorded_kinds(explicit_dependencies),
        )
    }

    /// Try to construct; returns `None` if identity is pending.
    pub fn try_new(resource: Resource<S, P, AbsoluteBindingAddress, ()>) -> Option<Self> {
        match resource.id.identity_state() {
            ResourceIdentityState::Pending(_) => None,
            ResourceIdentityState::Resolved(_) => Some(Self::new(resource)),
        }
    }

    /// Convert a whole resource collection at the pipeline boundary where
    /// identity assignment is complete.
    /// Convert resources at the planning boundary and resolve every authored
    /// ignore path against its managed resource schema.
    pub fn collect_resolved_with_schemas(
        resources: impl IntoIterator<Item = Resource<S, P, AbsoluteBindingAddress, ()>>,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<Vec<Self>, ResolvedResourceError> {
        resources
            .into_iter()
            .map(|resource| Self::resolve_with_schemas(resource, registry))
            .collect()
    }

    pub fn resolve_with_schemas(
        mut resource: Resource<S, P, AbsoluteBindingAddress, ()>,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<Self, ResolvedResourceError> {
        if matches!(
            resource.id.identity_state(),
            ResourceIdentityState::Pending(_)
        ) {
            return Err(PendingResourceIdentityError {
                id: resource.id.clone(),
            }
            .into());
        }
        resolve_resource_ignore_changes(&mut resource, registry)?;
        Ok(Self::new(resource))
    }

    /// Borrow the inner [`Resource`].
    pub fn as_inner(&self) -> &Resource<S, P, AbsoluteBindingAddress, ()> {
        &self.resource
    }

    /// Borrow the underlying resource for provider-boundary consumers.
    pub fn as_resource(&self) -> &Resource<S, P, AbsoluteBindingAddress, ()> {
        self.as_inner()
    }

    /// Consume and return the inner [`Resource`].
    pub fn into_inner(self) -> Resource<S, P, AbsoluteBindingAddress, ()> {
        self.resource
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        Resource<S, P, AbsoluteBindingAddress, ()>,
        ResolvedDependencies,
        ResolvedDependencies,
        StateDestroyDependencies,
        StateDestroyDependencies,
        ResolvedDependencyReads,
    ) {
        (
            self.resource,
            self.value_dependencies,
            self.explicit_dependencies,
            self.persisted_value_destroy_dependencies,
            self.persisted_explicit_destroy_dependencies,
            self.value_dependency_reads,
        )
    }

    /// Replace only the value-bearing resource payload while preserving the
    /// already-resolved graph metadata. Used by redaction and rehydration,
    /// which may rewrite attributes but must not discard dependency edges.
    pub fn replace_inner<Q: ValueKind>(
        &self,
        resource: Resource<S, Q, AbsoluteBindingAddress, ()>,
    ) -> ResolvedResource<S, Q> {
        assert_eq!(
            resource.id, self.resource.id,
            "replacing a resolved resource cannot change its address"
        );
        ResolvedResource::from_resolved_parts_with_reads(
            resource,
            self.value_dependencies.clone(),
            self.explicit_dependencies.clone(),
            self.value_dependency_reads.clone(),
        )
        .with_persisted_destroy_dependencies(
            self.persisted_value_destroy_dependencies.clone(),
            self.persisted_explicit_destroy_dependencies.clone(),
        )
    }

    pub fn value_dependencies(&self) -> &ResolvedDependencies {
        &self.value_dependencies
    }

    pub fn explicit_dependencies(&self) -> &ResolvedDependencies {
        &self.explicit_dependencies
    }

    pub fn persisted_value_destroy_dependencies(&self) -> PersistedDestroyDependencies {
        self.persisted_value_destroy_dependencies.to_persisted()
    }

    pub fn state_value_destroy_dependencies(&self) -> &StateDestroyDependencies {
        &self.persisted_value_destroy_dependencies
    }

    pub fn persisted_explicit_destroy_dependencies(&self) -> PersistedDestroyDependencies {
        self.persisted_explicit_destroy_dependencies.to_persisted()
    }

    pub fn state_explicit_destroy_dependencies(&self) -> &StateDestroyDependencies {
        &self.persisted_explicit_destroy_dependencies
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn persisted_destroy_dependencies(&self) -> StateDestroyDependencies {
        let mut dependencies = self.persisted_value_destroy_dependencies.clone();
        dependencies.extend_projected(&self.persisted_explicit_destroy_dependencies);
        dependencies
    }

    pub(crate) fn known_dependency_reads(
        &self,
        dependency: &ResolvedResourceId,
    ) -> Option<&BTreeSet<String>> {
        if self.explicit_dependencies.contains(dependency) {
            return None;
        }
        self.value_dependency_reads.known_attributes(dependency)
    }

    pub(crate) fn is_through_wait_only(&self, dependency: &ResolvedResourceId) -> bool {
        !self.explicit_dependencies.contains(dependency)
            && self.value_dependency_reads.is_through_wait_only(dependency)
    }

    pub(crate) fn referencing_attributes(
        &self,
        dependency: &ResolvedResourceId,
    ) -> impl Iterator<Item = (&str, &str)> {
        self.value_dependency_reads
            .referencing_attributes(dependency)
    }

    pub fn all_dependencies(&self) -> impl Iterator<Item = &ResolvedResourceId> {
        self.value_dependencies
            .iter()
            .chain(self.explicit_dependencies.iter())
    }

    pub fn identity(&self) -> &ResourceIdentity {
        match self.resource.id.identity_state() {
            ResourceIdentityState::Pending(_) => {
                unreachable!("ResolvedResource requires identity")
            }
            ResourceIdentityState::Resolved(identity) => identity,
        }
    }

    pub fn identity_str(&self) -> &str {
        self.identity().as_str()
    }

    pub fn resolved_id(&self) -> ResolvedResourceId {
        ResolvedResourceId(self.resource.id.clone())
    }

    pub fn ignore_changes(&self) -> &ResolvedIgnoreChanges {
        &self.resource.resolved_ignore_changes
    }

    /// Set an attribute without weakening the resolved-identity invariant.
    pub fn set_attr(&mut self, key: impl Into<String>, value: Value<P>) {
        self.resource.attributes.insert(key.into(), value);
    }
}

impl<S, P: ValueKind> Deref for ResolvedResource<S, P> {
    type Target = Resource<S, P, AbsoluteBindingAddress, ()>;

    fn deref(&self) -> &Self::Target {
        &self.resource
    }
}

impl<S, P: ValueKind> From<ResolvedResource<S, P>> for Resource<S, P, AbsoluteBindingAddress, ()> {
    fn from(resource: ResolvedResource<S, P>) -> Self {
        resource.resource
    }
}

impl<S, P: ValueKind> TryFrom<Resource<S, P, AbsoluteBindingAddress, ()>>
    for ResolvedResource<S, P>
{
    type Error = String;

    fn try_from(resource: Resource<S, P, AbsoluteBindingAddress, ()>) -> Result<Self, Self::Error> {
        if !resolved_ignore_changes_match(&resource) {
            return Err("ignore_changes requires schema resolution".to_string());
        }
        Self::try_new(resource).ok_or_else(|| "identity is required".to_string())
    }
}

impl<S, P: ValueKind> TryFrom<ResolvedResourceWire<S, P>> for ResolvedResource<S, P> {
    type Error = String;

    fn try_from(wire: ResolvedResourceWire<S, P>) -> Result<Self, Self::Error> {
        if !resolved_ignore_changes_match(&wire.resource) {
            return Err("ignore_changes requires schema resolution".to_string());
        }
        if matches!(
            wire.resource.id.identity_state(),
            ResourceIdentityState::Pending(_)
        ) {
            return Err("identity is required".to_string());
        }
        Ok(Self {
            resource: wire.resource,
            value_dependencies: wire.value_dependencies,
            explicit_dependencies: wire.explicit_dependencies,
            persisted_value_destroy_dependencies: StateDestroyDependencies::without_recorded_kinds(
                wire.persisted_value_destroy_dependencies,
            ),
            persisted_explicit_destroy_dependencies:
                StateDestroyDependencies::without_recorded_kinds(
                    wire.persisted_explicit_destroy_dependencies,
                ),
            value_dependency_reads: wire.value_dependency_reads,
        })
    }
}

impl<S, P: ValueKind> From<ResolvedResource<S, P>> for ResolvedResourceWire<S, P> {
    fn from(resource: ResolvedResource<S, P>) -> Self {
        Self {
            resource: resource.resource,
            value_dependencies: resource.value_dependencies,
            explicit_dependencies: resource.explicit_dependencies,
            persisted_value_destroy_dependencies: resource
                .persisted_value_destroy_dependencies
                .to_persisted(),
            persisted_explicit_destroy_dependencies: resource
                .persisted_explicit_destroy_dependencies
                .to_persisted(),
            value_dependency_reads: resource.value_dependency_reads,
        }
    }
}

fn resolved_ignore_changes_match<S, P: ValueKind, D>(
    resource: &Resource<S, P, AbsoluteBindingAddress, D>,
) -> bool {
    let authored = resource
        .directives
        .ignore_changes
        .iter()
        .collect::<HashSet<_>>();
    if authored.len() != resource.directives.ignore_changes.len() {
        return false;
    }
    let resolved = resource
        .resolved_ignore_changes
        .iter()
        .map(ResolvedIgnorePath::authored)
        .collect::<HashSet<_>>();
    authored == resolved
}

impl<S, P: ValueKind> AsRef<Resource<S, P, AbsoluteBindingAddress, ()>> for ResolvedResource<S, P> {
    fn as_ref(&self) -> &Resource<S, P, AbsoluteBindingAddress, ()> {
        self.as_inner()
    }
}

/// A `[index]` subscript appended to an `AccessPath`'s field chain.
///
/// `binding.field[0]` and `binding.field['k']` parse into the same
/// `binding` + `attribute` + `field_path` as `binding.field`, plus a
/// trailing `Subscript` capturing the `[…]` form. Distinguishing
/// integer from string at this layer lets cross-directory shape checks
/// reject `[0]` against a `map(_)` export and `["k"]` against a
/// `list(_)` export with type-aware diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
// `index_kind` (not `kind`) so the tag cannot collide with the
// `PathSegment` discriminator when a `Subscript` is `#[serde(flatten)]`-ed
// into a `PathSegment::Subscript` (carina#3025).
#[serde(tag = "index_kind", rename_all = "snake_case")]
pub enum Subscript {
    /// Integer subscript: `[0]`. Valid against `list(_)` exports.
    Int { index: i64 },
    /// String subscript: `['k']`. Valid against `map(_)` exports.
    Str { key: ValueString },
}

impl Subscript {
    /// Append this subscript to `out` in canonical source form: `[0]` or
    /// `['k']`. String keys use the same literal encoder as `carina fmt`.
    /// The enclosing payload or diagnostic scope controls secret visibility.
    pub fn append_to_dot_string(&self, out: &mut String) {
        use std::fmt::Write as _;
        match self {
            Subscript::Int { index } => {
                let _ = write!(out, "[{}]", index);
            }
            Subscript::Str { key } => {
                let _ = write!(out, "[{}]", display_string_literal(key.expose_plaintext()));
            }
        }
    }

    /// Append the runtime path spelling for evaluation, identity, serialization,
    /// and provider transport. [`Self::append_to_dot_string`] uses the canonical
    /// DSL literal encoder instead; neither method controls secret visibility.
    pub fn append_to_plaintext_dot_string(&self, out: &mut String) {
        use std::fmt::Write as _;
        match self {
            Subscript::Int { index } => {
                let _ = write!(out, "[{index}]");
            }
            Subscript::Str { key } => {
                let _ = write!(out, "[{:?}]", key.expose_plaintext());
            }
        }
    }
}

/// One step along an [`AccessPath`] past its `binding.attribute` head.
///
/// A path is an ordered sequence of `PathSegment`s; the grammar can
/// produce any mix of `.field` and `[index]` continuations at any
/// depth (e.g. `cert.foo[0].bar[1].baz`). carina#3025.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PathSegment {
    /// A `.field` continuation.
    Field { name: String },
    /// A `[index]` / `['key']` subscript.
    Subscript {
        #[serde(flatten)]
        index: Subscript,
    },
}

impl PathSegment {
    /// Append this segment in DSL source form (`.field`, `[0]`, or
    /// `['key']`).
    pub fn append_to_dot_string(&self, out: &mut String) {
        match self {
            Self::Field { name } => {
                out.push('.');
                out.push_str(name);
            }
            Self::Subscript { index } => index.append_to_dot_string(out),
        }
    }

    /// Return this segment in DSL source form.
    pub fn to_dot_string(&self) -> String {
        let mut out = String::new();
        self.append_to_dot_string(&mut out);
        out
    }

    /// Return this segment in the runtime spelling used by identity and hashing.
    pub(crate) fn to_plaintext_dot_string(&self) -> String {
        let mut out = String::new();
        match self {
            Self::Field { name } => {
                out.push('.');
                out.push_str(name);
            }
            Self::Subscript { index } => index.append_to_plaintext_dot_string(&mut out),
        }
        out
    }
}

impl std::fmt::Display for PathSegment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_dot_string())
    }
}

/// A typed access path representing a `ResourceRef` target.
///
/// The path always carries a binding name and an attribute name; the
/// remainder of the chain is an ordered `Vec<PathSegment>` that
/// captures the source-form mix of `.field` and `[index]`
/// continuations at any depth (carina#3025). Pre-attribute index
/// access (e.g. `binding[0].x`) is still folded into the binding name
/// string by the parser as before.
///
/// The "binding + attribute is mandatory" invariant is enforced by the
/// type system — there is no way to construct an `AccessPath` without
/// both.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AccessPath<B: BindingAddress = AbsoluteBindingAddress> {
    binding: B,
    attribute: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    segments: Vec<PathSegment>,
    #[serde(skip, default)]
    reference: crate::parser::ReferenceProvenance,
}

pub type AuthoredAccessPath = AccessPath<RelativeBindingName>;
pub type ExpandedAccessPath = AccessPath<AbsoluteBindingAddress>;

impl AccessPath<RelativeBindingName> {
    /// Create an `AccessPath` referring to a top-level attribute of a binding.
    ///
    /// `attribute` must be non-empty. A bare-binding reference (no
    /// `.attr`) is represented by [`Value::BindingRef`], not by an
    /// `AccessPath` with an empty attribute.
    pub fn new(binding: impl Into<RelativeBindingName>, attribute: impl Into<String>) -> Self {
        Self::with_segments(binding, attribute, Vec::new())
    }

    /// Create an `AccessPath` with a nested field path (e.g.,
    /// `web.network.vpc_id`). Equivalent to a path whose every segment
    /// after `attribute` is a `Field`.
    ///
    /// `attribute` must be non-empty. See [`AccessPath::new`].
    pub fn with_fields(
        binding: impl Into<RelativeBindingName>,
        attribute: impl Into<String>,
        field_path: Vec<String>,
    ) -> Self {
        let segments = field_path
            .into_iter()
            .map(|name| PathSegment::Field { name })
            .collect();
        Self::with_segments(binding, attribute, segments)
    }

    /// Create an `AccessPath` with both a field chain and trailing
    /// `[index]` subscripts. Used by the parser when source contains
    /// `binding.field[idx]` or `binding.field.subfield[idx]…`.
    ///
    /// `attribute` must be non-empty. See [`AccessPath::new`].
    pub fn with_fields_and_subscripts(
        binding: impl Into<RelativeBindingName>,
        attribute: impl Into<String>,
        field_path: Vec<String>,
        subscripts: Vec<Subscript>,
    ) -> Self {
        let mut segments: Vec<PathSegment> =
            Vec::with_capacity(field_path.len() + subscripts.len());
        segments.extend(
            field_path
                .into_iter()
                .map(|name| PathSegment::Field { name }),
        );
        segments.extend(
            subscripts
                .into_iter()
                .map(|index| PathSegment::Subscript { index }),
        );
        Self::with_segments(binding, attribute, segments)
    }

    /// Create an `AccessPath` from an explicit segment list — the
    /// canonical form. Used by the parser when source contains any
    /// mix of `.field` and `[index]` continuations
    /// (`cert.foo[0].bar`, `a.b.c[0]["k"].d`, …). carina#3025.
    ///
    /// `attribute` must be non-empty. See [`AccessPath::new`].
    pub fn with_segments(
        binding: impl Into<RelativeBindingName>,
        attribute: impl Into<String>,
        segments: Vec<PathSegment>,
    ) -> Self {
        Self::from_binding(binding.into(), attribute, segments)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn resolve_root(self, scope: &RootScope) -> AccessPath<AbsoluteBindingAddress> {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    #[cfg(feature = "test-utils")]
    pub fn resolve_root_for_test(self) -> AccessPath<AbsoluteBindingAddress> {
        self.resolve_root(&RootScope::new())
    }

    pub fn resolve_module(self, scope: &ModuleInstanceScope) -> AccessPath<AbsoluteBindingAddress> {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> AccessPath<AbsoluteBindingAddress> {
        self.map_bindings(resolve)
    }
}

#[cfg(test)]
impl AccessPath<AbsoluteBindingAddress> {
    pub fn root(binding: impl Into<String>, attribute: impl Into<String>) -> Self {
        AccessPath::<RelativeBindingName>::new(RelativeBindingName::new(binding.into()), attribute)
            .resolve_root(&RootScope::new())
    }

    pub fn root_with_fields(
        binding: impl Into<String>,
        attribute: impl Into<String>,
        field_path: Vec<String>,
    ) -> Self {
        AccessPath::<RelativeBindingName>::with_fields(
            RelativeBindingName::new(binding.into()),
            attribute,
            field_path,
        )
        .resolve_root(&RootScope::new())
    }

    pub fn root_with_fields_and_subscripts(
        binding: impl Into<String>,
        attribute: impl Into<String>,
        field_path: Vec<String>,
        subscripts: Vec<Subscript>,
    ) -> Self {
        AccessPath::<RelativeBindingName>::with_fields_and_subscripts(
            RelativeBindingName::new(binding.into()),
            attribute,
            field_path,
            subscripts,
        )
        .resolve_root(&RootScope::new())
    }

    pub fn root_with_segments(
        binding: impl Into<String>,
        attribute: impl Into<String>,
        segments: Vec<PathSegment>,
    ) -> Self {
        AccessPath::<RelativeBindingName>::with_segments(
            RelativeBindingName::new(binding.into()),
            attribute,
            segments,
        )
        .resolve_root(&RootScope::new())
    }
}

impl<B: BindingAddress> AccessPath<B> {
    pub(crate) fn from_binding(
        binding: B,
        attribute: impl Into<String>,
        segments: Vec<PathSegment>,
    ) -> Self {
        let attribute = attribute.into();
        assert!(
            !attribute.is_empty(),
            "AccessPath::with_segments with empty attribute for binding {:?}; \
             use Value::BindingRef instead (#2847)",
            binding
        );
        Self {
            binding,
            attribute,
            segments,
            reference: Default::default(),
        }
    }

    pub(crate) fn map_bindings<T: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> T,
    ) -> AccessPath<T> {
        let Self {
            binding,
            attribute,
            segments,
            reference,
        } = self;
        AccessPath {
            binding: map(binding),
            attribute,
            segments,
            reference,
        }
    }

    pub(crate) fn reference_locations_shared(
        &self,
    ) -> Option<&std::sync::Arc<crate::parser::ReferenceLocations>> {
        self.reference.shared_locations()
    }
    pub(crate) fn reference_locations(&self) -> Option<&crate::parser::ReferenceLocations> {
        self.reference.locations()
    }
    pub(crate) fn set_reference_locations(&mut self, locations: crate::parser::ReferenceLocations) {
        self.reference = crate::parser::ReferenceProvenance::from_locations(locations);
    }

    /// Return this reference path with one more postfix access step.
    ///
    /// Reference-rooted postfix syntax is normalized through this method so
    /// `(resource.attr)[0].field` has exactly the same representation as the
    /// direct `resource.attr[0].field` spelling.
    pub(crate) fn with_appended_segment(mut self, segment: PathSegment) -> Self {
        self.segments.push(segment);
        self
    }

    /// Returns the binding name.
    pub fn binding(&self) -> &str {
        self.binding.as_str()
    }

    pub fn binding_address(&self) -> &B {
        &self.binding
    }

    /// Returns the attribute name.
    pub fn attribute(&self) -> &str {
        &self.attribute
    }

    /// Returns the ordered segments past `binding.attribute`. Empty
    /// for a top-level attribute reference. carina#3025.
    pub fn segments(&self) -> &[PathSegment] {
        &self.segments
    }

    pub(crate) fn diagnostic_source_owned(&self) -> Option<(Option<std::path::PathBuf>, usize)> {
        self.reference.locations().map(|locations| {
            (
                Some(locations.occurrence().file().path().to_path_buf()),
                locations.occurrence().span().start_line(),
            )
        })
    }

    /// Returns the leading run of `.field` segments before the first
    /// `[idx]` subscript. For `cert.foo.bar[0].baz` this yields
    /// `["foo", "bar"]`; for `cert.foo[0].bar` it yields `["foo"]`;
    /// for `cert.foo[0]` it yields `["foo"]`; for `cert.foo` it yields
    /// `["foo"]`. Used by cross-directory shape checkers that walk
    /// dot-form access against an `UpstreamExports` type expression.
    pub fn leading_field_path(&self) -> Vec<String> {
        self.segments
            .iter()
            .map_while(|seg| match seg {
                PathSegment::Field { name } => Some(name.clone()),
                PathSegment::Subscript { .. } => None,
            })
            .collect()
    }

    /// Returns the trailing run of `[idx]` subscripts after the leading
    /// `.field` prefix. For `cert.foo.bar[0]["k"]` this yields the two
    /// subscripts; for `cert.foo[0].bar` it yields *empty* (the
    /// chained-access case where a `.field` follows a subscript — the
    /// trailing run terminates because subscripts aren't contiguous at
    /// the end). carina#3025.
    pub fn trailing_subscripts(&self) -> Vec<Subscript> {
        // Walk from the end; stop at the first Field encountered (going
        // backwards). The resulting slice is reversed to restore order.
        let mut out: Vec<Subscript> = Vec::new();
        for seg in self.segments.iter().rev() {
            match seg {
                PathSegment::Subscript { index } => out.push(index.clone()),
                PathSegment::Field { .. } => break,
            }
        }
        out.reverse();
        out
    }

    /// Returns `true` when the path's segment chain is the
    /// "leading fields then trailing subscripts" shape — the
    /// pre-carina#3025 grammar. Chained access (`cert.foo[0].bar`) is
    /// the only shape that fails this check; cross-directory shape
    /// checkers that don't yet understand chained walks can skip those
    /// paths and let resolver-time errors surface instead.
    pub fn is_simple_shape(&self) -> bool {
        // Equivalent to: there is at most one transition from Field
        // to Subscript in the chain.
        let mut seen_subscript = false;
        for seg in &self.segments {
            match seg {
                PathSegment::Field { .. } => {
                    if seen_subscript {
                        return false;
                    }
                }
                PathSegment::Subscript { .. } => {
                    seen_subscript = true;
                }
            }
        }
        true
    }

    /// Returns the path in source-form: `binding.attribute` followed by
    /// `.field…[idx]…` segments as written.
    pub fn to_dot_string(&self) -> String {
        self.render_dot_string(false)
    }

    /// Return the runtime path spelling, including plaintext string
    /// subscripts. Callers must use this only as a data channel, never to
    /// construct an error, warning, or log message.
    pub fn to_plaintext_dot_string(&self) -> String {
        self.render_dot_string(true)
    }

    fn render_dot_string(&self, expose_plaintext: bool) -> String {
        let segment_len: usize = self
            .segments
            .iter()
            .map(|s| match s {
                PathSegment::Field { name } => name.len() + 1,
                PathSegment::Subscript { .. } => 4, // rough: `[xx]`
            })
            .sum();
        let binding = self.binding.as_str();
        let mut out = String::with_capacity(binding.len() + self.attribute.len() + 1 + segment_len);
        out.push_str(binding);
        out.push('.');
        out.push_str(&self.attribute);
        for segment in &self.segments {
            match segment {
                PathSegment::Field { name } => {
                    out.push('.');
                    out.push_str(name);
                }
                PathSegment::Subscript { index } => {
                    if expose_plaintext {
                        index.append_to_plaintext_dot_string(&mut out);
                    } else {
                        index.append_to_dot_string(&mut out);
                    }
                }
            }
        }
        out
    }
}

impl AccessPath<AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        *self = self.clone().map_bindings(&mut |binding| map(&binding));
    }
}

impl<B: BindingAddress> std::fmt::Display for AccessPath<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_dot_string())
    }
}

/// A reference-shaped value, including both attribute access and a bare
/// binding. [`AccessPath`] deliberately requires an attribute, while typed
/// value parameters can be projected as `BindingAccess` during static
/// validation. This enum lets static type resolution cover both without
/// weakening `AccessPath`'s non-empty-attribute invariant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReferencePath<B: BindingAddress = AbsoluteBindingAddress> {
    Access(AccessPath<B>),
    Binding(B),
    BindingAccess {
        binding: B,
        segments: Vec<PathSegment>,
    },
}

pub type AuthoredReferencePath = ReferencePath<RelativeBindingName>;

impl<B: BindingAddress> ReferencePath<B> {
    pub fn as_ref(&self) -> ReferencePathRef<'_, B> {
        match self {
            Self::Access(path) => ReferencePathRef::Access(path),
            Self::Binding(binding) => ReferencePathRef::Binding(binding),
            Self::BindingAccess { binding, segments } => {
                ReferencePathRef::BindingAccess { binding, segments }
            }
        }
    }

    pub fn to_dot_string(&self) -> String {
        match self {
            Self::Access(path) => path.to_dot_string(),
            Self::Binding(binding) => binding.as_str().to_string(),
            Self::BindingAccess { binding, segments } => {
                let mut rendered = binding.as_str().to_string();
                for segment in segments {
                    segment.append_to_dot_string(&mut rendered);
                }
                rendered
            }
        }
    }

    pub fn to_plaintext_dot_string(&self) -> String {
        match self {
            Self::Access(path) => path.to_plaintext_dot_string(),
            Self::Binding(binding) => binding.as_str().to_string(),
            Self::BindingAccess { binding, segments } => {
                let mut rendered = binding.as_str().to_string();
                for segment in segments {
                    rendered.push_str(&segment.to_plaintext_dot_string());
                }
                rendered
            }
        }
    }
}

impl<B: BindingAddress> std::fmt::Display for ReferencePath<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Access(path) => std::fmt::Display::fmt(path, f),
            Self::Binding(_) => f.write_str(&self.to_dot_string()),
            Self::BindingAccess { .. } => f.write_str(&self.to_dot_string()),
        }
    }
}

/// Project a parser-only module-argument placeholder and its postfix chain
/// into the static reference path understood by [`crate::binding_index`].
///
/// Module arguments are values, not structural resource references, so their
/// parser representation deliberately remains a placeholder plus `Access`.
/// This projection is validation metadata only: it does not weaken
/// the construction invariant that a structural reference-rooted access is
/// canonicalized to `ResourceRef` / `BindingRef`.
pub fn module_argument_reference_path<P: ValueKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> Option<ReferencePath<B>> {
    fn collect<P: ValueKind, B: BindingAddress>(
        value: &Value<P, B>,
    ) -> Option<(String, Vec<PathSegment>)> {
        match value {
            Value::Deferred(DeferredValue::Placeholder(placeholder)) => placeholder
                .module_argument_name()
                .map(|name| (name.to_string(), Vec::new())),
            Value::Deferred(DeferredValue::Access(access)) => {
                let (binding, mut segments) = collect(access.base())?;
                segments.push(access.step().clone());
                Some((binding, segments))
            }
            _ => None,
        }
    }

    let (binding, segments) = collect(value)?;
    let binding = module_argument_placeholder::<B>(binding)?;
    if segments.is_empty() {
        Some(ReferencePath::Binding(binding))
    } else {
        Some(ReferencePath::BindingAccess { binding, segments })
    }
}

/// Borrowed projection of [`ReferencePath`] used by validation walkers.
#[derive(Debug)]
pub enum ReferencePathRef<'a, B: BindingAddress = AbsoluteBindingAddress> {
    Access(&'a AccessPath<B>),
    Binding(&'a B),
    BindingAccess {
        binding: &'a B,
        segments: &'a [PathSegment],
    },
}

pub type AuthoredReferencePathRef<'a> = ReferencePathRef<'a, RelativeBindingName>;

impl<'a, B: BindingAddress> ReferencePathRef<'a, B> {
    pub fn binding(self) -> &'a str {
        match self {
            Self::Access(path) => path.binding(),
            Self::Binding(binding) => binding.as_str(),
            Self::BindingAccess { binding, .. } => binding.as_str(),
        }
    }

    pub fn to_dot_string(self) -> String {
        match self {
            Self::Access(path) => path.to_dot_string(),
            Self::Binding(binding) => binding.to_string(),
            Self::BindingAccess { binding, segments } => {
                let mut rendered = binding.to_string();
                for segment in segments {
                    segment.append_to_dot_string(&mut rendered);
                }
                rendered
            }
        }
    }

    pub fn to_plaintext_dot_string(self) -> String {
        match self {
            Self::Access(path) => path.to_plaintext_dot_string(),
            Self::Binding(binding) => binding.to_string(),
            Self::BindingAccess { binding, segments } => {
                let mut rendered = binding.to_string();
                for segment in segments {
                    rendered.push_str(&segment.to_plaintext_dot_string());
                }
                rendered
            }
        }
    }

    pub fn to_owned(self) -> ReferencePath<B> {
        match self {
            Self::Access(path) => ReferencePath::Access(path.clone()),
            Self::Binding(binding) => ReferencePath::Binding(binding.clone()),
            Self::BindingAccess { binding, segments } => ReferencePath::BindingAccess {
                binding: binding.clone(),
                segments: segments.to_vec(),
            },
        }
    }
}

impl<B: BindingAddress> Copy for ReferencePathRef<'_, B> {}

impl<B: BindingAddress> Clone for ReferencePathRef<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, B: BindingAddress> From<&'a AccessPath<B>> for ReferencePathRef<'a, B> {
    fn from(path: &'a AccessPath<B>) -> Self {
        Self::Access(path)
    }
}

impl<'a, B: BindingAddress> From<&'a B> for ReferencePathRef<'a, B> {
    fn from(binding: &'a B) -> Self {
        Self::Binding(binding)
    }
}

impl<'a, B: BindingAddress> From<&'a ReferencePath<B>> for ReferencePathRef<'a, B> {
    fn from(path: &'a ReferencePath<B>) -> Self {
        path.as_ref()
    }
}

/// Failure to apply one [`PathSegment`] to a value whose shape is already
/// known. Deferred bases are not errors: [`apply_value_path_segment`] retains
/// them as [`DeferredValue::Access`] until resolution makes their shape
/// concrete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueAccessError {
    Classification {
        error: Box<crate::resolver::ResolutionError>,
    },
    IndexOutOfRange {
        index: i64,
        len: usize,
    },
    MissingField {
        name: String,
        available: Option<Vec<String>>,
        len: usize,
    },
    MissingKey {
        key: ValueString,
        available: Option<Vec<String>>,
        len: usize,
    },
    WrongShape {
        step: PathSegment,
        actual: &'static str,
    },
}

impl ValueAccessError {
    fn available_suffix(available: &Option<Vec<String>>, len: usize) -> String {
        match available {
            None => format!("; available keys redacted ({len} entries)"),
            Some(keys) if keys.is_empty() => "; available keys: <no keys>".to_string(),
            Some(keys) => format!(
                "; available keys: {}",
                keys.iter()
                    .map(|key| display_string_literal(key))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Render the historical path-oriented resolver diagnostic from
    /// #2435/#2447. Dot and subscript map misses intentionally share this
    /// format, and secret maps expose only their entry count.
    pub(crate) fn format_for_path(&self, path: &str) -> String {
        match self {
            Self::MissingField { available, len, .. } | Self::MissingKey { available, len, .. } => {
                let known = match available {
                    None => format!("<redacted, {len} entries>"),
                    Some(keys) if keys.is_empty() => "<no keys>".to_string(),
                    Some(keys) => keys
                        .iter()
                        .map(|key| display_string_literal(key))
                        .collect::<Vec<_>>()
                        .join(", "),
                };
                format!("{path}: key not found; available keys: {known}")
            }
            _ => format!("{path}: {self}"),
        }
    }
}

impl std::fmt::Display for ValueAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Classification { error } => error.fmt(f),
            Self::IndexOutOfRange { index, len } => {
                write!(f, "index {index} out of range for list of length {len}")
            }
            Self::MissingField {
                name,
                available,
                len,
            } => write!(
                f,
                "field {} not found in map{}",
                display_string_literal(name),
                Self::available_suffix(available, *len)
            ),
            Self::MissingKey {
                key,
                available,
                len,
            } => {
                let key = display_string_literal(key.expose_plaintext());
                write!(
                    f,
                    "key {key} not found in map{}",
                    Self::available_suffix(available, *len)
                )
            }
            Self::WrongShape { step, actual } => {
                write!(f, "cannot apply access {step} to {actual}")
            }
        }
    }
}

impl std::error::Error for ValueAccessError {}

fn concrete_value_shape<P: ValueKind, B: BindingAddress>(
    value: &ConcreteValue<P, B>,
) -> &'static str {
    match value {
        ConcreteValue::String(_) => "string",
        ConcreteValue::EnumIdentifier(_) | ConcreteValue::CanonicalEnum(_) => "enum",
        ConcreteValue::Int(_) => "integer",
        ConcreteValue::Float(_) => "float",
        ConcreteValue::Bool(_) => "boolean",
        ConcreteValue::Duration(_) => "duration",
        ConcreteValue::List(_) | ConcreteValue::StringList(_) => "list",
        ConcreteValue::Map(_) => "map",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ValueAccessMiss {
    IndexOutOfRange {
        index: i64,
        len: usize,
    },
    MissingField {
        name: String,
        available: Option<Vec<String>>,
        len: usize,
    },
    MissingKey {
        key: ValueString,
        available: Option<Vec<String>>,
        len: usize,
    },
}

impl From<ValueAccessMiss> for ValueAccessError {
    fn from(miss: ValueAccessMiss) -> Self {
        match miss {
            ValueAccessMiss::IndexOutOfRange { index, len } => Self::IndexOutOfRange { index, len },
            ValueAccessMiss::MissingField {
                name,
                available,
                len,
            } => Self::MissingField {
                name,
                available,
                len,
            },
            ValueAccessMiss::MissingKey {
                key,
                available,
                len,
            } => Self::MissingKey {
                key,
                available,
                len,
            },
        }
    }
}

fn checked_list_position(index: i64, len: usize) -> Result<usize, ValueAccessMiss> {
    usize::try_from(index)
        .ok()
        .filter(|position| *position < len)
        .ok_or(ValueAccessMiss::IndexOutOfRange { index, len })
}

/// What a known-shape access should do when its selected field/index is not
/// present. Local binding views can be incomplete until apply, whereas
/// literals and loaded upstream values are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMissPolicy {
    Error,
    Defer,
}

/// Result of applying one path segment. The distinction lets reference
/// resolution preserve the original `ResourceRef` when navigation itself is
/// undecidable, without guessing from the returned `Value` shape.
#[derive(Debug, Clone)]
pub(crate) enum ValuePathSegmentResult<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    Resolved(Value<P, B>),
    Deferred(Value<P, B>),
    /// The selected element is absent from a concrete container, but the
    /// caller's source policy says that view may be incomplete.  The caller
    /// must retain its original unresolved expression; constructing an
    /// `Access` around this concrete `base` would violate the Access invariant.
    DeferredMiss(ValueAccessError),
}

impl<P: ValueKind, B: BindingAddress> ValuePathSegmentResult<P, B> {
    pub(crate) fn into_value(self) -> Result<Value<P, B>, ValueAccessError> {
        match self {
            Self::Resolved(value) | Self::Deferred(value) => Ok(value),
            Self::DeferredMiss(error) => Err(error),
        }
    }
}

fn deferred_access<P: ValueKind, B: BindingAddress>(
    base: Value<P, B>,
    step: PathSegment,
    source_line: usize,
) -> Value<P, B> {
    let display_root = match &base {
        Value::Deferred(DeferredValue::Access(access)) => match &access.display_root {
            Some(LoopAccessDisplayRoot::Rooted(binding)) if access.is_rooted_at_loop_slot() => {
                Some(LoopAccessDisplayRoot::Rooted(binding.clone()))
            }
            Some(LoopAccessDisplayRoot::DeferredMiss(binding)) => {
                Some(LoopAccessDisplayRoot::DeferredMiss(binding.clone()))
            }
            Some(LoopAccessDisplayRoot::Rooted(_)) | None => None,
        },
        _ => None,
    };
    Value::Deferred(DeferredValue::Access(AccessExpr {
        base: Box::new(base),
        step,
        source_line,
        display_root,
        reference: Default::default(),
    }))
}

fn handle_access_miss<P: ValueKind, B: BindingAddress>(
    miss_policy: AccessMissPolicy,
    miss: ValueAccessMiss,
) -> Result<ValuePathSegmentResult<P, B>, ValueAccessError> {
    let error = ValueAccessError::from(miss);
    match miss_policy {
        AccessMissPolicy::Error => Err(error),
        AccessMissPolicy::Defer => Ok(ValuePathSegmentResult::DeferredMiss(error)),
    }
}

/// A single syntax member selected from a proven concrete root shape. This
/// neither inspects other children nor grants evaluability to the member.
enum ConcreteSelection<'a, P: ValueKind, B: BindingAddress> {
    Member {
        value: &'a Value<P, B>,
        step: &'a PathSegment,
    },
    String(&'a ValueString),
}
impl<P: ValueKind, B: BindingAddress> ConcreteSelection<'_, P, B> {
    fn into_value(self) -> Value<P, B> {
        match self {
            Self::Member { value, .. } => value.clone(),
            Self::String(value) => Value::Concrete(ConcreteValue::String(value.clone())),
        }
    }
}
fn select_concrete_member<'a, P: ValueKind, B: BindingAddress>(
    root: ConcreteValueRef<'a, P, B>,
    step: &'a PathSegment,
) -> Result<ConcreteSelection<'a, P, B>, ValueAccessError> {
    let wrong_shape = |actual| ValueAccessError::WrongShape {
        step: step.clone(),
        actual,
    };
    match root {
        ConcreteValueRef::List(items) => match step {
            PathSegment::Subscript {
                index: Subscript::Int { index },
            } => {
                let position =
                    checked_list_position(*index, items.len()).map_err(ValueAccessError::from)?;
                Ok(ConcreteSelection::Member {
                    value: &items[position],
                    step,
                })
            }
            PathSegment::Field { .. }
            | PathSegment::Subscript {
                index: Subscript::Str { .. },
            } => Err(wrong_shape("list")),
        },
        ConcreteValueRef::StringList(items) => match step {
            PathSegment::Subscript {
                index: Subscript::Int { index },
            } => {
                let position =
                    checked_list_position(*index, items.len()).map_err(ValueAccessError::from)?;
                Ok(ConcreteSelection::String(&items[position]))
            }
            PathSegment::Field { .. }
            | PathSegment::Subscript {
                index: Subscript::Str { .. },
            } => Err(wrong_shape("list")),
        },
        ConcreteValueRef::Map(items) => {
            let key = match step {
                PathSegment::Field { name } => name.as_str(),
                PathSegment::Subscript {
                    index: Subscript::Str { key },
                } => key.expose_plaintext(),
                PathSegment::Subscript {
                    index: Subscript::Int { .. },
                } => return Err(wrong_shape("map")),
            };
            if let Some(value) = items.get(key) {
                return Ok(ConcreteSelection::Member { value, step });
            }
            let available = Some(items.keys().cloned().collect());
            let len = items.len();
            Err(match step {
                PathSegment::Field { name } => ValueAccessError::MissingField {
                    name: name.clone(),
                    available,
                    len,
                },
                PathSegment::Subscript {
                    index: Subscript::Str { key },
                } => ValueAccessError::MissingKey {
                    key: key.clone(),
                    available,
                    len,
                },
                PathSegment::Subscript {
                    index: Subscript::Int { .. },
                } => wrong_shape("map"),
            })
        }
        ConcreteValueRef::String(_) => Err(wrong_shape("string")),
        ConcreteValueRef::EnumIdentifier(_) | ConcreteValueRef::CanonicalEnum(_) => {
            Err(wrong_shape("enum"))
        }
        ConcreteValueRef::Int(_) => Err(wrong_shape("integer")),
        ConcreteValueRef::Float(_) => Err(wrong_shape("float")),
        ConcreteValueRef::Bool(_) => Err(wrong_shape("boolean")),
        ConcreteValueRef::Duration(_) => Err(wrong_shape("duration")),
    }
}
fn select_concrete_segment<P: PlaceholderKind, B: BindingAddress>(
    root: ConcreteValueRef<'_, P, B>,
    step: &PathSegment,
    miss_policy: AccessMissPolicy,
) -> Result<ValuePathSegmentResult<P, B>, ValueAccessError> {
    match select_concrete_member(root, step) {
        Ok(selected) => Ok(ValuePathSegmentResult::Resolved(selected.into_value())),
        Err(
            error @ (ValueAccessError::MissingField { .. }
            | ValueAccessError::MissingKey { .. }
            | ValueAccessError::IndexOutOfRange { .. }),
        ) if miss_policy == AccessMissPolicy::Defer => {
            Ok(ValuePathSegmentResult::DeferredMiss(error))
        }
        Err(error) => Err(error),
    }
}

/// Prepare newly constructed syntax for the typed selection operation.
pub(crate) fn apply_value_path_segment<P: PlaceholderKind, B: BindingAddress>(
    base: Value<P, B>,
    step: PathSegment,
    source_line: usize,
    miss_policy: AccessMissPolicy,
) -> Result<ValuePathSegmentResult<P, B>, ValueAccessError> {
    // Postfix construction consumes only root syntax. ConcreteValueRef proves
    // that root's shape without recursively classifying unrelated members.
    if let Some(root) = base.as_concrete() {
        return select_concrete_segment(root, &step, miss_policy);
    }
    if matches!(&base, Value::Deferred(DeferredValue::Secret(_))) {
        return Err(ValueAccessError::Classification {
            error: Box::new(SecretInPublicPosition.into()),
        });
    }
    // Syntax construction retains both coalesce operands. Resolution owns
    // choosing an operand; projecting its membership here would discard the
    // authored expression needed by type judgement and diagnostics.
    if matches!(&base, Value::Deferred(DeferredValue::Coalesce { .. })) {
        return Ok(ValuePathSegmentResult::Deferred(deferred_access(
            base,
            step,
            source_line,
        )));
    }
    let proof = base
        .knowledge(&knowledge::KnowledgeContext::validation())
        .map(|proof| proof.into_classification())
        .map_err(|error| ValueAccessError::Classification {
            error: Box::new(error.into()),
        })?;
    select_classified_segment((&proof).into(), step, source_line, miss_policy)
}
/// The classified selector belongs to the internal knowledge consumers.
///
/// ```compile_fail,E0603
/// use carina_core::resource::select_classified_segment;
/// ```
fn select_classified_segment<P: PlaceholderKind, B: BindingAddress>(
    base: knowledge::ClassifiedRef<'_, '_, P, B>,
    step: PathSegment,
    source_line: usize,
    miss_policy: AccessMissPolicy,
) -> Result<ValuePathSegmentResult<P, B>, ValueAccessError> {
    use knowledge::ClassifiedRef;
    if base.secret().is_some() {
        return Err(ValueAccessError::Classification {
            error: Box::new(SecretInPublicPosition.into()),
        });
    }
    match base {
        ClassifiedRef::Pending(_) => {
            let value = match base.diagnostic_value() {
                Value::Deferred(DeferredValue::ResourceRef { path }) => {
                    Value::Deferred(DeferredValue::ResourceRef {
                        path: path.clone().with_appended_segment(step),
                    })
                }
                Value::Deferred(DeferredValue::BindingRef { binding }) => match step {
                    PathSegment::Field { name } => Value::Deferred(DeferredValue::ResourceRef {
                        path: AccessPath::from_binding(binding.clone(), name, Vec::new()),
                    }),
                    PathSegment::Subscript {
                        index: Subscript::Int { index },
                    } => BindingLookup::new(binding)
                        .select(&Subscript::Int { index })
                        .reference(),
                    PathSegment::Subscript {
                        index: Subscript::Str { key },
                    } => BindingLookup::new(binding)
                        .select(&Subscript::Str { key })
                        .reference(),
                },
                Value::Deferred(DeferredValue::Secret(_)) => {
                    unreachable!("Secret has an opaque known arm")
                }
                Value::Deferred(
                    DeferredValue::ModuleIf(_)
                    | DeferredValue::Coalesce { .. }
                    | DeferredValue::IntegerArithmetic(_)
                    | DeferredValue::Interpolation(_)
                    | DeferredValue::FunctionCall { .. }
                    | DeferredValue::Unavailable { .. }
                    | DeferredValue::ResolvedFunctionCall { .. }
                    | DeferredValue::Access(_)
                    | DeferredValue::ProviderFunction(_)
                    | DeferredValue::Unknown(_)
                    | DeferredValue::Placeholder(_),
                ) => deferred_access(base.diagnostic_value().clone(), step, source_line),
                Value::Concrete(_) => unreachable!("concrete roots carry classified structure"),
                crate::resource::Value::Reference(never) => {
                    match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
                }
                crate::resource::Value::Conversion(never) => {
                    match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
                }
            };
            Ok(ValuePathSegmentResult::Deferred(value))
        }
        ClassifiedRef::Failed(_) => Ok(ValuePathSegmentResult::Deferred(deferred_access(
            base.diagnostic_value().clone(),
            step,
            source_line,
        ))),
        ClassifiedRef::Known(_) | ClassifiedRef::Shape(_) => match base.concrete() {
            Some(root) => select_concrete_segment(root, &step, miss_policy),
            None => Err(ValueAccessError::Classification {
                error: Box::new(
                    knowledge::KnowledgeError::<B>::InvalidStage {
                        operation: "selection of classified structure",
                    }
                    .into(),
                ),
            }),
        },
    }
}

/// Construct one postfix access through the canonical access seam.
///
/// This convenience wrapper is used by value-tree transformations and tests;
/// it can return a concrete selection or canonical reference just as the
/// parser and resolver do. The raw [`DeferredValue::Access`] constructor is
/// intentionally unavailable outside this module.
pub fn apply_postfix_access<P: ValueKind, B: BindingAddress>(
    base: Value<P, B>,
    step: PathSegment,
    source_line: usize,
    miss_policy: AccessMissPolicy,
) -> Result<Value<P, B>, ValueAccessError> {
    P::construct_access(base, step, source_line, miss_policy)
}

/// Build the parser-stage access rooted at a deferred for-loop binding.
///
/// Ordinary binding-rooted access is canonicalized to `ResourceRef`, but a
/// loop binding is a value slot rather than a resource. The parsed access is
/// converted to an `Access(Placeholder(LoopSlot), ..)` tree when the enclosing
/// deferred template crosses [`Value::into_expanded`].
pub(crate) fn parser_deferred_for_access(
    binding: String,
    slot: LoopSlot,
    step: PathSegment,
    source_line: usize,
) -> Value<ParserPlaceholder, RelativeBindingName> {
    Value::Deferred(DeferredValue::Access(AccessExpr {
        base: Box::new(Value::Deferred(DeferredValue::Placeholder(
            ParserPlaceholder::Loop(slot),
        ))),
        step,
        source_line,
        display_root: Some(LoopAccessDisplayRoot::Rooted(binding)),
        reference: Default::default(),
    }))
}

/// Keep a selector rejection as an access until the retained judge has the
/// loop's member-type evidence. It must not turn into a resource reference.
pub(crate) fn parser_rejected_loop_dot_access<B: BindingAddress>(
    binding: B,
    rejected: &crate::eval_value::InvalidLoopDot,
    source_line: usize,
) -> Value<ParserPlaceholder, B> {
    deferred_access(
        Value::Deferred(DeferredValue::BindingRef { binding }),
        rejected.step(),
        source_line,
    )
}

/// Navigate a value tree along an [`AccessPath`]'s `attribute` then
/// ordered `segments`, returning the value at the leaf.
///
/// This is the single source of truth for "follow
/// `attribute.field[subscript]…` into a concrete `Value`" used by
/// loop-variable field-access resolution (carina#3136). The element a
/// `for` loop binds its value variable to is a plain concrete tree
/// (`Map`/`List`/scalar); `root` is that element, and the path's
/// `binding` (the loop variable name) has already been matched by the
/// caller, so navigation starts at `attribute`.
///
/// Semantics mirror the segment walk in
/// [`crate::resolver::resolve_ref_value`] exactly — `Map`+`Field`,
/// `List`+`Subscript::Int`, `Map`+`Subscript::Str` — including
/// `Secret` peel/rewrap so a secret leaf keeps its tag. Any missing
/// hop, shape mismatch (a field expected where the value is a scalar),
/// or out-of-range index yields `None`. A hop whose base is still deferred
/// also yields `None`; callers must not mistake a retained
/// [`DeferredValue::Access`] for a concrete navigation result. A
/// loop-variable path that does not navigate is "not resolvable here", never
/// a panic or a wrong value.
pub fn navigate_value_path<P: PlaceholderKind, B: BindingAddress>(
    root: &Value<P, B>,
    path: &AccessPath<B>,
) -> Option<Value<P, B>> {
    let mut current = match apply_value_path_segment(
        root.clone(),
        PathSegment::Field {
            name: path.attribute().into(),
        },
        0,
        AccessMissPolicy::Error,
    )
    .ok()?
    {
        ValuePathSegmentResult::Resolved(value) => value,
        ValuePathSegmentResult::Deferred(_) | ValuePathSegmentResult::DeferredMiss(_) => {
            return None;
        }
    };
    for segment in path.segments() {
        current =
            match apply_value_path_segment(current, segment.clone(), 0, AccessMissPolicy::Error)
                .ok()?
            {
                ValuePathSegmentResult::Resolved(value) => value,
                ValuePathSegmentResult::Deferred(_) | ValuePathSegmentResult::DeferredMiss(_) => {
                    return None;
                }
            };
    }
    matches!(
        current
            .knowledge(&knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification()),
        Ok(knowledge::Classification::Known(_) | knowledge::Classification::ShapeKnown(_))
    )
    .then_some(current)
}

/// Serde adapter that maps `std::time::Duration` ↔ integer seconds.
///
/// Without this, the default `Duration` serde impl emits
/// `{ "secs": N, "nanos": N }`, but the project's design decision is to
/// store durations as a plain integer at every JSON boundary
/// (state file, plan file, WIT plugin contract — see
/// `notes/specs/2026-05-10-duration-design.md`). The variant carries
/// `#[serde(with = "duration_secs")]` so this module is used uniformly
/// on serialise and deserialise.
pub(crate) mod duration_secs {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(d.as_secs())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let secs = u64::deserialize(d)?;
        Ok(Duration::from_secs(secs))
    }
}

/// Attribute value of a resource.
///
/// Phase 5 of [RFC #2972](https://github.com/carina-rs/carina/issues/2972):
/// physically split into the concrete / deferred axis. Every
/// pattern site explicitly acknowledges which axis it handles, so
/// "deferred Value leaked into concrete-only path" bugs are
/// structurally unrepresentable workspace-wide (not just inside
/// `validate_*`).
///
/// The serde representation uses `#[serde(untagged)]` so existing
/// state files (in the pre-Phase-5 flat shape) round-trip via the
/// inner enums' externally-tagged defaults — exactly the legacy
/// JSON shape.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged, bound(serialize = "P: ValueKind, B: Serialize"))]
pub enum Value<P: ValueShape = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress> {
    Concrete(ConcreteValue<P, B>),
    Deferred(DeferredValue<P, B>),
    #[serde(skip)]
    Reference(P::ReferencePayload<B>),
    #[serde(skip)]
    Conversion(P::ConversionPayload<B>),
}

/// Value tree in the authored, pre-expansion binding phase.
pub type AuthoredValue = Value<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedValue = Value<NoPlaceholder, AbsoluteBindingAddress>;

/// A runtime string with a display flag set by the secret mechanism's payload
/// marking and the three diagnostic placeholder constructors in `references.rs`.
/// Derived strings inherit the flag from their string inputs.
///
/// The flag is read by the list-uniqueness check at dispatch admission, the
/// provider text inventory in `provider_text.rs`, provider event path collection
/// in `provider_text/events.rs`, and this type's `Debug` implementation. It is
/// absent from equality, hashing, and the serde representation. This type has
/// no `Display` implementation.
#[derive(Clone)]
pub struct ValueString {
    plaintext: String,
    diagnostic_sensitive: bool,
}

impl ValueString {
    /// Construct a string with the display flag unset.
    pub fn plain(plaintext: impl Into<String>) -> Self {
        Self {
            plaintext: plaintext.into(),
            diagnostic_sensitive: false,
        }
    }

    /// Construct a flagged string, used by the three diagnostic placeholder
    /// constructors in `references.rs`.
    pub(crate) fn diagnostic_sensitive(plaintext: impl Into<String>) -> Self {
        Self {
            plaintext: plaintext.into(),
            diagnostic_sensitive: true,
        }
    }

    /// Return the string's plaintext.
    pub fn expose_plaintext(&self) -> &str {
        &self.plaintext
    }

    /// Consume this value and return its plaintext.
    pub fn into_plaintext(self) -> String {
        self.plaintext
    }

    /// Return whether the display flag is set.
    pub fn is_diagnostic_sensitive(&self) -> bool {
        self.diagnostic_sensitive
    }

    /// Return the plaintext when the display flag is unset, or `None` when set.
    pub fn diagnostic_literal(&self) -> Option<&str> {
        (!self.diagnostic_sensitive).then_some(self.plaintext.as_str())
    }

    /// Build a derived string and inherit the secret mechanism's marking from
    /// every string input that contributed to it.
    pub(crate) fn derived_from<'a>(
        plaintext: impl Into<String>,
        sources: impl IntoIterator<Item = &'a Self>,
    ) -> Self {
        Self {
            plaintext: plaintext.into(),
            diagnostic_sensitive: sources
                .into_iter()
                .any(|source| source.diagnostic_sensitive),
        }
    }

    pub(crate) fn push_derived(&mut self, other: &Self) {
        self.plaintext.push_str(other.expose_plaintext());
        self.diagnostic_sensitive |= other.diagnostic_sensitive;
    }
}

impl From<String> for ValueString {
    fn from(value: String) -> Self {
        Self::plain(value)
    }
}

impl From<&str> for ValueString {
    fn from(value: &str) -> Self {
        Self::plain(value)
    }
}

impl fmt::Debug for ValueString {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.diagnostic_literal() {
            Some(value) => fmt::Debug::fmt(value, f),
            None => f.write_str("<sensitive string>"),
        }
    }
}

impl PartialEq for ValueString {
    fn eq(&self, other: &Self) -> bool {
        self.plaintext == other.plaintext
    }
}

impl Eq for ValueString {}

impl PartialOrd for ValueString {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ValueString {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.plaintext.cmp(&other.plaintext)
    }
}

impl Hash for ValueString {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.plaintext.hash(state);
    }
}

impl PartialEq<str> for ValueString {
    fn eq(&self, other: &str) -> bool {
        self.plaintext == other
    }
}

impl PartialEq<&str> for ValueString {
    fn eq(&self, other: &&str) -> bool {
        self.plaintext == *other
    }
}

impl PartialEq<String> for ValueString {
    fn eq(&self, other: &String) -> bool {
        self.plaintext == *other
    }
}

impl PartialEq<ValueString> for str {
    fn eq(&self, other: &ValueString) -> bool {
        self == other.plaintext
    }
}

impl PartialEq<ValueString> for String {
    fn eq(&self, other: &ValueString) -> bool {
        *self == other.plaintext
    }
}

impl Serialize for ValueString {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.expose_plaintext())
    }
}

impl<'de> Deserialize<'de> for ValueString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::plain)
    }
}

/// Concrete-axis variants: values that carry their own runtime type
/// and are safe to type-check at validate time.
/// Non-finite raw floats cannot be used as a value payload.
/// ```compile_fail,E0308
/// let _: carina_core::resource::ExpandedConcreteValue = carina_core::resource::ConcreteValue::Float(f64::NAN);
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "P: ValueKind, B: Serialize",
    deserialize = "P: ValueKind + Deserialize<'de>, B: Deserialize<'de>"
))]
pub enum ConcreteValue<P: ValueShape = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress> {
    String(ValueString),
    /// An enum identifier — a value written in the DSL as a bare
    /// identifier (`tcp`) or namespaced identifier
    /// (`awscc.ec2.SecurityGroup.IpProtocol.tcp`), not as a quoted
    /// string literal. The parser routes `namespaced_id` and bare
    /// `variable_ref`s in `Enum` attribute positions into this
    /// variant so the validator can distinguish "identifier value"
    /// from "string value" without re-deriving the question from
    /// string content. See carina#2986.
    EnumIdentifier(RawEnumIdentifier),
    CanonicalEnum(CanonicalEnumValue),
    Int(i64),
    Float(carina_provider_protocol::FiniteF64),
    Bool(bool),
    /// Time duration carried as `std::time::Duration`.
    ///
    /// Constructed from a `<integer><unit>` literal in DSL source
    /// `75min`, `1h`, `30s`. Serialises to JSON as integer seconds at
    /// every value-tree boundary (state file, plan file, WIT plugin
    /// contract).
    #[serde(with = "duration_secs")]
    Duration(std::time::Duration),
    List(Vec<Value<P, B>>),
    /// Canonical form for fields whose schema type is
    /// `Union(vec![String, list(String)])` — the IAM-style
    /// `string_or_list_of_strings` shape. See #2481, #2510.
    StringList(Vec<ValueString>),
    Map(IndexMap<String, Value<P, B>>),
}

pub type AuthoredConcreteValue = ConcreteValue<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedConcreteValue = ConcreteValue<NoPlaceholder, AbsoluteBindingAddress>;

/// Shared typed operand used while function and module arguments cross
/// evaluation boundaries. A structural handle never becomes a public
/// [`Value`]; only its canonical access base is exposed to reference walkers.
///
/// [`crate::eval_value::UnexpandedStructuralHandleMetadata`] is intentionally separate:
/// it is a pre-classification tree for directory fixed-point parsing, whereas
/// this enum represents one already-classified argument operand.
#[derive(Debug, Clone)]
pub(crate) enum StructuralOperand<
    P: ValueShape = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    Value {
        value: PublicValue<P, B>,
        access_base: Option<Value<P, B>>,
    },
    Handle {
        handle: crate::eval_value::UnexpandedStructuralHandle<B>,
        access_base: Value<P, B>,
    },
    /// A bare module parameter forwarded across a nested argument boundary
    /// before the outermost caller has determined whether it is a value or a
    /// handle. Keeping this state beside `Value` and `Handle` prevents a
    /// placeholder `Value` from prematurely deciding the classification.
    Parameter {
        name: String,
        access_base: Value<P, B>,
    },
}

impl<P: ValueKind + Eq, B: BindingAddress> crate::resource::SameContent
    for StructuralOperand<P, B>
{
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Value {
                    value: left_value,
                    access_base: left_access_base,
                },
                Self::Value {
                    value: right_value,
                    access_base: right_access_base,
                },
            ) => {
                crate::resource::SameContent::same_content(left_value, right_value)
                    && crate::resource::SameContent::same_content(
                        left_access_base,
                        right_access_base,
                    )
            }
            (
                Self::Handle {
                    handle: left_handle,
                    access_base: left_access_base,
                },
                Self::Handle {
                    handle: right_handle,
                    access_base: right_access_base,
                },
            ) => {
                left_handle == right_handle
                    && crate::resource::SameContent::same_content(
                        left_access_base,
                        right_access_base,
                    )
            }
            (
                Self::Parameter {
                    name: left_name,
                    access_base: left_access_base,
                },
                Self::Parameter {
                    name: right_name,
                    access_base: right_access_base,
                },
            ) => {
                left_name == right_name
                    && crate::resource::SameContent::same_content(
                        left_access_base,
                        right_access_base,
                    )
            }
            (
                Self::Value {
                    value: _left_value,
                    access_base: _left_access_base,
                },
                Self::Handle {
                    handle: _right_handle,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Value {
                    value: _left_value,
                    access_base: _left_access_base,
                },
                Self::Parameter {
                    name: _right_name,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Handle {
                    handle: _left_handle,
                    access_base: _left_access_base,
                },
                Self::Value {
                    value: _right_value,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Handle {
                    handle: _left_handle,
                    access_base: _left_access_base,
                },
                Self::Parameter {
                    name: _right_name,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Parameter {
                    name: _left_name,
                    access_base: _left_access_base,
                },
                Self::Value {
                    value: _right_value,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Parameter {
                    name: _left_name,
                    access_base: _left_access_base,
                },
                Self::Handle {
                    handle: _right_handle,
                    access_base: _right_access_base,
                },
            ) => false,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for StructuralOperand<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Value {
                    value: left_value,
                    access_base: left_access_base,
                },
                Self::Value {
                    value: right_value,
                    access_base: right_access_base,
                },
            ) => {
                crate::resource::DifferEq::differ_eq(left_value, right_value)
                    && crate::resource::DifferEq::differ_eq(left_access_base, right_access_base)
            }
            (
                Self::Handle {
                    handle: left_handle,
                    access_base: left_access_base,
                },
                Self::Handle {
                    handle: right_handle,
                    access_base: right_access_base,
                },
            ) => {
                left_handle == right_handle
                    && crate::resource::DifferEq::differ_eq(left_access_base, right_access_base)
            }
            (
                Self::Parameter {
                    name: left_name,
                    access_base: left_access_base,
                },
                Self::Parameter {
                    name: right_name,
                    access_base: right_access_base,
                },
            ) => {
                left_name == right_name
                    && crate::resource::DifferEq::differ_eq(left_access_base, right_access_base)
            }
            (
                Self::Value {
                    value: _left_value,
                    access_base: _left_access_base,
                },
                Self::Handle {
                    handle: _right_handle,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Value {
                    value: _left_value,
                    access_base: _left_access_base,
                },
                Self::Parameter {
                    name: _right_name,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Handle {
                    handle: _left_handle,
                    access_base: _left_access_base,
                },
                Self::Value {
                    value: _right_value,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Handle {
                    handle: _left_handle,
                    access_base: _left_access_base,
                },
                Self::Parameter {
                    name: _right_name,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Parameter {
                    name: _left_name,
                    access_base: _left_access_base,
                },
                Self::Value {
                    value: _right_value,
                    access_base: _right_access_base,
                },
            ) => false,
            (
                Self::Parameter {
                    name: _left_name,
                    access_base: _left_access_base,
                },
                Self::Handle {
                    handle: _right_handle,
                    access_base: _right_access_base,
                },
            ) => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum StructuralOperandRef<
    'a,
    P: ValueShape = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    Value(&'a Value<P, B>),
    Handle {
        handle: &'a crate::eval_value::UnexpandedStructuralHandle<B>,
        access_base: &'a Value<P, B>,
    },
    Parameter {
        name: &'a str,
        access_base: &'a Value<P, B>,
    },
}

impl<P: ValueKind, B: BindingAddress> StructuralOperand<P, B> {
    pub(crate) fn from_value(value: PublicValue<P, B>) -> Self {
        if let Value::Deferred(DeferredValue::Placeholder(placeholder)) = value.as_value()
            && let Some(name) = placeholder.module_argument_name()
        {
            return Self::Parameter {
                name: name.to_string(),
                access_base: value.into_value(),
            };
        }
        Self::Value {
            value,
            access_base: None,
        }
    }

    pub(crate) fn from_value_with_access_base(
        value: PublicValue<P, B>,
        access_base: Option<Value<P, B>>,
    ) -> Self {
        if access_base.is_none()
            && let Value::Deferred(DeferredValue::Placeholder(placeholder)) = value.as_value()
            && let Some(name) = placeholder.module_argument_name()
        {
            return Self::Parameter {
                name: name.to_string(),
                access_base: value.into_value(),
            };
        }
        Self::Value { value, access_base }
    }

    pub(crate) fn from_handle_with_access_base(
        handle: crate::eval_value::UnexpandedStructuralHandle<B>,
        access_base: Value<P, B>,
    ) -> Self {
        Self::Handle {
            handle,
            access_base,
        }
    }

    pub(crate) fn value(&self) -> Option<&Value<P, B>> {
        match self {
            Self::Value { value, .. } => Some(value),
            Self::Handle { .. } | Self::Parameter { .. } => None,
        }
    }

    pub(crate) fn handle(&self) -> Option<&crate::eval_value::UnexpandedStructuralHandle<B>> {
        match self {
            Self::Value { .. } | Self::Parameter { .. } => None,
            Self::Handle { handle, .. } => Some(handle),
        }
    }

    pub(crate) fn parameter(&self) -> Option<&str> {
        match self {
            Self::Parameter { name, .. } => Some(name),
            Self::Value { .. } | Self::Handle { .. } => None,
        }
    }

    pub(crate) fn value_ref(&self) -> StructuralOperandRef<'_, P, B> {
        match self {
            Self::Value { value, .. } => StructuralOperandRef::Value(value),
            Self::Handle {
                handle,
                access_base,
            } => StructuralOperandRef::Handle {
                handle,
                access_base,
            },
            Self::Parameter { name, access_base } => {
                StructuralOperandRef::Parameter { name, access_base }
            }
        }
    }

    pub(crate) fn explicit_access_base(&self) -> Option<&Value<P, B>> {
        match self {
            Self::Value { access_base, .. } => access_base.as_ref(),
            Self::Handle { access_base, .. } => Some(access_base),
            Self::Parameter { access_base, .. } => Some(access_base),
        }
    }

    pub(crate) fn traversal_value(&self) -> &Value<P, B> {
        match self {
            Self::Value { value, .. } => value,
            Self::Handle { access_base, .. } | Self::Parameter { access_base, .. } => access_base,
        }
    }

    pub(crate) fn visit_values(&self, visitor: &mut impl FnMut(&Value<P, B>)) {
        match self {
            Self::Value { value, access_base } => {
                visitor(value);
                if let Some(access_base) = access_base {
                    visitor(access_base);
                }
            }
            Self::Handle { access_base, .. } | Self::Parameter { access_base, .. } => {
                visitor(access_base);
            }
        }
    }

    pub(crate) fn try_visit_values<E>(
        &self,
        visitor: &mut impl FnMut(&Value<P, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Value { value, access_base } => {
                visitor(value)?;
                if let Some(access_base) = access_base {
                    visitor(access_base)?;
                }
            }
            Self::Handle { access_base, .. } | Self::Parameter { access_base, .. } => {
                visitor(access_base)?;
            }
        }
        Ok(())
    }

    pub(crate) fn try_map<E: From<SecretInPublicPosition>>(
        &self,
        mut map: impl FnMut(&Value<P, B>) -> Result<Value<P, B>, E>,
    ) -> Result<Self, E> {
        Ok(match self {
            Self::Value { value, access_base } => Self::Value {
                value: PublicValue::admit(map(value)?).map_err(E::from)?,
                access_base: access_base.as_ref().map(map).transpose()?,
            },
            Self::Handle {
                handle,
                access_base,
            } => Self::Handle {
                handle: handle.clone(),
                access_base: map(access_base)?,
            },
            Self::Parameter { name, access_base } => Self::Parameter {
                name: name.clone(),
                access_base: map(access_base)?,
            },
        })
    }

    pub(crate) fn try_map_stage<Q: ValueKind, E: From<SecretInPublicPosition>>(
        self,
        map: &mut dyn FnMut(Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<StructuralOperand<Q, B>, E> {
        Ok(match self {
            Self::Value { value, access_base } => StructuralOperand::Value {
                value: PublicValue::admit(map(value.into_value())?).map_err(E::from)?,
                access_base: access_base.map(map).transpose()?,
            },
            Self::Handle {
                handle,
                access_base,
            } => StructuralOperand::Handle {
                handle,
                access_base: map(access_base)?,
            },
            Self::Parameter { name, access_base } => StructuralOperand::Parameter {
                name,
                access_base: map(access_base)?,
            },
        })
    }
}

impl<B: BindingAddress> StructuralOperand<ParserPlaceholder, B> {
    pub(crate) fn from_handle(handle: crate::eval_value::UnexpandedStructuralHandle<B>) -> Self {
        let access_base = handle.access_base_value();
        Self::Handle {
            handle,
            access_base,
        }
    }
}

impl<'a, P: ValueKind, B: BindingAddress> StructuralOperandRef<'a, P, B> {
    pub(crate) fn value(self) -> &'a Value<P, B> {
        match self {
            Self::Value(value) => value,
            Self::Handle { access_base, .. } | Self::Parameter { access_base, .. } => access_base,
        }
    }
}

/// One argument retained by a deferred function call.
///
/// Most arguments are ordinary values. The shared handle arm exists only so
/// parsing can carry a structural argument across a sibling/forward function
/// lookup without lowering it into the public value model. It is consumed by
/// function resolution before plans or state are serialized.
#[derive(Clone)]
pub struct FunctionArgument<
    P: ValueShape = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    operand: StructuralOperand<P, B>,
}

impl<P: ValueKind + Eq, B: BindingAddress> crate::resource::SameContent for FunctionArgument<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            operand: left_operand,
        } = self;
        let Self {
            operand: right_operand,
        } = other;
        crate::resource::SameContent::same_content(left_operand, right_operand)
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for FunctionArgument<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            operand: left_operand,
        } = self;
        let Self {
            operand: right_operand,
        } = other;
        crate::resource::DifferEq::differ_eq(left_operand, right_operand)
    }
}

impl<P: ValueKind, B: BindingAddress> FunctionArgument<P, B> {
    pub fn from_value(value: PublicValue<P, B>) -> Self {
        Self {
            operand: StructuralOperand::from_value(value),
        }
    }

    pub fn value(&self) -> Option<&Value<P, B>> {
        self.operand.value()
    }

    pub(crate) fn handle(&self) -> Option<&crate::eval_value::UnexpandedStructuralHandle<B>> {
        self.operand.handle()
    }

    pub(crate) fn pending_parameter(&self) -> Option<&str> {
        self.operand.parameter()
    }

    /// Value-shaped projection reserved for crate-internal dependency,
    /// canonicalization, and diagnostic walkers. Semantic consumers must use
    /// [`Self::value`] and [`Self::handle`] so a handle cannot accidentally be
    /// treated as a value.
    pub(crate) fn walker_value(&self) -> &Value<P, B> {
        self.operand.traversal_value()
    }

    pub(crate) fn try_visit_values<E>(
        &self,
        visit: &mut impl FnMut(&Value<P, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.operand.try_visit_values(visit)
    }

    pub(crate) fn try_map_values<E: From<SecretInPublicPosition>>(
        self,
        mut map: impl FnMut(Value<P, B>) -> Result<Value<P, B>, E>,
    ) -> Result<Self, E> {
        Ok(Self {
            operand: self.operand.try_map_stage(&mut map)?,
        })
    }

    pub(crate) fn try_mutate_values<E: From<SecretInPublicPosition>>(
        &mut self,
        mut mutate: impl FnMut(&mut Value<P, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.operand = self.operand.try_map(|value| {
            let mut value = value.clone();
            mutate(&mut value)?;
            Ok::<_, E>(value)
        })?;
        Ok(())
    }

    pub(crate) fn try_map_value<E: From<SecretInPublicPosition>>(
        &self,
        map: impl FnOnce(&Value<P, B>) -> Result<Value<P, B>, E>,
    ) -> Result<Self, E> {
        let operand = match &self.operand {
            StructuralOperand::Value { value, .. } => {
                StructuralOperand::from_value(PublicValue::admit(map(value)?).map_err(E::from)?)
            }
            StructuralOperand::Handle {
                handle,
                access_base,
            } => StructuralOperand::from_handle_with_access_base(handle.clone(), map(access_base)?),
            StructuralOperand::Parameter { name, access_base } => StructuralOperand::Parameter {
                name: name.clone(),
                access_base: map(access_base)?,
            },
        };
        Ok(Self { operand })
    }

    pub(crate) fn try_into_expanded(self) -> Result<FunctionArgument<NoPlaceholder, B>, ()> {
        let mut reject = |_placeholder| Err(());
        let operand = self
            .operand
            .try_map_stage(&mut |value| value.try_map_placeholder(&mut reject))?;
        Ok(FunctionArgument { operand })
    }
}

impl<B: BindingAddress> FunctionArgument<ParserPlaceholder, B> {
    pub(crate) fn from_handle(handle: crate::eval_value::UnexpandedStructuralHandle<B>) -> Self {
        Self {
            operand: StructuralOperand::from_handle(handle),
        }
    }
}

impl<B: BindingAddress> FunctionArgument<NoPlaceholder, B> {
    pub(crate) fn into_placeholder_type<P: ValueKind>(self) -> FunctionArgument<P, B> {
        let operand = match self
            .operand
            .try_map_stage::<P, SecretInPublicPosition>(&mut |value| {
                Ok(value.into_placeholder_type())
            }) {
            Ok(operand) => operand,
            Err(_) => unreachable!("placeholder stage mapping preserves public shape"),
        };
        FunctionArgument { operand }
    }
}

impl<P: ValueKind, B: BindingAddress> From<PublicValue<P, B>> for FunctionArgument<P, B> {
    fn from(value: PublicValue<P, B>) -> Self {
        Self::from_value(value)
    }
}

impl<P: ValueShape, B: BindingAddress> fmt::Debug for FunctionArgument<P, B> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.operand {
            StructuralOperand::Value {
                value,
                access_base: _,
            } => value.fmt(f),
            StructuralOperand::Handle {
                handle,
                access_base: _,
            } => f
                .debug_tuple("StructuralHandleArgument")
                .field(handle)
                .finish(),
            StructuralOperand::Parameter {
                name,
                access_base: _,
            } => f
                .debug_tuple("ForwardedParameterArgument")
                .field(&name)
                .finish(),
        }
    }
}

impl<P, B> Serialize for FunctionArgument<P, B>
where
    P: ValueKind + Serialize,
    B: BindingAddress + Serialize,
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.operand.value_ref() {
            StructuralOperandRef::Value(value) => value.serialize(serializer),
            StructuralOperandRef::Handle { handle, .. } => Err(serde::ser::Error::custom(format!(
                "unresolved structural handle argument '{}' cannot be serialized",
                handle.canonical_binding_name()
            ))),
            StructuralOperandRef::Parameter { name, .. } => Err(serde::ser::Error::custom(
                format!("unresolved forwarded parameter argument '{name}' cannot be serialized"),
            )),
        }
    }
}

impl<'de, P, B> Deserialize<'de> for FunctionArgument<P, B>
where
    P: ValueKind + Deserialize<'de>,
    B: BindingAddress + Deserialize<'de>,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        PublicValue::<P, B>::deserialize(deserializer).map(Self::from_value)
    }
}

/// Parser diagnostic metadata attached to a value-shaped node without
/// becoming part of that node's semantic identity or serialized form.
/// `None` represents a synthetic/deserialized node, so line zero is not a
/// representable source location.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiagnosticSourceLine(Option<NonZeroUsize>);

impl DiagnosticSourceLine {
    pub const fn authored(line: usize) -> Self {
        Self(NonZeroUsize::new(line))
    }

    pub const fn synthetic() -> Self {
        Self(None)
    }

    pub const fn get(self) -> Option<usize> {
        match self.0 {
            Some(line) => Some(line.get()),
            None => None,
        }
    }

    pub const fn nonzero(self) -> Option<NonZeroUsize> {
        self.0
    }

    pub const fn unwrap_or(self, fallback: usize) -> usize {
        match self.get() {
            Some(line) => line,
            None => fallback,
        }
    }
}

impl Hash for DiagnosticSourceLine {
    fn hash<H: Hasher>(&self, _state: &mut H) {
        // Source positions are excluded from value identity. Hashing must
        // follow the same rule as `PartialEq`.
    }
}

impl From<usize> for DiagnosticSourceLine {
    fn from(line: usize) -> Self {
        Self::authored(line)
    }
}

// Source positions are diagnostic metadata, not value identity. Keeping this
// rule on the metadata type lets every containing value derive/use equality
// without ad-hoc `source_line: _` patterns.
impl PartialEq for DiagnosticSourceLine {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for DiagnosticSourceLine {}

/// Parser-only source provenance for one binding-bearing syntax node.
///
/// The path and line are diagnostic metadata: they never participate in
/// equality, hashing, or serialization. Deserialized and programmatically
/// constructed values therefore remain semantically identical to authored
/// values while parser-produced nodes can still point an error at the exact
/// source expression.
#[derive(Debug, Clone, Default)]
struct DiagnosticSourceLocation {
    source_file: Option<std::path::PathBuf>,
    source_line: DiagnosticSourceLine,
}

impl DiagnosticSourceLocation {
    fn authored(source_file: &std::path::Path, source_line: usize) -> Self {
        Self {
            source_file: Some(source_file.to_path_buf()),
            source_line: DiagnosticSourceLine::authored(source_line),
        }
    }

    fn owned(&self) -> Option<(Option<std::path::PathBuf>, usize)> {
        self.source_line
            .get()
            .map(|line| (self.source_file.clone(), line))
    }
}

impl PartialEq for DiagnosticSourceLocation {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for DiagnosticSourceLocation {}

impl Hash for DiagnosticSourceLocation {
    fn hash<H: Hasher>(&self, _state: &mut H) {}
}

/// Diagnostic source slots aligned with [`Directives::depends_on`].
///
/// This wrapper is public only because `Directives` is publicly
/// constructible. Its contents have no public constructor and are populated
/// exclusively by the parser. The wrapper deliberately compares equal for
/// every value so diagnostic provenance cannot become configuration identity.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticSourceLocations(Vec<DiagnosticSourceLocation>);

impl DiagnosticSourceLocations {
    pub(crate) fn authored(
        source_file: &std::path::Path,
        source_lines: impl IntoIterator<Item = usize>,
    ) -> Self {
        Self(
            source_lines
                .into_iter()
                .map(|line| DiagnosticSourceLocation::authored(source_file, line))
                .collect(),
        )
    }

    pub(crate) fn get_owned(&self, index: usize) -> Option<(Option<std::path::PathBuf>, usize)> {
        self.0.get(index).and_then(DiagnosticSourceLocation::owned)
    }
}

impl PartialEq for DiagnosticSourceLocations {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for DiagnosticSourceLocations {}

/// Authored parser span attached to a value-shaped node for diagnostics.
///
/// The file and range travel with a placeholder when directory parsing
/// inlines a sibling value. They are deliberately excluded from equality,
/// hashing, and serialization by [`DiagnosticSourceSpan`], so source
/// provenance can never become value identity or secret-hash material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiagnosticSourceRange {
    start_line: NonZeroUsize,
    start_column: NonZeroUsize,
    end_line: NonZeroUsize,
    end_column: NonZeroUsize,
}

impl DiagnosticSourceRange {
    pub const fn start_line(self) -> usize {
        self.start_line.get()
    }

    pub const fn start_column(self) -> usize {
        self.start_column.get()
    }

    pub const fn end_line(self) -> usize {
        self.end_line.get()
    }

    pub const fn end_column(self) -> usize {
        self.end_column.get()
    }
}

#[derive(Debug, Clone)]
struct AuthoredDiagnosticSourceSpan {
    location: Option<Arc<crate::parser::DeclarationLocation>>,
    source_file: PathBuf,
    range: DiagnosticSourceRange,
}

/// Diagnostic-only source identity and range.
///
/// Parser construction always produces the authored variant. The private
/// deserialized variant exists only because source metadata is deliberately
/// skipped on the wire. As with [`DiagnosticSourceLine`], every instance
/// compares equal and hashes to the same value because authored location is
/// not semantic value data.
///
/// Parser code must attach an authored source; there is no public constructor
/// for an unlocated span:
///
/// ```compile_fail,E0599
/// use carina_core::resource::DiagnosticSourceSpan;
///
/// let _ = DiagnosticSourceSpan::synthetic();
/// ```
///
/// An unlocated span is reserved for deserialization, not ordinary
/// construction:
///
/// ```compile_fail,E0277
/// use carina_core::resource::DiagnosticSourceSpan;
///
/// let _: DiagnosticSourceSpan = Default::default();
/// ```
#[derive(Debug, Clone)]
pub struct DiagnosticSourceSpan(DiagnosticSourceSpanState);

#[derive(Debug, Clone)]
enum DiagnosticSourceSpanState {
    Authored(AuthoredDiagnosticSourceSpan),
    Deserialized,
}

impl DiagnosticSourceSpan {
    pub(crate) fn authored(
        source_file: PathBuf,
        start_line: usize,
        start_column: usize,
        end_line: usize,
        end_column: usize,
    ) -> Self {
        let range = DiagnosticSourceRange {
            start_line: NonZeroUsize::new(start_line).expect("parser source lines are one-based"),
            start_column: NonZeroUsize::new(start_column)
                .expect("parser source columns are one-based"),
            end_line: NonZeroUsize::new(end_line).expect("parser source lines are one-based"),
            end_column: NonZeroUsize::new(end_column).expect("parser source columns are one-based"),
        };
        Self(DiagnosticSourceSpanState::Authored(
            AuthoredDiagnosticSourceSpan {
                source_file,
                range,
                location: None,
            },
        ))
    }

    pub(crate) fn from_declaration(location: crate::parser::DeclarationLocation) -> Self {
        let span = location.span();
        let mut source = Self::authored(
            location.file().path().to_path_buf(),
            span.start_line(),
            span.start_column(),
            span.end_line(),
            span.end_column(),
        );
        if let DiagnosticSourceSpanState::Authored(authored) = &mut source.0 {
            authored.location = Some(Arc::new(location));
        }
        source
    }
    pub(crate) fn declaration_location(&self) -> Option<&crate::parser::DeclarationLocation> {
        match &self.0 {
            DiagnosticSourceSpanState::Authored(source) => source.location.as_deref(),
            DiagnosticSourceSpanState::Deserialized => None,
        }
    }

    fn deserialized() -> Self {
        Self(DiagnosticSourceSpanState::Deserialized)
    }

    pub fn authored_location(&self) -> Option<(&Path, DiagnosticSourceRange)> {
        match &self.0 {
            DiagnosticSourceSpanState::Authored(source) => {
                Some((source.source_file.as_path(), source.range))
            }
            DiagnosticSourceSpanState::Deserialized => None,
        }
    }
}

impl PartialEq for DiagnosticSourceSpan {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for DiagnosticSourceSpan {}

impl Hash for DiagnosticSourceSpan {
    fn hash<H: Hasher>(&self, _state: &mut H) {}
}

/// Module-argument diagnostics that travel with a parser placeholder without
/// becoming value identity or serialized data.
///
/// A neutral module-argument seed has neither field. The first authored
/// reference attaches `source`; nested forwarding may additionally retain the
/// caller-facing `name`. Keeping both fields behind this one wrapper gives all
/// diagnostic-only metadata the same equality, hashing, and serde rule.
#[derive(Debug, Clone, Default)]
pub struct ModuleArgumentDiagnostic {
    source: Option<DiagnosticSourceSpan>,
    name: Option<String>,
}

impl ModuleArgumentDiagnostic {
    pub(crate) fn stamp_authored_source(&mut self, source: DiagnosticSourceSpan) {
        if self.source.is_none() {
            self.source = Some(source);
        }
    }

    pub(crate) fn forward_from(&mut self, source: &Self, fallback_name: &str) {
        if let Some(authored) = &source.source {
            self.source = Some(authored.clone());
        }
        self.name = Some(source.name.as_deref().unwrap_or(fallback_name).to_string());
    }

    pub(crate) fn diagnostic_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub(crate) fn source_line(&self) -> Option<usize> {
        self.authored_location()
            .map(|(_, range)| range.start_line())
    }

    fn declaration_location(&self) -> Option<&crate::parser::DeclarationLocation> {
        self.source
            .as_ref()
            .and_then(DiagnosticSourceSpan::declaration_location)
    }

    pub fn authored_location(&self) -> Option<(&Path, DiagnosticSourceRange)> {
        self.source
            .as_ref()
            .and_then(DiagnosticSourceSpan::authored_location)
    }
}

impl PartialEq for ModuleArgumentDiagnostic {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for ModuleArgumentDiagnostic {}

impl Hash for ModuleArgumentDiagnostic {
    fn hash<H: Hasher>(&self, _state: &mut H) {}
}

/// Diagnostic-safe explanation retained after a built-in was attempted and
/// failed during permissive resolution.
///
/// The inner string has no public constructor. Built-in handlers are the
/// diagnostic-safety boundary: strings marked by the secret mechanism must be
/// masked before their errors reach the resolver. Keeping the constructor
/// crate-private prevents downstream callers from attaching arbitrary,
/// potentially sensitive payloads to an unavailable value.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct UnavailableReason(UnavailableFailure);

#[derive(Clone, PartialEq, Eq, Hash)]
enum UnavailableFailure {
    Builtin(String),
    InsideSecret,
}

impl UnavailableReason {
    pub(crate) fn from_builtin_error(message: String) -> Self {
        Self(UnavailableFailure::Builtin(message))
    }

    pub(crate) fn inside_secret() -> Self {
        Self(UnavailableFailure::InsideSecret)
    }

    pub fn as_str(&self) -> &str {
        match &self.0 {
            UnavailableFailure::Builtin(message) => message,
            UnavailableFailure::InsideSecret => INSIDE_SECRET_MESSAGE,
        }
    }
}

impl fmt::Debug for UnavailableReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UnavailableReason")
            .field(&self.as_str())
            .finish()
    }
}

impl fmt::Display for UnavailableReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deferred-axis variants: placeholders that resolve later
/// (apply time, upstream load, function evaluation).
#[derive(Clone)]
pub enum DeferredValue<P: ValueShape = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress> {
    /// A value-level `if` whose condition depends on a reusable module
    /// argument. Module expansion selects a branch after call-site
    /// substitution; it cannot cross the expansion boundary.
    ModuleIf(Box<crate::parser::DeferredValueIf<P, B>>),
    /// Reference to another resource's attribute via an access path.
    ResourceRef { path: AccessPath<B> },
    /// Reference to a binding without an attribute selector.
    BindingRef { binding: B },
    /// Null/missing coalescing deferred until the left operand's resolution
    /// boundary can distinguish a definitive absence from an unknown value.
    Coalesce {
        value: Box<Value<P, B>>,
        default: Box<Value<P, B>>,
    },
    /// A typed binary Int expression that is evaluated once both operands are
    /// available. This is an intrinsic node, not a hidden built-in call.
    IntegerArithmetic(crate::integer_arithmetic::ValidatedIntegerExpr<P, B>),
    /// String interpolation: `"prefix-${expr}-suffix"`
    Interpolation(Vec<InterpolationPart<P, B>>),
    /// Built-in function call: `join("-", ["a", "b"])` or via pipe
    /// `["a", "b"] |> join("-")`. Evaluated during reference resolution.
    FunctionCall {
        name: crate::builtins::BuiltinFunction,
        args: Vec<FunctionArgument<P, B>>,
        /// One-based authored line, or `None` for a synthetic/deserialized
        /// call. Diagnostic metadata is excluded from equality and serde by
        /// [`DiagnosticSourceLine`].
        source_line: DiagnosticSourceLine,
    },
    /// A built-in whose arguments were ready and whose evaluation was
    /// attempted, but failed while the resolver was operating in a
    /// permissive mode. Unlike [`Self::FunctionCall`], this is not pending
    /// work. Persistence deliberately encodes it as the equivalent
    /// [`Self::FunctionCall`], so the runtime-only failure is re-derived when
    /// the saved expression is evaluated again.
    Unavailable {
        name: crate::builtins::BuiltinFunction,
        args: Vec<FunctionArgument<P, B>>,
        reason: UnavailableReason,
        /// One-based authored line, or `None` for a synthetic node.
        source_line: DiagnosticSourceLine,
    },
    /// A deferred user-function call whose lexical definition has already
    /// been resolved. Unlike `FunctionCall`, this node never consults the
    /// function table of whichever later consumer happens to evaluate it.
    ResolvedFunctionCall {
        function: std::sync::Arc<crate::parser::UserFunction<B>>,
        /// Lexical function scope captured with `function`. Function bodies
        /// may call sibling helpers after this outer call is deferred.
        functions: std::sync::Arc<IndexMap<String, crate::parser::UserFunction<B>>>,
        args: Vec<FunctionArgument<P, B>>,
        source_line: DiagnosticSourceLine,
    },
    /// Field/index access whose base is not concrete yet. Once `base`
    /// resolves, the resolver applies `step` through
    /// [`apply_value_path_segment`].
    Access(AccessExpr<P, B>),
    /// A secret value. The inner value is sent to the provider but
    /// stored as an Argon2id hash in state.
    Secret(SecretPayload<P, B>),
    /// A position-authorized call awaiting its initialized provider instance.
    ProviderFunction(ProviderFunctionCall),
    /// A value not known at plan time. RFC #2371.
    Unknown(ApplyTimeUnknown),
    /// A stage-specific slot that must be consumed at its phase boundary.
    Placeholder(P),
}

impl<P: ValueKind, B: BindingAddress> DeferredValue<P, B> {
    /// Project a pending or unsuccessfully attempted built-in call onto the
    /// representation shared by persistence, identity, and display.
    ///
    /// `Unavailable`'s diagnostic reason and source line are runtime-only;
    /// the function and resolved arguments are its stable value material.
    pub fn as_function_call_parts(
        &self,
    ) -> Option<(crate::builtins::BuiltinFunction, &[FunctionArgument<P, B>])> {
        match self {
            Self::ModuleIf(_) => None,
            Self::FunctionCall { name, args, .. } => Some((*name, args)),
            Self::Unavailable { name, args, .. } => Some((*name, args)),
            Self::ResourceRef { .. }
            | Self::BindingRef { .. }
            | Self::Coalesce { .. }
            | Self::IntegerArithmetic(_)
            | Self::Interpolation(_)
            | Self::ResolvedFunctionCall { .. }
            | Self::Access(_)
            | Self::Secret(_)
            | Self::ProviderFunction(_)
            | Self::Unknown(_)
            | Self::Placeholder(_) => None,
        }
    }
}

/// A sealed postfix-access node. Its fields are read-only outside this
/// module, so every rebuild must pass through [`apply_value_path_segment`].
/// A concrete root is retained only in the typed [`LoopAccessDisplayRoot::DeferredMiss`]
/// state used for an incomplete local desired-side view.
#[derive(Clone)]
enum LoopAccessDisplayRoot {
    /// The access chain is still semantically rooted at a typed loop slot.
    Rooted(String),
    /// A local desired-side view missed this authored loop path and may gain
    /// the field at apply time, so the original path is retained deliberately.
    DeferredMiss(String),
}

#[derive(Clone)]
pub struct AccessExpr<P: ValueShape = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress> {
    base: Box<Value<P, B>>,
    step: PathSegment,
    source_line: usize,
    /// Parser-only authored root for deferred-for diagnostics (`item` in
    /// `item.missing`). It is display metadata, like `source_line`, and is
    /// intentionally omitted from the serialized Value representation.
    display_root: Option<LoopAccessDisplayRoot>,
    reference: crate::parser::AccessProvenance,
}

impl<P: ValueKind, B: BindingAddress> AccessExpr<P, B> {
    pub(crate) fn access_locations(&self) -> Option<&crate::parser::AccessLocations> {
        self.reference.locations()
    }
    pub(crate) fn set_access_locations(&mut self, locations: crate::parser::AccessLocations) {
        self.reference = crate::parser::AccessProvenance::from_locations(locations);
    }
    pub fn base(&self) -> &Value<P, B> {
        &self.base
    }

    pub(crate) fn try_map_base<E>(
        mut self,
        map: impl FnOnce(Value<P, B>) -> Result<Value<P, B>, E>,
    ) -> Result<Self, E> {
        self.base = Box::new(map(*self.base)?);
        Ok(self)
    }

    pub fn step(&self) -> &PathSegment {
        &self.step
    }

    pub fn source_line(&self) -> usize {
        self.source_line
    }

    pub fn display_root(&self) -> Option<&str> {
        match &self.display_root {
            Some(LoopAccessDisplayRoot::Rooted(binding)) => Some(binding),
            Some(LoopAccessDisplayRoot::DeferredMiss(_)) | None => None,
        }
    }

    pub(crate) fn deferred_miss_display_root(&self) -> Option<&str> {
        match &self.display_root {
            Some(LoopAccessDisplayRoot::DeferredMiss(binding)) => Some(binding),
            Some(LoopAccessDisplayRoot::Rooted(_)) | None => None,
        }
    }

    pub(crate) fn has_authored_loop_path(&self) -> bool {
        self.display_root.is_some()
    }

    fn is_rooted_at_loop_slot(&self) -> bool {
        match self.base() {
            Value::Deferred(DeferredValue::Access(access)) => access.is_rooted_at_loop_slot(),
            Value::Deferred(DeferredValue::Placeholder(placeholder)) => {
                placeholder.loop_slot().is_some()
            }
            _ => false,
        }
    }

    /// Rebuild this access after a value-tree transform. The operands still
    /// pass through the single access primitive, while source/display metadata
    /// is retained when the result remains deferred.
    pub(crate) fn rebuild_result(
        &self,
        base: Value<P, B>,
        step: PathSegment,
        miss_policy: AccessMissPolicy,
    ) -> Result<ValuePathSegmentResult<P, B>, ValueAccessError>
    where
        P: PlaceholderKind,
    {
        apply_value_path_segment(base, step, self.source_line, miss_policy)
            .map(|result| self.restore_rebuild_result(result))
    }

    fn restore_rebuild_result(
        &self,
        result: ValuePathSegmentResult<P, B>,
    ) -> ValuePathSegmentResult<P, B> {
        let restore_display_root = |value: Value<P, B>| match &self.display_root {
            Some(LoopAccessDisplayRoot::Rooted(root))
                if matches!(
                    &value,
                    Value::Deferred(DeferredValue::Access(access))
                        if access.is_rooted_at_loop_slot()
                ) =>
            {
                value.with_access_display_root(root.clone())
            }
            Some(LoopAccessDisplayRoot::DeferredMiss(root)) => {
                value.with_deferred_miss_display_root(root.clone())
            }
            Some(LoopAccessDisplayRoot::Rooted(_)) | None => value,
        };
        match result {
            ValuePathSegmentResult::Resolved(value) => {
                ValuePathSegmentResult::Resolved(restore_display_root(value))
            }
            ValuePathSegmentResult::Deferred(mut value) => {
                if let Some(locations) = self.reference.locations() {
                    match &mut value {
                        Value::Deferred(DeferredValue::ResourceRef { path }) => {
                            if let Some(locations) = locations.for_path(&path.reference) {
                                path.set_reference_locations(locations);
                            }
                        }
                        Value::Deferred(DeferredValue::Access(access)) => {
                            access.reference = self.reference.clone()
                        }
                        _ => {}
                    }
                }
                ValuePathSegmentResult::Deferred(restore_display_root(value))
            }
            ValuePathSegmentResult::DeferredMiss(error) => {
                ValuePathSegmentResult::DeferredMiss(error)
            }
        }
    }

    pub(crate) fn rebuild(
        &self,
        base: Value<P, B>,
        step: PathSegment,
        miss_policy: AccessMissPolicy,
    ) -> Result<Value<P, B>, ValueAccessError>
    where
        P: PlaceholderKind,
    {
        self.rebuild_result(base, step, miss_policy)
            .and_then(ValuePathSegmentResult::into_value)
    }

    pub(crate) fn rebuild_with_base(
        &self,
        base: Value<P, B>,
        miss_policy: AccessMissPolicy,
    ) -> Result<Value<P, B>, ValueAccessError>
    where
        P: PlaceholderKind,
    {
        self.rebuild(base, self.step.clone(), miss_policy)
    }

    /// Rebuild without selecting the access yet.
    ///
    /// This is reserved for a lazy coalesce fallback while deferred-for
    /// placeholders are being substituted. The fallback may never be chosen,
    /// so a concrete missing-field error must remain dormant until `??`
    /// selects it at a later resolution boundary.
    pub(crate) fn rebuild_lazy_with_base(&self, base: Value<P, B>) -> Value<P, B> {
        Value::Deferred(DeferredValue::Access(Self {
            base: Box::new(base),
            step: self.step.clone(),
            source_line: self.source_line,
            reference: self.reference.clone(),
            display_root: self.display_root.as_ref().map(|root| match root {
                LoopAccessDisplayRoot::Rooted(binding)
                | LoopAccessDisplayRoot::DeferredMiss(binding) => {
                    LoopAccessDisplayRoot::DeferredMiss(binding.clone())
                }
            }),
        }))
    }
}

impl<P: ValueKind, B: BindingAddress> Value<P, B> {
    #[cfg(test)]
    pub(crate) fn into_secret(self) -> Self {
        Self::Deferred(DeferredValue::Secret(SecretPayload::from_observation(self)))
    }

    /// Describe the syntactic operands whose definitive misses may propagate through coalesce.
    pub fn optional_operand(&self) -> Option<knowledge::OptionalOperand<'_, P, B>> {
        knowledge::OptionalOperand::classify(self)
    }

    /// Collect the root binding names referenced anywhere in this value.
    /// Resource references and bare binding references share this one helper
    /// so dependency and diagnostic callers cannot drift.
    pub fn root_bindings(&self) -> std::collections::BTreeSet<B> {
        let mut roots = std::collections::BTreeSet::new();
        self.visit_resource_refs(&mut |path, _usage| {
            path.binding_key().record_graph_key(&mut roots);
        });
        self.visit_binding_refs(&mut |binding| {
            binding.record_graph_key(&mut roots);
        });
        roots
    }

    /// Return the authored source of the first resource-reference node whose
    /// root is `binding`. Programmatic and deserialized references have no
    /// diagnostic source and return `None`.
    pub(crate) fn diagnostic_source_for_root_binding(
        &self,
        binding: &B,
    ) -> Option<(Option<std::path::PathBuf>, usize)> {
        let mut source = None;
        self.visit_resource_refs(&mut |path, _usage| {
            if source.is_none() && path.binding_key().matches(binding) {
                source = path.source();
            }
        });
        source
    }

    /// Preserve an authored reference occurrence after substituting its base.
    /// Only the selected reference changes; references inside a selected
    /// container retain their own provenance.
    pub(crate) fn with_reference_locations(
        mut self,
        locations: &crate::parser::ReferenceLocations,
    ) -> Self {
        match &mut self {
            Value::Deferred(DeferredValue::ResourceRef { path }) => {
                path.set_reference_locations(locations.clone());
            }
            Value::Deferred(DeferredValue::Access(access)) => {
                access.set_access_locations(crate::parser::AccessLocations::Reference(
                    locations.clone(),
                ));
            }
            Value::Deferred(DeferredValue::Secret(inner)) => {
                *inner = inner
                    .try_map(|value| {
                        Ok::<_, std::convert::Infallible>(
                            value.clone().with_reference_locations(locations),
                        )
                    })
                    .unwrap();
            }
            _ => {}
        }
        self
    }

    /// Attach authored display context to a valid deferred access. This does
    /// not expose or mutate the access operands; construction and rebuilding
    /// still go through [`apply_value_path_segment`].
    pub(crate) fn with_access_display_root(mut self, root: impl Into<String>) -> Self {
        if let Value::Deferred(DeferredValue::Access(access)) = &mut self {
            access.display_root = Some(LoopAccessDisplayRoot::Rooted(root.into()));
        }
        self
    }

    pub(crate) fn with_deferred_miss_display_root(mut self, root: impl Into<String>) -> Self {
        if let Value::Deferred(DeferredValue::Access(access)) = &mut self {
            access.display_root = Some(LoopAccessDisplayRoot::DeferredMiss(root.into()));
        }
        self
    }

    pub(crate) fn retain_deferred_miss_display_root(mut self) -> Self {
        if let Value::Deferred(DeferredValue::Access(access)) = &mut self
            && let Some(root) = &mut access.display_root
        {
            *root = match root {
                LoopAccessDisplayRoot::Rooted(binding)
                | LoopAccessDisplayRoot::DeferredMiss(binding) => {
                    LoopAccessDisplayRoot::DeferredMiss(binding.clone())
                }
            };
        }
        self
    }
}

impl<P, B> Serialize for DeferredValue<P, B>
where
    P: ValueKind + Serialize,
    B: BindingAddress + Serialize,
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(untagged)]
        enum SerializableUnknown<'a> {
            ApplyTime(&'a ApplyTimeUnknown),
            LoopSlot(LoopSlot),
        }

        #[derive(Serialize)]
        enum SerializableDeferredValue<'a, P: ValueKind, B: BindingAddress> {
            ResourceRef {
                path: &'a AccessPath<B>,
            },
            BindingRef {
                binding: &'a B,
            },
            Coalesce {
                value: &'a Value<P, B>,
                default: &'a Value<P, B>,
            },
            IntegerArithmetic(&'a crate::integer_arithmetic::ValidatedIntegerExpr<P, B>),
            Interpolation(&'a [InterpolationPart<P, B>]),
            FunctionCall {
                name: &'a str,
                args: &'a [FunctionArgument<P, B>],
            },
            Access {
                base: &'a Value<P, B>,
                step: &'a PathSegment,
            },
            RedactedSecret {
                hash: &'a RedactedSecretHash,
            },
            Unknown(SerializableUnknown<'a>),
            Placeholder(&'a P),
        }

        match self {
            Self::ProviderFunction(_) => Err(serde::ser::Error::custom(
                "provider function recipe cannot be serialized",
            )),

            Self::ModuleIf(_) => Err(serde::ser::Error::custom(
                "module-template conditional cannot be serialized before expansion",
            )),
            Self::ResourceRef { path } => {
                let value: SerializableDeferredValue<'_, P, B> =
                    SerializableDeferredValue::ResourceRef { path };
                value.serialize(serializer)
            }
            Self::BindingRef { binding } => {
                let value: SerializableDeferredValue<'_, P, B> =
                    SerializableDeferredValue::BindingRef { binding };
                value.serialize(serializer)
            }
            Self::Coalesce { value, default } => {
                SerializableDeferredValue::Coalesce { value, default }.serialize(serializer)
            }
            Self::IntegerArithmetic(expression) => {
                SerializableDeferredValue::IntegerArithmetic(expression).serialize(serializer)
            }
            Self::Interpolation(parts) => {
                SerializableDeferredValue::Interpolation(parts).serialize(serializer)
            }
            Self::FunctionCall { name, args, .. } | Self::Unavailable { name, args, .. } => {
                SerializableDeferredValue::FunctionCall {
                    name: name.as_str(),
                    args,
                }
                .serialize(serializer)
            }
            Self::ResolvedFunctionCall { function, .. } => Err(serde::ser::Error::custom(format!(
                "deferred user-function call '{}' cannot be serialized before evaluation",
                function.name
            ))),
            Self::Access(access) => SerializableDeferredValue::Access {
                base: access.base(),
                step: access.step(),
            }
            .serialize(serializer),
            Self::Secret(_) => Err(serde::ser::Error::custom(
                "raw secret values cannot be serialized; redact or materialize them at the typed boundary",
            )),
            Self::Placeholder(placeholder) if placeholder.redacted_secret_hash().is_some() => {
                let hash = placeholder
                    .redacted_secret_hash()
                    .expect("guarded hash leaf");
                let value: SerializableDeferredValue<'_, P, B> =
                    SerializableDeferredValue::RedactedSecret { hash };
                value.serialize(serializer)
            }
            Self::Unknown(reason) => {
                let value: SerializableDeferredValue<'_, P, B> =
                    SerializableDeferredValue::Unknown(SerializableUnknown::ApplyTime(reason));
                value.serialize(serializer)
            }
            Self::Placeholder(placeholder) => match placeholder.loop_slot() {
                Some(slot) => {
                    SerializableDeferredValue::<P, B>::Unknown(SerializableUnknown::LoopSlot(slot))
                        .serialize(serializer)
                }
                None => SerializableDeferredValue::<P, B>::Placeholder(placeholder)
                    .serialize(serializer),
            },
        }
    }
}

impl<'de, P, B> Deserialize<'de> for DeferredValue<P, B>
where
    P: ValueKind + Deserialize<'de>,
    B: BindingAddress + Deserialize<'de>,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum DeserializableUnknown {
            ApplyTime(ApplyTimeUnknown),
            LoopSlot(LoopSlot),
        }

        #[derive(Deserialize)]
        enum DeserializableDeferredValue<P: ValueKind, B: BindingAddress> {
            ResourceRef {
                path: AccessPath<B>,
            },
            BindingRef {
                binding: B,
            },
            Coalesce {
                value: Box<Value<P, B>>,
                default: Box<Value<P, B>>,
            },
            IntegerArithmetic(crate::integer_arithmetic::ValidatedIntegerExpr<P, B>),
            Interpolation(Vec<InterpolationPart<P, B>>),
            FunctionCall {
                name: String,
                args: serde_json::Value,
            },
            Access {
                base: Box<Value<P, B>>,
                step: PathSegment,
            },
            Secret(serde_json::Value),
            RedactedSecret {
                hash: RedactedSecretHash,
            },
            Unknown(DeserializableUnknown),
            Placeholder(P),
        }

        match DeserializableDeferredValue::<P, B>::deserialize(deserializer)? {
            DeserializableDeferredValue::ResourceRef { path } => Ok(Self::ResourceRef { path }),
            DeserializableDeferredValue::BindingRef { binding } => Ok(Self::BindingRef { binding }),
            DeserializableDeferredValue::Coalesce { value, default } => {
                Ok(Self::Coalesce { value, default })
            }
            DeserializableDeferredValue::IntegerArithmetic(expression) => {
                Ok(Self::IntegerArithmetic(expression))
            }
            DeserializableDeferredValue::Interpolation(parts) => Ok(Self::Interpolation(parts)),
            DeserializableDeferredValue::FunctionCall { name, args, .. } => {
                let name = crate::builtins::BuiltinFunction::from_name(&name).ok_or_else(|| {
                    serde::de::Error::custom(format!("unknown built-in function '{name}'"))
                })?;
                // Validate the sealed call identity before decoding any argument.
                let args = Vec::<FunctionArgument<P, B>>::deserialize(args)
                    .map_err(serde::de::Error::custom)?;
                Ok(Self::FunctionCall {
                    name,
                    args,
                    source_line: DiagnosticSourceLine::synthetic(),
                })
            }
            DeserializableDeferredValue::Access { base, step } => {
                let canonical = apply_postfix_access(*base, step, 0, AccessMissPolicy::Error)
                    .map_err(serde::de::Error::custom)?;
                match canonical {
                    Value::Deferred(value) => Ok(value),
                    Value::Concrete(_) => Err(serde::de::Error::custom(
                        "serialized deferred access resolved to a concrete value",
                    )),
                    crate::resource::Value::Reference(never) => {
                        match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(&never) {}
                    }
                    crate::resource::Value::Conversion(never) => {
                        match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(&never) {}
                    }
                }
            }
            DeserializableDeferredValue::Secret(inner) => {
                let inner = Value::<P, B>::deserialize(inner)
                    .map_err(|_| serde::de::Error::custom(INSIDE_SECRET_MESSAGE))?;
                Ok(Self::Secret(SecretPayload::from_observation(inner)))
            }
            DeserializableDeferredValue::RedactedSecret { hash } => P::from_redacted_secret(hash)
                .map(Self::Placeholder)
                .map_err(serde::de::Error::custom),
            DeserializableDeferredValue::Unknown(DeserializableUnknown::ApplyTime(reason)) => {
                Ok(Self::Unknown(reason))
            }
            DeserializableDeferredValue::Unknown(DeserializableUnknown::LoopSlot(slot)) => {
                P::from_loop_slot(slot)
                    .map(Self::Placeholder)
                    .map_err(serde::de::Error::custom)
            }
            DeserializableDeferredValue::Placeholder(placeholder) => {
                if let Some(slot) = placeholder.loop_slot() {
                    Err(serde::de::Error::custom(LoopPlaceholderWireTag { slot }))
                } else {
                    Ok(Self::Placeholder(placeholder))
                }
            }
        }
    }
}

impl<'de, P, B> Deserialize<'de> for Value<P, B>
where
    P: ValueKind + Deserialize<'de>,
    B: BindingAddress + Deserialize<'de>,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum DeserializableUnknown {
            ApplyTime(ApplyTimeUnknown),
            LoopSlot(LoopSlot),
        }

        #[derive(Deserialize)]
        enum DeserializableValue<P: ValueKind, B: BindingAddress> {
            String(ValueString),
            EnumIdentifier(RawEnumIdentifier),
            CanonicalEnum(CanonicalEnumValue),
            Int(i64),
            Float(carina_provider_protocol::FiniteF64),
            Bool(bool),
            #[serde(with = "duration_secs")]
            Duration(std::time::Duration),
            List(Vec<Value<P, B>>),
            StringList(Vec<ValueString>),
            Map(IndexMap<String, Value<P, B>>),
            ResourceRef {
                path: AccessPath<B>,
            },
            BindingRef {
                binding: B,
            },
            Coalesce {
                value: Box<Value<P, B>>,
                default: Box<Value<P, B>>,
            },
            IntegerArithmetic(crate::integer_arithmetic::ValidatedIntegerExpr<P, B>),
            Interpolation(Vec<InterpolationPart<P, B>>),
            FunctionCall {
                name: String,
                args: serde_json::Value,
            },
            Access {
                base: Box<Value<P, B>>,
                step: PathSegment,
            },
            Secret(serde_json::Value),
            RedactedSecret {
                hash: RedactedSecretHash,
            },
            Unknown(DeserializableUnknown),
            Placeholder(P),
        }

        let value = match DeserializableValue::deserialize(deserializer)? {
            DeserializableValue::String(value) => Value::Concrete(ConcreteValue::String(value)),
            DeserializableValue::EnumIdentifier(value) => {
                Value::Concrete(ConcreteValue::EnumIdentifier(value))
            }
            DeserializableValue::CanonicalEnum(value) => {
                Value::Concrete(ConcreteValue::CanonicalEnum(value))
            }
            DeserializableValue::Int(value) => Value::Concrete(ConcreteValue::Int(value)),
            DeserializableValue::Float(value) => Value::Concrete(ConcreteValue::Float(value)),
            DeserializableValue::Bool(value) => Value::Concrete(ConcreteValue::Bool(value)),
            DeserializableValue::Duration(value) => Value::Concrete(ConcreteValue::Duration(value)),
            DeserializableValue::List(value) => Value::Concrete(ConcreteValue::List(value)),
            DeserializableValue::StringList(value) => {
                Value::Concrete(ConcreteValue::StringList(value))
            }
            DeserializableValue::Map(value) => Value::Concrete(ConcreteValue::Map(value)),
            DeserializableValue::ResourceRef { path } => {
                Value::Deferred(DeferredValue::ResourceRef { path })
            }
            DeserializableValue::BindingRef { binding } => {
                Value::Deferred(DeferredValue::BindingRef { binding })
            }
            DeserializableValue::Coalesce { value, default } => {
                Value::Deferred(DeferredValue::Coalesce { value, default })
            }
            DeserializableValue::IntegerArithmetic(expression) => {
                Value::Deferred(DeferredValue::IntegerArithmetic(expression))
            }
            DeserializableValue::Interpolation(parts) => {
                Value::Deferred(DeferredValue::Interpolation(parts))
            }
            DeserializableValue::FunctionCall { name, args } => {
                let name = crate::builtins::BuiltinFunction::from_name(&name).ok_or_else(|| {
                    serde::de::Error::custom(format!("unknown built-in function '{name}'"))
                })?;
                let args = Vec::<FunctionArgument<P, B>>::deserialize(args)
                    .map_err(serde::de::Error::custom)?;
                Value::Deferred(DeferredValue::FunctionCall {
                    name,
                    args,
                    source_line: DiagnosticSourceLine::synthetic(),
                })
            }
            DeserializableValue::Access { base, step } => {
                let value = apply_postfix_access(*base, step, 0, AccessMissPolicy::Error)
                    .map_err(serde::de::Error::custom)?;
                if matches!(value, Value::Concrete(_)) {
                    return Err(serde::de::Error::custom(
                        "serialized deferred access resolved to a concrete value",
                    ));
                }
                value
            }
            DeserializableValue::Secret(value) => {
                let inner = Value::<P, B>::deserialize(value)
                    .map_err(|_| serde::de::Error::custom(INSIDE_SECRET_MESSAGE))?;
                Value::Deferred(DeferredValue::Secret(
                    crate::resource::SecretPayload::from_observation(inner),
                ))
            }
            DeserializableValue::RedactedSecret { hash } => {
                Value::Deferred(DeferredValue::Placeholder(
                    P::from_redacted_secret(hash).map_err(serde::de::Error::custom)?,
                ))
            }
            DeserializableValue::Unknown(DeserializableUnknown::ApplyTime(reason)) => {
                Value::Deferred(DeferredValue::Unknown(reason))
            }
            DeserializableValue::Unknown(DeserializableUnknown::LoopSlot(slot)) => {
                Value::Deferred(DeferredValue::Placeholder(
                    P::from_loop_slot(slot).map_err(serde::de::Error::custom)?,
                ))
            }
            DeserializableValue::Placeholder(placeholder) => {
                if let Some(slot) = placeholder.loop_slot() {
                    return Err(serde::de::Error::custom(LoopPlaceholderWireTag { slot }));
                }
                Value::Deferred(DeferredValue::Placeholder(placeholder))
            }
        };
        Ok(value)
    }
}

impl<P: ValueShape, B: BindingAddress> fmt::Debug for DeferredValue<P, B> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProviderFunction(_) => f.write_str("ProviderFunction(<protected>)"),
            Self::ModuleIf(deferred) => f.debug_tuple("ModuleIf").field(deferred).finish(),
            Self::ResourceRef { path } => {
                f.debug_struct("ResourceRef").field("path", path).finish()
            }
            Self::BindingRef { binding } => f
                .debug_struct("BindingRef")
                .field("binding", binding)
                .finish(),
            Self::Coalesce { value, default } => f
                .debug_struct("Coalesce")
                .field("value", value)
                .field("default", default)
                .finish(),
            Self::IntegerArithmetic(expression) => f
                .debug_tuple("IntegerArithmetic")
                .field(expression)
                .finish(),
            Self::Interpolation(parts) => f.debug_tuple("Interpolation").field(parts).finish(),
            Self::FunctionCall {
                name,
                args,
                source_line,
            } => f
                .debug_struct("FunctionCall")
                .field("name", name)
                .field("args", args)
                .field("source_line", source_line)
                .finish(),
            Self::Unavailable {
                name,
                args,
                reason,
                source_line,
            } => f
                .debug_struct("Unavailable")
                .field("name", name)
                .field("args", args)
                .field("reason", reason)
                .field("source_line", source_line)
                .finish(),
            Self::ResolvedFunctionCall {
                function,
                args,
                source_line,
                functions: _,
            } => f
                .debug_struct("ResolvedFunctionCall")
                .field("name", &function.name)
                .field("args", args)
                .field("source_line", source_line)
                .finish(),
            Self::Access(access) => f
                .debug_struct("Access")
                .field("base", &access.base)
                .field("step", &access.step)
                .field("source_line", &access.source_line)
                .field(
                    "display_root",
                    &access.display_root.as_ref().and_then(|root| match root {
                        LoopAccessDisplayRoot::Rooted(text) => Some(text.as_str()),
                        LoopAccessDisplayRoot::DeferredMiss(_) => None,
                    }),
                )
                .finish(),
            Self::Secret(_) => write!(f, "Secret({})", crate::schema::SECRET_VALUE_MASK),
            Self::Unknown(reason) => f.debug_tuple("Unknown").field(reason).finish(),
            Self::Placeholder(placeholder) => {
                f.debug_tuple("Placeholder").field(placeholder).finish()
            }
        }
    }
}

/// Typed digest carried exclusively by snapshot leaves.
///
/// New digests retain a validated Argon2id PHC string verbatim. The PHC
/// string embeds the salt, algorithm version, and m/t/p parameters needed for
/// context-free verification. Legacy string encodings are upgraded at
/// state-file load to carry the row-derived historical salt bytes alongside the hash.
/// The fixed historical fallback salt lives in code, so no representable
/// legacy digest depends on row context.
#[derive(Clone)]
pub struct RedactedSecretHash(RedactedSecretHashKind);

#[derive(Clone)]
enum RedactedSecretHashKind {
    Argon2idPhc {
        encoded: String,
    },
    ExplicitSaltLegacy {
        salt: Vec<u8>,
        hash: [u8; RedactedSecretHash::HASH_LEN],
    },
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) mod secret_hash_test_entropy {
    use std::cell::Cell;

    thread_local! {
        static SALT: Cell<Option<[u8; 16]>> = const { Cell::new(None) };
    }

    pub(super) fn salt() -> Option<[u8; 16]> {
        SALT.get()
    }

    pub(crate) fn with_salt<T>(salt: [u8; 16], record: impl FnOnce() -> T) -> T {
        struct Restore(Option<[u8; 16]>);
        impl Drop for Restore {
            fn drop(&mut self) {
                SALT.set(self.0);
            }
        }
        let _restore = Restore(SALT.replace(Some(salt)));
        record()
    }
}

impl RedactedSecretHash {
    const SALT_LEN: usize = 16;
    const MAX_EXPLICIT_LEGACY_SALT_LEN: usize = 4096;
    pub const HASH_LEN: usize = 32;
    /// Historical prefix retained only as stable identity and list-pairing hash
    /// material. Current persisted state uses the structural `$secret` tag.
    const V2_MARKER_PREFIX: &'static str = "_secret:$argon2id$";
    const EXPLICIT_LEGACY_DIGEST_PREFIX: &'static str = "argon2-legacy:";
    const LEGACY_FALLBACK_SALT: &'static [u8] = b"carina-secret-v1";

    pub(crate) fn generate(plaintext: &[u8]) -> Self {
        #[cfg(any(test, feature = "test-utils"))]
        let salt = secret_hash_test_entropy::salt()
            .map(|salt| SaltString::encode_b64(&salt).expect("fixture salt has valid length"))
            .unwrap_or_else(|| SaltString::generate(&mut OsRng));
        #[cfg(not(any(test, feature = "test-utils")))]
        let salt = SaltString::generate(&mut OsRng);
        let encoded = Argon2::default()
            .hash_password(plaintext, &salt)
            .expect("Argon2id hashing with a generated salt should not fail")
            .to_string();
        Self(RedactedSecretHashKind::Argon2idPhc { encoded })
    }

    /// Reuse a matching self-contained digest or generate a fresh PHC digest.
    /// Legacy hashes are verification-only and are always upgraded on write.
    pub(crate) fn reuse_or_generate(material: &[u8], previous: Option<&Self>) -> Self {
        if let Some(previous @ Self(RedactedSecretHashKind::Argon2idPhc { .. })) = previous
            && previous.verify(material)
        {
            return previous.clone();
        }
        Self::generate(material)
    }

    /// Verify a candidate against this typed digest.
    ///
    /// New PHC digests use only their embedded algorithm parameters. An
    /// upgraded legacy digest carries its row-derived salt and also tries the
    /// fixed pre-v12 fallback salt, so verification is context-free for both
    /// representations.
    pub fn verify(&self, plaintext: impl AsRef<[u8]>) -> bool {
        match &self.0 {
            RedactedSecretHashKind::Argon2idPhc { encoded } => PasswordHash::new(encoded)
                .is_ok_and(|parsed| {
                    Argon2::default()
                        .verify_password(plaintext.as_ref(), &parsed)
                        .is_ok()
                }),
            RedactedSecretHashKind::ExplicitSaltLegacy { salt, hash } => {
                let verify_with_salt = |salt: &[u8]| {
                    let mut candidate = [0_u8; Self::HASH_LEN];
                    legacy_argon2()
                        .hash_password_into(plaintext.as_ref(), salt, &mut candidate)
                        .is_ok()
                        && bool::from(candidate.ct_eq(hash))
                };
                verify_with_salt(salt) | verify_with_salt(Self::LEGACY_FALLBACK_SALT)
            }
        }
    }

    pub fn from_encoded_digest(encoded: &str) -> Option<Self> {
        if encoded.starts_with("$argon2id$") {
            let parsed = PasswordHash::new(encoded).ok()?;
            if parsed.algorithm != argon2::ARGON2ID_IDENT
                || parsed.version != Some(19)
                || parsed.params.get("m").is_none()
                || parsed.params.get("t").is_none()
                || parsed.params.get("p").is_none()
                || parsed.hash.as_ref()?.len() != Self::HASH_LEN
            {
                return None;
            }
            let mut salt = [0_u8; Self::SALT_LEN];
            if parsed.salt?.decode_b64(&mut salt).ok()?.len() != Self::SALT_LEN {
                return None;
            }
            let params = Params::try_from(&parsed).ok()?;
            if params.m_cost() != Params::DEFAULT_M_COST
                || params.t_cost() != Params::DEFAULT_T_COST
                || params.p_cost() != Params::DEFAULT_P_COST
                || params.output_len() != Some(Self::HASH_LEN)
                || !params.keyid().is_empty()
                || !params.data().is_empty()
            {
                return None;
            }
            return Some(Self(RedactedSecretHashKind::Argon2idPhc {
                encoded: encoded.to_string(),
            }));
        }
        let mut fields = encoded
            .strip_prefix(Self::EXPLICIT_LEGACY_DIGEST_PREFIX)?
            .split(':');
        let row_salt_hex = fields.next()?;
        let hash_hex = fields.next()?;
        if fields.next().is_some()
            || !valid_legacy_salt_hex(row_salt_hex)
            || hash_hex.len() != Self::HASH_LEN * 2
            || !hash_hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }
        let salt = hex::decode(row_salt_hex).ok()?;
        let mut hash = [0_u8; Self::HASH_LEN];
        hex::decode_to_slice(hash_hex, &mut hash).ok()?;
        Some(Self(RedactedSecretHashKind::ExplicitSaltLegacy {
            salt,
            hash,
        }))
    }

    pub fn encoded_digest(&self) -> String {
        match &self.0 {
            RedactedSecretHashKind::Argon2idPhc { encoded } => encoded.clone(),
            RedactedSecretHashKind::ExplicitSaltLegacy { salt, hash } => {
                format!(
                    "{}{}:{}",
                    Self::EXPLICIT_LEGACY_DIGEST_PREFIX,
                    hex::encode(salt),
                    hex::encode(hash)
                )
            }
        }
    }
}

fn legacy_argon2() -> Argon2<'static> {
    let params = Params::new(19 * 1024, 2, 1, Some(RedactedSecretHash::HASH_LEN))
        .expect("pre-v12 legacy Argon2 parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

fn valid_legacy_salt_hex(value: &str) -> bool {
    !value.is_empty()
        && value.len().is_multiple_of(2)
        && value.len() <= RedactedSecretHash::MAX_EXPLICIT_LEGACY_SALT_LEN * 2
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl PartialEq for RedactedSecretHash {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (
                RedactedSecretHashKind::Argon2idPhc { encoded: left },
                RedactedSecretHashKind::Argon2idPhc { encoded: right },
            ) => left == right,
            (
                RedactedSecretHashKind::ExplicitSaltLegacy {
                    salt: left_salt,
                    hash: left_hash,
                },
                RedactedSecretHashKind::ExplicitSaltLegacy {
                    salt: right_salt,
                    hash: right_hash,
                },
            ) => left_salt == right_salt && left_hash == right_hash,
            _ => false,
        }
    }
}

impl Eq for RedactedSecretHash {}

impl Hash for RedactedSecretHash {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match &self.0 {
            RedactedSecretHashKind::Argon2idPhc { encoded } => {
                0_u8.hash(state);
                encoded.hash(state);
            }
            RedactedSecretHashKind::ExplicitSaltLegacy { salt, hash } => {
                1_u8.hash(state);
                salt.hash(state);
                hash.hash(state);
            }
        }
    }
}

impl Serialize for RedactedSecretHash {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.encoded_digest())
    }
}

impl<'de> Deserialize<'de> for RedactedSecretHash {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        Self::from_encoded_digest(&encoded)
            .ok_or_else(|| serde::de::Error::custom("invalid self-contained secret digest"))
    }
}

impl fmt::Debug for RedactedSecretHash {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("(secret hash)")
    }
}

/// Borrowing projection of [`Value`] restricted to the **concrete** axis
/// — variants that carry their own runtime type and are safe to type-check
/// at validate time.
///
/// Phase 1 of [RFC #2972](https://github.com/carina-rs/carina/issues/2972).
/// Sub-systems that only operate on resolved values (`validate`, the
/// differ, the serializer) take `&ConcreteValueRef<'_>` so the deferred
/// case is structurally unreachable rather than a runtime `matches!`
/// guard. Today `Value` is still flat; once every concrete-only path
/// has migrated to this view, the underlying `Value` enum will be
/// physically split into `Value { Concrete(ConcreteValue), Deferred(DeferredValue) }`
/// and this borrow type will become a thin wrapper over the inner
/// `ConcreteValue`.
///
/// Recursive container variants (`List`, `Map`, `StringList`) borrow
/// from the parent `Value`; the inner element / key types stay
/// `Value` because lists and maps can mix concrete and deferred
/// elements (e.g. `["literal", vpc.id]`).
#[derive(Debug)]
pub enum ConcreteValueRef<
    'a,
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    String(&'a ValueString),
    /// See `ConcreteValue::EnumIdentifier`.
    EnumIdentifier(&'a RawEnumIdentifier),
    CanonicalEnum(&'a CanonicalEnumValue),
    Int(i64),
    Float(carina_provider_protocol::FiniteF64),
    Bool(bool),
    Duration(std::time::Duration),
    List(&'a [Value<P, B>]),
    StringList(&'a [ValueString]),
    Map(&'a IndexMap<String, Value<P, B>>),
}

impl<P: ValueKind, B: BindingAddress> Copy for ConcreteValueRef<'_, P, B> {}

impl<P: ValueKind, B: BindingAddress> Clone for ConcreteValueRef<'_, P, B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, P: ValueKind, B: BindingAddress> ConcreteValueRef<'a, P, B> {
    /// Return the inner `&str` for either textual variant at call sites where
    /// source shape is deliberately irrelevant (for example, generic custom
    /// scalar validation). Enum-aware formatting, comparison, and resolution
    /// must match the variants directly instead.
    pub fn as_string_like(&self) -> Option<&'a str> {
        match self {
            ConcreteValueRef::String(s) => Some(s.expose_plaintext()),
            ConcreteValueRef::EnumIdentifier(s) => Some(s.as_str()),
            ConcreteValueRef::CanonicalEnum(_) => None,
            _ => None,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> ConcreteValue<P, B> {
    /// Build a parser-surface enum identifier from source/display text.
    ///
    /// This is a raw-value convenience API for parsers and tests. Durable
    /// identity comparisons must use schema-resolved `CanonicalEnum` values.
    pub fn enum_identifier(text: impl Into<String>) -> Self {
        Self::EnumIdentifier(RawEnumIdentifier::parse(text))
    }
}

/// Borrowing projection of [`Value`] restricted to the **deferred** axis
/// — placeholders that resolve later (apply time, upstream load,
/// function evaluation).
///
/// Sub-systems that need to walk only deferred values (e.g.
/// `BindingIndex::ref_type`, `validate_resource_ref_types`,
/// dependency analysis) take `&DeferredValueRef<'_>` so they cannot
/// accidentally consume a concrete value as a placeholder.
///
/// Phase 1 of [RFC #2972](https://github.com/carina-rs/carina/issues/2972).
#[derive(Debug, Clone, Copy)]
pub enum DeferredValueRef<
    'a,
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    ProviderFunction(&'a ProviderFunctionCall),
    ModuleIf(&'a crate::parser::DeferredValueIf<P, B>),
    ResourceRef {
        path: &'a AccessPath<B>,
    },
    BindingRef {
        binding: &'a B,
    },
    Coalesce {
        value: &'a Value<P, B>,
        default: &'a Value<P, B>,
    },
    IntegerArithmetic(&'a crate::integer_arithmetic::ValidatedIntegerExpr<P, B>),
    Interpolation(&'a [InterpolationPart<P, B>]),
    FunctionCall {
        name: &'a str,
        args: &'a [FunctionArgument<P, B>],
        source_line: Option<NonZeroUsize>,
    },
    Unavailable {
        name: crate::builtins::BuiltinFunction,
        args: &'a [FunctionArgument<P, B>],
        reason: &'a UnavailableReason,
        source_line: Option<NonZeroUsize>,
    },
    Access {
        base: &'a Value<P, B>,
        step: &'a PathSegment,
        source_line: usize,
    },
    Secret(&'a SecretPayload<P, B>),
    Unknown(&'a ApplyTimeUnknown),
    Placeholder(&'a P),
}

impl<P: ValueKind, B: BindingAddress> Value<P, B> {
    /// Whether this value tree contains strings marked by the secret mechanism.
    /// Their plaintext must be excluded from diagnostics.
    pub(crate) fn contains_diagnostic_sensitive_string(&self) -> bool {
        match self {
            Value::Deferred(DeferredValue::ModuleIf(deferred)) => deferred
                .values()
                .into_iter()
                .any(Value::contains_diagnostic_sensitive_string),
            Value::Concrete(ConcreteValue::String(value)) => value.is_diagnostic_sensitive(),
            Value::Concrete(ConcreteValue::StringList(values)) => {
                values.iter().any(ValueString::is_diagnostic_sensitive)
            }
            Value::Concrete(ConcreteValue::List(values)) => values
                .iter()
                .any(Value::contains_diagnostic_sensitive_string),
            Value::Concrete(ConcreteValue::Map(values)) => values
                .values()
                .any(Value::contains_diagnostic_sensitive_string),
            Value::Deferred(DeferredValue::Interpolation(parts)) => {
                parts.iter().any(|part| match part {
                    InterpolationPart::Literal(value) => value.is_diagnostic_sensitive(),
                    InterpolationPart::Expr(value) => value.contains_diagnostic_sensitive_string(),
                })
            }
            Value::Deferred(
                DeferredValue::FunctionCall { args, .. }
                | DeferredValue::Unavailable { args, .. }
                | DeferredValue::ResolvedFunctionCall { args, .. },
            ) => args.iter().any(|argument| {
                argument
                    .walker_value()
                    .contains_diagnostic_sensitive_string()
            }),
            Value::Deferred(DeferredValue::Access(access)) => {
                access.base().contains_diagnostic_sensitive_string()
                    || matches!(
                        access.step(),
                        PathSegment::Subscript {
                            index: Subscript::Str { key },
                        } if key.is_diagnostic_sensitive()
                    )
            }
            Value::Deferred(DeferredValue::Coalesce { value, default }) => {
                value.contains_diagnostic_sensitive_string()
                    || default.contains_diagnostic_sensitive_string()
            }
            Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
                expression.lhs().contains_diagnostic_sensitive_string()
                    || expression.rhs().contains_diagnostic_sensitive_string()
            }
            Value::Deferred(DeferredValue::Secret(inner)) => {
                let content = inner.value();
                content.visit(|value| value.contains_diagnostic_sensitive_string())
            }
            Value::Concrete(
                ConcreteValue::EnumIdentifier(_)
                | ConcreteValue::CanonicalEnum(_)
                | ConcreteValue::Int(_)
                | ConcreteValue::Float(_)
                | ConcreteValue::Bool(_)
                | ConcreteValue::Duration(_),
            )
            | Value::Deferred(
                DeferredValue::ResourceRef { .. }
                | DeferredValue::BindingRef { .. }
                | DeferredValue::ProviderFunction(_)
                | DeferredValue::Unknown(_),
            ) => false,
            Value::Deferred(DeferredValue::Placeholder(_)) => false,
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }

    /// If this value is on the concrete axis, return a borrowing
    /// projection. Returns `None` for deferred-resolution variants
    /// ([`Value::ResourceRef`], [`Value::BindingRef`],
    /// [`Value::Interpolation`], [`Value::FunctionCall`],
    /// [`Value::Access`], [`Value::Secret`], saved-plan secret
    /// placeholders, and [`Value::Unknown`]).
    ///
    /// Concrete-only sub-systems should consume `Value` exclusively
    /// through this accessor — the returned [`ConcreteValueRef`]
    /// cannot represent a deferred value, so the "deferred leaked
    /// into concrete-only path" bug class becomes structurally
    /// unrepresentable. See RFC #2972.
    pub fn as_concrete(&self) -> Option<ConcreteValueRef<'_, P, B>> {
        match self {
            Value::Concrete(c) => Some(match c {
                ConcreteValue::String(s) => ConcreteValueRef::String(s),
                ConcreteValue::EnumIdentifier(s) => ConcreteValueRef::EnumIdentifier(s),
                ConcreteValue::CanonicalEnum(c) => ConcreteValueRef::CanonicalEnum(c),
                ConcreteValue::Int(n) => ConcreteValueRef::Int(*n),
                ConcreteValue::Float(f) => ConcreteValueRef::Float(*f),
                ConcreteValue::Bool(b) => ConcreteValueRef::Bool(*b),
                ConcreteValue::Duration(d) => ConcreteValueRef::Duration(*d),
                ConcreteValue::List(items) => ConcreteValueRef::List(items),
                ConcreteValue::StringList(items) => ConcreteValueRef::StringList(items),
                ConcreteValue::Map(map) => ConcreteValueRef::Map(map),
            }),
            Value::Deferred(_) => None,
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }

    /// If this value is on the deferred axis, return a borrowing
    /// projection. Returns `None` for concrete variants. Mirror of
    /// [`Self::as_concrete`].
    pub fn as_deferred(&self) -> Option<DeferredValueRef<'_, P, B>> {
        match self {
            Value::Deferred(d) => Some(match d {
                DeferredValue::ProviderFunction(call) => DeferredValueRef::ProviderFunction(call),
                DeferredValue::ModuleIf(deferred) => DeferredValueRef::ModuleIf(deferred),
                DeferredValue::ResourceRef { path } => DeferredValueRef::ResourceRef { path },
                DeferredValue::BindingRef { binding } => DeferredValueRef::BindingRef { binding },
                DeferredValue::Coalesce { value, default } => {
                    DeferredValueRef::Coalesce { value, default }
                }
                DeferredValue::IntegerArithmetic(expression) => {
                    DeferredValueRef::IntegerArithmetic(expression)
                }
                DeferredValue::Interpolation(parts) => DeferredValueRef::Interpolation(parts),
                DeferredValue::FunctionCall {
                    name,
                    args,
                    source_line,
                } => DeferredValueRef::FunctionCall {
                    name,
                    args,
                    source_line: source_line.nonzero(),
                },
                DeferredValue::Unavailable {
                    name,
                    args,
                    reason,
                    source_line,
                } => DeferredValueRef::Unavailable {
                    name: *name,
                    args,
                    reason,
                    source_line: source_line.nonzero(),
                },
                DeferredValue::ResolvedFunctionCall {
                    function,
                    args,
                    source_line,
                    ..
                } => DeferredValueRef::FunctionCall {
                    name: &function.name,
                    args,
                    source_line: source_line.nonzero(),
                },
                DeferredValue::Access(access) => DeferredValueRef::Access {
                    base: access.base(),
                    step: access.step(),
                    source_line: access.source_line(),
                },
                DeferredValue::Secret(inner) => DeferredValueRef::Secret(inner),
                DeferredValue::Unknown(reason) => DeferredValueRef::Unknown(reason),
                DeferredValue::Placeholder(placeholder) => {
                    DeferredValueRef::Placeholder(placeholder)
                }
            }),
            Value::Concrete(_) => None,
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }
}

/// A post-apply read that must be retried during the next refresh.
///
/// This value is stored once in [`PartialReadMarker`] and cloned unchanged
/// into every materialized unknown. Keeping the reason typed prevents state
/// persistence and display wording from classifying the same read differently.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingReRead {
    reason: ReReadReason,
}

impl PendingReRead {
    pub fn new(reason: ReReadReason) -> Self {
        Self { reason }
    }

    pub fn incomplete(detail: impl Into<crate::provider_text::ProviderKey>) -> Self {
        Self::new(ReReadReason::Incomplete {
            detail: detail.into(),
        })
    }

    pub fn read_failed(detail: impl Into<crate::provider_text::ProviderKey>) -> Self {
        Self::new(ReReadReason::ReadFailed {
            detail: detail.into(),
        })
    }

    pub fn not_found() -> Self {
        Self::new(ReReadReason::NotFound)
    }

    pub fn reason(&self) -> &ReReadReason {
        &self.reason
    }
}

/// Why a post-apply read needs another refresh.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReReadReason {
    /// The provider returned only part of the resource state.
    Incomplete {
        detail: crate::provider_text::ProviderKey,
    },
    /// The provider read itself returned an error.
    ReadFailed {
        detail: crate::provider_text::ProviderKey,
    },
    /// The provider read reported that the newly applied resource was absent.
    NotFound,
}

/// Uninhabited placeholder type for values that have crossed every expansion
/// boundary.
///
/// The default [`Value`] is `Value<NoPlaceholder>`, so constructing a parser
/// placeholder or loop slot in an expanded value is rejected by the type
/// checker.
///
/// ```compile_fail,E0308
/// use carina_core::resource::{DeferredValue, ParserPlaceholder, Value};
///
/// let _: Value = Value::Deferred(DeferredValue::Placeholder(
///     ParserPlaceholder::FnParam { name: "input".to_string() },
/// ));
/// ```
///
/// ```compile_fail,E0308
/// use carina_core::resource::{DeferredValue, LoopSlot, Value};
///
/// let _: Value = Value::Deferred(DeferredValue::Placeholder(LoopSlot::Value));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NoPlaceholder {}

/// Parser-stage slots consumed by function evaluation, module expansion, or
/// deferred-loop template construction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParserPlaceholder {
    FnParam {
        name: String,
    },
    ModuleArgument {
        name: String,
        /// Authored reference span and forwarded display name. A declaration
        /// or seed placeholder remains neutral until its first authored use.
        /// This parser metadata is never value data.
        #[serde(skip, default)]
        diagnostic: Box<ModuleArgumentDiagnostic>,
    },
    FnLocal {
        name: String,
    },
    /// A typed loop slot emitted while parsing a deferred for-body. The slot
    /// is transferred to the template-only [`LoopSlot`] stage at the
    /// expansion boundary; its authored binding name is display metadata on
    /// access nodes, never identity.
    Loop(LoopSlot),
    /// Mid-edit empty `${}` interpolation.
    EmptyInterpolation {
        /// Authored file and interpolation range. This metadata follows
        /// inlined values but is never serialized as value data.
        #[serde(skip, default = "DiagnosticSourceSpan::deserialized")]
        source: DiagnosticSourceSpan,
    },
}

impl ParserPlaceholder {
    fn declaration_location(&self) -> Option<&crate::parser::DeclarationLocation> {
        match self {
            Self::ModuleArgument { diagnostic, .. } => diagnostic.declaration_location(),
            Self::EmptyInterpolation { source } => source.declaration_location(),
            Self::FnParam { .. } | Self::FnLocal { .. } | Self::Loop(_) => None,
        }
    }

    /// Authored location for diagnostics, independent of placeholder kind.
    pub fn authored_location(&self) -> Option<(&Path, DiagnosticSourceRange)> {
        match self {
            Self::ModuleArgument { diagnostic, .. } => diagnostic.authored_location(),
            Self::EmptyInterpolation { source } => source.authored_location(),
            Self::FnParam { .. } | Self::FnLocal { .. } | Self::Loop(_) => None,
        }
    }
}

/// Placeholder available only inside a deferred for-loop template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LoopSlot {
    #[serde(rename = "ForKey")]
    Key,
    #[serde(rename = "ForIndex")]
    Index,
    #[serde(rename = "ForValue")]
    Value,
}

/// An admitted prefix whose suffix is allocated during final write preparation.
/// Canonicalization and replacement admission own construction; saved plans can
/// decode the same intent without allocating a name.
///
/// ```compile_fail,E0451
/// use carina_core::resource::PendingPrefixName;
/// let pending = PendingPrefixName { prefix: "a-".into() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "EncodedPendingPrefixName")]
pub struct PendingPrefixName {
    prefix: ValueString,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedPendingPrefixName {
    prefix: ValueString,
}

impl TryFrom<EncodedPendingPrefixName> for PendingPrefixName {
    type Error = &'static str;
    fn try_from(encoded: EncodedPendingPrefixName) -> Result<Self, Self::Error> {
        if encoded.prefix.expose_plaintext().is_empty() {
            return Err("pending name prefix cannot be empty");
        }
        Ok(Self::new(encoded.prefix))
    }
}

impl PendingPrefixName {
    pub(crate) fn new(prefix: ValueString) -> Self {
        assert!(!prefix.expose_plaintext().is_empty());
        Self { prefix }
    }

    pub fn prefix(&self) -> &str {
        self.prefix.expose_plaintext()
    }

    /// A declaration-checking representative; this never selects the issued name.
    pub(crate) fn admission_preview(&self) -> ValueString {
        ValueString::derived_from(
            format!(
                "{}{}",
                self.prefix(),
                "0".repeat(crate::identifier::GENERATED_NAME_SUFFIX_LENGTH)
            ),
            [&self.prefix],
        )
    }

    pub(crate) fn materialize(&self) -> ValueString {
        ValueString::derived_from(
            format!(
                "{}{}",
                self.prefix(),
                crate::identifier::generate_random_suffix()
            ),
            [&self.prefix],
        )
    }
}

/// Why a value remains unknown until apply or a later refresh.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApplyTimeUnknown {
    /// An unfixed prefix-generated name, allocated only at write preparation.
    PendingPrefixName(PendingPrefixName),
    /// An apply completed, but its follow-up read did not resolve the value.
    PendingReRead(PendingReRead),
}

/// A parser slot survived the only fallible parser-to-expanded value
/// transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftoverPlaceholder {
    placeholder: SecretDiagnosticError<Box<ParserPlaceholder>>,
    location: Option<Box<crate::parser::DeclarationLocation>>,
    context: LeftoverPlaceholderContext,
    public_error: Option<SecretInPublicPosition>,
}

impl fmt::Display for LeftoverPlaceholder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(error) = self.public_error {
            return error.fmt(formatter);
        }
        write!(formatter, "{}{}", self.context, self.placeholder)
    }
}

impl std::error::Error for LeftoverPlaceholder {}

struct LocatedLeftoverPlaceholder<'a>(&'a LeftoverPlaceholder);

impl fmt::Display for LocatedLeftoverPlaceholder<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some((source_file, range)) = self
            .0
            .placeholder()
            .and_then(ParserPlaceholder::authored_location)
        {
            write!(
                formatter,
                "{}:{}:{}: ",
                source_file.display(),
                range.start_line(),
                range.start_column(),
            )?;
        }
        self.0.fmt(formatter)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LeftoverPlaceholderContext {
    Value,
    Variable {
        name: String,
    },
    ProviderAttribute {
        provider: String,
        attribute: crate::parser::AttributeKey,
    },
    BackendAttribute {
        backend: String,
        attribute: crate::parser::AttributeKey,
    },
    ModuleCallArgument {
        module_call: String,
        argument: String,
    },
    ArgumentDefault {
        name: String,
    },
    ArgumentValidation {
        name: String,
    },
    ResourceAttribute {
        resource: String,
        attribute: String,
    },
    Export {
        name: String,
    },
    AttributeDefault {
        name: String,
    },
    StateImport {
        target: String,
    },
    Require {
        label: String,
    },
    DeferredForIterable {
        header: String,
    },
    DeferredForAttribute {
        header: String,
        attribute: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopPlaceholderPolicy {
    Reject,
    AllowInDeferredTemplate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModuleArgumentPolicy {
    Reject,
    AllowUntilModuleExpansion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeftoverPlaceholderPolicy {
    loop_slots: LoopPlaceholderPolicy,
    module_arguments: ModuleArgumentPolicy,
}

impl LeftoverPlaceholderPolicy {
    pub(crate) const REJECT_ALL: Self = Self {
        loop_slots: LoopPlaceholderPolicy::Reject,
        module_arguments: ModuleArgumentPolicy::Reject,
    };

    pub(crate) const fn module_expansion_field(allow_module_arguments: bool) -> Self {
        Self {
            loop_slots: LoopPlaceholderPolicy::Reject,
            module_arguments: if allow_module_arguments {
                ModuleArgumentPolicy::AllowUntilModuleExpansion
            } else {
                ModuleArgumentPolicy::Reject
            },
        }
    }

    pub(crate) const fn deferred_template(allow_module_arguments: bool) -> Self {
        Self {
            loop_slots: LoopPlaceholderPolicy::AllowInDeferredTemplate,
            module_arguments: if allow_module_arguments {
                ModuleArgumentPolicy::AllowUntilModuleExpansion
            } else {
                ModuleArgumentPolicy::Reject
            },
        }
    }
}

impl fmt::Display for LeftoverPlaceholderContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value => Ok(()),
            Self::Variable { name } => write!(formatter, "let `{name}`: "),
            Self::ProviderAttribute {
                provider,
                attribute,
            } => write!(formatter, "provider `{provider}` attribute `{attribute}`: "),
            Self::BackendAttribute { backend, attribute } => {
                write!(formatter, "backend `{backend}` attribute `{attribute}`: ")
            }
            Self::ModuleCallArgument {
                module_call,
                argument,
            } => write!(
                formatter,
                "module call `{module_call}` argument `{argument}`: "
            ),
            Self::ArgumentDefault { name } => {
                write!(formatter, "arguments `{name}` default: ")
            }
            Self::ArgumentValidation { name } => {
                write!(formatter, "arguments `{name}` validation: ")
            }
            Self::ResourceAttribute {
                resource,
                attribute,
            } => write!(formatter, "{resource}: attribute `{attribute}`: "),
            Self::Export { name } => write!(formatter, "exports `{name}`: "),
            Self::AttributeDefault { name } => {
                write!(formatter, "attributes `{name}` default: ")
            }
            Self::StateImport { target } => write!(formatter, "import `{target}` id: "),
            Self::Require { label } => write!(formatter, "require `{label}`: "),
            Self::DeferredForIterable { header } => {
                write!(formatter, "deferred `{header}` iterable: ")
            }
            Self::DeferredForAttribute { header, attribute } => {
                write!(formatter, "deferred `{header}` attribute `{attribute}`: ")
            }
        }
    }
}

impl InsideSecret for LeftoverPlaceholder {
    fn inside_secret(mut self) -> Self {
        self.placeholder = SecretDiagnosticError::InsideSecret;
        self
    }
}

impl LeftoverPlaceholder {
    fn new(placeholder: ParserPlaceholder, context: LeftoverPlaceholderContext) -> Self {
        let location = placeholder.declaration_location().cloned().map(Box::new);
        Self {
            placeholder: SecretDiagnosticError::Public(Box::new(placeholder)),
            location,
            context,
            public_error: None,
        }
    }

    /// Render this error with its authored source location when one is known.
    pub fn located(&self) -> impl fmt::Display + '_ {
        LocatedLeftoverPlaceholder(self)
    }

    /// Validate source completeness at the parser-to-expanded boundary.
    pub fn diagnostic(
        &self,
    ) -> Result<crate::parser::Located<&Self>, crate::parser::AnalysisTreeError> {
        let location = self.location.as_deref().ok_or_else(|| {
            crate::parser::AnalysisTreeError::new(
                crate::parser::AnalysisTreeErrorKind::MissingSyntaxProvenance {
                    element: self.to_string(),
                },
            )
        })?;
        Ok(crate::parser::Located::new(location.clone(), self))
    }

    pub fn placeholder(&self) -> Option<&ParserPlaceholder> {
        match &self.placeholder {
            SecretDiagnosticError::Public(placeholder) => Some(placeholder.as_ref()),
            SecretDiagnosticError::InsideSecret => None,
        }
    }

    pub(crate) fn in_resource_attribute(
        mut self,
        resource: impl Into<String>,
        attribute: impl Into<String>,
    ) -> Self {
        self.context = LeftoverPlaceholderContext::ResourceAttribute {
            resource: resource.into(),
            attribute: attribute.into(),
        };
        self
    }

    pub(crate) fn in_export(mut self, name: impl Into<String>) -> Self {
        self.context = LeftoverPlaceholderContext::Export { name: name.into() };
        self
    }

    pub(crate) fn in_attribute_default(mut self, name: impl Into<String>) -> Self {
        self.context = LeftoverPlaceholderContext::AttributeDefault { name: name.into() };
        self
    }
}

/// Every parser-stage placeholder rejected by one file expansion boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftoverPlaceholders(Vec<LeftoverPlaceholder>);

impl LeftoverPlaceholders {
    pub(crate) fn new(errors: Vec<LeftoverPlaceholder>) -> Self {
        debug_assert!(!errors.is_empty());
        Self(errors)
    }

    pub fn errors(&self) -> &[LeftoverPlaceholder] {
        &self.0
    }

    pub fn into_errors(self) -> Vec<LeftoverPlaceholder> {
        self.0
    }
}

impl From<LeftoverPlaceholder> for LeftoverPlaceholders {
    fn from(error: LeftoverPlaceholder) -> Self {
        Self(vec![error])
    }
}

impl fmt::Display for LeftoverPlaceholders {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, error) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            error.fmt(formatter)?;
        }
        Ok(())
    }
}

impl std::error::Error for LeftoverPlaceholders {}

struct LocatedLeftoverPlaceholders<'a>(&'a LeftoverPlaceholders);

impl fmt::Display for LocatedLeftoverPlaceholders<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, error) in self.0.errors().iter().enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            write!(formatter, "{}", error.located())?;
        }
        Ok(())
    }
}

impl LeftoverPlaceholders {
    /// Render every error with its authored source location when one is known.
    pub fn located(&self) -> impl fmt::Display + '_ {
        LocatedLeftoverPlaceholders(self)
    }
}

/// A serialized for-loop slot appeared in an ordinary expanded value instead
/// of a deferred for-loop template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("for-loop placeholder is not allowed outside a deferred for-loop template: {slot}")]
pub struct PlaceholderOutsideTemplate {
    slot: LoopSlot,
}

impl PlaceholderOutsideTemplate {
    pub fn slot(&self) -> LoopSlot {
        self.slot
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("for-loop placeholder must use the saved-plan `Unknown` wire tag: {slot}")]
struct LoopPlaceholderWireTag {
    slot: LoopSlot,
}

impl std::fmt::Display for ParserPlaceholder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FnParam { name } => write!(formatter, "unresolved function parameter: {name}"),
            Self::FnLocal { name } => write!(formatter, "unresolved function local: {name}"),
            Self::ModuleArgument { name, .. } => {
                write!(formatter, "unresolved module argument: {name}")
            }
            Self::Loop(slot) => slot.fmt(formatter),
            Self::EmptyInterpolation { .. } => formatter
                .write_str("empty interpolation `${}` — fill in the expression or remove it"),
        }
    }
}

// Storage kinds are externally sealed. Only reader kinds implement ValueKind.
mod value_shape {
    pub trait Sealed {}
    pub trait ValueShape: Sealed + Clone + std::fmt::Debug {
        type ReferencePayload<B: super::BindingAddress>: Clone + std::fmt::Debug;
        type ConversionPayload<B: super::BindingAddress>: Clone + std::fmt::Debug;
        fn admit_reference<B: super::BindingAddress>(
            _: &Self::ReferencePayload<B>,
        ) -> Result<(), super::SecretInPublicPosition> {
            Err(super::SecretInPublicPosition)
        }
        fn admit_conversion<B: super::BindingAddress>(
            _: &Self::ConversionPayload<B>,
        ) -> Result<(), super::SecretInPublicPosition> {
            Err(super::SecretInPublicPosition)
        }
    }
    #[derive(Clone, Debug)]
    pub enum NoReferencePayload {}
}
pub(crate) use value_shape::Sealed as ValueShapeSealed;
#[doc(hidden)]
pub use value_shape::{NoReferencePayload, ValueShape};

/// Internal reader behavior shared by value stage marker types.
#[doc(hidden)]
pub trait ValueKind: ValueShape + PartialEq + fmt::Display + serde::Serialize {
    fn no_reference_payload<B: BindingAddress>(
        payload: &Self::ReferencePayload<B>,
    ) -> &NoReferencePayload;
    fn no_conversion_payload<B: BindingAddress>(
        payload: &Self::ConversionPayload<B>,
    ) -> &NoReferencePayload;
    fn construct_access<B: BindingAddress>(
        base: Value<Self, B>,
        step: PathSegment,
        source_line: usize,
        policy: AccessMissPolicy,
    ) -> Result<Value<Self, B>, ValueAccessError>;

    /// Rebuild a changed access through this stage's existing access primitive.
    fn rebuild_access<B: BindingAddress>(
        access: &AccessExpr<Self, B>,
        base: Value<Self, B>,
    ) -> Result<Value<Self, B>, ValueAccessError>;
    /// Lifecycle settings follow the same authored-to-expanded phase as values.
    type DirectiveBool<B: BindingAddress>: Clone + fmt::Debug + Default + Send + Sync;
    type DirectivePreventDestroy<B: BindingAddress>: Clone + fmt::Debug + Default + Send + Sync;

    fn rebind_directives<B: BindingAddress, C: BindingAddress>(
        directives: Directives<B, Self>,
        resolve: &mut impl FnMut(B) -> C,
    ) -> Directives<C, Self>;

    fn map_absolute_directive_values(
        directives: &mut Directives<AbsoluteBindingAddress, Self>,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    );

    fn redacted_secret_hash(&self) -> Option<&RedactedSecretHash> {
        None
    }

    fn from_redacted_secret(_hash: RedactedSecretHash) -> Result<Self, &'static str>
    where
        Self: Sized,
    {
        Err("redacted secret is historical evidence; decode it as SnapshotValue")
    }

    fn make_directive_sources_relative(
        _directives: &mut Directives<AbsoluteBindingAddress, Self>,
        _root: &Path,
    ) where
        Self: Sized,
    {
    }

    fn module_argument_name(&self) -> Option<&str> {
        None
    }

    fn loop_slot(&self) -> Option<LoopSlot> {
        None
    }

    fn from_loop_slot(slot: LoopSlot) -> Result<Self, PlaceholderOutsideTemplate>
    where
        Self: Sized,
    {
        Err(PlaceholderOutsideTemplate { slot })
    }

    /// Render the placeholder as a value. This is distinct from [`Display`],
    /// which is also used for typed expansion errors.
    fn render(&self) -> String {
        self.to_string()
    }

    /// Parser-stage placeholders are stable syntax tokens during directory
    /// fixed-point parsing. Runtime/template placeholders deliberately retain
    /// unknown-value equality semantics.
    fn parser_token_eq(&self, _other: &Self) -> bool {
        false
    }
}

mod evaluable_leaf {
    pub trait Sealed {
        fn substitution_kind(&self) -> super::knowledge::SubstitutionKind;
        fn into_preview(self) -> super::ParserPlaceholder;
    }
}

/// A leaf permitted in evaluation, validation, and expansion inputs.
/// Snapshot leaves cannot implement this sealed trait.
pub trait PlaceholderKind: ValueKind + evaluable_leaf::Sealed {
    /// Persisted serde identity used for deferred-secret hash material.
    /// Display wording must not affect this representation.
    #[doc(hidden)]
    fn secret_hash_material(&self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(self)
    }
}
impl PlaceholderKind for NoPlaceholder {}
impl PlaceholderKind for ParserPlaceholder {}
impl PlaceholderKind for LoopSlot {}

impl ValueShapeSealed for NoPlaceholder {}
impl ValueShape for NoPlaceholder {
    type ReferencePayload<B: BindingAddress> = NoReferencePayload;
    type ConversionPayload<B: BindingAddress> = NoReferencePayload;
}
impl ValueKind for NoPlaceholder {
    fn no_reference_payload<B: BindingAddress>(
        payload: &Self::ReferencePayload<B>,
    ) -> &NoReferencePayload {
        payload
    }
    fn no_conversion_payload<B: BindingAddress>(
        payload: &Self::ConversionPayload<B>,
    ) -> &NoReferencePayload {
        payload
    }

    fn construct_access<B: BindingAddress>(
        base: Value<Self, B>,
        step: PathSegment,
        source_line: usize,
        policy: AccessMissPolicy,
    ) -> Result<Value<Self, B>, ValueAccessError> {
        apply_value_path_segment(base, step, source_line, policy)
            .and_then(ValuePathSegmentResult::into_value)
    }

    fn rebuild_access<B: BindingAddress>(
        access: &AccessExpr<Self, B>,
        base: Value<Self, B>,
    ) -> Result<Value<Self, B>, ValueAccessError> {
        access.rebuild_with_base(base, AccessMissPolicy::Error)
    }

    type DirectiveBool<B: BindingAddress> = bool;
    type DirectivePreventDestroy<B: BindingAddress> = PreventDestroy;
    fn rebind_directives<B: BindingAddress, C: BindingAddress>(
        directives: Directives<B, Self>,
        resolve: &mut impl FnMut(B) -> C,
    ) -> Directives<C, Self> {
        directive_expr::rebind_resolved_directives(directives, resolve)
    }
    fn map_absolute_directive_values(
        _directives: &mut Directives<AbsoluteBindingAddress, Self>,
        _map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        // Lifecycle values are already resolved scalars in this phase.
    }
}

impl fmt::Display for NoPlaceholder {
    fn fmt(&self, _formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {}
    }
}

impl fmt::Display for LoopSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Key => "deferred for-binding key",
            Self::Index => "deferred for-binding index",
            Self::Value => "deferred for-binding value",
        })
    }
}

impl ValueShapeSealed for LoopSlot {}
impl ValueShape for LoopSlot {
    type ReferencePayload<B: BindingAddress> = NoReferencePayload;
    type ConversionPayload<B: BindingAddress> = NoReferencePayload;
}
impl ValueKind for LoopSlot {
    fn no_reference_payload<B: BindingAddress>(
        payload: &Self::ReferencePayload<B>,
    ) -> &NoReferencePayload {
        payload
    }
    fn no_conversion_payload<B: BindingAddress>(
        payload: &Self::ConversionPayload<B>,
    ) -> &NoReferencePayload {
        payload
    }

    fn construct_access<B: BindingAddress>(
        base: Value<Self, B>,
        step: PathSegment,
        source_line: usize,
        policy: AccessMissPolicy,
    ) -> Result<Value<Self, B>, ValueAccessError> {
        apply_value_path_segment(base, step, source_line, policy)
            .and_then(ValuePathSegmentResult::into_value)
    }

    fn rebuild_access<B: BindingAddress>(
        access: &AccessExpr<Self, B>,
        base: Value<Self, B>,
    ) -> Result<Value<Self, B>, ValueAccessError> {
        access.rebuild_with_base(base, AccessMissPolicy::Error)
    }

    type DirectiveBool<B: BindingAddress> = LoopDirective<bool, B>;
    type DirectivePreventDestroy<B: BindingAddress> = LoopDirective<PreventDestroy, B>;
    fn rebind_directives<B: BindingAddress, C: BindingAddress>(
        directives: Directives<B, Self>,
        resolve: &mut impl FnMut(B) -> C,
    ) -> Directives<C, Self> {
        directive_expr::rebind_loop_directives(directives, resolve)
    }

    fn make_directive_sources_relative(
        directives: &mut Directives<AbsoluteBindingAddress, Self>,
        root: &Path,
    ) {
        directives.make_sources_relative(root);
    }

    fn loop_slot(&self) -> Option<LoopSlot> {
        Some(*self)
    }

    fn from_loop_slot(slot: LoopSlot) -> Result<Self, PlaceholderOutsideTemplate> {
        Ok(slot)
    }

    fn render(&self) -> String {
        match self {
            Self::Key => "(known after iterable resolves: key)".to_string(),
            Self::Index => "(known after iterable resolves: index)".to_string(),
            Self::Value => "(known after iterable resolves)".to_string(),
        }
    }
    fn map_absolute_directive_values(
        directives: &mut Directives<AbsoluteBindingAddress, Self>,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        directives.map_expression_bindings(&mut |binding| map(&binding));
    }
}

impl ValueShapeSealed for ParserPlaceholder {}
impl ValueShape for ParserPlaceholder {
    type ReferencePayload<B: BindingAddress> = NoReferencePayload;
    type ConversionPayload<B: BindingAddress> = NoReferencePayload;
}
impl ValueKind for ParserPlaceholder {
    fn no_reference_payload<B: BindingAddress>(
        payload: &Self::ReferencePayload<B>,
    ) -> &NoReferencePayload {
        payload
    }
    fn no_conversion_payload<B: BindingAddress>(
        payload: &Self::ConversionPayload<B>,
    ) -> &NoReferencePayload {
        payload
    }

    fn construct_access<B: BindingAddress>(
        base: Value<Self, B>,
        step: PathSegment,
        source_line: usize,
        policy: AccessMissPolicy,
    ) -> Result<Value<Self, B>, ValueAccessError> {
        apply_value_path_segment(base, step, source_line, policy)
            .and_then(ValuePathSegmentResult::into_value)
    }

    fn rebuild_access<B: BindingAddress>(
        access: &AccessExpr<Self, B>,
        base: Value<Self, B>,
    ) -> Result<Value<Self, B>, ValueAccessError> {
        access.rebuild_with_base(base, AccessMissPolicy::Error)
    }

    type DirectiveBool<B: BindingAddress> = Option<DirectiveExpr<B>>;
    type DirectivePreventDestroy<B: BindingAddress> = Option<DirectiveExpr<B>>;
    fn rebind_directives<B: BindingAddress, C: BindingAddress>(
        directives: Directives<B, Self>,
        resolve: &mut impl FnMut(B) -> C,
    ) -> Directives<C, Self> {
        directive_expr::rebind_authored_directives(directives, resolve)
    }
    fn map_absolute_directive_values(
        directives: &mut Directives<AbsoluteBindingAddress, Self>,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        directives.map_expressions(|expression| expression.value.map_absolute_bindings(map));
    }

    fn module_argument_name(&self) -> Option<&str> {
        match self {
            Self::ModuleArgument { name, .. } => Some(name),
            Self::FnParam { .. }
            | Self::FnLocal { .. }
            | Self::Loop(_)
            | Self::EmptyInterpolation { .. } => None,
        }
    }

    fn loop_slot(&self) -> Option<LoopSlot> {
        match self {
            Self::Loop(slot) => Some(*slot),
            Self::FnParam { .. }
            | Self::ModuleArgument { .. }
            | Self::FnLocal { .. }
            | Self::EmptyInterpolation { .. } => None,
        }
    }

    fn from_loop_slot(slot: LoopSlot) -> Result<Self, PlaceholderOutsideTemplate> {
        Ok(Self::Loop(slot))
    }

    fn render(&self) -> String {
        match self {
            Self::FnParam { name } => format!("(unresolved function parameter: {name})"),
            Self::FnLocal { name } => format!("(unresolved function local: {name})"),
            Self::ModuleArgument { name, .. } => {
                format!("(unresolved module argument: {name})")
            }
            Self::Loop(slot) => slot.render(),
            Self::EmptyInterpolation { .. } => "(empty interpolation)".to_string(),
        }
    }

    fn parser_token_eq(&self, other: &Self) -> bool {
        self == other
    }
}

impl<P: ValueKind, B: BindingAddress> Value<P, B> {
    /// Clone this value into the placeholder-free stage, returning `None` if
    /// any placeholder remains anywhere in the tree.
    pub fn to_expanded(&self) -> Option<Value<NoPlaceholder, B>>
    where
        P: PlaceholderKind,
    {
        self.clone()
            .try_map_placeholder::<NoPlaceholder, ()>(&mut |_placeholder| Err(()))
            .ok()
    }

    /// Convert a value whose tree contains neither a stage placeholder nor a
    /// binding-bearing node into the absolute binding phase without inventing
    /// an address. Provider validation uses this only after withholding every
    /// unresolved authored expression.
    pub(crate) fn try_into_address_free_absolute(self) -> Option<Value<P, AbsoluteBindingAddress>> {
        match self {
            Value::Concrete(value) => Some(Value::Concrete(match value {
                ConcreteValue::String(value) => ConcreteValue::String(value),
                ConcreteValue::EnumIdentifier(value) => ConcreteValue::EnumIdentifier(value),
                ConcreteValue::CanonicalEnum(value) => ConcreteValue::CanonicalEnum(value),
                ConcreteValue::Int(value) => ConcreteValue::Int(value),
                ConcreteValue::Float(value) => ConcreteValue::Float(value),
                ConcreteValue::Bool(value) => ConcreteValue::Bool(value),
                ConcreteValue::Duration(value) => ConcreteValue::Duration(value),
                ConcreteValue::List(values) => ConcreteValue::List(
                    values
                        .into_iter()
                        .map(Value::try_into_address_free_absolute)
                        .collect::<Option<Vec<_>>>()?,
                ),
                ConcreteValue::StringList(values) => ConcreteValue::StringList(values),
                ConcreteValue::Map(values) => ConcreteValue::Map(
                    values
                        .into_iter()
                        .map(|(name, value)| {
                            value
                                .try_into_address_free_absolute()
                                .map(|value| (name, value))
                        })
                        .collect::<Option<IndexMap<_, _>>>()?,
                ),
            })),
            Value::Deferred(DeferredValue::Secret(value)) => {
                Some(Value::Deferred(DeferredValue::Secret(
                    value
                        .try_map(|value| value.clone().try_into_address_free_absolute().ok_or(()))
                        .ok()?,
                )))
            }
            Value::Deferred(
                DeferredValue::ModuleIf(_)
                | DeferredValue::ResourceRef { path: _ }
                | DeferredValue::BindingRef { binding: _ }
                | DeferredValue::Coalesce {
                    value: _,
                    default: _,
                }
                | DeferredValue::IntegerArithmetic(_)
                | DeferredValue::Interpolation(_)
                | DeferredValue::FunctionCall {
                    name: _,
                    args: _,
                    source_line: _,
                }
                | DeferredValue::Unavailable {
                    name: _,
                    args: _,
                    reason: _,
                    source_line: _,
                }
                | DeferredValue::ResolvedFunctionCall {
                    function: _,
                    functions: _,
                    args: _,
                    source_line: _,
                }
                | DeferredValue::Access(_)
                | DeferredValue::ProviderFunction(_)
                | DeferredValue::Unknown(_)
                | DeferredValue::Placeholder(_),
            ) => None,
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(&never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(&never) {}
            }
        }
    }

    pub(crate) fn references_loop_slot(&self) -> bool {
        let mut found = false;
        self.visit_placeholders(&mut |placeholder, _| found |= placeholder.loop_slot().is_some());
        found
    }

    pub(crate) fn visit_placeholders(&self, visitor: &mut impl FnMut(&P, DiagnosticScope)) {
        self.visit_placeholders_in_scope(DiagnosticScope::Public, visitor);
    }

    fn visit_placeholders_in_scope(
        &self,
        scope: DiagnosticScope,
        visitor: &mut impl FnMut(&P, DiagnosticScope),
    ) {
        match self {
            Value::Deferred(DeferredValue::Placeholder(placeholder)) => visitor(placeholder, scope),
            Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
                for value in deferred.values() {
                    value.visit_placeholders_in_scope(scope, visitor);
                }
            }
            Value::Concrete(ConcreteValue::List(values)) => {
                for value in values {
                    value.visit_placeholders_in_scope(scope, visitor);
                }
            }
            Value::Concrete(ConcreteValue::Map(values)) => {
                for value in values.values() {
                    value.visit_placeholders_in_scope(scope, visitor);
                }
            }
            Value::Deferred(DeferredValue::Coalesce { value, default }) => {
                value.visit_placeholders_in_scope(scope, visitor);
                default.visit_placeholders_in_scope(scope, visitor);
            }
            Value::Deferred(DeferredValue::Interpolation(parts)) => {
                for part in parts {
                    if let InterpolationPart::Expr(value) = part {
                        value.visit_placeholders_in_scope(scope, visitor);
                    }
                }
            }
            Value::Deferred(
                DeferredValue::FunctionCall { args, .. }
                | DeferredValue::Unavailable { args, .. }
                | DeferredValue::ResolvedFunctionCall { args, .. },
            ) => {
                for argument in args {
                    argument.operand.visit_values(&mut |value| {
                        value.visit_placeholders_in_scope(scope, visitor);
                    });
                }
            }
            Value::Deferred(DeferredValue::Access(access)) => {
                access.base().visit_placeholders_in_scope(scope, visitor);
            }
            Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
                expression.lhs().visit_placeholders_in_scope(scope, visitor);
                expression.rhs().visit_placeholders_in_scope(scope, visitor);
            }
            Value::Deferred(DeferredValue::Secret(value)) => {
                value.visit_plaintext_reference_inventory(|value, scope| {
                    value.visit_placeholders_in_scope(scope, visitor)
                });
            }
            Value::Concrete(
                ConcreteValue::String(_)
                | ConcreteValue::EnumIdentifier(_)
                | ConcreteValue::CanonicalEnum(_)
                | ConcreteValue::Int(_)
                | ConcreteValue::Float(_)
                | ConcreteValue::Bool(_)
                | ConcreteValue::Duration(_)
                | ConcreteValue::StringList(_),
            )
            | Value::Deferred(
                DeferredValue::ResourceRef { .. }
                | DeferredValue::BindingRef { .. }
                | DeferredValue::ProviderFunction(_)
                | DeferredValue::Unknown(_),
            ) => {}
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }

    pub(crate) fn try_map_placeholder<
        Q: ValueKind,
        E: InsideSecret + From<SecretInPublicPosition>,
    >(
        self,
        map: &mut dyn FnMut(P) -> Result<Value<Q, B>, E>,
    ) -> Result<Value<Q, B>, E> {
        let map_argument = |argument: FunctionArgument<P, B>,
                            map: &mut dyn FnMut(P) -> Result<Value<Q, B>, E>|
         -> Result<FunctionArgument<Q, B>, E> {
            let operand = argument
                .operand
                .try_map_stage(&mut |value| value.try_map_placeholder(map))?;
            Ok(FunctionArgument { operand })
        };

        Ok(match self {
            Self::Deferred(DeferredValue::ProviderFunction(call)) => {
                Value::Deferred(DeferredValue::ProviderFunction(call))
            }

            Self::Deferred(DeferredValue::ModuleIf(deferred)) => {
                Value::Deferred(DeferredValue::ModuleIf(Box::new(
                    deferred.try_map_stage(|value| value.try_map_placeholder(map))?,
                )))
            }
            Self::Concrete(ConcreteValue::String(value)) => {
                Value::Concrete(ConcreteValue::String(value))
            }
            Self::Concrete(ConcreteValue::EnumIdentifier(value)) => {
                Value::Concrete(ConcreteValue::EnumIdentifier(value))
            }
            Self::Concrete(ConcreteValue::CanonicalEnum(value)) => {
                Value::Concrete(ConcreteValue::CanonicalEnum(value))
            }
            Self::Concrete(ConcreteValue::Int(value)) => Value::Concrete(ConcreteValue::Int(value)),
            Self::Concrete(ConcreteValue::Float(value)) => {
                Value::Concrete(ConcreteValue::Float(value))
            }
            Self::Concrete(ConcreteValue::Bool(value)) => {
                Value::Concrete(ConcreteValue::Bool(value))
            }
            Self::Concrete(ConcreteValue::Duration(value)) => {
                Value::Concrete(ConcreteValue::Duration(value))
            }
            Self::Concrete(ConcreteValue::List(values)) => Value::Concrete(ConcreteValue::List(
                values
                    .into_iter()
                    .map(|value| value.try_map_placeholder(map))
                    .collect::<Result<_, _>>()?,
            )),
            Self::Concrete(ConcreteValue::StringList(values)) => {
                Value::Concrete(ConcreteValue::StringList(values))
            }
            Self::Concrete(ConcreteValue::Map(values)) => Value::Concrete(ConcreteValue::Map(
                values
                    .into_iter()
                    .map(|(name, value)| Ok((name, value.try_map_placeholder(map)?)))
                    .collect::<Result<_, E>>()?,
            )),
            Self::Deferred(DeferredValue::ResourceRef { path }) => {
                Value::Deferred(DeferredValue::ResourceRef { path })
            }
            Self::Deferred(DeferredValue::BindingRef { binding }) => {
                Value::Deferred(DeferredValue::BindingRef { binding })
            }
            Self::Deferred(DeferredValue::Coalesce { value, default }) => {
                Value::Deferred(DeferredValue::Coalesce {
                    value: Box::new(value.try_map_placeholder(map)?),
                    default: Box::new(default.try_map_placeholder(map)?),
                })
            }
            Self::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
                Value::Deferred(DeferredValue::IntegerArithmetic(
                    expression.try_map_stage(|value| value.try_map_placeholder(map))?,
                ))
            }
            Self::Deferred(DeferredValue::Interpolation(parts)) => {
                Value::Deferred(DeferredValue::Interpolation(
                    parts
                        .into_iter()
                        .map(|part| match part {
                            InterpolationPart::Literal(value) => {
                                Ok(InterpolationPart::Literal(value))
                            }
                            InterpolationPart::Expr(value) => {
                                Ok(InterpolationPart::Expr(value.try_map_placeholder(map)?))
                            }
                        })
                        .collect::<Result<_, E>>()?,
                ))
            }
            Self::Deferred(DeferredValue::FunctionCall {
                name,
                args,
                source_line,
            }) => Value::Deferred(DeferredValue::FunctionCall {
                name,
                args: args
                    .into_iter()
                    .map(|argument| map_argument(argument, map))
                    .collect::<Result<_, _>>()?,
                source_line,
            }),
            Self::Deferred(DeferredValue::Unavailable {
                name,
                args,
                reason,
                source_line,
            }) => Value::Deferred(DeferredValue::Unavailable {
                name,
                args: args
                    .into_iter()
                    .map(|argument| map_argument(argument, map))
                    .collect::<Result<_, _>>()?,
                reason,
                source_line,
            }),
            Self::Deferred(DeferredValue::ResolvedFunctionCall {
                function,
                functions,
                args,
                source_line,
            }) => Value::Deferred(DeferredValue::ResolvedFunctionCall {
                function,
                functions,
                args: args
                    .into_iter()
                    .map(|argument| map_argument(argument, map))
                    .collect::<Result<_, _>>()?,
                source_line,
            }),
            Self::Deferred(DeferredValue::Access(access)) => {
                Value::Deferred(DeferredValue::Access(AccessExpr {
                    base: Box::new(access.base.try_map_placeholder(map)?),
                    step: access.step,
                    source_line: access.source_line,
                    display_root: access.display_root,
                    reference: access.reference,
                }))
            }
            Self::Deferred(DeferredValue::Secret(value)) => Value::Deferred(DeferredValue::Secret(
                value.try_map(|value| value.clone().try_map_placeholder(map))?,
            )),
            Self::Deferred(DeferredValue::Unknown(reason)) => {
                Value::Deferred(DeferredValue::Unknown(reason))
            }
            Self::Deferred(DeferredValue::Placeholder(placeholder)) => map(placeholder)?,
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(&never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(&never) {}
            }
        })
    }
}

impl<B: BindingAddress> Value<NoPlaceholder, B> {
    pub(crate) fn into_placeholder_type<P: ValueKind>(self) -> Value<P, B> {
        match self.try_map_placeholder::<P, SecretInPublicPosition>(&mut |never| match never {}) {
            Ok(value) => value,
            Err(_) => unreachable!("placeholder-free lift preserves public arguments"),
        }
    }
}

impl<B: BindingAddress> Value<ParserPlaceholder, B> {
    pub(crate) fn collect_leftover_placeholders(
        &self,
        context: LeftoverPlaceholderContext,
        policy: LeftoverPlaceholderPolicy,
        errors: &mut Vec<LeftoverPlaceholder>,
    ) {
        self.visit_placeholders(&mut |placeholder, scope| {
            let allowed = match placeholder {
                ParserPlaceholder::Loop(_) => {
                    policy.loop_slots == LoopPlaceholderPolicy::AllowInDeferredTemplate
                }
                ParserPlaceholder::ModuleArgument { .. } => {
                    policy.module_arguments == ModuleArgumentPolicy::AllowUntilModuleExpansion
                }
                ParserPlaceholder::FnParam { .. }
                | ParserPlaceholder::FnLocal { .. }
                | ParserPlaceholder::EmptyInterpolation { .. } => false,
            };
            if allowed {
                return;
            }
            errors.push(scope.protect_error(LeftoverPlaceholder::new(
                placeholder.clone(),
                context.clone(),
            )));
        });
    }

    pub fn into_expanded(self) -> Result<Value<NoPlaceholder, B>, LeftoverPlaceholder> {
        self.try_map_placeholder(&mut |placeholder| {
            Err(LeftoverPlaceholder::new(
                placeholder,
                LeftoverPlaceholderContext::Value,
            ))
        })
    }

    pub(crate) fn into_loop_template(self) -> Result<Value<LoopSlot, B>, LeftoverPlaceholder> {
        self.try_map_placeholder(&mut |placeholder| match placeholder {
            ParserPlaceholder::Loop(slot) => Ok(Value::Deferred(DeferredValue::Placeholder(slot))),
            placeholder => Err(LeftoverPlaceholder::new(
                placeholder,
                LeftoverPlaceholderContext::Value,
            )),
        })
    }
}

/// Cross a string-keyed value map into the expanded stage. Resource owners
/// may supply their id so leftover placeholders retain attribute context.
pub fn into_expanded_value_map<C, B: BindingAddress>(
    values: impl IntoIterator<Item = (String, Value<ParserPlaceholder, B>)>,
    resource: Option<&ResourceId>,
) -> Result<C, LeftoverPlaceholder>
where
    C: FromIterator<(String, Value<NoPlaceholder, B>)>,
{
    values
        .into_iter()
        .map(|(name, value)| {
            value
                .into_expanded()
                .map(|value| (name.clone(), value))
                .map_err(|error| match resource {
                    Some(resource) => error.in_resource_attribute(resource.to_string(), name),
                    None => error,
                })
        })
        .collect()
}

/// A part of a string interpolation expression
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "P: ValueKind, B: Serialize",
    deserialize = "P: ValueKind + Deserialize<'de>, B: Deserialize<'de>"
))]
pub enum InterpolationPart<
    P: ValueShape = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    /// Literal text segment
    Literal(ValueString),
    /// An expression to be evaluated and converted to string
    Expr(Value<P, B>),
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for InterpolationPart<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Literal(left_0), Self::Literal(right_0)) => left_0 == right_0,
            (Self::Expr(left_0), Self::Expr(right_0)) => {
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            (Self::Literal(_left_0), Self::Expr(_right_0)) => false,
            (Self::Expr(_left_0), Self::Literal(_right_0)) => false,
        }
    }
}

pub type AuthoredDeferredValue = DeferredValue<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedDeferredValue = DeferredValue<NoPlaceholder, AbsoluteBindingAddress>;
pub type AuthoredInterpolationPart = InterpolationPart<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedInterpolationPart = InterpolationPart<NoPlaceholder, AbsoluteBindingAddress>;

impl<P: ValueKind> Value<P, RelativeBindingName> {
    pub fn resource_ref(
        binding_name: impl Into<RelativeBindingName>,
        attribute_name: impl Into<String>,
        field_path: Vec<String>,
    ) -> Self {
        Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::with_fields(binding_name, attribute_name, field_path),
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn resolve_root(self, scope: &RootScope) -> Value<P, AbsoluteBindingAddress> {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    #[cfg(feature = "test-utils")]
    pub fn resolve_root_for_test(self) -> Value<P, AbsoluteBindingAddress> {
        self.resolve_root(&RootScope::new())
    }

    pub fn resolve_module(self, scope: &ModuleInstanceScope) -> Value<P, AbsoluteBindingAddress> {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> Value<P, AbsoluteBindingAddress> {
        self.map_bindings(resolve)
    }
}

impl<P: ValueKind> Value<P, AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        *self = self.clone().map_bindings(&mut |binding| map(&binding));
    }
}

#[cfg(test)]
impl Value<NoPlaceholder, AbsoluteBindingAddress> {
    pub fn root_resource_ref(
        binding_name: impl Into<String>,
        attribute_name: impl Into<String>,
        field_path: Vec<String>,
    ) -> Self {
        Value::<NoPlaceholder, RelativeBindingName>::resource_ref(
            RelativeBindingName::new(binding_name.into()),
            attribute_name,
            field_path,
        )
        .resolve_root(&RootScope::new())
    }
}

impl<P: ValueKind, B: BindingAddress> Value<P, B> {
    pub(crate) fn map_bindings<T: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> T,
    ) -> Value<P, T> {
        self.map_bindings_in(&mut BindingMapper::new(map))
    }

    pub(crate) fn map_bindings_in<T: BindingAddress>(
        self,
        map: &mut BindingMapper<'_, B, T>,
    ) -> Value<P, T> {
        match self {
            Value::Deferred(DeferredValue::ProviderFunction(call)) => {
                Value::Deferred(DeferredValue::ProviderFunction(call))
            }

            Value::Concrete(value) => Value::Concrete(value.map_bindings_in(map)),
            Value::Deferred(value) => Value::Deferred(value.map_bindings_in(map)),
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(&never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(&never) {}
            }
        }
    }
}

impl<P: ValueKind, B: BindingAddress> ConcreteValue<P, B> {
    fn map_bindings_in<T: BindingAddress>(
        self,
        map: &mut BindingMapper<'_, B, T>,
    ) -> ConcreteValue<P, T> {
        match self {
            ConcreteValue::String(value) => ConcreteValue::String(value),
            ConcreteValue::EnumIdentifier(value) => ConcreteValue::EnumIdentifier(value),
            ConcreteValue::CanonicalEnum(value) => ConcreteValue::CanonicalEnum(value),
            ConcreteValue::Int(value) => ConcreteValue::Int(value),
            ConcreteValue::Float(value) => ConcreteValue::Float(value),
            ConcreteValue::Bool(value) => ConcreteValue::Bool(value),
            ConcreteValue::Duration(value) => ConcreteValue::Duration(value),
            ConcreteValue::List(values) => ConcreteValue::List(
                values
                    .into_iter()
                    .map(|value| value.map_bindings_in(map))
                    .collect(),
            ),
            ConcreteValue::StringList(values) => ConcreteValue::StringList(values),
            ConcreteValue::Map(values) => ConcreteValue::Map(
                values
                    .into_iter()
                    .map(|(name, value)| (name, value.map_bindings_in(map)))
                    .collect(),
            ),
        }
    }
}

impl<P: ValueKind> FunctionArgument<P, RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> FunctionArgument<P, AbsoluteBindingAddress> {
        self.map_bindings(resolve)
    }
}

impl<P: ValueKind> FunctionArgument<P, AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        self.operand.map_absolute_bindings(map);
    }
}

impl<P: ValueKind, B: BindingAddress> FunctionArgument<P, B> {
    fn map_bindings<T: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> T,
    ) -> FunctionArgument<P, T> {
        self.map_bindings_in(&mut BindingMapper::new(map))
    }

    fn map_bindings_in<T: BindingAddress>(
        self,
        map: &mut BindingMapper<'_, B, T>,
    ) -> FunctionArgument<P, T> {
        let Self { operand } = self;
        FunctionArgument {
            operand: operand.map_bindings_in(map),
        }
    }
}

impl<P: ValueKind, B: BindingAddress> StructuralOperand<P, B> {
    pub(crate) fn map_bindings<T: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> T,
    ) -> StructuralOperand<P, T> {
        self.map_bindings_in(&mut BindingMapper::new(map))
    }

    pub(crate) fn map_bindings_in<T: BindingAddress>(
        self,
        map: &mut BindingMapper<'_, B, T>,
    ) -> StructuralOperand<P, T> {
        match self {
            StructuralOperand::Value { value, access_base } => StructuralOperand::Value {
                value: value.map_bindings_in(map),
                access_base: access_base.map(|value| value.map_bindings_in(map)),
            },
            StructuralOperand::Handle {
                handle,
                access_base,
            } => StructuralOperand::Handle {
                handle: handle.map_bindings(&mut |binding| map.binding(binding)),
                access_base: access_base.map_bindings_in(map),
            },
            StructuralOperand::Parameter { name, access_base } => StructuralOperand::Parameter {
                name,
                access_base: access_base.map_bindings_in(map),
            },
        }
    }
}

impl<P: ValueKind> StructuralOperand<P, AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        *self = self.clone().map_bindings(&mut |binding| map(&binding));
    }
}

impl<P: ValueKind, B: BindingAddress> DeferredValue<P, B> {
    fn map_bindings_in<T: BindingAddress>(
        self,
        map: &mut BindingMapper<'_, B, T>,
    ) -> DeferredValue<P, T> {
        match self {
            DeferredValue::ProviderFunction(call) => DeferredValue::ProviderFunction(call),
            DeferredValue::ModuleIf(deferred) => {
                DeferredValue::ModuleIf(Box::new(deferred.map_bindings_in(map)))
            }
            DeferredValue::ResourceRef { path } => DeferredValue::ResourceRef {
                path: path.map_bindings(&mut |binding| map.binding(binding)),
            },
            DeferredValue::BindingRef { binding } => DeferredValue::BindingRef {
                binding: map.binding(binding),
            },
            DeferredValue::Coalesce { value, default } => DeferredValue::Coalesce {
                value: Box::new(value.map_bindings_in(map)),
                default: Box::new(default.map_bindings_in(map)),
            },
            DeferredValue::IntegerArithmetic(expression) => {
                DeferredValue::IntegerArithmetic(expression.map_bindings_in(map))
            }
            DeferredValue::Interpolation(parts) => DeferredValue::Interpolation(
                parts
                    .into_iter()
                    .map(|part| match part {
                        InterpolationPart::Literal(value) => InterpolationPart::Literal(value),
                        InterpolationPart::Expr(value) => {
                            InterpolationPart::Expr(value.map_bindings_in(map))
                        }
                    })
                    .collect(),
            ),
            DeferredValue::FunctionCall {
                name,
                args,
                source_line,
            } => DeferredValue::FunctionCall {
                name,
                args: args
                    .into_iter()
                    .map(|argument| argument.map_bindings_in(map))
                    .collect(),
                source_line,
            },
            DeferredValue::Unavailable {
                name,
                args,
                reason,
                source_line,
            } => DeferredValue::Unavailable {
                name,
                args: args
                    .into_iter()
                    .map(|argument| argument.map_bindings_in(map))
                    .collect(),
                reason,
                source_line,
            },
            DeferredValue::ResolvedFunctionCall {
                function,
                functions,
                args,
                source_line,
            } => {
                let function = map.definition(function);
                let functions = map.scope(functions);
                DeferredValue::ResolvedFunctionCall {
                    function,
                    functions,
                    args: args
                        .into_iter()
                        .map(|argument| argument.map_bindings_in(map))
                        .collect(),
                    source_line,
                }
            }
            DeferredValue::Access(access) => {
                let AccessExpr {
                    base,
                    step,
                    source_line,
                    display_root,
                    reference,
                } = access;
                DeferredValue::Access(AccessExpr {
                    base: Box::new(base.map_bindings_in(map)),
                    step,
                    source_line,
                    display_root,
                    reference,
                })
            }
            DeferredValue::Secret(value) => DeferredValue::Secret(
                value
                    .try_map(|value| {
                        Ok::<_, std::convert::Infallible>(value.clone().map_bindings_in(map))
                    })
                    .unwrap(),
            ),
            DeferredValue::Unknown(reason) => DeferredValue::Unknown(reason),
            DeferredValue::Placeholder(placeholder) => DeferredValue::Placeholder(placeholder),
        }
    }
}

/// Body of `Value::canonicalize_in_place` for the `Interpolation` arm:
/// fold simple `Expr(scalar)` into a `Literal` (consuming the scalar's
/// string), merge adjacent `Literal`s, and collapse the result to
/// `Value::String` when no `Expr` parts remain.
fn canonicalize_interpolation<P: PlaceholderKind, B: BindingAddress>(
    parts: Vec<InterpolationPart<P, B>>,
) -> Value<P, B> {
    let mut merged: Vec<InterpolationPart<P, B>> = Vec::with_capacity(parts.len());
    for part in parts {
        let next = match part {
            InterpolationPart::Literal(s) => InterpolationPart::Literal(s),
            InterpolationPart::Expr(mut v) => {
                v.canonicalize_in_place();
                let literal = v
                    .knowledge(&knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .ok()
                    .and_then(|knowledge| knowledge.into_known().ok())
                    .as_ref()
                    .and_then(value_into_literal);
                match literal {
                    Some(s) => InterpolationPart::Literal(s),
                    None => InterpolationPart::Expr(v),
                }
            }
        };
        match (merged.last_mut(), next) {
            (Some(InterpolationPart::Literal(prev)), InterpolationPart::Literal(s)) => {
                prev.push_derived(&s);
            }
            (_, p) => merged.push(p),
        }
    }

    if merged.is_empty() {
        Value::Concrete(ConcreteValue::String("".into()))
    } else if merged.len() == 1 {
        // Pop the sole element. If it is a Literal, we collapse to
        // `Value::String`; otherwise it is a non-foldable Expr and we
        // rebuild the single-element Interpolation.
        match merged.pop().expect("len == 1") {
            InterpolationPart::Literal(s) => Value::Concrete(ConcreteValue::String(s)),
            expr @ InterpolationPart::Expr(_) => {
                merged.push(expr);
                Value::Deferred(DeferredValue::Interpolation(merged))
            }
        }
    } else {
        Value::Deferred(DeferredValue::Interpolation(merged))
    }
}

/// Fold public scalar interpolation inputs. Protected subtrees remain opaque.
fn value_into_literal<P: PlaceholderKind, B: BindingAddress>(
    v: &knowledge::KnownValue<'_, P, B>,
) -> Option<ValueString> {
    use knowledge::KnownView;
    v.visit(
        |v| match v {
            KnownView::String(s) => Some(s.clone()),
            KnownView::Int(n) => Some(n.to_string().into()),
            KnownView::Float(n) => Some(n.to_string().into()),
            KnownView::Bool(n) => Some(n.to_string().into()),
            KnownView::EnumIdentifier(_)
            | KnownView::CanonicalEnum(_)
            | KnownView::Duration(_)
            | KnownView::List(_)
            | KnownView::StringList(_)
            | KnownView::Map(_) => None,
        },
        |_| None,
    )
}

/// Whether a resource reference must exist or is the value tested by `??`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceRefUsage {
    Required,
    CoalesceValue,
}

impl<P: ValueKind, B: BindingAddress> Value<P, B> {
    /// Recursively normalize this `Value` so that downstream code does not
    /// have to handle redundant `Interpolation` shapes.
    ///
    /// Applied bottom-up:
    ///
    /// - Adjacent `InterpolationPart::Literal`s are merged.
    /// - `InterpolationPart::Expr(v)` whose `v` is a bare `String`/`Int`/
    ///   `Float`/`Bool` is folded into a `Literal`, then merged with
    ///   neighbors per the previous rule. A scalar `Secret(_)` is folded
    ///   through its inner value and the completed interpolation is wrapped
    ///   in `Secret`, preserving redaction while allowing static evaluation.
    /// - An `Interpolation` whose parts collapse to a single `Literal` is
    ///   replaced with `Value::String(s)`.
    ///
    /// `List`, `Map`, `Secret`, `FunctionCall`, and `Access` recurse into their
    /// children at the `Value` level. Other variants are returned
    /// unchanged. The transformation is idempotent.
    ///
    /// See #2227.
    pub fn canonicalize(mut self) -> Value<P, B>
    where
        P: PlaceholderKind,
    {
        self.canonicalize_in_place();
        self
    }

    /// In-place variant of [`Self::canonicalize`]. Useful when the caller
    /// only has a `&mut Value` (e.g. inside `IndexMap::values_mut()`).
    pub fn canonicalize_in_place(&mut self)
    where
        P: PlaceholderKind,
    {
        match self {
            Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
                **deferred = deferred.map(|value| {
                    let mut value = value.clone();
                    value.canonicalize_in_place();
                    value
                });
            }
            Value::Concrete(ConcreteValue::List(items)) => {
                for item in items {
                    item.canonicalize_in_place();
                }
            }
            Value::Concrete(ConcreteValue::Map(map)) => {
                for v in map.values_mut() {
                    v.canonicalize_in_place();
                }
            }
            Value::Deferred(DeferredValue::Secret(inner)) => {
                *inner = inner
                    .try_map(|value| {
                        let mut value = value.clone();
                        value.canonicalize_in_place();
                        Ok::<_, std::convert::Infallible>(value)
                    })
                    .unwrap();
            }
            Value::Deferred(DeferredValue::Coalesce { value, default }) => {
                value.canonicalize_in_place();
                default.canonicalize_in_place();
            }
            Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
                let expression = expression.clone();
                let original =
                    Value::Deferred(DeferredValue::IntegerArithmetic(expression.clone()));
                let mut lhs = expression.lhs().clone();
                let mut rhs = expression.rhs().clone();
                lhs.canonicalize_in_place();
                rhs.canonicalize_in_place();
                *self = expression
                    .evaluate_with_operands(lhs, rhs)
                    .unwrap_or(original);
            }
            Value::Deferred(
                DeferredValue::FunctionCall { args, .. }
                | DeferredValue::Unavailable { args, .. }
                | DeferredValue::ResolvedFunctionCall { args, .. },
            ) => {
                for arg in args {
                    arg.try_mutate_values(|value| {
                        value.canonicalize_in_place();
                        Ok::<_, SecretInPublicPosition>(())
                    })
                    .expect("canonicalization preserves public arguments");
                }
            }
            Value::Deferred(DeferredValue::Access(access)) => {
                let access = access.clone();
                let mut base = access.base().clone();
                base.canonicalize_in_place();
                if let Ok(rebuilt) = access.rebuild_with_base(base, AccessMissPolicy::Error) {
                    *self = rebuilt;
                }
            }
            Value::Deferred(DeferredValue::Interpolation(_)) => {
                // Move the parts out so we can consume and rebuild them.
                let parts = match std::mem::replace(
                    self,
                    Value::Deferred(DeferredValue::Interpolation(Vec::new())),
                ) {
                    Value::Deferred(DeferredValue::Interpolation(parts)) => parts,
                    _ => unreachable!("matched Value::Interpolation"),
                };
                *self = canonicalize_interpolation(parts);
            }
            _ => {}
        }
    }

    /// If this is a `ResourceRef`, returns the binding name.
    pub fn ref_binding(&self) -> Option<&str> {
        match self {
            Value::Deferred(DeferredValue::ResourceRef { path }) => Some(path.binding()),
            _ => None,
        }
    }

    /// If this is a `ResourceRef`, returns the attribute name.
    pub fn ref_attribute(&self) -> Option<&str> {
        match self {
            Value::Deferred(DeferredValue::ResourceRef { path }) => Some(path.attribute()),
            _ => None,
        }
    }

    /// If this is a `ResourceRef`, returns the ordered path segments
    /// past `binding.attribute`. carina#3025.
    pub fn ref_segments(&self) -> Option<&[PathSegment]> {
        match self {
            Value::Deferred(DeferredValue::ResourceRef { path }) => Some(path.segments()),
            _ => None,
        }
    }

    /// Walk resource dependency keys, preserving coalesce usage and traversal order.
    /// Companion: [`Self::visit_binding_refs`] for bare binding dependencies.
    ///
    /// ```compile_fail
    /// use carina_core::resource::Value;
    /// fn render(value: &Value) {
    ///     value.visit_resource_refs(&mut |identity, _| { let _ = identity.to_dot_string(); });
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use carina_core::resource::Value;
    /// fn render(value: &Value) {
    ///     value.visit_resource_refs(&mut |identity, _| { let _ = format!("{}", identity.attribute_key()); });
    /// }
    /// ```
    pub fn visit_resource_refs(
        &self,
        f: &mut impl FnMut(DependencyResourceRef<'_, B>, ResourceRefUsage),
    ) {
        self.visit_resource_refs_in_scope(
            ResourceRefUsage::Required,
            DiagnosticScope::Public,
            &mut |path, usage, _| f(DependencyResourceRef::new(path), usage),
        );
    }

    /// Walk references whose diagnostic spelling is available only through `DiagnosticPath`.
    ///
    /// ```compile_fail
    /// use carina_core::resource::Value;
    /// fn render(value: &Value) {
    ///     value.visit_resource_refs_for_diagnostics(&mut |reference, _| { let _ = reference.binding_address(); });
    /// }
    /// ```
    pub fn visit_resource_refs_for_diagnostics(
        &self,
        f: &mut impl FnMut(ScopedResourceRef<'_, B>, ResourceRefUsage),
    ) {
        self.visit_resource_refs_in_scope(
            ResourceRefUsage::Required,
            DiagnosticScope::Public,
            &mut |path, usage, scope| f(ScopedResourceRef::new(path, scope), usage),
        );
    }

    fn visit_resource_refs_in_scope(
        &self,
        usage: ResourceRefUsage,
        scope: DiagnosticScope,
        f: &mut impl FnMut(&AccessPath<B>, ResourceRefUsage, DiagnosticScope),
    ) {
        match self {
            Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
                deferred.values().into_iter().for_each(|value| {
                    value.visit_resource_refs_in_scope(usage, scope, f);
                });
            }
            Value::Deferred(DeferredValue::ResourceRef { path }) => f(path, usage, scope),
            Value::Concrete(ConcreteValue::List(items)) => {
                for v in items {
                    v.visit_resource_refs_in_scope(usage, scope, f);
                }
            }
            Value::Concrete(ConcreteValue::Map(map)) => {
                for v in map.values() {
                    v.visit_resource_refs_in_scope(usage, scope, f);
                }
            }
            Value::Deferred(DeferredValue::Interpolation(parts)) => {
                for part in parts {
                    match part {
                        InterpolationPart::Literal(_) => {}
                        InterpolationPart::Expr(v) => {
                            v.visit_resource_refs_in_scope(usage, scope, f)
                        }
                    }
                }
            }
            Value::Deferred(
                DeferredValue::FunctionCall { args, .. }
                | DeferredValue::Unavailable { args, .. }
                | DeferredValue::ResolvedFunctionCall { args, .. },
            ) => {
                for arg in args {
                    arg.walker_value()
                        .visit_resource_refs_in_scope(usage, scope, f);
                }
            }
            Value::Deferred(DeferredValue::Access(access)) => {
                access.base().visit_resource_refs_in_scope(usage, scope, f);
            }
            Value::Deferred(DeferredValue::Coalesce { value, default }) => {
                let value_usage = if value.optional_operand().is_some() {
                    ResourceRefUsage::CoalesceValue
                } else {
                    ResourceRefUsage::Required
                };
                let default_usage = if usage == ResourceRefUsage::CoalesceValue
                    && default.optional_operand().is_some()
                {
                    ResourceRefUsage::CoalesceValue
                } else {
                    ResourceRefUsage::Required
                };
                value.visit_resource_refs_in_scope(value_usage, scope, f);
                default.visit_resource_refs_in_scope(default_usage, scope, f);
            }
            Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
                expression
                    .lhs()
                    .visit_resource_refs_in_scope(usage, scope, f);
                expression
                    .rhs()
                    .visit_resource_refs_in_scope(usage, scope, f);
            }
            Value::Deferred(DeferredValue::Secret(inner)) => inner
                .visit_plaintext_reference_inventory(|value, scope| {
                    value.visit_resource_refs_in_scope(usage, scope, f)
                }),
            Value::Concrete(ConcreteValue::String(_))
            | Value::Concrete(ConcreteValue::EnumIdentifier(_))
            | Value::Concrete(ConcreteValue::CanonicalEnum(_))
            | Value::Concrete(ConcreteValue::Int(_))
            | Value::Concrete(ConcreteValue::Float(_))
            | Value::Concrete(ConcreteValue::Bool(_))
            | Value::Concrete(ConcreteValue::Duration(_))
            | Value::Concrete(ConcreteValue::StringList(_))
            | Value::Deferred(DeferredValue::BindingRef { .. }) => {}
            Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_)) => {}
            Value::Deferred(DeferredValue::Placeholder(_)) => {}
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }

    /// Recursively walk bare binding dependency keys.
    ///
    /// Companion: [`Self::visit_resource_refs`] for resource dependency keys. A consumer
    /// that needs both must call both — drift is visible at the call site.
    ///
    /// ```compile_fail
    /// use carina_core::resource::Value;
    /// fn render(value: &Value) {
    ///     value.visit_binding_refs(&mut |identity| { let _ = identity.to_string(); });
    /// }
    /// ```
    pub fn visit_binding_refs(&self, f: &mut impl FnMut(DependencyKey<B>)) {
        self.visit_binding_refs_in_scope(DiagnosticScope::Public, &mut |binding, _| {
            f(DependencyKey::new(binding.clone()))
        });
    }

    /// Walk bare references with inseparable diagnostic protection.
    /// Companion: [`Self::visit_resource_refs_for_diagnostics`] for access paths.
    pub fn visit_binding_refs_for_diagnostics(&self, f: &mut impl FnMut(ScopedBindingRef<'_, B>)) {
        self.visit_binding_refs_in_scope(DiagnosticScope::Public, &mut |binding, scope| {
            f(ScopedBindingRef::new(binding, scope))
        });
    }

    fn visit_binding_refs_in_scope(
        &self,
        scope: DiagnosticScope,
        f: &mut impl FnMut(&B, DiagnosticScope),
    ) {
        match self {
            Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
                deferred
                    .values()
                    .into_iter()
                    .for_each(|value| value.visit_binding_refs_in_scope(scope, f));
            }
            Value::Deferred(DeferredValue::BindingRef { binding }) => f(binding, scope),
            Value::Concrete(ConcreteValue::List(items)) => {
                for v in items {
                    v.visit_binding_refs_in_scope(scope, f);
                }
            }
            Value::Concrete(ConcreteValue::Map(map)) => {
                for v in map.values() {
                    v.visit_binding_refs_in_scope(scope, f);
                }
            }
            Value::Deferred(DeferredValue::Interpolation(parts)) => {
                for part in parts {
                    match part {
                        InterpolationPart::Literal(_) => {}
                        InterpolationPart::Expr(v) => v.visit_binding_refs_in_scope(scope, f),
                    }
                }
            }
            Value::Deferred(
                DeferredValue::FunctionCall { args, .. }
                | DeferredValue::Unavailable { args, .. }
                | DeferredValue::ResolvedFunctionCall { args, .. },
            ) => {
                for arg in args {
                    arg.walker_value().visit_binding_refs_in_scope(scope, f);
                }
            }
            Value::Deferred(DeferredValue::Access(access)) => {
                access.base().visit_binding_refs_in_scope(scope, f);
            }
            Value::Deferred(DeferredValue::Coalesce { value, default }) => {
                value.visit_binding_refs_in_scope(scope, f);
                default.visit_binding_refs_in_scope(scope, f);
            }
            Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
                expression.lhs().visit_binding_refs_in_scope(scope, f);
                expression.rhs().visit_binding_refs_in_scope(scope, f);
            }
            Value::Deferred(DeferredValue::Secret(inner)) => inner
                .visit_plaintext_reference_inventory(|value, scope| {
                    value.visit_binding_refs_in_scope(scope, f)
                }),
            Value::Concrete(ConcreteValue::String(_))
            | Value::Concrete(ConcreteValue::EnumIdentifier(_))
            | Value::Concrete(ConcreteValue::CanonicalEnum(_))
            | Value::Concrete(ConcreteValue::Int(_))
            | Value::Concrete(ConcreteValue::Float(_))
            | Value::Concrete(ConcreteValue::Bool(_))
            | Value::Concrete(ConcreteValue::Duration(_))
            | Value::Concrete(ConcreteValue::StringList(_))
            | Value::Deferred(DeferredValue::ResourceRef { .. }) => {}
            // `Value::Unknown` is what a previously-unresolved reference was
            // *replaced with* by stamping passes. It is no longer a live
            // reference to walk.
            Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_)) => {}
            Value::Deferred(DeferredValue::Placeholder(_)) => {}
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }
}

/// Project an `IndexMap<String, Value>` (the shape `Resource.attributes`
/// uses since #2222) into a plain `HashMap<String, Value>` for callers
/// that only need key-based lookup (state merging, ResourceRef
/// resolution, provider trait inputs). Source-order is dropped on
/// purpose at this boundary — keep it on `Resource.attributes` itself
/// when iteration order matters.
///
/// Despite the historical name (the helper used to operate on the now-removed
/// `Expr` newtype), this function does **not** resolve `Value::ResourceRef` /
/// `Value::Interpolation` / `Value::FunctionCall` / `Value::Access` /
/// `Value::Secret` — it just
/// projects ordered attribute storage to a hashmap. Callers that need concrete
/// values must run `carina_core::resolver::resolve_refs_with_state_and_remote`
/// (or an equivalent) first. See #1683 for a regression caused by assuming
/// this method performed resolution.
pub fn attrs_to_hashmap<P: ValueKind, B: BindingAddress>(
    attrs: &IndexMap<String, Value<P, B>>,
) -> HashMap<String, Value<P, B>> {
    attrs.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Check if a Value contains any ResourceRef (possibly nested)
pub fn contains_resource_ref<P: ValueKind, B: BindingAddress>(value: &Value<P, B>) -> bool {
    let mut found = false;
    value.visit_resource_refs(&mut |_, _usage| found = true);
    found
}

/// Whether a desired value is an opaque leaf during normalization.
///
/// Concrete lists/maps remain structural even when they contain deferred children.
/// Every deferred expression, including a secret wrapping a container, is opaque.
pub fn is_deferred_desired_leaf(value: &Value) -> bool {
    matches!(value, Value::Deferred(_))
}

/// Inspect a tree for `Value::Deferred(DeferredValue::Unknown)` nodes.
///
/// This structural inventory enforces the state-format invariant; it makes no
/// claim that the tree can be evaluated or that historical hashes are values.
pub fn value_contains_unknown<P: ValueKind, B: BindingAddress>(value: &Value<P, B>) -> bool {
    match value {
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            deferred.values().into_iter().any(value_contains_unknown)
        }
        Value::Deferred(DeferredValue::Unknown(_)) => true,
        Value::Concrete(ConcreteValue::List(items)) => items.iter().any(value_contains_unknown),
        Value::Concrete(ConcreteValue::Map(map)) => map.values().any(value_contains_unknown),
        Value::Deferred(DeferredValue::Interpolation(parts)) => parts.iter().any(|part| {
            matches!(
                part,
                InterpolationPart::Expr(value) if value_contains_unknown(value)
            )
        }),
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => args
            .iter()
            .any(|argument| value_contains_unknown(argument.walker_value())),
        Value::Deferred(DeferredValue::Access(access)) => value_contains_unknown(access.base()),
        Value::Deferred(DeferredValue::Secret(inner)) => {
            let content = inner.value();
            content.visit(value_contains_unknown)
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            value_contains_unknown(value) || value_contains_unknown(default)
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            value_contains_unknown(expression.lhs()) || value_contains_unknown(expression.rhs())
        }
        _ => false,
    }
}

impl<P: ValueKind, B: BindingAddress> Value<P, B> {
    /// Semantic equality: for Lists, compares as multisets (order-insensitive);
    /// for Maps, compares values recursively with semantic equality;
    /// for single-element List([Map]) vs Map, treats them as equivalent (bare struct);
    /// for all other variants, uses [`DifferEq`].
    pub fn semantically_equal(&self, other: &Value<P, B>) -> bool {
        comparison_work::visit();
        match (self, other) {
            (Value::Concrete(ConcreteValue::List(a)), Value::Concrete(ConcreteValue::List(b))) => {
                lists_equal(a, b)
            }
            (Value::Concrete(ConcreteValue::Map(a)), Value::Concrete(ConcreteValue::Map(b))) => {
                maps_semantically_equal(a, b)
            }
            _ => self.differ_eq(other),
        }
    }

    /// Produce a deterministic hash for use in hash-based multiset comparison.
    /// For Maps, keys are sorted to ensure deterministic output.
    fn canonical_hash(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash_into(&mut hasher);
        hasher.finish()
    }

    /// Feed a deterministic representation of this Value into a Hasher.
    fn hash_into(&self, hasher: &mut impl Hasher) {
        comparison_work::visit();
        std::mem::discriminant(self).hash(hasher);
        match self {
            Value::Deferred(DeferredValue::ProviderFunction(call)) => call.hash_into(hasher),

            Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
                deferred
                    .values()
                    .into_iter()
                    .for_each(|value| value.hash_into(hasher));
            }
            Value::Concrete(ConcreteValue::String(s)) => s.hash(hasher),
            Value::Concrete(ConcreteValue::EnumIdentifier(s)) => s.hash(hasher),
            Value::Concrete(ConcreteValue::CanonicalEnum(c)) => c.hash(hasher),
            Value::Concrete(ConcreteValue::Int(i)) => i.hash(hasher),
            Value::Concrete(ConcreteValue::Float(f)) => {
                f.hash(hasher);
            }
            Value::Concrete(ConcreteValue::Bool(b)) => b.hash(hasher),
            Value::Concrete(ConcreteValue::Duration(d)) => d.as_secs().hash(hasher),
            Value::Concrete(ConcreteValue::List(items)) => {
                // For list hashing, use an order-independent combination (wrapping sum)
                // so that lists with same elements in different order hash the same.
                // Wrapping sum is preferred over XOR because XOR causes all lists
                // with duplicate elements to collide (e.g., [1,1] XOR = 0, [2,2] XOR = 0).
                items.len().hash(hasher);
                let mut sum_hash: u64 = 0;
                for item in items {
                    sum_hash = sum_hash.wrapping_add(item.canonical_hash());
                }
                sum_hash.hash(hasher);
            }
            Value::Concrete(ConcreteValue::StringList(items)) => {
                // Hash with the same order-independent shape as
                // `Value::List` so that a `List([String("x")])` and a
                // `StringList(vec!["x"])` cannot collide on hash equality
                // (the outer discriminant separates them) but each
                // individually preserves the merge-list invariant.
                items.len().hash(hasher);
                let mut sum_hash: u64 = 0;
                for s in items {
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    s.hash(&mut h);
                    sum_hash = sum_hash.wrapping_add(h.finish());
                }
                sum_hash.hash(hasher);
            }
            Value::Concrete(ConcreteValue::Map(map)) => {
                map.len().hash(hasher);
                // Sort keys for deterministic hashing
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for key in keys {
                    key.hash(hasher);
                    map[key].hash_into(hasher);
                }
            }
            Value::Deferred(DeferredValue::ResourceRef { path }) => {
                path.hash(hasher);
            }
            Value::Deferred(DeferredValue::BindingRef { binding }) => {
                binding.hash(hasher);
            }
            Value::Deferred(DeferredValue::Coalesce { value, default }) => {
                value.hash_into(hasher);
                default.hash_into(hasher);
            }
            Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
                expression.lhs().hash_into(hasher);
                expression.op().hash(hasher);
                expression.rhs().hash_into(hasher);
            }
            Value::Deferred(DeferredValue::Interpolation(parts)) => {
                parts.len().hash(hasher);
                for part in parts {
                    match part {
                        InterpolationPart::Literal(s) => {
                            0u8.hash(hasher);
                            s.hash(hasher);
                        }
                        InterpolationPart::Expr(v) => {
                            1u8.hash(hasher);
                            v.hash_into(hasher);
                        }
                    }
                }
            }
            Value::Deferred(
                DeferredValue::FunctionCall { name, args, .. }
                | DeferredValue::Unavailable { name, args, .. },
            ) => {
                name.hash(hasher);
                args.len().hash(hasher);
                for arg in args {
                    arg.walker_value().hash_into(hasher);
                }
            }
            Value::Deferred(DeferredValue::ResolvedFunctionCall { function, args, .. }) => {
                function.name.hash(hasher);
                args.len().hash(hasher);
                for arg in args {
                    arg.walker_value().hash_into(hasher);
                }
            }
            Value::Deferred(DeferredValue::Access(access)) => {
                access.base().hash_into(hasher);
                access.step().hash(hasher);
            }
            Value::Deferred(DeferredValue::Secret(inner)) => {
                inner.hash_content_into(hasher);
            }

            Value::Deferred(DeferredValue::Unknown(reason)) => {
                // `Value::Unknown` reaches `merge_lists_hashed` → this
                // function whenever a list element is unresolved. Hash
                // deterministically: the outer `discriminant(self)`
                // already separates `Unknown` from concrete variants;
                // here we add the reason discriminant + payload so two
                // structurally-identical `Unknown`s produce the same
                // hash. Note: `DifferEq for Value` still returns
                // `false` between any two `Unknown`s (RFC #2371) — the
                // `a == b ⇒ hash(a) == hash(b)` precondition only
                // matters between concrete values.
                std::mem::discriminant(reason).hash(hasher);
                match reason {
                    ApplyTimeUnknown::PendingReRead(pending) => pending.hash(hasher),
                    ApplyTimeUnknown::PendingPrefixName(pending) => pending.hash(hasher),
                }
            }
            Value::Deferred(DeferredValue::Placeholder(leaf)) => {
                if let Some(hash) = leaf.redacted_secret_hash() {
                    hash.hash(hasher);
                } else {
                    leaf.to_string().hash(hasher);
                }
            }
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }
}

/// Compare two maps using semantic equality for their values.
/// This ensures nested lists within maps are compared order-insensitively.
fn maps_semantically_equal<P: ValueKind, B: BindingAddress>(
    a: &IndexMap<String, Value<P, B>>,
    b: &IndexMap<String, Value<P, B>>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .all(|(k, v)| b.get(k).map(|bv| v.semantically_equal(bv)).unwrap_or(false))
}

// Counts actual value visits and candidate examinations, rather than input size.
// Thread-local storage keeps unrelated parallel tests out of each measurement.
#[cfg(test)]
mod comparison_work {
    use std::cell::Cell;

    thread_local! {
        static UNITS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn visit() {
        UNITS.with(|units| units.set(units.get() + 1));
    }

    pub(super) fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
        UNITS.with(|units| units.set(0));
        let result = f();
        (result, UNITS.with(Cell::get))
    }
}

#[cfg(not(test))]
mod comparison_work {
    #[inline(always)]
    pub(super) fn visit() {}
}

/// Threshold below which we use the simple O(n^2) algorithm.
/// For small lists, the overhead of hashing is not worth it.
const HASH_THRESHOLD: usize = 20;

/// Multiset (bag) comparison for two lists of Values.
/// Returns true if both lists contain the same elements with the same multiplicities,
/// regardless of order.
///
/// For small lists (< 20 elements), uses O(n^2) matching.
/// For large lists, uses hash-based bucketing to achieve O(n) average case.
fn lists_equal<P: ValueKind, B: BindingAddress>(a: &[Value<P, B>], b: &[Value<P, B>]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.len() < HASH_THRESHOLD {
        return lists_equal_quadratic(a, b);
    }
    lists_equal_hashed(a, b)
}

/// O(n^2) multiset comparison for small lists.
fn lists_equal_quadratic<P: ValueKind, B: BindingAddress>(
    a: &[Value<P, B>],
    b: &[Value<P, B>],
) -> bool {
    let mut matched = vec![false; b.len()];
    for item_a in a {
        let mut found = false;
        for (j, item_b) in b.iter().enumerate() {
            comparison_work::visit();
            if !matched[j] && item_a.semantically_equal(item_b) {
                matched[j] = true;
                found = true;
                break;
            }
        }
        if !found {
            return false;
        }
    }
    true
}

/// Hash-based multiset comparison for large lists.
/// Groups elements by hash, then does quadratic matching only within same-hash buckets.
/// Average case O(n), worst case O(n^2) on hash collisions.
fn lists_equal_hashed<P: ValueKind, B: BindingAddress>(
    a: &[Value<P, B>],
    b: &[Value<P, B>],
) -> bool {
    // Build hash buckets for b
    let mut b_buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for (j, item) in b.iter().enumerate() {
        b_buckets.entry(item.canonical_hash()).or_default().push(j);
    }

    let mut matched = vec![false; b.len()];
    for item_a in a {
        let hash = item_a.canonical_hash();
        let mut found = false;
        if let Some(bucket) = b_buckets.get(&hash) {
            for &j in bucket {
                comparison_work::visit();
                if !matched[j] && item_a.semantically_equal(&b[j]) {
                    matched[j] = true;
                    found = true;
                    break;
                }
            }
        }
        if !found {
            return false;
        }
    }
    true
}

/// Merge desired value with saved state to fill in unmanaged nested fields.
///
/// `prior_explicit` is the authoring tree for this value. At each map node:
/// - [`ExplicitFieldsViewNode::Unrecorded`], [`ExplicitFieldsViewNode::Leaf`], or a shape mismatch keeps the
///   legacy full merge;
/// - [`ExplicitFieldsViewNode::WholeList`] only has special meaning for lists; at a
///   malformed map position it keeps the conservative legacy full merge;
/// - a saved key absent from prior authored children is unmanaged and is retained;
/// - a saved key present in prior authored children but absent from desired was removed by the
///   user and is omitted;
/// - matching desired/saved children recurse with that child's prior authoring node.
///
/// Removal detection at list positions requires a stored-index-aligned
/// [`ExplicitFieldsViewNode::ListElements`] node. Legacy list authoring shapes keep the conservative full
/// merge for every element.
mod snapshot_comparison;
pub(crate) use snapshot_comparison::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum PreventDestroy {
    #[default]
    Unspecified,
    Explicit(bool),
}

/// Why a resource is protected from destruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreventDestroySource {
    ExplicitDirective,
    SchemaDefault,
}

/// Effective destruction protection after resolving a directive against its
/// resource schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreventDestroyResolution {
    NotProtected,
    Protected(PreventDestroySource),
}

/// Whether the resource schema needed for directive resolution is available.
///
/// The named `Unavailable` branch keeps compatibility paths explicit. A
/// missing registry lookup must not silently become schema-free resolution.
#[derive(Debug, Clone, Copy)]
pub enum ProviderDirectiveSchema<'a> {
    Available(&'a ResourceSchema),
    Unavailable,
}

impl<'a> ProviderDirectiveSchema<'a> {
    pub(crate) fn for_id(
        schemas: &'a crate::schema::SchemaRegistry,
        id: &ResourceId,
        kind: crate::schema::SchemaKind,
    ) -> Self {
        match schemas.get(&id.provider, &id.resource_type, kind) {
            Some(schema) => Self::Available(schema.schema().as_schema()),
            None => Self::Unavailable,
        }
    }
}

impl PreventDestroyResolution {
    /// Return the protection provenance, or `None` when destruction is allowed.
    pub fn source(self) -> Option<PreventDestroySource> {
        match self {
            Self::NotProtected => None,
            Self::Protected(source) => Some(source),
        }
    }
}

impl PreventDestroy {
    /// Resolve the effective protection and its provenance.
    ///
    /// When a schema is unavailable, an unspecified directive preserves the
    /// historical orphan-delete behavior and is not considered protected.
    pub fn resolve(self, schema: ProviderDirectiveSchema<'_>) -> PreventDestroyResolution {
        match self {
            Self::Explicit(true) => {
                PreventDestroyResolution::Protected(PreventDestroySource::ExplicitDirective)
            }
            Self::Explicit(false) => PreventDestroyResolution::NotProtected,
            Self::Unspecified => match schema {
                ProviderDirectiveSchema::Available(schema)
                    if schema.prevents_destroy_by_default() =>
                {
                    PreventDestroyResolution::Protected(PreventDestroySource::SchemaDefault)
                }
                ProviderDirectiveSchema::Available(_) | ProviderDirectiveSchema::Unavailable => {
                    PreventDestroyResolution::NotProtected
                }
            },
        }
    }
}

/// Carina-side directives for a resource.
///
/// The default value phase contains only resolved lifecycle settings.
/// [`AuthoredDirectives`] instead retains expressions until resource values
/// cross the expansion boundary; it cannot be passed to runtime consumers.
///
/// These are instructions to Carina about how to handle the resource,
/// not metadata about the resource itself. The provider-visible subset
/// mirrors the WIT `directives` record; host-only fields remain outside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "B: Serialize, P: SerializableDirectivePhase<B>, P::DirectiveBool<B>: Serialize, P::DirectivePreventDestroy<B>: Serialize",
    deserialize = "B: Deserialize<'de>, P: SerializableDirectivePhase<B>, P::DirectiveBool<B>: Deserialize<'de>, P::DirectivePreventDestroy<B>: Deserialize<'de>"
))]
pub struct Directives<B: BindingAddress = AbsoluteBindingAddress, P: ValueKind = NoPlaceholder> {
    /// If true, force-delete the resource (e.g., non-empty S3 buckets)
    #[serde(default)]
    pub force_delete: P::DirectiveBool<B>,
    /// If true, create the new resource before destroying the old one during replacement
    #[serde(default)]
    pub create_before_destroy: P::DirectiveBool<B>,
    /// Authored destruction-protection setting. Private so effective policy
    /// can only be obtained through [`PreventDestroy::resolve`].
    #[serde(default)]
    prevent_destroy: P::DirectivePreventDestroy<B>,
    /// Parser-only source locations aligned with `depends_on`. This is skipped
    /// by serde and ignored by equality; programmatic callers should leave it
    /// at its default value.
    #[serde(skip, default)]
    pub depends_on_diagnostic_sources: DiagnosticSourceLocations,
    /// Authored attribute paths whose external changes Carina must preserve.
    /// These remain syntax-only until resolved against the resource schema.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore_changes: Vec<ParsedIgnorePath>,
    /// Binding name of the provider instance to use for this resource.
    /// `None` resolves to the kind's default instance. Phase 2 only
    /// holds the slot; `directives { provider = ... }` reading and
    /// routing land in Phase 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance: Option<String>,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for Directives<B, P>
where
    P::DirectiveBool<B>: SameContent,
    P::DirectivePreventDestroy<B>: SameContent,
{
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            force_delete: left_force_delete,
            create_before_destroy: left_create_before_destroy,
            prevent_destroy: left_prevent_destroy,
            depends_on_diagnostic_sources: left_depends_on_diagnostic_sources,
            ignore_changes: left_ignore_changes,
            provider_instance: left_provider_instance,
        } = self;
        let Self {
            force_delete: right_force_delete,
            create_before_destroy: right_create_before_destroy,
            prevent_destroy: right_prevent_destroy,
            depends_on_diagnostic_sources: right_depends_on_diagnostic_sources,
            ignore_changes: right_ignore_changes,
            provider_instance: right_provider_instance,
        } = other;
        left_force_delete.same_content(right_force_delete)
            && left_create_before_destroy.same_content(right_create_before_destroy)
            && left_prevent_destroy.same_content(right_prevent_destroy)
            && left_depends_on_diagnostic_sources == right_depends_on_diagnostic_sources
            && left_ignore_changes == right_ignore_changes
            && left_provider_instance == right_provider_instance
    }
}

impl<B: BindingAddress> crate::resource::DifferEq for Directives<B, ParserPlaceholder> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            force_delete: left_force_delete,
            create_before_destroy: left_create_before_destroy,
            prevent_destroy: left_prevent_destroy,
            depends_on_diagnostic_sources: left_depends_on_diagnostic_sources,
            ignore_changes: left_ignore_changes,
            provider_instance: left_provider_instance,
        } = self;
        let Self {
            force_delete: right_force_delete,
            create_before_destroy: right_create_before_destroy,
            prevent_destroy: right_prevent_destroy,
            depends_on_diagnostic_sources: right_depends_on_diagnostic_sources,
            ignore_changes: right_ignore_changes,
            provider_instance: right_provider_instance,
        } = other;
        crate::resource::DifferEq::differ_eq(left_force_delete, right_force_delete)
            && crate::resource::DifferEq::differ_eq(
                left_create_before_destroy,
                right_create_before_destroy,
            )
            && crate::resource::DifferEq::differ_eq(left_prevent_destroy, right_prevent_destroy)
            && left_depends_on_diagnostic_sources == right_depends_on_diagnostic_sources
            && left_ignore_changes == right_ignore_changes
            && left_provider_instance == right_provider_instance
    }
}
impl<B: BindingAddress> crate::resource::DifferEq for Directives<B, LoopSlot> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            force_delete: left_force_delete,
            create_before_destroy: left_create_before_destroy,
            prevent_destroy: left_prevent_destroy,
            depends_on_diagnostic_sources: left_depends_on_diagnostic_sources,
            ignore_changes: left_ignore_changes,
            provider_instance: left_provider_instance,
        } = self;
        let Self {
            force_delete: right_force_delete,
            create_before_destroy: right_create_before_destroy,
            prevent_destroy: right_prevent_destroy,
            depends_on_diagnostic_sources: right_depends_on_diagnostic_sources,
            ignore_changes: right_ignore_changes,
            provider_instance: right_provider_instance,
        } = other;
        crate::resource::DifferEq::differ_eq(left_force_delete, right_force_delete)
            && crate::resource::DifferEq::differ_eq(
                left_create_before_destroy,
                right_create_before_destroy,
            )
            && crate::resource::DifferEq::differ_eq(left_prevent_destroy, right_prevent_destroy)
            && left_depends_on_diagnostic_sources == right_depends_on_diagnostic_sources
            && left_ignore_changes == right_ignore_changes
            && left_provider_instance == right_provider_instance
    }
}
impl<B: BindingAddress> crate::resource::DifferEq for Directives<B, SnapshotLeaf<LoopSlot>> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            force_delete: left_force_delete,
            create_before_destroy: left_create_before_destroy,
            prevent_destroy: left_prevent_destroy,
            depends_on_diagnostic_sources: left_depends_on_diagnostic_sources,
            ignore_changes: left_ignore_changes,
            provider_instance: left_provider_instance,
        } = self;
        let Self {
            force_delete: right_force_delete,
            create_before_destroy: right_create_before_destroy,
            prevent_destroy: right_prevent_destroy,
            depends_on_diagnostic_sources: right_depends_on_diagnostic_sources,
            ignore_changes: right_ignore_changes,
            provider_instance: right_provider_instance,
        } = other;
        crate::resource::DifferEq::differ_eq(left_force_delete, right_force_delete)
            && crate::resource::DifferEq::differ_eq(
                left_create_before_destroy,
                right_create_before_destroy,
            )
            && crate::resource::DifferEq::differ_eq(left_prevent_destroy, right_prevent_destroy)
            && left_depends_on_diagnostic_sources == right_depends_on_diagnostic_sources
            && left_ignore_changes == right_ignore_changes
            && left_provider_instance == right_provider_instance
    }
}

/// Authored settings carry expressions, so consumers cannot read them as
/// booleans or pass them to a provider before resolution.
///
/// ```compile_fail,E0308
/// use carina_core::resource::AuthoredResource;
/// fn force_delete(resource: &AuthoredResource) -> bool {
///     resource.directives.force_delete
/// }
/// ```
///
/// ```compile_fail,E0308
/// use carina_core::resource::{AuthoredResource, ProviderDirectiveSchema};
/// use carina_core::provider::ProviderDirectives;
/// fn provider_directives(resource: &AuthoredResource) {
///     ProviderDirectives::resolve(&resource.directives, ProviderDirectiveSchema::Unavailable);
/// }
/// ```
pub type AuthoredDirectives<B = RelativeBindingName> = Directives<B, ParserPlaceholder>;
pub type ExpandedDirectives = Directives<AbsoluteBindingAddress>;

impl<P: ValueKind> Directives<RelativeBindingName, P> {
    fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> Directives<AbsoluteBindingAddress, P> {
        P::rebind_directives(self, resolve)
    }
}

impl<P: ValueKind> Directives<AbsoluteBindingAddress, P> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        P::map_absolute_directive_values(self, map);
    }
}

impl<B: BindingAddress, P: ValueKind> Default for Directives<B, P> {
    fn default() -> Self {
        Self {
            force_delete: Default::default(),
            create_before_destroy: Default::default(),
            prevent_destroy: Default::default(),
            depends_on_diagnostic_sources: DiagnosticSourceLocations::default(),
            ignore_changes: Vec::new(),
            provider_instance: None,
        }
    }
}

impl<B: BindingAddress, P: ValueKind> Directives<B, P> {
    pub fn with_provider_instance(mut self, provider_instance: impl Into<String>) -> Self {
        self.provider_instance = Some(provider_instance.into());
        self
    }
}

/// State-file projection of [`Directives`].
///
/// `ignore_changes` is deliberately absent: it is configuration and saved-plan
/// metadata, never persistent resource state. Keeping a separate type makes it
/// impossible for a state row to retain an ignore path accidentally.
/// `depends_on` stores addresses only because explicit edges carry no values.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PersistedDirectives {
    #[serde(default)]
    pub force_delete: bool,
    #[serde(default)]
    pub create_before_destroy: bool,
    #[serde(default)]
    prevent_destroy: PreventDestroy,
    #[serde(
        default,
        skip_serializing_if = "PersistedDestroyDependencies::is_empty",
        deserialize_with = "deserialize_persisted_destroy_dependencies"
    )]
    pub depends_on: PersistedDestroyDependencies,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance: Option<String>,
}

/// A persisted directive field recorded in a state-only change set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistedDirectiveField {
    ForceDelete,
    CreateBeforeDestroy,
    PreventDestroy,
    DependsOn,
    ProviderInstance,
}

impl PersistedDirectiveField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForceDelete => "force_delete",
            Self::CreateBeforeDestroy => "create_before_destroy",
            Self::PreventDestroy => "prevent_destroy",
            Self::DependsOn => "depends_on",
            Self::ProviderInstance => "provider_instance",
        }
    }
}

impl Display for PersistedDirectiveField {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Typed value carried by one side of a persisted directive field change.
///
/// The untagged representation keeps machine-readable plan JSON natural:
/// booleans remain booleans, dependency sets are arrays, provider instances
/// are strings or null, and [`PreventDestroy`] retains its tagged tri-state
/// shape. Equality therefore compares semantic values rather than labels
/// produced for terminal rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum PersistedDirectiveFieldValue {
    Boolean(bool),
    PreventDestroy(PreventDestroy),
    DependsOn(
        #[serde(deserialize_with = "deserialize_persisted_destroy_dependencies")]
        PersistedDestroyDependencies,
    ),
    ProviderInstance(Option<String>),
}

impl PersistedDirectiveFieldValue {
    fn render(&self) -> String {
        match self {
            Self::Boolean(value) => value.to_string(),
            Self::PreventDestroy(value) => prevent_destroy_label(*value).to_string(),
            Self::DependsOn(dependencies) => dependencies_label(dependencies),
            Self::ProviderInstance(provider_instance) => {
                provider_instance_label(provider_instance.as_deref())
            }
        }
    }
}

/// One persisted directive field whose authored value changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedDirectiveFieldChange {
    name: PersistedDirectiveField,
    from: PersistedDirectiveFieldValue,
    to: PersistedDirectiveFieldValue,
}

impl PersistedDirectiveFieldChange {
    pub fn name(&self) -> PersistedDirectiveField {
        self.name
    }

    pub fn rendered_from(&self) -> String {
        self.from.render()
    }

    pub fn rendered_to(&self) -> String {
        self.to.render()
    }
}

impl<B: BindingAddress, P> Directives<B, P>
where
    P: ValueKind<DirectiveBool<B> = bool, DirectivePreventDestroy<B> = PreventDestroy>,
{
    pub fn with_force_delete(mut self, value: bool) -> Self {
        self.force_delete = value;
        self
    }

    pub fn with_create_before_destroy(mut self, value: bool) -> Self {
        self.create_before_destroy = value;
        self
    }

    pub(crate) fn prevent_destroy_setting(&self) -> PreventDestroy {
        self.prevent_destroy
    }

    /// Whether this authored setting explicitly protects destruction without
    /// consulting a schema.
    pub fn explicitly_prevents_destroy(&self) -> bool {
        matches!(self.prevent_destroy, PreventDestroy::Explicit(true))
    }

    pub fn set_prevent_destroy(&mut self, value: bool) {
        self.prevent_destroy = PreventDestroy::Explicit(value);
    }

    pub fn with_prevent_destroy(mut self, value: bool) -> Self {
        self.set_prevent_destroy(value);
        self
    }
}

impl PersistedDirectives {
    /// Project a desired resource into the exact directive shape written to
    /// state. Provider routing falls back to the resolved resource ID when the
    /// authored directive uses the provider kind's default instance.
    pub fn desired_for<S>(resource: &ResolvedResource<S>) -> Self {
        let mut desired = Self::from_resolved(
            &resource.directives,
            resource
                .state_explicit_destroy_dependencies()
                .to_persisted(),
        );
        if desired.provider_instance.is_none() {
            desired.provider_instance = resource.id.provider_instance.clone();
        }
        desired
    }

    /// Describe every persisted field that differs between the current and
    /// desired projections.
    ///
    /// Both values are destructured exhaustively so adding a persisted field
    /// requires this comparison to be updated. `depends_on` follows its
    /// documented set semantics rather than source-order semantics.
    pub fn field_changes_to(&self, desired: &Self) -> Vec<PersistedDirectiveFieldChange> {
        let PersistedDirectives {
            force_delete: current_force_delete,
            create_before_destroy: current_create_before_destroy,
            prevent_destroy: current_prevent_destroy,
            depends_on: current_depends_on,
            provider_instance: current_provider_instance,
        } = self;
        let PersistedDirectives {
            force_delete: desired_force_delete,
            create_before_destroy: desired_create_before_destroy,
            prevent_destroy: desired_prevent_destroy,
            depends_on: desired_depends_on,
            provider_instance: desired_provider_instance,
        } = desired;

        let mut fields = Vec::new();
        if current_force_delete != desired_force_delete {
            fields.push(PersistedDirectiveFieldChange {
                name: PersistedDirectiveField::ForceDelete,
                from: PersistedDirectiveFieldValue::Boolean(*current_force_delete),
                to: PersistedDirectiveFieldValue::Boolean(*desired_force_delete),
            });
        }
        if current_create_before_destroy != desired_create_before_destroy {
            fields.push(PersistedDirectiveFieldChange {
                name: PersistedDirectiveField::CreateBeforeDestroy,
                from: PersistedDirectiveFieldValue::Boolean(*current_create_before_destroy),
                to: PersistedDirectiveFieldValue::Boolean(*desired_create_before_destroy),
            });
        }
        if current_prevent_destroy != desired_prevent_destroy {
            fields.push(PersistedDirectiveFieldChange {
                name: PersistedDirectiveField::PreventDestroy,
                from: PersistedDirectiveFieldValue::PreventDestroy(*current_prevent_destroy),
                to: PersistedDirectiveFieldValue::PreventDestroy(*desired_prevent_destroy),
            });
        }

        if current_depends_on != desired_depends_on {
            fields.push(PersistedDirectiveFieldChange {
                name: PersistedDirectiveField::DependsOn,
                from: PersistedDirectiveFieldValue::DependsOn(current_depends_on.clone()),
                to: PersistedDirectiveFieldValue::DependsOn(desired_depends_on.clone()),
            });
        }
        if current_provider_instance != desired_provider_instance {
            fields.push(PersistedDirectiveFieldChange {
                name: PersistedDirectiveField::ProviderInstance,
                from: PersistedDirectiveFieldValue::ProviderInstance(
                    current_provider_instance.clone(),
                ),
                to: PersistedDirectiveFieldValue::ProviderInstance(
                    desired_provider_instance.clone(),
                ),
            });
        }
        fields
    }

    /// Return the authored tri-state destruction-protection setting stored in state.
    pub fn prevent_destroy_setting(&self) -> PreventDestroy {
        self.prevent_destroy
    }

    /// Whether this persisted setting protects destruction without consulting
    /// a schema. Used by state-shell retention, which intentionally has no
    /// schema registry.
    pub fn explicitly_prevents_destroy(&self) -> bool {
        matches!(self.prevent_destroy, PreventDestroy::Explicit(true))
    }

    pub fn set_prevent_destroy(&mut self, value: bool) {
        self.prevent_destroy = PreventDestroy::Explicit(value);
    }

    pub fn with_prevent_destroy(mut self, value: bool) -> Self {
        self.set_prevent_destroy(value);
        self
    }
}

fn prevent_destroy_label(value: PreventDestroy) -> &'static str {
    match value {
        PreventDestroy::Unspecified => "unspecified",
        PreventDestroy::Explicit(false) => "false",
        PreventDestroy::Explicit(true) => "true",
    }
}

fn dependencies_label(dependencies: &PersistedDestroyDependencies) -> String {
    format!(
        "[{}]",
        dependencies
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn provider_instance_label(provider_instance: Option<&str>) -> String {
    provider_instance.unwrap_or("unspecified").to_string()
}

impl PersistedDirectives {
    pub fn from_resolved(
        directives: &Directives,
        depends_on: PersistedDestroyDependencies,
    ) -> Self {
        let Directives {
            force_delete,
            create_before_destroy,
            prevent_destroy,
            depends_on_diagnostic_sources: _depends_on_diagnostic_sources,
            ignore_changes: _ignore_changes,
            provider_instance,
        } = directives;
        Self {
            force_delete: *force_delete,
            create_before_destroy: *create_before_destroy,
            prevent_destroy: *prevent_destroy,
            depends_on,
            provider_instance: provider_instance.clone(),
        }
    }
}

impl From<&PersistedDirectives> for Directives {
    fn from(directives: &PersistedDirectives) -> Self {
        let PersistedDirectives {
            force_delete,
            create_before_destroy,
            prevent_destroy,
            depends_on: _depends_on,
            provider_instance,
        } = directives;
        Self {
            force_delete: *force_delete,
            create_before_destroy: *create_before_destroy,
            prevent_destroy: *prevent_destroy,
            depends_on_diagnostic_sources: Default::default(),
            ignore_changes: Vec::new(),
            provider_instance: provider_instance.clone(),
        }
    }
}

impl From<PersistedDirectives> for Directives {
    fn from(directives: PersistedDirectives) -> Self {
        Self::from(&directives)
    }
}

impl From<&PersistedDirectives> for Directives<AbsoluteBindingAddress, SnapshotLeaf> {
    fn from(directives: &PersistedDirectives) -> Self {
        convert_directives(Directives::<AbsoluteBindingAddress, NoPlaceholder>::from(
            directives,
        ))
    }
}

impl From<PersistedDirectives> for Directives<AbsoluteBindingAddress, SnapshotLeaf> {
    fn from(directives: PersistedDirectives) -> Self {
        Self::from(&directives)
    }
}

/// The full expansion scope of a module-owned resource.
///
/// `key` is an internal, collision-resistant path used only when grouping
/// anonymous resources for identity validation. `display` retains the
/// authored call form so diagnostics never expose synthetic instance hashes.
#[derive(Debug, Clone)]
pub struct ModuleInstanceScope {
    key: String,
    display: ModuleInstanceScopeDisplay,
    configured_unbound_outer_instance: Option<String>,
}

#[derive(Debug, Clone)]
enum ModuleInstanceScopeDisplay {
    Bound(String),
    Anonymous(String),
}

impl ModuleInstanceScope {
    pub(crate) fn for_call(
        module_name: &str,
        binding: Option<&str>,
        instance_prefix: &str,
    ) -> Self {
        let display = match binding {
            Some(binding) => ModuleInstanceScopeDisplay::Bound(binding.to_string()),
            None => ModuleInstanceScopeDisplay::Anonymous(module_name.to_string()),
        };
        Self {
            key: instance_prefix.to_string(),
            display,
            configured_unbound_outer_instance: binding
                .is_none()
                .then(|| instance_prefix.to_owned()),
        }
    }

    pub(crate) fn with_child(&self, child: &Self) -> Self {
        let display = match (&self.display, &child.display) {
            (
                ModuleInstanceScopeDisplay::Bound(parent),
                ModuleInstanceScopeDisplay::Bound(child),
            ) => ModuleInstanceScopeDisplay::Bound(format!("{parent}.{child}")),
            (_, child) => child.clone(),
        };
        Self {
            key: format!("{}.{}", self.key, child.key),
            display,
            configured_unbound_outer_instance: self.configured_unbound_outer_instance.clone(),
        }
    }

    /// Resolve one module-authored name into this instance's absolute scope.
    pub fn resolve(&self, relative: RelativeBindingName) -> AbsoluteBindingAddress {
        let spelling = ValueString::derived_from(
            format!("{}.{}", self.key, relative.as_str()),
            [relative.value_string()],
        );
        AbsoluteBindingAddress::from_scope(spelling)
    }

    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            key,
            display: _display,
            // Keep the configuration-computed prefix for moved-block suggestions (#4902).
            configured_unbound_outer_instance: _configured_unbound_outer_instance,
        } = self;
        *key = map_absolute_binding_string(key, map);
    }

    pub(crate) fn binding_identity(&self) -> AbsoluteBindingAddress {
        AbsoluteBindingAddress::from_scope(self.key.clone().into())
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn description(&self) -> String {
        match &self.display {
            ModuleInstanceScopeDisplay::Bound(path) => format!("module instance '{path}'"),
            ModuleInstanceScopeDisplay::Anonymous(module_name) => {
                format!("an anonymous call of module '{module_name}'")
            }
        }
    }
}

/// Source of a live resource.
///
/// Persisted resources use [`SavedModuleSource`] instead. Keeping the two
/// representations distinct prevents saved display metadata from entering
/// live expansion, validation, or composition-gating paths.
#[derive(Debug, Clone)]
pub enum ModuleSource {
    /// Resource defined at the root level
    Root,
    /// Resource from a module instantiation
    Module(ModuleCallSource),
}

/// A live module source with the complete parser-minted identity required by
/// every live consumer.
#[derive(Debug, Clone)]
pub struct ModuleCallSource {
    /// Module name (e.g., "web_tier").
    pub(crate) name: String,
    /// Instance binding name (e.g., "web").
    pub(crate) instance: String,
    /// Full nested instance path plus its authored diagnostic form.
    pub(crate) scope: ModuleInstanceScope,
    /// Parser-minted call path that owns this expanded node.
    pub(crate) call_path: Box<composition::CompositionCallPath>,
}

impl ModuleCallSource {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }

    pub(crate) fn identity_scope(&self) -> &ModuleInstanceScope {
        &self.scope
    }

    pub(crate) fn unbound_outer_instance(&self) -> Option<(&str, &str)> {
        let root = self.module_call_path().root();
        self.scope
            .configured_unbound_outer_instance
            .is_some()
            .then_some((root.module_name.as_str(), root.instance.as_str()))
    }

    pub(crate) fn configured_unbound_outer_instance(&self) -> Option<&str> {
        self.scope.configured_unbound_outer_instance.as_deref()
    }

    /// Return the complete call path for this live module source.
    pub fn module_call_path(&self) -> &composition::CompositionCallPath {
        &self.call_path
    }
}

/// Stable persisted module-source metadata.
///
/// This deliberately omits live-only call identity while retaining the
/// historical JSON shape used by saved plans.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SavedModuleSource {
    Root,
    Module {
        name: String,
        instance: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_description: Option<String>,
    },
}

/// Source marker for resources after module provenance has been deliberately
/// removed at the provider boundary.
///
/// The enum is uninhabited, so a [`ProviderResource`] can never acquire live
/// module-call identity or persisted module metadata. Its `module_source`
/// field is therefore necessarily `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderModuleSource {}

/// Module metadata needed while assigning an anonymous resource identity.
///
/// Live and saved plans carry different source types, but apply-time deferred
/// expansion must derive the same instance-qualified identity from either.
#[doc(hidden)]
pub trait AnonymousIdentityModuleSource {
    #[cfg(feature = "test-utils")]
    fn recording_module_calls(&self) -> Option<Vec<crate::parser::ModuleCallId>> {
        None
    }

    fn anonymous_outer_instance_identity(&self) -> Option<ResourceIdentity>;

    fn anonymous_scope(&self) -> Option<(String, String)>;

    fn anonymous_authored_locations(&self) -> Vec<(PathBuf, crate::parser::SourceSpan)>;
}

impl AnonymousIdentityModuleSource for ModuleSource {
    #[cfg(feature = "test-utils")]
    fn recording_module_calls(&self) -> Option<Vec<crate::parser::ModuleCallId>> {
        Some(
            self.module_call()
                .map(|module| {
                    module
                        .module_call_path()
                        .calls()
                        .map(|call| call.id.clone())
                        .collect()
                })
                .unwrap_or_default(),
        )
    }

    fn anonymous_outer_instance_identity(&self) -> Option<ResourceIdentity> {
        self.outer_instance_identity()
    }

    fn anonymous_scope(&self) -> Option<(String, String)> {
        self.identity_scope()
            .map(|scope| (scope.key().to_string(), scope.description()))
    }

    fn anonymous_authored_locations(&self) -> Vec<(PathBuf, crate::parser::SourceSpan)> {
        match self {
            Self::Root => Vec::new(),
            Self::Module(module) => module
                .module_call_path()
                .calls()
                .map(|call| (call.id.source_file().to_path_buf(), call.id.call_span()))
                .collect(),
        }
    }
}

impl AnonymousIdentityModuleSource for SavedModuleSource {
    #[cfg(feature = "test-utils")]
    fn recording_module_calls(&self) -> Option<Vec<crate::parser::ModuleCallId>> {
        None
    }

    fn anonymous_outer_instance_identity(&self) -> Option<ResourceIdentity> {
        match self {
            Self::Root => None,
            Self::Module { instance, .. } => ResourceIdentity::try_from(instance.clone()).ok(),
        }
    }

    fn anonymous_scope(&self) -> Option<(String, String)> {
        match self {
            Self::Root => None,
            Self::Module {
                instance,
                scope_key,
                scope_description,
                ..
            } => Some((
                scope_key.clone().unwrap_or_else(|| instance.clone()),
                scope_description
                    .clone()
                    .unwrap_or_else(|| format!("module instance '{instance}'")),
            )),
        }
    }

    fn anonymous_authored_locations(&self) -> Vec<(PathBuf, crate::parser::SourceSpan)> {
        Vec::new()
    }
}

impl AnonymousIdentityModuleSource for ProviderModuleSource {
    #[cfg(feature = "test-utils")]
    fn recording_module_calls(&self) -> Option<Vec<crate::parser::ModuleCallId>> {
        match *self {}
    }

    fn anonymous_outer_instance_identity(&self) -> Option<ResourceIdentity> {
        match *self {}
    }

    fn anonymous_scope(&self) -> Option<(String, String)> {
        match *self {}
    }

    fn anonymous_authored_locations(&self) -> Vec<(PathBuf, crate::parser::SourceSpan)> {
        match *self {}
    }
}

impl From<&ModuleSource> for SavedModuleSource {
    fn from(source: &ModuleSource) -> Self {
        match source {
            ModuleSource::Root => Self::Root,
            ModuleSource::Module(module) => {
                let direct_description = format!("module instance '{}'", module.instance);
                let scope_key =
                    (module.scope.key() != module.instance).then(|| module.scope.key().to_string());
                let description = module.scope.description();
                let scope_description = (description != direct_description).then_some(description);
                Self::Module {
                    name: module.name.clone(),
                    instance: module.instance.clone(),
                    scope_key,
                    scope_description,
                }
            }
        }
    }
}

impl Serialize for ModuleSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let saved = SavedModuleSource::from(self);
        saved.serialize(serializer)
    }
}

impl PartialEq for ModuleSource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Root, Self::Root) => true,
            (Self::Module(left), Self::Module(right)) => left.call_path == right.call_path,
            _ => false,
        }
    }
}

impl Eq for ModuleSource {}

impl Hash for ModuleSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Keep hashing aligned with `PartialEq`: live identity is the complete
        // call path; saved display metadata has its own, separate variant.
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Root => {}
            Self::Module(module) => module.call_path.hash(state),
        }
    }
}

impl ModuleSource {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        match self {
            Self::Root => {}
            Self::Module(ModuleCallSource {
                name: _name,
                instance,
                scope,
                call_path,
            }) => {
                *instance = map_absolute_binding_string(instance, map);
                scope.map_absolute_bindings(map);
                call_path.map_absolute_bindings(map);
            }
        }
    }

    pub(crate) fn expanded_module(
        name: impl Into<String>,
        instance: impl Into<String>,
        scope: ModuleInstanceScope,
        call_path: composition::CompositionCallPath,
    ) -> Self {
        Self::Module(ModuleCallSource {
            name: name.into(),
            instance: instance.into(),
            scope,
            call_path: Box::new(call_path),
        })
    }

    pub fn module_call(&self) -> Option<&ModuleCallSource> {
        match self {
            Self::Root => None,
            Self::Module(module) => Some(module),
        }
    }

    pub(crate) fn identity_scope(&self) -> Option<ModuleInstanceScope> {
        match self {
            Self::Root => None,
            Self::Module(module) => Some(module.scope.clone()),
        }
    }

    /// System identity of the outer module instance that owns this leaf.
    ///
    /// Expanded nested leaves retain their outermost instance in `instance`;
    /// the deeper ancestry remains in the private validation scope.
    pub fn outer_instance_identity(&self) -> Option<ResourceIdentity> {
        match self {
            Self::Root => None,
            Self::Module(module) => ResourceIdentity::try_from(module.instance.clone()).ok(),
        }
    }
}

/// The sorted tag keys injected by a provider's `default_tags` configuration.
///
/// The inner set is intentionally private, so other crates cannot add individual
/// keys. Non-empty provenance is produced by `carina-core`'s default-tag merge
/// or decoded from a saved plan. This is display-only provenance: the merge
/// never deletes or overwrites tags based on it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DefaultTagKeys(BTreeSet<String>);

impl DefaultTagKeys {
    /// Returns whether `key` was injected from provider `default_tags`.
    pub fn contains(&self, key: &str) -> bool {
        self.0.contains(key)
    }

    /// Returns whether no tag keys were injected from provider `default_tags`.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn insert(&mut self, key: String) {
        self.0.insert(key);
    }
}

/// A managed infrastructure resource declared in DSL.
///
/// Saved module metadata cannot be placed on the live resource type:
///
/// ```compile_fail,E0308
/// use carina_core::resource::{Resource, SavedModuleSource};
///
/// let mut resource = Resource::new("mock.Widget", "example");
/// resource.module_source = Some(SavedModuleSource::Module {
///     name: "widget_module".to_string(),
///     instance: "example".to_string(),
/// });
/// ```
///
/// A live resource cannot be deserialized from saved-plan JSON because the
/// persisted module variant has no live call path:
///
/// ```compile_fail,E0277
/// use carina_core::resource::Resource;
/// let _: Resource = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S: Serialize, P: ValueKind + Serialize, B: BindingAddress + Serialize, D: Serialize, Directives<B, P>: Serialize",
    deserialize = "S: Deserialize<'de>, P: ValueKind + Deserialize<'de>, B: BindingAddress + Deserialize<'de>, D: Deserialize<'de>, Directives<B, P>: Deserialize<'de>"
))]
pub struct Resource<
    S = ModuleSource,
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
    D = UnexpandedDependencyFields<B>,
> {
    pub id: ResourceId,
    /// Source-order preserving map of attribute name → expression.
    ///
    /// `IndexMap` (not `HashMap`) so iteration order matches the order
    /// the user wrote attributes in the `.crn` file. Anything that
    /// re-renders attributes — diagnostic messages, formatter output,
    /// plan display, snapshot tests — depends on this stability (#2222).
    pub attributes: IndexMap<String, Value<P, B>>,
    /// Complete retained attribute inputs; never serialized into runtime state.
    #[serde(skip)]
    pub authored_slots: crate::parser::retained::AuthoredSlots<B>,
    /// `directives` meta-argument block: Carina-side instructions for
    /// how to handle this resource (force-delete, create-before-destroy,
    /// prevent-destroy).
    #[serde(default = "Directives::<B, P>::default")]
    pub directives: Directives<B, P>,
    /// Schema-resolved host lifecycle metadata. Persisted resources carry only
    /// the authored directive; every saved-plan load resolves it again after
    /// checking the provider schema fingerprint.
    #[serde(skip)]
    pub(crate) resolved_ignore_changes: ResolvedIgnoreChanges,
    /// Attribute prefixes: maps attribute name -> prefix string
    /// e.g., {"bucket_name": "my-app-"} from `bucket_name_prefix = "my-app-"`
    #[serde(default)]
    pub prefixes: std::collections::BTreeMap<String, String>,
    /// Binding name from `let` bindings in DSL (e.g., `let vpc = ...`)
    #[serde(default)]
    pub binding: Option<B>,
    /// Binding names of resources this resource depends on (via ResourceRef).
    ///
    /// Set semantics (BTreeSet): the same binding referenced multiple times
    /// in the resource's attributes contributes a single entry, and
    /// iteration is alphabetically sorted so consumers (plan display,
    /// state files) see a deterministic order. See #2228.
    pub dependencies: D,
    /// Module source info for resources that belong to a module
    #[serde(default)]
    pub module_source: Option<S>,
    /// Tag keys injected by the routed provider's `default_tags` during
    /// desired-side normalization.
    ///
    /// This is host-owned provenance, not a provider attribute. It is
    /// serialized with saved plans so plan display can retain annotations
    /// after a plan round-trip, but it never enters persisted provider state.
    #[serde(default, skip_serializing_if = "DefaultTagKeys::is_empty")]
    pub default_tag_keys: DefaultTagKeys,
    /// Source provenance for resources emitted by an unbound `for` or `if`.
    ///
    /// This host-owned metadata is serialized in saved plans for migration and
    /// display, but never enters provider payloads or persisted state rows.
    #[serde(default, skip_serializing_if = "LoopProvenance::is_empty")]
    pub loop_provenance: LoopProvenance,
    /// Top-level attribute names whose value was written as a quoted
    /// string literal (`attr = "..."`) in the source `.crn`.
    ///
    /// **Why on `Resource`, not on `Value`:** the alternative is a
    /// `Value::QuotedString` variant, but that ripples through every
    /// `match` arm in the codebase. Co-locating the bit with the
    /// owning resource is enough for the only consumer that needs it
    /// (enum-attribute diagnostics — see #2094) without that blast
    /// radius. Sharing a struct with the attributes also makes the
    /// lookup rename-proof: there is no separate identifier keying
    /// the metadata, so `compute_anonymous_identifiers` can rewrite
    /// `Resource.id.identity` freely (#2229).
    ///
    /// Parse-time only; `#[serde(skip)]` keeps it out of state.
    #[serde(default, skip)]
    pub quoted_string_attrs: HashSet<String>,
    /// Parser-owned declaration provenance; absent on programmatic/state nodes.
    #[serde(skip)]
    pub declaration: crate::parser::DeclarationProvenance,
}

impl<S: PartialEq, P: ValueKind + Eq, B: BindingAddress, D: PartialEq> SameContent
    for Resource<S, P, B, D>
where
    Directives<B, P>: SameContent,
{
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            attributes: left_attributes,
            authored_slots: left_authored_slots,
            directives: left_directives,
            resolved_ignore_changes: left_resolved_ignore_changes,
            prefixes: left_prefixes,
            binding: left_binding,
            dependencies: left_dependencies,
            module_source: left_module_source,
            default_tag_keys: left_default_tag_keys,
            loop_provenance: left_loop_provenance,
            quoted_string_attrs: left_quoted_string_attrs,
            declaration: left_declaration,
        } = self;
        let Self {
            id: right_id,
            attributes: right_attributes,
            authored_slots: right_authored_slots,
            directives: right_directives,
            resolved_ignore_changes: right_resolved_ignore_changes,
            prefixes: right_prefixes,
            binding: right_binding,
            dependencies: right_dependencies,
            module_source: right_module_source,
            default_tag_keys: right_default_tag_keys,
            loop_provenance: right_loop_provenance,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: right_declaration,
        } = other;
        left_id == right_id
            && left_attributes.same_content(right_attributes)
            && left_authored_slots == right_authored_slots
            && left_directives.same_content(right_directives)
            && left_resolved_ignore_changes == right_resolved_ignore_changes
            && left_prefixes == right_prefixes
            && left_binding == right_binding
            && left_dependencies == right_dependencies
            && left_module_source == right_module_source
            && left_default_tag_keys == right_default_tag_keys
            && left_loop_provenance == right_loop_provenance
            && left_quoted_string_attrs == right_quoted_string_attrs
            && left_declaration == right_declaration
    }
}

impl<S: PartialEq, B: BindingAddress, D: PartialEq> crate::resource::DifferEq
    for Resource<S, crate::resource::NoPlaceholder, B, D>
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            attributes: left_attributes,
            authored_slots: left_authored_slots,
            directives: left_directives,
            resolved_ignore_changes: left_resolved_ignore_changes,
            prefixes: left_prefixes,
            binding: left_binding,
            dependencies: left_dependencies,
            module_source: left_module_source,
            default_tag_keys: left_default_tag_keys,
            loop_provenance: left_loop_provenance,
            quoted_string_attrs: left_quoted_string_attrs,
            declaration: left_declaration,
        } = self;
        let Self {
            id: right_id,
            attributes: right_attributes,
            authored_slots: right_authored_slots,
            directives: right_directives,
            resolved_ignore_changes: right_resolved_ignore_changes,
            prefixes: right_prefixes,
            binding: right_binding,
            dependencies: right_dependencies,
            module_source: right_module_source,
            default_tag_keys: right_default_tag_keys,
            loop_provenance: right_loop_provenance,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: right_declaration,
        } = other;
        left_id == right_id
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && left_authored_slots == right_authored_slots
            && left_directives == right_directives
            && left_resolved_ignore_changes == right_resolved_ignore_changes
            && left_prefixes == right_prefixes
            && left_binding == right_binding
            && left_dependencies == right_dependencies
            && left_module_source == right_module_source
            && left_default_tag_keys == right_default_tag_keys
            && left_loop_provenance == right_loop_provenance
            && left_quoted_string_attrs == right_quoted_string_attrs
            && left_declaration == right_declaration
    }
}
impl<S: PartialEq, B: BindingAddress, D: PartialEq> crate::resource::DifferEq
    for Resource<S, crate::resource::SnapshotLeaf<crate::resource::NoPlaceholder>, B, D>
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            attributes: left_attributes,
            authored_slots: left_authored_slots,
            directives: left_directives,
            resolved_ignore_changes: left_resolved_ignore_changes,
            prefixes: left_prefixes,
            binding: left_binding,
            dependencies: left_dependencies,
            module_source: left_module_source,
            default_tag_keys: left_default_tag_keys,
            loop_provenance: left_loop_provenance,
            quoted_string_attrs: left_quoted_string_attrs,
            declaration: left_declaration,
        } = self;
        let Self {
            id: right_id,
            attributes: right_attributes,
            authored_slots: right_authored_slots,
            directives: right_directives,
            resolved_ignore_changes: right_resolved_ignore_changes,
            prefixes: right_prefixes,
            binding: right_binding,
            dependencies: right_dependencies,
            module_source: right_module_source,
            default_tag_keys: right_default_tag_keys,
            loop_provenance: right_loop_provenance,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: right_declaration,
        } = other;
        left_id == right_id
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && left_authored_slots == right_authored_slots
            && left_directives == right_directives
            && left_resolved_ignore_changes == right_resolved_ignore_changes
            && left_prefixes == right_prefixes
            && left_binding == right_binding
            && left_dependencies == right_dependencies
            && left_module_source == right_module_source
            && left_default_tag_keys == right_default_tag_keys
            && left_loop_provenance == right_loop_provenance
            && left_quoted_string_attrs == right_quoted_string_attrs
            && left_declaration == right_declaration
    }
}
impl<S: PartialEq, B: BindingAddress, D: PartialEq> crate::resource::DifferEq
    for Resource<S, crate::resource::ParserPlaceholder, B, D>
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            attributes: left_attributes,
            authored_slots: left_authored_slots,
            directives: left_directives,
            resolved_ignore_changes: left_resolved_ignore_changes,
            prefixes: left_prefixes,
            binding: left_binding,
            dependencies: left_dependencies,
            module_source: left_module_source,
            default_tag_keys: left_default_tag_keys,
            loop_provenance: left_loop_provenance,
            quoted_string_attrs: left_quoted_string_attrs,
            declaration: left_declaration,
        } = self;
        let Self {
            id: right_id,
            attributes: right_attributes,
            authored_slots: right_authored_slots,
            directives: right_directives,
            resolved_ignore_changes: right_resolved_ignore_changes,
            prefixes: right_prefixes,
            binding: right_binding,
            dependencies: right_dependencies,
            module_source: right_module_source,
            default_tag_keys: right_default_tag_keys,
            loop_provenance: right_loop_provenance,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: right_declaration,
        } = other;
        left_id == right_id
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && left_authored_slots == right_authored_slots
            && crate::resource::DifferEq::differ_eq(left_directives, right_directives)
            && left_resolved_ignore_changes == right_resolved_ignore_changes
            && left_prefixes == right_prefixes
            && left_binding == right_binding
            && left_dependencies == right_dependencies
            && left_module_source == right_module_source
            && left_default_tag_keys == right_default_tag_keys
            && left_loop_provenance == right_loop_provenance
            && left_quoted_string_attrs == right_quoted_string_attrs
            && left_declaration == right_declaration
    }
}
impl<S: PartialEq, B: BindingAddress, D: PartialEq> crate::resource::DifferEq
    for Resource<S, crate::resource::LoopSlot, B, D>
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            attributes: left_attributes,
            authored_slots: left_authored_slots,
            directives: left_directives,
            resolved_ignore_changes: left_resolved_ignore_changes,
            prefixes: left_prefixes,
            binding: left_binding,
            dependencies: left_dependencies,
            module_source: left_module_source,
            default_tag_keys: left_default_tag_keys,
            loop_provenance: left_loop_provenance,
            quoted_string_attrs: left_quoted_string_attrs,
            declaration: left_declaration,
        } = self;
        let Self {
            id: right_id,
            attributes: right_attributes,
            authored_slots: right_authored_slots,
            directives: right_directives,
            resolved_ignore_changes: right_resolved_ignore_changes,
            prefixes: right_prefixes,
            binding: right_binding,
            dependencies: right_dependencies,
            module_source: right_module_source,
            default_tag_keys: right_default_tag_keys,
            loop_provenance: right_loop_provenance,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: right_declaration,
        } = other;
        left_id == right_id
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && left_authored_slots == right_authored_slots
            && crate::resource::DifferEq::differ_eq(left_directives, right_directives)
            && left_resolved_ignore_changes == right_resolved_ignore_changes
            && left_prefixes == right_prefixes
            && left_binding == right_binding
            && left_dependencies == right_dependencies
            && left_module_source == right_module_source
            && left_default_tag_keys == right_default_tag_keys
            && left_loop_provenance == right_loop_provenance
            && left_quoted_string_attrs == right_quoted_string_attrs
            && left_declaration == right_declaration
    }
}
impl<S: PartialEq, B: BindingAddress, D: PartialEq> crate::resource::DifferEq
    for Resource<S, crate::resource::SnapshotLeaf<crate::resource::LoopSlot>, B, D>
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            attributes: left_attributes,
            authored_slots: left_authored_slots,
            directives: left_directives,
            resolved_ignore_changes: left_resolved_ignore_changes,
            prefixes: left_prefixes,
            binding: left_binding,
            dependencies: left_dependencies,
            module_source: left_module_source,
            default_tag_keys: left_default_tag_keys,
            loop_provenance: left_loop_provenance,
            quoted_string_attrs: left_quoted_string_attrs,
            declaration: left_declaration,
        } = self;
        let Self {
            id: right_id,
            attributes: right_attributes,
            authored_slots: right_authored_slots,
            directives: right_directives,
            resolved_ignore_changes: right_resolved_ignore_changes,
            prefixes: right_prefixes,
            binding: right_binding,
            dependencies: right_dependencies,
            module_source: right_module_source,
            default_tag_keys: right_default_tag_keys,
            loop_provenance: right_loop_provenance,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: right_declaration,
        } = other;
        left_id == right_id
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && left_authored_slots == right_authored_slots
            && crate::resource::DifferEq::differ_eq(left_directives, right_directives)
            && left_resolved_ignore_changes == right_resolved_ignore_changes
            && left_prefixes == right_prefixes
            && left_binding == right_binding
            && left_dependencies == right_dependencies
            && left_module_source == right_module_source
            && left_default_tag_keys == right_default_tag_keys
            && left_loop_provenance == right_loop_provenance
            && left_quoted_string_attrs == right_quoted_string_attrs
            && left_declaration == right_declaration
    }
}

/// Persisted resource representation used by saved plans.
///
/// It has the same wire fields as [`Resource`], but its module provenance is
/// display-only [`SavedModuleSource`] metadata rather than a live call path.
pub type SavedResource = Resource<SavedModuleSource, NoPlaceholder, AbsoluteBindingAddress, ()>;

/// Parser/module-definition form before scope expansion.
pub type AuthoredResource<S = ModuleSource> = Resource<S, ParserPlaceholder, RelativeBindingName>;
pub type ExpandedResource<S = ModuleSource> = Resource<S, NoPlaceholder, AbsoluteBindingAddress>;

impl<S, P: ValueKind> Resource<S, P, RelativeBindingName> {
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn resolve_root(self, scope: &RootScope) -> Resource<S, P, AbsoluteBindingAddress> {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    #[cfg(feature = "test-utils")]
    pub fn resolve_root_for_test(self) -> Resource<S, P, AbsoluteBindingAddress> {
        self.resolve_root(&RootScope::new())
    }

    pub fn resolve_module(
        self,
        scope: &ModuleInstanceScope,
    ) -> Resource<S, P, AbsoluteBindingAddress> {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> Resource<S, P, AbsoluteBindingAddress> {
        let Self {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        } = self;
        Resource {
            id,
            attributes: attributes
                .into_iter()
                .map(|(name, value)| (name, value.resolve_bindings(resolve)))
                .collect(),
            directives: directives.resolve_bindings(resolve),
            resolved_ignore_changes,
            prefixes,
            binding: binding.map(&mut *resolve),
            dependencies: dependencies.resolve_bindings(resolve),
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots: authored_slots.map_bindings(resolve),
            declaration,
        }
    }

    pub fn with_binding(mut self, binding: impl Into<String>) -> Self {
        self.binding = Some(RelativeBindingName::new(binding.into()));
        self
    }

    pub fn with_dependency_bindings(mut self, deps: BTreeSet<String>) -> Self {
        self.dependencies.value_bindings = deps.into_iter().map(RelativeBindingName::new).collect();
        self
    }
}

impl<P: ValueKind> Resource<ModuleSource, P, AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            id,
            attributes,
            directives,
            resolved_ignore_changes: _resolved_ignore_changes,
            prefixes: _prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys: _default_tag_keys,
            loop_provenance,
            quoted_string_attrs: _quoted_string_attrs,
            authored_slots,
            declaration: _declaration,
        } = self;
        if let Some(identity) = id.identity_str() {
            id.set_identity(ResourceIdentity::new(map_absolute_binding_string(
                identity, map,
            )));
        }
        for value in attributes.values_mut() {
            value.map_absolute_bindings(map);
        }
        directives.map_absolute_bindings(map);
        if let Some(binding) = binding {
            *binding = map(binding);
        }
        dependencies.map_absolute_bindings(map);
        if let Some(source) = module_source {
            source.map_absolute_bindings(map);
        }
        loop_provenance.map_absolute_bindings(map);
        authored_slots.map_absolute_read_inputs(map);
    }
}

/// Source-neutral resource payload exposed to provider normalizers and CRUD
/// request construction.
pub type ProviderResource =
    Resource<ProviderModuleSource, NoPlaceholder, AbsoluteBindingAddress, ()>;

impl<D> From<Resource<ModuleSource, NoPlaceholder, AbsoluteBindingAddress, D>>
    for ProviderResource
{
    fn from(resource: Resource<ModuleSource, NoPlaceholder, AbsoluteBindingAddress, D>) -> Self {
        resource.into_provider_resource()
    }
}

impl<P: ValueKind, B: BindingAddress, D> From<Resource<ModuleSource, P, B, D>>
    for Resource<SavedModuleSource, P, B, D>
{
    fn from(resource: Resource<ModuleSource, P, B, D>) -> Self {
        let Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        } = resource;
        Self {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source: module_source.as_ref().map(SavedModuleSource::from),
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        }
    }
}

impl<S, B: BindingAddress, D> Resource<S, ParserPlaceholder, B, D> {
    pub fn into_expanded(
        self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<Resource<S, NoPlaceholder, B, D>, ExpansionError> {
        let Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        } = self;
        let directives = directives.resolve(
            &id,
            ProviderDirectiveSchema::for_id(schemas, &id, crate::schema::SchemaKind::Resource),
        )?;
        let attributes = into_expanded_value_map(attributes, Some(&id))?;
        Ok(Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        })
    }
}

impl<S, B: BindingAddress, D> Resource<S, ParserPlaceholder, B, D> {
    pub(crate) fn into_loop_template(
        self,
        schemas: &crate::schema::SchemaRegistry,
        element_type: Option<&crate::parser::TypeExpr>,
    ) -> Result<Resource<S, LoopSlot, B, D>, ExpansionError> {
        let Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        } = self;
        let directives = directives.into_loop_template(
            &id,
            ProviderDirectiveSchema::for_id(schemas, &id, crate::schema::SchemaKind::Resource),
            element_type,
        )?;
        let resource_id = id.to_string();
        Ok(Resource {
            id,
            attributes: attributes
                .into_iter()
                .map(|(name, value)| {
                    value
                        .into_loop_template()
                        .map(|value| (name.clone(), value))
                        .map_err(|error| error.in_resource_attribute(resource_id.clone(), name))
                })
                .collect::<Result<_, LeftoverPlaceholder>>()?,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        })
    }
}

impl<P: ValueKind, B: BindingAddress> Resource<ModuleSource, P, B> {
    pub fn from_id(id: ResourceId) -> Self {
        Self {
            id,
            attributes: IndexMap::new(),
            directives: Directives::default(),
            resolved_ignore_changes: ResolvedIgnoreChanges::default(),
            prefixes: Default::default(),
            binding: None,
            dependencies: UnexpandedDependencyFields::default(),
            module_source: None,
            default_tag_keys: DefaultTagKeys::default(),
            loop_provenance: LoopProvenance::default(),
            quoted_string_attrs: HashSet::new(),
            authored_slots: Default::default(),
            declaration: Default::default(),
        }
    }

    pub fn pending(resource_type: impl Into<String>) -> Self {
        Self::from_id(ResourceId::pending(resource_type))
    }

    pub fn new(resource_type: impl Into<String>, identity: impl Into<ResourceIdentity>) -> Self {
        Self::from_id(ResourceId::with_identity(resource_type, identity))
    }

    /// The resource's id wrapped as a [`PersistentId`] — i.e., an id
    /// that may legally enter state-load APIs.
    ///
    /// `Resource` is a leaf node and persists in state, so its id is
    /// `PersistentId`-typed. The wrapper is created by cloning the
    /// inner `ResourceId`; for owned consumption use `PersistentId::new(r.id.clone())`.
    pub fn persistent_id(&self) -> persistent_id::PersistentId {
        persistent_id::PersistentId::new(self.id.clone())
    }

    pub fn with_provider(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        identity: impl Into<ResourceIdentity>,
        provider_instance: Option<String>,
    ) -> Self {
        Self::from_id(ResourceId::with_provider_identity(
            provider,
            resource_type,
            identity,
            provider_instance,
        ))
    }

    pub fn pending_with_provider(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        provider_instance: Option<String>,
    ) -> Self {
        Self::from_id(ResourceId::pending_with_provider(
            provider,
            resource_type,
            provider_instance,
        ))
    }
}

impl<S, P: ValueKind, B: BindingAddress, D> AsRef<Self> for Resource<S, P, B, D> {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl<S: Clone, P: ValueKind, B: BindingAddress, D: Clone> Resource<S, P, B, D> {
    pub(crate) fn instantiate(&self) -> Self {
        let mut resource = self.clone();
        resource.id = self.id.instantiate_pending();
        resource.authored_slots.reinstance();
        resource
    }

    pub(crate) fn instantiate_with_identity(&self, identity: ResourceIdentity) -> Self {
        let mut resource = self.clone();
        resource.id = self.id.instantiate_with_identity(identity);
        resource.authored_slots.reinstance();
        resource
    }
}

impl<S, D> Resource<S, NoPlaceholder, AbsoluteBindingAddress, D> {
    /// Whether any value-bearing field contains a saved-plan secret marker.
    ///
    /// The exhaustive destructure keeps this security boundary compiler-checked
    /// when `Resource` gains another field.
    pub fn contains_redacted_secret_placeholders(&self) -> bool {
        let Resource {
            id: _id,
            attributes,
            directives: _directives,
            resolved_ignore_changes: _resolved_ignore_changes,
            prefixes: _prefixes,
            binding: _binding,
            dependencies: _dependency_bindings,
            module_source: _module_source,
            default_tag_keys: _default_tag_keys,
            loop_provenance: _loop_provenance,
            quoted_string_attrs: _quoted_string_attrs,
            authored_slots: _authored_slots,
            declaration: _declaration,
        } = self;
        attributes
            .values()
            .any(crate::value::contains_redacted_secret)
    }

    /// Remove module provenance while crossing into provider-owned code.
    pub(crate) fn into_provider_resource(self) -> ProviderResource {
        let Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies: _,
            module_source: _,
            default_tag_keys,
            loop_provenance: _,
            quoted_string_attrs,
            authored_slots,
            declaration,
        } = self;
        ProviderResource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies: (),
            module_source: None,
            default_tag_keys,
            loop_provenance: LoopProvenance::default(),
            quoted_string_attrs,
            authored_slots,
            declaration,
        }
    }

    /// Apply provider-normalized fields while retaining the exact live or
    /// saved module provenance already attached to this resource.
    pub(crate) fn apply_provider_resource(&mut self, provider: ProviderResource) {
        let module_source = self.module_source.take();
        let loop_provenance = std::mem::take(&mut self.loop_provenance);
        let Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies: (),
            module_source: _,
            default_tag_keys,
            loop_provenance: _,
            quoted_string_attrs,
            authored_slots: _authored_slots,
            declaration: _declaration,
        } = provider;
        self.id = id;
        self.attributes = attributes;
        self.directives = directives;
        self.resolved_ignore_changes = resolved_ignore_changes;
        self.prefixes = prefixes;
        self.binding = binding;
        self.module_source = module_source;
        self.default_tag_keys = default_tag_keys;
        self.loop_provenance = loop_provenance;
        self.quoted_string_attrs = quoted_string_attrs;
    }

    /// Returns the attributes projected to a `HashMap<String, Value>`.
    ///
    /// Lookup-only callers (validation, differ, plan display) still
    /// receive a `HashMap` — iteration over user-authored order is done
    /// directly via `self.attributes` (`IndexMap`), so flipping this
    /// helper would just force every downstream caller to widen its
    /// signature for no order benefit.
    /// Get an enum attribute using its provider API spelling.
    ///
    /// `Ok(None)` is returned only when the resource attribute is absent.
    /// Schema and present-value errors are returned as [`EnumAttrError`].
    pub fn get_enum_attr<'a>(
        &'a self,
        schema: &'a ResourceSchema,
        name: &str,
    ) -> Result<Option<EnumAttr<'a>>, EnumAttrError> {
        enum_attr_at_schema_path(schema, name, &[], self.get_attr(name))
    }

    /// Get an enum field from a struct-valued resource attribute.
    ///
    /// The root schema attribute must resolve directly to a struct; a list of
    /// structs is not accepted by this accessor.
    ///
    /// `Ok(None)` is returned only when the struct attribute or requested field
    /// value is absent. Schema and present-value errors are returned as
    /// [`EnumAttrError`].
    pub fn get_enum_struct_field<'a>(
        &'a self,
        schema: &'a ResourceSchema,
        struct_attr: &str,
        field_name: &str,
    ) -> Result<Option<EnumAttr<'a>>, EnumAttrError> {
        let attr_type = &schema
            .attributes
            .get(struct_attr)
            .ok_or_else(|| EnumAttrError::SchemaAttributeNotFound {
                path: struct_attr.to_string(),
            })?
            .attr_type;
        if !matches!(schema.shape_of(attr_type), Shape::Struct { .. }) {
            return Err(EnumAttrError::NotStruct {
                path: struct_attr.to_string(),
            });
        }

        let (field_type, path) = enum_attr_type_at_schema_path(schema, struct_attr, &[field_name])?;

        let value = match self.get_attr(struct_attr) {
            None => None,
            Some(Value::Concrete(ConcreteValue::Map(map))) => map.get(field_name),
            Some(_) => {
                return Err(EnumAttrError::StructValueNotMap {
                    path: struct_attr.to_string(),
                });
            }
        };
        enum_attr_for_value(schema, field_type, value, &path)
    }
}

impl<S, P: ValueKind, B: BindingAddress, D> Resource<S, P, B, D> {
    /// Returns the attributes projected to a `HashMap`.
    pub fn resolved_attributes(&self) -> HashMap<String, Value<P, B>> {
        self.attributes
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    pub fn get_attr(&self, key: &str) -> Option<&Value<P, B>> {
        self.attributes.get(key)
    }

    pub fn get_attr_mut(&mut self, key: &str) -> Option<&mut Value<P, B>> {
        self.attributes.get_mut(key)
    }

    pub fn set_attr(&mut self, key: impl Into<String>, value: Value<P, B>) {
        self.attributes.insert(key.into(), value);
    }

    pub fn with_attribute(mut self, key: impl Into<String>, value: Value<P, B>) -> Self {
        self.attributes.insert(key.into(), value);
        self
    }

    pub fn with_value_attributes(mut self, attrs: HashMap<String, Value<P, B>>) -> Self {
        self.attributes = attrs.into_iter().collect();
        self
    }
}

impl<S, P: ValueKind> Resource<S, P, AbsoluteBindingAddress> {
    pub fn with_absolute_binding(mut self, binding: AbsoluteBindingAddress) -> Self {
        self.binding = Some(binding);
        self
    }

    pub fn with_absolute_dependency_bindings(
        mut self,
        deps: BTreeSet<AbsoluteBindingAddress>,
    ) -> Self {
        self.dependencies.value_bindings = deps;
        self
    }
}

#[cfg(test)]
impl<S, D> Resource<S, NoPlaceholder, AbsoluteBindingAddress, D> {
    pub fn with_root_binding(mut self, binding: impl Into<String>) -> Self {
        self.binding = Some(RootScope::new().resolve(RelativeBindingName::new(binding.into())));
        self
    }
}

#[cfg(test)]
impl<S> Resource<S, NoPlaceholder, AbsoluteBindingAddress> {
    pub fn with_root_dependency_bindings(self, deps: BTreeSet<String>) -> Self {
        let root = RootScope::new();
        self.with_absolute_dependency_bindings(
            deps.into_iter()
                .map(|binding| root.resolve(RelativeBindingName::new(binding)))
                .collect(),
        )
    }
}

impl Resource {
    pub fn with_module_source(mut self, source: ModuleSource) -> Self {
        self.module_source = Some(source);
        self
    }
}

impl<S, P: ValueKind, B: BindingAddress, D> Resource<S, P, B, D> {
    /// Retain the value and provenance view used for saved-plan origins.
    /// Dependency metadata is owned separately by the graph-resolved payload.
    pub fn into_value_snapshot(self) -> Resource<S, P, B, ()> {
        self.with_dependency_phase(())
    }

    pub(crate) fn with_dependency_phase<E>(self, dependencies: E) -> Resource<S, P, B, E> {
        let Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies: _,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        } = self;
        Resource {
            id,
            attributes,
            directives,
            resolved_ignore_changes,
            prefixes,
            binding,
            dependencies,
            module_source,
            default_tag_keys,
            loop_provenance,
            quoted_string_attrs,
            authored_slots,
            declaration,
        }
    }
}
#[cfg(any(test, feature = "test-utils"))]
impl<S, P: ValueKind, B: BindingAddress> Resource<S, P, B> {
    pub fn into_resolved_dependency_phase_for_test(self) -> Resource<S, P, B, ()> {
        self.with_dependency_phase(())
    }
}
#[cfg(test)]
impl<S> Resource<S, NoPlaceholder, AbsoluteBindingAddress, ()> {
    pub(crate) fn into_unexpanded_for_test(self) -> Resource<S> {
        self.with_dependency_phase(Default::default())
    }
}

#[cfg(test)]
mod enum_attr_tests {
    use super::*;
    use crate::schema::{
        CompiledAttributeSchema as AttributeSchema, CompiledAttributeType as AttributeType,
        CompiledStructField as StructField, enum_identity,
    };

    fn status_enum_type() -> AttributeType {
        AttributeType::enum_(
            enum_identity("Status", Some("aws.s3.BucketVersioning")),
            Some(vec!["Enabled".to_string(), "Suspended".to_string()]),
            vec![],
            None,
            None,
        )
    }

    fn status_identity() -> TypeIdentity {
        enum_identity("Status", Some("aws.s3.BucketVersioning"))
    }

    fn open_status_enum_type() -> AttributeType {
        AttributeType::enum_(status_identity(), None, vec![], None, None)
    }

    fn ip_protocol_enum_type() -> AttributeType {
        AttributeType::enum_(
            enum_identity("IpProtocol", Some("aws.ec2.SecurityGroupRule")),
            Some(
                ["tcp", "udp", "icmp", "icmpv6", "-1"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            ),
            vec![("-1".to_string(), "all".to_string())],
            None,
            None,
        )
    }

    fn mfa_delete_status_identity() -> TypeIdentity {
        enum_identity("Status", Some("aws.s3.MfaDelete"))
    }

    fn schema_with_status() -> ResourceSchema {
        ResourceSchema::new("aws.s3.BucketVersioning")
            .attribute(AttributeSchema::optional("status", status_enum_type()).build())
    }

    fn options_struct_type(fields: Vec<StructField>) -> AttributeType {
        AttributeType::struct_("Options", fields)
    }

    fn schema_with_options(fields: Vec<StructField>) -> ResourceSchema {
        ResourceSchema::new("aws.s3.BucketVersioning")
            .attribute(AttributeSchema::optional("options", options_struct_type(fields)).build())
    }

    fn schema_with_rule_statements(
        statements_type: AttributeType,
        protocol_type: AttributeType,
    ) -> ResourceSchema {
        ResourceSchema::new("aws.ec2.SecurityGroup")
            .with_def(
                "Rule",
                AttributeType::struct_(
                    "Rule",
                    vec![StructField::optional("statements", statements_type).build()],
                ),
            )
            .with_def(
                "Statement",
                AttributeType::struct_(
                    "Statement",
                    vec![StructField::optional("protocol", protocol_type).build()],
                ),
            )
            .attribute(
                AttributeSchema::optional(
                    "rules",
                    AttributeType::list(AttributeType::ref_("Rule")),
                )
                .build(),
            )
    }

    fn schema_with_nested_rule_protocol(protocol_type: AttributeType) -> ResourceSchema {
        schema_with_rule_statements(
            AttributeType::unordered_list(AttributeType::ref_("Statement")),
            protocol_type,
        )
    }

    fn resource_with_attr(name: &str, value: ConcreteValue) -> Resource {
        Resource::with_provider("aws", "s3.BucketVersioning", "example", None)
            .with_attribute(name, Value::Concrete(value))
    }

    fn resource_with_options(fields: Vec<(&str, ConcreteValue)>) -> Resource {
        let map = fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), Value::Concrete(value)))
            .collect();
        resource_with_attr("options", ConcreteValue::Map(map))
    }

    fn canonical_status(api_value: &str) -> ConcreteValue {
        ConcreteValue::CanonicalEnum(CanonicalEnumValue::new_for_test(
            status_identity(),
            api_value,
        ))
    }

    fn assert_struct_field_enabled(resource: &Resource, schema: &ResourceSchema) {
        let attr = resource
            .get_enum_struct_field(schema, "options", "dns_support")
            .expect("valid enum field")
            .expect("present enum field");

        assert_eq!(attr.api_value(), "Enabled");
        assert_eq!(attr.identity(), &status_identity());
    }

    #[test]
    fn attribute_absent_is_ok_none() {
        let schema = schema_with_status();
        let resource: Resource =
            Resource::with_provider("aws", "s3.BucketVersioning", "example", None);

        assert!(matches!(
            resource.get_enum_attr(&schema, "status"),
            Ok(None)
        ));
    }

    #[test]
    fn missing_schema_attribute_is_an_error() {
        let schema = schema_with_status();
        let resource: Resource =
            Resource::with_provider("aws", "s3.BucketVersioning", "example", None);

        assert!(matches!(
            resource.get_enum_attr(&schema, "missing"),
            Err(EnumAttrError::SchemaAttributeNotFound { path }) if path == "missing"
        ));
    }

    #[test]
    fn non_enum_attribute_is_an_error() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning")
            .attribute(AttributeSchema::optional("name", AttributeType::string()).build());
        let resource = resource_with_attr("name", ConcreteValue::String("x".into()));

        assert!(matches!(
            resource.get_enum_attr(&schema, "name"),
            Err(EnumAttrError::NotEnum { path }) if path == "name"
        ));
    }

    #[test]
    fn matching_canonical_enum_is_returned() {
        let schema = schema_with_status();
        let resource = resource_with_attr("status", canonical_status("Enabled"));

        let attr = resource
            .get_enum_attr(&schema, "status")
            .expect("valid enum")
            .expect("present enum");

        assert_eq!(attr.api_value(), "Enabled");
        assert_eq!(attr.identity(), &status_identity());
    }

    #[test]
    fn matching_canonical_enum_with_non_member_api_value_is_an_error() {
        let schema = schema_with_status();
        let resource = resource_with_attr("status", canonical_status("Retired"));

        assert!(matches!(
            resource.get_enum_attr(&schema, "status"),
            Err(EnumAttrError::NotAMember { path, .. }) if path == "status"
        ));
    }

    #[test]
    fn enum_identifier_is_an_error() {
        let schema = schema_with_status();
        let resource = resource_with_attr(
            "status",
            ConcreteValue::enum_identifier("aws.s3.BucketVersioning.Status.enabled"),
        );

        assert!(matches!(
            resource.get_enum_attr(&schema, "status"),
            Err(EnumAttrError::UnexpectedShape { path, .. }) if path == "status"
        ));
    }

    #[test]
    fn exact_closed_enum_string_is_returned_as_is() {
        let schema = schema_with_status();
        let resource = resource_with_attr("status", ConcreteValue::String("Enabled".into()));

        let attr = resource
            .get_enum_attr(&schema, "status")
            .expect("valid enum")
            .expect("present enum");

        assert_eq!(attr.api_value(), "Enabled");
        assert_eq!(attr.identity(), &status_identity());
    }

    #[test]
    fn folded_closed_enum_string_is_an_error() {
        let schema = schema_with_status();
        let resource = resource_with_attr("status", ConcreteValue::String("enabled".into()));

        assert!(matches!(
            resource.get_enum_attr(&schema, "status"),
            Err(EnumAttrError::NotAMember { path, .. }) if path == "status"
        ));
    }

    #[test]
    fn dsl_alias_is_not_accepted_as_a_string_api_value() {
        let schema = ResourceSchema::new("aws.ec2.SecurityGroupRule")
            .attribute(AttributeSchema::optional("protocol", ip_protocol_enum_type()).build());
        let alias = Value::Concrete(ConcreteValue::String("all".into()));
        let api_value = Value::Concrete(ConcreteValue::String("-1".into()));

        assert!(matches!(
            enum_attr_at_schema_path(&schema, "protocol", &[], Some(&alias)),
            Err(EnumAttrError::NotAMember { path, .. }) if path == "protocol"
        ));

        let attr = enum_attr_at_schema_path(&schema, "protocol", &[], Some(&api_value))
            .expect("API spelling is valid")
            .expect("protocol is present");
        assert_eq!(attr.api_value(), "-1");
    }

    #[test]
    fn nested_list_struct_schema_path_returns_valid_member() {
        let schema = schema_with_nested_rule_protocol(ip_protocol_enum_type());
        let value = Value::Concrete(ConcreteValue::String("tcp".into()));

        let attr =
            enum_attr_at_schema_path(&schema, "rules", &["statements", "protocol"], Some(&value))
                .expect("valid nested enum")
                .expect("nested enum is present");

        assert_eq!(attr.api_value(), "tcp");
    }

    #[test]
    fn nested_list_struct_schema_path_returns_matching_canonical_enum() {
        let schema = schema_with_nested_rule_protocol(ip_protocol_enum_type());
        let value = Value::Concrete(ConcreteValue::CanonicalEnum(
            CanonicalEnumValue::new_for_test(
                enum_identity("IpProtocol", Some("aws.ec2.SecurityGroupRule")),
                "tcp",
            ),
        ));

        let attr =
            enum_attr_at_schema_path(&schema, "rules", &["statements", "protocol"], Some(&value))
                .expect("valid nested enum")
                .expect("nested enum is present");

        assert_eq!(attr.api_value(), "tcp");
        assert_eq!(
            attr.identity(),
            &enum_identity("IpProtocol", Some("aws.ec2.SecurityGroupRule"))
        );
    }

    #[test]
    fn nested_list_struct_schema_path_rejects_non_member() {
        let schema = schema_with_nested_rule_protocol(ip_protocol_enum_type());
        let value = Value::Concrete(ConcreteValue::String("gre".into()));

        assert!(matches!(
            enum_attr_at_schema_path(
                &schema,
                "rules",
                &["statements", "protocol"],
                Some(&value),
            ),
            Err(EnumAttrError::NotAMember { path, .. })
                if path == "rules.statements.protocol"
        ));
    }

    #[test]
    fn nested_list_struct_schema_path_reports_missing_segment() {
        let schema = schema_with_nested_rule_protocol(ip_protocol_enum_type());
        let value = Value::Concrete(ConcreteValue::String("tcp".into()));

        assert!(matches!(
            enum_attr_at_schema_path(
                &schema,
                "rules",
                &["statements", "missing"],
                Some(&value),
            ),
            Err(EnumAttrError::SchemaFieldNotFound { path })
                if path == "rules.statements.missing"
        ));
    }

    #[test]
    fn nested_list_struct_schema_path_reports_non_struct_segment() {
        let schema = schema_with_nested_rule_protocol(ip_protocol_enum_type());

        assert!(matches!(
            enum_attr_at_schema_path(
                &schema,
                "rules",
                &["statements", "protocol", "member"],
                None,
            ),
            Err(EnumAttrError::NotStruct { path })
                if path == "rules.statements.protocol"
        ));
    }

    #[test]
    fn nested_map_struct_schema_path_is_not_peeled() {
        let schema = schema_with_rule_statements(
            AttributeType::map(AttributeType::ref_("Statement")),
            ip_protocol_enum_type(),
        );

        assert!(matches!(
            enum_attr_at_schema_path(
                &schema,
                "rules",
                &["statements", "protocol"],
                None,
            ),
            Err(EnumAttrError::NotStruct { path }) if path == "rules.statements"
        ));
    }

    #[test]
    fn nested_union_struct_schema_path_is_not_peeled() {
        let schema = schema_with_rule_statements(
            AttributeType::union(vec![
                AttributeType::ref_("Statement"),
                AttributeType::string(),
            ]),
            ip_protocol_enum_type(),
        );

        assert!(matches!(
            enum_attr_at_schema_path(
                &schema,
                "rules",
                &["statements", "protocol"],
                None,
            ),
            Err(EnumAttrError::NotStruct { path }) if path == "rules.statements"
        ));
    }

    #[test]
    fn self_referential_list_schema_path_exhausts_the_walk_budget() {
        let schema = ResourceSchema::new("aws.ec2.SecurityGroup")
            .with_def(
                "Recursive",
                AttributeType::list(AttributeType::ref_("Recursive")),
            )
            .attribute(
                AttributeSchema::optional("rules", AttributeType::ref_("Recursive")).build(),
            );

        assert!(matches!(
            enum_attr_at_schema_path(&schema, "rules", &["protocol"], None),
            Err(EnumAttrError::SchemaTooDeep { path }) if path == "rules"
        ));
    }

    #[test]
    fn nested_list_struct_schema_path_rejects_non_enum_leaf() {
        let schema = schema_with_nested_rule_protocol(AttributeType::string());
        let value = Value::Concrete(ConcreteValue::String("tcp".into()));

        assert!(matches!(
            enum_attr_at_schema_path(
                &schema,
                "rules",
                &["statements", "protocol"],
                Some(&value),
            ),
            Err(EnumAttrError::NotEnum { path }) if path == "rules.statements.protocol"
        ));
    }

    #[test]
    fn nested_list_enum_leaf_is_not_peeled() {
        let schema = schema_with_nested_rule_protocol(AttributeType::list(ip_protocol_enum_type()));

        assert!(matches!(
            enum_attr_at_schema_path(&schema, "rules", &["statements", "protocol"], None,),
            Err(EnumAttrError::NotEnum { path }) if path == "rules.statements.protocol"
        ));
    }

    #[test]
    fn nested_list_struct_schema_path_absent_value_is_ok_none() {
        let schema = schema_with_nested_rule_protocol(ip_protocol_enum_type());

        assert!(matches!(
            enum_attr_at_schema_path(&schema, "rules", &["statements", "protocol"], None,),
            Ok(None)
        ));
    }

    #[test]
    fn open_enum_string_is_returned_verbatim() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning")
            .attribute(AttributeSchema::optional("status", open_status_enum_type()).build());
        let resource = resource_with_attr(
            "status",
            ConcreteValue::String("vendor_VALUE-with-MixedCase".into()),
        );

        let attr = resource
            .get_enum_attr(&schema, "status")
            .expect("valid enum")
            .expect("present enum");

        assert_eq!(attr.api_value(), "vendor_VALUE-with-MixedCase");
        assert_eq!(attr.identity(), &status_identity());
    }

    #[test]
    fn mismatched_canonical_enum_identity_is_an_error() {
        let schema = schema_with_status();
        let resource = resource_with_attr(
            "status",
            ConcreteValue::CanonicalEnum(CanonicalEnumValue::new_for_test(
                mfa_delete_status_identity(),
                "Enabled",
            )),
        );

        assert!(matches!(
            resource.get_enum_attr(&schema, "status"),
            Err(EnumAttrError::EnumIdentityMismatch { path, .. }) if path == "status"
        ));
    }

    #[test]
    fn non_enum_value_shape_is_an_error() {
        let schema = schema_with_status();
        let resource = resource_with_attr("status", ConcreteValue::Int(1));

        assert!(matches!(
            resource.get_enum_attr(&schema, "status"),
            Err(EnumAttrError::UnexpectedShape { path, .. }) if path == "status"
        ));
    }

    #[test]
    fn invalid_public_string_is_in_error_display() {
        let schema = schema_with_status();
        let invalid = "Retired";
        let resource = resource_with_attr("status", ConcreteValue::String(invalid.into()));

        let error = match resource.get_enum_attr(&schema, "status") {
            Err(error) => error,
            Ok(_) => panic!("invalid closed enum member must fail"),
        };

        assert!(matches!(&error, EnumAttrError::NotAMember { .. }));
        assert!(error.to_string().contains(invalid));
    }

    #[test]
    fn ref_typed_attribute_is_resolved_through_defs() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning")
            .with_def("VersioningStatus", status_enum_type())
            .attribute(
                AttributeSchema::optional("status", AttributeType::ref_("VersioningStatus"))
                    .build(),
            );
        let cases = [
            canonical_status("Enabled"),
            ConcreteValue::String("Enabled".into()),
        ];

        for value in cases {
            let resource = resource_with_attr("status", value);

            let attr = resource
                .get_enum_attr(&schema, "status")
                .expect("valid enum")
                .expect("present enum");

            assert_eq!(attr.api_value(), "Enabled");
            assert_eq!(attr.identity(), &status_identity());
        }
    }

    #[test]
    fn struct_attribute_absent_is_ok_none() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource: Resource =
            Resource::with_provider("aws", "s3.BucketVersioning", "example", None);

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Ok(None)
        ));
    }

    #[test]
    fn struct_value_that_is_not_a_map_is_an_error() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource = resource_with_attr("options", ConcreteValue::String("Enabled".into()));

        assert!(matches!(
            resource
                .get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::StructValueNotMap { path }) if path == "options"
        ));
    }

    #[test]
    fn missing_struct_schema_field_is_an_error() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_hostnames", status_enum_type()).build(),
        ]);
        let resource = resource_with_options(vec![("dns_support", canonical_status("Enabled"))]);

        assert!(matches!(
            resource
                .get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::SchemaFieldNotFound { path }) if path == "options.dns_support"
        ));
    }

    #[test]
    fn non_struct_schema_attribute_is_an_error() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning")
            .attribute(AttributeSchema::optional("options", AttributeType::string()).build());
        let resource = resource_with_attr("options", ConcreteValue::String("Enabled".into()));

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::NotStruct { path }) if path == "options"
        ));
    }

    #[test]
    fn list_struct_schema_is_not_a_struct_field_accessor_when_value_is_absent() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning").attribute(
            AttributeSchema::optional(
                "options",
                AttributeType::list(options_struct_type(vec![
                    StructField::optional("dns_support", status_enum_type()).build(),
                ])),
            )
            .build(),
        );
        let resource: Resource =
            Resource::with_provider("aws", "s3.BucketVersioning", "example", None);

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::NotStruct { path }) if path == "options"
        ));
    }

    #[test]
    fn list_struct_schema_is_not_a_struct_field_accessor_when_value_is_present() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning").attribute(
            AttributeSchema::optional(
                "options",
                AttributeType::list(options_struct_type(vec![
                    StructField::optional("dns_support", status_enum_type()).build(),
                ])),
            )
            .build(),
        );
        let resource = resource_with_attr("options", ConcreteValue::List(Vec::new()));

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::NotStruct { path }) if path == "options"
        ));
    }

    #[test]
    fn non_enum_struct_field_is_an_error() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", AttributeType::string()).build(),
        ]);
        let resource = resource_with_options(vec![(
            "dns_support",
            ConcreteValue::String("Enabled".into()),
        )]);

        assert!(matches!(
            resource
                .get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::NotEnum { path }) if path == "options.dns_support"
        ));
    }

    #[test]
    fn absent_struct_attribute_does_not_hide_non_enum_field() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", AttributeType::string()).build(),
        ]);
        let resource: Resource =
            Resource::with_provider("aws", "s3.BucketVersioning", "example", None);

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::NotEnum { path }) if path == "options.dns_support"
        ));
    }

    #[test]
    fn struct_field_absent_from_map_is_ok_none() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource = resource_with_options(vec![("dns_hostnames", canonical_status("Enabled"))]);

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Ok(None)
        ));
    }

    #[test]
    fn struct_field_accepts_matching_canonical_enum() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource = resource_with_options(vec![("dns_support", canonical_status("Enabled"))]);

        assert_struct_field_enabled(&resource, &schema);
    }

    #[test]
    fn struct_field_rejects_enum_identifier() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource = resource_with_options(vec![(
            "dns_support",
            ConcreteValue::enum_identifier("aws.s3.BucketVersioning.Status.enabled"),
        )]);

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::UnexpectedShape { path, .. }) if path == "options.dns_support"
        ));
    }

    #[test]
    fn struct_field_accepts_exact_closed_enum_string() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource = resource_with_options(vec![(
            "dns_support",
            ConcreteValue::String("Enabled".into()),
        )]);

        assert_struct_field_enabled(&resource, &schema);
    }

    #[test]
    fn struct_field_rejects_folded_closed_enum_string() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource = resource_with_options(vec![(
            "dns_support",
            ConcreteValue::String("enabled".into()),
        )]);

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::NotAMember { path, .. }) if path == "options.dns_support"
        ));
    }

    #[test]
    fn struct_field_rejects_mismatched_canonical_enum_identity() {
        let schema = schema_with_options(vec![
            StructField::optional("dns_support", status_enum_type()).build(),
        ]);
        let resource = resource_with_options(vec![(
            "dns_support",
            ConcreteValue::CanonicalEnum(CanonicalEnumValue::new_for_test(
                mfa_delete_status_identity(),
                "Enabled",
            )),
        )]);

        assert!(matches!(
            resource.get_enum_struct_field(&schema, "options", "dns_support"),
            Err(EnumAttrError::EnumIdentityMismatch { path, .. })
                if path == "options.dns_support"
        ));
    }

    #[test]
    fn struct_field_resolves_ref_typed_struct_through_defs() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning")
            .with_def(
                "Options",
                options_struct_type(vec![
                    StructField::optional("dns_support", status_enum_type()).build(),
                ]),
            )
            .attribute(
                AttributeSchema::optional("options", AttributeType::ref_("Options")).build(),
            );
        let cases = [
            canonical_status("Enabled"),
            ConcreteValue::String("Enabled".into()),
        ];

        for value in cases {
            let resource = resource_with_options(vec![("dns_support", value)]);

            assert_struct_field_enabled(&resource, &schema);
        }
    }

    #[test]
    fn struct_field_resolves_ref_typed_field_through_defs() {
        let schema = ResourceSchema::new("aws.s3.BucketVersioning")
            .with_def("VersioningStatus", status_enum_type())
            .attribute(
                AttributeSchema::optional(
                    "options",
                    options_struct_type(vec![
                        StructField::optional(
                            "dns_support",
                            AttributeType::ref_("VersioningStatus"),
                        )
                        .build(),
                    ]),
                )
                .build(),
            );
        let cases = [
            canonical_status("Enabled"),
            ConcreteValue::String("Enabled".into()),
        ];

        for value in cases {
            let resource = resource_with_options(vec![("dns_support", value)]);

            assert_struct_field_enabled(&resource, &schema);
        }
    }
}

/// Require apply-stage known-value proofs for every provider-bound attribute.
pub(crate) fn assert_resource_known_for_apply<S, D>(
    resource: &Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>,
    context: &knowledge::KnowledgeContext<
        '_,
        NoPlaceholder,
        AbsoluteBindingAddress,
        knowledge::Apply,
    >,
) -> Result<(), crate::value::SerializationError> {
    for value in resource.attributes.values() {
        require_known_for_apply(
            value
                .knowledge(context)
                .map_err(knowledge_serialization_error)?,
        )?;
    }
    Ok(())
}

/// Apply dispatch can obtain a value only through the apply-stage projection.
pub(crate) fn require_known_for_apply<'a>(
    value: knowledge::Knowledge<'a, NoPlaceholder, AbsoluteBindingAddress, knowledge::Apply>,
) -> Result<knowledge::KnownValue<'a>, crate::value::SerializationError> {
    let rejection = serialization_rejection(&value);
    knowledge::KnownValue::from_apply(value)
        .map_err(|error| rejection.unwrap_or_else(|| knowledge_serialization_error(error)))
}

/// Narrow structural classifier evidence while preserving serialization diagnostics.
#[cfg(test)]
pub(crate) fn require_known_value<'a>(
    value: knowledge::Classification<'a>,
) -> Result<knowledge::KnownValue<'a>, crate::value::SerializationError> {
    require_known_classification(value)
}

pub(crate) fn require_known_classification<'a, P: PlaceholderKind>(
    value: knowledge::Classification<'a, P>,
) -> Result<knowledge::KnownValue<'a, P>, crate::value::SerializationError> {
    value.project_known(|value| {
        serialization_rejection(value).unwrap_or_else(|| {
            knowledge_serialization_error(knowledge::KnowledgeError::InvalidStage {
                operation: "known-value projection",
            })
        })
    })
}

fn serialization_rejection<P: PlaceholderKind>(
    value: &knowledge::Classification<'_, P>,
) -> Option<crate::value::SerializationError> {
    use knowledge::{Classification, ShapeView};
    match value {
        Classification::Known(_) => None,
        Classification::Failed(value) => Some(knowledge_serialization_error(value.error())),
        Classification::ShapeKnown(shape) => {
            // Coalesce can expose known membership while its selection has
            // not run. Its root expression remains ineligible for dispatch.
            if knowledge::ClassifiedRef::Shape(shape).coalesce().is_some() {
                return Some(crate::value::SerializationError::UnresolvedCoalesce {
                    context: crate::value::SerializationContext::WasmBoundary,
                });
            }
            shape.visit(
                |view| match view {
                    ShapeView::List(items) => items.iter().find_map(serialization_rejection),
                    ShapeView::Map(items) => items.values().find_map(serialization_rejection),
                },
                |secret| secret.require_known_for_serialization().err(),
            )
        }
        Classification::Pending(value) => value.visit(
            |_, _, _| unresolved_value_error(&value.to_value()).err(),
            |secret| secret.require_known_for_serialization().err(),
        ),
    }
}
pub(crate) fn knowledge_serialization_error(
    error: knowledge::KnowledgeError,
) -> crate::value::SerializationError {
    use crate::value::{SerializationContext, SerializationError};
    use knowledge::KnowledgeError;
    match error {
        KnowledgeError::Unavailable { name, reason, .. } => {
            let error = SerializationError::UnresolvedFunctionCall {
                name,
                context: SerializationContext::WasmBoundary,
            };
            match reason {
                SecretDiagnosticError::Public(_) => error,
                SecretDiagnosticError::InsideSecret => error.inside_secret(),
            }
        }
        KnowledgeError::UnavailableHistoricalSecret(error) => {
            SerializationError::UnavailableSecret(error)
        }
        KnowledgeError::UnresolvedAtBoundary { .. }
        | KnowledgeError::InvalidStage { .. }
        | KnowledgeError::Cycle { .. } => SerializationError::Knowledge {
            error: Box::new(error.into()),
            context: SerializationContext::WasmBoundary,
        },
    }
}

// Select the established diagnostic for a pending expression. Availability is
// decided by Classification before this formatter is entered.
fn unresolved_value_error<P: PlaceholderKind>(
    value: &Value<P>,
) -> Result<(), crate::value::SerializationError> {
    let context = crate::value::SerializationContext::WasmBoundary;
    match value {
        Value::Deferred(DeferredValue::ProviderFunction(_)) => {
            Err(crate::value::SerializationError::UnresolvedProviderFunction)
        }

        Value::Deferred(DeferredValue::ModuleIf(_)) => {
            Err(crate::value::SerializationError::UnexpandedModuleIf { context })
        }
        Value::Deferred(DeferredValue::Secret(inner)) => inner.value().try_inspect(|value| {
            require_known_classification(
                value
                    .knowledge(&knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .map_err(knowledge_serialization_error)?,
            )
            .map(|_| ())
        }),
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            Err(crate::value::SerializationError::UnresolvedResourceRef {
                path: path.to_dot_string(),
                context,
            })
        }
        Value::Deferred(DeferredValue::BindingRef { binding }) => {
            Err(crate::value::SerializationError::UnresolvedResourceRef {
                path: binding.to_string(),
                context,
            })
        }
        Value::Deferred(DeferredValue::Coalesce { .. }) => {
            Err(crate::value::SerializationError::UnresolvedCoalesce { context })
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(_)) => {
            Err(crate::value::SerializationError::UnresolvedIntegerArithmetic { context })
        }
        Value::Deferred(DeferredValue::Interpolation(_)) => {
            Err(crate::value::SerializationError::UnresolvedInterpolation { context })
        }
        Value::Deferred(
            DeferredValue::FunctionCall { name, .. } | DeferredValue::Unavailable { name, .. },
        ) => Err(crate::value::SerializationError::UnresolvedFunctionCall {
            name: name.to_string(),
            context,
        }),
        Value::Deferred(DeferredValue::ResolvedFunctionCall { function, .. }) => {
            Err(crate::value::SerializationError::UnresolvedFunctionCall {
                name: function.name.clone(),
                context,
            })
        }
        Value::Deferred(DeferredValue::Access(_)) => {
            Err(crate::value::SerializationError::UnresolvedAccess {
                expression: crate::value::format_value(value),
                context,
            })
        }
        Value::Deferred(DeferredValue::Unknown(reason)) => {
            Err(crate::value::SerializationError::UnknownNotAllowed {
                reason: Box::new(reason.clone()),
                context,
            })
        }
        Value::Deferred(DeferredValue::Placeholder(_)) => {
            let knowledge = value
                .knowledge(&knowledge::KnowledgeContext::validation())
                .map_err(knowledge_serialization_error)?;
            Err(knowledge_serialization_error(
                knowledge::KnowledgeError::UnresolvedAtBoundary {
                    sites: knowledge.sites().collect(),
                },
            ))
        }
        Value::Concrete(_) => Err(knowledge_serialization_error(
            knowledge::KnowledgeError::InvalidStage {
                operation: "known-value projection",
            },
        )),
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<
                crate::resource::AbsoluteBindingAddress,
            >(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<
                crate::resource::AbsoluteBindingAddress,
            >(never) {}
        }
    }
}

/// Marker for state whose post-apply read left attributes unresolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PartialReadMarkerWire")]
pub struct PartialReadMarker {
    pending: PendingReRead,
    missing_attributes: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialReadMarkerWire {
    pending: PendingReRead,
    missing_attributes: BTreeSet<String>,
}

impl TryFrom<PartialReadMarkerWire> for PartialReadMarker {
    type Error = &'static str;

    fn try_from(wire: PartialReadMarkerWire) -> Result<Self, Self::Error> {
        Self::new(wire.pending, wire.missing_attributes)
            .ok_or("partial-read marker must contain at least one missing attribute")
    }
}

impl PartialReadMarker {
    /// Build a marker only when at least one attribute is still unresolved.
    pub fn new(pending: PendingReRead, missing_attributes: BTreeSet<String>) -> Option<Self> {
        (!missing_attributes.is_empty()).then_some(Self {
            pending,
            missing_attributes,
        })
    }

    pub fn pending(&self) -> &PendingReRead {
        &self.pending
    }

    pub fn missing_attributes(&self) -> &BTreeSet<String> {
        &self.missing_attributes
    }

    pub fn into_parts(self) -> (PendingReRead, BTreeSet<String>) {
        (self.pending, self.missing_attributes)
    }
}

/// A loaded managed resource that is known to exist and has a validated
/// provider identifier.
///
/// The fields stay private so production callers cannot pair one state's
/// attributes with another resource's identifier. [`Current::from_state`] is
/// the only production path that can mint this type.
#[derive(Debug, Clone)]
pub struct PresentResourceState {
    state: SnapshotState,
    identifier: AppliedIdentifier,
}

impl crate::resource::DifferEq for PresentResourceState {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            state: left_state,
            identifier: left_identifier,
        } = self;
        let Self {
            state: right_state,
            identifier: right_identifier,
        } = other;
        crate::resource::DifferEq::differ_eq(left_state, right_state)
            && left_identifier == right_identifier
    }
}

impl PresentResourceState {
    pub fn state(&self) -> &SnapshotState {
        &self.state
    }

    pub fn identifier(&self) -> &AppliedIdentifier {
        &self.identifier
    }

    pub fn into_parts(self) -> (SnapshotState, AppliedIdentifier) {
        (self.state, self.identifier)
    }
}

/// A loaded managed resource that is known not to exist.
///
/// The field is private so callers outside `carina-core` must classify raw
/// provider state through [`Current::from_state`].
#[derive(Debug, Clone)]
pub struct AbsentState(SnapshotState);

impl crate::resource::DifferEq for AbsentState {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self(left_0) = self;
        let Self(right_0) = other;
        crate::resource::DifferEq::differ_eq(left_0, right_0)
    }
}

impl AbsentState {
    pub fn state(&self) -> &SnapshotState {
        &self.0
    }

    pub fn into_state(self) -> SnapshotState {
        self.0
    }
}

/// A loaded managed resource that exists but has no valid provider identifier.
///
/// The fields are private so callers outside `carina-core` must classify raw
/// provider state through [`Current::from_state`].
#[derive(Debug, Clone)]
pub struct UnidentifiedState {
    state: SnapshotState,
    // Host-only diagnostic evidence; never part of persisted state or equality.
    moved_from: Option<Box<ResourceId>>,
}

impl crate::resource::DifferEq for UnidentifiedState {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            state: left_state,
            moved_from: _,
        } = self;
        let Self {
            state: right_state,
            moved_from: _,
        } = other;
        crate::resource::DifferEq::differ_eq(left_state, right_state)
    }
}

impl UnidentifiedState {
    pub fn state(&self) -> &SnapshotState {
        &self.state
    }

    pub fn into_state(self) -> SnapshotState {
        self.state
    }

    pub(crate) fn moved_from(&self) -> Option<&ResourceId> {
        self.moved_from.as_deref()
    }
}

/// Typed current-instance state for a managed resource.
///
/// Callers must match every variant instead of flattening this type. That
/// keeps a future lifecycle variant compile-visible at every classification
/// boundary.
///
/// ```compile_fail
/// use carina_core::resource::{Current, SnapshotState};
///
/// fn flatten(current: Current) -> SnapshotState {
///     current.into_state()
/// }
/// ```
///
/// ```compile_fail
/// use carina_core::resource::{Current, SnapshotState};
///
/// fn flatten(current: &Current) -> &SnapshotState {
///     current.state()
/// }
/// ```
///
/// Lifecycle variants cannot be constructed from raw state outside
/// `carina-core`:
///
/// ```compile_fail
/// use carina_core::resource::{Current, ResourceId, SnapshotState};
///
/// let id = ResourceId::with_identity("test.Resource", "example");
/// let current = Current::Absent(SnapshotState::not_found(id));
/// ```
///
/// ```compile_fail
/// use carina_core::resource::{Current, ResourceId, SnapshotState};
///
/// let id = ResourceId::with_identity("test.Resource", "example");
/// let state = SnapshotState::existing(id, std::collections::BTreeMap::new());
/// let current = Current::MissingIdentifier(state);
/// ```
///
/// Resource routes cannot be reassigned directly outside the checked move
/// seam:
///
/// ```compile_fail
/// use carina_core::effect::MoveAuthority;
/// use carina_core::resource::Current;
/// fn bypass_resume_route(mut current: Current, authority: &MoveAuthority<'_>) {
///     current.rebind_for_move(authority);
/// }
/// ```
#[derive(Debug, Clone)]
pub enum Current {
    Absent(AbsentState),
    Present(PresentResourceState),
    CreateInFlight(InFlightCreate),
    CreateOutcomeUnknown(UnknownCreateOutcome),
    MissingIdentifier(UnidentifiedState),
}

impl crate::resource::DifferEq for Current {
    fn differ_eq(&self, other: &Self) -> bool {
        let variant = |value: &Self| match value {
            Self::Absent(_kind_0) => 0,
            Self::Present(_kind_0) => 1,
            Self::CreateInFlight(_kind_0) => 2,
            Self::CreateOutcomeUnknown(_kind_0) => 3,
            Self::MissingIdentifier(_kind_0) => 4,
        };
        if variant(self) != variant(other) {
            return false;
        }
        match self {
            Self::Absent(left_0) => {
                let Self::Absent(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            Self::Present(left_0) => {
                let Self::Present(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            Self::CreateInFlight(left_0) => {
                let Self::CreateInFlight(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            Self::CreateOutcomeUnknown(left_0) => {
                let Self::CreateOutcomeUnknown(right_0) = other else {
                    unreachable!("matching variants")
                };
                left_0 == right_0
            }
            Self::MissingIdentifier(left_0) => {
                let Self::MissingIdentifier(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
        }
    }
}

/// Mutable projection of a [`Current`] variant that carries provider state.
pub struct StateBearingCurrentMut<'a> {
    state: &'a mut SnapshotState,
}

impl StateBearingCurrentMut<'_> {
    pub fn attributes_mut(&mut self) -> &mut BTreeMap<String, SnapshotValue> {
        &mut self.state.attributes
    }

    pub fn apply_transformed_state(self, transformed: SnapshotState) {
        let SnapshotState {
            id: _id,
            identifier: _identifier,
            attributes,
            exists: _exists,
            dependency_bindings,
            partial_read,
        } = transformed;
        self.state.attributes = attributes;
        self.state.dependency_bindings = dependency_bindings;
        self.state.partial_read = partial_read;
    }
}

impl Current {
    pub fn absent(id: ResourceId) -> Self {
        Self::Absent(AbsentState(SnapshotState::not_found(id)))
    }

    pub fn from_state(state: State) -> Self {
        Self::from_snapshot(state.into())
    }

    pub fn from_snapshot(state: SnapshotState) -> Self {
        if !state.exists {
            return Self::Absent(AbsentState(state));
        }
        let Some(identifier) = state
            .identifier
            .as_deref()
            .and_then(|identifier| AppliedIdentifier::new(identifier).ok())
        else {
            return Self::MissingIdentifier(UnidentifiedState {
                state,
                moved_from: None,
            });
        };
        Self::Present(PresentResourceState { state, identifier })
    }

    pub fn create_in_flight(pending: InFlightCreate) -> Self {
        Self::CreateInFlight(pending)
    }

    pub fn create_outcome_unknown(unknown: UnknownCreateOutcome) -> Self {
        Self::CreateOutcomeUnknown(unknown)
    }

    pub fn id(&self) -> &ResourceId {
        match self {
            Self::Absent(state) => &state.0.id,
            Self::Present(present) => &present.state.id,
            Self::CreateInFlight(pending) => pending.id(),
            Self::CreateOutcomeUnknown(unknown) => unknown.id(),
            Self::MissingIdentifier(state) => &state.state.id,
        }
    }

    /// Narrow to variants that carry provider-observed state.
    ///
    /// ```compile_fail
    /// use carina_core::resource::{Current, SnapshotState};
    ///
    /// fn overwrite(current: &mut Current, transformed: SnapshotState) {
    ///     current.apply_transformed_state(transformed);
    /// }
    /// ```
    pub fn state_bearing_mut(&mut self) -> Option<StateBearingCurrentMut<'_>> {
        match self {
            Self::Absent(state) => Some(StateBearingCurrentMut {
                state: &mut state.0,
            }),
            Self::Present(present) => Some(StateBearingCurrentMut {
                state: &mut present.state,
            }),
            Self::CreateInFlight(_pending) => None,
            Self::CreateOutcomeUnknown(_unknown) => None,
            Self::MissingIdentifier(state) => Some(StateBearingCurrentMut {
                state: &mut state.state,
            }),
        }
    }

    pub fn attributes_mut(&mut self) -> Option<&mut BTreeMap<String, SnapshotValue>> {
        self.state_bearing_mut()
            .map(|projection| &mut projection.state.attributes)
    }

    pub(crate) fn rebind_for_move(
        &mut self,
        authority: &MoveAuthority<'_>,
    ) -> Result<(), CurrentMoveRoutingMismatch> {
        if self.id() != authority.from() {
            return Err(CurrentMoveRoutingMismatch::new(self.id(), authority.from()));
        }
        let to = authority.to();
        match self {
            Self::Absent(state) => state.0.id = to.clone(),
            Self::Present(present) => present.state.id = to.clone(),
            Self::CreateInFlight(pending) => {
                pending.rebind_for_move(authority)?;
            }
            Self::CreateOutcomeUnknown(unknown) => {
                unknown.rebind_for_move(authority)?;
            }
            Self::MissingIdentifier(state) => {
                state.state.id = to.clone();
                if let Some(from) = authority.authored_from() {
                    state.moved_from = Some(Box::new(from.clone()));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn clear_moved_from(&mut self) {
        match self {
            Self::MissingIdentifier(state) => state.moved_from = None,
            Self::CreateInFlight(pending) => pending.clear_moved_from(),
            Self::CreateOutcomeUnknown(unknown) => unknown.clear_moved_from(),
            Self::Absent(_) | Self::Present(_) => {}
        }
    }

    pub fn set_dependency_bindings(&mut self, dependency_bindings: StateDestroyDependencies) {
        match self {
            Self::Absent(state) => state.0.dependency_bindings = dependency_bindings.into(),
            Self::Present(present) => {
                present.state.dependency_bindings = dependency_bindings.into();
            }
            Self::CreateInFlight(pending) => *pending.dependency_bindings = dependency_bindings,
            Self::CreateOutcomeUnknown(unknown) => {
                *unknown.dependency_bindings = dependency_bindings
            }
            Self::MissingIdentifier(state) => {
                state.state.dependency_bindings = dependency_bindings.into();
            }
        }
    }

    fn into_plan_input(
        mut self,
        schema: Option<&crate::schema::ValidatedResourceSchema>,
    ) -> PlanInputCurrent {
        match &mut self {
            Self::Absent(state) => state.0.materialize_partial_read_unknowns(),
            Self::Present(present) => present.state.materialize_partial_read_unknowns(),
            Self::CreateInFlight(_pending) => {}
            Self::CreateOutcomeUnknown(_unknown) => {}
            Self::MissingIdentifier(state) => state.state.materialize_partial_read_unknowns(),
        }
        let attributes = match &self {
            Self::Absent(state) => Some(state.state().attributes.clone()),
            Self::Present(present) => Some(present.state().attributes.clone()),
            Self::MissingIdentifier(state) => Some(state.state().attributes.clone()),
            Self::CreateInFlight(_) | Self::CreateOutcomeUnknown(_) => None,
        };
        let comparison_attributes = match (attributes, schema) {
            (Some(attributes), Some(schema)) => {
                CanonicalComparisonAttributes::canonicalize(attributes, schema.as_schema())
            }
            (Some(attributes), None) => CanonicalComparisonAttributes::from_unschematized(
                UnschematizedComparisonAttributes::new(attributes),
            ),
            (None, _) => CanonicalComparisonAttributes::default(),
        };
        PlanInputCurrent {
            current: self,
            comparison_attributes,
            attribute_modes: crate::binding_index::ManagedAttributeModes::from_schema(schema),
        }
    }
}

/// Construct an adversarial `Present` fixture whose raw `SnapshotState::identifier`
/// may differ from the identifier already validated by `Current`.
///
/// Production code must always use [`Current::from_state`]. This helper exists
/// only so cross-crate regression tests can prove that consumers treat the
/// typed identifier as authoritative instead of re-validating the raw field.
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub fn fixture_present_current(
    state: impl Into<SnapshotState>,
    identifier: AppliedIdentifier,
) -> Current {
    Current::Present(PresentResourceState {
        state: state.into(),
        identifier,
    })
}

/// Managed current state after plan-only canonicalization and unknown
/// reconstruction.
#[derive(Debug, Clone)]
pub struct PlanInputCurrent {
    current: Current,
    comparison_attributes: CanonicalComparisonAttributes,
    attribute_modes: crate::binding_index::ManagedAttributeModes,
}

impl PlanInputCurrent {
    pub(crate) fn absent(id: ResourceId) -> Self {
        Current::absent(id).into_plan_input(None)
    }

    pub fn current(&self) -> &Current {
        &self.current
    }

    pub(crate) fn attribute_modes(&self) -> &crate::binding_index::ManagedAttributeModes {
        &self.attribute_modes
    }

    pub(crate) fn comparison_attributes(&self) -> &CanonicalComparisonAttributes {
        &self.comparison_attributes
    }

    pub fn into_current(self) -> Current {
        self.current
    }
}

/// Desired resource split into comparison and provider-boundary views.
///
/// The comparison view uses the same canonical absence representation as
/// [`PlanInputCurrent`]. The authored resource remains untouched so create and
/// update effects send explicit empty objects to the provider.
#[derive(Debug)]
pub struct PlanInputDesired<'a> {
    authored: &'a ResolvedResource,
    comparison_attributes: CanonicalComparisonAttributes,
}

/// Attribute map whose schema-known values use the canonical absence form.
///
/// This is the only map shape accepted by desired/current comparison views
/// built after the plan-input boundary. Construction applies state-style
/// post-order canonicalization without mutating the provider-bound resource.
#[derive(Debug, Clone, Default)]
pub struct CanonicalComparisonAttributes {
    attributes: BTreeMap<String, SnapshotValue>,
}

/// Attribute values used only when no resource schema exists.
///
/// The wrapper makes schema-less passthrough construction explicit instead of
/// presenting it as an already-canonical comparison map.
pub(crate) struct UnschematizedComparisonAttributes(BTreeMap<String, SnapshotValue>);

impl UnschematizedComparisonAttributes {
    pub(crate) fn new<P: StateValueLeaf>(
        attributes: impl IntoIterator<Item = (String, Value<P>)>,
    ) -> Self {
        Self(
            attributes
                .into_iter()
                .map(|(key, value)| (key, state_value_snapshot(&value)))
                .collect(),
        )
    }
}

impl CanonicalComparisonAttributes {
    /// Secret-grafted apply views retain the authored hash material even when
    /// provider normalization changed a secret's structural representation.
    pub(crate) fn canonicalize_preserving_secret_shapes<P: StateValueLeaf>(
        attributes: impl IntoIterator<Item = (String, Value<P>)>,
        schema: &crate::schema::CompiledResourceSchema,
    ) -> Self {
        let mut attributes: BTreeMap<_, _> = attributes
            .into_iter()
            .map(|(key, value)| (key, state_value_snapshot(&value)))
            .collect();
        let secrets = attributes
            .iter()
            .filter(|(_, value)| crate::value::contains_secret(value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Vec<_>>();
        crate::value::canonicalize_snapshot_attribute_map_with_schema(&mut attributes, schema);
        attributes.extend(secrets);
        Self { attributes }
    }

    /// Build the state-style canonical comparison view for one resource.
    pub fn canonicalize<P: StateValueLeaf>(
        attributes: impl IntoIterator<Item = (String, Value<P>)>,
        schema: &crate::schema::CompiledResourceSchema,
    ) -> Self {
        let mut attributes: BTreeMap<_, _> = attributes
            .into_iter()
            .map(|(key, value)| (key, state_value_snapshot(&value)))
            .collect();
        crate::value::canonicalize_snapshot_attribute_map_with_schema(&mut attributes, schema);
        Self { attributes }
    }

    pub(crate) fn from_unschematized(attributes: UnschematizedComparisonAttributes) -> Self {
        Self {
            attributes: attributes.0,
        }
    }

    pub fn get(&self, key: &str) -> Option<&SnapshotValue> {
        self.attributes.get(key)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.attributes.contains_key(key)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.attributes.keys()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &SnapshotValue)> {
        self.attributes.iter()
    }

    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut SnapshotValue> {
        self.attributes.get_mut(key)
    }
}

impl<'a> IntoIterator for &'a CanonicalComparisonAttributes {
    type Item = (&'a String, &'a SnapshotValue);
    type IntoIter = std::collections::btree_map::Iter<'a, String, SnapshotValue>;

    fn into_iter(self) -> Self::IntoIter {
        self.attributes.iter()
    }
}

impl IntoIterator for CanonicalComparisonAttributes {
    type Item = (String, SnapshotValue);
    type IntoIter = std::collections::btree_map::IntoIter<String, SnapshotValue>;

    fn into_iter(self) -> Self::IntoIter {
        self.attributes.into_iter()
    }
}

impl<'a> PlanInputDesired<'a> {
    /// All planning callers use this sole ignore-mask constructor.
    pub(crate) fn masked_comparison(
        &self,
        current: &CanonicalComparisonAttributes,
        saved: Option<&CanonicalComparisonAttributes>,
        schema: Option<&crate::schema::CompiledResourceSchema>,
    ) -> MaskedComparisonAttributes {
        self.authored.ignore_changes().mask_comparison_attributes(
            &self.comparison_attributes,
            current,
            saved,
            schema,
        )
    }

    pub fn authored(&self) -> &'a ResolvedResource {
        self.authored
    }

    pub(crate) fn comparison_attributes(&self) -> &CanonicalComparisonAttributes {
        &self.comparison_attributes
    }

    pub(crate) fn with_resource_schema(
        authored: &'a ResolvedResource,
        schema: Option<&crate::schema::CompiledResourceSchema>,
    ) -> Self {
        let attributes = authored.resolved_attributes();
        let comparison_attributes = match schema {
            Some(schema) => CanonicalComparisonAttributes::canonicalize(attributes, schema),
            None => CanonicalComparisonAttributes::from_unschematized(
                UnschematizedComparisonAttributes::new(attributes),
            ),
        };
        Self {
            authored,
            comparison_attributes,
        }
    }
}

#[derive(Debug)]
pub struct PlanInputDesiredResources<'a> {
    authored: &'a [ResolvedResource],
    comparison: Vec<PlanInputDesired<'a>>,
}

impl<'a> PlanInputDesiredResources<'a> {
    pub fn authored(&self) -> &'a [ResolvedResource] {
        self.authored
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &PlanInputDesired<'a>> {
        self.comparison.iter()
    }
}

/// Build desired comparison inputs without mutating provider-bound values.
pub fn plan_input_desired_resources<'a>(
    resources: &'a [ResolvedResource],
    schemas: &crate::schema::SchemaRegistry,
) -> PlanInputDesiredResources<'a> {
    let comparison = resources
        .iter()
        .map(|authored| {
            let schema = schemas
                .get_for(authored.as_resource())
                .map(|schema| schema.schema().as_schema());
            PlanInputDesired::with_resource_schema(authored, schema)
        })
        .collect();
    PlanInputDesiredResources {
        authored: resources,
        comparison,
    }
}

pub fn into_plan_input_current_map<S, D>(
    mut current: HashMap<ResourceId, Current>,
    schemas: &crate::schema::SchemaRegistry,
    resources: &[Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>],
) -> HashMap<ResourceId, PlanInputCurrent> {
    crate::value::canonicalize_states_with_schemas(&mut current, schemas);
    crate::utils::lift_current_state_enum_leaves(&mut current, resources, schemas);
    current
        .into_iter()
        .map(|(id, current)| {
            let schema = schemas
                .get(
                    &id.provider,
                    &id.resource_type,
                    crate::schema::SchemaKind::Resource,
                )
                .map(|schema| schema.schema());
            (id, current.into_plan_input(schema))
        })
        .collect()
}

/// Borrowing counterpart used when a caller layers configured and orphan
/// state. Each current value is cloned once into the canonicalized plan-input
/// map; the source maps and resource graph are never deep-cloned first.
pub fn plan_input_current_map_from_refs<'a, S: 'a, D: 'a>(
    current: impl IntoIterator<Item = (&'a ResourceId, &'a Current)>,
    schemas: &crate::schema::SchemaRegistry,
    resources: impl IntoIterator<Item = &'a Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>>,
) -> HashMap<ResourceId, PlanInputCurrent> {
    let mut current = current
        .into_iter()
        .map(|(id, current)| (id.clone(), current.clone()))
        .collect::<HashMap<_, _>>();
    crate::value::canonicalize_states_with_schemas(&mut current, schemas);
    for resource in resources {
        if let Some(schema) = schemas.get_for(resource)
            && let Some(state) = current.get_mut(&resource.id)
            && let Some(attributes) = state.attributes_mut()
        {
            crate::utils::lift_state_enum_leaves(attributes, schema.as_schema());
        }
    }
    current
        .into_iter()
        .map(|(id, current)| {
            let schema = schemas
                .get(
                    &id.provider,
                    &id.resource_type,
                    crate::schema::SchemaKind::Resource,
                )
                .map(|schema| schema.schema());
            (id, current.into_plan_input(schema))
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn current_map_from_states<P: StateValueLeaf>(
    states: HashMap<ResourceId, State<P>>,
) -> HashMap<ResourceId, Current> {
    states
        .into_iter()
        .map(|(id, state)| (id, Current::from_snapshot(state.to_snapshot())))
        .collect()
}

#[cfg(test)]
pub(crate) fn into_plan_input_current_map_from_states<P: StateValueLeaf>(
    states: HashMap<ResourceId, State<P>>,
    registry: &crate::schema::SchemaRegistry,
    resources: &[Resource],
) -> HashMap<ResourceId, PlanInputCurrent> {
    into_plan_input_current_map(current_map_from_states(states), registry, resources)
}

/// Current state fetched from actual infrastructure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State<P: ValueKind = NoPlaceholder> {
    pub id: ResourceId,
    /// AWS internal identifier (e.g., vpc-xxx, subnet-xxx)
    pub identifier: Option<String>,
    pub attributes: BTreeMap<String, Value<P>>,
    /// Whether this state exists
    pub exists: bool,
    /// Binding names this resource depended on when it was last applied.
    /// Used by the executor to determine delete ordering during replace operations.
    ///
    /// Set semantics (BTreeSet) — see Resource::dependency_bindings (#2228).
    pub dependency_bindings: SavedPlanDestroyDependencies,
    /// Present when this state came from a partial-success create.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_read: Option<PartialReadMarker>,
}

impl<P: ValueKind> crate::resource::DifferEq for State<P> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            identifier: left_identifier,
            attributes: left_attributes,
            exists: left_exists,
            dependency_bindings: left_dependency_bindings,
            partial_read: left_partial_read,
        } = self;
        let Self {
            id: right_id,
            identifier: right_identifier,
            attributes: right_attributes,
            exists: right_exists,
            dependency_bindings: right_dependency_bindings,
            partial_read: right_partial_read,
        } = other;
        left_id == right_id
            && left_identifier == right_identifier
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && left_exists == right_exists
            && left_dependency_bindings == right_dependency_bindings
            && left_partial_read == right_partial_read
    }
}

impl<P: ValueKind> State<P> {
    pub fn not_found(id: ResourceId) -> Self {
        Self {
            id,
            identifier: None,
            attributes: BTreeMap::new(),
            exists: false,
            dependency_bindings: SavedPlanDestroyDependencies::default(),
            partial_read: None,
        }
    }

    pub fn existing(
        id: ResourceId,
        attributes: impl IntoIterator<Item = (String, Value<P>)>,
    ) -> Self {
        Self {
            id,
            identifier: None,
            attributes: attributes.into_iter().collect(),
            exists: true,
            dependency_bindings: SavedPlanDestroyDependencies::default(),
            partial_read: None,
        }
    }

    pub fn with_identifier(mut self, identifier: impl Into<String>) -> Self {
        self.identifier = Some(identifier.into());
        self
    }

    pub fn with_dependency_bindings(
        mut self,
        deps: impl Into<SavedPlanDestroyDependencies>,
    ) -> Self {
        self.dependency_bindings = deps.into();
        self
    }

    /// Reconstruct plan-time unknowns from the partial-read marker.
    pub(crate) fn materialize_partial_read_unknowns(&mut self) {
        let Some(marker) = &self.partial_read else {
            return;
        };
        for attr in marker.missing_attributes() {
            self.attributes.entry(attr.clone()).or_insert_with(|| {
                Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                    marker.pending().clone(),
                )))
            });
        }
    }
}

#[cfg(test)]
mod tests;

pub mod composition;
pub mod data_source;
pub mod expansion_trace;
pub mod graph_node;
pub mod leaf_node;
pub mod persistent_id;

pub(crate) use composition::CompositionRuntimeRef;
pub use composition::{
    AuthoredCompositionCall, AuthoredCompositionCallPath, AuthoredLiveComposition,
    AuthoredLiveCompositionArgument, AuthoredLiveCompositionAttribute,
    AuthoredLiveCompositionSignature, CompositionCall, CompositionCallPath,
    CompositionSourceIdentityError, CompositionSourceIdentityResolver, ExpandedCompositionCall,
    ExpandedCompositionCallPath, ExpandedLiveComposition, ExpandedLiveCompositionArgument,
    ExpandedLiveCompositionAttribute, ExpandedLiveCompositionSignature, LiveComposition,
    LiveCompositionArgument, LiveCompositionAttribute, LiveCompositionSignature,
    ModuleConstraintId, PendingModuleConstraint, SavedComposition, SavedCompositionArgument,
    SavedCompositionAttribute, SavedCompositionOriginId, SavedCompositionSignature,
    SavedModuleCallId,
};
pub use data_source::{
    AuthoredDataSource, DataSource, ExpandedDataSource, ProviderDataSource, ResolvedDataSource,
    SavedDataSource, SavedResolvedDataSource,
};
pub use expansion_trace::{CallSite, ExpansionTrace};
pub use graph_node::GraphNode;
pub use leaf_node::{CompositionNotALeaf, LeafNode, expand_to_leaves};
pub use persistent_id::{EphemeralId, NodeId, PersistentId};

mod snapshot;
pub use snapshot::{
    PlanValueKind, SnapshotLeaf, SnapshotSelectionError, SnapshotValue, StateValueLeaf,
    UnavailableSecretError,
};

pub(crate) use snapshot::state_value_snapshot;

pub type SnapshotState = State<SnapshotLeaf>;

pub(crate) use snapshot::convert_directives;

#[cfg(test)]
pub(crate) mod known_value_gate_tests {
    use super::*;
    pub(crate) fn coalesces() -> [Value; 2] {
        [
            ConcreteValue::List(vec![Value::Concrete(ConcreteValue::Int(1))]),
            ConcreteValue::Map(indexmap::IndexMap::from([(
                "key".into(),
                Value::Concrete(ConcreteValue::Int(1)),
            )])),
        ]
        .map(|left| {
            Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(Value::Concrete(left)),
                default: Box::new(Value::Concrete(ConcreteValue::List(vec![]))),
            })
        })
    }
    #[test]
    fn known_projection_rejects_coalesce_with_known_collection_children() {
        for value in coalesces() {
            assert!(matches!(
                require_known_value(
                    value
                        .knowledge(&knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                        .unwrap()
                ),
                Err(crate::value::SerializationError::UnresolvedCoalesce { .. })
            ));
        }
    }
    #[test]
    fn resource_gate_rejects_coalesce_with_known_collection_children() {
        for value in coalesces() {
            let resource: Resource = Resource::with_provider("test", "widget", "example", None)
                .with_attribute("value", value);
            assert!(matches!(
                assert_resource_known_for_apply(
                    &resource,
                    &knowledge::KnowledgeContext::apply(
                        &crate::binding_index::ResolvedBindings::default()
                    )
                ),
                Err(crate::value::SerializationError::UnresolvedCoalesce { .. })
            ));
        }
    }
    #[test]
    fn protected_gate_rejects_coalesce_with_known_collection_children() {
        for value in coalesces() {
            let value: Value = Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(value),
            ));
            let proof = value
                .knowledge(&knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .unwrap();
            let knowledge::Classification::Pending(pending) = proof else {
                panic!("pending secret")
            };
            let result = pending.visit(
                |_, _, _| panic!("opaque secret"),
                |secret| secret.require_known_for_serialization(),
            );
            assert!(matches!(
                result,
                Err(crate::value::SerializationError::InsideSecret { .. })
            ));
        }
    }
    #[test]
    fn protocol_gate_rejects_coalesce_with_known_collection_children() {
        for value in coalesces() {
            assert!(matches!(
                crate::protocol_convert::require_known_for_protocol(
                    value
                        .knowledge(&knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                        .unwrap()
                ),
                Err(
                    crate::protocol_convert::ProtocolConvertError::NonWireValue {
                        variant: "Coalesce"
                    }
                )
            ));
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) mod storage;
#[cfg(feature = "test-utils")]
pub(crate) use storage::{copy_storage, same_plain_representation};

impl From<SecretInPublicPosition> for LeftoverPlaceholder {
    fn from(error: SecretInPublicPosition) -> Self {
        Self {
            placeholder: SecretDiagnosticError::InsideSecret,
            location: None,
            context: LeftoverPlaceholderContext::Value,
            public_error: Some(error),
        }
    }
}

impl<P: ValueShape, B: BindingAddress> AccessExpr<P, B> {
    pub(crate) fn admission_base(&self) -> &Value<P, B> {
        &self.base
    }
}

impl<P: ValueKind, B: BindingAddress> TryFrom<Value<P, B>> for FunctionArgument<P, B> {
    type Error = SecretInPublicPosition;
    fn try_from(value: Value<P, B>) -> Result<Self, Self::Error> {
        PublicValue::admit(value).map(Self::from_value)
    }
}

/// Value dependencies cannot be attached without their graph provenance:
///
/// ```compile_fail,E0599
/// use carina_core::resource::ResolvedResource;
///
/// fn without_provenance(resource: ResolvedResource) {
///     let _ = ResolvedResource::from_resolved_parts(
///         resource.into_inner(),
///         Default::default(),
///         Default::default(),
///     );
/// }
/// ```
#[cfg(doctest)]
const RESOLVED_RESOURCE_DEPENDENCY_PROVENANCE_API: () = ();
