//! `LiveComposition` — a synthetic IR node created by the module
//! resolver to expose module `attributes` values.
//!
//! Part of the resource typestate split (#3169). Virtual resources
//! are not sent to providers; they exist only in the IR. The
//! `signature.attributes` map may contain unresolved
//! `ResourceRef` / `BindingRef` values whose resolution is **deferred
//! to the post-apply path**. The typestate split encodes that
//! invariant: a `LiveComposition` is never accepted by the pre-apply
//! resolver.
//!
//! Unlike [`Resource`](super::Resource), this struct
//! does not carry `directives` (no `prevent_destroy` applies to a
//! synthetic node) or `prefixes` (no auto-generated names on a
//! non-provider resource). `module_source` display metadata is flattened to
//! `module_name` + `instance`; parser-minted identity lives in `call_path`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::parser::ValidateExpr;
use crate::paths::{CanonicalPath, DisplayPath, ResolvedPath};
use crate::static_type::ConsumerStaticType;

use super::{
    AbsoluteBindingAddress, AccessPath, BindingAddress, DeferredValue, LeftoverPlaceholder,
    LeftoverPlaceholderContext, LeftoverPlaceholderPolicy, ModuleInstanceScope, NoPlaceholder,
    ParserPlaceholder, PlanValueKind, RelativeBindingName, ResolvedResourceId, ResourceIdentity,
    RootScope, SameContent, SnapshotLeaf, StructuralOperand, Value, ValueKind,
};

/// How a composition attribute is produced from the rest of the
/// IR.
///
/// Pre-#3294 every composition attribute was a single `Value`, and the
/// resolver had to inspect the variant at runtime to decide whether it
/// was a single-hop alias (`Value::Deferred(DeferredValue::ResourceRef
/// { path })`) or a multi-source expression
/// (`Value::Deferred(DeferredValue::Interpolation { ... })`,
/// `FunctionCall`, etc.). Splitting that decision into a tagged enum
/// removes the runtime classification and matches the way the
/// post-apply resolver actually consumes them.
///
/// - **`Forwarded(path)`**: this attribute is the same value as the
///   attribute reachable through `path` on another node. The resolver
///   evaluates the path one hop at post-apply time; display can fold
///   the alias under its target; dependency analysis adds one edge.
/// - **`Derived(value)`**: this attribute is a multi-source expression
///   (interpolation, function call, arithmetic, literal). The
///   resolver evaluates the `Value` against post-apply state, which
///   may itself contain nested refs.
///
/// `AccessPath` is used in `Forwarded` rather than `NodeId` because at
/// expansion time the `NodeId` of the target may not yet be bound —
/// the path carries a binding name + attribute path that the resolver
/// already knows how to look up. A future PR can lift this to
/// `Forwarded(NodeId, AttrPath)` once a name → `NodeId` index is
/// available at expansion time.
#[derive(Debug, Clone)]
enum LiveCompositionAttributeValue<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    /// Single-hop alias to another node's attribute, by path.
    Forwarded(AccessPath<B>),
    /// Multi-source expression: a literal, interpolation, function
    /// call, or any other `Value` shape that is not a bare
    /// single-hop reference.
    Derived(super::PublicValue<P, B>),
    Handle(ResolvedResourceId),
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for LiveCompositionAttributeValue<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Forwarded(left_path), Self::Forwarded(right_path)) => left_path == right_path,
            (Self::Derived(left_value), Self::Derived(right_value)) => {
                left_value.same_content(right_value)
            }
            (Self::Handle(left_id), Self::Handle(right_id)) => left_id == right_id,
            (Self::Forwarded(_left_path), _right) => false,
            (Self::Derived(_left_value), _right) => false,
            (Self::Handle(_left_id), _right) => false,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq
    for LiveCompositionAttributeValue<P, B>
{
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Forwarded(left_0), Self::Forwarded(right_0)) => left_0 == right_0,
            (Self::Derived(left_0), Self::Derived(right_0)) => {
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            (Self::Handle(left_0), Self::Handle(right_0)) => left_0 == right_0,
            (Self::Forwarded(_left_0), Self::Derived(_right_0)) => false,
            (Self::Forwarded(_left_0), Self::Handle(_right_0)) => false,
            (Self::Derived(_left_0), Self::Forwarded(_right_0)) => false,
            (Self::Derived(_left_0), Self::Handle(_right_0)) => false,
            (Self::Handle(_left_0), Self::Forwarded(_right_0)) => false,
            (Self::Handle(_left_0), Self::Derived(_right_0)) => false,
        }
    }
}

/// One module output together with its declared boundary type.
///
/// Keeping the optional annotation in the same entry as the classified value
/// makes it impossible for expansion or later value rewrites to create an
/// output without deciding what happens to its declaration. The annotation is
/// validation-only and is discarded explicitly by the exhaustive live-to-saved
/// conversion. Compositions are never persisted in state files; saved-plan
/// execution has already passed validation and therefore does not need this
/// metadata.
#[derive(Debug, Clone)]
pub struct LiveCompositionAttribute<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    value: LiveCompositionAttributeValue<P, B>,
    declared_type: Option<ConsumerStaticType>,
    /// The module argument directly forwarded by this output before call-site
    /// substitution. Validation checks that declaration in the module's own
    /// scope; retaining the provenance prevents an expanded caller value from
    /// being checked again and blamed on the output declaration.
    source_argument: Option<String>,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for LiveCompositionAttribute<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            value: left_value,
            declared_type: left_declared_type,
            source_argument: left_source_argument,
        } = self;
        let Self {
            value: right_value,
            declared_type: right_declared_type,
            source_argument: right_source_argument,
        } = other;
        left_value.same_content(right_value)
            && left_declared_type == right_declared_type
            && left_source_argument == right_source_argument
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for LiveCompositionAttribute<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            value: left_value,
            declared_type: left_declared_type,
            source_argument: left_source_argument,
        } = self;
        let Self {
            value: right_value,
            declared_type: right_declared_type,
            source_argument: right_source_argument,
        } = other;
        crate::resource::DifferEq::differ_eq(left_value, right_value)
            && left_declared_type == right_declared_type
            && left_source_argument == right_source_argument
    }
}

pub type AuthoredLiveCompositionAttribute =
    LiveCompositionAttribute<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedLiveCompositionAttribute =
    LiveCompositionAttribute<NoPlaceholder, AbsoluteBindingAddress>;

impl<P: ValueKind, B: BindingAddress> LiveCompositionAttribute<P, B> {
    /// Whether this output contains a saved-plan secret placeholder.
    ///
    /// Keep the destructuring exhaustive so adding another field or value
    /// representation requires the saved-plan placeholder inventory to make an
    /// explicit decision about it.
    pub fn contains_redacted_secret_placeholder(&self) -> bool {
        let Self {
            value,
            declared_type: _declared_type,
            source_argument: _source_argument,
        } = self;
        match value {
            LiveCompositionAttributeValue::Forwarded(_)
            | LiveCompositionAttributeValue::Handle(_) => false,
            LiveCompositionAttributeValue::Derived(value) => {
                crate::value::contains_redacted_secret(value)
            }
        }
    }
}

impl<P: ValueKind + PartialEq, B: BindingAddress> LiveCompositionAttribute<P, B> {
    /// Classify a `Value` into the appropriate
    /// [`LiveCompositionAttribute`] variant.
    ///
    /// `Value::Deferred(DeferredValue::ResourceRef { path })` is a
    /// single-hop alias and is classified as forwarded. Every other
    /// `Value` shape is classified as derived.
    pub fn from_value(
        value: super::PublicValue<P, B>,
        declared_type: Option<ConsumerStaticType>,
    ) -> Self {
        Self::from_value_with_static_type(value, declared_type)
    }

    pub fn from_value_with_static_type(
        value: super::PublicValue<P, B>,
        declared_type: Option<ConsumerStaticType>,
    ) -> Self {
        let value = match value.into_value() {
            Value::Deferred(DeferredValue::ResourceRef { path }) => {
                LiveCompositionAttributeValue::Forwarded(path)
            }
            other => LiveCompositionAttributeValue::Derived(
                super::PublicValue::admit(other)
                    .expect("classifying an admitted output preserves public shape"),
            ),
        };
        Self {
            value,
            declared_type,
            source_argument: None,
        }
    }

    pub(crate) fn try_map_value<
        P2: ValueKind + PartialEq,
        B2: BindingAddress,
        E: From<super::SecretInPublicPosition>,
    >(
        &self,
        mut map: impl FnMut(&Value<P, B>) -> Result<Value<P2, B2>, E>,
    ) -> Result<LiveCompositionAttribute<P2, B2>, E> {
        Ok(match &self.value {
            LiveCompositionAttributeValue::Forwarded(path) => {
                LiveCompositionAttribute::from_value_with_static_type(
                    super::PublicValue::admit(map(&Value::Deferred(DeferredValue::ResourceRef {
                        path: path.clone(),
                    }))?)
                    .map_err(E::from)?,
                    self.declared_type.clone(),
                )
                .with_source_argument(self.source_argument.clone())
            }
            LiveCompositionAttributeValue::Derived(value) => {
                LiveCompositionAttribute::from_value_with_static_type(
                    super::PublicValue::admit(map(value)?).map_err(E::from)?,
                    self.declared_type.clone(),
                )
                .with_source_argument(self.source_argument.clone())
            }
            LiveCompositionAttributeValue::Handle(id) => LiveCompositionAttribute {
                value: LiveCompositionAttributeValue::Handle(id.clone()),
                declared_type: self.declared_type.clone(),
                source_argument: self.source_argument.clone(),
            },
        })
    }

    /// The module-boundary annotation carried from `attributes {}`.
    pub fn declared_type(&self) -> Option<&ConsumerStaticType> {
        self.declared_type.as_ref()
    }

    /// The forwarded path when this output is a single-hop alias.
    pub fn forwarded_path(&self) -> Option<&AccessPath<B>> {
        match &self.value {
            LiveCompositionAttributeValue::Forwarded(path) => Some(path),
            LiveCompositionAttributeValue::Derived(_)
            | LiveCompositionAttributeValue::Handle(_) => None,
        }
    }

    pub fn source_argument(&self) -> Option<&str> {
        self.source_argument.as_deref()
    }

    pub(crate) fn with_source_argument(mut self, source_argument: Option<String>) -> Self {
        self.source_argument = source_argument;
        self
    }

    /// Reclassify a rewritten value while preserving its declaration.
    pub fn with_value<Q: ValueKind>(
        &self,
        value: super::PublicValue<Q, B>,
    ) -> LiveCompositionAttribute<Q, B> {
        LiveCompositionAttribute::from_value_with_static_type(value, self.declared_type.clone())
            .with_source_argument(self.source_argument.clone())
    }

    pub fn handle(&self) -> Option<&ResolvedResourceId> {
        match &self.value {
            LiveCompositionAttributeValue::Handle(handle) => Some(handle),
            LiveCompositionAttributeValue::Forwarded(_)
            | LiveCompositionAttributeValue::Derived(_) => None,
        }
    }

    pub fn value(&self) -> Option<Value<P, B>> {
        match &self.value {
            LiveCompositionAttributeValue::Forwarded(path) => {
                Some(Value::Deferred(DeferredValue::ResourceRef {
                    path: path.clone(),
                }))
            }
            LiveCompositionAttributeValue::Derived(value) => Some(value.as_value().clone()),
            LiveCompositionAttributeValue::Handle(_) => None,
        }
    }
}

impl LiveCompositionAttribute {
    pub(crate) fn from_handle_with_static_type(
        handle: ResolvedResourceId,
        declared_type: Option<ConsumerStaticType>,
        source_argument: Option<String>,
    ) -> Self {
        Self {
            value: LiveCompositionAttributeValue::Handle(handle),
            declared_type,
            source_argument,
        }
    }
}

impl<P: ValueKind> LiveCompositionAttribute<P, RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> LiveCompositionAttribute<P, AbsoluteBindingAddress> {
        let Self {
            value,
            declared_type,
            source_argument,
        } = self;
        let value = match value {
            LiveCompositionAttributeValue::Forwarded(path) => {
                LiveCompositionAttributeValue::Forwarded(path.resolve_bindings(resolve))
            }
            LiveCompositionAttributeValue::Derived(value) => {
                LiveCompositionAttributeValue::Derived(value.resolve_bindings(resolve))
            }
            LiveCompositionAttributeValue::Handle(id) => LiveCompositionAttributeValue::Handle(id),
        };
        LiveCompositionAttribute {
            value,
            declared_type,
            source_argument,
        }
    }
}

impl<P: ValueKind> LiveCompositionAttribute<P, AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            value,
            declared_type: _declared_type,
            source_argument: _source_argument,
        } = self;
        match value {
            LiveCompositionAttributeValue::Forwarded(path) => path.map_absolute_bindings(map),
            LiveCompositionAttributeValue::Derived(value) => value.map_absolute_bindings(map),
            LiveCompositionAttributeValue::Handle(_) => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "P: PlanValueKind", deserialize = "P: PlanValueKind"))]
enum SavedCompositionAttributeValue<P: PlanValueKind = SnapshotLeaf> {
    Forwarded(AccessPath),
    Derived(super::PublicValue<P>),
}

/// Saved-plan form of one module output.
///
/// Declaration and parser provenance are deliberately absent: a saved plan
/// carries only the forwarded/derived execution value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "P: PlanValueKind", deserialize = "P: PlanValueKind"))]
#[serde(transparent)]
pub struct SavedCompositionAttribute<P: PlanValueKind = SnapshotLeaf> {
    value: SavedCompositionAttributeValue<P>,
}

impl<P: PlanValueKind> SavedCompositionAttribute<P> {
    pub fn from_value(value: super::PublicValue<P>) -> Self {
        let value = match value.into_value() {
            Value::Deferred(DeferredValue::ResourceRef { path }) => {
                SavedCompositionAttributeValue::Forwarded(path)
            }
            other => SavedCompositionAttributeValue::Derived(
                super::PublicValue::admit(other)
                    .expect("classifying an admitted output preserves public shape"),
            ),
        };
        Self { value }
    }

    pub fn contains_redacted_secret_placeholder(&self) -> bool {
        let Self { value } = self;
        match value {
            SavedCompositionAttributeValue::Forwarded(path) => {
                let _path = path;
                false
            }
            SavedCompositionAttributeValue::Derived(value) => {
                crate::value::contains_redacted_secret(value)
            }
        }
    }

    pub fn forwarded_path(&self) -> Option<&AccessPath> {
        match &self.value {
            SavedCompositionAttributeValue::Forwarded(path) => Some(path),
            SavedCompositionAttributeValue::Derived(value) => {
                let _value = value;
                None
            }
        }
    }

    pub fn with_value<Q: PlanValueKind>(
        &self,
        value: super::PublicValue<Q>,
    ) -> SavedCompositionAttribute<Q> {
        SavedCompositionAttribute::from_value(value)
    }

    pub fn to_value(&self) -> Value<P> {
        match &self.value {
            SavedCompositionAttributeValue::Forwarded(path) => {
                Value::Deferred(DeferredValue::ResourceRef { path: path.clone() })
            }
            SavedCompositionAttributeValue::Derived(value) => value.as_value().clone(),
        }
    }
}

/// One resolved module-call argument together with its live boundary metadata.
///
/// The declaration and resolver origin are validation-only and deliberately
/// travel together through every value rewrite. Keeping the fields private
/// means callers cannot insert a raw [`Value`] into [`LiveCompositionSignature::arguments`];
/// every live construction site must supply both pieces of metadata. Saved
/// plans keep the historical value-only shape and deserialize into the
/// explicitly metadata-free state.
#[derive(Debug, Clone)]
pub struct LiveCompositionArgument<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    operand: StructuralOperand<P, B>,
    metadata: LiveCompositionArgumentMetadata,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for LiveCompositionArgument<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            operand: left_operand,
            metadata: left_metadata,
        } = self;
        let Self {
            operand: right_operand,
            metadata: right_metadata,
        } = other;
        left_operand.same_content(right_operand) && left_metadata == right_metadata
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for LiveCompositionArgument<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            operand: left_operand,
            metadata: left_metadata,
        } = self;
        let Self {
            operand: right_operand,
            metadata: right_metadata,
        } = other;
        crate::resource::DifferEq::differ_eq(left_operand, right_operand)
            && left_metadata == right_metadata
    }
}

#[derive(Debug, Clone, PartialEq)]
struct LiveCompositionArgumentMetadata {
    declared_type: ConsumerStaticType,
    origin: crate::parser::ArgumentOrigin,
}

pub type AuthoredLiveCompositionArgument =
    LiveCompositionArgument<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedLiveCompositionArgument =
    LiveCompositionArgument<NoPlaceholder, AbsoluteBindingAddress>;

impl<P: ValueKind, B: BindingAddress> LiveCompositionArgument<P, B> {
    /// Whether this argument contains a saved-plan secret placeholder.
    ///
    /// The exhaustive destructuring makes new fields part of the saved-plan
    /// placeholder inventory by construction.
    pub fn contains_redacted_secret_placeholder(&self) -> bool {
        let Self { operand, metadata } = self;
        let LiveCompositionArgumentMetadata {
            declared_type,
            origin,
        } = metadata;
        let _validation_metadata = (declared_type, origin);
        crate::value::contains_redacted_secret(operand.traversal_value())
    }
}

impl<P: ValueKind + PartialEq, B: BindingAddress> LiveCompositionArgument<P, B> {
    pub fn from_value(
        value: super::PublicValue<P, B>,
        declared_type: ConsumerStaticType,
        origin: crate::parser::ArgumentOrigin,
    ) -> Self {
        Self::from_value_with_static_type(value, declared_type, origin)
    }

    pub fn from_value_with_static_type(
        value: super::PublicValue<P, B>,
        declared_type: ConsumerStaticType,
        origin: crate::parser::ArgumentOrigin,
    ) -> Self {
        Self {
            operand: StructuralOperand::from_value(value),
            metadata: LiveCompositionArgumentMetadata {
                declared_type,
                origin,
            },
        }
    }

    pub(crate) fn from_handle_with_static_type(
        value: super::PublicValue<P, B>,
        declared_type: ConsumerStaticType,
        handle: crate::eval_value::UnexpandedStructuralHandle<B>,
        origin: crate::parser::ArgumentOrigin,
    ) -> Self {
        Self {
            operand: StructuralOperand::from_handle_with_access_base(handle, value.into_value()),
            metadata: LiveCompositionArgumentMetadata {
                declared_type,
                origin,
            },
        }
    }

    pub fn value(&self) -> &Value<P, B> {
        self.operand.traversal_value()
    }

    pub(crate) fn handle(&self) -> Option<&crate::eval_value::UnexpandedStructuralHandle<B>> {
        self.operand.handle()
    }

    pub(crate) fn forwarded_parameter(&self) -> Option<&str> {
        self.operand.parameter().or_else(|| {
            self.handle().and_then(|handle| {
                if matches!(
                    handle.kind(),
                    crate::eval_value::UnexpandedStructuralHandleKind::ModuleParameter
                ) {
                    Some(handle.canonical_binding_name())
                } else {
                    None
                }
            })
        })
    }

    pub(crate) fn try_visit_values<E>(
        &self,
        visit: &mut impl FnMut(&Value<P, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.operand.try_visit_values(visit)
    }

    pub fn declared_type(&self) -> &ConsumerStaticType {
        &self.metadata.declared_type
    }

    pub fn metadata(&self) -> (&ConsumerStaticType, crate::parser::ArgumentOrigin) {
        (&self.metadata.declared_type, self.metadata.origin)
    }

    pub(crate) fn validation_metadata(
        &self,
    ) -> (&ConsumerStaticType, crate::parser::ArgumentOrigin) {
        self.metadata()
    }

    pub(crate) fn operand_ref(&self) -> crate::resource::StructuralOperandRef<'_, P, B> {
        self.operand.value_ref()
    }

    /// Rewrite a prefixed/substituted value without dropping its declaration.
    pub fn with_value<Q: ValueKind>(
        &self,
        value: super::PublicValue<Q, B>,
    ) -> LiveCompositionArgument<Q, B> {
        let operand = match self.operand.handle() {
            Some(handle) => {
                StructuralOperand::from_handle_with_access_base(handle.clone(), value.into_value())
            }
            None => StructuralOperand::from_value(value),
        };
        LiveCompositionArgument {
            operand,
            metadata: self.metadata.clone(),
        }
    }
}

impl<P: ValueKind> LiveCompositionArgument<P, RelativeBindingName> {
    fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> LiveCompositionArgument<P, AbsoluteBindingAddress> {
        let Self { operand, metadata } = self;
        LiveCompositionArgument {
            operand: operand.map_bindings(resolve),
            metadata,
        }
    }
}

impl<P: ValueKind> LiveCompositionArgument<P, AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            operand,
            metadata:
                LiveCompositionArgumentMetadata {
                    declared_type: _declared_type,
                    origin: _origin,
                },
        } = self;
        operand.map_absolute_bindings(map);
    }
}

/// Saved-plan form of a module-call argument.
///
/// This is intentionally value-only. It has no declaration, origin, or
/// structural-handle accessor that a validation caller could accidentally use.
///
/// ```compile_fail
/// use carina_core::resource::SavedCompositionArgument;
/// fn declaration(argument: &SavedCompositionArgument) {
///     let _ = argument.declared_type();
/// }
/// ```
///
/// ```compile_fail
/// use carina_core::resource::SavedCompositionArgument;
/// fn origin(argument: &SavedCompositionArgument) {
///     let _ = argument.metadata();
/// }
/// ```
///
/// A saved argument cannot be inserted into a live signature:
///
/// ```compile_fail
/// use carina_core::resource::{LiveCompositionSignature, SavedCompositionArgument};
/// fn insert(signature: &mut LiveCompositionSignature, argument: SavedCompositionArgument) {
///     signature.arguments.insert("value".to_string(), argument);
/// }
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "P: PlanValueKind", deserialize = "P: PlanValueKind"))]
#[serde(transparent)]
pub struct SavedCompositionArgument<P: PlanValueKind = SnapshotLeaf> {
    value: super::PublicValue<P>,
}

impl<P: PlanValueKind> SavedCompositionArgument<P> {
    pub fn from_value(value: super::PublicValue<P>) -> Self {
        Self { value }
    }

    pub fn value(&self) -> &Value<P> {
        &self.value
    }

    pub fn contains_redacted_secret_placeholder(&self) -> bool {
        let Self { value } = self;
        crate::value::contains_redacted_secret(value)
    }

    pub fn with_value<Q: PlanValueKind>(
        &self,
        value: super::PublicValue<Q>,
    ) -> SavedCompositionArgument<Q> {
        SavedCompositionArgument { value }
    }
}

/// Stable identity of one authored module constraint within its module.
///
/// The module instance is deliberately not part of this identifier: the same
/// declaration may be instantiated many times. Execution code pairs this ID
/// with [`LiveComposition::instance`] when it needs an instance-wide identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModuleConstraintId(String);

impl ModuleConstraintId {
    pub fn argument_validation(argument: &str, ordinal: usize) -> Self {
        Self(format!("argument:{argument}:{ordinal}"))
    }

    pub fn require(ordinal: usize) -> Self {
        Self(format!("require:{ordinal}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The argument owned by an argument-local validation constraint.
    ///
    /// `validation` blocks are nested in an argument declaration and may
    /// evaluate only against that argument. Keeping that scope encoded in the
    /// stable constraint ID lets saved plans preserve the language rule
    /// without adding a second, independently maintained discriminator.
    pub fn validation_argument(&self) -> Option<&str> {
        self.0
            .strip_prefix("argument:")
            .and_then(|rest| rest.rsplit_once(':').map(|(argument, _)| argument))
    }
}

/// A module constraint whose referenced arguments were not fully known at
/// expansion time.
#[derive(Debug, Clone, Serialize)]
pub struct PendingModuleConstraint<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    id: ModuleConstraintId,
    pub expression: ValidateExpr<P, B>,
    message: ModuleConstraintMessage,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for PendingModuleConstraint<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            expression: left_expression,
            message: left_message,
        } = self;
        let Self {
            id: right_id,
            expression: right_expression,
            message: right_message,
        } = other;
        left_id == right_id
            && left_expression.same_content(right_expression)
            && left_message == right_message
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for PendingModuleConstraint<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            expression: left_expression,
            message: left_message,
        } = self;
        let Self {
            id: right_id,
            expression: right_expression,
            message: right_message,
        } = other;
        left_id == right_id
            && crate::resource::DifferEq::differ_eq(left_expression, right_expression)
            && left_message == right_message
    }
}

/// Require messages retain authored literal proof; validation messages are
/// already evaluated public text. The constraint ID selects this distinction
/// on decode, so an unchecked require string cannot use a fallback serde arm.
#[derive(Debug, Clone, PartialEq)]
enum ModuleConstraintMessage {
    Require(crate::parser::ValidateStringLiteral),
    Validation(String),
}

impl ModuleConstraintMessage {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Require(literal) => literal.as_str(),
            Self::Validation(message) => message,
        }
    }
}

impl Serialize for ModuleConstraintMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Require(literal) => literal.serialize(serializer),
            Self::Validation(message) => message.serialize(serializer),
        }
    }
}

impl<'de, P, B> Deserialize<'de> for PendingModuleConstraint<P, B>
where
    P: ValueKind + Deserialize<'de>,
    B: BindingAddress + Deserialize<'de>,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire<P: ValueKind, B: BindingAddress> {
            id: ModuleConstraintId,
            expression: ValidateExpr<P, B>,
            message: serde_json::Value,
        }
        let Wire {
            id,
            expression,
            message,
        } = Wire::deserialize(deserializer)?;
        let message = if id.validation_argument().is_some() {
            String::deserialize(message)
                .map(ModuleConstraintMessage::Validation)
                .map_err(serde::de::Error::custom)?
        } else {
            crate::parser::ValidateStringLiteral::deserialize(message)
                .map(ModuleConstraintMessage::Require)
                .map_err(serde::de::Error::custom)?
        };
        Ok(Self {
            id,
            expression,
            message,
        })
    }
}

impl<P: ValueKind, B: BindingAddress> PendingModuleConstraint<P, B> {
    pub fn require(
        ordinal: usize,
        expression: ValidateExpr<P, B>,
        message: crate::parser::ValidateStringLiteral,
    ) -> Self {
        Self {
            id: ModuleConstraintId::require(ordinal),
            expression,
            message: ModuleConstraintMessage::Require(message),
        }
    }

    pub fn argument_validation(
        argument: &str,
        ordinal: usize,
        expression: ValidateExpr<P, B>,
        message: String,
    ) -> Self {
        Self {
            id: ModuleConstraintId::argument_validation(argument, ordinal),
            expression,
            message: ModuleConstraintMessage::Validation(message),
        }
    }

    pub(crate) fn with_expression<Q: ValueKind, C: BindingAddress>(
        &self,
        expression: ValidateExpr<Q, C>,
    ) -> PendingModuleConstraint<Q, C> {
        PendingModuleConstraint {
            id: self.id.clone(),
            expression,
            message: self.message.clone(),
        }
    }

    pub fn id(&self) -> &ModuleConstraintId {
        &self.id
    }

    pub fn expression(&self) -> &ValidateExpr<P, B> {
        &self.expression
    }

    pub fn message(&self) -> &str {
        self.message.as_str()
    }

    pub fn contains_redacted_secret_placeholder(&self) -> bool {
        let Self {
            id: _id,
            expression,
            message: _message,
        } = self;
        expression
            .bound_arguments()
            .any(|(_, _, value)| crate::value::contains_redacted_secret(value))
    }
}

/// The function-shaped I/O surface of a live composition.
///
/// Carries both halves of the module-call boundary on the expanded
/// node itself:
///
/// - **`arguments`**: resolved call-site values, populated from
///   `ModuleCall.arguments` at expansion time. Today these are read
///   for substitution and then dropped with the `ModuleCall`;
///   keeping them on the composition makes "what was passed in"
///   inspectable post-expansion.
/// - **`attributes`**: resolved module-output values (the
///   `attribute_params` resolved against `arguments`). May still
///   carry unresolved `ResourceRef` / `BindingRef` values whose
///   resolution is deferred until post-apply.
///
/// `LiveCompositionSignature` is intentionally *only* on `LiveComposition`: the DSL
/// gives `Resource` and `DataSource` a single user-written
/// `attributes` namespace with no `arguments` concept, so embedding a
/// `LiveCompositionSignature` on those structs would be a pretextual abstraction
/// with one populated half. See the rescoped design note
/// (`notes/specs/2026-05-25-composition-graph-node-design.md`, PR
/// #3301) for the rationale.
#[derive(Debug, Clone)]
pub struct LiveCompositionSignature<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    /// Resolved call-site arguments. Empty when the composition was
    /// produced by a module that does not declare any `argument`
    /// parameters, or when the call site passed no arguments.
    pub arguments: IndexMap<String, LiveCompositionArgument<P, B>>,
    /// Module-output values classified by how they are produced
    /// (#3294): forwarded values are single-hop aliases and derived values are
    /// multi-source expressions. Each entry also carries its optional declared
    /// [`crate::parser::TypeExpr`] for validation.
    pub attributes: IndexMap<String, LiveCompositionAttribute<P, B>>,
    /// Constraints deferred until all referenced argument values are known.
    pub pending_constraints: Vec<PendingModuleConstraint<P, B>>,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for LiveCompositionSignature<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            arguments: left_arguments,
            attributes: left_attributes,
            pending_constraints: left_pending_constraints,
        } = self;
        let Self {
            arguments: right_arguments,
            attributes: right_attributes,
            pending_constraints: right_pending_constraints,
        } = other;
        left_arguments.same_content(right_arguments)
            && left_attributes.same_content(right_attributes)
            && left_pending_constraints.same_content(right_pending_constraints)
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for LiveCompositionSignature<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            arguments: left_arguments,
            attributes: left_attributes,
            pending_constraints: left_pending_constraints,
        } = self;
        let Self {
            arguments: right_arguments,
            attributes: right_attributes,
            pending_constraints: right_pending_constraints,
        } = other;
        crate::resource::DifferEq::differ_eq(left_arguments, right_arguments)
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && crate::resource::DifferEq::differ_eq(
                left_pending_constraints,
                right_pending_constraints,
            )
    }
}

pub type AuthoredLiveCompositionSignature =
    LiveCompositionSignature<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedLiveCompositionSignature =
    LiveCompositionSignature<NoPlaceholder, AbsoluteBindingAddress>;

/// Value-only function boundary persisted in a saved plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "P: PlanValueKind", deserialize = "P: PlanValueKind"))]
pub struct SavedCompositionSignature<P: PlanValueKind = SnapshotLeaf> {
    pub arguments: IndexMap<String, SavedCompositionArgument<P>>,
    pub attributes: IndexMap<String, SavedCompositionAttribute<P>>,
    pub pending_constraints: Vec<PendingModuleConstraint<P>>,
}

/// Structural identity for one module call that produced a composition.
///
/// `instance` is retained for resource addressing, while `binding` and
/// `module_name` are the authored names used by diagnostics.
/// The optional source is the path from the corresponding `use` statement.
/// This metadata is validation-only and is never persisted in saved plans.
/// Equality and hashing use only the parser-minted ID; every other field is
/// display or resolution context and must not become a system identity.
#[derive(Debug, Clone)]
pub struct CompositionCall<B: BindingAddress = AbsoluteBindingAddress> {
    pub id: crate::parser::ModuleCallId,
    pub module_name: String,
    pub binding: Option<B>,
    pub instance: String,
    pub module_source: Option<String>,
    pub module_directory: Option<ResolvedPath>,
    /// Validation-only origin when an unbound loop produced this call.
    #[doc(hidden)]
    pub loop_origin: Option<Box<super::LoopElementOrigin>>,
}

pub type AuthoredCompositionCall = CompositionCall<RelativeBindingName>;
pub type ExpandedCompositionCall = CompositionCall<AbsoluteBindingAddress>;

impl<B: BindingAddress> PartialEq for CompositionCall<B> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<B: BindingAddress> Eq for CompositionCall<B> {}

impl<B: BindingAddress> std::hash::Hash for CompositionCall<B> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.id, state);
    }
}

impl<B: BindingAddress> CompositionCall<B> {
    pub(crate) fn loop_origin(&self) -> Option<&super::LoopElementOrigin> {
        self.loop_origin.as_deref()
    }

    /// User-facing call label. Anonymous calls deliberately hide their
    /// content-derived synthetic instance identifier.
    pub fn display_label(&self) -> String {
        match self.id.expansion() {
            crate::parser::CallExpansion::Direct => self
                .binding
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("{} (anonymous call)", self.module_name)),
            crate::parser::CallExpansion::Expanded(_expansion_key) => {
                format!("{} (anonymous call)", self.module_name)
            }
        }
    }

    /// Project an authored parser call onto this display authority. Fields
    /// unrelated to labels are intentionally empty and never escape this call.
    pub(crate) fn display_label_for_module_call(
        call: &crate::parser::ModuleCall<ParserPlaceholder, B>,
    ) -> String {
        CompositionCall::<B> {
            id: call.id().clone(),
            module_name: call.module_name.clone(),
            binding: call.binding_name.clone(),
            instance: String::new(),
            module_source: None,
            module_directory: None,
            loop_origin: None,
        }
        .display_label()
    }
}

impl CompositionCall<RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> CompositionCall<AbsoluteBindingAddress> {
        let Self {
            id,
            module_name,
            binding,
            instance,
            module_source,
            module_directory,
            loop_origin,
        } = self;
        CompositionCall {
            id,
            module_name,
            binding: binding.map(resolve),
            instance,
            module_source,
            module_directory,
            loop_origin,
        }
    }
}

impl CompositionCall<AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            id: _id,
            module_name: _module_name,
            binding,
            instance,
            module_source: _module_source,
            module_directory: _module_directory,
            loop_origin: _loop_origin,
        } = self;
        if let Some(binding) = binding {
            *binding = map(binding);
        }
        *instance =
            map(&RootScope::new().resolve(RelativeBindingName::new(instance.as_str()))).to_string();
    }
}

/// Complete non-empty module-call ancestry of one live composition.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CompositionCallPath<B: BindingAddress = AbsoluteBindingAddress> {
    // Prefix paths share the immutable call records. Cloning the ancestry
    // must not clone every ancestor's growing instance/address strings.
    root: Arc<CompositionCall<B>>,
    descendants: Vec<Arc<CompositionCall<B>>>,
}

pub type AuthoredCompositionCallPath = CompositionCallPath<RelativeBindingName>;
pub type ExpandedCompositionCallPath = CompositionCallPath<AbsoluteBindingAddress>;

impl<B: BindingAddress> CompositionCallPath<B> {
    pub fn direct(call: CompositionCall<B>) -> Self {
        Self {
            root: Arc::new(call),
            descendants: Vec::new(),
        }
    }

    pub fn root(&self) -> &CompositionCall<B> {
        &self.root
    }

    pub fn immediate(&self) -> &CompositionCall<B> {
        self.descendants.last().unwrap_or(&self.root).as_ref()
    }

    pub fn calls(&self) -> impl Iterator<Item = &CompositionCall<B>> {
        std::iter::once(self.root.as_ref()).chain(self.descendants.iter().map(Arc::as_ref))
    }

    /// Whether this call ancestry governs the node owned by `other`.
    pub fn is_prefix_of(&self, other: &Self) -> bool {
        let mut other_calls = other.calls();
        self.calls().all(|call| {
            other_calls
                .next()
                .is_some_and(|other_call| call.id == other_call.id)
        })
    }

    pub(crate) fn calls_mut(&mut self) -> impl Iterator<Item = &mut CompositionCall<B>> {
        std::iter::once(Arc::make_mut(&mut self.root))
            .chain(self.descendants.iter_mut().map(Arc::make_mut))
    }

    pub(crate) fn prepend(self, root: CompositionCall<B>) -> Self {
        let Self {
            root: previous_root,
            descendants: previous_descendants,
        } = self;
        let mut descendants = Vec::with_capacity(previous_descendants.len() + 1);
        descendants.push(previous_root);
        descendants.extend(previous_descendants);
        Self {
            root: Arc::new(root),
            descendants,
        }
    }

    pub(crate) fn append(mut self, call: CompositionCall<B>) -> Self {
        self.descendants.push(Arc::new(call));
        self
    }
}

impl CompositionCallPath<RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> CompositionCallPath<AbsoluteBindingAddress> {
        let Self { root, descendants } = self;
        CompositionCallPath {
            root: Arc::new(Arc::unwrap_or_clone(root).resolve_bindings(resolve)),
            descendants: descendants
                .into_iter()
                .map(|call| Arc::new(Arc::unwrap_or_clone(call).resolve_bindings(resolve)))
                .collect(),
        }
    }
}

impl CompositionCallPath<AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self { root, descendants } = self;
        Arc::make_mut(root).map_absolute_bindings(map);
        for call in descendants {
            Arc::make_mut(call).map_absolute_bindings(map);
        }
    }
}

#[cfg(test)]
impl Default for CompositionCallPath {
    fn default() -> Self {
        Self::test_in_source(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
    }
}

#[cfg(test)]
impl CompositionCallPath {
    fn test_in_source(source_file: impl Into<PathBuf>) -> Self {
        Self::direct(CompositionCall {
            id: crate::parser::ModuleCallId::test_dummy_in(source_file),
            module_name: "test_module".to_string(),
            binding: Some(RootScope::new().resolve(RelativeBindingName::new("test_call"))),
            instance: "test_call".to_string(),
            module_source: None,
            module_directory: None,
            loop_origin: None,
        })
    }
}

const MAX_SAVED_SOURCE_PATH_BYTES: usize = 4096;
const MAX_SAVED_SOURCE_PATH_COMPONENTS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "PathBuf", into = "PathBuf")]
pub(crate) struct SourceRootRelativePath(PathBuf);

/// A saved composition source path violated its portable relative-path
/// invariant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SavedCompositionSourcePathError {
    #[error("saved composition source path must not be empty")]
    Empty,
    #[error(
        "saved composition source path must be relative and contain only normal or parent-directory (`..`) components"
    )]
    NotRelative,
    #[error("saved composition source path must not contain a NUL byte")]
    ContainsNul,
    #[error(
        "saved composition source path exceeds the maximum length of {maximum} bytes (found {length} bytes)"
    )]
    TooLong { length: usize, maximum: usize },
    #[error(
        "saved composition source path has {count} components; the maximum is {maximum} components"
    )]
    TooManyComponents { count: usize, maximum: usize },
    #[error("saved composition source path must not contain a current-directory (`.`) component")]
    CurrentDirectory,
}

impl TryFrom<PathBuf> for SourceRootRelativePath {
    type Error = SavedCompositionSourcePathError;

    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        if path.as_os_str().is_empty() {
            return Err(SavedCompositionSourcePathError::Empty);
        }
        let encoded = path.as_os_str().as_encoded_bytes();
        if encoded.contains(&0) {
            return Err(SavedCompositionSourcePathError::ContainsNul);
        }
        if encoded.len() > MAX_SAVED_SOURCE_PATH_BYTES {
            return Err(SavedCompositionSourcePathError::TooLong {
                length: encoded.len(),
                maximum: MAX_SAVED_SOURCE_PATH_BYTES,
            });
        }
        if encoded
            .split(|byte| byte.is_ascii() && std::path::is_separator(char::from(*byte)))
            .any(|component| component == b".")
        {
            return Err(SavedCompositionSourcePathError::CurrentDirectory);
        }

        let mut component_count = 0;
        for component in path.components() {
            component_count += 1;
            if component_count > MAX_SAVED_SOURCE_PATH_COMPONENTS {
                return Err(SavedCompositionSourcePathError::TooManyComponents {
                    count: component_count,
                    maximum: MAX_SAVED_SOURCE_PATH_COMPONENTS,
                });
            }
            if !matches!(component, Component::Normal(_) | Component::ParentDir) {
                return Err(SavedCompositionSourcePathError::NotRelative);
            }
        }

        Ok(Self(path))
    }
}

impl From<SourceRootRelativePath> for PathBuf {
    fn from(path: SourceRootRelativePath) -> Self {
        path.0
    }
}

impl SourceRootRelativePath {
    fn stays_under_root(&self) -> bool {
        self.0
            .components()
            .try_fold(0usize, |depth, component| match component {
                Component::Normal(_) => Some(depth + 1),
                Component::ParentDir => depth.checked_sub(1),
                _ => None,
            })
            .is_some()
    }

    #[cfg(test)]
    fn as_path(&self) -> &Path {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "location", content = "path", rename_all = "snake_case")]
enum SavedSourceFileId {
    SourceRootRelative(SourceRootRelativePath),
}

/// A composition call source could not be converted into a portable saved
/// identity.
#[derive(Debug)]
pub enum CompositionSourceIdentityError {
    Absolutize {
        path: PathBuf,
        source: std::io::Error,
    },
    Canonicalize {
        path: PathBuf,
        source: std::io::Error,
    },
    DifferentRoot {
        path: DisplayPath,
        source_root: DisplayPath,
    },
    InvalidRelativePath {
        path: DisplayPath,
        source: SavedCompositionSourcePathError,
    },
}

impl CompositionSourceIdentityError {
    fn absolutize(path: &Path) -> Result<DisplayPath, Self> {
        DisplayPath::new(path).map_err(|source| Self::Absolutize {
            path: path.to_path_buf(),
            source,
        })
    }
}

impl std::fmt::Display for CompositionSourceIdentityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absolutize { path, source: _ } => write!(
                formatter,
                "failed to make composition source path `{}` absolute",
                path.to_string_lossy().escape_debug(),
            ),
            Self::Canonicalize { path, source: _ } => {
                let path = path.to_string_lossy();
                write!(
                    formatter,
                    "failed to canonicalize composition source path `{}`",
                    path.escape_debug(),
                )
            }
            Self::DifferentRoot { path, source_root } => {
                let path = path.to_string();
                let source_root = source_root.to_string();
                write!(
                    formatter,
                    "composition source path `{}` cannot be expressed relative to source root `{}`",
                    path.escape_debug(),
                    source_root.escape_debug(),
                )
            }
            Self::InvalidRelativePath { path, source: _ } => {
                let path = path.to_string();
                write!(
                    formatter,
                    "composition source path `{}` cannot be saved as a source-root-relative path",
                    path.escape_debug(),
                )
            }
        }
    }
}

impl std::error::Error for CompositionSourceIdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Absolutize { source, .. } | Self::Canonicalize { source, .. } => Some(source),
            Self::DifferentRoot { .. } => None,
            Self::InvalidRelativePath { source, .. } => Some(source),
        }
    }
}

/// Operation-scoped converter from live parser paths to portable saved call
/// identities. The source root is canonicalized once and each distinct live
/// source file is canonicalized at most once.
#[derive(Debug)]
pub struct CompositionSourceIdentityResolver {
    canonical_source_root: CanonicalPath,
    io_source_root: ResolvedPath,
    display_source_root: DisplayPath,
    canonical_source_files: HashMap<PathBuf, CanonicalPath>,
    display_source_files: HashMap<SavedSourceFileId, DisplayPath>,
}

impl CompositionSourceIdentityResolver {
    pub fn new(source_root: &ResolvedPath) -> Result<Self, CompositionSourceIdentityError> {
        let display_source_root = source_root.display().clone();
        source_root
            .metadata()
            .map_err(|source| CompositionSourceIdentityError::Canonicalize {
                path: PathBuf::from(display_source_root.to_string()),
                source,
            })?;
        let io_source_root = source_root.clone();
        Ok(Self {
            canonical_source_root: io_source_root.identity(),
            io_source_root,
            display_source_root,
            canonical_source_files: HashMap::new(),
            display_source_files: HashMap::new(),
        })
    }

    fn saved_source_file(
        &mut self,
        path: &Path,
    ) -> Result<SavedSourceFileId, CompositionSourceIdentityError> {
        let display_path = CompositionSourceIdentityError::absolutize(path)?;
        let source = match self.canonical_source_files.get(path) {
            Some(source) => source.clone(),
            None => {
                // The loader preserves the path as supplied by the process.
                // Relative source paths therefore resolve against the process
                // CWD, not against the already-resolved source root.
                let source = self
                    .io_source_root
                    .join_display(&display_path)
                    .and_then(|file| {
                        file.metadata()?;
                        Ok(file.identity())
                    })
                    .map_err(|source| CompositionSourceIdentityError::Canonicalize {
                        path: path.to_path_buf(),
                        source,
                    })?;
                self.canonical_source_files
                    .insert(path.to_path_buf(), source.clone());
                source
            }
        };
        let relative = source
            .composition_source_relative_to(&self.canonical_source_root)
            .map_err(
                |source| CompositionSourceIdentityError::InvalidRelativePath {
                    path: display_path.clone(),
                    source,
                },
            )?
            .ok_or_else(|| CompositionSourceIdentityError::DifferentRoot {
                path: display_path.clone(),
                source_root: self.display_source_root.clone(),
            })?;
        let identity = SavedSourceFileId::SourceRootRelative(relative);
        // Multiple authored aliases can identify one file. Pick a stable
        // spelling so registration order cannot change its diagnostic.
        self.display_source_files
            .entry(identity.clone())
            .and_modify(|known| {
                if display_path < *known {
                    *known = display_path.clone();
                }
            })
            .or_insert(display_path);
        Ok(identity)
    }

    pub fn saved_origin_id(
        &mut self,
        path: &CompositionCallPath,
    ) -> Result<SavedCompositionOriginId, CompositionSourceIdentityError> {
        SavedCompositionOriginId::from_live(path, self)
    }

    /// Authored location of a saved call's file in the current configuration.
    /// A missing file has no known display spelling; diagnostics can instead
    /// use a neutral label, never the saved canonical identity.
    pub fn display_source_file(&self, call: &SavedModuleCallId) -> Option<&DisplayPath> {
        self.display_source_files.get(&call.source_file)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct SavedSourceSpan {
    start_byte: usize,
    end_byte: usize,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
}

impl From<crate::parser::SourceSpan> for SavedSourceSpan {
    fn from(span: crate::parser::SourceSpan) -> Self {
        Self {
            start_byte: span.start_byte(),
            end_byte: span.end_byte(),
            start_line: span.start_line(),
            start_column: span.start_column(),
            end_line: span.end_line(),
            end_column: span.end_column(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "key", rename_all = "snake_case")]
enum SavedCallExpansion {
    Direct,
    Expanded(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SavedModuleCallId {
    source_file: SavedSourceFileId,
    call_span: SavedSourceSpan,
    expansion: SavedCallExpansion,
}

impl SavedModuleCallId {
    fn from_live(
        id: &crate::parser::ModuleCallId,
        resolver: &mut CompositionSourceIdentityResolver,
    ) -> Result<Self, CompositionSourceIdentityError> {
        let expansion = match id.expansion() {
            crate::parser::CallExpansion::Direct => SavedCallExpansion::Direct,
            crate::parser::CallExpansion::Expanded(key) => {
                SavedCallExpansion::Expanded(key.as_str().to_string())
            }
        };
        Ok(Self {
            source_file: resolver.saved_source_file(id.source_file())?,
            call_span: id.call_span().into(),
            expansion,
        })
    }

    /// Diagnostic fallback when no authored spelling is known. Both internal
    /// and external identities may contain private symlink targets.
    pub fn unmapped_source_location(&self) -> &'static str {
        let SavedSourceFileId::SourceRootRelative(path) = &self.source_file;
        if path.stays_under_root() {
            "<source within source root>"
        } else {
            "<source outside source root>"
        }
    }

    pub fn start_line(&self) -> usize {
        self.call_span.start_line
    }

    pub fn start_column(&self) -> usize {
        self.call_span.start_column
    }
}

/// Persisted complete call-ID path used to join a saved composition to a
/// freshly expanded live composition.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SavedCompositionOriginId {
    root: SavedModuleCallId,
    descendants: Vec<SavedModuleCallId>,
}

impl SavedCompositionOriginId {
    fn from_live(
        path: &CompositionCallPath,
        resolver: &mut CompositionSourceIdentityResolver,
    ) -> Result<Self, CompositionSourceIdentityError> {
        let CompositionCallPath { root, descendants } = path;
        let root = SavedModuleCallId::from_live(&root.id, resolver)?;
        let descendants = descendants
            .iter()
            .map(|call| SavedModuleCallId::from_live(&call.id, resolver))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { root, descendants })
    }

    pub fn root(&self) -> &SavedModuleCallId {
        &self.root
    }

    pub fn immediate(&self) -> &SavedModuleCallId {
        self.descendants.last().unwrap_or(&self.root)
    }

    pub fn calls(&self) -> impl Iterator<Item = &SavedModuleCallId> {
        std::iter::once(&self.root).chain(self.descendants.iter())
    }
}

/// A live composition resource created by module-call expansion.
///
/// # Dropped fields (compile-time invariants)
///
/// These guards pin the design-doc invariants for #3169. If any of
/// these fields is re-added, the corresponding doctest compiles and
/// CI fails — re-read the design doc before doing so.
///
/// `prefixes` is dropped (no auto-generated names on a synthetic node):
///
/// ```compile_fail,E0609
/// use carina_core::resource::LiveComposition;
/// fn _f(v: &LiveComposition) {
///     let _ = &v.prefixes;
/// }
/// ```
///
/// `directives` is dropped (no `prevent_destroy` applies to a synthetic node):
///
/// ```compile_fail
/// use carina_core::resource::LiveComposition;
/// fn _f(v: &LiveComposition) -> &carina_core::resource::Directives {
///     &v.directives
/// }
/// ```
///
/// `module_source` is dropped — display metadata is flattened into
/// `module_name` + `instance`, while identity lives in `call_path`:
///
/// ```compile_fail
/// use carina_core::resource::LiveComposition;
/// fn _f(v: &LiveComposition) -> &Option<carina_core::resource::ModuleSource> {
///     &v.module_source
/// }
/// ```
///
/// The bare `attributes` field is dropped — the I/O surface lives on
/// `signature` (PR #3292). Direct access through `&v.attributes` must
/// no longer compile; consumers should use `&v.signature.attributes`
/// or, where polymorphism is needed, the
/// [`ResourceLike::attributes`](super::ResourceLike::attributes)
/// accessor.
///
/// ```compile_fail
/// use carina_core::resource::LiveComposition;
/// use indexmap::IndexMap;
/// fn _f(v: &LiveComposition) -> &IndexMap<String, carina_core::resource::Value> {
///     &v.attributes
/// }
/// ```
///
/// Live arguments expose required validation metadata, not an `Option`:
///
/// ```compile_fail
/// use carina_core::parser::TypeExpr;
/// use carina_core::resource::LiveCompositionArgument;
/// fn optional(argument: &LiveCompositionArgument) -> Option<&TypeExpr> {
///     argument.declared_type()
/// }
/// ```
///
/// A live composition cannot be deserialized from plan JSON:
///
/// ```compile_fail
/// use carina_core::resource::LiveComposition;
/// let _: LiveComposition = serde_json::from_str("{}").unwrap();
/// ```
///
/// A live composition cannot be reconstructed without its call path:
///
/// ```compile_fail
/// use carina_core::resource::LiveComposition;
/// fn omit_call_path(composition: LiveComposition) -> LiveComposition {
///     LiveComposition {
///         id: composition.id,
///         signature: composition.signature,
///         binding: composition.binding,
///         dependency_bindings: composition.dependency_bindings,
///         module_name: composition.module_name,
///         instance: composition.instance,
///         quoted_string_attrs: composition.quoted_string_attrs,
///         declaration: composition.declaration,
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct LiveComposition<P: ValueKind = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress>
{
    pub id: ResolvedResourceId,
    pub signature: LiveCompositionSignature<P, B>,
    /// Binding name from `let` bindings in DSL.
    pub binding: Option<B>,
    /// Binding names this composition depends on.
    pub dependency_bindings: BTreeSet<B>,
    /// Module name from the originating module-call expansion
    /// (e.g. "web_tier"). Always set for compositions — see #2516.
    pub module_name: String,
    /// Module instance binding name (e.g. "web").
    pub instance: String,
    pub call_path: CompositionCallPath<B>,
    /// Parser-level: attributes whose value was written as a quoted
    /// string literal. Parse-time only; `#[serde(skip)]` keeps it out
    /// of state — mirrors [`Resource::quoted_string_attrs`](super::Resource).
    pub quoted_string_attrs: HashSet<String>,
    /// Parser-owned location of the module call that created this composition.
    pub declaration: crate::parser::DeclarationProvenance,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for LiveComposition<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            signature: left_signature,
            binding: left_binding,
            dependency_bindings: left_dependency_bindings,
            module_name: left_module_name,
            instance: left_instance,
            call_path: left_call_path,
            quoted_string_attrs: left_quoted_string_attrs,
            // Declaration locations were excluded by PartialEq.
            declaration: _left_declaration,
        } = self;
        let Self {
            id: right_id,
            signature: right_signature,
            binding: right_binding,
            dependency_bindings: right_dependency_bindings,
            module_name: right_module_name,
            instance: right_instance,
            call_path: right_call_path,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: _right_declaration,
        } = other;
        left_id == right_id
            && left_signature.same_content(right_signature)
            && left_binding == right_binding
            && left_dependency_bindings == right_dependency_bindings
            && left_module_name == right_module_name
            && left_instance == right_instance
            && left_call_path == right_call_path
            && left_quoted_string_attrs == right_quoted_string_attrs
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for LiveComposition<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            id: left_id,
            signature: left_signature,
            binding: left_binding,
            dependency_bindings: left_dependency_bindings,
            module_name: left_module_name,
            instance: left_instance,
            call_path: left_call_path,
            quoted_string_attrs: left_quoted_string_attrs,
            declaration: _left_declaration,
        } = self;
        let Self {
            id: right_id,
            signature: right_signature,
            binding: right_binding,
            dependency_bindings: right_dependency_bindings,
            module_name: right_module_name,
            instance: right_instance,
            call_path: right_call_path,
            quoted_string_attrs: right_quoted_string_attrs,
            declaration: _right_declaration,
        } = other;
        left_id == right_id
            && crate::resource::DifferEq::differ_eq(left_signature, right_signature)
            && left_binding == right_binding
            && left_dependency_bindings == right_dependency_bindings
            && left_module_name == right_module_name
            && left_instance == right_instance
            && left_call_path == right_call_path
            && left_quoted_string_attrs == right_quoted_string_attrs
    }
}

pub type AuthoredLiveComposition = LiveComposition<ParserPlaceholder, RelativeBindingName>;
pub type ExpandedLiveComposition = LiveComposition<NoPlaceholder, AbsoluteBindingAddress>;

impl<P: ValueKind, B: BindingAddress> LiveComposition<P, B> {
    /// The composition's id wrapped as an [`EphemeralId`](super::EphemeralId).
    ///
    /// A composition is plan-scoped and never persists in state, so its
    /// id is `EphemeralId`-typed. By construction this id cannot enter
    /// state-load APIs that take `&PersistentId` — that mismatch is a
    /// compile error.
    pub fn ephemeral_id(&self) -> super::EphemeralId {
        super::EphemeralId::new(self.id.clone())
    }

    pub fn call_path(&self) -> &CompositionCallPath<B> {
        &self.call_path
    }
}

impl<B: BindingAddress> LiveComposition<ParserPlaceholder, B> {
    pub(crate) fn collect_leftover_placeholders(
        &self,
        policy: LeftoverPlaceholderPolicy,
        errors: &mut Vec<LeftoverPlaceholder>,
    ) {
        let Self {
            id,
            signature,
            binding,
            dependency_bindings,
            module_name,
            instance,
            call_path,
            quoted_string_attrs,
            declaration,
        } = self;
        let _non_value_fields = (
            binding,
            dependency_bindings,
            module_name,
            call_path,
            quoted_string_attrs,
            declaration,
        );
        let LiveCompositionSignature {
            arguments,
            attributes,
            pending_constraints,
        } = signature;

        for (argument_name, argument) in arguments {
            let LiveCompositionArgument { operand, metadata } = argument;
            let LiveCompositionArgumentMetadata {
                declared_type,
                origin,
            } = metadata;
            let _validation_metadata = (declared_type, origin);
            operand.visit_values(&mut |value| {
                value.collect_leftover_placeholders(
                    LeftoverPlaceholderContext::ModuleCallArgument {
                        module_call: instance.clone(),
                        argument: argument_name.clone(),
                    },
                    policy,
                    errors,
                );
            });
        }

        for (attribute_name, attribute) in attributes {
            let LiveCompositionAttribute {
                value,
                declared_type,
                source_argument,
            } = attribute;
            let _validation_metadata = (declared_type, source_argument);
            match value {
                LiveCompositionAttributeValue::Forwarded(_)
                | LiveCompositionAttributeValue::Handle(_) => {}
                LiveCompositionAttributeValue::Derived(value) => {
                    value.collect_leftover_placeholders(
                        LeftoverPlaceholderContext::ResourceAttribute {
                            resource: id.to_string(),
                            attribute: attribute_name.clone(),
                        },
                        policy,
                        errors,
                    );
                }
            }
        }

        for constraint in pending_constraints {
            let PendingModuleConstraint {
                id: constraint_id,
                expression,
                message,
            } = constraint;
            let _message = message;
            expression.collect_leftover_placeholders(
                &LeftoverPlaceholderContext::Require {
                    label: format!("{} {}", instance, constraint_id.as_str()),
                },
                policy,
                errors,
            );
        }
    }

    pub(crate) fn into_expanded(
        self,
    ) -> Result<LiveComposition<NoPlaceholder, B>, LeftoverPlaceholder> {
        let Self {
            id,
            signature,
            binding,
            dependency_bindings,
            module_name,
            instance,
            call_path,
            quoted_string_attrs,
            declaration,
        } = self;
        let LiveCompositionSignature {
            arguments,
            attributes,
            pending_constraints,
        } = signature;
        let arguments = arguments
            .into_iter()
            .map(|(name, argument)| {
                let LiveCompositionArgument { operand, metadata } = argument;
                let operand = operand.try_map_stage(&mut Value::into_expanded)?;
                Ok((name, LiveCompositionArgument { operand, metadata }))
            })
            .collect::<Result<_, LeftoverPlaceholder>>()?;
        let attributes = attributes
            .into_iter()
            .map(|(name, attribute)| {
                let LiveCompositionAttribute {
                    value,
                    declared_type,
                    source_argument,
                } = attribute;
                let value = match value {
                    LiveCompositionAttributeValue::Forwarded(path) => {
                        LiveCompositionAttributeValue::Forwarded(path)
                    }
                    LiveCompositionAttributeValue::Derived(value) => {
                        LiveCompositionAttributeValue::Derived(value.into_expanded()?)
                    }
                    LiveCompositionAttributeValue::Handle(id) => {
                        LiveCompositionAttributeValue::Handle(id)
                    }
                };
                Ok((
                    name,
                    LiveCompositionAttribute {
                        value,
                        declared_type,
                        source_argument,
                    },
                ))
            })
            .collect::<Result<_, LeftoverPlaceholder>>()?;
        let pending_constraints = pending_constraints
            .into_iter()
            .map(|constraint| {
                Ok(PendingModuleConstraint {
                    id: constraint.id,
                    expression: constraint.expression.into_expanded()?,
                    message: constraint.message,
                })
            })
            .collect::<Result<_, LeftoverPlaceholder>>()?;
        Ok(LiveComposition {
            id,
            signature: LiveCompositionSignature {
                arguments,
                attributes,
                pending_constraints,
            },
            binding,
            dependency_bindings,
            module_name,
            instance,
            call_path,
            quoted_string_attrs,
            declaration,
        })
    }
}

impl<P: ValueKind> LiveComposition<P, RelativeBindingName> {
    pub fn resolve_module(
        self,
        scope: &ModuleInstanceScope,
    ) -> LiveComposition<P, AbsoluteBindingAddress> {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> LiveComposition<P, AbsoluteBindingAddress> {
        let Self {
            id,
            signature,
            binding,
            dependency_bindings,
            module_name,
            instance,
            call_path,
            quoted_string_attrs,
            declaration,
        } = self;
        let LiveCompositionSignature {
            arguments,
            attributes,
            pending_constraints,
        } = signature;
        LiveComposition {
            id,
            signature: LiveCompositionSignature {
                arguments: arguments
                    .into_iter()
                    .map(|(name, argument)| (name, argument.resolve_bindings(resolve)))
                    .collect(),
                attributes: attributes
                    .into_iter()
                    .map(|(name, attribute)| (name, attribute.resolve_bindings(resolve)))
                    .collect(),
                pending_constraints: pending_constraints
                    .into_iter()
                    .map(|constraint| PendingModuleConstraint {
                        id: constraint.id,
                        expression: constraint.expression.resolve_bindings(resolve),
                        message: constraint.message,
                    })
                    .collect(),
            },
            binding: binding.map(&mut *resolve),
            dependency_bindings: dependency_bindings.into_iter().map(&mut *resolve).collect(),
            module_name,
            instance,
            call_path: call_path.resolve_bindings(resolve),
            quoted_string_attrs,
            declaration,
        }
    }
}

impl<P: ValueKind> LiveComposition<P, AbsoluteBindingAddress> {
    /// Graph address for both bound and anonymous module calls.
    pub(crate) fn binding_address(&self) -> AbsoluteBindingAddress {
        self.binding
            .clone()
            .unwrap_or_else(|| self.id.binding_address())
    }

    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            id,
            signature,
            binding,
            dependency_bindings,
            module_name: _module_name,
            instance,
            call_path,
            quoted_string_attrs: _quoted_string_attrs,
            declaration: _declaration,
        } = self;
        *id = id
            .instantiate_with_identity(ResourceIdentity::new(map(&id.binding_address()).as_str()));
        *instance =
            map(&RootScope::new().resolve(RelativeBindingName::new(instance.as_str()))).to_string();
        let LiveCompositionSignature {
            arguments,
            attributes,
            pending_constraints,
        } = signature;
        for argument in arguments.values_mut() {
            argument.map_absolute_bindings(map);
        }
        for attribute in attributes.values_mut() {
            attribute.map_absolute_bindings(map);
        }
        for constraint in pending_constraints {
            constraint.expression.map_absolute_bindings(map);
        }
        if let Some(binding) = binding {
            *binding = map(binding);
        }
        *dependency_bindings = std::mem::take(dependency_bindings)
            .into_iter()
            .map(|binding| map(&binding))
            .collect();
        call_path.map_absolute_bindings(map);
    }
}

impl<P: PlanValueKind> LiveComposition<P, AbsoluteBindingAddress> {
    pub fn into_saved_with_resolver(
        self,
        resolver: &mut CompositionSourceIdentityResolver,
    ) -> Result<SavedComposition<P>, CompositionSourceIdentityError> {
        let Self {
            id,
            signature,
            binding,
            dependency_bindings,
            module_name,
            instance,
            call_path,
            quoted_string_attrs,
            declaration,
        } = self;
        let origin_id = resolver.saved_origin_id(&call_path)?;
        let LiveCompositionSignature {
            arguments,
            attributes,
            pending_constraints,
        } = signature;
        let arguments = arguments
            .into_iter()
            .map(|(name, argument)| {
                let LiveCompositionArgument { operand, metadata } = argument;
                let LiveCompositionArgumentMetadata {
                    declared_type,
                    origin,
                } = metadata;
                let discarded_live_metadata = (declared_type, origin);
                drop(discarded_live_metadata);
                (
                    name,
                    SavedCompositionArgument::from_value(
                        super::PublicValue::admit(operand.traversal_value().clone())
                            .expect("saving a public composition argument"),
                    ),
                )
            })
            .collect();
        let mut saved_attributes = IndexMap::with_capacity(attributes.len());
        for (name, attribute) in attributes {
            let LiveCompositionAttribute {
                value,
                declared_type,
                source_argument,
            } = attribute;
            drop((declared_type, source_argument));
            let value = match value {
                LiveCompositionAttributeValue::Forwarded(path) => {
                    SavedCompositionAttributeValue::Forwarded(path)
                }
                LiveCompositionAttributeValue::Derived(value) => {
                    SavedCompositionAttributeValue::Derived(value)
                }
                LiveCompositionAttributeValue::Handle(_) => continue,
            };
            saved_attributes.insert(name, SavedCompositionAttribute { value });
        }
        let attributes = saved_attributes;
        drop((quoted_string_attrs, declaration));
        Ok(SavedComposition {
            id,
            signature: SavedCompositionSignature {
                arguments,
                attributes,
                pending_constraints,
            },
            binding,
            dependency_bindings,
            module_name,
            instance,
            origin_id,
        })
    }
}

/// Value-only composition persisted in a saved plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "P: PlanValueKind", deserialize = "P: PlanValueKind"))]
pub struct SavedComposition<P: PlanValueKind = SnapshotLeaf> {
    pub id: ResolvedResourceId,
    #[serde(flatten)]
    pub signature: SavedCompositionSignature<P>,
    #[serde(deserialize_with = "deserialize_present_option")]
    pub binding: Option<AbsoluteBindingAddress>,
    pub dependency_bindings: BTreeSet<AbsoluteBindingAddress>,
    pub module_name: String,
    pub instance: String,
    pub origin_id: SavedCompositionOriginId,
}

fn deserialize_present_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

impl<P: PlanValueKind> SavedComposition<P> {
    pub fn ephemeral_id(&self) -> super::EphemeralId {
        super::EphemeralId::new(self.id.clone())
    }

    pub fn contains_redacted_secret_placeholder(&self) -> bool {
        let Self {
            id: _id,
            signature,
            binding: _binding,
            dependency_bindings: _dependency_bindings,
            module_name: _module_name,
            instance: _instance,
            origin_id: _origin_id,
        } = self;
        let SavedCompositionSignature {
            arguments,
            attributes,
            pending_constraints,
        } = signature;
        arguments
            .values()
            .any(SavedCompositionArgument::contains_redacted_secret_placeholder)
            || attributes
                .values()
                .any(SavedCompositionAttribute::contains_redacted_secret_placeholder)
            || pending_constraints
                .iter()
                .any(PendingModuleConstraint::contains_redacted_secret_placeholder)
    }
}

/// Private lifecycle-erased projection used only by core runtime algorithms.
/// Validation APIs deliberately accept `LiveComposition` directly instead.
#[derive(Clone, Copy)]
pub(crate) enum CompositionRuntimeRef<'a> {
    Live(&'a LiveComposition),
    Saved(&'a SavedComposition<NoPlaceholder>),
}

impl<'a> CompositionRuntimeRef<'a> {
    pub(crate) fn id(self) -> &'a ResolvedResourceId {
        match self {
            Self::Live(composition) => &composition.id,
            Self::Saved(composition) => &composition.id,
        }
    }

    pub(crate) fn binding(self) -> Option<&'a str> {
        self.binding_address().map(AbsoluteBindingAddress::as_str)
    }

    pub(crate) fn binding_address(self) -> Option<&'a AbsoluteBindingAddress> {
        match self {
            Self::Live(composition) => composition.binding.as_ref(),
            Self::Saved(composition) => composition.binding.as_ref(),
        }
    }

    pub(crate) fn dependency_bindings(self) -> &'a BTreeSet<AbsoluteBindingAddress> {
        match self {
            Self::Live(composition) => &composition.dependency_bindings,
            Self::Saved(composition) => &composition.dependency_bindings,
        }
    }

    pub(crate) fn module_name(self) -> &'a str {
        match self {
            Self::Live(composition) => &composition.module_name,
            Self::Saved(composition) => &composition.module_name,
        }
    }

    pub(crate) fn instance(self) -> &'a str {
        match self {
            Self::Live(composition) => &composition.instance,
            Self::Saved(composition) => &composition.instance,
        }
    }

    pub(crate) fn call_id(self) -> Option<&'a crate::parser::ModuleCallId> {
        match self {
            Self::Live(composition) => Some(&composition.call_path.immediate().id),
            Self::Saved(_) => None,
        }
    }

    pub(crate) fn arguments(self) -> CompositionRuntimeArguments<'a> {
        match self {
            Self::Live(composition) => {
                CompositionRuntimeArguments::Live(composition.signature.arguments.iter())
            }
            Self::Saved(composition) => {
                CompositionRuntimeArguments::Saved(composition.signature.arguments.iter())
            }
        }
    }

    pub(crate) fn attributes(self) -> CompositionRuntimeAttributes<'a> {
        match self {
            Self::Live(composition) => {
                CompositionRuntimeAttributes::Live(composition.signature.attributes.iter())
            }
            Self::Saved(composition) => {
                CompositionRuntimeAttributes::Saved(composition.signature.attributes.iter())
            }
        }
    }

    pub(crate) fn pending_constraints(self) -> &'a [PendingModuleConstraint] {
        match self {
            Self::Live(composition) => &composition.signature.pending_constraints,
            Self::Saved(composition) => &composition.signature.pending_constraints,
        }
    }
}

pub(crate) enum CompositionRuntimeArguments<'a> {
    Live(indexmap::map::Iter<'a, String, LiveCompositionArgument>),
    Saved(indexmap::map::Iter<'a, String, SavedCompositionArgument<NoPlaceholder>>),
}

impl<'a> Iterator for CompositionRuntimeArguments<'a> {
    type Item = (&'a String, &'a Value);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Live(arguments) => arguments
                .next()
                .map(|(name, argument)| (name, argument.value())),
            Self::Saved(arguments) => arguments
                .next()
                .map(|(name, argument)| (name, argument.value())),
        }
    }
}

pub(crate) enum CompositionRuntimeAttributes<'a> {
    Live(indexmap::map::Iter<'a, String, LiveCompositionAttribute>),
    Saved(indexmap::map::Iter<'a, String, SavedCompositionAttribute<NoPlaceholder>>),
}

impl<'a> Iterator for CompositionRuntimeAttributes<'a> {
    type Item = (&'a String, Value);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Live(attributes) => attributes
                .find_map(|(name, attribute)| attribute.value().map(|value| (name, value))),
            Self::Saved(attributes) => attributes
                .next()
                .map(|(name, attribute)| (name, attribute.to_value())),
        }
    }
}

impl<P: ValueKind, B: BindingAddress> LiveComposition<P, B> {
    pub(crate) fn with_signature<Q: ValueKind>(
        self,
        signature: LiveCompositionSignature<Q, B>,
    ) -> LiveComposition<Q, B> {
        let Self {
            id,
            signature: _,
            binding,
            dependency_bindings,
            module_name,
            instance,
            call_path,
            quoted_string_attrs,
            declaration,
        } = self;
        LiveComposition {
            id,
            signature,
            binding,
            dependency_bindings,
            module_name,
            instance,
            call_path,
            quoted_string_attrs,
            declaration,
        }
    }
}
impl<P: PlanValueKind> SavedComposition<P> {
    pub(crate) fn with_signature<Q: PlanValueKind>(
        self,
        signature: SavedCompositionSignature<Q>,
    ) -> SavedComposition<Q> {
        let Self {
            id,
            signature: _,
            binding,
            dependency_bindings,
            module_name,
            instance,
            origin_id,
        } = self;
        SavedComposition {
            id,
            signature,
            binding,
            dependency_bindings,
            module_name,
            instance,
            origin_id,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn round1_require_message_decode_requires_checked_literal_source() {
        for source in [
            "${secret('CANARY_4386')}",
            r#""${secret({ CANARY_4386 = 'value' })}""#,
        ] {
            let wire =
                serde_json::json!({"id":"require:0","expression":{"Bool":false},"message":source});
            let result = serde_json::from_value::<super::PendingModuleConstraint>(wire);
            assert!(
                result.is_err(),
                "require messages must retain literal proof through serde"
            );
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), "invalid validation string literal");
            assert!(!format!("{error} {error:?}").contains("CANARY_4386"));
        }
    }
    use super::*;
    use crate::parser::{CompareOp, TypeExpr, ValidateExpr};
    use crate::resource::{
        ExpandedConcreteValue as ConcreteValue, ExpandedDeferredValue as DeferredValue,
        ExpandedInterpolationPart as InterpolationPart, ExpandedValue as Value, ResourceId,
        RootScope,
    };

    fn resolved_type(type_expr: TypeExpr) -> ConsumerStaticType {
        crate::validation::resolve_consumer_static_type_for_signature(
            &type_expr,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
    }

    #[test]
    fn equality_compares_call_path_identity_but_ignores_call_display() {
        let call_path = |source_file: &str, binding: &str| {
            CompositionCallPath::direct(CompositionCall {
                id: crate::parser::ModuleCallId::test_dummy_in(source_file),
                module_name: "module".to_string(),
                binding: Some(RootScope::new().resolve(binding.into())),
                instance: binding.to_string(),
                module_source: Some(format!("../{binding}")),
                module_directory: None,
                loop_origin: None,
            })
        };
        let left: LiveComposition = LiveComposition {
            id: ResolvedResourceId::new(ResourceId::with_identity("_virtual", "call")),
            signature: LiveCompositionSignature {
                arguments: IndexMap::new(),
                attributes: IndexMap::new(),
                pending_constraints: Vec::new(),
            },
            binding: Some(RootScope::new().resolve("call".into())),
            dependency_bindings: BTreeSet::new(),
            module_name: "module".to_string(),
            instance: "call".to_string(),
            call_path: call_path("first.crn", "first"),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        };
        let mut right = left.clone();
        right.call_path = call_path("second.crn", "second");

        crate::assert_differ_ne!(left, right);
        assert_eq!(
            left.call_path()
                .immediate()
                .binding
                .as_ref()
                .map(AbsoluteBindingAddress::as_str),
            Some("first")
        );

        right.call_path = call_path("first.crn", "different display");
        crate::assert_differ_eq!(left, right);

        right.binding = Some(RootScope::new().resolve("different".into()));
        crate::assert_differ_ne!(left, right);
    }

    #[test]
    fn saved_source_path_rejects_empty_path() {
        let error = SourceRootRelativePath::try_from(PathBuf::new())
            .expect_err("an empty path cannot identify a source file");

        assert_eq!(error, SavedCompositionSourcePathError::Empty);
    }

    #[test]
    fn saved_call_fallback_never_displays_source_identities() {
        for (path, expected) in [
            ("main.crn", "<source within source root>"),
            ("nested/../main.crn", "<source within source root>"),
            ("../private-target/main.crn", "<source outside source root>"),
            (
                "nested/../../private-target/main.crn",
                "<source outside source root>",
            ),
        ] {
            let call = SavedModuleCallId {
                source_file: SavedSourceFileId::SourceRootRelative(
                    SourceRootRelativePath::try_from(PathBuf::from(path)).unwrap(),
                ),
                call_span: crate::parser::SourceSpan::dummy().into(),
                expansion: SavedCallExpansion::Direct,
            };
            assert_eq!(call.unmapped_source_location(), expected, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn removed_call_does_not_display_an_in_root_symlink_target() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("modules/private-target")).unwrap();
        std::fs::write(root.path().join("modules/private-target/main.crn"), "").unwrap();
        std::os::unix::fs::symlink("private-target", root.path().join("modules/alias")).unwrap();
        let pinned = crate::paths::ResolvedPath::new(root.path()).unwrap();
        let mut saved_resolver = CompositionSourceIdentityResolver::new(&pinned).unwrap();
        let path = CompositionCallPath::test_in_source(root.path().join("modules/alias/main.crn"));
        let saved = saved_resolver.saved_origin_id(&path).unwrap();
        let current = CompositionSourceIdentityResolver::new(&pinned).unwrap();
        assert!(current.display_source_file(saved.root()).is_none());
        let location = saved.root().unmapped_source_location();
        assert_eq!(location, "<source within source root>");
        assert!(!location.contains("private-target"));
    }

    #[cfg(unix)]
    #[test]
    fn composition_source_display_mapping_is_independent_of_registration_order() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::fs::write(external.path().join("module.crn"), "").unwrap();
        let first = root.path().join("a-alias");
        let second = root.path().join("z-alias");
        for alias in [&first, &second] {
            std::os::unix::fs::symlink(external.path(), alias).unwrap();
        }
        let first = first.join("module.crn");
        let second = second.join("module.crn");
        let double_root = PathBuf::from(format!("/{}", first.display()));

        for (sources, expected) in [
            ([&first, &second], &first),
            ([&second, &first], &first),
            ([&first, &double_root], &double_root),
            ([&double_root, &first], &double_root),
        ] {
            let mut resolver = CompositionSourceIdentityResolver::new(
                &crate::paths::ResolvedPath::new(root.path()).unwrap(),
            )
            .unwrap();
            let mut origins = Vec::new();
            for source in sources {
                let call_path = CompositionCallPath::test_in_source(source);
                origins.push(resolver.saved_origin_id(&call_path).unwrap());
            }
            assert_eq!(origins[0], origins[1]);
            for origin in origins {
                assert_eq!(
                    resolver
                        .display_source_file(origin.root())
                        .unwrap()
                        .to_string()
                        .as_str(),
                    expected.as_os_str(),
                );
            }
        }
    }

    #[test]
    fn composition_source_empty_path_reports_absolutize_failure() {
        let error = crate::paths::ResolvedPath::new("")
            .expect_err("an empty source root cannot become an absolute display path");
        assert!(error.to_string().contains("absolute"), "{error}");

        let root = tempfile::tempdir().unwrap();
        let mut resolver = CompositionSourceIdentityResolver::new(
            &crate::paths::ResolvedPath::new(root.path()).unwrap(),
        )
        .unwrap();
        let error = resolver.saved_source_file(Path::new("")).unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error}");
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn composition_source_identity_error_escapes_untrusted_paths() {
        let escaped_path = PathBuf::from("source\u{1b}[31m.crn");
        let escaped_root = PathBuf::from("root\nline");
        let error = CompositionSourceIdentityError::DifferentRoot {
            path: DisplayPath::new(escaped_path).unwrap(),
            source_root: DisplayPath::new(escaped_root).unwrap(),
        };

        let rendered = error.to_string();
        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
        assert!(!rendered.contains('\n'), "{rendered:?}");
        assert!(rendered.contains(r"source\u{1b}[31m.crn"), "{rendered:?}");
        assert!(rendered.contains(r"root\nline"), "{rendered:?}");
    }

    #[test]
    fn from_value_resource_ref_classifies_as_forwarded() {
        let path = AccessPath::root("role", "arn");
        let v = Value::Deferred(DeferredValue::ResourceRef { path: path.clone() });
        let attr = LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(v).unwrap(),
            None,
        );
        assert_eq!(attr.forwarded_path(), Some(&path));
    }

    #[test]
    fn from_value_concrete_string_classifies_as_derived() {
        let v: Value = Value::Concrete(ConcreteValue::String("literal".into()));
        let attr = LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(v.clone()).unwrap(),
            None,
        );
        assert_eq!(attr.forwarded_path(), None);
        crate::assert_differ_eq!(attr.value().unwrap(), v);
    }

    #[test]
    fn from_value_interpolation_classifies_as_derived() {
        let v = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("prefix-".into()),
            InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::root("svc", "id"),
            })),
        ]));
        let attr = LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(v.clone()).unwrap(),
            None,
        );
        assert_eq!(attr.forwarded_path(), None);
        crate::assert_differ_eq!(attr.value().unwrap(), v);
    }

    #[test]
    fn forwarded_to_value_is_resource_ref() {
        let path = AccessPath::root("svc", "endpoint");
        let attr = LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(Value::Deferred(DeferredValue::ResourceRef {
                path: path.clone(),
            }))
            .unwrap(),
            None,
        );
        let v = attr.value().unwrap();
        crate::assert_differ_eq!(
            v,
            Value::Deferred(DeferredValue::ResourceRef { path: path.clone() }),
        );
    }

    #[test]
    fn derived_to_value_returns_inner() {
        let inner: Value = Value::Concrete(ConcreteValue::String("kept".into()));
        let attr = LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(inner.clone()).unwrap(),
            None,
        );
        crate::assert_differ_eq!(attr.value().unwrap(), inner);
    }

    /// Round-trip: a `Value` → `LiveCompositionAttribute` → `Value` is
    /// lossless for both `Forwarded`-lifted refs and `Derived`-wrapped
    /// expressions. This is the invariant the resolver / display
    /// layers rely on while migrating to per-variant dispatch.
    #[test]
    fn from_value_to_value_round_trip() {
        let cases: Vec<Value> = vec![
            Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::root("a", "b"),
            }),
            Value::Concrete(ConcreteValue::String("literal".into())),
            Value::Concrete(ConcreteValue::Int(42)),
        ];
        for original in cases {
            let lifted = LiveCompositionAttribute::from_value(
                crate::resource::PublicValue::admit(original.clone()).unwrap(),
                None,
            );
            crate::assert_differ_eq!(lifted.value().unwrap(), original);
        }
    }

    #[test]
    fn declared_type_is_carried_with_value_rewrites() {
        let declared = TypeExpr::String;
        let attr: LiveCompositionAttribute = LiveCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::root("svc", "endpoint"),
            }))
            .unwrap(),
            Some(resolved_type(declared.clone())),
        );

        let rewritten = attr.with_value(
            crate::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String("x".into())))
                .unwrap(),
        );

        assert_eq!(
            rewritten
                .declared_type()
                .and_then(|static_type| static_type.known()),
            Some(&declared)
        );
    }

    #[test]
    fn saved_attribute_round_trip_is_value_only() {
        let value = Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root("svc", "endpoint"),
        });
        let saved = SavedCompositionAttribute::from_value(
            crate::resource::PublicValue::admit(value.clone()).unwrap(),
        );

        let json = serde_json::to_value(&saved).expect("serialize saved attribute");
        let decoded: SavedCompositionAttribute =
            serde_json::from_value(json).expect("deserialize saved attribute");
        crate::assert_differ_eq!(decoded.to_value(), (value).to_snapshot());
    }

    #[test]
    fn argument_declared_type_is_carried_with_value_rewrites() {
        let declared = TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                "aws",
                crate::schema::TypeIdentity::from_schema_type("aws", "ec2.Vpc", "Id"),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };
        let argument: LiveCompositionArgument = LiveCompositionArgument::from_value(
            crate::resource::PublicValue::admit(Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::root("vpc", "vpc_id"),
            }))
            .unwrap(),
            resolved_type(declared.clone()),
            crate::parser::ArgumentOrigin::Defaulted,
        );

        let rewritten = argument.with_value(
            crate::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String("x".into())))
                .unwrap(),
        );

        assert_eq!(rewritten.declared_type().known(), Some(&declared));
    }

    #[test]
    fn saved_argument_round_trip_is_value_only() {
        let value = Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root("vpc", "vpc_id"),
        });
        let saved = SavedCompositionArgument::from_value(
            crate::resource::PublicValue::admit(value.clone()).unwrap(),
        );

        let saved_json = serde_json::to_value(&saved).expect("serialize saved argument");
        let value_json = serde_json::to_value(&value).expect("serialize argument value");
        assert_eq!(saved_json, value_json);

        let decoded: SavedCompositionArgument =
            serde_json::from_value(saved_json).expect("deserialize composition argument");
        crate::assert_differ_eq!(decoded.value(), &value.to_snapshot());
    }

    #[test]
    fn saved_composition_restores_and_verifies_constraint_only_secrets() {
        fn live(password: &str) -> LiveComposition {
            LiveComposition {
                id: ResolvedResourceId::new(ResourceId::with_identity("_virtual", "secure")),
                signature: LiveCompositionSignature {
                    arguments: IndexMap::new(),
                    attributes: IndexMap::new(),
                    pending_constraints: vec![PendingModuleConstraint::require(
                        0,
                        ValidateExpr::Compare {
                            lhs: Box::new(ValidateExpr::FunctionCall {
                                name: "length".into(),
                                args: vec![ValidateExpr::BoundArgument {
                                    argument: "password".into(),
                                    operand: "password".into(),
                                    value: Value::Deferred(DeferredValue::Secret(
                                        crate::resource::SecretPayload::from_observation(
                                            Value::Concrete(ConcreteValue::String(password.into())),
                                        ),
                                    )),
                                }],
                            }),
                            op: CompareOp::Gte,
                            rhs: Box::new(ValidateExpr::Int(12)),
                        },
                        serde_json::from_value(serde_json::json!("'password must be long enough'"))
                            .unwrap(),
                    )],
                },
                binding: Some(RootScope::new().resolve("secure".into())),
                dependency_bindings: BTreeSet::new(),
                module_name: "secure_module".into(),
                instance: "secure".into(),
                call_path: Default::default(),
                quoted_string_attrs: HashSet::new(),
                declaration: Default::default(),
            }
        }
        let source_root = tempfile::tempdir().unwrap();
        let mut identities = CompositionSourceIdentityResolver::new(
            &crate::paths::ResolvedPath::new(source_root.path()).unwrap(),
        )
        .unwrap();
        let evaluated = live("original-secret-password");
        let saved = crate::value::redact_secrets_in_live_composition(&evaluated)
            .unwrap()
            .into_saved_with_resolver(&mut identities)
            .unwrap();
        let bytes = serde_json::to_vec(&saved).unwrap();
        let saved: SavedComposition = serde_json::from_slice(&bytes).unwrap();
        assert!(
            saved.contains_redacted_secret_placeholder(),
            "constraints alone must trigger saved-plan rehydration"
        );
        let restored = crate::value::rehydrate_saved_composition_secrets(&saved, &evaluated)
            .expect("matching bound secrets must rehydrate before live conversion");
        crate::assert_differ_eq!(
            restored.signature.pending_constraints,
            evaluated.signature.pending_constraints
        );
        let error = crate::value::rehydrate_saved_composition_secrets(
            &saved,
            &live("changed-secret-password"),
        )
        .unwrap_err();
        assert!(matches!(
            error.source,
            crate::value::SecretRehydrationError::HashMismatch
        ));
    }

    #[test]
    fn pending_constraints_survive_serde_round_trip() {
        let source_root = tempfile::tempdir().expect("source root");
        let constraint: PendingModuleConstraint = PendingModuleConstraint::argument_validation(
            "password",
            0,
            ValidateExpr::Compare {
                lhs: Box::new(ValidateExpr::FunctionCall {
                    name: "length".to_string(),
                    args: vec![ValidateExpr::Var("password".to_string())],
                }),
                op: CompareOp::Gte,
                rhs: Box::new(ValidateExpr::Int(12)),
            },
            "password must contain at least 12 characters".to_string(),
        );
        let composition = LiveComposition {
            id: ResolvedResourceId::new(ResourceId::with_identity("_virtual", "secure")),
            signature: LiveCompositionSignature {
                arguments: IndexMap::from([(
                    "password".to_string(),
                    LiveCompositionArgument::from_value(
                        crate::resource::PublicValue::admit(Value::Concrete(
                            ConcreteValue::String("public argument".into()),
                        ))
                        .unwrap(),
                        resolved_type(TypeExpr::String),
                        crate::parser::ArgumentOrigin::Defaulted,
                    ),
                )]),
                attributes: IndexMap::new(),
                pending_constraints: vec![constraint.clone()],
            },
            binding: Some(RootScope::new().resolve("secure".into())),
            dependency_bindings: BTreeSet::new(),
            module_name: "secure_module".to_string(),
            instance: "secure".to_string(),
            call_path: Default::default(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        };

        let mut source_identities = CompositionSourceIdentityResolver::new(
            &crate::paths::ResolvedPath::new(source_root.path()).unwrap(),
        )
        .expect("create composition source identity resolver");
        let snapshot = crate::value::redact_secrets_in_live_composition(&composition)
            .expect("composition redaction must succeed");
        let saved = snapshot
            .into_saved_with_resolver(&mut source_identities)
            .expect("save composition identity");
        let redacted = crate::value::redact_secrets_in_saved_composition(&saved)
            .expect("composition redaction must succeed");
        let json = serde_json::to_string(&redacted).expect("serialize redacted composition");
        assert!(json.contains("pending_constraints"));
        let decoded: SavedComposition =
            serde_json::from_str(&json).expect("round-trip composition");
        assert_eq!(
            serde_json::to_value(&decoded.signature.pending_constraints).unwrap(),
            serde_json::to_value(vec![constraint]).unwrap(),
        );

        let mut missing_origin = serde_json::to_value(&redacted).expect("serialize composition");
        missing_origin
            .as_object_mut()
            .expect("composition object")
            .remove("origin_id");
        let error = serde_json::from_value::<SavedComposition>(missing_origin)
            .expect_err("saved composition origin must be mandatory");
        assert!(error.to_string().contains("origin_id"), "{error}");

        let complete = serde_json::to_value(&redacted).expect("serialize composition");
        for required in [
            "binding",
            "dependency_bindings",
            "arguments",
            "attributes",
            "pending_constraints",
        ] {
            let mut malformed = complete.clone();
            malformed
                .as_object_mut()
                .expect("composition object")
                .remove(required);
            let error = match serde_json::from_value::<SavedComposition>(malformed) {
                Ok(_) => panic!("missing {required} must be rejected"),
                Err(error) => error,
            };
            assert!(error.to_string().contains(required), "{required}: {error}");
        }
    }

    #[test]
    fn saved_origin_uses_source_root_relative_parent_segments_for_sibling_tree() {
        let source_root = tempfile::tempdir().expect("source root");
        let external_root = tempfile::tempdir().expect("external root");
        let source_file = external_root.path().join("module.crn");
        std::fs::write(
            &source_file,
            "let module = use { source = './module' }\nmodule {}\n",
        )
        .expect("write external source");
        let parsed = crate::parser::parse_file(
            "let module = use { source = './module' }\nmodule {}\n",
            &source_file,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse external module call");
        let call = &parsed.module_calls[0];
        let call_path = CompositionCallPath::direct(
            CompositionCall {
                id: call.id().clone(),
                module_name: call.module_name.clone(),
                binding: call.binding_name.clone(),
                instance: "module".to_string(),
                module_source: Some("./module".to_string()),
                module_directory: None,
                loop_origin: None,
            }
            .resolve_bindings(&mut |binding| RootScope::new().resolve(binding)),
        );
        let mut source_identities = CompositionSourceIdentityResolver::new(
            &crate::paths::ResolvedPath::new(source_root.path()).unwrap(),
        )
        .expect("create composition source identity resolver");
        let origin = source_identities
            .saved_origin_id(&call_path)
            .expect("save external origin");

        let SavedSourceFileId::SourceRootRelative(relative) = &origin.root().source_file;
        let relative = relative.as_path();
        assert!(
            relative.starts_with(".."),
            "a sibling module must be represented with parent segments: {}",
            relative.display(),
        );
        assert!(
            !relative.is_absolute(),
            "a saved module identity must never retain a host-absolute path: {}",
            relative.display(),
        );
        assert_eq!(
            CanonicalPath::new(source_root.path().join(relative))
                .expect("resolve saved relative source"),
            CanonicalPath::new(source_file).expect("canonical external source"),
        );

        let json = serde_json::to_value(origin).expect("serialize external origin");
        assert_eq!(
            json["root"]["source_file"]["location"],
            "source_root_relative"
        );
        assert!(
            !json["root"]["source_file"]["path"]
                .as_str()
                .expect("saved source path string")
                .starts_with('/'),
            "serialized composition identity leaked an absolute path: {json}",
        );
    }

    #[test]
    fn saved_origin_rejects_a_source_path_that_cannot_be_canonicalized() {
        let source_root = tempfile::tempdir().expect("source root");
        let missing = source_root.path().join("missing.crn");
        let parsed = crate::parser::parse_file(
            "let module = use { source = './module' }\nmodule {}\n",
            &missing,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse call with a missing source identity");
        let call = &parsed.module_calls[0];

        let call_path = CompositionCallPath::direct(
            CompositionCall {
                id: call.id().clone(),
                module_name: call.module_name.clone(),
                binding: call.binding_name.clone(),
                instance: "module".to_string(),
                module_source: Some("./module".to_string()),
                module_directory: None,
                loop_origin: None,
            }
            .resolve_bindings(&mut |binding| RootScope::new().resolve(binding)),
        );
        let mut source_identities = CompositionSourceIdentityResolver::new(
            &crate::paths::ResolvedPath::new(source_root.path()).unwrap(),
        )
        .expect("create composition source identity resolver");
        let error = source_identities
            .saved_origin_id(&call_path)
            .expect_err("a missing source path must not mint a fallback identity");

        assert_eq!(
            error.to_string(),
            format!(
                "failed to canonicalize composition source path `{}`",
                missing.display()
            ),
        );
        let source = std::error::Error::source(&error)
            .expect("canonicalization failure must preserve its io source");
        assert!(
            source.downcast_ref::<std::io::Error>().is_some(),
            "composition source identity lost its typed io cause: {source:?}",
        );
    }
    #[test]
    fn saved_composition_consumes_handle_outputs_without_serializing_them() {
        let source_root = tempfile::tempdir().expect("source root");
        let composition = LiveComposition {
            id: ResolvedResourceId::new(ResourceId::with_identity("_virtual", "instance")),
            signature: LiveCompositionSignature {
                arguments: IndexMap::new(),
                attributes: IndexMap::from([
                    (
                        "capability_only".to_string(),
                        LiveCompositionAttribute::from_handle_with_static_type(
                            ResolvedResourceId::new(ResourceId::with_identity(
                                "mock.test.resource",
                                "producer.instance",
                            )),
                            None,
                            None,
                        ),
                    ),
                    (
                        "ordinary_value".to_string(),
                        LiveCompositionAttribute::from_value(
                            crate::resource::PublicValue::admit(Value::Concrete(
                                ConcreteValue::String("kept".into()),
                            ))
                            .unwrap(),
                            None,
                        ),
                    ),
                ]),
                pending_constraints: Vec::new(),
            },
            binding: Some(RootScope::new().resolve(RelativeBindingName::new("instance"))),
            dependency_bindings: Default::default(),
            module_name: "module".to_string(),
            instance: "instance".to_string(),
            call_path: Default::default(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        };

        let mut resolver = CompositionSourceIdentityResolver::new(
            &crate::paths::ResolvedPath::new(source_root.path()).unwrap(),
        )
        .expect("composition source identity resolver");
        let snapshot = crate::value::redact_secrets_in_live_composition(&composition)
            .expect("composition redaction must succeed");
        let saved = snapshot
            .into_saved_with_resolver(&mut resolver)
            .expect("lower live composition");
        let json = serde_json::to_string(&saved).expect("serialize saved composition");

        assert!(json.contains("ordinary_value"), "{json}");
        assert!(!json.contains("capability_only"), "{json}");
        assert!(!json.contains("producer.instance"), "{json}");
        assert!(!json.contains("Handle"), "{json}");
    }
}

#[cfg(test)]
mod path_sharing_tests {
    use super::*;

    #[test]
    fn ancestry_shares_call_records_and_mutation_preserves_sibling_paths() {
        let parent = CompositionCallPath::default();
        let mut child_call = parent.root().clone();
        child_call.instance = "child".into();
        let mut child = parent.clone().append(child_call);
        let sibling = child.clone();
        assert!(Arc::ptr_eq(&parent.root, &child.root));
        assert!(Arc::ptr_eq(&sibling.descendants[0], &child.descendants[0]));
        for call in child.calls_mut() {
            call.instance.push_str(".changed");
        }
        assert_eq!(parent.root().instance, "test_call");
        assert_eq!(sibling.root().instance, "test_call");
        assert_eq!(sibling.immediate().instance, "child");
        assert_eq!(child.immediate().instance, "child.changed");
        assert_eq!(child.calls().count(), 2);
    }
}
