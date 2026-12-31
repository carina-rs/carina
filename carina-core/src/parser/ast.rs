//! Parser AST types and the public `ParsedFile` result.
//!
//! Extracted from `parser/mod.rs` per #2263 (part 2/2).
//!
//! Static-type states that cannot be represented by a sound [`TypeExpr`] live
//! in [`crate::static_type`] rather than as a sentinel variant here.

use super::deferred_if::DeferredIfBody;
use super::display_string_literal;
use super::error::{
    DeferredForBodyKind, DeferredForBodyUnsupportedError, DeferredForIterableResolution,
    ParseError, ParseWarning, WarningKind,
};
use super::expressions::for_expr::ForBinding;
use super::expressions::validate_expr::CompareOp;
use super::grammar::ParserBindingName;
use super::util::snake_to_pascal;
use crate::binding_index::IterableBindings;
use crate::eval_value::{
    UnexpandedResourceHandle, UnexpandedStructuralHandle, UnexpandedStructuralHandleKind,
    UnexpandedStructuralHandleMetadata,
};
use crate::parser::ParseErrorLeaf;
use crate::provider_source::ProviderSource;
use crate::resource::SameContent;
use crate::resource::{
    AbsoluteBindingAddress, BindingAddress, ConcreteValue, DataSource, DeferredValue, Directives,
    ForLoopElement, FunctionArgument, GraphNode, LeafNode, LeftoverPlaceholderContext,
    LeftoverPlaceholderPolicy, LeftoverPlaceholders, LiveComposition, LoopSlot, ModuleSource,
    NoPlaceholder, ParserPlaceholder, PathSegment, RelativeBindingName, ResolvedResourceId,
    Resource, ResourceId, ResourceIdentity, ResourceIdentityError, RootScope, SavedModuleSource,
    StructuralOperand, StructuralOperandRef, UnboundLoopTemplate, Value, ValueKind,
};
use crate::static_type::{ConsumerStaticType, ExportStaticType};
use crate::version_constraint::VersionConstraint;
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A bound deferred template address keeps its binding phase while retaining
/// the distinct resource identity used for the draft resource.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeferredForTemplateAddress<B: BindingAddress = AbsoluteBindingAddress> {
    binding: B,
    identity: ResourceIdentity,
}

impl<B: BindingAddress> DeferredForTemplateAddress<B> {
    pub(crate) fn resource_identity(&self) -> &ResourceIdentity {
        &self.identity
    }

    fn matches_resource_identity(&self, identity: &ResourceIdentity) -> bool {
        &self.identity == identity
    }

    pub(crate) fn binding_address(&self) -> &B {
        &self.binding
    }
}

impl<B: BindingAddress> std::fmt::Display for DeferredForTemplateAddress<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.binding, f)
    }
}

/// The target's binding and derived template address cannot disagree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BoundDeferredTarget<B: BindingAddress = AbsoluteBindingAddress> {
    binding: B,
    template_address: DeferredForTemplateAddress<B>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BoundDeferredTargetError {
    #[error(transparent)]
    InvalidIdentity(#[from] ResourceIdentityError),
    #[error("deferred target binding cannot end in an index")]
    TrailingIndex,
}

impl<B: BindingAddress> BoundDeferredTarget<B> {
    pub fn new(binding: B) -> Result<Self, BoundDeferredTargetError> {
        if binding.as_str().is_empty() {
            return Err(ResourceIdentityError::Empty.into());
        }
        if crate::resource::decompose_binding_address(binding.as_str())
            .is_none_or(|address| address.ends_in_subscript())
        {
            return Err(BoundDeferredTargetError::TrailingIndex);
        }
        Ok(Self::from_unindexed_binding(binding))
    }

    fn from_unindexed_binding(binding: B) -> Self {
        let template_binding =
            crate::resource::binding_address::deferred_template_binding(&binding);
        let template_address = DeferredForTemplateAddress {
            identity: ResourceIdentity::new(template_binding.as_str()),
            binding: template_binding,
        };
        Self {
            binding,
            template_address,
        }
    }

    pub fn binding(&self) -> &str {
        self.binding.as_str()
    }

    pub fn binding_address(&self) -> &B {
        &self.binding
    }

    pub fn template_address(&self) -> &DeferredForTemplateAddress<B> {
        &self.template_address
    }

    pub(crate) fn map_bindings<T: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> T,
    ) -> BoundDeferredTarget<T> {
        let Self {
            binding,
            template_address: _template_address,
        } = self;
        BoundDeferredTarget::from_unindexed_binding(map(binding))
    }

    pub(crate) fn template_resource_id(
        &self,
        provider: &str,
        resource_type: &str,
        provider_instance: Option<String>,
    ) -> ResourceId {
        ResourceId::with_provider_identity(
            provider,
            resource_type,
            self.template_address.resource_identity().clone(),
            provider_instance,
        )
    }
}

impl BoundDeferredTarget<RelativeBindingName> {
    pub(super) fn from_parser_binding(binding: &ParserBindingName) -> Self {
        Self::from_unindexed_binding(RelativeBindingName::new(binding.as_str()))
    }
}

impl<B: BindingAddress + serde::Serialize> serde::Serialize for BoundDeferredTarget<B> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Wire<'a, B> {
            binding: &'a B,
        }
        Wire {
            binding: &self.binding,
        }
        .serialize(serializer)
    }
}

impl<'de, B: BindingAddress + serde::Deserialize<'de>> serde::Deserialize<'de>
    for BoundDeferredTarget<B>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire<B> {
            binding: B,
        }
        let Wire { binding } = Wire::deserialize(deserializer)?;
        Self::new(binding).map_err(serde::de::Error::custom)
    }
}

/// Whether a deferred `for` writes user-addressable bound resources or
/// anonymous resources carrying migration-only loop provenance.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeferredForTarget<B: BindingAddress = AbsoluteBindingAddress> {
    Bound(BoundDeferredTarget<B>),
    Unbound { template: UnboundLoopTemplate },
}

impl<B: BindingAddress> DeferredForTarget<B> {
    pub fn bound(binding: B) -> Result<Self, BoundDeferredTargetError> {
        BoundDeferredTarget::new(binding).map(Self::Bound)
    }

    pub fn bound_binding_address(&self) -> Option<&B> {
        match self {
            Self::Bound(target) => Some(target.binding_address()),
            Self::Unbound {
                template: _template,
            } => None,
        }
    }

    pub fn bound_binding(&self) -> Option<&str> {
        self.bound_binding_address().map(BindingAddress::as_str)
    }

    pub fn scheduler_key(&self) -> &str {
        match self {
            Self::Bound(target) => target.binding(),
            Self::Unbound { template } => template.scheduler_key(),
        }
    }

    pub fn display_name(&self) -> String {
        match self {
            Self::Bound(target) => target.binding().to_string(),
            Self::Unbound { template } => template.display_name(),
        }
    }

    pub(crate) fn same_system_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bound(left), Self::Bound(right)) => left == right,
            (Self::Unbound { template: left }, Self::Unbound { template: right }) => {
                left.same_system_target(right)
            }
            (
                Self::Bound(_bound),
                Self::Unbound {
                    template: _template,
                },
            )
            | (
                Self::Unbound {
                    template: _template,
                },
                Self::Bound(_bound),
            ) => false,
        }
    }

    pub(crate) fn matches_legacy_binding(&self, binding: &str) -> bool {
        match self {
            Self::Bound(target) => target.binding() == binding,
            Self::Unbound { template } => template.matches_legacy_binding(binding),
        }
    }

    pub(crate) fn set_loop_display_file(&mut self, file: &str) {
        if let Self::Unbound { template } = self {
            template.set_display_file(file);
        }
    }

    pub(crate) fn set_loop_binding_scope(
        &mut self,
        binding_scope: std::sync::Arc<std::collections::BTreeSet<String>>,
    ) {
        if let Self::Unbound { template } = self {
            template.set_binding_scope(binding_scope);
        }
    }
}

/// Resource body retained by a deferred `for` template.
///
/// The inner resource is private so its identity and binding can only be
/// refreshed from the owning target. Read access sees the materialized
/// resource. Its display type is a cache derived from the immutable id fields.
#[derive(Debug, Clone)]
pub struct DeferredForTemplateResource<
    S = ModuleSource,
    P: ValueKind = LoopSlot,
    B: BindingAddress = AbsoluteBindingAddress,
    D = crate::resource::UnexpandedDependencyFields<B>,
> {
    resource: Resource<S, P, B, D>,
    display_type: String,
}

impl<S: PartialEq, P: ValueKind, B: BindingAddress, D: PartialEq> crate::resource::DifferEq
    for DeferredForTemplateResource<S, P, B, D>
where
    Resource<S, P, B, D>: crate::resource::DifferEq,
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            resource: left_resource,
            display_type: left_display_type,
        } = self;
        let Self {
            resource: right_resource,
            display_type: right_display_type,
        } = other;
        crate::resource::DifferEq::differ_eq(left_resource, right_resource)
            && left_display_type == right_display_type
    }
}

impl<S, P: ValueKind, B: BindingAddress, D> DeferredForTemplateResource<S, P, B, D> {
    pub(crate) fn new(resource: Resource<S, P, B, D>) -> Self {
        let display_type = resource.id.display_type();
        Self {
            resource,
            display_type,
        }
    }

    fn into_materialized_for_target(mut self, target: &DeferredForTarget<B>) -> Self {
        materialize_template_address(target, &mut self.resource);
        self.display_type = self.resource.id.display_type();
        self
    }

    pub fn id(&self) -> &ResourceId {
        &self.resource.id
    }

    pub fn as_resource(&self) -> &Resource<S, P, B, D> {
        &self.resource
    }

    pub fn provider(&self) -> &str {
        &self.resource.id.provider
    }

    pub fn resource_type(&self) -> &str {
        &self.resource.id.resource_type
    }

    fn display_type(&self) -> &str {
        &self.display_type
    }

    pub fn provider_instance(&self) -> Option<&str> {
        self.resource.id.provider_instance.as_deref()
    }

    pub fn attributes(&self) -> &IndexMap<String, Value<P, B>> {
        &self.resource.attributes
    }

    pub fn directives(&self) -> &Directives<B, P> {
        &self.resource.directives
    }

    pub fn binding(&self) -> Option<&str> {
        self.resource.binding.as_ref().map(BindingAddress::as_str)
    }

    pub(crate) fn binding_address(&self) -> Option<&B> {
        self.resource.binding.as_ref()
    }

    pub fn module_source(&self) -> Option<&S> {
        self.resource.module_source.as_ref()
    }

    pub fn quoted_string_attrs(&self) -> &HashSet<String> {
        &self.resource.quoted_string_attrs
    }

    fn map_resource<S2, P2: ValueKind, B2: BindingAddress, D2>(
        self,
        map: impl FnOnce(Resource<S, P, B, D>) -> Resource<S2, P2, B2, D2>,
    ) -> DeferredForTemplateResource<S2, P2, B2, D2> {
        DeferredForTemplateResource::new(map(self.resource))
    }

    fn try_map_resource<S2, P2: ValueKind, B2: BindingAddress, D2, E>(
        self,
        map: impl FnOnce(Resource<S, P, B, D>) -> Result<Resource<S2, P2, B2, D2>, E>,
    ) -> Result<DeferredForTemplateResource<S2, P2, B2, D2>, E> {
        map(self.resource).map(DeferredForTemplateResource::new)
    }

    pub(crate) fn attributes_mut(&mut self) -> &mut IndexMap<String, Value<P, B>> {
        &mut self.resource.attributes
    }

    pub(in crate::parser) fn declaration_mut(&mut self) -> &mut super::DeclarationProvenance {
        &mut self.resource.declaration
    }

    pub(crate) fn loop_provenance_mut(&mut self) -> &mut crate::resource::LoopProvenance {
        &mut self.resource.loop_provenance
    }

    pub(crate) fn directives_mut(&mut self) -> &mut Directives<B, P> {
        &mut self.resource.directives
    }

    pub(crate) fn as_resource_mut(&mut self) -> &mut Resource<S, P, B, D> {
        &mut self.resource
    }

    fn resolve_ignore_changes(
        &mut self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<(), crate::resource::ResolvedResourceError> {
        crate::resource::resolve_resource_ignore_changes(&mut self.resource, registry)
    }
}

impl<S: Clone, P: ValueKind, B: BindingAddress, D: Clone> DeferredForTemplateResource<S, P, B, D> {
    fn instantiate(&self) -> Resource<S, P, B, D> {
        self.resource.instantiate()
    }

    fn instantiate_bound(
        &self,
        address: &crate::resource::BoundForAddress<B>,
    ) -> Resource<S, P, B, D> {
        let mut resource = self.resource.instantiate_with_identity(address.identity());
        resource.binding = Some(address.binding_address().clone());
        resource
    }
}

fn materialize_template_address<S, P: ValueKind, B: BindingAddress, D>(
    target: &DeferredForTarget<B>,
    resource: &mut Resource<S, P, B, D>,
) {
    match target {
        DeferredForTarget::Bound(target) => {
            resource.id = target.template_resource_id(
                &resource.id.provider,
                &resource.id.resource_type,
                resource.id.provider_instance.clone(),
            );
            resource.binding = Some(target.template_address().binding_address().clone());
        }
        DeferredForTarget::Unbound {
            template: _template,
        } => {
            if resource.id.identity().is_some() {
                resource.id = ResourceId::pending_with_provider(
                    resource.id.provider.clone(),
                    resource.id.resource_type.clone(),
                    resource.id.provider_instance.clone(),
                );
            }
            resource.binding = None;
        }
    }
}

fn deferred_effect_id<S, P: ValueKind, B: BindingAddress, D>(
    target: &DeferredForTarget<B>,
    resource: &DeferredForTemplateResource<S, P, B, D>,
) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity(
        resource.provider(),
        resource.resource_type(),
        match target {
            DeferredForTarget::Bound(target) => {
                target.template_address().resource_identity().clone()
            }
            DeferredForTarget::Unbound { template } => template.scheduler_identity().clone(),
        },
        resource.provider_instance().map(str::to_string),
    )
}

impl<S, P: ValueKind, B: BindingAddress> DeferredForTemplateResource<S, P, B> {
    pub fn dependency_bindings(&self) -> &std::collections::BTreeSet<B> {
        &self.resource.dependencies.value_bindings
    }

    pub(crate) fn dependencies(&self) -> &crate::resource::UnexpandedDependencyFields<B> {
        &self.resource.dependencies
    }
    pub(crate) fn dependencies_mut(
        &mut self,
    ) -> &mut crate::resource::UnexpandedDependencyFields<B> {
        &mut self.resource.dependencies
    }
}

/// Immutable diagnostic provenance for one authored deferred loop. Display and
/// source paths are derived together; callers cannot edit either independently.
/// Only the display path and line cross the saved-plan wire boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticLocation {
    iterable: super::DeclarationProvenance,
    display_file: Option<String>,
    source_file: Option<PathBuf>,
    line: usize,
}

impl DiagnosticLocation {
    #[cfg(feature = "test-utils")]
    pub fn recording_iterable_location(&self) -> Option<&super::DeclarationLocation> {
        self.iterable
            .elements()
            .get(super::elements::ElementKind::Iterable)
    }

    fn new(file: Option<String>, line: usize) -> Self {
        Self {
            iterable: Default::default(),
            source_file: file.as_ref().map(PathBuf::from),
            display_file: file,
            line,
        }
    }

    fn from_source(source: &Path, project_root: &Path, line: usize) -> Self {
        let display = source
            .strip_prefix(project_root)
            .ok()
            .filter(|relative| !relative.as_os_str().is_empty())
            .map(|relative| relative.to_string_lossy().into_owned())
            .or_else(|| {
                source
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| source.display().to_string());
        Self {
            iterable: Default::default(),
            display_file: Some(display),
            source_file: Some(source.to_path_buf()),
            line,
        }
    }

    fn into_saved(self) -> Self {
        // Saved plans have no parse-warning owner. Normalize the entire value
        // to the portable location that deserialization can reconstruct.
        Self::new(self.display_file, self.line)
    }

    fn source_root(&self) -> Option<PathBuf> {
        let source = self.source_file()?;
        let display = Path::new(self.display_file()?);
        if !source.is_absolute() || display.is_absolute() {
            return None;
        }
        let mut root = source.to_path_buf();
        for component in display.components() {
            match component {
                std::path::Component::Normal(_) => {
                    root.pop();
                }
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        Some(root)
    }

    pub fn display_file(&self) -> Option<&str> {
        self.display_file.as_deref()
    }

    pub fn source_file(&self) -> Option<&Path> {
        self.source_file.as_deref()
    }

    pub fn line(&self) -> usize {
        self.line
    }

    /// Match warning ownership against the original source, not the portable
    /// display path. Same-line warnings from other files or kinds are unrelated.
    pub fn matches_deferred_warning(&self, warning: &ParseWarning) -> bool {
        warning.kind == WarningKind::DeferredFor
            && warning.line == self.line
            && warning.file.as_deref().map(Path::new) == self.source_file()
    }
}

/// A for-expression whose iterable is unresolved (e.g., upstream_state not yet available).
///
/// Parser-side deferred loops use [`ParsedDeferredForExpression`] instead.
/// This resource-only shape is the resolved typestate consumed by planning,
/// execution, display, and state persistence.
///
/// Diagnostic filenames cannot be edited independently of their source:
///
/// ```compile_fail
/// use carina_core::parser::DeferredForExpression;
/// fn mutate_file(expression: &mut DeferredForExpression) {
///     expression.file = Some("unrelated.crn".into());
/// }
/// ```
///
/// Compiled templates must pass through schema resolution:
///
/// ```compile_fail,E0599
/// use carina_core::parser::CompiledDeferredForExpression;
/// let _ = CompiledDeferredForExpression::new;
/// ```
#[derive(Debug, Clone)]
pub struct DeferredForExpression<
    S = ModuleSource,
    P: ValueKind = NoPlaceholder,
    T: ValueKind = LoopSlot,
    B: BindingAddress = AbsoluteBindingAddress,
    D = crate::resource::UnexpandedDependencyFields<B>,
> {
    location: DiagnosticLocation,
    pub header: String,
    target: DeferredForTarget<B>,
    pub iterable: Value<P, B>,
    pub binding: ForBinding,
    template_resource: DeferredForTemplateResource<S, T, B, D>,
    deferred_effect_id: ResolvedResourceId,
}

impl<S: PartialEq, P: ValueKind, T: ValueKind, B: BindingAddress, D: PartialEq>
    crate::resource::DifferEq for DeferredForExpression<S, P, T, B, D>
where
    DeferredForTemplateResource<S, T, B, D>: crate::resource::DifferEq,
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            location: left_location,
            header: left_header,
            target: left_target,
            iterable: left_iterable,
            binding: left_binding,
            template_resource: left_template_resource,
            deferred_effect_id: left_deferred_effect_id,
        } = self;
        let Self {
            location: right_location,
            header: right_header,
            target: right_target,
            iterable: right_iterable,
            binding: right_binding,
            template_resource: right_template_resource,
            deferred_effect_id: right_deferred_effect_id,
        } = other;
        left_location == right_location
            && left_header == right_header
            && left_target == right_target
            && crate::resource::DifferEq::differ_eq(left_iterable, right_iterable)
            && left_binding == right_binding
            && crate::resource::DifferEq::differ_eq(left_template_resource, right_template_resource)
            && left_deferred_effect_id == right_deferred_effect_id
    }
}

// Authored slot metadata is excluded from resource value equality.

impl<S, P: ValueKind, T: ValueKind, D> DeferredForExpression<S, P, T, AbsoluteBindingAddress, D> {
    /// Whether a resolved address is a managed member this bound template can
    /// emit. Anonymous members must instead be identified by their concrete
    /// managed rows because their identities depend on provider schemas.
    pub fn contains_managed_member(&self, id: &ResolvedResourceId) -> bool {
        let resource = self.template_resource_id();
        crate::resource::PersistedDestroyDependencies::is_managed_row_address(id)
            && resource.provider == id.provider()
            && resource.resource_type == id.resource_type()
            && resource.provider_instance.as_deref() == id.provider_instance()
            && self.target().bound_binding_address().is_some()
            && crate::differ::binding_matches_deferred_template(
                &id.binding_address(),
                self.target(),
            )
    }
}

impl<S, P: ValueKind, T: ValueKind, B: BindingAddress, D> DeferredForExpression<S, P, T, B, D> {
    pub(crate) fn with_value_stages<Q: ValueKind, U>(
        self,
        iterable: Value<Q, B>,
        attributes: IndexMap<String, Value<U, B>>,
    ) -> DeferredForExpression<S, Q, U, B, D>
    where
        U: ValueKind<
                DirectiveBool<B> = T::DirectiveBool<B>,
                DirectivePreventDestroy<B> = T::DirectivePreventDestroy<B>,
            >,
    {
        let Self {
            location,
            header,
            target,
            iterable: _,
            binding,
            template_resource,
            deferred_effect_id: _,
        } = self;
        DeferredForExpression::from_template_resource(
            location,
            header,
            target,
            iterable,
            binding,
            template_resource.map_resource(|resource| {
                let directives = crate::resource::convert_directives(resource.directives.clone());
                resource.with_value_stage(attributes, directives)
            }),
        )
    }

    fn from_template_resource(
        location: DiagnosticLocation,
        header: String,
        target: DeferredForTarget<B>,
        iterable: Value<P, B>,
        binding: ForBinding,
        template_resource: DeferredForTemplateResource<S, T, B, D>,
    ) -> Self {
        let template_resource = template_resource.into_materialized_for_target(&target);
        let deferred_effect_id = deferred_effect_id(&target, &template_resource);
        Self {
            location,
            header,
            target,
            iterable,
            binding,
            template_resource,
            deferred_effect_id,
        }
    }

    fn resolve_ignore_changes(
        mut self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<DeferredForExpression<S, P, T, B, ()>, crate::resource::ResolvedResourceError> {
        self.template_resource.resolve_ignore_changes(registry)?;
        let Self {
            location,
            header,
            target,
            iterable,
            binding,
            template_resource,
            deferred_effect_id: _,
        } = self;
        Ok(DeferredForExpression::from_template_resource(
            location,
            header,
            target,
            iterable,
            binding,
            template_resource.map_resource(|resource| resource.with_dependency_phase(())),
        ))
    }

    pub fn location(&self) -> &DiagnosticLocation {
        &self.location
    }

    pub fn file(&self) -> Option<&str> {
        self.location.display_file()
    }

    pub fn line(&self) -> usize {
        self.location.line()
    }

    pub fn target(&self) -> &DeferredForTarget<B> {
        &self.target
    }

    pub fn resource_type(&self) -> &str {
        self.template_resource.display_type()
    }

    pub fn attributes(&self) -> &IndexMap<String, Value<T, B>> {
        self.template_resource.attributes()
    }

    pub fn template_resource_id(&self) -> &ResourceId {
        self.template_resource.id()
    }

    pub fn template_resource(&self) -> &DeferredForTemplateResource<S, T, B, D> {
        &self.template_resource
    }

    pub fn template_resource_binding(&self) -> Option<&str> {
        self.template_resource.binding()
    }

    pub fn deferred_effect_id(&self) -> &ResolvedResourceId {
        &self.deferred_effect_id
    }

    /// Preserve the v36 scheduler-id spelling only at the wire boundary.
    /// Runtime resource identity remains the distinct template identity;
    /// dependency lookup uses the phase-typed target binding.
    pub(crate) fn deferred_effect_wire_id(&self) -> ResourceId {
        // v36 encoded a bound loop's scheduling spelling in the id field.
        // This compatibility-only ID is serialized immediately, never used as
        // a runtime resource identity or a binding-phase conversion.
        ResourceId::with_provider_identity(
            self.template_resource.provider(),
            self.template_resource.resource_type(),
            ResourceIdentity::new(self.target.scheduler_key()),
            self.template_resource
                .provider_instance()
                .map(str::to_owned),
        )
    }

    pub fn site(&self) -> DeferredForSite<'_, P, B> {
        DeferredForSite {
            file: self.file(),
            line: self.line(),
            header: &self.header,
            binding: &self.binding,
            target: &self.target,
            iterable: &self.iterable,
            iterable_location: self
                .location
                .iterable
                .elements()
                .get(super::elements::ElementKind::Iterable),
            checks_scope: true,
        }
    }
}

impl<S, P: ValueKind, T: ValueKind, B: BindingAddress> DeferredForExpression<S, P, T, B> {
    pub fn new(
        file: Option<String>,
        line: usize,
        header: String,
        target: DeferredForTarget<B>,
        iterable: Value<P, B>,
        binding: ForBinding,
        template_resource: Resource<S, T, B>,
    ) -> Self {
        Self::from_template_resource(
            DiagnosticLocation::new(file, line),
            header,
            target,
            iterable,
            binding,
            DeferredForTemplateResource::new(template_resource),
        )
    }

    pub(crate) fn template_attributes_mut(&mut self) -> &mut IndexMap<String, Value<T, B>> {
        self.template_resource.attributes_mut()
    }

    #[cfg(test)]
    pub(crate) fn template_directives_mut(&mut self) -> &mut Directives<B, T> {
        self.template_resource.directives_mut()
    }

    pub(crate) fn into_compiled(
        self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<DeferredForExpression<S, P, T, B, ()>, crate::resource::ResolvedResourceError> {
        self.resolve_ignore_changes(registry)
    }
}

pub type CompiledDeferredForExpression<S = ModuleSource, P = NoPlaceholder, T = LoopSlot> =
    DeferredForExpression<S, P, T, AbsoluteBindingAddress, ()>;

/// Typed parser-side body of a deferred `for` expression.
///
/// Every grammar-supported body kind is retained until module expansion has
/// substituted caller arguments. Only the resource arm can cross the final
/// resolution seam into [`DeferredForExpression`].
#[derive(Debug, Clone)]
pub enum DeferredForBody<P: ValueKind = ParserPlaceholder, B: BindingAddress = RelativeBindingName>
{
    Resource(Box<DeferredForTemplateResource<ModuleSource, P, B>>),
    Read(Box<DataSource<ModuleSource, P, B>>),
    ModuleCall(ModuleCall<P, B>),
}

impl<P: ValueKind, B: BindingAddress> DeferredForBody<P, B> {
    pub(crate) fn resource(resource: Resource<ModuleSource, P, B>) -> Self {
        Self::Resource(Box::new(DeferredForTemplateResource::new(resource)))
    }

    fn into_materialized_for_target(self, target: &DeferredForTarget<B>) -> Self {
        match self {
            Self::Resource(resource) => {
                Self::Resource(Box::new((*resource).into_materialized_for_target(target)))
            }
            Self::Read(_) | Self::ModuleCall(_) => self,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedDeferredForIterableState {
    Deferred,
    AddressPending(crate::resource::ForAddressDefer),
    DependsOnEnclosingModuleArgument { value_keys_pending: bool },
    UndefinedIdentifier { name: String },
}

impl ParsedDeferredForIterableState {
    pub(crate) fn value_keys_pending(&self) -> bool {
        match self {
            Self::AddressPending(pending) => pending.element().is_some(),
            Self::DependsOnEnclosingModuleArgument { value_keys_pending } => *value_keys_pending,
            Self::Deferred | Self::UndefinedIdentifier { .. } => false,
        }
    }

    pub(crate) fn checks_scope(&self) -> bool {
        match self {
            Self::Deferred | Self::AddressPending(_) => true,
            Self::DependsOnEnclosingModuleArgument { .. } | Self::UndefinedIdentifier { .. } => {
                false
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum DeferredForResourceExpressionError {
    Admission {
        file: Option<String>,
        error: Box<super::Located<ParseError>>,
    },
    UndefinedIterable(ParseError),
    Unsupported {
        file: Option<String>,
        error: Box<super::Located<ParseError>>,
    },
}

/// Parser-side typestate for a deferred `for` expression.
///
/// ```compile_fail
/// use carina_core::parser::ParsedDeferredForExpression;
/// fn mutate_file(expression: &mut ParsedDeferredForExpression) {
///     expression.file = Some("unrelated.crn".into());
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ParsedDeferredForExpression<
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    location: DiagnosticLocation,
    pub span: SourceSpan,
    pub header: super::AuthoredExpressionText,
    pub(crate) target: DeferredForTarget<B>,
    pub iterable: Value<P, B>,
    pub(crate) iterable_state: ParsedDeferredForIterableState,
    pub binding: ForBinding,
    pub(crate) body: DeferredForBody<P, B>,
}

/// Read-only exhaustive projection used by the module binding-phase seam.
pub(crate) struct ParsedDeferredForParts<'a, P: ValueKind, B: BindingAddress> {
    pub location: &'a DiagnosticLocation,
    pub span: SourceSpan,
    pub header: &'a super::AuthoredExpressionText,
    pub target: &'a DeferredForTarget<B>,
    pub iterable: &'a Value<P, B>,
    pub iterable_state: &'a ParsedDeferredForIterableState,
    pub binding: &'a ForBinding,
    pub body: &'a DeferredForBody<P, B>,
}

impl<P: ValueKind, B: BindingAddress> ParsedDeferredForExpression<P, B> {
    pub(crate) fn parts(&self) -> ParsedDeferredForParts<'_, P, B> {
        let Self {
            location,
            span,
            header,
            target,
            iterable,
            iterable_state,
            binding,
            body,
        } = self;
        ParsedDeferredForParts {
            location,
            span: *span,
            header,
            target,
            iterable,
            iterable_state,
            binding,
            body,
        }
    }

    pub(crate) fn new(
        site: (
            Option<String>,
            usize,
            SourceSpan,
            super::AuthoredExpressionText,
        ),
        target: DeferredForTarget<B>,
        iterable: Value<P, B>,
        iterable_state: ParsedDeferredForIterableState,
        binding: ForBinding,
        body: DeferredForBody<P, B>,
    ) -> Self {
        let (file, line, span, header) = site;
        Self::from_location(
            (DiagnosticLocation::new(file, line), span, header),
            target,
            iterable,
            iterable_state,
            binding,
            body,
        )
    }

    pub(crate) fn from_location(
        site: (
            DiagnosticLocation,
            SourceSpan,
            super::AuthoredExpressionText,
        ),
        target: DeferredForTarget<B>,
        iterable: Value<P, B>,
        iterable_state: ParsedDeferredForIterableState,
        binding: ForBinding,
        body: DeferredForBody<P, B>,
    ) -> Self {
        let (location, span, header) = site;
        let body = body.into_materialized_for_target(&target);
        Self {
            location,
            span,
            header,
            target,
            iterable,
            iterable_state,
            binding,
            body,
        }
    }

    pub(in crate::parser) fn record_iterable_location(
        &mut self,
        location: super::DeclarationLocation,
        declaration: super::DeclarationProvenance,
    ) {
        self.location.iterable = declaration;
        self.location.iterable.set_iterable(location);
    }

    pub fn location(&self) -> &DiagnosticLocation {
        &self.location
    }

    pub fn file(&self) -> Option<&str> {
        self.location.display_file()
    }

    pub fn line(&self) -> usize {
        self.location.line()
    }

    /// Called once by the loader after parsing, before any module rebuilds.
    pub(crate) fn record_source_location(&mut self, source: &Path, project_root: &Path) {
        assert!(
            self.location.source_file().is_none(),
            "deferred diagnostic source was already recorded"
        );
        let iterable = self.location.iterable.clone();
        self.location = DiagnosticLocation::from_source(source, project_root, self.line());
        self.location.iterable = iterable;
    }

    pub fn target(&self) -> &DeferredForTarget<B> {
        &self.target
    }

    pub fn body(&self) -> &DeferredForBody<P, B> {
        &self.body
    }

    #[cfg(test)]
    pub(crate) fn into_body(self) -> DeferredForBody<P, B> {
        self.body
    }

    pub(crate) fn template_attributes_mut(&mut self) -> Option<&mut IndexMap<String, Value<P, B>>> {
        match &mut self.body {
            DeferredForBody::Resource(resource) => Some(resource.attributes_mut()),
            DeferredForBody::Read(_) | DeferredForBody::ModuleCall(_) => None,
        }
    }

    pub(crate) fn template_loop_provenance_mut(
        &mut self,
    ) -> Option<&mut crate::resource::LoopProvenance> {
        match &mut self.body {
            DeferredForBody::Resource(resource) => Some(resource.loop_provenance_mut()),
            DeferredForBody::Read(_) | DeferredForBody::ModuleCall(_) => None,
        }
    }

    pub(crate) fn set_loop_display_file(&mut self, file: &str) {
        self.target.set_loop_display_file(file);
    }

    pub(crate) fn set_loop_binding_scope(
        &mut self,
        binding_scope: std::sync::Arc<std::collections::BTreeSet<String>>,
    ) {
        self.target.set_loop_binding_scope(binding_scope);
    }

    pub fn root_bindings(&self) -> std::collections::BTreeSet<B> {
        self.site().root_bindings()
    }

    pub fn site(&self) -> DeferredForSite<'_, P, B> {
        DeferredForSite {
            file: self.file(),
            line: self.line(),
            header: &self.header,
            binding: &self.binding,
            target: &self.target,
            iterable: &self.iterable,
            iterable_location: self
                .location
                .iterable
                .elements()
                .get(super::elements::ElementKind::Iterable),
            checks_scope: self.iterable_state.checks_scope(),
        }
    }

    pub(crate) fn undefined_iterable_error(&self, known_bindings: &[String]) -> Option<ParseError> {
        let ParsedDeferredForIterableState::UndefinedIdentifier { name } = &self.iterable_state
        else {
            return None;
        };
        let error = ParseError::undefined_deferred_iterable(
            name.clone(),
            self.line(),
            known_bindings.to_vec(),
            self.span,
        );
        Some(match self.location.source_file() {
            Some(path) => error.in_file(path),
            None => error,
        })
    }
}

impl<B: BindingAddress> ParsedDeferredForExpression<ParserPlaceholder, B> {
    pub(crate) fn expand_admitted_children(
        &self,
        members: Vec<crate::resource::AdmittedForMember<ParserPlaceholder, B>>,
    ) -> Vec<Resource<ModuleSource, ParserPlaceholder, B>> {
        let DeferredForBody::Resource(template) = &self.body else {
            unreachable!("only resource templates admit module-argument children")
        };
        members
            .iter()
            .map(|member| {
                let address = member.address();
                let item = member.value();
                let index = member.index();
                let key = member.key();
                let substitute = |value: Value<ParserPlaceholder, B>| {
                    let value = value
                        .try_map_placeholder(&mut |placeholder| {
                            Ok::<_, crate::resource::SecretInPublicPosition>(match placeholder {
                                ParserPlaceholder::Loop(LoopSlot::Value) => item.clone(),
                                ParserPlaceholder::Loop(LoopSlot::Index) => Value::Concrete(
                                    ConcreteValue::Int(index.expect("indexed binding")),
                                ),
                                ParserPlaceholder::Loop(LoopSlot::Key) => {
                                    Value::Concrete(ConcreteValue::String(
                                        key.expect("map binding").to_owned().into(),
                                    ))
                                }
                                other => Value::Deferred(DeferredValue::Placeholder(other)),
                            })
                        })
                        .expect("loop placeholder substitution preserves public values");
                    Ok::<_, std::convert::Infallible>(crate::resource::Substituted::new(
                        value.canonicalize(),
                        crate::resource::ArgumentValueOrigin::Explicit,
                    ))
                };
                let mut resource = template.instantiate_bound(address);
                crate::resource::retain_deferred_iterable_dependencies(
                    &mut resource.dependencies,
                    self.root_bindings(),
                    self.site().iterable_location,
                );
                for value in resource.attributes.values_mut() {
                    *value = substitute(value.clone())
                        .unwrap_or_else(|never| match never {})
                        .into_parts()
                        .0;
                }
                resource.directives = resource
                    .directives
                    .try_map_expressions(|_, expression| expression.try_substitute(substitute))
                    .unwrap_or_else(|never| match never {});
                resource.authored_slots.synchronize(&resource.attributes);
                resource
            })
            .collect()
    }

    pub(crate) fn into_resource_expression(
        self,
        known_bindings: &[String],
    ) -> Result<
        DeferredForExpression<ModuleSource, ParserPlaceholder, ParserPlaceholder, B>,
        DeferredForResourceExpressionError,
    > {
        if let Some(error) = self.undefined_iterable_error(known_bindings) {
            return Err(DeferredForResourceExpressionError::UndefinedIterable(error));
        }
        let Self {
            location,
            span,
            header,
            target,
            iterable,
            iterable_state,
            binding,
            body,
        } = self;
        debug_assert!(matches!(
            iterable_state,
            ParsedDeferredForIterableState::Deferred
                | ParsedDeferredForIterableState::AddressPending(_)
                | ParsedDeferredForIterableState::DependsOnEnclosingModuleArgument { .. }
        ));
        let value_keys_pending = iterable_state.value_keys_pending();
        let classification = iterable
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification());
        let iterable_resolution = if matches!(
            iterable_state,
            ParsedDeferredForIterableState::DependsOnEnclosingModuleArgument { .. }
        ) || super::functions::contains_module_argument(&iterable)
        {
            DeferredForIterableResolution::DependsOnEnclosingModuleArgument
        } else {
            match &iterable {
                Value::Concrete(_)
                    if matches!(
                        &classification,
                        Ok(crate::resource::knowledge::Classification::Known(_))
                    ) =>
                {
                    DeferredForIterableResolution::ConcreteAfterModuleArgumentSubstitution
                }
                Value::Concrete(_) | Value::Deferred(_) => {
                    DeferredForIterableResolution::StillDeferred
                }
                crate::resource::Value::Reference(never)
                | crate::resource::Value::Conversion(never) => match *never {},
            }
        };
        let authored = || {
            location
                .iterable
                .elements()
                .get(super::elements::ElementKind::Iterable)
                .expect("deferred iterable retains source location")
        };
        let admission_error = |error: ParseError| DeferredForResourceExpressionError::Admission {
            file: location
                .source_file()
                .map(|file| file.display().to_string()),
            error: Box::new(error.into_element_at(authored())),
        };
        let classification =
            if let (DeferredForTarget::Bound(bound), ForBinding::Simple(_)) = (&target, &binding) {
                let classification = classification.map_err(|error| {
                    admission_error(ParseError::from_resolution(error.into(), location.line()))
                })?;
                match crate::resource::admit_bound_for_addresses(
                    &binding,
                    bound,
                    crate::resource::knowledge::ClassifiedRef::from(&classification),
                    crate::resource::ForAddressMoment::Validation,
                ) {
                    Ok(
                        crate::resource::ForAddressAdmission::Admitted(_)
                        | crate::resource::ForAddressAdmission::Defer(_),
                    )
                    | Err(crate::resource::ForAdmissionFailure::Shape(_)) => {}
                    Ok(crate::resource::ForAddressAdmission::Reject(error)) => {
                        return Err(admission_error(ParseError::for_key(error, authored())));
                    }
                    Err(error @ crate::resource::ForAdmissionFailure::Knowledge(_)) => {
                        return Err(admission_error(ParseError::for_admission_failure(
                            error,
                            authored(),
                        )));
                    }
                }
                Some(classification)
            } else {
                classification.ok()
            };
        let phase_detail = classification
            .as_ref()
            .and_then(|classification| {
                crate::validation::validate_module_iteration_shape(classification).err()
            })
            .map(|error| error.to_string());
        let template_resource = match body {
            DeferredForBody::Resource(resource) => *resource,
            DeferredForBody::Read(data_source) => {
                return Err(DeferredForResourceExpressionError::Unsupported {
                    file: location
                        .source_file()
                        .map(|file| file.display().to_string()),
                    error: Box::new(super::Located::new(
                        location
                            .iterable
                            .location()
                            .expect("deferred for expression must retain parser provenance")
                            .clone(),
                        ParseError::Leaf(ParseErrorLeaf::DeferredForBodyUnsupported(Box::new(
                            DeferredForBodyUnsupportedError {
                                line: location.line(),
                                header,
                                body: DeferredForBodyKind::Read {
                                    resource_type: data_source.id.display_type(),
                                },
                                span,
                                iterable_resolution,
                                phase_detail,
                                value_keys_pending,
                            },
                        ))),
                    )),
                });
            }
            DeferredForBody::ModuleCall(call) => {
                return Err(DeferredForResourceExpressionError::Unsupported {
                    file: location
                        .source_file()
                        .map(|file| file.display().to_string()),
                    error: Box::new(super::Located::new(
                        location
                            .iterable
                            .location()
                            .expect("deferred for expression must retain parser provenance")
                            .clone(),
                        ParseError::Leaf(ParseErrorLeaf::DeferredForBodyUnsupported(Box::new(
                            DeferredForBodyUnsupportedError {
                                line: location.line(),
                                header,
                                body: DeferredForBodyKind::ModuleCall {
                                    name: call.module_name,
                                },
                                span,
                                iterable_resolution,
                                phase_detail,
                                value_keys_pending,
                            },
                        ))),
                    )),
                });
            }
        };
        Ok(DeferredForExpression::from_template_resource(
            location,
            header.to_string(),
            target,
            iterable,
            binding,
            template_resource,
        ))
    }
}

impl<P: ValueKind> ParsedDeferredForExpression<P, RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> ParsedDeferredForExpression<P, AbsoluteBindingAddress> {
        let Self {
            location,
            span,
            header,
            target,
            iterable,
            iterable_state,
            binding,
            body,
        } = self;
        ParsedDeferredForExpression {
            location,
            span,
            header,
            target: match target {
                DeferredForTarget::Bound(target) => {
                    DeferredForTarget::Bound(target.map_bindings(resolve))
                }
                DeferredForTarget::Unbound { template } => DeferredForTarget::Unbound { template },
            },
            iterable: iterable.resolve_bindings(resolve),
            iterable_state,
            binding,
            body: match body {
                DeferredForBody::Resource(resource) => DeferredForBody::Resource(Box::new(
                    (*resource).map_resource(|resource| resource.resolve_bindings(resolve)),
                )),
                DeferredForBody::Read(data_source) => {
                    DeferredForBody::Read(Box::new(data_source.resolve_bindings(resolve)))
                }
                DeferredForBody::ModuleCall(call) => {
                    DeferredForBody::ModuleCall(call.resolve_bindings(resolve))
                }
            },
        }
    }
}

impl<P: ValueKind> ParsedDeferredForExpression<P, AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            location: _location,
            span: _span,
            header: _header,
            target,
            iterable,
            iterable_state: _iterable_state,
            binding: _binding,
            body,
        } = self;
        match target {
            DeferredForTarget::Bound(bound) => {
                *bound = bound.clone().map_bindings(&mut |binding| map(&binding));
            }
            DeferredForTarget::Unbound { template } => template.map_absolute_bindings(map),
        }
        iterable.map_absolute_bindings(map);
        match body {
            DeferredForBody::Resource(resource) => {
                resource.resource.map_absolute_bindings(map);
                materialize_template_address(target, &mut resource.resource);
            }
            DeferredForBody::Read(data_source) => data_source.map_absolute_bindings(map),
            DeferredForBody::ModuleCall(call) => call.map_absolute_bindings(map),
        }
    }
}

impl<P: ValueKind, T: ValueKind> DeferredForExpression<ModuleSource, P, T, AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            location: _location,
            header: _header,
            target,
            iterable,
            binding: _binding,
            template_resource,
            deferred_effect_id,
        } = self;
        match target {
            DeferredForTarget::Bound(bound) => {
                *bound = bound.clone().map_bindings(&mut |binding| map(&binding));
            }
            DeferredForTarget::Unbound { template } => template.map_absolute_bindings(map),
        }
        iterable.map_absolute_bindings(map);
        template_resource.resource.map_absolute_bindings(map);
        materialize_template_address(target, &mut template_resource.resource);
        *deferred_effect_id = self::deferred_effect_id(target, template_resource);
    }
}

/// Phase-neutral, read-only metadata for a deferred `for` expression.
#[derive(Debug, Clone, Copy)]
pub struct DeferredForSite<
    'a,
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    pub file: Option<&'a str>,
    pub line: usize,
    pub header: &'a str,
    pub binding: &'a ForBinding,
    pub target: &'a DeferredForTarget<B>,
    pub iterable: &'a Value<P, B>,
    pub(crate) iterable_location: Option<&'a super::DeclarationLocation>,
    pub(crate) checks_scope: bool,
}

impl<P: ValueKind, B: BindingAddress> DeferredForSite<'_, P, B> {
    pub fn root_bindings(&self) -> std::collections::BTreeSet<B> {
        self.iterable.root_bindings()
    }
}

pub type SavedDeferredForExpression =
    DeferredForExpression<SavedModuleSource, NoPlaceholder, LoopSlot, AbsoluteBindingAddress, ()>;
pub type ExpandedDeferredForExpression =
    DeferredForExpression<ModuleSource, NoPlaceholder, LoopSlot, AbsoluteBindingAddress>;

/// Saved dependency metadata lives in the payload's dependency template.
/// Keep its phase distinct while retaining the compiled unit wire format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchemaUnresolvedDependencies;

impl serde::Serialize for SchemaUnresolvedDependencies {
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        serde::Serialize::serialize(&(), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for SchemaUnresolvedDependencies {
    fn deserialize<De: serde::Deserializer<'de>>(deserializer: De) -> Result<Self, De::Error> {
        <() as serde::Deserialize>::deserialize(deserializer).map(|()| Self)
    }
}

/// A saved template awaiting fingerprint-checked provider schemas.
///
/// Saved templates cannot re-enter dependency compilation:
///
/// ```compile_fail,E0308
/// use carina_core::{parser::SchemaUnresolvedDeferredForExpression,
///     resolved_graph::ExpandedBindingIndex, schema::SchemaRegistry};
/// fn recompile(saved: &SchemaUnresolvedDeferredForExpression,
///     graph: &ExpandedBindingIndex, schemas: &SchemaRegistry) {
///     graph.compile_deferred_for(saved.clone(), schemas);
/// }
/// ```
///
/// Their dependency metadata cannot be read as an empty unexpanded set:
///
/// ```compile_fail,E0599
/// use carina_core::parser::SchemaUnresolvedDeferredForExpression;
/// fn dependencies(saved: &SchemaUnresolvedDeferredForExpression) {
///     saved.template_resource().dependency_bindings();
/// }
/// ```
pub type SchemaUnresolvedDeferredForExpression<
    S = SavedModuleSource,
    P = NoPlaceholder,
    T = LoopSlot,
    B = AbsoluteBindingAddress,
> = DeferredForExpression<S, P, T, B, SchemaUnresolvedDependencies>;

impl<S, P: ValueKind, T: ValueKind, B: BindingAddress>
    SchemaUnresolvedDeferredForExpression<S, P, T, B>
{
    pub fn resolve_with_schemas(
        self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<DeferredForExpression<S, P, T, B, ()>, crate::resource::ResolvedResourceError> {
        self.resolve_ignore_changes(registry)
    }

    pub(crate) fn require_no_authored_ignore_changes<E: serde::de::Error>(&self) -> Result<(), E> {
        if self
            .template_resource
            .directives()
            .ignore_changes
            .is_empty()
        {
            Ok(())
        } else {
            Err(E::custom("ignore_changes requires schema resolution"))
        }
    }
}

impl<S, P: ValueKind, T: ValueKind, B: BindingAddress> From<DeferredForExpression<S, P, T, B, ()>>
    for SchemaUnresolvedDeferredForExpression<S, P, T, B>
{
    fn from(expression: DeferredForExpression<S, P, T, B, ()>) -> Self {
        let DeferredForExpression {
            location,
            header,
            target,
            iterable,
            binding,
            template_resource,
            deferred_effect_id: _,
        } = expression;
        Self::from_template_resource(
            location,
            header,
            target,
            iterable,
            binding,
            template_resource.map_resource(|resource| {
                resource.with_dependency_phase(SchemaUnresolvedDependencies)
            }),
        )
    }
}

impl<P: ValueKind, T: ValueKind, D>
    From<DeferredForExpression<ModuleSource, P, T, AbsoluteBindingAddress, D>>
    for DeferredForExpression<SavedModuleSource, P, T, AbsoluteBindingAddress, D>
{
    fn from(
        expression: DeferredForExpression<ModuleSource, P, T, AbsoluteBindingAddress, D>,
    ) -> Self {
        let DeferredForExpression {
            location,
            header,
            target,
            iterable,
            binding,
            mut template_resource,
            deferred_effect_id: _,
        } = expression;
        if let Some(root) = location.source_root() {
            T::make_directive_sources_relative(template_resource.directives_mut(), &root);
        }
        Self::from_template_resource(
            location.into_saved(),
            header,
            target,
            iterable,
            binding,
            template_resource
                .map_resource(Resource::<SavedModuleSource, T, AbsoluteBindingAddress, D>::from),
        )
    }
}

/// Saved deferred templates are the one resource-shaped payload allowed to
/// retain a pending identity: the identity is assigned only after the iterable
/// materializes. Keep that exception local to this field so ordinary resource
/// and state serialization continues to reject process-local pending tokens.
mod deferred_template_resource_serde {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::collections::HashSet;

    #[derive(Serialize)]
    struct ResourceIdRef<'a> {
        provider: &'a str,
        resource_type: &'a str,
        identity: Option<&'a ResourceIdentity>,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_instance: &'a Option<String>,
    }

    #[derive(Serialize)]
    #[serde(bound(
        serialize = "S: Serialize, T: ValueKind + Serialize, B: BindingAddress + Serialize, D: Serialize, Directives<B, T>: Serialize"
    ))]
    struct ResourceRef<'a, S, T: ValueKind, B: BindingAddress, D> {
        id: ResourceIdRef<'a>,
        attributes: &'a IndexMap<String, Value<T, B>>,
        directives: &'a Directives<B, T>,
        prefixes: &'a std::collections::BTreeMap<String, String>,
        binding: &'a Option<B>,
        dependencies: &'a D,
        module_source: &'a Option<S>,
        #[serde(skip_serializing_if = "crate::resource::DefaultTagKeys::is_empty")]
        default_tag_keys: &'a crate::resource::DefaultTagKeys,
        #[serde(skip_serializing_if = "crate::resource::LoopProvenance::is_empty")]
        loop_provenance: &'a crate::resource::LoopProvenance,
    }

    pub(super) struct SerializableResource<'a, S, T: ValueKind, B: BindingAddress, D>(
        pub(super) &'a Resource<S, T, B, D>,
    );

    impl<S, T, B, D> serde::Serialize for SerializableResource<'_, S, T, B, D>
    where
        S: Serialize,
        T: ValueKind + Serialize,
        B: BindingAddress + Serialize,
        D: Serialize,
        Directives<B, T>: Serialize,
    {
        fn serialize<Ser>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error>
        where
            Ser: serde::Serializer,
        {
            let resource = self.0;
            ResourceRef {
                id: ResourceIdRef {
                    provider: &resource.id.provider,
                    resource_type: &resource.id.resource_type,
                    identity: resource.id.identity(),
                    provider_instance: &resource.id.provider_instance,
                },
                attributes: &resource.attributes,
                directives: &resource.directives,
                prefixes: &resource.prefixes,
                binding: &resource.binding,
                dependencies: &resource.dependencies,
                module_source: &resource.module_source,
                default_tag_keys: &resource.default_tag_keys,
                loop_provenance: &resource.loop_provenance,
            }
            .serialize(serializer)
        }
    }

    #[derive(Deserialize)]
    struct ResourceIdWire {
        provider: String,
        resource_type: String,
        #[serde(default, deserialize_with = "deserialize_present_option")]
        identity: Option<Option<ResourceIdentity>>,
        #[serde(default, deserialize_with = "deserialize_present_option")]
        name: Option<Option<ResourceIdentity>>,
        #[serde(default)]
        provider_instance: Option<String>,
    }

    fn deserialize_present_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }

    #[derive(Deserialize)]
    #[serde(bound(
        deserialize = "S: Deserialize<'de>, T: ValueKind + Deserialize<'de>, B: BindingAddress + Deserialize<'de>, D: Deserialize<'de> + Default, Directives<B, T>: Deserialize<'de>"
    ))]
    struct ResourceWire<S, T: ValueKind, B: BindingAddress, D> {
        id: ResourceIdWire,
        attributes: IndexMap<String, Value<T, B>>,
        #[serde(default)]
        directives: Directives<B, T>,
        #[serde(default)]
        prefixes: std::collections::BTreeMap<String, String>,
        #[serde(default)]
        binding: Option<B>,
        #[serde(default)]
        dependencies: D,
        #[serde(default)]
        module_source: Option<S>,
        #[serde(default)]
        default_tag_keys: crate::resource::DefaultTagKeys,
        #[serde(default)]
        loop_provenance: crate::resource::LoopProvenance,
    }

    pub(super) struct DeserializableResource<S, T: ValueKind, B: BindingAddress, D> {
        pub(super) resource: Resource<S, T, B, D>,
        pub(super) legacy_null_name: bool,
    }

    impl<'de, S, T, B, D> serde::Deserialize<'de> for DeserializableResource<S, T, B, D>
    where
        S: Deserialize<'de>,
        T: ValueKind + Deserialize<'de>,
        B: BindingAddress + Deserialize<'de>,
        D: Deserialize<'de> + Default,
        Directives<B, T>: Deserialize<'de>,
    {
        fn deserialize<De>(deserializer: De) -> Result<Self, De::Error>
        where
            De: serde::Deserializer<'de>,
        {
            let ResourceWire {
                id:
                    ResourceIdWire {
                        provider,
                        resource_type,
                        identity,
                        name,
                        provider_instance,
                    },
                attributes,
                directives,
                prefixes,
                binding,
                dependencies,
                module_source,
                default_tag_keys,
                loop_provenance,
            } = ResourceWire::deserialize(deserializer)?;
            let legacy_null_name = matches!(&name, Some(None));
            let identity = match (identity, name) {
                (Some(_), Some(_)) => {
                    return Err(serde::de::Error::custom(
                        "deferred template resource id cannot contain both `identity` and legacy `name`",
                    ));
                }
                (Some(identity), None) | (None, Some(identity)) => identity,
                (None, None) => None,
            };
            let id = match identity {
                Some(identity) => ResourceId::with_provider_identity(
                    provider,
                    resource_type,
                    identity,
                    provider_instance,
                ),
                None => {
                    ResourceId::pending_with_provider(provider, resource_type, provider_instance)
                }
            };
            Ok(Self {
                resource: Resource {
                    id,
                    attributes,
                    directives,
                    resolved_ignore_changes: Default::default(),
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
                legacy_null_name,
            })
        }
    }
}

impl<S, P, T, B, D> serde::Serialize for DeferredForExpression<S, P, T, B, D>
where
    S: serde::Serialize,
    P: ValueKind + serde::Serialize,
    T: ValueKind + serde::Serialize,
    B: BindingAddress + serde::Serialize,
    D: serde::Serialize,
    Directives<B, T>: serde::Serialize,
{
    fn serialize<Ser>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error>
    where
        Ser: serde::Serializer,
    {
        #[derive(serde::Serialize)]
        #[serde(bound(
            serialize = "S: serde::Serialize, P: ValueKind + serde::Serialize, T: ValueKind + serde::Serialize, B: BindingAddress + serde::Serialize, D: serde::Serialize, Directives<B, T>: serde::Serialize"
        ))]
        struct WireRef<'a, S, P: ValueKind, T: ValueKind, B: BindingAddress, D> {
            file: Option<&'a str>,
            line: usize,
            header: &'a str,
            resource_type: &'a str,
            target: &'a DeferredForTarget<B>,
            iterable: &'a Value<P, B>,
            binding: &'a ForBinding,
            template_resource:
                deferred_template_resource_serde::SerializableResource<'a, S, T, B, D>,
        }

        serde::Serialize::serialize(
            &WireRef {
                file: self
                    .file()
                    .filter(|file| std::path::Path::new(file).is_relative()),
                line: self.line(),
                header: &self.header,
                resource_type: self.resource_type(),
                target: &self.target,
                iterable: &self.iterable,
                binding: &self.binding,
                template_resource: deferred_template_resource_serde::SerializableResource(
                    self.template_resource.as_resource(),
                ),
            },
            serializer,
        )
    }
}

impl<'de, S, P, T, B> serde::Deserialize<'de> for DeferredForExpression<S, P, T, B, ()>
where
    S: serde::de::DeserializeOwned,
    P: ValueKind + serde::de::DeserializeOwned,
    T: ValueKind + serde::de::DeserializeOwned,
    B: BindingAddress + serde::de::DeserializeOwned,
    Directives<B, T>: serde::Deserialize<'de>,
{
    fn deserialize<De>(deserializer: De) -> Result<Self, De::Error>
    where
        De: serde::Deserializer<'de>,
    {
        let unresolved =
            SchemaUnresolvedDeferredForExpression::<S, P, T, B>::deserialize(deserializer)?;
        unresolved.require_no_authored_ignore_changes::<De::Error>()?;
        unresolved
            .resolve_with_schemas(&crate::schema::SchemaRegistry::new())
            .map_err(serde::de::Error::custom)
    }
}

impl<'de, S, P, T, B> serde::Deserialize<'de> for SchemaUnresolvedDeferredForExpression<S, P, T, B>
where
    S: serde::de::DeserializeOwned,
    P: ValueKind + serde::de::DeserializeOwned,
    T: ValueKind + serde::de::DeserializeOwned,
    B: BindingAddress + serde::de::DeserializeOwned,
    Directives<B, T>: serde::Deserialize<'de>,
{
    fn deserialize<De: serde::Deserializer<'de>>(deserializer: De) -> Result<Self, De::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[serde(bound(
            deserialize = "S: serde::Deserialize<'de>, P: ValueKind + serde::Deserialize<'de>, T: ValueKind + serde::Deserialize<'de>, B: BindingAddress + serde::Deserialize<'de>, Directives<B, T>: serde::Deserialize<'de>"
        ))]
        struct Wire<S, P: ValueKind, T: ValueKind, B: BindingAddress> {
            #[serde(deserialize_with = "deserialize_relative_diagnostic_file")]
            file: Option<String>,
            line: usize,
            header: String,
            resource_type: String,
            target: DeferredForTarget<B>,
            iterable: Value<P, B>,
            binding: ForBinding,
            template_resource: deferred_template_resource_serde::DeserializableResource<
                S,
                T,
                B,
                SchemaUnresolvedDependencies,
            >,
        }

        let wire: Wire<S, P, T, B> = serde::Deserialize::deserialize(deserializer)?;
        let deferred_template_resource_serde::DeserializableResource {
            resource: template_resource,
            legacy_null_name,
        } = wire.template_resource;
        let template_resource_type = template_resource.id.display_type();
        if wire.resource_type != template_resource_type {
            return Err(serde::de::Error::custom(format!(
                "Invalid saved plan: deferred template resource provider/type `{template_resource_type}` does not match deferred expression resource_type `{}`",
                wire.resource_type,
            )));
        }
        match &wire.target {
            DeferredForTarget::Bound(target) => {
                let expected = target.template_address();
                if !legacy_null_name
                    && !template_resource
                        .id
                        .identity()
                        .is_some_and(|identity| expected.matches_resource_identity(identity))
                {
                    return Err(serde::de::Error::custom(format!(
                        "Invalid saved plan: deferred template resource identity does not match bound deferred target `{}`",
                        target.binding()
                    )));
                }
                if template_resource.binding.as_ref() != Some(expected.binding_address()) {
                    return Err(serde::de::Error::custom(format!(
                        "Invalid saved plan: deferred template resource binding does not match bound deferred target `{}`",
                        target.binding()
                    )));
                }
            }
            DeferredForTarget::Unbound {
                template: _template,
            } => {
                if template_resource.id.identity().is_some() {
                    return Err(serde::de::Error::custom(
                        "Invalid saved plan: deferred template resource identity for an unbound deferred target must be pending",
                    ));
                }
                if template_resource.binding.is_some() {
                    return Err(serde::de::Error::custom(
                        "Invalid saved plan: deferred template resource binding for an unbound deferred target must be absent",
                    ));
                }
            }
        }

        let template_resource = DeferredForTemplateResource::new(template_resource);
        Ok(DeferredForExpression::from_template_resource(
            DiagnosticLocation::new(wire.file, wire.line),
            wire.header,
            wire.target,
            wire.iterable,
            wire.binding,
            template_resource,
        ))
    }
}

fn deserialize_relative_diagnostic_file<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let file = <Option<String> as serde::Deserialize>::deserialize(deserializer)?;
    if file
        .as_deref()
        .is_some_and(|file| std::path::Path::new(file).is_absolute())
    {
        return Err(serde::de::Error::custom(
            "deferred-for diagnostic file must be relative",
        ));
    }
    Ok(file)
}

impl<S, P: ValueKind, T: ValueKind, B: BindingAddress, D> DeferredForExpression<S, P, T, B, D> {
    /// Every binding that can affect the iterable, including references in a
    /// coalesce fallback.
    pub fn root_bindings(&self) -> std::collections::BTreeSet<B> {
        self.site().root_bindings()
    }

    /// Every direct reference spelling that may contribute the iterable.
    pub fn reference_candidates(&self) -> std::collections::BTreeSet<String> {
        let mut candidates = std::collections::BTreeSet::new();
        self.iterable
            .visit_resource_refs_for_diagnostics(&mut |reference, _| {
                candidates.insert(reference.diagnostic_path().to_dot_string());
            });
        self.iterable
            .visit_binding_refs_for_diagnostics(&mut |reference| {
                candidates.insert(reference.diagnostic_path().to_dot_string());
            });
        candidates
    }

    /// Compact description of the binding roots that must become available.
    pub fn binding_description(&self) -> String {
        let mut roots = std::collections::BTreeSet::new();
        self.iterable
            .visit_resource_refs_for_diagnostics(&mut |reference, _| {
                roots.insert(reference.binding_path().to_dot_string());
            });
        self.iterable
            .visit_binding_refs_for_diagnostics(&mut |reference| {
                roots.insert(reference.diagnostic_path().to_dot_string());
            });
        if roots.is_empty() {
            crate::value::format_value(&self.iterable)
        } else {
            roots.into_iter().collect::<Vec<_>>().join(", ")
        }
    }
}

impl<S, B: BindingAddress> DeferredForExpression<S, ParserPlaceholder, ParserPlaceholder, B> {
    fn into_expanded(
        self,
        schemas: &crate::schema::SchemaRegistry,
        report: &super::retained::ExpressionReport<B>,
        _context: &super::ProviderContext,
    ) -> Result<DeferredForExpression<S, NoPlaceholder, LoopSlot, B>, crate::resource::ExpansionError>
    {
        let element_type = match self.site().iterable_location {
            Some(location) => directive_element_type(
                report
                    .for_resource(self.template_resource_id())?
                    .expression(location)?,
            ),
            // Runtime/saved template constructors have no authored iterable;
            // their directives carry the previously checked loop-slot types.
            None => None,
        };
        let Self {
            location,
            header,
            target,
            iterable,
            binding,
            template_resource,
            deferred_effect_id: _,
        } = self;
        let template_resource = template_resource.try_map_resource(|resource| {
            resource.into_loop_template(schemas, element_type.as_ref())
        })?;
        Ok(DeferredForExpression::from_template_resource(
            location,
            header,
            target,
            iterable.into_expanded()?,
            binding,
            template_resource,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected {expected_kind} iterable, got {got_kind}")]
pub struct ShapeMismatch {
    expected_kind: &'static str,
    got_kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeferredForExpansionError {
    #[error(transparent)]
    ForKey(#[from] crate::resource::ForKeyError),
    #[error(transparent)]
    UnavailableSecret(#[from] crate::resource::UnavailableSecretError),
    #[error(transparent)]
    ShapeMismatch(#[from] ShapeMismatch),
    #[error(transparent)]
    Directives(#[from] crate::resource::DirectiveResolutionErrors),
    #[error("deferred-for binding `{binding}` at line {line}, attribute `{attribute}`: {message}")]
    ValueAccess {
        binding: String,
        line: usize,
        attribute: String,
        message: String,
    },
    #[error("deferred-for iterable `{expression}` at line {line}: {message}")]
    Resolution {
        line: usize,
        expression: String,
        message: String,
    },
    #[error("deferred-for iterable `{expression}` at line {line}: {error}")]
    Knowledge {
        line: usize,
        expression: String,
        error: Box<crate::resource::knowledge::KnowledgeDiagnostic>,
    },
    #[error("deferred-for iterable `{expression}` at line {line}: {error}")]
    Evaluation {
        line: usize,
        expression: String,
        error: Box<crate::resolver::ResolutionError>,
    },
}

impl DeferredForExpansionError {
    pub(crate) fn admission_failure<B: BindingAddress>(
        line: usize,
        expression: String,
        error: crate::resource::ForAdmissionFailure<B>,
    ) -> Self {
        match error {
            crate::resource::ForAdmissionFailure::Shape(error) => Self::ShapeMismatch(error),
            crate::resource::ForAdmissionFailure::Knowledge(error) => {
                Self::resolution(line, expression, error.into())
            }
        }
    }

    pub(crate) fn resolution(
        line: usize,
        expression: String,
        error: crate::resolver::ResolutionError,
    ) -> Self {
        match error {
            crate::resolver::ResolutionError::UnavailableSecret(error) => {
                Self::UnavailableSecret(error)
            }
            crate::resolver::ResolutionError::Message(message) => Self::Resolution {
                line,
                expression,
                message,
            },
            crate::resolver::ResolutionError::Knowledge(error) => Self::Knowledge {
                line,
                expression,
                error,
            },
            error @ (crate::resolver::ResolutionError::SecretInPublicPosition(_)
            | crate::resolver::ResolutionError::ProviderFunction(_)
            | crate::resolver::ResolutionError::CollectionPayload(_)
            | crate::resolver::ResolutionError::MissingUpstreamExport { .. }
            | crate::resolver::ResolutionError::MissingManagedAttribute { .. }
            | crate::resolver::ResolutionError::ReferenceCycle { .. }
            | crate::resolver::ResolutionError::DeferredForExpansion(_)
            | crate::resolver::ResolutionError::Context { .. }
            | crate::resolver::ResolutionError::AdmissionConstraints(_)) => Self::Evaluation {
                line,
                expression,
                error: Box::new(error),
            },
            error @ crate::resolver::ResolutionError::InsideSecret { .. } => Self::Resolution {
                line,
                expression,
                message: error.to_string(),
            },
        }
    }
}

#[derive(Debug)]
pub(crate) struct PlaceholderAccessError {
    line: usize,
    message: String,
    /// A missing field/key reached directly through an access chain. A
    /// surrounding coalesce may consume this as `Absent`; errors nested in a
    /// collection, interpolation, or function argument are not the absence of
    /// that enclosing expression.
    absence: Option<crate::resource::knowledge::AbsenceWitness>,
}

impl std::fmt::Display for PlaceholderAccessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

fn nested_placeholder_error(mut error: PlaceholderAccessError) -> PlaceholderAccessError {
    error.absence = None;
    error
}

impl ShapeMismatch {
    pub(crate) fn new(expected_kind: &'static str, got_kind: &'static str) -> Self {
        Self {
            expected_kind,
            got_kind,
        }
    }

    pub fn expected_kind(&self) -> &'static str {
        self.expected_kind
    }

    pub fn got_kind(&self) -> &'static str {
        self.got_kind
    }
}

/// Origin of a resource yielded by [`File::iter_all_resources`].
///
/// `Direct` means the resource was declared at top-level and its iterable
/// (if any) resolved at parse time. `Deferred` carries the phase-specific
/// loop expression: parser files expose [`ParsedDeferredForExpression`], and
/// module-resolved files expose [`DeferredForExpression`].
#[derive(Debug)]
pub enum ResourceContext<
    'a,
    S: 'a = ModuleSource,
    P: ValueKind + 'a = NoPlaceholder,
    T: ValueKind + 'a = P,
    D = ResolvedDeferredForPhase<P, T, AbsoluteBindingAddress>,
    B: BindingAddress + 'a = AbsoluteBindingAddress,
> where
    D: DeferredForPhaseTraversal<P, T, B> + 'a,
{
    Direct,
    Deferred(D::DeferredRef<'a, S>),
}

/// A resource yielded by [`File::iter_all_resources`], discriminated by
/// its typestate arm.
///
/// Part of the carina#3181 resource typestate split. The top-level arms borrow
/// from [`File::resources`], [`File::compositions`], and
/// [`File::data_sources`]. The deferred arm borrows the managed-resource
/// template and the phase-specific loop expression.
///
/// Read-only consumers use the `id`, `attributes`, and `binding` passthroughs;
/// callers that branch on the kind match the enum arm directly.
#[derive(Debug)]
pub enum ResourceRef<
    'a,
    S: 'a = ModuleSource,
    P: ValueKind + 'a = NoPlaceholder,
    T: ValueKind + 'a = P,
    D = ResolvedDeferredForPhase<P, T, AbsoluteBindingAddress>,
    B: BindingAddress + 'a = AbsoluteBindingAddress,
    R: 'a = crate::resource::UnexpandedDependencyFields<B>,
> where
    D: DeferredForPhaseTraversal<P, T, B> + 'a,
{
    /// A top-level resource.
    Resource(&'a Resource<S, P, B, R>),
    /// A top-level composition (module-expansion synthetic node).
    LiveComposition(&'a LiveComposition<P, B>),
    /// A top-level data source (`read`-keyword resource).
    DataSource(&'a DataSource<S, P, B, R>),
    /// The template body of a deferred `for` expression — always a
    /// resource (`for` bodies never carry `read` / composition).
    Deferred {
        resource: &'a DeferredForTemplateResource<S, T, B>,
        deferred: D::DeferredRef<'a, S>,
    },
}

/// Mutable counterpart of [`ResourceRef`] used by whole-file resource
/// transformations.
#[derive(Debug)]
pub enum ResourceMut<
    'a,
    P: ValueKind = NoPlaceholder,
    T: ValueKind = P,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    Resource(&'a mut Resource<ModuleSource, P, B>),
    LiveComposition(&'a mut LiveComposition<P, B>),
    DataSource(&'a mut DataSource<ModuleSource, P, B>),
    Deferred {
        id: &'a ResourceId,
        attributes: &'a mut IndexMap<String, Value<T, B>>,
        declaration: &'a mut super::DeclarationProvenance,
        authored_slots: &'a mut super::retained::AuthoredSlots<B>,
    },
}

/// A concrete top-level declaration. Unlike [`ResourceRef`], this type has no
/// deferred-template arm, so consumers of [`File::iter_top_level_resources`]
/// cannot encode an impossible fallback or panic.
#[derive(Debug, Clone, Copy)]
pub enum TopLevelResourceRef<
    'a,
    S = ModuleSource,
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    Resource(&'a Resource<S, P, B>),
    LiveComposition(&'a LiveComposition<P, B>),
    DataSource(&'a DataSource<S, P, B>),
}

impl<'a, S, P: ValueKind, B: BindingAddress> TopLevelResourceRef<'a, S, P, B> {
    pub fn id(&self) -> &'a ResourceId {
        match self {
            Self::Resource(resource) => &resource.id,
            Self::LiveComposition(composition) => &composition.id,
            Self::DataSource(data_source) => &data_source.id,
        }
    }

    pub fn binding(&self) -> Option<&'a str> {
        match self {
            Self::Resource(resource) => resource.binding.as_ref().map(BindingAddress::as_str),
            Self::LiveComposition(composition) => {
                composition.binding.as_ref().map(BindingAddress::as_str)
            }
            Self::DataSource(data_source) => {
                data_source.binding.as_ref().map(BindingAddress::as_str)
            }
        }
    }

    pub fn binding_address(&self) -> Option<&'a B> {
        match self {
            Self::Resource(resource) => resource.binding.as_ref(),
            Self::LiveComposition(composition) => composition.binding.as_ref(),
            Self::DataSource(data_source) => data_source.binding.as_ref(),
        }
    }

    pub fn dependency_bindings(&self) -> &'a std::collections::BTreeSet<B> {
        match self {
            Self::Resource(resource) => &resource.dependencies.value_bindings,
            Self::LiveComposition(composition) => &composition.dependency_bindings,
            Self::DataSource(data_source) => &data_source.dependencies.value_bindings,
        }
    }

    pub fn directives(&self) -> Option<&'a Directives<B, P>> {
        match self {
            Self::Resource(resource) => Some(&resource.directives),
            Self::LiveComposition(_) => None,
            Self::DataSource(data_source) => Some(&data_source.directives),
        }
    }

    pub fn quoted_string_attrs(&self) -> &'a HashSet<String> {
        match self {
            Self::Resource(resource) => &resource.quoted_string_attrs,
            Self::LiveComposition(composition) => &composition.quoted_string_attrs,
            Self::DataSource(data_source) => &data_source.quoted_string_attrs,
        }
    }

    pub fn attributes(&self) -> std::borrow::Cow<'a, IndexMap<String, Value<P, B>>> {
        match self {
            Self::Resource(resource) => std::borrow::Cow::Borrowed(&resource.attributes),
            Self::LiveComposition(composition) => std::borrow::Cow::Owned(
                composition
                    .signature
                    .attributes
                    .iter()
                    .filter_map(|(name, attribute)| {
                        attribute.value().map(|value| (name.clone(), value))
                    })
                    .collect(),
            ),
            Self::DataSource(data_source) => std::borrow::Cow::Borrowed(&data_source.attributes),
        }
    }

    pub fn resolved_attributes(&self) -> HashMap<String, Value<P, B>> {
        crate::resource::attrs_to_hashmap(&self.attributes())
    }
}

impl<S, P, T, D, B> Copy for ResourceContext<'_, S, P, T, D, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
    D: DeferredForPhaseTraversal<P, T, B>,
{
}

impl<S, P, T, D, B> Clone for ResourceContext<'_, S, P, T, D, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
    D: DeferredForPhaseTraversal<P, T, B>,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<S, P, T, D, B, R> Copy for ResourceRef<'_, S, P, T, D, B, R>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
    D: DeferredForPhaseTraversal<P, T, B>,
{
}

impl<S, P, T, D, B, R> Clone for ResourceRef<'_, S, P, T, D, B, R>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
    D: DeferredForPhaseTraversal<P, T, B>,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, S, P, T, D, B, R> ResourceRef<'a, S, P, T, D, B, R>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
    D: DeferredForPhaseTraversal<P, T, B>,
{
    /// Stable identifier of this resource.
    pub fn id(&self) -> &'a ResourceId {
        match self {
            ResourceRef::Resource(r) => &r.id,
            ResourceRef::LiveComposition(v) => &v.id,
            ResourceRef::DataSource(d) => &d.id,
            ResourceRef::Deferred {
                resource,
                deferred: _deferred,
            } => resource.id(),
        }
    }

    /// `let` binding name if any.
    pub fn binding(&self) -> Option<&'a str> {
        match self {
            ResourceRef::Resource(r) => r.binding.as_ref().map(BindingAddress::as_str),
            ResourceRef::LiveComposition(v) => v.binding.as_ref().map(BindingAddress::as_str),
            ResourceRef::DataSource(d) => d.binding.as_ref().map(BindingAddress::as_str),
            ResourceRef::Deferred {
                resource,
                deferred: _deferred,
            } => resource.binding_address().map(BindingAddress::as_str),
        }
    }

    /// Typed `let` binding address, preserving the file's binding phase.
    pub(crate) fn binding_address(&self) -> Option<&'a B> {
        match self {
            ResourceRef::Resource(resource) => resource.binding.as_ref(),
            ResourceRef::LiveComposition(composition) => composition.binding.as_ref(),
            ResourceRef::DataSource(data_source) => data_source.binding.as_ref(),
            ResourceRef::Deferred {
                resource,
                deferred: _deferred,
            } => resource.binding_address(),
        }
    }

    /// Parser-level set of attributes written as quoted string literals.
    pub fn quoted_string_attrs(&self) -> &'a HashSet<String> {
        match self {
            ResourceRef::Resource(r) => &r.quoted_string_attrs,
            ResourceRef::LiveComposition(v) => &v.quoted_string_attrs,
            ResourceRef::DataSource(d) => &d.quoted_string_attrs,
            ResourceRef::Deferred {
                resource,
                deferred: _deferred,
            } => resource.quoted_string_attrs(),
        }
    }

    /// The [`ResourceContext`] an old `iter_all_resources` caller would
    /// have seen — `Deferred` for a for-expression template, `Direct`
    /// otherwise.
    pub fn context(&self) -> ResourceContext<'a, S, P, T, D, B> {
        match self {
            ResourceRef::Deferred {
                resource: _resource,
                deferred,
            } => ResourceContext::Deferred(*deferred),
            ResourceRef::Resource(_)
            | ResourceRef::LiveComposition(_)
            | ResourceRef::DataSource(_) => ResourceContext::Direct,
        }
    }
}

impl<'a, S, P, D, B, R> ResourceRef<'a, S, P, P, D, B, R>
where
    P: ValueKind,
    B: BindingAddress,
    D: DeferredForPhaseTraversal<P, P, B>,
{
    /// Lifecycle settings are available when resource and template phases agree.
    pub fn directives(&self) -> Option<&'a Directives<B, P>> {
        match self {
            ResourceRef::Resource(resource) => Some(&resource.directives),
            ResourceRef::LiveComposition(_) => None,
            ResourceRef::DataSource(source) => Some(&source.directives),
            ResourceRef::Deferred {
                resource,
                deferred: _deferred,
            } => Some(resource.directives()),
        }
    }

    /// Source-order preserving attribute map as `Value`s.
    ///
    /// Returned as a [`Cow`](std::borrow::Cow) because
    /// [`LiveComposition`] stores its attributes typed as
    /// [`LiveCompositionAttribute`](crate::resource::LiveCompositionAttribute)
    /// since #3294, and must materialize a `Value`-typed view on
    /// demand. The other three variants return a borrowed reference.
    pub fn attributes(&self) -> std::borrow::Cow<'a, IndexMap<String, Value<P, B>>> {
        match self {
            ResourceRef::Resource(r) => std::borrow::Cow::Borrowed(&r.attributes),
            ResourceRef::LiveComposition(v) => std::borrow::Cow::Owned(
                v.signature
                    .attributes
                    .iter()
                    .filter_map(|(k, attr)| attr.value().map(|value| (k.clone(), value)))
                    .collect(),
            ),
            ResourceRef::DataSource(d) => std::borrow::Cow::Borrowed(&d.attributes),
            ResourceRef::Deferred { resource, .. } => {
                std::borrow::Cow::Borrowed(resource.attributes())
            }
        }
    }

    /// Attributes projected to a `HashMap<String, Value>` — the
    /// lookup-shaped view consumed by schema validation.
    pub fn resolved_attributes(&self) -> HashMap<String, Value<P, B>> {
        crate::resource::attrs_to_hashmap(&self.attributes())
    }
}

impl<'a, S: 'a, P: ValueKind, T: ValueKind, D, B: BindingAddress> ResourceRef<'a, S, P, T, D, B>
where
    D: DeferredForPhaseTraversal<P, T, B>,
{
    /// Binding names this resource depends on (via `ResourceRef` /
    /// `BindingRef` values in its attribute tree).
    ///
    /// Mirrors the field formerly exposed by
    /// `ResourceLike::dependency_bindings`; #3308 lifts this accessor
    /// onto `ResourceRef` so the trait can retire.
    pub fn dependency_bindings(&self) -> &'a std::collections::BTreeSet<B> {
        match self {
            ResourceRef::Resource(r) => &r.dependencies.value_bindings,
            ResourceRef::LiveComposition(v) => &v.dependency_bindings,
            ResourceRef::DataSource(d) => &d.dependencies.value_bindings,
            ResourceRef::Deferred {
                resource,
                deferred: _deferred,
            } => resource.dependency_bindings(),
        }
    }

    pub fn explicit_dependencies(&self) -> Option<&'a super::UnexpandedDependencies<B>> {
        match self {
            Self::Resource(resource) => Some(&resource.dependencies.depends_on),
            Self::DataSource(data_source) => Some(&data_source.dependencies.depends_on),
            Self::LiveComposition(_) => None,
            Self::Deferred { resource, .. } => Some(&resource.dependencies().depends_on),
        }
    }
}

/// Resource type path for typed references (e.g., aws.vpc, aws.security_group)
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourceTypePath {
    /// Provider name (e.g., "aws")
    pub provider: String,
    /// Resource type (e.g., "vpc", "security_group")
    pub resource_type: String,
}

impl ResourceTypePath {
    pub fn new(provider: impl Into<String>, resource_type: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            resource_type: resource_type.into(),
        }
    }

    /// Parse from a dot-separated string (e.g., "aws.vpc" or "aws.security_group")
    pub fn parse(s: &str) -> Option<Self> {
        let parts: Vec<&str> = s.split('.').collect();
        if parts.len() >= 2 {
            Some(Self {
                provider: parts[0].to_string(),
                resource_type: parts[1..].join("."),
            })
        } else {
            None
        }
    }
}

impl std::fmt::Display for ResourceTypePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.provider, self.resource_type)
    }
}

/// Type expression for arguments/attributes parameters
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TypeExpr {
    String,
    Bool,
    Int,
    Float,
    /// Time duration. Surface form: `<integer><unit>` literal (`75min`,
    /// `1h`, `30s`); internal form: `Value::Concrete(ConcreteValue::Duration(std::time::Duration))`.
    Duration,
    /// A built-in refinement admitted by the core declaration registry.
    Simple(super::BuiltinTypeName),
    /// Nominal identity with no scalar-kind evidence because provider schemas
    /// are not loaded. Only provider type resolution can construct its payload.
    /// Identified types still use the directional identity relation; checks
    /// requiring a scalar kind defer with `ProvidersNotLoaded`.
    UnloadedSchemaType(super::UnloadedSchemaType),
    List(Box<TypeExpr>),
    Map(Box<TypeExpr>),
    /// Reference to a resource type (e.g., aws.vpc)
    Ref(ResourceTypePath),
    /// Dotted type path produced by the parser before provider schemas
    /// have been loaded enough to classify it as a resource ref or
    /// provider custom type.
    DottedUnresolved(ResourceTypePath),
    /// Provider-defined schema type (e.g., awscc.ec2.VpcId, awscc.ec2.SubnetId).
    ///
    /// The opaque witness retains resolved scalar constraints, including the
    /// conjunction of every owner declaration for authored annotations. Exact
    /// schema projections retain only their source declaration. Owners and semantic
    /// identity remain distinct: AWSCC can own a type in the shared `aws`
    /// identity namespace.
    SchemaType {
        owned: super::ResolvedSchemaType,
    },
    /// Structural record type: `struct { name: type, ... }`.
    ///
    /// Field order matches source order and participates in `PartialEq` —
    /// two struct types with the same fields in different order are not
    /// equal. A `Value::Concrete(ConcreteValue::Map)` satisfies a struct type when every field
    /// name appears as a key with a value that matches the field's type,
    /// with no extra keys.
    Struct {
        fields: Vec<(String, TypeExpr)>,
    },
    /// Singleton string literal type: `'dev'` accepts only the value
    /// `Value::Concrete(ConcreteValue::String("dev"))` (carina-rs/carina#2611). Composes with
    /// [`TypeExpr::Union`] to produce closed-set string types like
    /// `'dev' | 'prod'`, and with [`TypeExpr::List`] / `Map` to nest
    /// (`list('dev' | 'prod')`).
    StringLiteral(String),
    /// Union of two or more types: `T1 | T2 | ...`. A value matches
    /// the union if it matches at least one member type. Today the
    /// only grammar-reachable shape is unions of [`TypeExpr::StringLiteral`]
    /// — `'dev' | 'prod'` — but the AST shape stays general so future
    /// additions (`String | Int`, nullable types via `T | none`) drop
    /// in without another structural change. See carina-rs/carina#2611.
    Union(Vec<TypeExpr>),
}

impl TypeExpr {
    /// Whether a resolved declaration proves a string scalar shape.
    /// Unloaded nominal evidence never supplies a scalar-kind proof.
    pub fn is_string_shaped(&self) -> bool {
        match self {
            Self::String | Self::DottedUnresolved(_) => true,
            Self::Simple(name) => {
                let declaration = name.declaration();
                matches!(
                    declaration.raw_shape(),
                    crate::schema::RawShape::String { .. }
                )
            }
            Self::SchemaType { owned } => {
                owned.scalar_kind() == crate::schema::RefinedScalarKind::String
            }
            Self::UnloadedSchemaType(_) => false,
            Self::Bool
            | Self::Int
            | Self::Float
            | Self::Duration
            | Self::List(_)
            | Self::Map(_)
            | Self::Ref(_)
            | Self::Struct { .. }
            | Self::StringLiteral(_)
            | Self::Union(_) => false,
        }
    }
}

impl std::fmt::Display for TypeExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeExpr::String => write!(f, "String"),
            TypeExpr::Bool => write!(f, "Bool"),
            TypeExpr::Int => write!(f, "Int"),
            TypeExpr::Float => write!(f, "Float"),
            TypeExpr::Duration => write!(f, "Duration"),
            TypeExpr::Simple(name) => write!(f, "{}", snake_to_pascal(name)),
            TypeExpr::UnloadedSchemaType(unloaded) => write!(f, "{}", unloaded.identity()),
            TypeExpr::List(inner) => write!(f, "list({})", inner),
            TypeExpr::Map(inner) => write!(f, "map({})", inner),
            TypeExpr::Ref(path) => write!(f, "{}", path),
            TypeExpr::DottedUnresolved(path) => write!(f, "{}", path),
            TypeExpr::SchemaType { owned } => f.write_str(&owned.authored_name()),
            TypeExpr::Struct { fields } => {
                if fields.is_empty() {
                    write!(f, "struct {{}}")
                } else {
                    write!(f, "struct {{ ")?;
                    for (i, (name, ty)) in fields.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{}: {}", name, ty)?;
                    }
                    write!(f, " }}")
                }
            }
            TypeExpr::StringLiteral(s) => f.write_str(&display_string_literal(s)),
            TypeExpr::Union(members) => {
                for (i, m) in members.iter().enumerate() {
                    if i > 0 {
                        write!(f, " | ")?;
                    }
                    write!(f, "{}", m)?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod type_expr_display_tests {
    use super::TypeExpr;

    #[test]
    fn string_literal_with_apostrophe_uses_canonical_quotes() {
        assert_eq!(
            TypeExpr::StringLiteral("it's".to_string()).to_string(),
            "\"it's\""
        );
    }
}

/// Argument parameter definition (in `arguments { ... }` block)
#[derive(Debug, Clone)]
pub struct ArgumentParameter<
    T = TypeExpr,
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    pub name: String,
    pub static_type: T,
    pub default: Option<crate::resource::PublicValue<P, B>>,
    /// Optional description (from block form)
    pub description: Option<String>,
    /// Optional validation blocks (from block form). Multiple blocks are allowed.
    pub validations: Vec<ValidationBlock<P, B>>,
}

pub type ConsumerArgumentParameter<B = RelativeBindingName> =
    ArgumentParameter<ConsumerStaticType, ParserPlaceholder, B>;

impl<T, B: BindingAddress> ArgumentParameter<T, ParserPlaceholder, B> {
    fn into_expanded(
        self,
    ) -> Result<ArgumentParameter<T, NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(ArgumentParameter {
            name: self.name,
            static_type: self.static_type,
            default: self
                .default
                .map(crate::resource::PublicValue::into_expanded)
                .transpose()?,
            description: self.description,
            validations: self
                .validations
                .into_iter()
                .map(ValidationBlock::into_expanded)
                .collect::<Result<_, _>>()?,
        })
    }
}

/// A validate block: `validation { condition = <expr> error_message = "..." }`
#[derive(Debug, Clone)]
pub struct ValidationBlock<P: ValueKind = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress>
{
    pub condition: ValidateExpr<P, B>,
    pub error_message: Option<String>,
    source: DeclarationSource,
}

impl<P: ValueKind, B: BindingAddress> ValidationBlock<P, B> {
    pub(crate) fn new_in_source(
        condition: ValidateExpr<P, B>,
        error_message: Option<String>,
        source_span: SourceSpan,
        source_location: super::DeclarationLocation,
    ) -> Self {
        Self {
            condition,
            error_message,
            source: DeclarationSource::authored(source_span, source_location),
        }
    }

    #[cfg(test)]
    pub(crate) fn dummy(condition: ValidateExpr<P, B>, error_message: Option<String>) -> Self {
        Self::new_in_source(
            condition,
            error_message,
            SourceSpan::dummy(),
            ModuleCallId::test_dummy_in("test.crn").location,
        )
    }

    pub fn source_span(&self) -> SourceSpan {
        self.source.span
    }

    pub fn source_file(&self) -> &std::path::Path {
        &self.source.file
    }

    pub(crate) fn condition_location(&self) -> &super::DeclarationLocation {
        &self.source.location
    }

    pub(crate) fn condition_for_module_if_audit(&self) -> &ValidateExpr<P, B> {
        let Self {
            condition,
            error_message: _error_message,
            source: _source,
        } = self;
        condition
    }
}

impl<B: BindingAddress> ValidationBlock<ParserPlaceholder, B> {
    fn into_expanded(
        self,
    ) -> Result<ValidationBlock<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(ValidationBlock {
            condition: self.condition.into_expanded()?,
            error_message: self.error_message,
            source: self.source,
        })
    }
}

// `CompareOp` lives in `expressions::validate_expr` (re-exported above).

/// Validate expression AST node
/// ```compile_fail,E0308
/// let _: carina_core::parser::ValidateExpr = carina_core::parser::ValidateExpr::Float(f64::NAN);
/// ```
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum ValidateExpr<P: ValueKind = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress> {
    /// Boolean literal
    Bool(bool),
    /// Integer literal
    Int(i64),
    /// Float literal
    Float(carina_provider_protocol::FiniteF64),
    /// Duration literal (`75min`, `1h`, `30s`).
    Duration(std::time::Duration),
    /// String literal
    String(super::ValidateStringLiteral),
    /// Variable reference (argument name)
    Var(String),
    /// Attribute/index access rooted at a module argument. The path remains
    /// explicit until module expansion knows whether the caller supplied a
    /// value or a structural handle.
    Access {
        argument: String,
        path: Vec<PathSegment>,
    },
    /// Module-expansion result for one argument operand. Retaining the
    /// authored argument name keeps diagnostics stable while the typed value
    /// (often a caller-side `ResourceRef`) resolves during plan/apply.
    BoundArgument {
        argument: String,
        /// Authored operand, including any postfix path, used for diagnostics.
        #[serde(default)]
        operand: String,
        value: Value<P, B>,
    },
    /// Binary Int arithmetic used by `require` and argument validation.
    IntegerArithmetic {
        lhs: Box<ValidateExpr<P, B>>,
        op: crate::integer_arithmetic::IntegerOp,
        rhs: Box<ValidateExpr<P, B>>,
        #[serde(
            skip,
            default = "crate::integer_arithmetic::IntegerOperatorSpan::synthetic"
        )]
        operator_span: crate::integer_arithmetic::IntegerOperatorSpan,
    },
    /// Comparison: lhs op rhs
    Compare {
        lhs: Box<ValidateExpr<P, B>>,
        op: CompareOp,
        rhs: Box<ValidateExpr<P, B>>,
    },
    /// Logical AND
    And(Box<ValidateExpr<P, B>>, Box<ValidateExpr<P, B>>),
    /// Logical OR
    Or(Box<ValidateExpr<P, B>>, Box<ValidateExpr<P, B>>),
    /// Logical NOT
    Not(Box<ValidateExpr<P, B>>),
    /// Function call (e.g., len(x))
    FunctionCall {
        name: String,
        args: Vec<ValidateExpr<P, B>>,
    },
    /// Null literal
    Null,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for ValidateExpr<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(left_value), Self::Bool(right_value)) => left_value == right_value,
            (Self::Int(left_value), Self::Int(right_value)) => left_value == right_value,
            (Self::Float(left_value), Self::Float(right_value)) => left_value == right_value,
            (Self::Duration(left_value), Self::Duration(right_value)) => left_value == right_value,
            (Self::String(left_value), Self::String(right_value)) => left_value == right_value,
            (Self::Var(left_name), Self::Var(right_name)) => left_name == right_name,
            (
                Self::Access {
                    argument: left_argument,
                    path: left_path,
                },
                Self::Access {
                    argument: right_argument,
                    path: right_path,
                },
            ) => left_argument == right_argument && left_path == right_path,
            (
                Self::BoundArgument {
                    argument: left_argument,
                    operand: left_operand,
                    value: left_value,
                },
                Self::BoundArgument {
                    argument: right_argument,
                    operand: right_operand,
                    value: right_value,
                },
            ) => {
                left_argument == right_argument
                    && left_operand == right_operand
                    && left_value.same_content(right_value)
            }
            (
                Self::IntegerArithmetic {
                    lhs: left_lhs,
                    op: left_op,
                    rhs: left_rhs,
                    operator_span: left_operator_span,
                },
                Self::IntegerArithmetic {
                    lhs: right_lhs,
                    op: right_op,
                    rhs: right_rhs,
                    operator_span: right_operator_span,
                },
            ) => {
                left_lhs.same_content(right_lhs)
                    && left_op == right_op
                    && left_rhs.same_content(right_rhs)
                    && left_operator_span == right_operator_span
            }
            (
                Self::Compare {
                    lhs: left_lhs,
                    op: left_op,
                    rhs: left_rhs,
                },
                Self::Compare {
                    lhs: right_lhs,
                    op: right_op,
                    rhs: right_rhs,
                },
            ) => {
                left_lhs.same_content(right_lhs)
                    && left_op == right_op
                    && left_rhs.same_content(right_rhs)
            }
            (Self::And(left_lhs, left_rhs), Self::And(right_lhs, right_rhs)) => {
                left_lhs.same_content(right_lhs) && left_rhs.same_content(right_rhs)
            }
            (Self::Or(left_lhs, left_rhs), Self::Or(right_lhs, right_rhs)) => {
                left_lhs.same_content(right_lhs) && left_rhs.same_content(right_rhs)
            }
            (Self::Not(left_value), Self::Not(right_value)) => left_value.same_content(right_value),
            (
                Self::FunctionCall {
                    name: left_name,
                    args: left_args,
                },
                Self::FunctionCall {
                    name: right_name,
                    args: right_args,
                },
            ) => left_name == right_name && left_args.same_content(right_args),
            (Self::Null, Self::Null) => true,
            (Self::Bool(_left_value), _right) => false,
            (Self::Int(_left_value), _right) => false,
            (Self::Float(_left_value), _right) => false,
            (Self::Duration(_left_value), _right) => false,
            (Self::String(_left_value), _right) => false,
            (Self::Var(_left_name), _right) => false,
            (
                Self::Access {
                    argument: _left_argument,
                    path: _left_path,
                },
                _right,
            ) => false,
            (
                Self::BoundArgument {
                    argument: _left_argument,
                    operand: _left_operand,
                    value: _left_value,
                },
                _right,
            ) => false,
            (
                Self::IntegerArithmetic {
                    lhs: _left_lhs,
                    op: _left_op,
                    rhs: _left_rhs,
                    operator_span: _left_operator_span,
                },
                _right,
            ) => false,
            (
                Self::Compare {
                    lhs: _left_lhs,
                    op: _left_op,
                    rhs: _left_rhs,
                },
                _right,
            ) => false,
            (Self::And(_left_lhs, _left_rhs), _right) => false,
            (Self::Or(_left_lhs, _left_rhs), _right) => false,
            (Self::Not(_left_value), _right) => false,
            (
                Self::FunctionCall {
                    name: _left_name,
                    args: _left_args,
                },
                _right,
            ) => false,
            (Self::Null, _right) => false,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for ValidateExpr<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let variant = |value: &Self| match value {
            Self::Bool(_kind_0) => 0,
            Self::Int(_kind_0) => 1,
            Self::Float(_kind_0) => 2,
            Self::Duration(_kind_0) => 3,
            Self::String(_kind_0) => 4,
            Self::Var(_kind_0) => 5,
            Self::Access {
                argument: _kind_argument,
                path: _kind_path,
            } => 6,
            Self::BoundArgument {
                argument: _kind_argument,
                operand: _kind_operand,
                value: _kind_value,
            } => 7,
            Self::IntegerArithmetic {
                lhs: _kind_lhs,
                op: _kind_op,
                rhs: _kind_rhs,
                operator_span: _kind_operator_span,
            } => 8,
            Self::Compare {
                lhs: _kind_lhs,
                op: _kind_op,
                rhs: _kind_rhs,
            } => 9,
            Self::And(_kind_0, _kind_1) => 10,
            Self::Or(_kind_0, _kind_1) => 11,
            Self::Not(_kind_0) => 12,
            Self::FunctionCall {
                name: _kind_name,
                args: _kind_args,
            } => 13,
            Self::Null => 14,
        };
        if variant(self) != variant(other) {
            return false;
        }
        match self {
            Self::Bool(left_0) => {
                let Self::Bool(right_0) = other else {
                    unreachable!("matching variants")
                };
                left_0 == right_0
            }
            Self::Int(left_0) => {
                let Self::Int(right_0) = other else {
                    unreachable!("matching variants")
                };
                left_0 == right_0
            }
            Self::Float(left_0) => {
                let Self::Float(right_0) = other else {
                    unreachable!("matching variants")
                };
                left_0 == right_0
            }
            Self::Duration(left_0) => {
                let Self::Duration(right_0) = other else {
                    unreachable!("matching variants")
                };
                left_0 == right_0
            }
            Self::String(left_0) => {
                let Self::String(right_0) = other else {
                    unreachable!("matching variants")
                };
                left_0 == right_0
            }
            Self::Var(left_0) => {
                let Self::Var(right_0) = other else {
                    unreachable!("matching variants")
                };
                left_0 == right_0
            }
            Self::Access {
                argument: left_argument,
                path: left_path,
            } => {
                let Self::Access {
                    argument: right_argument,
                    path: right_path,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_argument == right_argument && left_path == right_path
            }
            Self::BoundArgument {
                argument: left_argument,
                operand: left_operand,
                value: left_value,
            } => {
                let Self::BoundArgument {
                    argument: right_argument,
                    operand: right_operand,
                    value: right_value,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_argument == right_argument
                    && left_operand == right_operand
                    && crate::resource::DifferEq::differ_eq(left_value, right_value)
            }
            Self::IntegerArithmetic {
                lhs: left_lhs,
                op: left_op,
                rhs: left_rhs,
                operator_span: left_operator_span,
            } => {
                let Self::IntegerArithmetic {
                    lhs: right_lhs,
                    op: right_op,
                    rhs: right_rhs,
                    operator_span: right_operator_span,
                } = other
                else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_lhs, right_lhs)
                    && left_op == right_op
                    && crate::resource::DifferEq::differ_eq(left_rhs, right_rhs)
                    && left_operator_span == right_operator_span
            }
            Self::Compare {
                lhs: left_lhs,
                op: left_op,
                rhs: left_rhs,
            } => {
                let Self::Compare {
                    lhs: right_lhs,
                    op: right_op,
                    rhs: right_rhs,
                } = other
                else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_lhs, right_lhs)
                    && left_op == right_op
                    && crate::resource::DifferEq::differ_eq(left_rhs, right_rhs)
            }
            Self::And(left_0, left_1) => {
                let Self::And(right_0, right_1) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
                    && crate::resource::DifferEq::differ_eq(left_1, right_1)
            }
            Self::Or(left_0, left_1) => {
                let Self::Or(right_0, right_1) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
                    && crate::resource::DifferEq::differ_eq(left_1, right_1)
            }
            Self::Not(left_0) => {
                let Self::Not(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            Self::FunctionCall {
                name: left_name,
                args: left_args,
            } => {
                let Self::FunctionCall {
                    name: right_name,
                    args: right_args,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_name == right_name
                    && crate::resource::DifferEq::differ_eq(left_args, right_args)
            }
            Self::Null => {
                let Self::Null = other else {
                    unreachable!("matching variants")
                };
                true
            }
        }
    }
}

impl<B: BindingAddress> ValidateExpr<ParserPlaceholder, B> {
    pub(crate) fn collect_leftover_placeholders(
        &self,
        context: &LeftoverPlaceholderContext,
        policy: LeftoverPlaceholderPolicy,
        errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
    ) {
        match self {
            Self::BoundArgument {
                argument: _argument,
                operand: _operand,
                value,
            } => {
                value.collect_leftover_placeholders(context.clone(), policy, errors);
            }
            Self::IntegerArithmetic {
                lhs,
                op: _op,
                rhs,
                operator_span: _operator_span,
            } => {
                lhs.collect_leftover_placeholders(context, policy, errors);
                rhs.collect_leftover_placeholders(context, policy, errors);
            }
            Self::Compare { lhs, op: _op, rhs } => {
                lhs.collect_leftover_placeholders(context, policy, errors);
                rhs.collect_leftover_placeholders(context, policy, errors);
            }
            Self::And(lhs, rhs) | Self::Or(lhs, rhs) => {
                lhs.collect_leftover_placeholders(context, policy, errors);
                rhs.collect_leftover_placeholders(context, policy, errors);
            }
            Self::Not(value) => value.collect_leftover_placeholders(context, policy, errors),
            Self::FunctionCall { name: _name, args } => {
                for argument in args {
                    argument.collect_leftover_placeholders(context, policy, errors);
                }
            }
            Self::Bool(_value) => {}
            Self::Int(_value) => {}
            Self::Float(_value) => {}
            Self::Duration(_value) => {}
            Self::String(_value) => {}
            Self::Var(_name) => {}
            Self::Access {
                argument: _argument,
                path: _path,
            } => {}
            Self::Null => {}
        }
    }

    pub(crate) fn into_expanded(
        self,
    ) -> Result<ValidateExpr<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(match self {
            Self::Bool(value) => ValidateExpr::Bool(value),
            Self::Int(value) => ValidateExpr::Int(value),
            Self::Float(value) => ValidateExpr::Float(value),
            Self::Duration(value) => ValidateExpr::Duration(value),
            Self::String(value) => ValidateExpr::String(value),
            Self::Var(value) => ValidateExpr::Var(value),
            Self::Access { argument, path } => ValidateExpr::Access { argument, path },
            Self::BoundArgument {
                argument,
                operand,
                value,
            } => ValidateExpr::BoundArgument {
                argument,
                operand,
                value: value.into_expanded()?,
            },
            Self::IntegerArithmetic {
                lhs,
                op,
                rhs,
                operator_span,
            } => ValidateExpr::IntegerArithmetic {
                lhs: Box::new(lhs.into_expanded()?),
                op,
                rhs: Box::new(rhs.into_expanded()?),
                operator_span,
            },
            Self::Compare { lhs, op, rhs } => ValidateExpr::Compare {
                lhs: Box::new(lhs.into_expanded()?),
                op,
                rhs: Box::new(rhs.into_expanded()?),
            },
            Self::And(lhs, rhs) => ValidateExpr::And(
                Box::new(lhs.into_expanded()?),
                Box::new(rhs.into_expanded()?),
            ),
            Self::Or(lhs, rhs) => ValidateExpr::Or(
                Box::new(lhs.into_expanded()?),
                Box::new(rhs.into_expanded()?),
            ),
            Self::Not(value) => ValidateExpr::Not(Box::new(value.into_expanded()?)),
            Self::FunctionCall { name, args } => ValidateExpr::FunctionCall {
                name,
                args: args
                    .into_iter()
                    .map(ValidateExpr::into_expanded)
                    .collect::<Result<_, _>>()?,
            },
            Self::Null => ValidateExpr::Null,
        })
    }
}

impl<P: ValueKind> ValidateExpr<P, RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> ValidateExpr<P, AbsoluteBindingAddress> {
        match self {
            Self::Bool(value) => ValidateExpr::Bool(value),
            Self::Int(value) => ValidateExpr::Int(value),
            Self::Float(value) => ValidateExpr::Float(value),
            Self::Duration(value) => ValidateExpr::Duration(value),
            Self::String(value) => ValidateExpr::String(value),
            Self::Var(name) => ValidateExpr::Var(name),
            Self::Access { argument, path } => ValidateExpr::Access { argument, path },
            Self::BoundArgument {
                argument,
                operand,
                value,
            } => ValidateExpr::BoundArgument {
                argument,
                operand,
                value: value.resolve_bindings(resolve),
            },
            Self::IntegerArithmetic {
                lhs,
                op,
                rhs,
                operator_span,
            } => ValidateExpr::IntegerArithmetic {
                lhs: Box::new(lhs.resolve_bindings(resolve)),
                op,
                rhs: Box::new(rhs.resolve_bindings(resolve)),
                operator_span,
            },
            Self::Compare { lhs, op, rhs } => ValidateExpr::Compare {
                lhs: Box::new(lhs.resolve_bindings(resolve)),
                op,
                rhs: Box::new(rhs.resolve_bindings(resolve)),
            },
            Self::And(left, right) => ValidateExpr::And(
                Box::new(left.resolve_bindings(resolve)),
                Box::new(right.resolve_bindings(resolve)),
            ),
            Self::Or(left, right) => ValidateExpr::Or(
                Box::new(left.resolve_bindings(resolve)),
                Box::new(right.resolve_bindings(resolve)),
            ),
            Self::Not(value) => ValidateExpr::Not(Box::new(value.resolve_bindings(resolve))),
            Self::FunctionCall { name, args } => ValidateExpr::FunctionCall {
                name,
                args: args
                    .into_iter()
                    .map(|argument| argument.resolve_bindings(resolve))
                    .collect(),
            },
            Self::Null => ValidateExpr::Null,
        }
    }
}

impl<P: ValueKind> ValidateExpr<P, AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        match self {
            Self::Bool(_value) => {}
            Self::Int(_value) => {}
            Self::Float(_value) => {}
            Self::Duration(_value) => {}
            Self::String(_value) => {}
            Self::Var(_name) => {}
            Self::Access {
                argument: _argument,
                path: _path,
            } => {}
            Self::BoundArgument {
                argument: _argument,
                operand: _operand,
                value,
            } => value.map_absolute_bindings(map),
            Self::IntegerArithmetic {
                lhs,
                op: _op,
                rhs,
                operator_span: _operator_span,
            } => {
                lhs.map_absolute_bindings(map);
                rhs.map_absolute_bindings(map);
            }
            Self::Compare { lhs, op: _op, rhs } => {
                lhs.map_absolute_bindings(map);
                rhs.map_absolute_bindings(map);
            }
            Self::And(left, right) | Self::Or(left, right) => {
                left.map_absolute_bindings(map);
                right.map_absolute_bindings(map);
            }
            Self::Not(value) => value.map_absolute_bindings(map),
            Self::FunctionCall { name: _name, args } => {
                for argument in args {
                    argument.map_absolute_bindings(map);
                }
            }
            Self::Null => {}
        }
    }
}

/// A require block: `require <condition>, "error message"`
/// Used for cross-argument constraints at the module top level.
#[derive(Debug, Clone)]
pub struct RequireBlock<P: ValueKind = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress> {
    pub condition: ValidateExpr<P, B>,
    pub error_message: super::ValidateStringLiteral,
    source: DeclarationSource,
}

impl<P: ValueKind, B: BindingAddress> RequireBlock<P, B> {
    pub(crate) fn new_in_source(
        condition: ValidateExpr<P, B>,
        error_message: super::ValidateStringLiteral,
        source_span: SourceSpan,
        source_location: super::DeclarationLocation,
    ) -> Self {
        Self {
            condition,
            error_message,
            source: DeclarationSource::authored(source_span, source_location),
        }
    }

    #[cfg(test)]
    pub(crate) fn dummy(condition: ValidateExpr<P, B>, error_message: String) -> Self {
        Self::new_in_source(
            condition,
            serde_json::from_value(serde_json::json!(if error_message.contains('\'') {
                format!("\"{error_message}\"")
            } else {
                format!("'{error_message}'")
            }))
            .expect("fixture message is a parsed literal"),
            SourceSpan::dummy(),
            ModuleCallId::test_dummy_in("test.crn").location,
        )
    }

    pub fn source_span(&self) -> SourceSpan {
        self.source.span
    }

    pub fn source_file(&self) -> &std::path::Path {
        &self.source.file
    }

    pub(crate) fn condition_location(&self) -> &super::DeclarationLocation {
        &self.source.location
    }

    pub(crate) fn condition_for_module_if_audit(&self) -> &ValidateExpr<P, B> {
        let Self {
            condition,
            error_message: _error_message,
            source: _source,
        } = self;
        condition
    }
}

impl<B: BindingAddress> RequireBlock<ParserPlaceholder, B> {
    fn into_expanded(
        self,
    ) -> Result<RequireBlock<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(RequireBlock {
            condition: self.condition.into_expanded()?,
            error_message: self.error_message,
            source: self.source,
        })
    }
}

/// A module or state boundary preserves the distinction between values and
/// resource capabilities until expansion or state-boundary validation.
#[derive(Debug, Clone)]
pub enum BoundaryExpression<
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    Value(crate::resource::PublicValue<P, B>),
    Handle(UnexpandedResourceHandle<B>),
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for BoundaryExpression<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Value(left_value), Self::Value(right_value)) => {
                left_value.same_content(right_value)
            }
            (Self::Handle(left_handle), Self::Handle(right_handle)) => left_handle == right_handle,
            (Self::Value(_left_value), _right) => false,
            (Self::Handle(_left_handle), _right) => false,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for BoundaryExpression<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Value(left_0), Self::Value(right_0)) => {
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            (Self::Handle(left_0), Self::Handle(right_0)) => left_0 == right_0,
            (Self::Value(_left_0), Self::Handle(_right_0)) => false,
            (Self::Handle(_left_0), Self::Value(_right_0)) => false,
        }
    }
}

impl<P: ValueKind, B: BindingAddress> BoundaryExpression<P, B> {
    pub fn value(&self) -> Option<&Value<P, B>> {
        match self {
            Self::Value(value) => Some(value),
            Self::Handle(_) => None,
        }
    }
    pub fn handle(&self) -> Option<&UnexpandedResourceHandle<B>> {
        match self {
            Self::Handle(handle) => Some(handle),
            Self::Value(_) => None,
        }
    }
}
impl<P: ValueKind, B: BindingAddress> From<crate::resource::PublicValue<P, B>>
    for BoundaryExpression<P, B>
{
    fn from(value: crate::resource::PublicValue<P, B>) -> Self {
        Self::Value(value)
    }
}
impl<B: BindingAddress> BoundaryExpression<ParserPlaceholder, B> {
    fn into_expanded(
        self,
    ) -> Result<BoundaryExpression<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(match self {
            Self::Value(value) => BoundaryExpression::Value(value.into_expanded()?),
            Self::Handle(handle) => BoundaryExpression::Handle(handle),
        })
    }
    fn collect_leftover_placeholders(
        &self,
        context: LeftoverPlaceholderContext,
        policy: LeftoverPlaceholderPolicy,
        errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
    ) {
        if let Self::Value(value) = self {
            value.collect_leftover_placeholders(context, policy, errors);
        }
    }
}
impl<P: ValueKind> BoundaryExpression<P, RelativeBindingName> {
    fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> BoundaryExpression<P, AbsoluteBindingAddress> {
        match self {
            Self::Value(value) => BoundaryExpression::Value(value.resolve_bindings(resolve)),
            Self::Handle(handle) => BoundaryExpression::Handle(handle.resolve_bindings(resolve)),
        }
    }
}
impl<P: ValueKind> BoundaryExpression<P, AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        match self {
            Self::Value(value) => value.map_absolute_bindings(map),
            Self::Handle(handle) => handle.map_absolute_bindings(map),
        }
    }
}

/// Attribute parameter definition (in `attributes { ... }` block)
#[derive(Debug, Clone)]
pub struct AttributeParameter<
    T = TypeExpr,
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    pub name: String,
    pub static_type: Option<T>,
    pub value: Option<BoundaryExpression<P, B>>,
    source: DeclarationSource,
}

impl<P: ValueKind, B: BindingAddress> AttributeParameter<TypeExpr, P, B> {
    pub(crate) fn with_name_location(mut self, location: super::DeclarationLocation) -> Self {
        self.source.name_location = location;
        self
    }
    pub fn name_location(&self) -> &super::DeclarationLocation {
        &self.source.name_location
    }

    pub(crate) fn with_value_location(mut self, location: super::DeclarationLocation) -> Self {
        self.source.value_location = Some(location);
        self
    }
    pub fn value_location(&self) -> Option<&super::DeclarationLocation> {
        self.source.value_location.as_ref()
    }
    pub(crate) fn attach_judgement(&mut self, report: &super::retained::ExpressionReport<B>) {
        self.source.judgement = self
            .source
            .value_location
            .as_ref()
            .ok_or_else(|| super::retained::MissingEvidence::new("declaration value location"))
            .and_then(|location| report.expression(location))
            .cloned();
    }

    pub fn type_check_location(&self) -> &super::DeclarationLocation {
        &self.source.location
    }

    pub(crate) fn new_in_source(
        name: String,
        type_expr: Option<TypeExpr>,
        value: Option<BoundaryExpression<P, B>>,
        source_span: SourceSpan,
        source_location: super::DeclarationLocation,
    ) -> Self {
        Self {
            name,
            static_type: type_expr,
            value,
            source: DeclarationSource::authored(source_span, source_location),
        }
    }

    #[cfg(test)]
    pub(crate) fn dummy(
        name: String,
        type_expr: Option<TypeExpr>,
        value: Option<crate::resource::PublicValue<P, B>>,
    ) -> Self {
        let mut parameter = Self::new_in_source(
            name,
            type_expr,
            value.map(BoundaryExpression::Value),
            SourceSpan::dummy(),
            ModuleCallId::test_dummy_in("test.crn").location,
        );
        parameter.source.judgement = Ok(super::retained::value_dependent_judgement_for_test());
        parameter
    }

    pub fn source_span(&self) -> SourceSpan {
        self.source.span
    }

    pub fn source_file(&self) -> &std::path::Path {
        &self.source.file
    }
}

impl<T, P: ValueKind, B: BindingAddress> AttributeParameter<T, P, B> {
    pub fn judgement(
        &self,
    ) -> Result<&super::retained::JudgedExpr, &super::retained::MissingEvidence> {
        self.source.judgement.as_ref()
    }

    pub(crate) fn value_for_module_if_audit(&self) -> Option<&Value<P, B>> {
        let Self {
            name: _name,
            static_type: _static_type,
            value,
            source: _source,
        } = self;
        value.as_ref().and_then(BoundaryExpression::value)
    }

    pub(crate) fn map_type_expr<U>(self, map: impl FnOnce(T) -> U) -> AttributeParameter<U, P, B> {
        AttributeParameter {
            name: self.name,
            static_type: self.static_type.map(map),
            value: self.value,
            source: self.source,
        }
    }
}

impl<T, B: BindingAddress> AttributeParameter<T, ParserPlaceholder, B> {
    fn into_expanded(
        self,
    ) -> Result<AttributeParameter<T, NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        let name = self.name;
        Ok(AttributeParameter {
            name: name.clone(),
            static_type: self.static_type,
            value: self
                .value
                .map(BoundaryExpression::into_expanded)
                .transpose()
                .map_err(|error| error.in_attribute_default(name))?,
            source: self.source,
        })
    }
}

pub type ConsumerAttributeParameter<B = RelativeBindingName> =
    AttributeParameter<ConsumerStaticType, ParserPlaceholder, B>;

/// An export parameter in an `exports { }` block, as produced by the
/// parser before any inference runs.
///
/// `static_type` is optional here because the user may have
/// omitted the annotation. The loader then runs `apply_inference`
/// (#2360 stage 2) to resolve the effective type and emits
/// [`InferredExportParam`] downstream.
#[derive(Debug, Clone)]
pub struct ParsedExportParam<
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    pub name: String,
    pub static_type: Option<TypeExpr>,
    pub value: Option<BoundaryExpression<P, B>>,
    source: DeclarationSource,
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for ParsedExportParam<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            name: left_name,
            static_type: left_static_type,
            value: left_value,
            // Source locations and judgement metadata were excluded by PartialEq.
            source: _left_source,
        } = self;
        let Self {
            name: right_name,
            static_type: right_static_type,
            value: right_value,
            source: _right_source,
        } = other;
        left_name == right_name
            && left_static_type == right_static_type
            && left_value.same_content(right_value)
    }
}

impl<P: ValueKind, B: BindingAddress> crate::resource::DifferEq for ParsedExportParam<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            name: left_name,
            static_type: left_static_type,
            value: left_value,
            source: _left_source,
        } = self;
        let Self {
            name: right_name,
            static_type: right_static_type,
            value: right_value,
            source: _right_source,
        } = other;
        left_name == right_name
            && left_static_type == right_static_type
            && crate::resource::DifferEq::differ_eq(left_value, right_value)
    }
}

impl<P: ValueKind, B: BindingAddress> ParsedExportParam<P, B> {
    pub(crate) fn with_name_location(mut self, location: super::DeclarationLocation) -> Self {
        self.source.name_location = location;
        self
    }
    pub fn name_location(&self) -> &super::DeclarationLocation {
        &self.source.name_location
    }

    pub(crate) fn with_value_location(mut self, location: super::DeclarationLocation) -> Self {
        self.source.value_location = Some(location);
        self
    }
    pub fn value_location(&self) -> Option<&super::DeclarationLocation> {
        self.source.value_location.as_ref()
    }
    pub fn judgement(
        &self,
    ) -> Result<&super::retained::JudgedExpr, &super::retained::MissingEvidence> {
        self.source.judgement.as_ref()
    }
    pub fn type_check_location(&self) -> &super::DeclarationLocation {
        &self.source.location
    }

    pub(crate) fn new_in_source(
        name: String,
        type_expr: Option<TypeExpr>,
        value: Option<BoundaryExpression<P, B>>,
        source_span: SourceSpan,
        source_location: super::DeclarationLocation,
    ) -> Self {
        Self {
            name,
            static_type: type_expr,
            value,
            source: DeclarationSource::authored(source_span, source_location),
        }
    }

    #[cfg(test)]
    pub(crate) fn dummy(
        name: String,
        type_expr: Option<TypeExpr>,
        value: Option<Value<P, B>>,
    ) -> Self {
        let mut parameter = Self::new_in_source(
            name,
            type_expr,
            value.map(|value| {
                BoundaryExpression::Value(crate::resource::PublicValue::admit(value).unwrap())
            }),
            SourceSpan::dummy(),
            ModuleCallId::test_dummy_in("test.crn").location,
        );
        parameter.source.judgement = Ok(super::retained::value_dependent_judgement_for_test());
        parameter
    }

    pub fn source_span(&self) -> SourceSpan {
        self.source.span
    }

    pub fn source_file(&self) -> &std::path::Path {
        &self.source.file
    }
}

/// Alias kept so the parser's own construct sites (which always
/// produce the parser-phase shape) read naturally as
/// `ExportParameter`; downstream consumers should use the explicit
/// [`ParsedExportParam`] / [`InferredExportParam`] names.
pub type ExportParameter = ParsedExportParam<ParserPlaceholder, RelativeBindingName>;

/// Phase-agnostic accessor over an export parameter. Implemented by both
/// [`ParsedExportParam`] (parser phase) and [`InferredExportParam`]
/// (post-loader phase) so reference resolution, type validation, module
/// resolution, and upstream-state checks work uniformly across both shapes.
pub trait ExportParamLike<P: ValueKind = ParserPlaceholder, B: BindingAddress = RelativeBindingName>
{
    fn name(&self) -> &str;
    fn value(&self) -> Option<&Value<P, B>>;
    /// Replace the value after binding-aware export resolution.
    ///
    /// This mutator is intentionally part of the phase-agnostic trait so the
    /// export boundary can return the same parser/inference shape wrapped in
    /// a checked type instead of maintaining parallel representations.
    fn handle(&self) -> Option<&UnexpandedResourceHandle<B>>;
    fn source_file(&self) -> &Path;
    fn source_span(&self) -> SourceSpan;
    fn type_check_location(&self) -> &super::DeclarationLocation;
    fn replace_value(&mut self, value: crate::resource::PublicValue<P, B>);
    fn type_expr_opt(&self) -> Option<&TypeExpr>;
    fn type_expr_opt_mut(&mut self) -> Option<&mut TypeExpr>;
    fn inference_failed(&self) -> bool;
    fn value_location(&self) -> Option<&super::DeclarationLocation>;
    fn judgement(&self) -> Result<&super::retained::JudgedExpr, &super::retained::MissingEvidence>;
    fn attach_judgement(&mut self, report: &super::retained::ExpressionReport<B>);
    /// Authored export location retained across parser and inference phases.
    fn source_location(&self) -> Option<(&std::path::Path, SourceSpan)> {
        None
    }
}

impl<P: ValueKind + PartialEq, B: BindingAddress> ExportParamLike<P, B>
    for ParsedExportParam<P, B>
{
    fn value_location(&self) -> Option<&super::DeclarationLocation> {
        self.source.value_location.as_ref()
    }
    fn judgement(&self) -> Result<&super::retained::JudgedExpr, &super::retained::MissingEvidence> {
        self.source.judgement.as_ref()
    }
    fn attach_judgement(&mut self, report: &super::retained::ExpressionReport<B>) {
        self.source.judgement = self
            .source
            .value_location
            .as_ref()
            .ok_or_else(|| super::retained::MissingEvidence::new("declaration value location"))
            .and_then(|location| report.expression(location))
            .cloned();
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn value(&self) -> Option<&Value<P, B>> {
        self.value.as_ref().and_then(BoundaryExpression::value)
    }
    fn handle(&self) -> Option<&UnexpandedResourceHandle<B>> {
        self.value.as_ref().and_then(BoundaryExpression::handle)
    }
    fn type_check_location(&self) -> &super::DeclarationLocation {
        &self.source.location
    }
    fn source_file(&self) -> &Path {
        &self.source.file
    }
    fn source_span(&self) -> SourceSpan {
        self.source.span
    }
    fn replace_value(&mut self, value: crate::resource::PublicValue<P, B>) {
        self.value = Some(BoundaryExpression::Value(value));
    }
    fn type_expr_opt(&self) -> Option<&TypeExpr> {
        self.static_type.as_ref()
    }
    fn type_expr_opt_mut(&mut self) -> Option<&mut TypeExpr> {
        self.static_type.as_mut()
    }
    fn inference_failed(&self) -> bool {
        false
    }
    fn source_location(&self) -> Option<(&std::path::Path, SourceSpan)> {
        Some((&self.source.file, self.source.span))
    }
}

pub trait IntoExpandedExportParam<B: BindingAddress = RelativeBindingName>:
    ExportParamLike<ParserPlaceholder, B>
{
    type Expanded: ExportParamLike<NoPlaceholder, B>;

    fn collect_leftover_placeholders(&self, errors: &mut Vec<crate::resource::LeftoverPlaceholder>);

    fn into_expanded(self) -> Result<Self::Expanded, crate::resource::LeftoverPlaceholder>;
}

pub trait ResolveExportBindingPhase<P: ValueKind>:
    ExportParamLike<P, RelativeBindingName> + Sized
{
    type Absolute: ExportParamLike<P, AbsoluteBindingAddress> + Clone;

    fn resolve_export_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> Self::Absolute;

    #[cfg(feature = "test-utils")]
    fn resolve_root_for_test(self) -> Self::Absolute {
        let scope = RootScope::new();
        self.resolve_export_bindings(&mut |binding| scope.resolve(binding))
    }
}

impl<P: ValueKind + PartialEq> ResolveExportBindingPhase<P>
    for ParsedExportParam<P, RelativeBindingName>
{
    type Absolute = ParsedExportParam<P, AbsoluteBindingAddress>;

    fn resolve_export_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> Self::Absolute {
        ParsedExportParam {
            name: self.name,
            static_type: self.static_type,
            value: self.value.map(|value| value.resolve_bindings(resolve)),
            source: self.source,
        }
    }
}

impl<B: BindingAddress> IntoExpandedExportParam<B> for ParsedExportParam<ParserPlaceholder, B> {
    type Expanded = ParsedExportParam<NoPlaceholder, B>;

    fn collect_leftover_placeholders(
        &self,
        errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
    ) {
        let Self {
            name,
            static_type,
            value,
            source,
        } = self;
        let _non_value_fields = (static_type, source);
        if let Some(value) = value {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::Export { name: name.clone() },
                LeftoverPlaceholderPolicy::REJECT_ALL,
                errors,
            );
        }
    }

    fn into_expanded(self) -> Result<Self::Expanded, crate::resource::LeftoverPlaceholder> {
        let Self {
            name,
            static_type,
            value,
            source,
        } = self;
        Ok(ParsedExportParam {
            name: name.clone(),
            static_type,
            value: value
                .map(BoundaryExpression::into_expanded)
                .transpose()
                .map_err(|error| error.in_export(name))?,
            source,
        })
    }
}

/// An address as written in a state block (`import { to = X 'addr' }`,
/// `removed { from = X 'addr' }`, `moved { from = X 'a', to = X 'b' }`).
///
/// The DSL surface form for these blocks has **no syntax for routing**
/// — there is no slot to specify which `provider_instance` the address
/// targets. The `provider_instance` of the matched resource (or state
/// row) is decided downstream by looking at the let-bound resource's
/// `directives { provider = ... }`.
///
/// This type is the **routing-agnostic** counterpart to
/// [`crate::resource::ResourceId`]:
///
/// - Its `Eq`/`Hash` includes only `(provider, resource_type, name)`.
///   Comparing two state-block addresses cannot silently mismatch on
///   a routing field that the DSL never specified.
/// - It does **not** implement `PartialEq<ResourceId>` and there is no
///   `From<&StateBlockAddress>` / `From<&ResourceId>` shortcut.
///   [`matches_resource_id`](Self::matches_resource_id) is the single
///   definition of whether an address identifies a configured resource or
///   persisted state row; plan and state lookups route through it.
///
/// This shape makes the carina#3324 bug class — comparing a
/// None-routed parsed address against a routed `ResourceId` and
/// silently missing — unrepresentable: the type signature forces every
/// consumer to perform the resolution step explicitly. A new consumer
/// added tomorrow cannot reach the buggy path; the compiler rejects
/// the comparison.
///
/// The cross-type equality guard is enforced by the type system:
///
/// ```compile_fail
/// use carina_core::parser::StateBlockAddress;
/// use carina_core::resource::ResourceId;
///
/// let addr = StateBlockAddress::new("aws", "route53.RecordSet", "r");
/// let routed = ResourceId::with_provider_identity(
///     "aws",
///     "route53.RecordSet",
///     "r",
///     Some("management".to_string()),
/// );
///
/// // The compiler rejects this — `StateBlockAddress` does not
/// // implement `PartialEq<ResourceId>`. A new consumer cannot
/// // silently miss a routed-vs-unrouted match the way carina#3324
/// // did before the newtype existed.
/// let _ = addr == routed;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct StateBlockAddress {
    pub provider: String,
    pub resource_type: String,
    pub name: crate::resource::ResourceIdentity,
}

impl StateBlockAddress {
    /// Construct a `StateBlockAddress`. The `name` is canonicalized
    /// through [`crate::utils::canonicalize_map_key_address`] so all
    /// three DSL surface forms (`binding.key`, `binding['key']`,
    /// `binding["key"]`) collapse to the same value — the parser's
    /// `parse_state_block_address` does the same, and the type's
    /// `Eq`/`Hash` only match when the canonical form does. Without
    /// canonicalization at the constructor, a programmatic caller
    /// could build an address that silently fails to match a parsed
    /// one (the same class of bug the newtype exists to prevent).
    pub fn new(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        name: impl Into<crate::resource::ResourceIdentity>,
    ) -> Self {
        let raw_name = name.into();
        let canonical = crate::utils::canonicalize_map_key_address(raw_name.as_str());
        Self {
            provider: provider.into(),
            resource_type: resource_type.into(),
            name: crate::resource::ResourceIdentity::new(canonical),
        }
    }

    /// Borrow the address's name as `&str`.
    pub fn name_str(&self) -> &str {
        self.name.as_str()
    }

    /// Returns the display type including provider prefix, matching
    /// [`ResourceId::display_type`] so plan/error output reads the
    /// same for both routing-agnostic and routed addresses.
    pub fn display_type(&self) -> String {
        if self.provider.is_empty() {
            self.resource_type.clone()
        } else {
            format!("{}.{}", self.provider, self.resource_type)
        }
    }

    /// Whether this routing-agnostic address identifies `resource_id`.
    ///
    /// State-block syntax has no provider-instance slot, so matching uses the
    /// authored `(provider, resource_type, identity)` tuple and deliberately
    /// ignores [`ResourceId::provider_instance`](crate::resource::ResourceId::provider_instance).
    /// This is the single cross-type matching rule. Import/move planning,
    /// state-file lookup, state-block claims, and unused-binding validation
    /// all share this primitive.
    pub fn matches_resource_id(&self, resource_id: &crate::resource::ResourceId) -> bool {
        resource_id.provider == self.provider
            && resource_id.resource_type == self.resource_type
            && resource_id.identity() == Some(&self.name)
    }
}

impl std::fmt::Display for StateBlockAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.provider.is_empty() {
            write!(f, "{}.{}", self.resource_type, self.name)
        } else {
            write!(f, "{}.{}.{}", self.provider, self.resource_type, self.name)
        }
    }
}

/// The two routing-agnostic addresses in a `moved` block.
///
/// carina#3749: a move changes only a resource's identity. The provider and
/// resource type are stored once so a parsed move cannot represent a transfer
/// between different resource schemas.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MovedAddresses {
    provider: String,
    resource_type: String,
    from_name: crate::resource::ResourceIdentity,
    to_name: crate::resource::ResourceIdentity,
    #[serde(skip, default)]
    to_location: Option<super::DeclarationLocation>,
}

impl MovedAddresses {
    /// Construct same-type source and destination addresses for a move.
    ///
    /// Only core parsing may construct addresses from loose names:
    ///
    /// ```compile_fail,E0624
    /// use carina_core::parser::MovedAddresses;
    /// let _ = MovedAddresses::new("mock", "test.resource", "old", "new");
    /// ```
    pub(crate) fn new(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        from_name: impl Into<crate::resource::ResourceIdentity>,
        to_name: impl Into<crate::resource::ResourceIdentity>,
    ) -> Self {
        let from_name = from_name.into();
        let to_name = to_name.into();
        Self {
            provider: provider.into(),
            resource_type: resource_type.into(),
            from_name: crate::resource::ResourceIdentity::new(
                crate::utils::canonicalize_map_key_address(from_name.as_str()),
            ),
            to_name: crate::resource::ResourceIdentity::new(
                crate::utils::canonicalize_map_key_address(to_name.as_str()),
            ),
            to_location: None,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
        from_name: impl Into<crate::resource::ResourceIdentity>,
        to_name: impl Into<crate::resource::ResourceIdentity>,
    ) -> Self {
        Self::new(provider, resource_type, from_name, to_name)
    }

    pub(in crate::parser) fn with_to_location(
        mut self,
        to_location: super::DeclarationLocation,
    ) -> Self {
        self.to_location = Some(to_location);
        self
    }

    /// Build the full source address.
    pub fn from(&self) -> StateBlockAddress {
        StateBlockAddress {
            provider: self.provider.clone(),
            resource_type: self.resource_type.clone(),
            name: self.from_name.clone(),
        }
    }

    /// Build the full destination address.
    pub fn to(&self) -> StateBlockAddress {
        StateBlockAddress {
            provider: self.provider.clone(),
            resource_type: self.resource_type.clone(),
            name: self.to_name.clone(),
        }
    }

    /// Parser location of the authored destination address, when available.
    pub fn to_location(&self) -> Option<&super::DeclarationLocation> {
        self.to_location.as_ref()
    }

    /// Parser span of the authored destination address, when available.
    pub fn to_span(&self) -> Option<SourceSpan> {
        self.to_location().map(super::DeclarationLocation::span)
    }
}

/// State manipulation block (import, removed, moved)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum StateBlock<P: ValueKind = NoPlaceholder, B: BindingAddress = AbsoluteBindingAddress> {
    /// Import existing infrastructure into Carina management
    Import {
        /// Target resource address (routing-agnostic — see
        /// [`StateBlockAddress`]).
        to: StateBlockAddress,
        /// Parser location of the authored destination address. Diagnostic-only;
        /// saved representations retain the typed address but not source bytes.
        #[serde(skip, default)]
        to_location: Option<super::DeclarationLocation>,
        /// Cloud provider identifier (e.g., `"vpc-0abc123def456"`).
        ///
        /// Carried as a [`Value`] (not `String`) so a `"${X.attr}|..."`
        /// interpolation referencing a deferred upstream-state value
        /// stays a `Value::Deferred(DeferredValue::Interpolation)` from
        /// parse through plan-time resolution and display. The pre-#3329
        /// `String` shape silently dropped `${...}` segments at parse
        /// time and presented a partially-substituted literal as if it
        /// were a real cloud identifier. See carina#3329.
        id: Value<P, B>,
    },
    /// Remove a resource from state without destroying it
    Removed {
        /// Resource address to remove from state (routing-agnostic).
        from: StateBlockAddress,
    },
    /// Rename/move a resource in state without destroy/recreate
    Moved {
        /// Same-type source and destination addresses.
        addresses: MovedAddresses,
    },
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for StateBlock<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Import {
                    to: left_to,
                    to_location: left_to_location,
                    id: left_id,
                },
                Self::Import {
                    to: right_to,
                    to_location: right_to_location,
                    id: right_id,
                },
            ) => {
                left_to == right_to
                    && left_to_location == right_to_location
                    && left_id.same_content(right_id)
            }
            (Self::Removed { from: left_from }, Self::Removed { from: right_from }) => {
                left_from == right_from
            }
            (
                Self::Moved {
                    addresses: left_addresses,
                },
                Self::Moved {
                    addresses: right_addresses,
                },
            ) => left_addresses == right_addresses,
            (
                Self::Import {
                    to: _left_to,
                    to_location: _left_to_location,
                    id: _left_id,
                },
                _right,
            ) => false,
            (Self::Removed { from: _left_from }, _right) => false,
            (
                Self::Moved {
                    addresses: _left_addresses,
                },
                _right,
            ) => false,
        }
    }
}

impl<B: BindingAddress> StateBlock<ParserPlaceholder, B> {
    fn into_expanded(
        self,
    ) -> Result<StateBlock<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(match self {
            Self::Import {
                to,
                to_location,
                id,
            } => StateBlock::Import {
                to,
                to_location,
                id: id.into_expanded()?,
            },
            Self::Removed { from } => StateBlock::Removed { from },
            Self::Moved { addresses } => StateBlock::Moved { addresses },
        })
    }
}

/// Module `use` statement (previously `import`).
#[derive(Debug, Clone)]
pub struct UseStatement {
    pub path: String,
    pub alias: String,
    location: super::DeclarationLocation,
}

impl UseStatement {
    pub(crate) fn new_in_source(
        path: String,
        alias: String,
        location: super::DeclarationLocation,
    ) -> Self {
        Self {
            path,
            alias,
            location,
        }
    }

    #[cfg(test)]
    pub(crate) fn dummy(path: String, alias: String) -> Self {
        Self::new_in_source(
            path,
            alias,
            ModuleCallId::test_dummy_in("test.crn").location,
        )
    }

    pub fn declaration_location(&self) -> &super::DeclarationLocation {
        &self.location
    }

    pub fn source_span(&self) -> SourceSpan {
        self.location.span()
    }

    pub fn source_file(&self) -> &Path {
        self.location.file().path()
    }
}

/// Parameter for a user-defined function
#[derive(Debug, Clone)]
pub struct FnParam<B: BindingAddress = RelativeBindingName> {
    pub name: String,
    pub param_type: Option<TypeExpr>,
    pub type_span: Option<SourceSpan>,
    pub default: Option<crate::resource::PublicValue<ParserPlaceholder, B>>,
}

/// The body of a user-defined function: a value expression.
/// Functions are pure value transformations only.
#[derive(Debug, Clone)]
pub struct UserFunctionBody<B: BindingAddress = RelativeBindingName> {
    pub(crate) location: super::DeclarationLocation,
    pub value: crate::resource::PublicValue<ParserPlaceholder, B>,
    pub source_line: usize,
    /// Owning `.crn` file, stamped by the directory loader after parsing.
    pub source_file: Option<std::path::PathBuf>,
}

/// User-defined pure function
#[derive(Debug, Clone)]
pub struct UserFunction<B: BindingAddress = RelativeBindingName> {
    pub(crate) type_annotations: Vec<super::Located<crate::validation::TypeResolutionContext>>,
    pub name: String,
    pub params: Vec<FnParam<B>>,
    /// Optional return type annotation
    pub return_type: Option<TypeExpr>,
    pub return_type_span: Option<SourceSpan>,
    /// Authored owner of parameter and return annotations, including orphan documents.
    pub annotation_source_file: Option<PathBuf>,
    /// Local let bindings inside the function body (name, expression)
    pub local_lets: Vec<(
        String,
        crate::resource::PublicValue<ParserPlaceholder, B>,
        usize,
    )>,
    /// The body of the function
    pub body: UserFunctionBody<B>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static USER_FUNCTION_BINDING_MAP_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn with_user_function_binding_map_count<T>(f: impl FnOnce() -> T) -> (T, usize) {
    USER_FUNCTION_BINDING_MAP_COUNT.with(|count| {
        count.set(0);
        let result = f();
        (result, count.replace(0))
    })
}

impl<B: BindingAddress> UserFunction<B> {
    pub(crate) fn map_bindings<T: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> T,
    ) -> UserFunction<T> {
        crate::resource::BindingMapper::new(map).function_body(self)
    }
}

/// Module call (instantiation)
#[derive(Debug, Clone)]
pub struct ModuleArgument<P: ValueKind = ParserPlaceholder, B: BindingAddress = RelativeBindingName>
{
    operand: StructuralOperand<P, B>,
    pub(crate) value_origin: crate::resource::ArgumentValueOrigin,
}

impl<P: ValueKind + Eq, B: BindingAddress> crate::resource::SameContent for ModuleArgument<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            operand: left_operand,
            value_origin: left_value_origin,
        } = self;
        let Self {
            operand: right_operand,
            value_origin: right_value_origin,
        } = other;
        crate::resource::SameContent::same_content(left_operand, right_operand)
            && left_value_origin == right_value_origin
    }
}

impl<P: ValueKind, B: BindingAddress> ModuleArgument<P, B> {
    pub(crate) fn value_ref(&self) -> StructuralOperandRef<'_, P, B> {
        self.operand.value_ref()
    }

    pub(crate) fn from_parts(
        value: crate::resource::PublicValue<P, B>,
        access_base: Option<Value<P, B>>,
    ) -> Self {
        Self {
            operand: StructuralOperand::from_value_with_access_base(value, access_base),
            value_origin: crate::resource::ArgumentValueOrigin::Explicit,
        }
    }

    pub fn new(value: crate::resource::PublicValue<P, B>) -> Self {
        Self::from_parts(value, None)
    }

    pub(crate) fn combine_origin(mut self, origin: crate::resource::ArgumentValueOrigin) -> Self {
        self.value_origin = self.value_origin.combine(origin);
        self
    }

    pub(crate) fn from_substituted(
        value: crate::resource::Substituted<Value<P, B>>,
        access_base: Option<crate::resource::Substituted<Value<P, B>>>,
    ) -> Result<Self, crate::resource::SecretInPublicPosition> {
        let (value, origin) = value.into_parts();
        let (access_base, origin) = match access_base {
            Some(access) => {
                let (access, access_origin) = access.into_parts();
                (Some(access), origin.combine(access_origin))
            }
            None => (None, origin),
        };
        Ok(
            Self::from_parts(crate::resource::PublicValue::admit(value)?, access_base)
                .combine_origin(origin),
        )
    }

    pub(crate) fn with_access_base(
        value: crate::resource::PublicValue<P, B>,
        access_base: Value<P, B>,
    ) -> Self {
        Self::from_parts(value, Some(access_base))
    }

    pub fn value(&self) -> Option<&Value<P, B>> {
        self.operand.value()
    }

    /// Return the authored bare-handle diagnostic without exposing the
    /// parser-internal handle representation to downstream consumers.
    pub fn bare_handle_error(&self) -> Option<String> {
        self.handle().map(|handle| handle.bare_error().to_string())
    }

    pub(crate) fn handle(&self) -> Option<&UnexpandedStructuralHandle<B>> {
        self.operand.handle()
    }

    pub(crate) fn pending_parameter(&self) -> Option<&str> {
        self.operand.parameter()
    }

    pub(crate) fn access_base(&self) -> Option<&Value<P, B>> {
        self.operand.explicit_access_base()
    }

    /// Value-shaped projection reserved for generic reference/dependency
    /// walkers. Semantic consumers must use the typed operand accessors.
    pub(crate) fn walker_value(&self) -> &Value<P, B> {
        self.operand.traversal_value()
    }

    pub(crate) fn try_visit_values<E>(
        &self,
        visit: &mut impl FnMut(&Value<P, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.operand.try_visit_values(visit)
    }

    pub(crate) fn try_rewrite<E: From<crate::resource::SecretInPublicPosition>>(
        &mut self,
        rewrite: impl FnMut(&Value<P, B>) -> Result<Value<P, B>, E>,
    ) -> Result<(), E> {
        self.operand = self.operand.try_map(rewrite)?;
        Ok(())
    }
}

impl<B: BindingAddress> ModuleArgument<ParserPlaceholder, B> {
    pub(crate) fn from_handle(handle: UnexpandedStructuralHandle<B>) -> Self {
        Self {
            operand: StructuralOperand::from_handle(handle),
            value_origin: crate::resource::ArgumentValueOrigin::Explicit,
        }
    }

    pub(crate) fn replace_with_resource_handle(&mut self, handle: UnexpandedResourceHandle<B>) {
        self.operand = StructuralOperand::from_handle(handle.into_structural());
    }
    fn into_expanded(
        self,
    ) -> Result<ModuleArgument<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(ModuleArgument {
            operand: self.operand.try_map_stage(&mut Value::into_expanded)?,
            value_origin: self.value_origin,
        })
    }
}

impl<P: ValueKind, B: BindingAddress> From<crate::resource::PublicValue<P, B>>
    for ModuleArgument<P, B>
{
    fn from(value: crate::resource::PublicValue<P, B>) -> Self {
        Self::new(value)
    }
}

impl<P: ValueKind> ModuleArgument<P, RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> ModuleArgument<P, AbsoluteBindingAddress> {
        let Self {
            operand,
            value_origin,
        } = self;
        ModuleArgument {
            operand: operand.map_bindings(resolve),
            value_origin,
        }
    }
}

impl<P: ValueKind> ModuleArgument<P, AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        self.operand.map_absolute_bindings(map);
    }
}

/// Parser-owned identity of a source file containing declarations.
///
/// The inner path is intentionally opaque: callers may inspect it for
/// diagnostics and saved-plan normalization, but only the parser can mint an
/// identity-bearing module call.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceFileId(Arc<Path>);

impl SourceFileId {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Arc::from(path.into_boxed_path()))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Source label for publication, reducing real-directory parent components
    /// without replacing an authored symlink spelling by its target.
    pub fn diagnostic_path(&self) -> PathBuf {
        crate::paths::DisplayPath::for_diagnostics(self.path()).into_source_path()
    }
}

/// Parser-owned identity of one lexical binding scope.
///
/// The directory path separates root and imported-module scopes. A lexical
/// child additionally carries its source file and parser-minted ordinal so
/// sibling files cannot mint the same child identity. Authored names are
/// deliberately not used as scope identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BindingScopeId {
    directory: Arc<Path>,
    lexical_source_file: Option<Arc<Path>>,
    ordinal: u64,
}

impl BindingScopeId {
    pub(crate) fn root(source_file: &Path) -> Self {
        let directory = source_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Self {
            directory: Arc::from(directory.into_boxed_path()),
            lexical_source_file: None,
            ordinal: 0,
        }
    }

    pub(in crate::parser) fn child(&self, source_file: &Path, ordinal: u64) -> Self {
        Self {
            directory: self.directory.clone(),
            lexical_source_file: Some(Arc::from(source_file.to_path_buf().into_boxed_path())),
            ordinal,
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn ordinal(&self) -> u64 {
        self.ordinal
    }
}

/// Stable parser address of a resource that owns an authored value sink.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceAddress {
    resource: ResourceId,
    origin: Option<super::retained::SlotDeclarationId>,
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ResourcePrecheckIdentity {
    pub(crate) origin: super::retained::SlotDeclarationId,
    pub(crate) instance: super::retained::ExpressionInstance,
}

impl ResourceAddress {
    pub(in crate::parser) fn new(
        id: ResourceId,
        origin: Option<super::retained::SlotDeclarationId>,
    ) -> Self {
        Self {
            resource: id,
            origin,
        }
    }
    fn remapped(&self, resource: ResourceId) -> Self {
        Self {
            resource,
            origin: self.origin.clone(),
        }
    }
    pub(crate) fn input_origin(&self) -> Option<super::retained::SlotDeclarationId> {
        self.origin.clone()
    }
    pub fn resource_id(&self) -> &ResourceId {
        &self.resource
    }
}

/// Owner of one successfully resolved bare binding use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BindingUseOwner {
    Resource(ResourceAddress),
    ModuleArgument {
        call: ModuleCallId,
        argument: String,
        value_span: SourceSpan,
    },
}

/// One structural step below a resource attribute or module argument.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AttributePathSegment {
    ProtectedKey {
        kind: ProtectedPathKind,
        key: super::AttributeKey,
    },
    Attribute(String),
    ListIndex(usize),
    Key(String),
    StructField(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtectedPathKind {
    Attribute,
    Key,
    StructField,
}

impl AttributePathSegment {
    pub(crate) fn semantic_key(&self) -> Option<super::AttributeKey> {
        match self {
            Self::ProtectedKey { key, .. } => Some(key.clone()),
            Self::Attribute(name) | Self::Key(name) | Self::StructField(name) => {
                Some(super::AttributeKey::literal(name.clone()))
            }
            Self::ListIndex(_) => None,
        }
    }
}

/// Parser-authored path from an owning sink to one bare binding leaf.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttributePath(Arc<[AttributePathSegment]>);

impl AttributePath {
    pub(in crate::parser) fn root_segment(segment: AttributePathSegment) -> Self {
        Self(Arc::from([segment]))
    }
    pub(in crate::parser) fn root(name: impl Into<String>) -> Self {
        Self(Arc::from([AttributePathSegment::Attribute(name.into())]))
    }

    pub(in crate::parser) fn with_segment(&self, segment: AttributePathSegment) -> Self {
        let mut path = self.0.to_vec();
        path.push(segment);
        Self(path.into())
    }

    pub fn segments(&self) -> &[AttributePathSegment] {
        &self.0
    }

    pub fn root_name(&self) -> super::AttributeKey {
        match self.0.first() {
            Some(
                segment @ (AttributePathSegment::Attribute(_)
                | AttributePathSegment::ProtectedKey {
                    kind: ProtectedPathKind::Attribute,
                    ..
                }),
            ) => segment.semantic_key().expect("attribute root"),
            _ => unreachable!("AttributePath is constructed with an attribute root"),
        }
    }
}

/// Parser-side classification of the lexical binding selected for a bare use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BareBindingKind {
    Value {
        declaration: crate::schema::BindingKind,
    },
    Structural {
        kind: UnexpandedStructuralHandleKind,
        resource_type: Option<ResourceTypePath>,
    },
}

/// Authored provenance for one bare identifier resolved by normal lexical
/// lookup. This data is parser-only and never enters [`Value`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BareBindingUse {
    pub(crate) type_source: BindingTypeSource,
    pub(crate) expression_instance: super::retained::ExpressionInstance,
    pub(in crate::parser) location: super::DeclarationLocation,
    pub source_file: SourceFileId,
    pub scope: BindingScopeId,
    pub owner: BindingUseOwner,
    pub path: AttributePath,
    pub name: String,
    pub span: SourceSpan,
    pub binding: BareBindingKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BindingTypeSource {
    Binding,
    Conversion(super::retained::NodeId),
    MissingConversion,
}
impl BareBindingUse {
    pub fn location(&self) -> &super::DeclarationLocation {
        &self.location
    }
}

/// A value sink reserved because at least one structural leaf cannot be
/// represented as runtime [`Value`] data.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PendingValueSlot {
    pub owner: BindingUseOwner,
    pub path: AttributePath,
}

#[derive(Debug, Clone)]
pub(crate) enum BareBindingSource<B: BindingAddress = RelativeBindingName> {
    Value {
        value: Arc<crate::resource::PublicValue<ParserPlaceholder, B>>,
        declared_type: Option<Arc<TypeExpr>>,
    },
    Structural(UnexpandedStructuralHandle<B>),
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedBareBindingUse<B: BindingAddress = RelativeBindingName> {
    pub(crate) authored: BareBindingUse,
    pub(crate) source: BareBindingSource<B>,
    pub(crate) pending_slot: Option<PendingValueSlot>,
}

/// Opaque parsed-file side data for bare binding provenance and pending sinks.
#[derive(Debug, Clone)]
pub struct ParsedBindingUses<B: BindingAddress = RelativeBindingName> {
    records: Vec<ParsedBareBindingUse<B>>,
    record_indices_by_owner: HashMap<BindingUseOwnerKey, Vec<usize>>,
}

impl<B: BindingAddress> Default for ParsedBindingUses<B> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            record_indices_by_owner: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BindingUseOwnerKey {
    Resource(ResourceId),
    ModuleCall(ModuleCallId),
}

impl From<&BindingUseOwner> for BindingUseOwnerKey {
    fn from(owner: &BindingUseOwner) -> Self {
        match owner {
            BindingUseOwner::Resource(address) => Self::Resource(address.resource_id().clone()),
            BindingUseOwner::ModuleArgument { call, .. } => Self::ModuleCall(call.clone()),
        }
    }
}

impl<B: BindingAddress> ParsedBindingUses<B> {
    pub(crate) fn in_instance(&mut self, scope: &crate::resource::ModuleInstanceScope) {
        for record in &mut self.records {
            record.authored.expression_instance =
                super::retained::ExpressionInstance::for_scope(scope);
        }
    }
    pub(crate) fn record(
        &mut self,
        authored: BareBindingUse,
        source: BareBindingSource<B>,
        pending_slot: Option<PendingValueSlot>,
    ) {
        let owner = BindingUseOwnerKey::from(&authored.owner);
        let pending_slot = pending_slot.filter(|candidate| {
            !self
                .records
                .iter()
                .filter_map(|record| record.pending_slot.as_ref())
                .any(|slot| slot == candidate)
        });
        let index = self.records.len();
        self.records.push(ParsedBareBindingUse {
            authored,
            source,
            pending_slot,
        });
        self.record_indices_by_owner
            .entry(owner)
            .or_default()
            .push(index);
    }

    pub(crate) fn records(&self) -> &[ParsedBareBindingUse<B>] {
        &self.records
    }

    pub(crate) fn try_visit_values<E>(
        &self,
        visit: &mut impl FnMut(&Value<ParserPlaceholder, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        let Self {
            records,
            record_indices_by_owner: _record_indices_by_owner,
        } = self;
        for record in records {
            match &record.source {
                BareBindingSource::Value {
                    value,
                    declared_type: _declared_type,
                } => visit(value)?,
                BareBindingSource::Structural(_handle) => {}
            }
        }
        Ok(())
    }

    pub fn uses(&self) -> impl ExactSizeIterator<Item = &BareBindingUse> {
        self.records.iter().map(|record| &record.authored)
    }

    pub fn pending_slots(&self) -> impl Iterator<Item = &PendingValueSlot> {
        self.records
            .iter()
            .filter_map(|record| record.pending_slot.as_ref())
    }

    pub(crate) fn has_pending_slot_for(&self, use_site: &BareBindingUse) -> bool {
        self.record_indices_by_owner
            .get(&BindingUseOwnerKey::from(&use_site.owner))
            .is_some_and(|indices| {
                indices.iter().any(|index| {
                    self.records[*index]
                        .pending_slot
                        .as_ref()
                        .is_some_and(|slot| slot.path.root_name() == use_site.path.root_name())
                })
            })
    }

    pub(crate) fn remap_resource_owner(&mut self, from: &ResourceId, to: &ResourceId) {
        let from = BindingUseOwnerKey::Resource(from.clone());
        let to_key = BindingUseOwnerKey::Resource(to.clone());
        if let Some(indices) = self.record_indices_by_owner.remove(&from) {
            for index in &indices {
                let BindingUseOwner::Resource(address) = &mut self.records[*index].authored.owner
                else {
                    unreachable!("resource owner index points to a module argument")
                };
                *address = address.remapped(to.clone());
                if let Some(slot) = &mut self.records[*index].pending_slot {
                    let BindingUseOwner::Resource(address) = &mut slot.owner else {
                        unreachable!("resource record has a module-argument pending slot")
                    };
                    *address = address.remapped(to.clone());
                }
            }
            self.record_indices_by_owner
                .entry(to_key)
                .or_default()
                .extend(indices);
        }
    }

    pub(crate) fn remap_module_call_owner(&mut self, from: &ModuleCallId, to: &ModuleCallId) {
        let from = BindingUseOwnerKey::ModuleCall(from.clone());
        let to_key = BindingUseOwnerKey::ModuleCall(to.clone());
        if let Some(indices) = self.record_indices_by_owner.remove(&from) {
            for index in &indices {
                let BindingUseOwner::ModuleArgument { call, .. } =
                    &mut self.records[*index].authored.owner
                else {
                    unreachable!("module-call owner index points to a resource")
                };
                *call = to.clone();
                if let Some(slot) = &mut self.records[*index].pending_slot {
                    let BindingUseOwner::ModuleArgument { call, .. } = &mut slot.owner else {
                        unreachable!("module-call record has a resource pending slot")
                    };
                    *call = to.clone();
                }
            }
            self.record_indices_by_owner
                .entry(to_key)
                .or_default()
                .extend(indices);
        }
    }

    pub(crate) fn extend(&mut self, other: Self) {
        for record in other.records {
            self.record(record.authored, record.source, record.pending_slot);
        }
    }
}

impl ParsedBindingUses<RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> ParsedBindingUses<AbsoluteBindingAddress> {
        let Self {
            records,
            record_indices_by_owner,
        } = self;
        ParsedBindingUses {
            records: records
                .into_iter()
                .map(|record| {
                    let ParsedBareBindingUse {
                        authored,
                        source,
                        pending_slot,
                    } = record;
                    ParsedBareBindingUse {
                        authored,
                        source: match source {
                            BareBindingSource::Value {
                                value,
                                declared_type,
                            } => BareBindingSource::Value {
                                value: Arc::new((*value).clone().resolve_bindings(resolve)),
                                declared_type,
                            },
                            BareBindingSource::Structural(handle) => {
                                BareBindingSource::Structural(handle.resolve_bindings(resolve))
                            }
                        },
                        pending_slot,
                    }
                })
                .collect(),
            record_indices_by_owner,
        }
    }
}

impl ParsedBindingUses<AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            records,
            record_indices_by_owner: _record_indices_by_owner,
        } = self;
        for record in records {
            let ParsedBareBindingUse {
                authored: _authored,
                source,
                pending_slot: _pending_slot,
            } = record;
            match source {
                BareBindingSource::Value {
                    value,
                    declared_type: _declared_type,
                } => {
                    let mut mapped = (**value).clone();
                    mapped.map_absolute_bindings(map);
                    *value = Arc::new(mapped);
                }
                BareBindingSource::Structural(handle) => handle.map_absolute_bindings(map),
            }
        }
    }
}

/// Parser-owned discriminator for one concrete `for` expansion.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExpansionKey(String);

impl ExpansionKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether a module call is direct or one concrete expansion of a `for` body.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CallExpansion {
    Direct,
    Expanded(ExpansionKey),
}

/// Deterministic parser-minted identity of one concrete module call.
///
/// User-authored names and argument values deliberately do not participate in
/// equality. The source file and authored span identify the call site, while
/// [`CallExpansion`] distinguishes concrete iterations sharing that span.
#[derive(Debug, Clone)]
pub struct ModuleCallId {
    argument_locations:
        Arc<HashMap<String, (super::DeclarationLocation, super::DeclarationLocation)>>,
    location: super::DeclarationLocation,
    name_location: Arc<super::DeclarationLocation>,
    expansion: CallExpansion,
}

impl PartialEq for ModuleCallId {
    fn eq(&self, other: &Self) -> bool {
        self.location == other.location && self.expansion == other.expansion
    }
}
impl Eq for ModuleCallId {}
impl std::hash::Hash for ModuleCallId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.location, state);
        std::hash::Hash::hash(&self.expansion, state);
    }
}

impl ModuleCallId {
    pub(in crate::parser) fn from_pair(
        pair: &pest::iterators::Pair<'_, super::Rule>,
        file: &super::PreprocessedFile,
        source: &Path,
    ) -> Self {
        let name = pair
            .clone()
            .into_inner()
            .next()
            .expect("module name grammar");
        let mut id = Self {
            location: super::DeclarationLocation::from_pair(pair, file, source),
            name_location: Arc::new(super::DeclarationLocation::from_pair(&name, file, source)),
            argument_locations: Arc::new(HashMap::new()),
            expansion: CallExpansion::Direct,
        };
        let mut locations = HashMap::new();
        for argument in pair
            .clone()
            .into_inner()
            .filter(|pair| pair.as_rule() == super::Rule::module_call_arg)
        {
            let mut parts = argument.into_inner();
            let key = parts.next().expect("module argument key");
            let value = parts.next().expect("module argument value");
            locations.insert(
                key.as_str().to_string(),
                (
                    super::DeclarationLocation::from_pair(&key, file, source),
                    super::DeclarationLocation::from_pair(&value, file, source),
                ),
            );
        }
        id.argument_locations = Arc::new(locations);
        id
    }
    pub fn argument_key_location(&self, name: &str) -> Option<&super::DeclarationLocation> {
        self.argument_locations.get(name).map(|(key, _)| key)
    }
    pub fn argument_value_location(&self, name: &str) -> Option<&super::DeclarationLocation> {
        self.argument_locations.get(name).map(|(_, value)| value)
    }

    fn expand(&mut self, expansion_key: String) {
        self.expansion = CallExpansion::Expanded(ExpansionKey(expansion_key));
    }

    pub fn source_file(&self) -> &Path {
        self.location.file().path()
    }

    pub fn source_file_id(&self) -> &SourceFileId {
        self.location.file()
    }

    pub fn call_span(&self) -> SourceSpan {
        self.location.span()
    }

    pub fn module_name_location(&self) -> &super::DeclarationLocation {
        &self.name_location
    }

    pub fn declaration_location(&self) -> &super::DeclarationLocation {
        &self.location
    }

    pub fn expansion(&self) -> &CallExpansion {
        &self.expansion
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn test_dummy_in(source_file: impl Into<PathBuf>) -> Self {
        let file = super::preprocess_file("fixture {}").expect("module-call fixture");
        let pair = file
            .parse()
            .expect("module-call fixture")
            .flatten()
            .find(|pair| pair.as_rule() == super::Rule::module_call)
            .expect("module-call fixture pair");
        Self::from_pair(&pair, &file, &source_file.into())
    }
}

/// Module call (instantiation)
#[derive(Debug, Clone)]
pub struct ModuleCall<P: ValueKind = ParserPlaceholder, B: BindingAddress = RelativeBindingName> {
    pub module_name: String,
    pub binding_name: Option<B>,
    arguments: IndexMap<String, AuthoredModuleArgument<P, B>>,
    source: Box<ModuleCallSite>,
    loop_origin: Option<Box<crate::resource::LoopElementOrigin>>,
}

impl<P: ValueKind, B: BindingAddress> ModuleCall<P, B> {
    pub(super) fn from_authored_arguments_in_source(
        module_name: impl Into<String>,
        binding_name: Option<B>,
        id: ModuleCallId,
        arguments: IndexMap<String, AuthoredModuleArgument<P, B>>,
    ) -> Self {
        Self {
            module_name: module_name.into(),
            binding_name,
            arguments,
            source: Box::new(ModuleCallSite { id }),
            loop_origin: None,
        }
    }

    pub(super) fn set_expansion_key(&mut self, address: &crate::resource::BoundForAddress<B>) {
        self.source
            .id
            .expand(address.binding_address().as_str().to_string());
    }

    pub(super) fn set_unbound_expansion_key(
        &mut self,
        template: &crate::resource::UnboundLoopTemplate,
        element: &ForLoopElement,
    ) {
        self.source
            .id
            .expand(element.address(template.scheduler_key()));
    }

    pub(in crate::parser) fn set_loop_origin(
        &mut self,
        origin: Option<crate::resource::LoopElementOrigin>,
    ) {
        self.loop_origin = origin.map(Box::new);
    }

    pub(crate) fn loop_origin(&self) -> Option<&crate::resource::LoopElementOrigin> {
        self.loop_origin.as_deref()
    }

    pub(crate) fn loop_origin_mut(&mut self) -> Option<&mut crate::resource::LoopElementOrigin> {
        self.loop_origin.as_deref_mut()
    }

    pub fn id(&self) -> &ModuleCallId {
        &self.source.id
    }

    /// Source file assigned before this call was parsed.
    pub fn source_file(&self) -> &std::path::Path {
        self.source.id.source_file()
    }

    /// Return this call's parser span; every call carries one by construction.
    pub fn source_span(&self) -> SourceSpan {
        self.source.id.call_span()
    }

    /// Iterate authored arguments, each of which carries parser spans by construction.
    pub fn arguments(&self) -> impl Iterator<Item = (&str, &ModuleArgument<P, B>)> {
        self.arguments
            .iter()
            .map(|(name, argument)| (name.as_str(), &argument.argument))
    }

    /// Iterate borrowed authored arguments with their parser key and value spans.
    ///
    /// Every authored argument carries both spans by construction.
    pub fn arguments_with_source_spans(
        &self,
    ) -> impl Iterator<Item = AuthoredArgumentRef<'_, P, B>> {
        self.arguments
            .iter()
            .map(|(name, argument)| AuthoredArgumentRef {
                name,
                argument: &argument.argument,
                key_span: argument.key_span,
                value_span: argument.value_span,
            })
    }

    pub fn argument(&self, name: &str) -> Option<&ModuleArgument<P, B>> {
        self.arguments.get(name).map(|argument| &argument.argument)
    }

    pub(crate) fn try_visit_values_for_module_if_audit<E>(
        &self,
        visit: &mut impl FnMut(&Value<P, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        let Self {
            module_name: _module_name,
            binding_name: _binding_name,
            arguments,
            source: _source,
            loop_origin: _loop_origin,
        } = self;
        for argument in arguments.values() {
            argument.argument.try_visit_values(visit)?;
        }
        Ok(())
    }

    pub fn authored_argument(&self, name: &str) -> Option<AuthoredArgumentRef<'_, P, B>> {
        self.arguments
            .get_key_value(name)
            .map(|(name, argument)| AuthoredArgumentRef {
                name,
                argument: &argument.argument,
                key_span: argument.key_span,
                value_span: argument.value_span,
            })
    }

    pub fn contains_argument(&self, name: &str) -> bool {
        self.arguments.contains_key(name)
    }

    pub(crate) fn arguments_mut(&mut self) -> impl Iterator<Item = &mut ModuleArgument<P, B>> {
        self.arguments
            .values_mut()
            .map(|argument| &mut argument.argument)
    }

    /// Source identity retained by a directory-loaded module call.
    pub fn diagnostic_source(&self) -> ModuleCallDiagnosticSource {
        ModuleCallDiagnosticSource {
            id: self.source.id.clone(),
        }
    }
}

impl<B: BindingAddress> ModuleCall<ParserPlaceholder, B> {
    pub(crate) fn combine_loop_argument_origin(
        &mut self,
        origin: &crate::resource::ArgumentValueOrigin,
    ) {
        for argument in self.arguments_mut() {
            if argument.walker_value().references_loop_slot()
                || argument
                    .access_base()
                    .is_some_and(Value::references_loop_slot)
            {
                argument.value_origin =
                    std::mem::take(&mut argument.value_origin).combine(origin.clone());
            }
        }
    }

    fn into_expanded(
        self,
    ) -> Result<ModuleCall<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(ModuleCall {
            module_name: self.module_name,
            binding_name: self.binding_name,
            arguments: self
                .arguments
                .into_iter()
                .map(|(name, argument)| {
                    Ok((
                        name,
                        AuthoredModuleArgument {
                            argument: argument.argument.into_expanded()?,
                            key_span: argument.key_span,
                            value_span: argument.value_span,
                        },
                    ))
                })
                .collect::<Result<_, crate::resource::LeftoverPlaceholder>>()?,
            source: self.source,
            loop_origin: self.loop_origin,
        })
    }
}

impl<P: ValueKind> ModuleCall<P, RelativeBindingName> {
    #[cfg(test)]
    pub(crate) fn test(
        module_name: impl Into<String>,
        binding_name: Option<String>,
        arguments: IndexMap<String, ModuleArgument<P, RelativeBindingName>>,
    ) -> Self {
        let span = SourceSpan::dummy();
        let source = format!(
            "fixture {{ {} }}",
            arguments
                .keys()
                .map(|name| format!("{name} = 0"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let file = super::preprocess_file(&source).unwrap();
        let pair = file
            .parse()
            .unwrap()
            .flatten()
            .find(|pair| pair.as_rule() == super::Rule::module_call)
            .unwrap();
        let id = ModuleCallId::from_pair(&pair, &file, Path::new("test.crn"));
        Self::from_authored_arguments_in_source(
            module_name,
            binding_name.map(RelativeBindingName::new),
            id,
            arguments
                .into_iter()
                .map(|(name, argument)| (name, AuthoredModuleArgument::new(argument, span, span)))
                .collect(),
        )
    }

    pub(crate) fn try_resolve_bindings<E>(
        self,
        resolve_binding: &mut impl FnMut(RelativeBindingName) -> Result<AbsoluteBindingAddress, E>,
        resolve_argument: &mut impl FnMut(
            ModuleArgument<P, RelativeBindingName>,
        )
            -> Result<ModuleArgument<P, AbsoluteBindingAddress>, E>,
    ) -> Result<ModuleCall<P, AbsoluteBindingAddress>, E> {
        let Self {
            module_name,
            binding_name,
            arguments,
            source,
            loop_origin,
        } = self;
        Ok(ModuleCall {
            module_name,
            binding_name: binding_name.map(&mut *resolve_binding).transpose()?,
            arguments: arguments
                .into_iter()
                .map(|(name, authored)| {
                    let AuthoredModuleArgument {
                        argument,
                        key_span,
                        value_span,
                    } = authored;
                    Ok((
                        name,
                        AuthoredModuleArgument {
                            argument: resolve_argument(argument)?,
                            key_span,
                            value_span,
                        },
                    ))
                })
                .collect::<Result<_, E>>()?,
            source,
            loop_origin,
        })
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> ModuleCall<P, AbsoluteBindingAddress> {
        let Self {
            module_name,
            binding_name,
            arguments,
            source,
            loop_origin,
        } = self;
        ModuleCall {
            module_name,
            binding_name: binding_name.map(&mut *resolve),
            arguments: arguments
                .into_iter()
                .map(|(name, authored)| {
                    let AuthoredModuleArgument {
                        argument,
                        key_span,
                        value_span,
                    } = authored;
                    (
                        name,
                        AuthoredModuleArgument {
                            argument: argument.resolve_bindings(resolve),
                            key_span,
                            value_span,
                        },
                    )
                })
                .collect(),
            source,
            loop_origin,
        }
    }
}

impl<P: ValueKind> ModuleCall<P, AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            module_name: _module_name,
            binding_name,
            arguments,
            source: _source,
            loop_origin,
        } = self;
        if let Some(binding) = binding_name {
            *binding = map(binding);
        }
        for authored in arguments.values_mut() {
            let AuthoredModuleArgument {
                argument,
                key_span: _key_span,
                value_span: _value_span,
            } = authored;
            argument.map_absolute_bindings(map);
        }
        if let Some(origin) = loop_origin {
            origin.map_absolute_bindings(map);
        }
    }
}

/// Borrowed view of one parser-authored module-call argument.
#[derive(Debug)]
pub struct AuthoredArgumentRef<
    'a,
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    name: &'a str,
    argument: &'a ModuleArgument<P, B>,
    key_span: SourceSpan,
    value_span: SourceSpan,
}

impl<P: ValueKind, B: BindingAddress> Copy for AuthoredArgumentRef<'_, P, B> {}

impl<P: ValueKind, B: BindingAddress> Clone for AuthoredArgumentRef<'_, P, B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, P: ValueKind, B: BindingAddress> AuthoredArgumentRef<'a, P, B> {
    pub fn name(self) -> &'a str {
        self.name
    }

    pub fn argument(self) -> &'a ModuleArgument<P, B> {
        self.argument
    }

    pub fn key_span(self) -> SourceSpan {
        self.key_span
    }

    pub fn value_span(self) -> SourceSpan {
        self.value_span
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AuthoredModuleArgument<
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    argument: ModuleArgument<P, B>,
    key_span: SourceSpan,
    value_span: SourceSpan,
}

impl<P: ValueKind, B: BindingAddress> AuthoredModuleArgument<P, B> {
    pub(crate) fn new(
        argument: ModuleArgument<P, B>,
        key_span: SourceSpan,
        value_span: SourceSpan,
    ) -> Self {
        Self {
            argument,
            key_span,
            value_span,
        }
    }
}

#[derive(Debug, Clone)]
struct ModuleCallSite {
    id: ModuleCallId,
}

#[derive(Debug, Clone)]
pub(crate) struct DeclarationSource {
    pub(crate) file: PathBuf,
    pub(crate) span: SourceSpan,
    location: super::DeclarationLocation,
    value_location: Option<super::DeclarationLocation>,
    name_location: super::DeclarationLocation,
    judgement: Result<super::retained::JudgedExpr, super::retained::MissingEvidence>,
}

#[cfg(any(test, feature = "test-utils"))]
impl Default for DeclarationSource {
    fn default() -> Self {
        let mut source = Self::authored(
            SourceSpan::dummy(),
            ModuleCallId::test_dummy_in("test.crn").location,
        );
        source.judgement = Ok(super::retained::value_dependent_judgement_for_test());
        source
    }
}

impl DeclarationSource {
    fn authored(span: SourceSpan, location: super::DeclarationLocation) -> Self {
        Self {
            file: location.file().path().to_path_buf(),
            span,
            name_location: location.clone(),
            location,
            value_location: None,
            judgement: super::retained::missing_judgement(),
        }
    }
}

/// A parser-authored source span used to retain declaration identity.
///
/// Module calls, their arguments, and declaration parameters share this
/// representation. Lines and columns are one-indexed, matching pest positions.
/// Calls expanded from one `for` body intentionally share the authored span
/// and are distinguished by the [`CallExpansion`] carried by
/// [`ModuleCall::id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceSpan {
    start_byte: usize,
    end_byte: usize,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    end_column: usize,
}

/// Source provenance for a resolved module argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgumentOrigin {
    Authored {
        key_span: SourceSpan,
        value_span: SourceSpan,
    },
    Defaulted,
}

impl SourceSpan {
    /// Capture a grammar-owned declaration header without exposing an offset
    /// constructor for diagnostic locations.
    pub(in crate::parser) fn from_block_header(
        pair: &pest::iterators::Pair<'_, super::Rule>,
        file: &super::PreprocessedFile,
    ) -> Self {
        use super::Rule;
        let keyword = match pair.as_rule() {
            Rule::arguments_block => "arguments",
            Rule::attributes_block => "attributes",
            Rule::exports_block => "exports",
            Rule::backend_block => "backend",
            Rule::moved_block => "moved",
            Rule::removed_block => "removed",
            Rule::import_state_block => "import",
            Rule::let_binding => "let",
            Rule::provider_block | Rule::provider_expr => {
                let name = pair.clone().into_inner().next().expect("provider name");
                return Self::from_preprocessed_range(
                    pair.as_span().start(),
                    name.as_span().end(),
                    file,
                );
            }
            _ => unreachable!("only declaration grammar has a block header"),
        };
        Self::from_preprocessed_range(
            pair.as_span().start(),
            pair.as_span().start() + keyword.len(),
            file,
        )
    }

    pub(in crate::parser) fn from_reference_prefix(
        pair: &pest::iterators::Pair<'_, super::Rule>,
        file: &super::PreprocessedFile,
    ) -> Self {
        if matches!(
            pair.as_rule(),
            super::Rule::postfix_expr | super::Rule::for_iterable
        ) {
            let mut inner = pair.clone().into_inner();
            let base = inner.next().expect("postfix grammar has a base");
            if let Some(selector) = inner.find(|p| p.as_rule() == super::Rule::field_access) {
                return Self::from_preprocessed_range(
                    base.as_span().start(),
                    selector.as_span().end(),
                    file,
                );
            }
        }
        let reference = if pair.as_rule() == super::Rule::variable_ref {
            pair.clone()
        } else {
            pair.clone()
                .into_inner()
                .flatten()
                .find(|p| p.as_rule() == super::Rule::variable_ref)
                .expect("reference syntax has a variable root")
        };
        let mut tokens = reference.into_inner();
        let root = tokens.next().expect("variable reference root");
        let selector = tokens
            .find(|p| p.as_rule() == super::Rule::field_access)
            .expect("access path has an attribute selector");
        Self::from_preprocessed_range(root.as_span().start(), selector.as_span().end(), file)
    }
    /// Build a parser-authored span and restore heredoc-collapsed positions.
    ///
    /// Pest's implicit skip may extend wrapper pairs through trailing trivia.
    /// The flattened inner tree still exposes leaf tokens and delimiter-ended
    /// compound tokens (including strings); their maximum end is the authored
    /// source end without lexing comments out of the raw source again.
    pub(in crate::parser) fn from_pest(
        pair: &pest::iterators::Pair<'_, crate::parser::Rule>,
        file: &crate::parser::PreprocessedFile,
    ) -> Self {
        if pair.as_rule() == super::Rule::interpolation {
            let span = pair.as_span();
            let start = file.original_position(span.start());
            // The exclusive end can map onto a heredoc's closing marker.
            // Its final included brace is an ASCII grammar delimiter.
            let end = file.original_position(span.end() - 1);
            return Self {
                start_byte: start.byte(),
                end_byte: end.byte() + 1,
                start_line: start.line(),
                start_column: start.column(),
                end_line: end.line(),
                end_column: end.column() + 1,
            };
        }
        if pair.as_rule() == super::Rule::if_expr {
            let span = pair.as_span();
            return Self::from_preprocessed_range(
                span.start(),
                span.end() - (pair.as_str().len() - pair.as_str().trim_end().len()),
                file,
            );
        }
        let range = Self::preprocessed_range(pair);
        Self::from_preprocessed_range(range.start, range.end, file)
    }

    pub(in crate::parser) fn preprocessed_range(
        pair: &pest::iterators::Pair<'_, crate::parser::Rule>,
    ) -> std::ops::Range<usize> {
        let span = pair.as_span();
        // Compound-atomic names keep a prefix pair for diagnostics, but their
        // silent numeric tails are still part of the same lexical token.
        if pair.as_rule() == super::Rule::namespaced_id {
            return span.start()..span.end();
        }
        let start = span.start();
        let token_end = pair
            .clone()
            .into_inner()
            .flatten()
            .filter(|inner| {
                inner.as_rule() == super::Rule::namespaced_id
                    || inner.clone().into_inner().next().is_none()
                    || matches!(
                        inner.as_str().as_bytes().last(),
                        Some(b'\'' | b'"' | b')' | b']' | b'}')
                    )
            })
            .map(|inner| inner.as_span().end())
            .max()
            .unwrap_or_else(|| span.end());
        // A compound token's closing delimiter is grammar punctuation rather
        // than an inner pair. Its pair ends exactly at that delimiter, unlike
        // declaration/value wrappers that can absorb trailing trivia.
        let end = if matches!(
            pair.as_rule(),
            crate::parser::Rule::module_call
                | crate::parser::Rule::function_call
                | crate::parser::Rule::index_access
                | crate::parser::Rule::for_expr
                | crate::parser::Rule::if_expr
                | crate::parser::Rule::resource_expr
                | crate::parser::Rule::anonymous_resource
                | crate::parser::Rule::read_resource_expr
                | crate::parser::Rule::wait_expr
        ) {
            span.end()
        } else {
            token_end
        };
        start..end
    }

    /// Build a span for a standalone parser fragment that has no heredoc
    /// preprocessing map. Production file parsing uses [`Self::from_pest`].
    pub(in crate::parser) fn from_unmapped_pest(
        pair: &pest::iterators::Pair<'_, crate::parser::Rule>,
    ) -> Self {
        let span = pair.as_span();
        let (start_line, start_column) = span.start_pos().line_col();
        let (end_line, end_column) = span.end_pos().line_col();
        Self {
            start_byte: span.start(),
            end_byte: span.end(),
            start_line,
            start_column,
            end_line,
            end_column,
        }
    }

    pub(crate) fn contains(self, other: Self) -> bool {
        self.start_byte <= other.start_byte && self.end_byte >= other.end_byte
    }

    pub(in crate::parser) fn from_interpolation_range(
        start_byte: usize,
        end_byte: usize,
        file: &super::PreprocessedFile,
    ) -> Self {
        // The constructor's grammar-owned range ends at the closing brace.
        // Map that included byte before advancing to its exclusive end, as a
        // heredoc's next position may belong to the closing marker.
        let Some(last) = end_byte.checked_sub(1).filter(|last| *last >= start_byte) else {
            return Self::from_preprocessed_range(start_byte, end_byte, file);
        };
        let mut span = Self::from_preprocessed_range(start_byte, last, file);
        span.end_byte += 1;
        span.end_column += 1;
        span
    }

    pub(in crate::parser) fn from_preprocessed_range(
        start_byte: usize,
        end_byte: usize,
        file: &crate::parser::PreprocessedFile,
    ) -> Self {
        let start = file.original_position(start_byte);
        let end = file.original_position(end_byte);
        Self {
            start_byte: start.byte(),
            end_byte: end.byte(),
            start_line: start.line(),
            start_column: start.column(),
            end_line: end.line(),
            end_column: end.column(),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) const fn dummy() -> Self {
        Self {
            start_byte: 0,
            end_byte: 1,
            start_line: 1,
            start_column: 1,
            end_line: 1,
            end_column: 2,
        }
    }

    pub const fn start_byte(self) -> usize {
        self.start_byte
    }

    pub const fn end_byte(self) -> usize {
        self.end_byte
    }

    pub const fn start_line(self) -> usize {
        self.start_line
    }

    pub const fn start_column(self) -> usize {
        self.start_column
    }

    pub const fn end_line(self) -> usize {
        self.end_line
    }

    pub const fn end_column(self) -> usize {
        self.end_column
    }
}

/// Source identity carried from parsing through module expansion.
///
/// Argument anchors travel with typed resolved arguments, not in a parallel
/// map keyed by an authored name.
///
/// ```compile_fail
/// use carina_core::parser::ModuleCallDiagnosticSource;
///
/// fn name_keyed_anchor(source: &ModuleCallDiagnosticSource) {
///     let _ = &source.argument_spans;
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleCallDiagnosticSource {
    pub id: ModuleCallId,
}

impl ModuleCallDiagnosticSource {
    pub fn file(&self) -> &Path {
        self.id.source_file()
    }

    pub fn call_span(&self) -> SourceSpan {
        self.id.call_span()
    }
}

/// Handle outputs awaiting the single post-expansion graph transition.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UnexpandedCompositionAttribute<B: BindingAddress = RelativeBindingName> {
    pub(crate) composition_binding: B,
    pub(crate) name: String,
    pub(crate) handle: UnexpandedResourceHandle<B>,
    pub(crate) declared_type: Option<ConsumerStaticType>,
    pub(crate) source_argument: Option<String>,
    pub(crate) source_file: PathBuf,
    pub(crate) source_span: SourceSpan,
}
impl<B: BindingAddress> UnexpandedCompositionAttribute<B> {
    fn map_bindings<C: BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> UnexpandedCompositionAttribute<C> {
        let Self {
            composition_binding,
            name,
            handle,
            declared_type,
            source_argument,
            source_file,
            source_span,
        } = self;
        UnexpandedCompositionAttribute {
            composition_binding: map(composition_binding),
            name,
            handle: handle.map_bindings(map),
            declared_type,
            source_argument,
            source_file,
            source_span,
        }
    }
}

impl UnexpandedCompositionAttribute<AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            composition_binding,
            name: _name,
            handle,
            declared_type: _declared_type,
            source_argument: _source_argument,
            source_file: _source_file,
            source_span: _source_span,
        } = self;
        *composition_binding = map(composition_binding);
        handle.map_absolute_bindings(map);
    }
}

/// Parser-only binding metadata that must survive directory fixed-point passes.
///
/// This type is public only because [`File`] is publicly constructible. Its
/// contents stay crate-private so evaluator-only handles cannot escape into the
/// runtime [`Value`] model.
#[derive(Debug, Clone)]
pub struct ParserBindingMetadata<B: BindingAddress = RelativeBindingName> {
    pub(crate) syntax: Box<super::SyntaxInventory<B>>,
    pub(crate) directive_findings: Vec<super::Located<crate::validation::ResourceDirectiveFinding>>,
    pub(crate) unexpanded_composition_attributes: Vec<UnexpandedCompositionAttribute<B>>,
    structural_handles: IndexMap<B, UnexpandedStructuralHandle<B>>,
    structural_aliases: IndexMap<B, UnexpandedStructuralHandle<B>>,
    value_structural_handles: IndexMap<B, UnexpandedStructuralHandleMetadata<B>>,
    resource_source_files: HashMap<ResourceId, PathBuf>,
    template_dependency_values: IndexMap<ResourceId, IndexMap<String, Value<ParserPlaceholder, B>>>,
    pending_function_type_checks: Vec<PendingFunctionTypeCheck<B>>,
}

/// Only lexical seed data participates in the directory fixed point.
/// Pending checks belong to the final pass's file, never to a seed snapshot.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParserSeedMetadata {
    structural_handles:
        IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>>,
    structural_aliases:
        IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>>,
    value_structural_handles:
        IndexMap<RelativeBindingName, UnexpandedStructuralHandleMetadata<RelativeBindingName>>,
}

impl crate::resource::SameContent for ParserSeedMetadata {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            structural_handles: left_structural_handles,
            structural_aliases: left_structural_aliases,
            value_structural_handles: left_value_structural_handles,
        } = self;
        let Self {
            structural_handles: right_structural_handles,
            structural_aliases: right_structural_aliases,
            value_structural_handles: right_value_structural_handles,
        } = other;
        left_structural_handles == right_structural_handles
            && left_structural_aliases == right_structural_aliases
            && crate::resource::SameContent::same_content(
                left_value_structural_handles,
                right_value_structural_handles,
            )
    }
}

pub(crate) trait BindingSeedMetadata {
    fn structural_handles(
        &self,
    ) -> &IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>>;
    fn structural_aliases(
        &self,
    ) -> &IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>>;
    fn value_structural_handles_by_name(
        &self,
        name: &str,
    ) -> Option<&UnexpandedStructuralHandleMetadata<RelativeBindingName>>;
}

impl BindingSeedMetadata for ParserBindingMetadata {
    fn structural_handles(
        &self,
    ) -> &IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>> {
        &self.structural_handles
    }
    fn structural_aliases(
        &self,
    ) -> &IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>> {
        &self.structural_aliases
    }
    fn value_structural_handles_by_name(
        &self,
        name: &str,
    ) -> Option<&UnexpandedStructuralHandleMetadata<RelativeBindingName>> {
        self.value_structural_handles.get(name)
    }
}

impl BindingSeedMetadata for ParserSeedMetadata {
    fn structural_handles(
        &self,
    ) -> &IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>> {
        &self.structural_handles
    }
    fn structural_aliases(
        &self,
    ) -> &IndexMap<RelativeBindingName, UnexpandedStructuralHandle<RelativeBindingName>> {
        &self.structural_aliases
    }
    fn value_structural_handles_by_name(
        &self,
        name: &str,
    ) -> Option<&UnexpandedStructuralHandleMetadata<RelativeBindingName>> {
        self.value_structural_handles.get(name)
    }
}

impl ParserSeedMetadata {
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&RelativeBindingName) -> bool) {
        self.structural_handles.retain(|name, _| keep(name));
        self.structural_aliases.retain(|name, _| keep(name));
        self.value_structural_handles.retain(|name, _| keep(name));
    }
    pub(crate) fn extend(&mut self, other: Self) {
        self.structural_handles.extend(other.structural_handles);
        self.structural_aliases.extend(other.structural_aliases);
        self.value_structural_handles
            .extend(other.value_structural_handles);
    }
}

impl ParserBindingMetadata {
    pub(crate) fn binding_seed_snapshot(&self) -> ParserSeedMetadata {
        ParserSeedMetadata {
            structural_handles: self.structural_handles.clone(),
            structural_aliases: self.structural_aliases.clone(),
            value_structural_handles: self.value_structural_handles.clone(),
        }
    }
}

impl<B: BindingAddress> Default for ParserBindingMetadata<B> {
    fn default() -> Self {
        Self {
            syntax: Default::default(),
            directive_findings: Vec::new(),
            unexpanded_composition_attributes: Vec::new(),
            structural_handles: IndexMap::new(),
            structural_aliases: IndexMap::new(),
            value_structural_handles: IndexMap::new(),
            resource_source_files: HashMap::new(),
            template_dependency_values: IndexMap::new(),
            pending_function_type_checks: Vec::new(),
        }
    }
}

/// A call whose body was evaluable during bootstrap parsing but whose dotted
/// parameter annotation needs provider schemas before it can be checked.
/// Kept parser-only so the computed result can drive structural parsing (for
/// example a `for` iterable) without silently dropping the later type check.
#[derive(Debug, Clone)]
pub(crate) struct PendingFunctionTypeCheck<B: BindingAddress = RelativeBindingName> {
    pub(crate) location: super::DeclarationLocation,
    pub(crate) evaluation: super::evaluation::EvaluationSite,
    pub(crate) function_name: String,
    pub(crate) arguments: Vec<FunctionArgument<ParserPlaceholder, B>>,
    pub(crate) source_line: usize,
    pub(crate) source_column: Option<usize>,
    pub(crate) source_file: Option<PathBuf>,
}

impl<B: BindingAddress> crate::resource::SameContent for PendingFunctionTypeCheck<B> {
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            location: left_location,
            evaluation: left_evaluation,
            function_name: left_function_name,
            arguments: left_arguments,
            source_line: left_source_line,
            source_column: left_source_column,
            source_file: left_source_file,
        } = self;
        let Self {
            location: right_location,
            evaluation: right_evaluation,
            function_name: right_function_name,
            arguments: right_arguments,
            source_line: right_source_line,
            source_column: right_source_column,
            source_file: right_source_file,
        } = other;
        left_location == right_location
            && left_evaluation == right_evaluation
            && left_function_name == right_function_name
            && crate::resource::SameContent::same_content(left_arguments, right_arguments)
            && left_source_line == right_source_line
            && left_source_column == right_source_column
            && left_source_file == right_source_file
    }
}

impl<B: BindingAddress> ParserBindingMetadata<B> {
    pub fn syntax(&self) -> &super::SyntaxInventory<B> {
        &self.syntax
    }
    pub(crate) fn structural_handles(&self) -> &IndexMap<B, UnexpandedStructuralHandle<B>> {
        &self.structural_handles
    }

    pub(crate) fn insert_for_handle(&mut self, binding: B, handle: UnexpandedStructuralHandle<B>) {
        assert!(handle.is_for_binding());
        self.structural_handles.insert(binding, handle);
    }

    pub(crate) fn insert_resource_source_file(&mut self, id: ResourceId, path: PathBuf) {
        self.resource_source_files.insert(id, path);
    }

    pub(crate) fn resource_source_file(&self, id: &ResourceId) -> Option<&Path> {
        self.resource_source_files.get(id).map(PathBuf::as_path)
    }

    pub(crate) fn insert_template_dependency_values(
        &mut self,
        id: ResourceId,
        values: IndexMap<String, Value<ParserPlaceholder, B>>,
    ) {
        self.template_dependency_values.insert(id, values);
    }

    pub(crate) fn template_dependency_values(
        &self,
        id: &ResourceId,
    ) -> Option<&IndexMap<String, Value<ParserPlaceholder, B>>> {
        self.template_dependency_values.get(id)
    }

    pub(crate) fn insert_pending_function_type_check(
        &mut self,
        check: PendingFunctionTypeCheck<B>,
    ) {
        // Evaluation may rediscover a parser-authored call without its column.
        // Retain the precise site, including distinct calls on the same line.
        if check.source_column.is_none()
            && self.pending_function_type_checks.iter().any(|existing| {
                existing.source_column.is_some()
                    && existing.function_name == check.function_name
                    && existing.source_line == check.source_line
                    && existing.source_file == check.source_file
            })
        {
            return;
        }
        if !self
            .pending_function_type_checks
            .iter()
            .any(|c| c.same_content(&check))
        {
            self.pending_function_type_checks.push(check);
        }
    }

    pub(crate) fn pending_function_type_checks(&self) -> &[PendingFunctionTypeCheck<B>] {
        &self.pending_function_type_checks
    }

    pub(crate) fn try_visit_values<E>(
        &self,
        visit: &mut impl FnMut(&Value<ParserPlaceholder, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        let Self {
            syntax: _syntax,
            directive_findings: _directive_findings,
            unexpanded_composition_attributes,
            structural_handles: _structural_handles,
            structural_aliases: _structural_aliases,
            value_structural_handles,
            resource_source_files: _resource_source_files,
            template_dependency_values,
            pending_function_type_checks,
        } = self;
        let _structural_outputs = unexpanded_composition_attributes;
        for metadata in value_structural_handles.values() {
            metadata.try_visit_values(visit)?;
        }
        for values in template_dependency_values.values() {
            for value in values.values() {
                visit(value)?;
            }
        }
        for check in pending_function_type_checks {
            for argument in &check.arguments {
                argument.try_visit_values(visit)?;
            }
        }
        Ok(())
    }

    pub(crate) fn set_pending_function_source_file(&mut self, path: &Path) {
        for check in &mut self.pending_function_type_checks {
            check.source_file = Some(path.to_path_buf());
        }
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&B) -> bool) {
        self.structural_handles.retain(|name, _| keep(name));
        self.structural_aliases.retain(|name, _| keep(name));
        self.value_structural_handles.retain(|name, _| keep(name));
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.syntax.extend(*other.syntax);
        // A module can contribute several instances of the same authored site.
        for finding in other.directive_findings {
            if !self.directive_findings.contains(&finding) {
                self.directive_findings.push(finding);
            }
        }
        self.directive_findings.sort_by(|left, right| {
            let left = left.location();
            let right = right.location();
            left.file().path().cmp(right.file().path()).then_with(|| {
                (left.span().start_line(), left.span().start_column())
                    .cmp(&(right.span().start_line(), right.span().start_column()))
            })
        });
        self.unexpanded_composition_attributes
            .extend(other.unexpanded_composition_attributes);
        self.structural_handles.extend(other.structural_handles);
        self.structural_aliases.extend(other.structural_aliases);
        self.value_structural_handles
            .extend(other.value_structural_handles);
        self.resource_source_files
            .extend(other.resource_source_files);
        self.template_dependency_values
            .extend(other.template_dependency_values);
        for check in other.pending_function_type_checks {
            self.insert_pending_function_type_check(check);
        }
    }
}

impl ParserBindingMetadata<RelativeBindingName> {
    pub(crate) fn insert_structural_handle(
        &mut self,
        name: String,
        handle: UnexpandedStructuralHandle<RelativeBindingName>,
    ) {
        self.structural_handles
            .insert(RelativeBindingName::new(name), handle);
    }

    pub(crate) fn insert_structural_alias(
        &mut self,
        name: String,
        handle: UnexpandedStructuralHandle<RelativeBindingName>,
    ) {
        self.structural_aliases
            .insert(RelativeBindingName::new(name), handle);
    }

    pub(crate) fn insert_value_structural_handles(
        &mut self,
        name: String,
        metadata: UnexpandedStructuralHandleMetadata<RelativeBindingName>,
    ) {
        self.value_structural_handles
            .insert(RelativeBindingName::new(name), metadata);
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> ParserBindingMetadata<AbsoluteBindingAddress> {
        let Self {
            syntax,
            directive_findings,
            unexpanded_composition_attributes,
            structural_handles,
            structural_aliases,
            value_structural_handles,
            resource_source_files,
            template_dependency_values,
            pending_function_type_checks,
        } = self;
        ParserBindingMetadata {
            syntax: Box::new((*syntax).map_bindings(resolve)),
            directive_findings,
            unexpanded_composition_attributes: unexpanded_composition_attributes
                .into_iter()
                .map(|attribute| attribute.map_bindings(resolve))
                .collect(),
            structural_handles: structural_handles
                .into_iter()
                .map(|(name, handle)| (resolve(name), handle.resolve_bindings(resolve)))
                .collect(),
            structural_aliases: structural_aliases
                .into_iter()
                .map(|(name, handle)| (resolve(name), handle.resolve_bindings(resolve)))
                .collect(),
            value_structural_handles: value_structural_handles
                .into_iter()
                .map(|(name, metadata)| (resolve(name), metadata.resolve_bindings(resolve)))
                .collect(),
            resource_source_files,
            template_dependency_values: template_dependency_values
                .into_iter()
                .map(|(id, values)| {
                    (
                        id,
                        values
                            .into_iter()
                            .map(|(name, value)| (name, value.resolve_bindings(resolve)))
                            .collect(),
                    )
                })
                .collect(),
            pending_function_type_checks: pending_function_type_checks
                .into_iter()
                .map(|check| {
                    let PendingFunctionTypeCheck {
                        location,
                        evaluation,
                        function_name,
                        arguments,
                        source_line,
                        source_column,
                        source_file,
                    } = check;
                    PendingFunctionTypeCheck {
                        location,
                        evaluation,
                        function_name,
                        arguments: arguments
                            .into_iter()
                            .map(|argument| argument.resolve_bindings(resolve))
                            .collect(),
                        source_line,
                        source_column,
                        source_file,
                    }
                })
                .collect(),
        }
    }
}

impl ParserBindingMetadata<AbsoluteBindingAddress> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            syntax,
            directive_findings: _directive_findings,
            unexpanded_composition_attributes,
            structural_handles,
            structural_aliases,
            value_structural_handles,
            resource_source_files: _resource_source_files,
            template_dependency_values,
            pending_function_type_checks,
        } = self;

        syntax.map_absolute_bindings(map);
        for attribute in unexpanded_composition_attributes {
            attribute.map_absolute_bindings(map);
        }
        let mut mapped_structural_handles = IndexMap::new();
        for (binding, mut handle) in std::mem::take(structural_handles) {
            let binding = map(&binding);
            handle.map_absolute_bindings(map);
            mapped_structural_handles.insert(binding, handle);
        }
        *structural_handles = mapped_structural_handles;

        let mut mapped_structural_aliases = IndexMap::new();
        for (binding, mut handle) in std::mem::take(structural_aliases) {
            let binding = map(&binding);
            handle.map_absolute_bindings(map);
            mapped_structural_aliases.insert(binding, handle);
        }
        *structural_aliases = mapped_structural_aliases;

        let mut mapped_value_structural_handles = IndexMap::new();
        for (binding, mut metadata) in std::mem::take(value_structural_handles) {
            let binding = map(&binding);
            metadata.map_absolute_bindings(map);
            mapped_value_structural_handles.insert(binding, metadata);
        }
        *value_structural_handles = mapped_value_structural_handles;

        for values in template_dependency_values.values_mut() {
            for value in values.values_mut() {
                value.map_absolute_bindings(map);
            }
        }

        for check in pending_function_type_checks {
            let PendingFunctionTypeCheck {
                location: _location,
                evaluation: _evaluation,
                function_name: _function_name,
                arguments,
                source_line: _source_line,
                source_column: _source_column,
                source_file: _source_file,
            } = check;
            for argument in arguments {
                argument.map_absolute_bindings(map);
            }
        }
    }
}

/// Metadata used to select a provider artifact, without configuration values.
///
/// ```compile_fail
/// use carina_core::parser::ProviderLoadingConfig;
/// fn attributes(config: &ProviderLoadingConfig) {
///     let _ = &config.attributes;
/// }
/// ```
///
/// ```compile_fail
/// use carina_core::parser::ProviderLoadingConfig;
/// fn default_tags(config: &ProviderLoadingConfig) {
///     let _ = &config.default_tags;
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderLoadingConfig {
    name: String,
    binding: Option<String>,
    source: Option<ProviderSource>,
    version: Option<VersionConstraint>,
    revision: Option<String>,
}

impl ProviderLoadingConfig {
    pub(in crate::parser) fn from_header_parts(
        name: String,
        binding: Option<String>,
        source: Option<ProviderSource>,
        version: Option<VersionConstraint>,
        revision: Option<String>,
    ) -> Self {
        Self {
            name,
            binding,
            source,
            version,
            revision,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn binding(&self) -> Option<&str> {
        self.binding.as_deref()
    }

    pub fn source(&self) -> Option<&ProviderSource> {
        self.source.as_ref()
    }

    pub fn version(&self) -> Option<&VersionConstraint> {
        self.version.as_ref()
    }

    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    pub fn is_default(&self) -> bool {
        self.binding.is_none()
    }
}

/// Provider configuration
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(bound(
    serialize = "P: ValueKind + serde::Serialize, B: serde::Serialize, V: serde::Serialize",
    deserialize = "P: ValueKind + serde::Deserialize<'de>, B: serde::Deserialize<'de>, V: serde::Deserialize<'de>"
))]
pub struct ProviderConfig<
    P: ValueKind = NoPlaceholder,
    B: BindingAddress = RelativeBindingName,
    V = super::ProviderConfigValue<P, B>,
> {
    pub name: String,
    pub attributes: super::ConfigurationAttributes<V>,
    /// Default tags to apply to all resources that support tags.
    /// Extracted from `default_tags = { ... }` in the provider block.
    #[serde(
        default,
        skip_serializing_if = "IndexMap::is_empty",
        deserialize_with = "super::ConfigurationAttributes::deserialize_literal"
    )]
    pub default_tags: super::ConfigurationAttributes<crate::resource::PublicValue<P, B>>,
    /// Provider source (e.g., "carina-rs/awscc", "github.com/carina-rs/carina-provider-awscc",
    /// or "file:///path/to/binary").
    /// Extracted from the provider block and not passed to the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ProviderSource>,
    /// Provider version constraint (e.g., "~0.5.0", "^1.2.0").
    /// Extracted from the provider block and not passed to the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<VersionConstraint>,
    /// Git revision (branch, tag, or commit SHA) to resolve the provider from CI artifacts.
    /// Mutually exclusive with `version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Non-literal well-known attributes (e.g. `default_tags = some_let.field`)
    /// drained and validated by the post-resolver finalize step. Invariant:
    /// empty after finalization. In-memory transit only — never serialized.
    #[serde(skip)]
    pub unresolved_attributes: super::ConfigurationAttributes<crate::resource::PublicValue<P, B>>,
    /// The sole source of truth for whether this entry is default or named.
    /// `Some(name)` identifies a named instance declared via
    /// `let <name> = provider <kind> { ... }`; `None` identifies the default
    /// instance produced by a top-level `provider <kind> { ... }` block.
    /// [`ProviderConfig::is_default`] derives its result from this field, and
    /// resources without an explicit provider directive route to the `None`
    /// (default) instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
}

impl<P: ValueKind, B: BindingAddress, V: crate::resource::DifferEq> crate::resource::DifferEq
    for ProviderConfig<P, B, V>
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            name: left_name,
            attributes: left_attributes,
            default_tags: left_default_tags,
            source: left_source,
            version: left_version,
            revision: left_revision,
            unresolved_attributes: left_unresolved_attributes,
            binding: left_binding,
        } = self;
        let Self {
            name: right_name,
            attributes: right_attributes,
            default_tags: right_default_tags,
            source: right_source,
            version: right_version,
            revision: right_revision,
            unresolved_attributes: right_unresolved_attributes,
            binding: right_binding,
        } = other;
        left_name == right_name
            && crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
            && crate::resource::DifferEq::differ_eq(left_default_tags, right_default_tags)
            && left_source == right_source
            && left_version == right_version
            && left_revision == right_revision
            && crate::resource::DifferEq::differ_eq(
                left_unresolved_attributes,
                right_unresolved_attributes,
            )
            && left_binding == right_binding
    }
}

impl<P: ValueKind + Eq, B: BindingAddress, V: crate::resource::SameContent>
    crate::resource::SameContent for ProviderConfig<P, B, V>
{
    fn same_content(&self, other: &Self) -> bool {
        let Self {
            name: left_name,
            attributes: left_attributes,
            default_tags: left_default_tags,
            source: left_source,
            version: left_version,
            revision: left_revision,
            unresolved_attributes: left_unresolved_attributes,
            binding: left_binding,
        } = self;
        let Self {
            name: right_name,
            attributes: right_attributes,
            default_tags: right_default_tags,
            source: right_source,
            version: right_version,
            revision: right_revision,
            unresolved_attributes: right_unresolved_attributes,
            binding: right_binding,
        } = other;
        left_name == right_name
            && crate::resource::SameContent::same_content(left_attributes, right_attributes)
            && crate::resource::SameContent::same_content(left_default_tags, right_default_tags)
            && left_source == right_source
            && left_version == right_version
            && left_revision == right_revision
            && crate::resource::SameContent::same_content(
                left_unresolved_attributes,
                right_unresolved_attributes,
            )
            && left_binding == right_binding
    }
}

impl<P: ValueKind, B: BindingAddress> ProviderConfig<P, B> {
    pub(crate) fn try_map_value_stage<
        Q: ValueKind,
        E: From<crate::resource::SecretInPublicPosition>,
    >(
        &self,
        map: &mut impl FnMut(&Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<ProviderConfig<Q, B>, E> {
        let ProviderConfig {
            name,
            attributes,
            default_tags,
            source,
            version,
            revision,
            unresolved_attributes,
            binding,
        } = self;
        let mapped_attributes = attributes
            .iter()
            .map(|(key, value)| value.try_map_stage(map).map(|value| (key.clone(), value)))
            .collect::<Result<_, E>>()?;
        let mut section =
            |values: &super::ConfigurationAttributes<crate::resource::PublicValue<P, B>>| {
                values
                    .iter()
                    .map(|(key, value)| {
                        let value =
                            crate::resource::PublicValue::admit(map(value)?).map_err(E::from)?;
                        Ok((key.clone(), value))
                    })
                    .collect::<Result<super::ConfigurationAttributes<_>, E>>()
            };
        Ok(ProviderConfig {
            name: name.clone(),
            attributes: mapped_attributes,
            default_tags: section(default_tags)?,
            source: source.clone(),
            version: version.clone(),
            revision: revision.clone(),
            unresolved_attributes: section(unresolved_attributes)?,
            binding: binding.clone(),
        })
    }
}

impl<P: ValueKind, B: BindingAddress, V> ProviderConfig<P, B, V> {
    /// Whether this entry is the kind's default instance.
    ///
    /// Default instances come from top-level `provider <kind> { ... }`
    /// blocks and have no binding. Named instances always carry the `let`
    /// binding that declared them.
    pub fn is_default(&self) -> bool {
        self.binding.is_none()
    }

    /// Project parser/runtime configuration down to the metadata needed to
    /// locate and construct a provider factory. Attribute values are
    /// deliberately excluded: factories read source/version/revision and
    /// binding identity, while configured values are consumed later by the
    /// provider instance.
    pub fn loading_projection(&self) -> ProviderLoadingConfig {
        let Self {
            name,
            attributes,
            default_tags,
            source,
            version,
            revision,
            unresolved_attributes,
            binding,
        } = self;
        let _configuration_values = (attributes, default_tags, unresolved_attributes);
        ProviderLoadingConfig::from_header_parts(
            name.clone(),
            binding.clone(),
            source.clone(),
            version.clone(),
            revision.clone(),
        )
    }
}

impl<B: BindingAddress> ProviderConfig<ParserPlaceholder, B> {
    fn into_expanded(
        self,
    ) -> Result<ProviderConfig<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(ProviderConfig {
            name: self.name,
            attributes: self
                .attributes
                .into_try_map(super::ProviderConfigValue::into_expanded)?,
            default_tags: self
                .default_tags
                .into_try_map(crate::resource::PublicValue::into_expanded)?,
            source: self.source,
            version: self.version,
            revision: self.revision,
            unresolved_attributes: self
                .unresolved_attributes
                .into_try_map(crate::resource::PublicValue::into_expanded)?,
            binding: self.binding,
        })
    }
}

/// Backend configuration for state storage
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BackendConfig<P: ValueKind = NoPlaceholder, B: BindingAddress = RelativeBindingName> {
    /// Backend type (e.g., "s3", "gcs", "local")
    pub backend_type: String,
    /// Backend-specific attributes
    pub attributes: super::ConfigurationAttributes<crate::resource::PublicValue<P, B>>,
    /// Parser-authored source spans for attribute keys. Runtime and saved-plan
    /// representations deliberately omit this diagnostic-only metadata.
    #[serde(skip)]
    pub attribute_spans: super::ConfigurationAttributes<SourceSpan>,
}

impl<B: BindingAddress> BackendConfig<ParserPlaceholder, B> {
    pub fn into_expanded(
        self,
    ) -> Result<BackendConfig<NoPlaceholder, B>, crate::resource::LeftoverPlaceholder> {
        Ok(BackendConfig {
            backend_type: self.backend_type,
            attributes: self
                .attributes
                .into_try_map(crate::resource::PublicValue::into_expanded)?,
            attribute_spans: self.attribute_spans,
        })
    }
}

impl<P: ValueKind> BackendConfig<P, RelativeBindingName> {
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn resolve_root(
        self,
        scope: &RootScope,
    ) -> BackendConfig<P, AbsoluteBindingAddress> {
        let Self {
            backend_type,
            attributes,
            attribute_spans,
        } = self;
        BackendConfig {
            backend_type,
            attributes: attributes
                .into_iter()
                .map(|(name, value)| {
                    (
                        name,
                        value.resolve_bindings(&mut |binding| scope.resolve(binding)),
                    )
                })
                .collect(),
            attribute_spans,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn resolve_root_for_test(self) -> BackendConfig<P, AbsoluteBindingAddress> {
        self.resolve_root(&RootScope::new())
    }
}

/// Upstream state reference: `let <binding> = upstream_state { source = "<dir>" }`.
///
/// Declares a read-only reference to another Carina configuration's state.
///
/// `source` is a directory path. Carina itself is directory-scoped, so every
/// sibling `.crn` file in a project (or module) shares the same base
/// directory; the resolution rule is simply:
///
/// - Absolute paths are used as-is.
/// - Relative paths are resolved against the **enclosing project or module
///   directory** — the one passed to `carina validate` / `plan` / `apply`,
///   or the module directory containing the `upstream_state` declaration.
///
/// Which specific `.crn` file inside that directory declares the
/// `upstream_state` does not affect resolution. The upstream's backend and
/// state file are derived from the upstream configuration itself.
#[derive(Debug, Clone)]
pub struct UpstreamState<B: BindingAddress = RelativeBindingName> {
    /// The binding name (e.g., "orgs")
    pub binding: B,
    /// Source directory (raw, unresolved path)
    pub source: std::path::PathBuf,
}

pub type ExpandedProviderConfig = ProviderConfig<NoPlaceholder, AbsoluteBindingAddress>;
pub type ExpandedBackendConfig = BackendConfig<NoPlaceholder, AbsoluteBindingAddress>;
pub type ExpandedStateBlock = StateBlock<NoPlaceholder, AbsoluteBindingAddress>;
pub type ExpandedUpstreamState = UpstreamState<AbsoluteBindingAddress>;

/// Typed `until` predicate captured at parse time. MVP supports the
/// `<binding>.<attr-path> == <value>` shape; future operators
/// (`!=`, `&&`/`||`, comparisons, `in`) will grow new variants here
/// without breaking existing fields.
///
/// `root` is the target binding and `attribute_segments` is the non-empty
/// dotted path beneath it. Keeping the root in the binding phase type prevents
/// module expansion from overlooking the predicate's binding-bearing slot.
///
/// `rhs` is the literal value to compare against, captured as a
/// `Value` so namespaced enums (`aws.acm.Certificate.Status.Issued`),
/// string literals, integers, booleans, and durations all flow into
/// the same predicate type.
///
#[derive(Debug, Clone)]
pub struct UntilPredicateAst<B: BindingAddress = RelativeBindingName> {
    pub root: B,
    pub attribute_segments: Vec<String>,
    pub rhs: crate::wait::WaitRhs<B>,
}

/// A `wait <target> { ... }` declaration captured during parse.
///
/// Carries the parsed surface form of the `until` predicate so plan
/// display can echo the user-authored expression verbatim, plus the
/// structured `until_predicate` for the differ / executor to lower
/// into `WaitPredicate`. `timeout_secs` is normalised to seconds
/// because `Duration` from carina#2824 already canonicalises that way.
///
/// See `notes/specs/2026-05-09-wait-construct-design.md`.
#[derive(Debug, Clone)]
pub struct WaitBinding<B: BindingAddress = RelativeBindingName> {
    /// The wait's binding name (e.g. `cert_issued`).
    pub binding: B,
    /// Identifier of the target resource binding (e.g. `cert`).
    pub target: B,
    /// Surface form of the `until` expression as the user wrote it
    /// (e.g. `"cert.status == aws.acm.Certificate.Status.Issued"`).
    pub until_raw: String,
    /// Structured predicate for the differ / executor to consume.
    pub until_predicate: UntilPredicateAst<B>,
    /// Optional user override of the wait timeout, in whole seconds. When
    /// `None` the differ falls back to the target schema's default.
    pub timeout_secs: Option<u64>,
    /// Additional ordering edges declared via `depends_on = [...]`. The
    /// ordering machinery itself is shared with the per-resource
    /// `directives.depends_on` (carina#2823).
    pub depends_on: super::UnexpandedDependencies<B>,
    /// Source line of the `wait` keyword. Used by diagnostics.
    pub line: usize,
    pub declaration: super::DeclarationProvenance,
}

impl WaitBinding<AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        let Self {
            binding,
            target,
            until_raw: _until_raw,
            until_predicate,
            timeout_secs: _timeout_secs,
            depends_on,
            line: _line,
            declaration: _declaration,
        } = self;
        *binding = map(binding);
        *target = map(target);
        let UntilPredicateAst {
            root,
            attribute_segments: _attribute_segments,
            rhs: _rhs,
        } = until_predicate;
        *root = map(root);
        // A wait RHS is a closed scalar operand and cannot contain bindings.
        depends_on.map_absolute_bindings(map);
    }
}

/// An export parameter as seen post-inference (#2360 stage 2).
///
/// `static_type` retains whether the effective type came from an annotation or
/// rhs inference, plus any typed reason why checking is unavailable.
#[derive(Debug, Clone)]
pub struct InferredExportParam<
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    pub name: String,
    pub static_type: ExportStaticType,
    pub value: Option<crate::resource::PublicValue<P, B>>,
    pub(crate) source: DeclarationSource,
}

impl<P: ValueKind, B: BindingAddress> InferredExportParam<P, B> {
    pub fn name_location(&self) -> &super::DeclarationLocation {
        &self.source.name_location
    }
    pub(crate) fn from_parsed(
        parameter: &ParsedExportParam<P, B>,
        static_type: ExportStaticType,
        value: Option<crate::resource::PublicValue<P, B>>,
    ) -> Self {
        Self {
            name: parameter.name.clone(),
            static_type,
            value,
            source: parameter.source.clone(),
        }
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(
        name: impl Into<String>,
        static_type: ExportStaticType,
        value: Option<Value<P, B>>,
    ) -> Self {
        Self {
            name: name.into(),
            static_type,
            value: value.map(|value| {
                crate::resource::PublicValue::admit(value).expect("fixture export must be public")
            }),
            source: DeclarationSource::default(),
        }
    }
    pub fn source_span(&self) -> SourceSpan {
        self.source.span
    }
    pub fn source_file(&self) -> &Path {
        &self.source.file
    }
    pub(crate) fn declaration_source(&self) -> DeclarationSource {
        self.source.clone()
    }
}

impl<P: ValueKind + PartialEq, B: BindingAddress> ExportParamLike<P, B>
    for InferredExportParam<P, B>
{
    fn value_location(&self) -> Option<&super::DeclarationLocation> {
        self.source.value_location.as_ref()
    }
    fn judgement(&self) -> Result<&super::retained::JudgedExpr, &super::retained::MissingEvidence> {
        self.source.judgement.as_ref()
    }
    fn attach_judgement(&mut self, report: &super::retained::ExpressionReport<B>) {
        self.source.judgement = self
            .source
            .value_location
            .as_ref()
            .ok_or_else(|| super::retained::MissingEvidence::new("declaration value location"))
            .and_then(|location| report.expression(location))
            .cloned();
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn value(&self) -> Option<&Value<P, B>> {
        self.value.as_ref().map(|value| value.as_value())
    }
    fn handle(&self) -> Option<&UnexpandedResourceHandle<B>> {
        None
    }
    fn type_check_location(&self) -> &super::DeclarationLocation {
        &self.source.location
    }
    fn source_file(&self) -> &Path {
        &self.source.file
    }
    fn source_span(&self) -> SourceSpan {
        self.source.span
    }
    fn replace_value(&mut self, value: crate::resource::PublicValue<P, B>) {
        self.value = Some(value);
    }
    fn type_expr_opt(&self) -> Option<&TypeExpr> {
        self.static_type.known()
    }
    fn type_expr_opt_mut(&mut self) -> Option<&mut TypeExpr> {
        match &mut self.static_type {
            ExportStaticType::Declared(type_expr) => Some(type_expr),
            ExportStaticType::Inferred(crate::static_type::StaticType::Known(type_expr)) => {
                Some(type_expr)
            }
            ExportStaticType::Inferred(crate::static_type::StaticType::Unchecked(_reason)) => None,
        }
    }
    fn inference_failed(&self) -> bool {
        matches!(
            self.static_type,
            ExportStaticType::Inferred(crate::static_type::StaticType::Unchecked(
                crate::static_type::InferredUncheckedReason::InferenceFailed(_)
            ))
        )
    }
}

impl<B: BindingAddress> IntoExpandedExportParam<B> for InferredExportParam<ParserPlaceholder, B> {
    type Expanded = InferredExportParam<NoPlaceholder, B>;

    fn collect_leftover_placeholders(
        &self,
        errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
    ) {
        let Self {
            name,
            static_type,
            value,
            source,
        } = self;
        let _static_type = (static_type, source);
        if let Some(value) = value {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::Export { name: name.clone() },
                LeftoverPlaceholderPolicy::REJECT_ALL,
                errors,
            );
        }
    }

    fn into_expanded(self) -> Result<Self::Expanded, crate::resource::LeftoverPlaceholder> {
        let Self {
            name,
            static_type,
            value,
            source,
        } = self;
        Ok(InferredExportParam {
            name: name.clone(),
            static_type,
            source,
            value: value
                .map(crate::resource::PublicValue::into_expanded)
                .transpose()
                .map_err(|error| error.in_export(name))?,
        })
    }
}

impl<P: ValueKind + PartialEq> ResolveExportBindingPhase<P>
    for InferredExportParam<P, RelativeBindingName>
{
    type Absolute = InferredExportParam<P, AbsoluteBindingAddress>;

    fn resolve_export_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> Self::Absolute {
        InferredExportParam {
            name: self.name,
            static_type: self.static_type,
            source: self.source,
            value: self.value.map(|value| value.resolve_bindings(resolve)),
        }
    }
}

/// Deferred-loop bodies before the module-resolution seam.
#[derive(Debug, Clone)]
pub struct ParsedDeferredForPhase<
    P: ValueKind = ParserPlaceholder,
    B: BindingAddress = RelativeBindingName,
> {
    pub(crate) expressions: Vec<ParsedDeferredForExpression<P, B>>,
}

impl<P: ValueKind, B: BindingAddress> Default for ParsedDeferredForPhase<P, B> {
    fn default() -> Self {
        Self {
            expressions: Vec::new(),
        }
    }
}

/// Resource-only deferred loops carried by a finalized file.
#[derive(Debug, Clone)]
pub struct ResolvedDeferredForExpressions<
    P: ValueKind = NoPlaceholder,
    T: ValueKind = LoopSlot,
    B: BindingAddress = AbsoluteBindingAddress,
>(Vec<DeferredForExpression<ModuleSource, P, T, B>>);

impl<P: ValueKind, T: ValueKind, B: BindingAddress> ResolvedDeferredForExpressions<P, T, B> {
    pub fn as_slice(&self) -> &[DeferredForExpression<ModuleSource, P, T, B>] {
        &self.0
    }

    pub fn iter(&self) -> std::slice::Iter<'_, DeferredForExpression<ModuleSource, P, T, B>> {
        self.0.iter()
    }

    pub fn iter_mut(
        &mut self,
    ) -> std::slice::IterMut<'_, DeferredForExpression<ModuleSource, P, T, B>> {
        self.0.iter_mut()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn empty_like(&self) -> Self {
        Self(Vec::new())
    }

    pub fn partition(
        self,
        mut predicate: impl FnMut(&DeferredForExpression<ModuleSource, P, T, B>) -> bool,
    ) -> (Self, Self) {
        let (selected, retained) = self.0.into_iter().partition(|item| predicate(item));
        (Self(selected), Self(retained))
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn from_expressions_for_test(
        expressions: impl IntoIterator<Item = DeferredForExpression<ModuleSource, P, T, B>>,
    ) -> Self {
        Self(expressions.into_iter().collect())
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn pop(&mut self) -> Option<DeferredForExpression<ModuleSource, P, T, B>> {
        self.0.pop()
    }

    pub(crate) fn remove(&mut self, index: usize) -> DeferredForExpression<ModuleSource, P, T, B> {
        self.0.remove(index)
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    pub fn append_finalized(&mut self, other: Self) {
        self.extend(other);
    }
}

impl<P: ValueKind, T: ValueKind, B: BindingAddress> std::ops::Index<usize>
    for ResolvedDeferredForExpressions<P, T, B>
{
    type Output = DeferredForExpression<ModuleSource, P, T, B>;

    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl<P: ValueKind, T: ValueKind, B: BindingAddress> std::ops::Deref
    for ResolvedDeferredForExpressions<P, T, B>
{
    type Target = [DeferredForExpression<ModuleSource, P, T, B>];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<P: ValueKind, T: ValueKind, B: BindingAddress> IntoIterator
    for ResolvedDeferredForExpressions<P, T, B>
{
    type Item = DeferredForExpression<ModuleSource, P, T, B>;
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, P: ValueKind, T: ValueKind, B: BindingAddress> IntoIterator
    for &'a ResolvedDeferredForExpressions<P, T, B>
{
    type Item = &'a DeferredForExpression<ModuleSource, P, T, B>;
    type IntoIter = std::slice::Iter<'a, DeferredForExpression<ModuleSource, P, T, B>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Deferred-loop phase reached only by module-resolution finalization.
#[derive(Debug, Clone)]
pub struct ResolvedDeferredForPhase<
    P: ValueKind = NoPlaceholder,
    T: ValueKind = LoopSlot,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    pub(crate) expressions: ResolvedDeferredForExpressions<P, T, B>,
}

impl<P: ValueKind, T: ValueKind, B: BindingAddress> Default for ResolvedDeferredForPhase<P, T, B> {
    fn default() -> Self {
        Self {
            expressions: ResolvedDeferredForExpressions(Vec::new()),
        }
    }
}

mod deferred_for_phase_private {
    pub trait Sealed {}
}

pub trait DeferredForPhaseTraversal<
    P: ValueKind = ParserPlaceholder,
    T: ValueKind = P,
    B: BindingAddress = RelativeBindingName,
>: deferred_for_phase_private::Sealed
{
    type DeferredRef<'a, S: 'a>: Copy
    where
        Self: 'a,
        P: 'a,
        T: 'a,
        B: 'a;

    fn resource_refs(
        &self,
    ) -> Box<dyn Iterator<Item = ResourceRef<'_, ModuleSource, P, T, Self, B>> + '_>
    where
        Self: Sized;

    /// Analysis also inspects parser-side read templates before their iterable
    /// becomes known. The general resource walk intentionally omits them.
    fn analysis_resource_refs(
        &self,
    ) -> Box<dyn Iterator<Item = ResourceRef<'_, ModuleSource, P, T, Self, B>> + '_>
    where
        Self: Sized,
    {
        self.resource_refs()
    }

    fn authored_slots_mut(
        &mut self,
    ) -> Box<dyn Iterator<Item = (&ResourceId, &mut super::retained::AuthoredSlots<B>)> + '_>;

    fn resource_muts(&mut self) -> Box<dyn Iterator<Item = ResourceMut<'_, P, T, B>> + '_>
    where
        Self: Sized;

    fn sites(&self) -> Box<dyn Iterator<Item = DeferredForSite<'_, P, B>> + '_>;

    fn deferred_iterable<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a Value<P, B>
    where
        P: 'a,
        T: 'a;

    fn deferred_binding<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a ForBinding
    where
        P: 'a,
        T: 'a;

    fn deferred_header<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a str
    where
        P: 'a,
        T: 'a;

    fn deferred_line<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> usize
    where
        P: 'a,
        T: 'a;
}

pub trait ParserDeferredForPhaseAudit<B: BindingAddress = RelativeBindingName>:
    DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>
{
    fn try_visit_values_for_module_if_audit<E>(
        &self,
        visit: &mut impl FnMut(&Value<ParserPlaceholder, B>) -> Result<(), E>,
    ) -> Result<(), E>;
}

impl<P: ValueKind, B: BindingAddress> deferred_for_phase_private::Sealed
    for ParsedDeferredForPhase<P, B>
{
}

impl<P: ValueKind, B: BindingAddress> DeferredForPhaseTraversal<P, P, B>
    for ParsedDeferredForPhase<P, B>
{
    type DeferredRef<'a, S: 'a>
        = &'a ParsedDeferredForExpression<P, B>
    where
        P: 'a,
        B: 'a;

    fn analysis_resource_refs(
        &self,
    ) -> Box<dyn Iterator<Item = ResourceRef<'_, ModuleSource, P, P, Self, B>> + '_> {
        Box::new(
            self.expressions
                .iter()
                .filter_map(|deferred| match deferred.body() {
                    DeferredForBody::Resource(resource) => {
                        Some(ResourceRef::Deferred { resource, deferred })
                    }
                    DeferredForBody::Read(source) => Some(ResourceRef::DataSource(source)),
                    DeferredForBody::ModuleCall(_) => None,
                }),
        )
    }

    fn resource_refs(
        &self,
    ) -> Box<dyn Iterator<Item = ResourceRef<'_, ModuleSource, P, P, Self, B>> + '_> {
        Box::new(
            self.expressions
                .iter()
                .filter_map(|deferred| match deferred.body() {
                    DeferredForBody::Resource(resource) => {
                        Some(ResourceRef::Deferred { resource, deferred })
                    }
                    DeferredForBody::Read(_) | DeferredForBody::ModuleCall(_) => None,
                }),
        )
    }

    fn authored_slots_mut(
        &mut self,
    ) -> Box<dyn Iterator<Item = (&ResourceId, &mut super::retained::AuthoredSlots<B>)> + '_> {
        Box::new(
            self.expressions
                .iter_mut()
                .filter_map(|deferred| match &mut deferred.body {
                    DeferredForBody::Resource(resource) => {
                        Some((&resource.resource.id, &mut resource.resource.authored_slots))
                    }
                    DeferredForBody::Read(source) => Some((&source.id, &mut source.authored_slots)),
                    DeferredForBody::ModuleCall(_) => None,
                }),
        )
    }

    fn resource_muts(&mut self) -> Box<dyn Iterator<Item = ResourceMut<'_, P, P, B>> + '_> {
        Box::new(
            self.expressions
                .iter_mut()
                .filter_map(|deferred| match &mut deferred.body {
                    DeferredForBody::Resource(resource) => {
                        let resource = resource.as_resource_mut();
                        Some(ResourceMut::Deferred {
                            id: &resource.id,
                            attributes: &mut resource.attributes,
                            declaration: &mut resource.declaration,
                            authored_slots: &mut resource.authored_slots,
                        })
                    }
                    DeferredForBody::Read(_) | DeferredForBody::ModuleCall(_) => None,
                }),
        )
    }

    fn sites(&self) -> Box<dyn Iterator<Item = DeferredForSite<'_, P, B>> + '_> {
        Box::new(
            self.expressions
                .iter()
                .map(ParsedDeferredForExpression::site),
        )
    }

    fn deferred_iterable<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a Value<P, B>
    where
        P: 'a,
    {
        &deferred.iterable
    }

    fn deferred_binding<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a ForBinding {
        &deferred.binding
    }

    fn deferred_header<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a str {
        &deferred.header
    }

    fn deferred_line<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> usize {
        deferred.line()
    }
}

impl<B: BindingAddress> ParserDeferredForPhaseAudit<B>
    for ParsedDeferredForPhase<ParserPlaceholder, B>
{
    fn try_visit_values_for_module_if_audit<E>(
        &self,
        visit: &mut impl FnMut(&Value<ParserPlaceholder, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        for expression in &self.expressions {
            visit(&expression.iterable)?;
            match expression.body() {
                DeferredForBody::Resource(resource) => {
                    for value in resource.attributes().values() {
                        visit(value)?;
                    }
                }
                DeferredForBody::Read(data_source) => {
                    for value in data_source.attributes.values() {
                        visit(value)?;
                    }
                }
                DeferredForBody::ModuleCall(call) => {
                    call.try_visit_values_for_module_if_audit(visit)?;
                }
            }
        }
        Ok(())
    }
}

impl<P: ValueKind, T: ValueKind, B: BindingAddress> deferred_for_phase_private::Sealed
    for ResolvedDeferredForPhase<P, T, B>
{
}

impl<P: ValueKind, T: ValueKind, B: BindingAddress> DeferredForPhaseTraversal<P, T, B>
    for ResolvedDeferredForPhase<P, T, B>
{
    type DeferredRef<'a, S: 'a>
        = &'a DeferredForExpression<S, P, T, B>
    where
        P: 'a,
        T: 'a,
        B: 'a;

    fn resource_refs(
        &self,
    ) -> Box<dyn Iterator<Item = ResourceRef<'_, ModuleSource, P, T, Self, B>> + '_> {
        Box::new(
            self.expressions
                .iter()
                .map(|deferred| ResourceRef::Deferred {
                    resource: deferred.template_resource(),
                    deferred,
                }),
        )
    }

    fn authored_slots_mut(
        &mut self,
    ) -> Box<dyn Iterator<Item = (&ResourceId, &mut super::retained::AuthoredSlots<B>)> + '_> {
        Box::new(self.expressions.iter_mut().map(|deferred| {
            (
                &deferred.template_resource.resource.id,
                &mut deferred.template_resource.resource.authored_slots,
            )
        }))
    }

    fn resource_muts(&mut self) -> Box<dyn Iterator<Item = ResourceMut<'_, P, T, B>> + '_> {
        Box::new(self.expressions.iter_mut().map(|deferred| {
            let resource = deferred.template_resource.as_resource_mut();
            ResourceMut::Deferred {
                id: &resource.id,
                attributes: &mut resource.attributes,
                declaration: &mut resource.declaration,
                authored_slots: &mut resource.authored_slots,
            }
        }))
    }

    fn sites(&self) -> Box<dyn Iterator<Item = DeferredForSite<'_, P, B>> + '_> {
        Box::new(self.expressions.iter().map(DeferredForExpression::site))
    }

    fn deferred_iterable<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a Value<P, B>
    where
        P: 'a,
        T: 'a,
    {
        &deferred.iterable
    }

    fn deferred_binding<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a ForBinding
    where
        P: 'a,
        T: 'a,
    {
        &deferred.binding
    }

    fn deferred_header<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> &'a str
    where
        P: 'a,
        T: 'a,
    {
        &deferred.header
    }

    fn deferred_line<'a, S: 'a>(deferred: Self::DeferredRef<'a, S>) -> usize
    where
        P: 'a,
        T: 'a,
    {
        deferred.line()
    }
}

impl<B: BindingAddress> ParserDeferredForPhaseAudit<B>
    for ResolvedDeferredForPhase<ParserPlaceholder, ParserPlaceholder, B>
{
    fn try_visit_values_for_module_if_audit<E>(
        &self,
        visit: &mut impl FnMut(&Value<ParserPlaceholder, B>) -> Result<(), E>,
    ) -> Result<(), E> {
        for expression in &self.expressions {
            visit(&expression.iterable)?;
            for value in expression.attributes().values() {
                visit(value)?;
            }
        }
        Ok(())
    }
}

pub(crate) trait AbsoluteDeferredForPhaseMap<P: ValueKind, T: ValueKind> {
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    );
}

impl<P: ValueKind> AbsoluteDeferredForPhaseMap<P, P>
    for ParsedDeferredForPhase<P, AbsoluteBindingAddress>
{
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        for expression in &mut self.expressions {
            expression.map_absolute_bindings(map);
        }
    }
}

impl<P: ValueKind, T: ValueKind> AbsoluteDeferredForPhaseMap<P, T>
    for ResolvedDeferredForPhase<P, T, AbsoluteBindingAddress>
{
    fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        for expression in self.expressions.iter_mut() {
            expression.map_absolute_bindings(map);
        }
    }
}

/// Parse result, generic over export parameters, ordinary values, template
/// values, and the deferred-loop phase.
#[derive(Debug, Clone)]
pub struct File<
    E,
    P: ValueKind = ParserPlaceholder,
    T: ValueKind = P,
    D = ParsedDeferredForPhase<P, RelativeBindingName>,
    B: BindingAddress = RelativeBindingName,
> {
    pub providers: Vec<ProviderConfig<P, B>>,
    pub resources: Vec<Resource<ModuleSource, P, B>>,
    pub data_sources: Vec<DataSource<ModuleSource, P, B>>,
    pub compositions: Vec<LiveComposition<P, B>>,
    pub variables: IndexMap<String, crate::resource::PublicValue<P, B>>,
    pub uses: Vec<UseStatement>,
    pub module_calls: Vec<ModuleCall<P, B>>,
    pub arguments: Vec<ArgumentParameter<TypeExpr, P, B>>,
    pub attribute_params: Vec<AttributeParameter<TypeExpr, P, B>>,
    pub export_params: Vec<E>,
    pub backend: Option<BackendConfig<P, B>>,
    pub state_blocks: Vec<StateBlock<P, B>>,
    pub user_functions: IndexMap<String, UserFunction<B>>,
    pub upstream_states: Vec<UpstreamState<B>>,
    pub wait_bindings: Vec<WaitBinding<B>>,
    pub requires: Vec<RequireBlock<P, B>>,
    pub structural_bindings: HashSet<B>,
    pub parser_binding_metadata: ParserBindingMetadata<B>,
    pub(crate) parsed_binding_uses: ParsedBindingUses<B>,
    pub warnings: Vec<ParseWarning>,
    pub(crate) deferred_for_phase: D,
    /// Carries the deferred-template placeholder stage even when `D` is an
    /// opaque phase parameter. The marker has no runtime representation.
    pub(crate) template_placeholder: std::marker::PhantomData<fn() -> T>,
    pub deferred_module_ifs: Vec<super::DeferredStructuralIf<P, B>>,
    pub(crate) authored_inputs: Option<std::sync::Arc<crate::input_rules::AuthoredInputs>>,
    pub expansion_trace: crate::resource::ExpansionTrace,
}

pub type ParsedFile = File<
    ParsedExportParam<ParserPlaceholder, RelativeBindingName>,
    ParserPlaceholder,
    ParserPlaceholder,
    ParsedDeferredForPhase<ParserPlaceholder, RelativeBindingName>,
    RelativeBindingName,
>;

pub type InferredFile = File<
    InferredExportParam<ParserPlaceholder, RelativeBindingName>,
    ParserPlaceholder,
    ParserPlaceholder,
    ParsedDeferredForPhase<ParserPlaceholder, RelativeBindingName>,
    RelativeBindingName,
>;

pub type ModuleResolvedFile<E, B = AbsoluteBindingAddress> = File<
    E,
    ParserPlaceholder,
    ParserPlaceholder,
    ResolvedDeferredForPhase<ParserPlaceholder, ParserPlaceholder, B>,
    B,
>;

pub type ModuleResolvedParsedFile =
    ModuleResolvedFile<ParsedExportParam<ParserPlaceholder, AbsoluteBindingAddress>>;

pub type ModuleResolvedInferredExportParam =
    InferredExportParam<ParserPlaceholder, AbsoluteBindingAddress>;
pub type ModuleResolvedInferredFile = ModuleResolvedFile<ModuleResolvedInferredExportParam>;

pub type RootBindingResolvedFile<E> = File<
    E,
    ParserPlaceholder,
    ParserPlaceholder,
    ParsedDeferredForPhase<ParserPlaceholder, AbsoluteBindingAddress>,
    AbsoluteBindingAddress,
>;
pub type RootBindingResolvedParsedFile =
    RootBindingResolvedFile<ParsedExportParam<ParserPlaceholder, AbsoluteBindingAddress>>;
pub type RootBindingResolvedInferredFile =
    RootBindingResolvedFile<InferredExportParam<ParserPlaceholder, AbsoluteBindingAddress>>;

pub type ExpandedFile<E> = File<
    E,
    NoPlaceholder,
    LoopSlot,
    ResolvedDeferredForPhase<NoPlaceholder, LoopSlot, AbsoluteBindingAddress>,
    AbsoluteBindingAddress,
>;

pub type ExpandedParsedFile =
    ExpandedFile<ParsedExportParam<NoPlaceholder, AbsoluteBindingAddress>>;
pub type ExpandedParsedExportParam = ParsedExportParam<NoPlaceholder, AbsoluteBindingAddress>;
pub type ExpandedInferredFile =
    ExpandedFile<InferredExportParam<NoPlaceholder, AbsoluteBindingAddress>>;
pub type ExpandedInferredExportParam = InferredExportParam<NoPlaceholder, AbsoluteBindingAddress>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParserPlaceholderBoundary {
    ExpandedFile,
    ModuleDefinition,
}

impl<E, P, T, D, B> Default for File<E, P, T, D, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
    D: Default,
{
    fn default() -> Self {
        Self {
            providers: Vec::new(),
            resources: Vec::new(),
            data_sources: Vec::new(),
            compositions: Vec::new(),
            variables: IndexMap::new(),
            uses: Vec::new(),
            module_calls: Vec::new(),
            arguments: Vec::new(),
            attribute_params: Vec::new(),
            export_params: Vec::new(),
            backend: None,
            state_blocks: Vec::new(),
            user_functions: IndexMap::new(),
            upstream_states: Vec::new(),
            wait_bindings: Vec::new(),
            requires: Vec::new(),
            structural_bindings: HashSet::new(),
            parser_binding_metadata: ParserBindingMetadata::default(),
            parsed_binding_uses: ParsedBindingUses::default(),
            warnings: Vec::new(),
            deferred_for_phase: D::default(),
            template_placeholder: std::marker::PhantomData,
            deferred_module_ifs: Vec::new(),
            expansion_trace: crate::resource::ExpansionTrace::new(),
            authored_inputs: None,
        }
    }
}

type CapturedTemplateDependencyValues<B> =
    Vec<(ResourceId, IndexMap<String, Value<ParserPlaceholder, B>>)>;

impl<E, B: BindingAddress>
    File<E, ParserPlaceholder, ParserPlaceholder, ParsedDeferredForPhase<ParserPlaceholder, B>, B>
{
    pub(crate) fn capture_template_dependency_values(&mut self) {
        fn capture_deferred<B: BindingAddress>(
            deferred: &super::DeferredStructuralIf<ParserPlaceholder, B>,
            captured: &mut CapturedTemplateDependencyValues<B>,
        ) {
            for branch in deferred.branches() {
                match branch {
                    DeferredIfBody::Resource(resource) => {
                        captured.push((resource.id.clone(), resource.attributes.clone()));
                    }
                    DeferredIfBody::DataSource(data_source) => {
                        captured.push((data_source.id.clone(), data_source.attributes.clone()));
                    }
                    DeferredIfBody::ModuleCall(_) => {}
                }
            }
        }

        let mut captured =
            self.resources
                .iter()
                .map(|resource| (resource.id.clone(), resource.attributes.clone()))
                .chain(
                    self.data_sources.iter().map(|data_source| {
                        (data_source.id.clone(), data_source.attributes.clone())
                    }),
                )
                .chain(
                    self.deferred_for_phase.expressions.iter().filter_map(
                        |deferred| match &deferred.body {
                            DeferredForBody::Resource(resource) => {
                                Some((resource.id().clone(), resource.attributes().clone()))
                            }
                            DeferredForBody::Read(data_source) => {
                                Some((data_source.id.clone(), data_source.attributes.clone()))
                            }
                            DeferredForBody::ModuleCall(_) => None,
                        },
                    ),
                )
                .collect::<Vec<_>>();
        for deferred in &self.deferred_module_ifs {
            capture_deferred(deferred, &mut captured);
        }
        for (id, values) in captured {
            self.parser_binding_metadata
                .insert_template_dependency_values(id, values);
        }
    }

    pub fn parsed_deferred_for_expressions(
        &self,
    ) -> &[ParsedDeferredForExpression<ParserPlaceholder, B>] {
        &self.deferred_for_phase.expressions
    }

    pub fn deferred_for_scope_reference_sites(
        &self,
    ) -> impl Iterator<Item = DeferredForSite<'_, ParserPlaceholder, B>> {
        self.deferred_for_phase
            .expressions
            .iter()
            .filter(|expression| expression.iterable_state.checks_scope())
            .map(ParsedDeferredForExpression::site)
    }

    pub(crate) fn parsed_deferred_for_expressions_mut(
        &mut self,
    ) -> &mut Vec<ParsedDeferredForExpression<ParserPlaceholder, B>> {
        &mut self.deferred_for_phase.expressions
    }

    pub fn into_parsed_deferred_for_expressions(
        self,
    ) -> Vec<ParsedDeferredForExpression<ParserPlaceholder, B>> {
        self.deferred_for_phase.expressions
    }

    pub(crate) fn set_loop_binding_scope(
        &mut self,
        binding_scope: std::collections::BTreeSet<String>,
    ) {
        let binding_scope = std::sync::Arc::new(binding_scope);
        for resource in &mut self.resources {
            resource
                .loop_provenance
                .set_binding_scope(std::sync::Arc::clone(&binding_scope));
        }
        for call in &mut self.module_calls {
            if let Some(origin) = call.loop_origin_mut() {
                origin.set_binding_scope(std::sync::Arc::clone(&binding_scope));
            }
        }
        for deferred in &mut self.deferred_for_phase.expressions {
            deferred.set_loop_binding_scope(std::sync::Arc::clone(&binding_scope));
            match &mut deferred.body {
                DeferredForBody::Resource(resource) => resource
                    .loop_provenance_mut()
                    .set_binding_scope(std::sync::Arc::clone(&binding_scope)),
                DeferredForBody::Read(_) | DeferredForBody::ModuleCall(_) => {}
            }
        }
        for deferred in &mut self.deferred_module_ifs {
            for branch in deferred.branches_mut() {
                match branch {
                    DeferredIfBody::Resource(resource) => resource
                        .loop_provenance
                        .set_binding_scope(std::sync::Arc::clone(&binding_scope)),
                    DeferredIfBody::DataSource(_) => {}
                    DeferredIfBody::ModuleCall(call) => {
                        if let Some(origin) = call.loop_origin_mut() {
                            origin.set_binding_scope(std::sync::Arc::clone(&binding_scope));
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn empty_with_parsed_binding_uses(
        parsed_binding_uses: ParsedBindingUses<B>,
    ) -> Self {
        Self {
            parsed_binding_uses,
            ..Self::default()
        }
    }

    pub(crate) fn merge_from(&mut self, source: Self) {
        let File {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses,
            module_calls,
            arguments,
            attribute_params,
            export_params,
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase,
            template_placeholder: _,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs: _,
        } = source;

        self.authored_inputs = None;
        self.providers.extend(providers);
        self.resources.extend(resources);
        self.data_sources.extend(data_sources);
        self.compositions.extend(compositions);
        self.variables.extend(variables);
        self.uses.extend(uses);
        self.module_calls.extend(module_calls);
        self.arguments.extend(arguments);
        self.attribute_params.extend(attribute_params);
        self.export_params.extend(export_params);
        self.state_blocks.extend(state_blocks);
        self.user_functions.extend(user_functions);
        self.upstream_states.extend(upstream_states);
        self.wait_bindings.extend(wait_bindings);
        self.requires.extend(requires);
        self.structural_bindings.extend(structural_bindings);
        self.parser_binding_metadata.extend(parser_binding_metadata);
        self.parsed_binding_uses.extend(parsed_binding_uses);
        self.warnings.extend(warnings);
        self.deferred_for_phase
            .expressions
            .extend(deferred_for_phase.expressions);
        self.deferred_module_ifs.extend(deferred_module_ifs);
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: distinct leaf keys have fixed incoming-over-existing precedence
        for (leaf, call_sites) in expansion_trace.leaf_to_call_sites {
            self.expansion_trace.record(leaf, call_sites);
        }
        if let Some(backend) = backend {
            self.backend = Some(backend);
        }
    }

    pub(crate) fn map_deferred_for_phase<A>(
        self,
        map: impl FnOnce(
            Vec<ParsedDeferredForExpression<ParserPlaceholder, B>>,
        ) -> (
            Vec<DeferredForExpression<ModuleSource, ParserPlaceholder, ParserPlaceholder, B>>,
            A,
        ),
    ) -> (ModuleResolvedFile<E, B>, A) {
        let File {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses,
            module_calls,
            arguments,
            attribute_params,
            export_params,
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase,
            template_placeholder,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs,
        } = self;
        let (expressions, auxiliary) = map(deferred_for_phase.expressions);
        (
            File {
                providers,
                resources,
                data_sources,
                compositions,
                variables,
                uses,
                module_calls,
                arguments,
                attribute_params,
                export_params,
                backend,
                state_blocks,
                user_functions,
                upstream_states,
                wait_bindings,
                requires,
                structural_bindings,
                parser_binding_metadata,
                parsed_binding_uses,
                warnings,
                deferred_for_phase: ResolvedDeferredForPhase {
                    expressions: ResolvedDeferredForExpressions(expressions),
                },
                template_placeholder,
                deferred_module_ifs,
                expansion_trace,
                authored_inputs,
            },
            auxiliary,
        )
    }
}

impl<E, P> File<E, P, P, ParsedDeferredForPhase<P, RelativeBindingName>, RelativeBindingName>
where
    P: ValueKind,
    E: ResolveExportBindingPhase<P>,
{
    pub(crate) fn resolve_root(
        self,
        scope: &RootScope,
    ) -> File<
        E::Absolute,
        P,
        P,
        ParsedDeferredForPhase<P, AbsoluteBindingAddress>,
        AbsoluteBindingAddress,
    > {
        self.resolve_bindings(&mut |binding| scope.resolve(binding))
    }

    #[cfg(feature = "test-utils")]
    pub fn resolve_root_for_test(
        self,
    ) -> File<
        E::Absolute,
        P,
        P,
        ParsedDeferredForPhase<P, AbsoluteBindingAddress>,
        AbsoluteBindingAddress,
    > {
        self.resolve_root(&RootScope::new())
    }

    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> File<
        E::Absolute,
        P,
        P,
        ParsedDeferredForPhase<P, AbsoluteBindingAddress>,
        AbsoluteBindingAddress,
    > {
        let File {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses,
            module_calls,
            arguments,
            attribute_params,
            export_params,
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase,
            template_placeholder,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs,
        } = self;

        File {
            providers: providers
                .into_iter()
                .map(|provider| {
                    let ProviderConfig {
                        name,
                        attributes,
                        default_tags,
                        source,
                        version,
                        revision,
                        unresolved_attributes,
                        binding,
                    } = provider;
                    ProviderConfig {
                        name,
                        attributes: attributes
                            .into_iter()
                            .map(|(name, value)| (name, value.resolve_bindings(resolve)))
                            .collect(),
                        default_tags: default_tags
                            .into_iter()
                            .map(|(name, value)| (name, value.resolve_bindings(resolve)))
                            .collect(),
                        source,
                        version,
                        revision,
                        unresolved_attributes: unresolved_attributes
                            .into_iter()
                            .map(|(name, value)| (name, value.resolve_bindings(resolve)))
                            .collect(),
                        binding,
                    }
                })
                .collect(),
            resources: resources
                .into_iter()
                .map(|resource| resource.resolve_bindings(resolve))
                .collect(),
            data_sources: data_sources
                .into_iter()
                .map(|data_source| data_source.resolve_bindings(resolve))
                .collect(),
            compositions: compositions
                .into_iter()
                .map(|composition| composition.resolve_bindings(resolve))
                .collect(),
            variables: variables
                .into_iter()
                .map(|(name, value)| (name, value.resolve_bindings(resolve)))
                .collect(),
            uses,
            module_calls: module_calls
                .into_iter()
                .map(|call| call.resolve_bindings(resolve))
                .collect(),
            arguments: arguments
                .into_iter()
                .map(|argument| {
                    let ArgumentParameter {
                        name,
                        static_type,
                        default,
                        description,
                        validations,
                    } = argument;
                    ArgumentParameter {
                        name,
                        static_type,
                        default: default.map(|value| value.resolve_bindings(resolve)),
                        description,
                        validations: validations
                            .into_iter()
                            .map(|validation| {
                                let ValidationBlock {
                                    condition,
                                    error_message,
                                    source,
                                } = validation;
                                ValidationBlock {
                                    condition: condition.resolve_bindings(resolve),
                                    error_message,
                                    source,
                                }
                            })
                            .collect(),
                    }
                })
                .collect(),
            attribute_params: attribute_params
                .into_iter()
                .map(|attribute| {
                    let AttributeParameter {
                        name,
                        static_type,
                        value,
                        source,
                    } = attribute;
                    AttributeParameter {
                        name,
                        static_type,
                        value: value.map(|value| value.resolve_bindings(resolve)),
                        source,
                    }
                })
                .collect(),
            export_params: export_params
                .into_iter()
                .map(|export| export.resolve_export_bindings(resolve))
                .collect(),
            backend: backend.map(|backend| {
                let BackendConfig {
                    backend_type,
                    attributes,
                    attribute_spans,
                } = backend;
                BackendConfig {
                    backend_type,
                    attributes: attributes
                        .into_iter()
                        .map(|(name, value)| (name, value.resolve_bindings(resolve)))
                        .collect(),
                    attribute_spans,
                }
            }),
            state_blocks: state_blocks
                .into_iter()
                .map(|block| match block {
                    StateBlock::Import {
                        to,
                        to_location,
                        id,
                    } => StateBlock::Import {
                        to,
                        to_location,
                        id: id.resolve_bindings(resolve),
                    },
                    StateBlock::Removed { from } => StateBlock::Removed { from },
                    StateBlock::Moved { addresses } => StateBlock::Moved { addresses },
                })
                .collect(),
            user_functions: user_functions
                .into_iter()
                .map(|(name, function)| (name, function.map_bindings(resolve)))
                .collect(),
            upstream_states: upstream_states
                .into_iter()
                .map(|upstream| {
                    let UpstreamState { binding, source } = upstream;
                    UpstreamState {
                        binding: resolve(binding),
                        source,
                    }
                })
                .collect(),
            wait_bindings: wait_bindings
                .into_iter()
                .map(|wait| {
                    let WaitBinding {
                        binding,
                        target,
                        until_raw,
                        until_predicate,
                        timeout_secs,
                        depends_on,
                        line,
                        declaration,
                    } = wait;
                    let UntilPredicateAst {
                        root,
                        attribute_segments,
                        rhs,
                    } = until_predicate;
                    WaitBinding {
                        binding: resolve(binding),
                        target: resolve(target),
                        until_raw,
                        until_predicate: UntilPredicateAst {
                            root: resolve(root),
                            attribute_segments,
                            rhs: rhs.rebind(),
                        },
                        timeout_secs,
                        depends_on: depends_on.resolve_bindings(resolve),
                        line,
                        declaration,
                    }
                })
                .collect(),
            requires: requires
                .into_iter()
                .map(|require| {
                    let RequireBlock {
                        condition,
                        error_message,
                        source,
                    } = require;
                    RequireBlock {
                        condition: condition.resolve_bindings(resolve),
                        error_message,
                        source,
                    }
                })
                .collect(),
            structural_bindings: structural_bindings.into_iter().map(&mut *resolve).collect(),
            parser_binding_metadata: parser_binding_metadata.resolve_bindings(resolve),
            parsed_binding_uses: parsed_binding_uses.resolve_bindings(resolve),
            warnings,
            deferred_for_phase: ParsedDeferredForPhase {
                expressions: deferred_for_phase
                    .expressions
                    .into_iter()
                    .map(|deferred| deferred.resolve_bindings(resolve))
                    .collect(),
            },
            template_placeholder,
            deferred_module_ifs: deferred_module_ifs
                .into_iter()
                .map(|deferred| deferred.resolve_bindings(resolve))
                .collect(),
            expansion_trace,
            authored_inputs,
        }
    }
}

impl<E, P, T, D> File<E, P, T, D, AbsoluteBindingAddress>
where
    P: ValueKind,
    T: ValueKind,
    E: ExportParamLike<P, AbsoluteBindingAddress>,
{
    /// Rewrite every expanded graph address held by a file, including
    /// composition identities, their call paths, and pending handle outputs.
    ///
    /// The exhaustive destructure is intentional: adding a top-level slot
    /// forces this traversal to classify it before the crate compiles.
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) where
        D: AbsoluteDeferredForPhaseMap<P, T>,
    {
        let File {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses: _uses,
            module_calls,
            arguments,
            attribute_params,
            export_params,
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings: _warnings,
            deferred_for_phase,
            template_placeholder: _template_placeholder,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs: _authored_inputs,
        } = self;

        for provider in providers {
            let ProviderConfig {
                name: _name,
                attributes,
                default_tags,
                source: _source,
                version: _version,
                revision: _revision,
                unresolved_attributes,
                binding: _binding,
            } = provider;
            for value in attributes.values_mut() {
                value.map_absolute_bindings(map);
            }
            for value in default_tags.values_mut() {
                value.map_absolute_bindings(map);
            }
            for value in unresolved_attributes.values_mut() {
                value.map_absolute_bindings(map);
            }
        }
        for resource in resources {
            resource.map_absolute_bindings(map);
        }
        for data_source in data_sources {
            data_source.map_absolute_bindings(map);
        }
        for composition in compositions {
            composition.map_absolute_bindings(map);
        }
        for value in variables.values_mut() {
            value.map_absolute_bindings(map);
        }
        for call in module_calls {
            call.map_absolute_bindings(map);
        }
        for argument in arguments {
            let ArgumentParameter {
                name: _name,
                static_type: _static_type,
                default,
                description: _description,
                validations,
            } = argument;
            if let Some(default) = default {
                default.map_absolute_bindings(map);
            }
            for validation in validations {
                let ValidationBlock {
                    condition,
                    error_message: _error_message,
                    source: _source,
                } = validation;
                condition.map_absolute_bindings(map);
            }
        }
        for attribute in attribute_params {
            let AttributeParameter {
                name: _name,
                static_type: _static_type,
                value,
                source: _source,
            } = attribute;
            if let Some(value) = value {
                value.map_absolute_bindings(map);
            }
        }
        for export in export_params {
            if let Some(value) = export.value() {
                let mut value = value.clone();
                value.map_absolute_bindings(map);
                export.replace_value(
                    crate::resource::PublicValue::admit(value)
                        .expect("identity remapping preserves public exports"),
                );
            }
        }
        if let Some(backend) = backend {
            let BackendConfig {
                backend_type: _backend_type,
                attributes,
                attribute_spans: _attribute_spans,
            } = backend;
            for value in attributes.values_mut() {
                value.map_absolute_bindings(map);
            }
        }
        for block in state_blocks {
            match block {
                StateBlock::Import {
                    to: _to,
                    to_location: _to_location,
                    id,
                } => id.map_absolute_bindings(map),
                StateBlock::Removed { from: _from } => {}
                StateBlock::Moved {
                    addresses: _addresses,
                } => {}
            }
        }
        for function in user_functions.values_mut() {
            *function = function.clone().map_bindings(&mut |binding| map(&binding));
        }
        for upstream in upstream_states {
            let UpstreamState {
                binding,
                source: _source,
            } = upstream;
            *binding = map(binding);
        }
        for wait in wait_bindings {
            wait.map_absolute_bindings(map);
        }
        for require in requires {
            let RequireBlock {
                condition,
                error_message: _error_message,
                source: _source,
            } = require;
            condition.map_absolute_bindings(map);
        }
        *structural_bindings = std::mem::take(structural_bindings)
            .into_iter()
            .map(|binding| map(&binding))
            .collect();
        parser_binding_metadata.map_absolute_bindings(map);
        parsed_binding_uses.map_absolute_bindings(map);
        deferred_for_phase.map_absolute_bindings(map);
        for deferred in deferred_module_ifs {
            deferred.map_absolute_bindings(map);
        }
        expansion_trace.map_absolute_bindings(map);
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl<E>
    File<
        E,
        ParserPlaceholder,
        ParserPlaceholder,
        ParsedDeferredForPhase<ParserPlaceholder, RelativeBindingName>,
        RelativeBindingName,
    >
where
    E: ResolveExportBindingPhase<ParserPlaceholder>,
    E::Absolute: IntoExpandedExportParam<AbsoluteBindingAddress>,
{
    /// Unit-test convenience for fixtures that do not exercise the module
    /// resolver itself. Production callers must cross the resolver's typed
    /// deferred-body finalization seam before publishing an expanded file.
    pub fn into_expanded(
        self,
        schemas: &crate::schema::SchemaRegistry,
        context: &super::ProviderContext,
    ) -> Result<
        ExpandedFile<<E::Absolute as IntoExpandedExportParam<AbsoluteBindingAddress>>::Expanded>,
        crate::resource::ExpansionError,
    > {
        let mut known_bindings = self
            .structural_binding_names()
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        known_bindings.extend(self.variables.keys().cloned());
        known_bindings.sort_unstable();
        known_bindings.dedup();
        let authored = self.resolve_root(&RootScope::new());
        let (resolved, errors) = authored.map_deferred_for_phase(|pending| {
            let mut resolved = Vec::with_capacity(pending.len());
            let mut errors = Vec::new();
            for expression in pending {
                match expression.into_resource_expression(&known_bindings) {
                    Ok(expression) => resolved.push(expression),
                    Err(error) => errors.push(error),
                }
            }
            (resolved, errors)
        });
        assert!(
            errors.is_empty(),
            "test fixture bypassed deferred-body finalization with unsupported bodies: {errors:?}"
        );
        resolved.into_expanded(schemas, context)
    }
}

impl<E, P, T, D, B> File<E, P, T, D, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
{
    /// Populate fixture resources while keeping parser-owned metadata private.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn with_resources_for_test(
        mut self,
        resources: Vec<Resource<ModuleSource, P, B>>,
    ) -> Self {
        self.resources = resources;
        self
    }

    pub fn bare_binding_uses(&self) -> &ParsedBindingUses<B> {
        &self.parsed_binding_uses
    }

    pub(crate) fn try_visit_bare_binding_values<A>(
        &self,
        visit: &mut impl FnMut(&Value<ParserPlaceholder, B>) -> Result<(), A>,
    ) -> Result<(), A> {
        self.parsed_binding_uses.try_visit_values(visit)
    }

    pub(crate) fn assert_module_if_audit_classifies_every_field(&self) {
        let File {
            providers: _providers,
            resources: _resources,
            data_sources: _data_sources,
            compositions: _compositions,
            variables: _variables,
            uses: _uses,
            module_calls: _module_calls,
            arguments: _arguments,
            attribute_params: _attribute_params,
            export_params: _export_params,
            backend: _backend,
            state_blocks: _state_blocks,
            user_functions: _user_functions,
            upstream_states: _upstream_states,
            wait_bindings: _wait_bindings,
            requires: _requires,
            structural_bindings: _structural_bindings,
            parser_binding_metadata: _parser_binding_metadata,
            parsed_binding_uses: _parsed_binding_uses,
            warnings: _warnings,
            deferred_for_phase: _deferred_for_phase,
            template_placeholder: _template_placeholder,
            deferred_module_ifs: _deferred_module_ifs,
            expansion_trace: _expansion_trace,
            authored_inputs: _authored_inputs,
        } = self;
    }

    /// Clone saved resolver input without requiring its export representation to be Clone.
    /// The observer supplies a storage-only export view; no source facts are minted.
    #[cfg(feature = "test-utils")]
    pub(crate) fn clone_for_resolver_observer<'a, F>(
        &'a self,
        mut export: impl FnMut(&'a E) -> F,
    ) -> File<F, P, T, D, B>
    where
        D: Clone,
    {
        let Self {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses,
            module_calls,
            arguments,
            attribute_params,
            export_params,
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase,
            template_placeholder,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs,
        } = self;
        File {
            providers: providers.clone(),
            resources: resources.clone(),
            data_sources: data_sources.clone(),
            compositions: compositions.clone(),
            variables: variables.clone(),
            uses: uses.clone(),
            module_calls: module_calls.clone(),
            arguments: arguments.clone(),
            attribute_params: attribute_params.clone(),
            export_params: export_params.iter().map(&mut export).collect(),
            backend: backend.clone(),
            state_blocks: state_blocks.clone(),
            user_functions: user_functions.clone(),
            upstream_states: upstream_states.clone(),
            wait_bindings: wait_bindings.clone(),
            requires: requires.clone(),
            structural_bindings: structural_bindings.clone(),
            parser_binding_metadata: parser_binding_metadata.clone(),
            parsed_binding_uses: parsed_binding_uses.clone(),
            warnings: warnings.clone(),
            deferred_for_phase: deferred_for_phase.clone(),
            template_placeholder: *template_placeholder,
            deferred_module_ifs: deferred_module_ifs.clone(),
            expansion_trace: expansion_trace.clone(),
            authored_inputs: authored_inputs.clone(),
        }
    }

    pub fn map_export_params<F>(self, f: impl FnOnce(Vec<E>) -> Vec<F>) -> File<F, P, T, D, B> {
        let File {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses,
            module_calls,
            arguments,
            attribute_params,
            export_params,
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase,
            template_placeholder,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs,
        } = self;

        File {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses,
            module_calls,
            arguments,
            attribute_params,
            export_params: f(export_params),
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase,
            template_placeholder,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs,
        }
    }

    pub fn iter_top_level_resources(
        &self,
    ) -> impl Iterator<Item = TopLevelResourceRef<'_, ModuleSource, P, B>> {
        self.resources
            .iter()
            .map(TopLevelResourceRef::Resource)
            .chain(
                self.compositions
                    .iter()
                    .map(TopLevelResourceRef::LiveComposition),
            )
            .chain(
                self.data_sources
                    .iter()
                    .map(TopLevelResourceRef::DataSource),
            )
    }

    pub fn upstream_binding_names(&self) -> HashSet<&str> {
        self.upstream_states
            .iter()
            .map(|upstream| upstream.binding.as_str())
            .collect()
    }
}

impl<E, P, T, D, B> File<E, P, T, D, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
    D: DeferredForPhaseTraversal<P, T, B>,
{
    pub fn iter_all_resources(
        &self,
    ) -> impl Iterator<Item = ResourceRef<'_, ModuleSource, P, T, D, B>> {
        self.resources
            .iter()
            .map(ResourceRef::Resource)
            .chain(self.compositions.iter().map(ResourceRef::LiveComposition))
            .chain(self.data_sources.iter().map(ResourceRef::DataSource))
            .chain(self.deferred_for_phase.resource_refs())
            .chain(
                self.deferred_module_ifs
                    .iter()
                    .flat_map(|deferred| deferred.branches())
                    .filter_map(|branch| match branch {
                        DeferredIfBody::Resource(resource) => Some(ResourceRef::Resource(resource)),
                        DeferredIfBody::DataSource(data_source) => {
                            Some(ResourceRef::DataSource(data_source))
                        }
                        DeferredIfBody::ModuleCall(_) => None,
                    }),
            )
    }

    pub fn iter_all_resources_mut(&mut self) -> impl Iterator<Item = ResourceMut<'_, P, T, B>> {
        self.resources
            .iter_mut()
            .map(ResourceMut::Resource)
            .chain(
                self.compositions
                    .iter_mut()
                    .map(ResourceMut::LiveComposition),
            )
            .chain(self.data_sources.iter_mut().map(ResourceMut::DataSource))
            .chain(self.deferred_for_phase.resource_muts())
            .chain(
                self.deferred_module_ifs
                    .iter_mut()
                    .flat_map(|deferred| deferred.branches_mut())
                    .filter_map(|branch| match branch {
                        DeferredIfBody::Resource(resource) => Some(ResourceMut::Resource(resource)),
                        DeferredIfBody::DataSource(data_source) => {
                            Some(ResourceMut::DataSource(data_source))
                        }
                        DeferredIfBody::ModuleCall(_) => None,
                    }),
            )
    }

    pub fn deferred_for_sites(&self) -> impl Iterator<Item = DeferredForSite<'_, P, B>> {
        self.deferred_for_phase.sites()
    }
}

fn directive_element_type(expression: &super::retained::JudgedExpr) -> Option<TypeExpr> {
    match expression.static_type().ok()? {
        TypeExpr::List(element) | TypeExpr::Map(element) => Some(*element.clone()),
        _ => None,
    }
}

impl<E, B: BindingAddress, D> File<E, ParserPlaceholder, ParserPlaceholder, D, B>
where
    D: DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    /// Diagnose lifecycle values without publishing a resolved resource. A
    /// standalone module may retain its argument slots until instantiated.
    pub fn directive_resolution_errors(
        &self,
        boundary: ParserPlaceholderBoundary,
        schemas: &crate::schema::SchemaRegistry,
        context: &super::ProviderContext,
    ) -> Result<Vec<crate::resource::DirectiveResolutionError>, super::retained::MissingEvidence>
    {
        let allow_arguments = boundary == ParserPlaceholderBoundary::ModuleDefinition;
        let arguments = self
            .arguments
            .iter()
            .map(|argument| (argument.name.as_str(), &argument.static_type))
            .collect();
        let report = self.expression_report();
        let mut seen = HashSet::new();
        let mut errors = Vec::new();
        for resource in self.iter_all_resources() {
            let (id, directives, kind, loop_template, element_type, argument_iterable, iterable) =
                match resource {
                    ResourceRef::Resource(resource) => (
                        &resource.id,
                        Some(&resource.directives),
                        crate::schema::SchemaKind::Resource,
                        false,
                        None,
                        false,
                        None,
                    ),
                    ResourceRef::DataSource(source) => (
                        &source.id,
                        Some(&source.directives),
                        crate::schema::SchemaKind::DataSource,
                        false,
                        None,
                        false,
                        None,
                    ),
                    ResourceRef::Deferred { resource, deferred } => {
                        let iterable = D::deferred_iterable(deferred);
                        (
                            resource.id(),
                            Some(resource.directives()),
                            crate::schema::SchemaKind::Resource,
                            true,
                            match self
                                .deferred_for_sites()
                                .find(|site| std::ptr::eq(site.iterable, iterable))
                                .ok_or_else(|| {
                                    super::retained::MissingEvidence::new("deferred iterable site")
                                })?
                                .iterable_location
                            {
                                Some(location) => directive_element_type(
                                    report.for_resource(resource.id())?.expression(location)?,
                                ),
                                None => None,
                            },
                            super::contains_module_argument_matching(iterable, &mut |_| true),
                            Some(iterable),
                        )
                    }
                    ResourceRef::LiveComposition(composition) => (
                        composition.id.as_ref(),
                        None,
                        crate::schema::SchemaKind::Resource,
                        false,
                        None,
                        false,
                        None,
                    ),
                };
            if let Some(directives) = directives {
                for mut error in directives.resolution_errors(
                    id,
                    crate::resource::ProviderDirectiveSchema::for_id(schemas, id, kind),
                    loop_template && !allow_arguments,
                    element_type.as_ref(),
                    iterable,
                    context,
                ) {
                    if allow_arguments
                        && error.pending_bool_module_argument(
                            &arguments,
                            element_type.as_ref(),
                            argument_iterable,
                        )
                    {
                        continue;
                    }
                    if seen.insert(error.diagnostic_key()) {
                        errors.push(error);
                    }
                }
            }
        }
        Ok(errors)
    }
}

impl<E, B: BindingAddress, D> File<E, ParserPlaceholder, ParserPlaceholder, D, B>
where
    D: ParserDeferredForPhaseAudit<B>,
{
    pub(crate) fn try_visit_deferred_for_values_for_module_if_audit<A>(
        &self,
        visit: &mut impl FnMut(&Value<ParserPlaceholder, B>) -> Result<(), A>,
    ) -> Result<(), A> {
        self.deferred_for_phase
            .try_visit_values_for_module_if_audit(visit)
    }
}

impl<E, P, T, B> File<E, P, T, ResolvedDeferredForPhase<P, T, B>, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
{
    pub fn deferred_for_expressions(&self) -> &ResolvedDeferredForExpressions<P, T, B> {
        &self.deferred_for_phase.expressions
    }

    pub fn deferred_for_expressions_mut(&mut self) -> &mut ResolvedDeferredForExpressions<P, T, B> {
        &mut self.deferred_for_phase.expressions
    }

    pub fn take_deferred_for_expressions(&mut self) -> ResolvedDeferredForExpressions<P, T, B> {
        let empty = self.deferred_for_phase.expressions.empty_like();
        std::mem::replace(&mut self.deferred_for_phase.expressions, empty)
    }

    pub fn replace_deferred_for_expressions(
        &mut self,
        expressions: ResolvedDeferredForExpressions<P, T, B>,
    ) -> ResolvedDeferredForExpressions<P, T, B> {
        std::mem::replace(&mut self.deferred_for_phase.expressions, expressions)
    }

    pub fn into_deferred_for_expressions(self) -> ResolvedDeferredForExpressions<P, T, B> {
        self.deferred_for_phase.expressions
    }
}

impl<E, P, T, D, B> File<E, P, T, D, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
{
    /// Every non-variable binding name declared in the file.
    ///
    /// This intentionally excludes `variables`: parser-side variables
    /// include both plain value `let`s and placeholder entries for
    /// structural `let`s. Callers that need the complete in-scope set
    /// should union this with `variables`; callers that need to classify
    /// plain value lets can use this as the exclusion set.
    pub(crate) fn structural_binding_names(&self) -> HashSet<&str> {
        let mut names = HashSet::new();
        names.extend(self.iter_top_level_resources().filter_map(|r| r.binding()));
        names.extend(self.arguments.iter().map(|a| a.name.as_str()));
        names.extend(
            self.module_calls
                .iter()
                .filter_map(|c| c.binding_name.as_ref().map(BindingAddress::as_str)),
        );
        names.extend(
            self.deferred_module_ifs
                .iter()
                .flat_map(|deferred| deferred.branches())
                .filter_map(DeferredIfBody::binding),
        );
        names.extend(self.upstream_states.iter().map(|u| u.binding.as_str()));
        names.extend(self.wait_bindings.iter().map(|w| w.binding.as_str()));
        names.extend(self.uses.iter().map(|u| u.alias.as_str()));
        names.extend(self.user_functions.keys().map(String::as_str));
        names.extend(self.providers.iter().filter_map(|p| p.binding.as_deref()));
        names.extend(self.structural_bindings.iter().map(BindingAddress::as_str));
        names.extend(
            self.parser_binding_metadata
                .structural_handles()
                .keys()
                .map(BindingAddress::as_str),
        );
        names
    }

    /// Consume `self` and yield the top-level nodes as owned
    /// [`GraphNode`]s.
    ///
    /// The owned counterpart to
    /// [`iter_top_level_resources`](Self::iter_top_level_resources):
    /// when a caller needs to take ownership of the three typed slices
    /// and treat them uniformly (post-expansion plan-engine paths,
    /// ownership transfer into intermediate representations), this
    /// returns a single `Iterator<Item = GraphNode>` instead of three
    /// parallel `Vec`s. Deferred for-expression templates are excluded
    /// for the same reason as the borrowing iterator above.
    pub fn into_graph_nodes(self) -> impl Iterator<Item = GraphNode>
    where
        GraphNode: From<Resource<ModuleSource, P, B>>
            + From<LiveComposition<P, B>>
            + From<DataSource<ModuleSource, P, B>>,
    {
        self.resources
            .into_iter()
            .map(GraphNode::from)
            .chain(self.compositions.into_iter().map(GraphNode::from))
            .chain(self.data_sources.into_iter().map(GraphNode::from))
    }

    /// Consume `self` and yield the leaf nodes as owned
    /// [`LeafNode`]s — i.e. resources and data sources only.
    ///
    /// `LeafNode` is the subset of [`GraphNode`] that has no
    /// `LiveComposition` variant by construction, so a downstream caller
    /// that takes `Vec<LeafNode>` (the post-expansion view) cannot
    /// be handed a composition through the type system. This is the
    /// type-level counterpart to
    /// [`into_graph_nodes`](Self::into_graph_nodes), and is the
    /// boundary the differ / executor pipeline crosses at the end of
    /// composition expansion.
    ///
    /// Compositions are dropped from the output; the originating
    /// `LiveComposition` → leaf lineage will be carried separately by the
    /// `ExpansionTrace` once #3295 introduces it.
    pub fn into_leaf_nodes(self) -> impl Iterator<Item = LeafNode>
    where
        LeafNode: From<Resource<ModuleSource, P, B>> + From<DataSource<ModuleSource, P, B>>,
    {
        self.resources
            .into_iter()
            .map(LeafNode::from)
            .chain(self.data_sources.into_iter().map(LeafNode::from))
    }

    /// Print all collected warnings to stderr.
    ///
    /// Returns `true` iff at least one warning line was printed. Callers that
    /// interleave this with indicatif progress output use the return value to
    /// know the terminal's last line is now a newline-terminated `⚠` line
    /// (not an open spinner bar) — see `carina-cli`'s
    /// `ProgressBackend::note_external_line`.
    pub fn print_warnings(&self) -> bool {
        self.print_warnings_from(0)
    }

    /// Print collected warnings from `start` onward.
    ///
    /// This lets callers that already printed early parse warnings surface
    /// warnings added by later phases, such as module expansion, without
    /// duplicating the earlier lines.
    pub fn print_warnings_from(&self, start: usize) -> bool {
        let warnings = self.warnings.get(start..).unwrap_or_default();
        for w in warnings {
            let location = match &w.file {
                Some(f) => match &w.span {
                    Some(span) => format!("{}:{}:{}", f, span.start_line, span.start_column),
                    None => format!("{}:{}", f, w.line),
                },
                None => match &w.span {
                    Some(span) => format!("line {}:{}", span.start_line, span.start_column),
                    None => format!("line {}", w.line),
                },
            };
            eprintln!("  ⚠ {}: {}", location, w.message);
        }
        !warnings.is_empty()
    }
}

trait ParserBoundaryDeferredPhase<B: BindingAddress> {
    fn collect_leftover_placeholders(
        &self,
        module_expansion_field: LeftoverPlaceholderPolicy,
        deferred_template: LeftoverPlaceholderPolicy,
        errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
    );
}

impl<B: BindingAddress> ParserBoundaryDeferredPhase<B>
    for ParsedDeferredForPhase<ParserPlaceholder, B>
{
    fn collect_leftover_placeholders(
        &self,
        module_expansion_field: LeftoverPlaceholderPolicy,
        deferred_template: LeftoverPlaceholderPolicy,
        errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
    ) {
        for deferred in &self.expressions {
            deferred.iterable.collect_leftover_placeholders(
                LeftoverPlaceholderContext::DeferredForIterable {
                    header: deferred.header.to_string(),
                },
                module_expansion_field,
                errors,
            );
            match &deferred.body {
                DeferredForBody::Resource(resource) => {
                    collect_deferred_for_resource_placeholders(
                        &deferred.header,
                        resource.as_resource(),
                        deferred_template,
                        errors,
                    );
                }
                DeferredForBody::Read(data_source) => {
                    for (attribute, value) in &data_source.attributes {
                        value.collect_leftover_placeholders(
                            LeftoverPlaceholderContext::DeferredForAttribute {
                                header: deferred.header.to_string(),
                                attribute: attribute.clone(),
                            },
                            deferred_template,
                            errors,
                        );
                    }
                }
                DeferredForBody::ModuleCall(call) => {
                    collect_module_call_placeholders(call, deferred_template, errors);
                }
            }
        }
    }
}

impl<B: BindingAddress> ParserBoundaryDeferredPhase<B>
    for ResolvedDeferredForPhase<ParserPlaceholder, ParserPlaceholder, B>
{
    fn collect_leftover_placeholders(
        &self,
        module_expansion_field: LeftoverPlaceholderPolicy,
        deferred_template: LeftoverPlaceholderPolicy,
        errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
    ) {
        for deferred in &self.expressions {
            deferred.iterable.collect_leftover_placeholders(
                LeftoverPlaceholderContext::DeferredForIterable {
                    header: deferred.header.clone(),
                },
                module_expansion_field,
                errors,
            );
            collect_deferred_for_resource_placeholders(
                &deferred.header,
                deferred.template_resource.as_resource(),
                deferred_template,
                errors,
            );
        }
    }
}

fn collect_deferred_for_resource_placeholders<B: BindingAddress>(
    header: &str,
    resource: &Resource<ModuleSource, ParserPlaceholder, B>,
    policy: LeftoverPlaceholderPolicy,
    errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
) {
    for (attribute, value) in &resource.attributes {
        value.collect_leftover_placeholders(
            LeftoverPlaceholderContext::DeferredForAttribute {
                header: header.to_string(),
                attribute: attribute.clone(),
            },
            policy,
            errors,
        );
    }
}

fn collect_module_call_placeholders<B: BindingAddress>(
    call: &ModuleCall<ParserPlaceholder, B>,
    policy: LeftoverPlaceholderPolicy,
    errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
) {
    let module_call_name = call
        .binding_name
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| call.module_name.clone());
    for (argument_name, authored_argument) in &call.arguments {
        authored_argument
            .argument
            .operand
            .visit_values(&mut |value| {
                value.collect_leftover_placeholders(
                    LeftoverPlaceholderContext::ModuleCallArgument {
                        module_call: module_call_name.clone(),
                        argument: argument_name.clone(),
                    },
                    policy,
                    errors,
                );
            });
    }
}

fn collect_deferred_if_placeholders<B: BindingAddress>(
    deferred: &super::DeferredStructuralIf<ParserPlaceholder, B>,
    policy: LeftoverPlaceholderPolicy,
    errors: &mut Vec<crate::resource::LeftoverPlaceholder>,
) {
    deferred.condition.value.collect_leftover_placeholders(
        LeftoverPlaceholderContext::Value,
        policy,
        errors,
    );
    for branch in deferred.branches() {
        match branch {
            DeferredIfBody::Resource(resource) => {
                for (attribute, value) in &resource.attributes {
                    value.collect_leftover_placeholders(
                        LeftoverPlaceholderContext::ResourceAttribute {
                            resource: resource.id.to_string(),
                            attribute: attribute.clone(),
                        },
                        policy,
                        errors,
                    );
                }
            }
            DeferredIfBody::DataSource(data_source) => {
                for (attribute, value) in &data_source.attributes {
                    value.collect_leftover_placeholders(
                        LeftoverPlaceholderContext::ResourceAttribute {
                            resource: data_source.id.to_string(),
                            attribute: attribute.clone(),
                        },
                        policy,
                        errors,
                    );
                }
            }
            DeferredIfBody::ModuleCall(call) => {
                collect_module_call_placeholders(call, policy, errors);
            }
        }
    }
}

fn leftover_placeholders<E, B: BindingAddress, D>(
    file: &File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
    boundary: ParserPlaceholderBoundary,
) -> Vec<crate::resource::LeftoverPlaceholder>
where
    E: IntoExpandedExportParam<B>,
    D: ParserBoundaryDeferredPhase<B>,
{
    let File {
        providers,
        resources,
        data_sources,
        compositions,
        variables,
        uses,
        module_calls,
        arguments,
        attribute_params,
        export_params,
        backend,
        state_blocks,
        user_functions,
        upstream_states,
        wait_bindings,
        requires,
        structural_bindings,
        parser_binding_metadata,
        parsed_binding_uses,
        warnings,
        deferred_for_phase,
        template_placeholder: _template_placeholder,
        deferred_module_ifs,
        expansion_trace,
        authored_inputs,
    } = file;
    let _non_value_fields = (
        uses,
        user_functions,
        upstream_states,
        wait_bindings,
        structural_bindings,
        parser_binding_metadata,
        parsed_binding_uses,
        warnings,
        expansion_trace,
        authored_inputs,
    );

    let mut errors = Vec::new();
    let reject_all = LeftoverPlaceholderPolicy::REJECT_ALL;
    let allow_module_arguments = boundary == ParserPlaceholderBoundary::ModuleDefinition;
    let module_expansion_field =
        LeftoverPlaceholderPolicy::module_expansion_field(allow_module_arguments);
    let deferred_template = LeftoverPlaceholderPolicy::deferred_template(allow_module_arguments);

    for provider in providers {
        let ProviderConfig {
            name,
            attributes,
            default_tags,
            source,
            version,
            revision,
            unresolved_attributes,
            binding,
        } = provider;
        let _provider_metadata = (source, version, revision, binding);
        for (attribute, value) in attributes {
            let super::ProviderConfigValue::Resolved(value) = value else {
                continue;
            };
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::ProviderAttribute {
                    provider: name.clone(),
                    attribute: attribute.clone(),
                },
                reject_all,
                &mut errors,
            );
        }
        for (attribute, value) in default_tags {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::ProviderAttribute {
                    provider: name.clone(),
                    attribute: super::ResolvedProviderConfigs::default_tag_attribute(attribute),
                },
                reject_all,
                &mut errors,
            );
        }
        for (attribute, value) in unresolved_attributes {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::ProviderAttribute {
                    provider: name.clone(),
                    attribute: attribute.clone(),
                },
                reject_all,
                &mut errors,
            );
        }
    }

    for resource in resources {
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
        let _resource_metadata = (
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
        );
        for (attribute, value) in attributes {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::ResourceAttribute {
                    resource: id.to_string(),
                    attribute: attribute.clone(),
                },
                module_expansion_field,
                &mut errors,
            );
        }
    }

    for data_source in data_sources {
        let DataSource {
            id,
            attributes,
            directives,
            binding,
            dependencies,
            module_source,
            quoted_string_attrs,
            authored_slots,
            declaration,
        } = data_source;
        let _data_source_metadata = (
            directives,
            binding,
            dependencies,
            module_source,
            quoted_string_attrs,
            authored_slots,
            declaration,
        );
        for (attribute, value) in attributes {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::ResourceAttribute {
                    resource: id.to_string(),
                    attribute: attribute.clone(),
                },
                module_expansion_field,
                &mut errors,
            );
        }
    }

    for composition in compositions {
        composition.collect_leftover_placeholders(module_expansion_field, &mut errors);
    }

    for (name, value) in variables {
        value.collect_leftover_placeholders(
            LeftoverPlaceholderContext::Variable { name: name.clone() },
            module_expansion_field,
            &mut errors,
        );
    }

    for module_call in module_calls {
        let ModuleCall {
            module_name,
            binding_name,
            arguments,
            source,
            loop_origin,
        } = module_call;
        let _module_call_metadata = (source, loop_origin);
        let module_call_name = binding_name
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| module_name.clone());
        for (argument_name, authored_argument) in arguments {
            let AuthoredModuleArgument {
                argument,
                key_span,
                value_span,
            } = authored_argument;
            let _argument_source = (key_span, value_span);
            let ModuleArgument {
                operand,
                value_origin: _,
            } = argument;
            operand.visit_values(&mut |value| {
                value.collect_leftover_placeholders(
                    LeftoverPlaceholderContext::ModuleCallArgument {
                        module_call: module_call_name.clone(),
                        argument: argument_name.clone(),
                    },
                    module_expansion_field,
                    &mut errors,
                );
            });
        }
    }

    for argument in arguments {
        let ArgumentParameter {
            name,
            static_type,
            default,
            description,
            validations,
        } = argument;
        let _argument_metadata = (static_type, description);
        if let Some(value) = default {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::ArgumentDefault { name: name.clone() },
                module_expansion_field,
                &mut errors,
            );
        }
        for validation in validations {
            let ValidationBlock {
                condition,
                error_message,
                source,
            } = validation;
            let _validation_metadata = (error_message, source);
            condition.collect_leftover_placeholders(
                &LeftoverPlaceholderContext::ArgumentValidation { name: name.clone() },
                module_expansion_field,
                &mut errors,
            );
        }
    }

    for attribute in attribute_params {
        let AttributeParameter {
            name,
            static_type,
            value,
            source,
        } = attribute;
        let _attribute_metadata = (static_type, source);
        if let Some(value) = value {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::AttributeDefault { name: name.clone() },
                module_expansion_field,
                &mut errors,
            );
        }
    }

    for export in export_params {
        export.collect_leftover_placeholders(&mut errors);
    }

    if let Some(backend) = backend {
        let BackendConfig {
            backend_type,
            attributes,
            attribute_spans,
        } = backend;
        let _attribute_spans = attribute_spans;
        for (attribute, value) in attributes {
            value.collect_leftover_placeholders(
                LeftoverPlaceholderContext::BackendAttribute {
                    backend: backend_type.clone(),
                    attribute: attribute.clone(),
                },
                reject_all,
                &mut errors,
            );
        }
    }

    for state_block in state_blocks {
        match state_block {
            StateBlock::Import {
                to,
                to_location: _to_location,
                id,
            } => id.collect_leftover_placeholders(
                LeftoverPlaceholderContext::StateImport {
                    target: to.to_string(),
                },
                reject_all,
                &mut errors,
            ),
            StateBlock::Removed { from: _from } => {}
            StateBlock::Moved {
                addresses: _addresses,
            } => {}
        }
    }

    for (index, require) in requires.iter().enumerate() {
        let RequireBlock {
            condition,
            error_message,
            source,
        } = require;
        let _require_metadata = (error_message, source);
        condition.collect_leftover_placeholders(
            &LeftoverPlaceholderContext::Require {
                label: (index + 1).to_string(),
            },
            module_expansion_field,
            &mut errors,
        );
    }

    deferred_for_phase.collect_leftover_placeholders(
        module_expansion_field,
        deferred_template,
        &mut errors,
    );

    for deferred in deferred_module_ifs {
        collect_deferred_if_placeholders(deferred, module_expansion_field, &mut errors);
    }

    errors
}

fn validate_expansion_boundary<E, B: BindingAddress, D>(
    file: &File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
    boundary: ParserPlaceholderBoundary,
) -> Result<(), LeftoverPlaceholders>
where
    E: IntoExpandedExportParam<B>,
    D: ParserBoundaryDeferredPhase<B>,
{
    let errors = leftover_placeholders(file, boundary);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(LeftoverPlaceholders::new(errors))
    }
}

impl<E, B: BindingAddress>
    File<E, ParserPlaceholder, ParserPlaceholder, ParsedDeferredForPhase<ParserPlaceholder, B>, B>
where
    E: IntoExpandedExportParam<B>,
{
    /// Check every value-bearing field at the parser-placeholder boundary.
    pub fn validate_expansion_boundary(
        &self,
        boundary: ParserPlaceholderBoundary,
    ) -> Result<(), LeftoverPlaceholders> {
        validate_expansion_boundary(self, boundary)
    }
}

impl<E, B: BindingAddress>
    File<
        E,
        ParserPlaceholder,
        ParserPlaceholder,
        ResolvedDeferredForPhase<ParserPlaceholder, ParserPlaceholder, B>,
        B,
    >
where
    E: IntoExpandedExportParam<B>,
{
    /// Check every value-bearing field at the parser-placeholder boundary.
    pub fn validate_expansion_boundary(
        &self,
        boundary: ParserPlaceholderBoundary,
    ) -> Result<(), LeftoverPlaceholders> {
        validate_expansion_boundary(self, boundary)
    }
}

impl<E: IntoExpandedExportParam<AbsoluteBindingAddress>>
    File<
        E,
        ParserPlaceholder,
        ParserPlaceholder,
        ResolvedDeferredForPhase<ParserPlaceholder, ParserPlaceholder, AbsoluteBindingAddress>,
        AbsoluteBindingAddress,
    >
{
    pub fn into_expanded(
        self,
        schemas: &crate::schema::SchemaRegistry,
        context: &super::ProviderContext,
    ) -> Result<ExpandedFile<E::Expanded>, crate::resource::ExpansionError> {
        let directive_errors = self.directive_resolution_errors(
            ParserPlaceholderBoundary::ExpandedFile,
            schemas,
            context,
        )?;
        if !directive_errors.is_empty() {
            return Err(crate::resource::DirectiveResolutionErrors::new(directive_errors).into());
        }
        self.validate_expansion_boundary(ParserPlaceholderBoundary::ExpandedFile)?;
        let directive_report = self.expression_report().clone();

        let File {
            providers,
            resources,
            data_sources,
            compositions,
            variables,
            uses,
            module_calls,
            arguments,
            attribute_params,
            export_params,
            backend,
            state_blocks,
            user_functions,
            upstream_states,
            wait_bindings,
            requires,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase,
            template_placeholder: _template_placeholder,
            deferred_module_ifs,
            expansion_trace,
            authored_inputs,
        } = self;

        Ok(File {
            providers: providers
                .into_iter()
                .map(ProviderConfig::into_expanded)
                .collect::<Result<_, _>>()?,
            resources: resources
                .into_iter()
                .map(|resource| resource.into_expanded(schemas))
                .collect::<Result<_, _>>()?,
            data_sources: data_sources
                .into_iter()
                .map(|source| source.into_expanded(schemas))
                .collect::<Result<_, _>>()?,
            compositions: compositions
                .into_iter()
                .map(LiveComposition::into_expanded)
                .collect::<Result<_, _>>()?,
            variables: variables
                .into_iter()
                .map(|(name, value)| value.into_expanded().map(|value| (name, value)))
                .collect::<Result<_, _>>()?,
            uses,
            module_calls: module_calls
                .into_iter()
                .map(ModuleCall::into_expanded)
                .collect::<Result<_, _>>()?,
            arguments: arguments
                .into_iter()
                .map(ArgumentParameter::into_expanded)
                .collect::<Result<_, _>>()?,
            attribute_params: attribute_params
                .into_iter()
                .map(AttributeParameter::into_expanded)
                .collect::<Result<_, _>>()?,
            export_params: export_params
                .into_iter()
                .map(IntoExpandedExportParam::into_expanded)
                .collect::<Result<_, _>>()?,
            backend: backend.map(BackendConfig::into_expanded).transpose()?,
            state_blocks: state_blocks
                .into_iter()
                .map(StateBlock::into_expanded)
                .collect::<Result<_, _>>()?,
            user_functions,
            upstream_states,
            wait_bindings,
            requires: requires
                .into_iter()
                .map(RequireBlock::into_expanded)
                .collect::<Result<_, _>>()?,
            structural_bindings,
            parser_binding_metadata,
            parsed_binding_uses,
            warnings,
            deferred_for_phase: ResolvedDeferredForPhase {
                expressions: ResolvedDeferredForExpressions(
                    deferred_for_phase
                        .expressions
                        .into_iter()
                        .map(|expression| {
                            expression.into_expanded(schemas, &directive_report, context)
                        })
                        .collect::<Result<_, _>>()?,
                ),
            },
            template_placeholder: std::marker::PhantomData,
            deferred_module_ifs: {
                assert!(
                    deferred_module_ifs.is_empty(),
                    "module resolution must select every structural if before expansion"
                );
                Vec::new()
            },
            expansion_trace,
            authored_inputs,
        })
    }
}

impl<E> ExpandedFile<E> {
    /// Expand deferred for-expressions against the resolved binding view.
    ///
    /// For each deferred for-expression whose iterable can now be resolved
    /// from `bindings`, expand the template into concrete resources and
    /// add them to `self.resources`. Resolved entries are removed from
    /// `deferred_for_expressions`; unresolved ones remain (with their
    /// warning preserved).
    ///
    /// `bindings` is an [`IterableBindings`]: every binding an iterable
    /// may reference — same-config `let` resources (post-refresh),
    /// `upstream_state` data, and `wait` aliases — merged into one view.
    /// Taking the typed view rather than the raw upstream-only map is the
    /// carina#3132 fix: a same-config `let cert` read iterable
    /// (`for _, opt in cert.domain_validation_options`) is in scope here
    /// only because the caller projects the post-refresh
    /// [`crate::binding_index::ResolvedBindings`] in.
    pub fn expand_deferred_for_expressions(
        &mut self,
        bindings: &IterableBindings<'_>,
        type_checks: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<(), DeferredForExpansionError> {
        let mut expanded_resources = Vec::new();
        let mut resolved_indices = Vec::new();
        // Indices where the iterable resolved but had the wrong shape. These
        // entries stay deferred (user must fix), but their parse-time "not yet
        // available" warning is replaced by the more specific shape-mismatch
        // warning collected in `new_warnings`.
        let mut mismatched_indices: Vec<usize> = Vec::new();
        let mut new_warnings: Vec<ParseWarning> = Vec::new();

        for (idx, deferred) in self.deferred_for_phase.expressions.iter().enumerate() {
            let iterable_value = match bindings
                .resolve_value(&deferred.iterable, type_checks.catalog())
                .map_err(|error| {
                    DeferredForExpansionError::resolution(
                        deferred.line(),
                        crate::value::format_value(&deferred.iterable),
                        error,
                    )
                })? {
                crate::resolver::ValueResolution::Present(value)
                | crate::resolver::ValueResolution::Unknown(value) => value,
                crate::resolver::ValueResolution::Absent(_) => continue,
            };
            let miss_policy = bindings.access_miss_policy(&deferred.iterable);
            use crate::resource::knowledge::{Classification, PlanIterable};
            let classification = iterable_value
                .knowledge(&bindings.knowledge_context())
                .map(|proof| proof.into_classification())
                .map_err(|error| {
                    DeferredForExpansionError::resolution(
                        deferred.line(),
                        crate::value::format_value(&deferred.iterable),
                        error.into(),
                    )
                })?;
            if let DeferredForTarget::Bound(bound) = deferred.target() {
                match crate::resource::admit_bound_for_addresses(
                    &deferred.binding,
                    bound,
                    crate::resource::knowledge::ClassifiedRef::from(&classification),
                    crate::resource::ForAddressMoment::Plan,
                ) {
                    Ok(crate::resource::ForAddressAdmission::Admitted(members)) => {
                        expanded_resources.extend(expand_deferred_children_with_members(
                            deferred,
                            ForChildMembers::Bound(members),
                            miss_policy,
                            type_checks,
                        )?);
                        resolved_indices.push(idx);
                        continue;
                    }
                    Ok(crate::resource::ForAddressAdmission::Defer(_)) => continue,
                    Ok(crate::resource::ForAddressAdmission::Reject(error)) => {
                        return Err(error.into());
                    }
                    // Existing shape warnings below retain their ownership.
                    Err(crate::resource::ForAdmissionFailure::Shape(_)) => {}
                    Err(error @ crate::resource::ForAdmissionFailure::Knowledge(_)) => {
                        return Err(DeferredForExpansionError::admission_failure(
                            deferred.line(),
                            crate::value::format_value(&deferred.iterable),
                            error,
                        ));
                    }
                }
            }
            let iterable = match classification {
                Classification::Known(value) => PlanIterable::from_known(value),
                Classification::ShapeKnown(value) => {
                    Some(PlanIterable::from_shape(value).map_err(|error| {
                        DeferredForExpansionError::resolution(
                            deferred.line(),
                            crate::value::format_value(&deferred.iterable),
                            error.into(),
                        )
                    })?)
                }
                Classification::Failed(failure) => {
                    return Err(DeferredForExpansionError::resolution(
                        deferred.line(),
                        crate::value::format_value(&deferred.iterable),
                        failure.error().into(),
                    ));
                }
                Classification::Pending(_) => continue,
            };
            let iterable_value = iterable
                .as_ref()
                .map(PlanIterable::for_expansion)
                .unwrap_or_else(|| iterable_value.clone());

            match (&deferred.binding, &iterable_value) {
                (
                    ForBinding::Simple(_) | ForBinding::Indexed(_, _),
                    Value::Concrete(ConcreteValue::List(_) | ConcreteValue::StringList(_)),
                )
                | (ForBinding::Map(_, _), Value::Concrete(ConcreteValue::Map(_))) => {
                    if let (Some(iterable), DeferredForTarget::Unbound { template }) =
                        (iterable, deferred.target())
                    {
                        let children = expand_deferred_children_with_members(
                            deferred,
                            ForChildMembers::Unbound {
                                template,
                                binding: &deferred.binding,
                                iterable: iterable.for_expansion(),
                            },
                            miss_policy,
                            type_checks,
                        )?;
                        expanded_resources.extend(children);
                        resolved_indices.push(idx);
                    }
                }
                // Shape mismatch: replace the original "not yet available" warning
                // with a specific shape-mismatch warning, leave entry deferred.
                (ForBinding::Map(_, _), Value::Concrete(ConcreteValue::List(_))) => {
                    mismatched_indices.push(idx);
                    new_warnings.push(ParseWarning {
                        file: deferred
                            .location()
                            .source_file()
                            .map(|file| file.display().to_string()),
                        line: deferred.line(),
                        kind: WarningKind::DeferredFor,
                        span: None,
                        message: format!(
                            "for binding expected map iterable but `{}` resolved to a list. \
                             Fix either the upstream export shape or the downstream binding.",
                            crate::value::format_value(&deferred.iterable),
                        ),
                    });
                }
                (ForBinding::Simple(_), Value::Concrete(ConcreteValue::Map(_)))
                | (ForBinding::Indexed(_, _), Value::Concrete(ConcreteValue::Map(_))) => {
                    mismatched_indices.push(idx);
                    new_warnings.push(ParseWarning {
                        file: deferred
                            .location()
                            .source_file()
                            .map(|file| file.display().to_string()),
                        line: deferred.line(),
                        kind: WarningKind::DeferredFor,
                        span: None,
                        message: format!(
                            "for binding expected list iterable but `{}` resolved to a map. \
                             Fix either the upstream export shape or the downstream binding.",
                            crate::value::format_value(&deferred.iterable),
                        ),
                    });
                }
                _ => {
                    // Iterable is not a list or map — leave deferred
                }
            }
        }

        // Remove parse-time warnings for mismatched entries (the new
        // shape-mismatch warning replaces the generic "not yet available" one).
        for idx in &mismatched_indices {
            let deferred = &self.deferred_for_phase.expressions[*idx];
            retain_non_matching_deferred_for_warnings(&mut self.warnings, deferred);
        }

        // Remove resolved deferred entries (reverse order to preserve indices)
        for idx in resolved_indices.into_iter().rev() {
            // Also remove the corresponding warning
            let deferred = &self.deferred_for_phase.expressions[idx];
            retain_non_matching_deferred_for_warnings(&mut self.warnings, deferred);
            self.deferred_for_phase.expressions.remove(idx);
        }

        // carina#3181: a deferred for-expression's `template_resource` is
        // a `Resource`, so every expansion of it is managed — they
        // go straight into the managed `resources` slice. (A `read` /
        // composition for-body never reaches the deferred path.)
        self.resources.extend(expanded_resources);
        self.warnings.extend(new_warnings);
        Ok(())
    }
}

fn retain_non_matching_deferred_for_warnings(
    warnings: &mut Vec<ParseWarning>,
    deferred: &DeferredForExpression,
) {
    warnings.retain(|warning| !deferred.location().matches_deferred_warning(warning));
}

/// Bound expansion can only consume members retained by admission. A raw
/// iterable is accepted solely on the anonymous/provenance arm.
pub(crate) enum ForChildMembers<'a> {
    Bound(Vec<crate::resource::AdmittedForMember<NoPlaceholder, AbsoluteBindingAddress>>),
    Unbound {
        template: &'a UnboundLoopTemplate,
        binding: &'a ForBinding,
        iterable: Value,
    },
}

#[cfg(test)]
pub(crate) fn expand_deferred_children_for_test<
    S: Clone,
    D: crate::resource::DeferredDependencyPhase<AbsoluteBindingAddress>,
>(
    deferred: &DeferredForExpression<S, NoPlaceholder, LoopSlot, AbsoluteBindingAddress, D>,
    iterable: crate::resource::knowledge::PlanIterable<'_>,
    miss_policy: crate::resource::AccessMissPolicy,
    type_checks: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Vec<Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>>, DeferredForExpansionError> {
    let members = match deferred.target() {
        DeferredForTarget::Bound(target) => match crate::resource::admit_bound_for_addresses(
            &deferred.binding,
            target,
            iterable.classified(),
            crate::resource::ForAddressMoment::Plan,
        )
        .map_err(|error| {
            DeferredForExpansionError::admission_failure(
                deferred.line(),
                crate::value::format_value(&deferred.iterable),
                error,
            )
        })? {
            crate::resource::ForAddressAdmission::Admitted(members) => {
                ForChildMembers::Bound(members)
            }
            crate::resource::ForAddressAdmission::Defer(_) => panic!("expected concrete expansion"),
            crate::resource::ForAddressAdmission::Reject(error) => return Err(error.into()),
        },
        DeferredForTarget::Unbound { template } => ForChildMembers::Unbound {
            template,
            binding: &deferred.binding,
            iterable: iterable.for_expansion(),
        },
    };
    expand_deferred_children_with_members(deferred, members, miss_policy, type_checks)
}

pub(crate) fn expand_deferred_children_with_members<
    S: Clone,
    D: crate::resource::DeferredDependencyPhase<AbsoluteBindingAddress>,
>(
    deferred: &DeferredForExpression<S, NoPlaceholder, LoopSlot, AbsoluteBindingAddress, D>,
    members: ForChildMembers<'_>,
    miss_policy: crate::resource::AccessMissPolicy,
    type_checks: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Vec<Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>>, DeferredForExpansionError> {
    expand_for_members(members, |child| {
        build_expanded_child(deferred, child, miss_policy, type_checks)
    })
}

fn expand_for_members<R, E: From<ShapeMismatch>>(
    members: ForChildMembers<'_>,
    mut build: impl FnMut(ExpandedForChild<'_>) -> Result<R, E>,
) -> Result<Vec<R>, E> {
    let (template, binding, iterable) = match members {
        ForChildMembers::Bound(members) => {
            return members
                .iter()
                .map(|member| build(ExpandedForChild::Bound(member)))
                .collect();
        }
        ForChildMembers::Unbound {
            template,
            binding,
            iterable,
        } => (template, binding, iterable),
    };
    let iterable = match iterable {
        Value::Concrete(ConcreteValue::StringList(strings)) => {
            Value::Concrete(ConcreteValue::List(
                strings
                    .into_iter()
                    .map(|value| Value::Concrete(ConcreteValue::String(value)))
                    .collect(),
            ))
        }
        other => other,
    };
    match (binding, &iterable) {
        (
            ForBinding::Simple(_) | ForBinding::Indexed(_, _),
            Value::Concrete(ConcreteValue::List(items)),
        ) => items
            .iter()
            .enumerate()
            .map(|(index, value)| {
                build(ExpandedForChild::Unbound {
                    template,
                    element: ForLoopElement::Index(index),
                    index: matches!(binding, ForBinding::Indexed(_, _)).then_some(index as i64),
                    value,
                })
            })
            .collect(),
        (ForBinding::Map(_, _), Value::Concrete(ConcreteValue::Map(map))) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            keys.into_iter()
                .map(|key| {
                    build(ExpandedForChild::Unbound {
                        template,
                        element: ForLoopElement::Key(key.clone()),
                        index: None,
                        value: &map[key],
                    })
                })
                .collect()
        }
        (ForBinding::Simple(_) | ForBinding::Indexed(_, _), other) => {
            Err(ShapeMismatch::new("list", deferred_iterable_kind(other)).into())
        }
        (ForBinding::Map(_, _), other) => {
            Err(ShapeMismatch::new("map", deferred_iterable_kind(other)).into())
        }
    }
}

/// Bound children retain the admitted pair through template instantiation.
pub(crate) enum ExpandedForChild<'a> {
    Bound(&'a crate::resource::AdmittedForMember<NoPlaceholder, AbsoluteBindingAddress>),
    Unbound {
        template: &'a UnboundLoopTemplate,
        element: ForLoopElement,
        index: Option<i64>,
        value: &'a Value,
    },
}

impl ExpandedForChild<'_> {
    fn value(&self) -> &Value {
        match self {
            Self::Bound(member) => member.value(),
            Self::Unbound { value, .. } => value,
        }
    }

    fn index(&self) -> Option<i64> {
        match self {
            Self::Bound(member) => member.index(),
            Self::Unbound { index, .. } => *index,
        }
    }

    fn key(&self) -> Option<&str> {
        match self {
            Self::Bound(member) => member.key(),
            Self::Unbound {
                element: ForLoopElement::Key(key),
                ..
            } => Some(key),
            Self::Unbound {
                element: ForLoopElement::Index(_),
                ..
            } => None,
        }
    }
}

fn deferred_iterable_kind<P: crate::resource::PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> &'static str {
    match value {
        Value::Concrete(ConcreteValue::String(_)) => "string",
        Value::Concrete(ConcreteValue::EnumIdentifier(_)) => "enum identifier",
        Value::Concrete(ConcreteValue::CanonicalEnum(_)) => "enum",
        Value::Concrete(ConcreteValue::Int(_)) => "int",
        Value::Concrete(ConcreteValue::Float(_)) => "float",
        Value::Concrete(ConcreteValue::Bool(_)) => "bool",
        Value::Concrete(ConcreteValue::Duration(_)) => "duration",
        Value::Concrete(ConcreteValue::List(_)) => "list",
        Value::Concrete(ConcreteValue::StringList(_)) => "string list",
        Value::Concrete(ConcreteValue::Map(_)) => "map",
        Value::Deferred(DeferredValue::ModuleIf(_)) => "deferred module conditional",
        Value::Deferred(DeferredValue::ResourceRef { .. }) => "deferred resource reference",
        Value::Deferred(DeferredValue::BindingRef { .. }) => "deferred binding reference",
        Value::Deferred(DeferredValue::Coalesce { .. }) => "deferred coalesce expression",
        Value::Deferred(DeferredValue::IntegerArithmetic(_)) => {
            "deferred integer arithmetic expression"
        }
        Value::Deferred(DeferredValue::Interpolation(_)) => "deferred interpolation",
        Value::Deferred(
            DeferredValue::FunctionCall { .. } | DeferredValue::ResolvedFunctionCall { .. },
        ) => "deferred function call",
        Value::Deferred(DeferredValue::Unavailable { .. }) => "unavailable function result",
        Value::Deferred(DeferredValue::Access(_)) => "deferred access expression",
        Value::Deferred(DeferredValue::Secret(_)) => "secret",
        Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_)) => {
            "unknown"
        }
        Value::Deferred(DeferredValue::Placeholder(_)) => "deferred placeholder",
        crate::resource::Value::Reference(never) => match *P::no_reference_payload::<B>(never) {},
        crate::resource::Value::Conversion(never) => match *P::no_conversion_payload::<B>(never) {},
    }
}

fn build_expanded_child<
    S: Clone,
    D: crate::resource::DeferredDependencyPhase<AbsoluteBindingAddress>,
>(
    deferred: &DeferredForExpression<S, NoPlaceholder, LoopSlot, AbsoluteBindingAddress, D>,
    child: ExpandedForChild<'_>,
    miss_policy: crate::resource::AccessMissPolicy,
    type_checks: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>, DeferredForExpansionError> {
    let mut resource = match &child {
        ExpandedForChild::Bound(member) => deferred
            .template_resource
            .instantiate_bound(member.address()),
        ExpandedForChild::Unbound {
            template, element, ..
        } => {
            let mut resource = deferred.template_resource.instantiate();
            resource.binding = None;
            resource.loop_provenance =
                crate::resource::LoopProvenance::direct(template.element_origin(element.clone()));
            resource
        }
    };
    crate::resource::retain_deferred_iterable_dependencies(
        &mut resource.dependencies,
        deferred.root_bindings(),
        deferred.site().iterable_location,
    );
    let resource = substitute_attrs(
        resource,
        child.index(),
        child.key(),
        child.value(),
        miss_policy,
        deferred.location(),
        type_checks,
    )
    .map_err(|error| match error {
        ChildSubstitutionError::Directives(errors) => DeferredForExpansionError::Directives(errors),
        ChildSubstitutionError::Attribute(attribute, error) => {
            DeferredForExpansionError::ValueAccess {
                binding: deferred.target().scheduler_key().to_string(),
                line: error.line,
                attribute,
                message: error.message,
            }
        }
    })?;
    Ok(resource)
}

enum ChildSubstitutionError {
    Attribute(String, PlaceholderAccessError),
    Directives(crate::resource::DirectiveResolutionErrors),
}

/// Run `substitute_placeholder` over every attribute of `resource`, then
/// canonicalize each attribute in place. The canonicalize step lives here
/// (and not at parse time) because once placeholders have been replaced
/// with concrete scalars, surrounding `Interpolation` shapes can collapse
/// to a `String` (#2227).
fn substitute_attrs<S, D>(
    resource: crate::resource::Resource<S, LoopSlot, AbsoluteBindingAddress, D>,
    index: Option<i64>,
    key: Option<&str>,
    value: &Value,
    miss_policy: crate::resource::AccessMissPolicy,
    location: &DiagnosticLocation,
    type_checks: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<
    crate::resource::Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>,
    ChildSubstitutionError,
> {
    let crate::resource::Resource {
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
    // Only the loop element supplies values here. Direct resource references
    // remain deferred and must fail the directive's strict Bool boundary.
    let directives = directives
        .substitute(
            &id,
            location
                .source_file()
                .or_else(|| location.display_file().map(Path::new))
                .unwrap_or_else(|| Path::new("<deferred for>")),
            |expression| {
                resolve_loop_directive_value(
                    expression,
                    index,
                    key,
                    value,
                    miss_policy,
                    crate::resolver::RuntimeContext::Session(type_checks),
                )
            },
        )
        .map_err(ChildSubstitutionError::Directives)?;
    let mut expanded_attributes = IndexMap::with_capacity(attributes.len());
    for (name, attr) in attributes {
        let mut attr = substitute_placeholder_with_policy(attr, index, key, value, miss_policy)
            .map_err(|error| ChildSubstitutionError::Attribute(name.clone(), error))?;
        attr.canonicalize_in_place();
        expanded_attributes.insert(name, attr);
    }
    let mut authored_slots = authored_slots;
    for (_, slot) in authored_slots.iter_mut() {
        slot.invalidate_judgement();
    }
    authored_slots.synchronize(
        &expanded_attributes
            .iter()
            .map(|(name, value)| (name.clone(), value.clone().into_placeholder_type()))
            .collect(),
    );
    Ok(crate::resource::Resource {
        id,
        attributes: expanded_attributes,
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

pub(crate) fn resolve_loop_directive_value<B: BindingAddress>(
    expression: Value<LoopSlot, B>,
    index: Option<i64>,
    key: Option<&str>,
    value: &Value<NoPlaceholder, B>,
    miss_policy: crate::resource::AccessMissPolicy,
    context: crate::resolver::RuntimeContext<'_>,
) -> Result<Value<NoPlaceholder, B>, PlaceholderAccessError> {
    let expression =
        substitute_placeholder_with_policy(expression, index, key, value, miss_policy)?
            .canonicalize();
    let bindings = crate::binding_index::ResolvedBindings::default();
    match context {
        crate::resolver::RuntimeContext::Session(type_checks) => {
            crate::resolver::resolve_deferred_ref_value(&expression, &bindings, type_checks)
        }
        // A syntax preview cannot evaluate annotated calls. The real expansion
        // borrows its run session and checks them before returning children.
        crate::resolver::RuntimeContext::Projection(context) => {
            crate::resolver::project_deferred_ref_value_status(&expression, &bindings, context).map(
                |value| match value {
                    crate::resolver::ValueResolution::Present(value)
                    | crate::resolver::ValueResolution::Unknown(value) => value,
                    crate::resolver::ValueResolution::Absent(_) => expression,
                },
            )
        }
    }
    .map_err(|message| PlaceholderAccessError {
        line: 0,
        message: message.to_string(),
        absence: None,
    })
}

/// Substitute deferred-for-expression placeholders in a Value tree.
///
/// Replaces `Value::Deferred(DeferredValue::Placeholder(LoopSlot::Value))` with `value`. If
/// `index` is supplied (indexed-binding expansion), replaces
/// `Value::Deferred(DeferredValue::Placeholder(LoopSlot::Index))` with the integer index. If
/// `key` is supplied (map-binding expansion), replaces
/// `Value::Deferred(DeferredValue::Placeholder(LoopSlot::Key))` with the key string. Recurses
/// into all compound Value variants so placeholders nested inside
/// interpolations / function calls / secrets are reached.
///
/// Apply-time unknowns are preserved unchanged during loop-slot substitution.
#[cfg(test)]
fn substitute_placeholder(
    v: Value<LoopSlot>,
    index: Option<i64>,
    key: Option<&str>,
    value: &Value,
) -> Result<Value, PlaceholderAccessError> {
    substitute_placeholder_with_policy(
        v,
        index,
        key,
        value,
        crate::resource::AccessMissPolicy::Error,
    )
}

fn substitute_placeholder_with_policy<B: BindingAddress>(
    v: Value<LoopSlot, B>,
    index: Option<i64>,
    key: Option<&str>,
    value: &Value<NoPlaceholder, B>,
    miss_policy: crate::resource::AccessMissPolicy,
) -> Result<Value<NoPlaceholder, B>, PlaceholderAccessError> {
    let mut expanded = v.try_map_placeholder(&mut |slot| match slot {
        LoopSlot::Value => Ok(value.clone()),
        LoopSlot::Key => key
            .map(|key| Value::Concrete(ConcreteValue::String(key.to_string().into())))
            .ok_or_else(|| PlaceholderAccessError {
                line: 0,
                message: "for-loop key slot used outside a map binding".to_string(),
                absence: None,
            }),
        LoopSlot::Index => index
            .map(|index| Value::Concrete(ConcreteValue::Int(index)))
            .ok_or_else(|| PlaceholderAccessError {
                line: 0,
                message: "for-loop index slot used outside an indexed binding".to_string(),
                absence: None,
            }),
    })?;
    normalize_substituted_value(&mut expanded, miss_policy)?;
    Ok(expanded)
}

fn normalize_substituted_value<B: BindingAddress>(
    v: &mut Value<NoPlaceholder, B>,
    miss_policy: crate::resource::AccessMissPolicy,
) -> Result<(), PlaceholderAccessError> {
    match v {
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            **deferred = deferred.try_map(|branch| {
                let mut branch = branch.clone();
                normalize_substituted_value(&mut branch, miss_policy)?;
                Ok::<_, PlaceholderAccessError>(branch)
            })?;
        }
        Value::Concrete(ConcreteValue::List(items)) => {
            for item in items.iter_mut() {
                normalize_substituted_value(item, miss_policy).map_err(nested_placeholder_error)?;
            }
        }
        Value::Concrete(ConcreteValue::Map(map)) => {
            for val in map.values_mut() {
                normalize_substituted_value(val, miss_policy).map_err(nested_placeholder_error)?;
            }
        }
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => {
            for arg in args.iter_mut() {
                arg.try_mutate_values(|value| normalize_substituted_value(value, miss_policy))
                    .map_err(nested_placeholder_error)?;
            }
        }
        Value::Deferred(DeferredValue::Coalesce {
            value: left,
            default,
        }) => {
            let mut resolved_left = left.as_ref().clone();
            match normalize_substituted_value(&mut resolved_left, miss_policy) {
                Ok(()) => {
                    let known = resolved_left
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                        .ok()
                        .and_then(|value| value.into_known().ok());
                    if let Some(known) = known {
                        *v = crate::resource::knowledge::take_present(known);
                    } else {
                        let mut resolved_default = default.as_ref().clone();
                        normalize_substituted_lazily(&mut resolved_default)?;
                        *v = Value::Deferred(DeferredValue::Coalesce {
                            value: Box::new(resolved_left),
                            default: Box::new(resolved_default),
                        });
                    }
                }
                Err(PlaceholderAccessError {
                    absence: Some(absence),
                    ..
                }) => {
                    *v = crate::resource::knowledge::take_fallback(
                        absence.in_domain::<B>(),
                        || {
                            let mut resolved_default = default.as_ref().clone();
                            normalize_substituted_value(&mut resolved_default, miss_policy)?;
                            Ok::<_, PlaceholderAccessError>(resolved_default)
                        },
                    )?;
                }
                Err(error) => return Err(error),
            }
        }
        Value::Deferred(DeferredValue::Access(access)) => {
            let access = access.clone();
            let original = Value::Deferred(DeferredValue::Access(access.clone()));
            let mut base = access.base().clone();
            normalize_substituted_value(&mut base, miss_policy)?;
            // The placeholder may now be a concrete list/map. Re-run the
            // shared access primitive so expanded `for` bodies do not retain
            // a stale deferred wrapper after substitution.
            match access.rebuild_result(base, access.step().clone(), miss_policy) {
                Ok(crate::resource::ValuePathSegmentResult::Resolved(value))
                | Ok(crate::resource::ValuePathSegmentResult::Deferred(value)) => *v = value,
                Ok(crate::resource::ValuePathSegmentResult::DeferredMiss(_)) => {
                    *v = original.retain_deferred_miss_display_root();
                }
                Err(error) => {
                    let absence =
                        crate::resource::knowledge::AbsenceWitness::selection_miss(&error);
                    return Err(PlaceholderAccessError {
                        line: access.source_line(),
                        message: error.to_string(),
                        absence,
                    });
                }
            }
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            for part in parts.iter_mut() {
                if let crate::resource::InterpolationPart::Expr(inner) = part {
                    normalize_substituted_value(inner, miss_policy)
                        .map_err(nested_placeholder_error)?;
                }
            }
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            let expression = expression.clone();
            let mut lhs = expression.lhs().clone();
            let mut rhs = expression.rhs().clone();
            normalize_substituted_value(&mut lhs, miss_policy).map_err(nested_placeholder_error)?;
            normalize_substituted_value(&mut rhs, miss_policy).map_err(nested_placeholder_error)?;
            *v = expression
                .evaluate_with_operands(lhs, rhs)
                .map_err(|error| PlaceholderAccessError {
                    line: expression.operator_span().line().unwrap_or(0),
                    message: error.to_string(),
                    absence: None,
                })?;
        }
        Value::Deferred(DeferredValue::Secret(inner)) => {
            *inner = inner.try_map(|value| {
                let mut value = value.clone();
                normalize_substituted_value(&mut value, miss_policy)?;
                Ok::<_, PlaceholderAccessError>(value)
            })?;
        }
        Value::Deferred(DeferredValue::Placeholder(never)) => match *never {},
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
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
    Ok(())
}

/// Normalize an already-substituted unselected `??` fallback. Concrete
/// accesses may collapse, while missing accesses and surrounding functions
/// remain lazy until the fallback is selected.
fn normalize_substituted_lazily<B: BindingAddress>(
    value: &mut Value<NoPlaceholder, B>,
) -> Result<(), PlaceholderAccessError> {
    match value {
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            **deferred = deferred.try_map(|branch| {
                let mut branch = branch.clone();
                normalize_substituted_lazily(&mut branch)?;
                Ok::<_, PlaceholderAccessError>(branch)
            })?;
        }
        Value::Concrete(ConcreteValue::List(values)) => {
            for value in values {
                normalize_substituted_lazily(value).map_err(nested_placeholder_error)?;
            }
        }
        Value::Concrete(ConcreteValue::Map(values)) => {
            for value in values.values_mut() {
                normalize_substituted_lazily(value).map_err(nested_placeholder_error)?;
            }
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            for part in parts {
                if let crate::resource::InterpolationPart::Expr(value) = part {
                    normalize_substituted_lazily(value).map_err(nested_placeholder_error)?;
                }
            }
        }
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => {
            for argument in args {
                argument
                    .try_mutate_values(normalize_substituted_lazily)
                    .map_err(nested_placeholder_error)?;
            }
        }
        Value::Deferred(DeferredValue::Access(access)) => {
            let access = access.clone();
            let mut base = access.base().clone();
            normalize_substituted_lazily(&mut base)?;
            *value = match access.rebuild_result(
                base.clone(),
                access.step().clone(),
                crate::resource::AccessMissPolicy::Error,
            ) {
                Ok(crate::resource::ValuePathSegmentResult::Resolved(value))
                | Ok(crate::resource::ValuePathSegmentResult::Deferred(value)) => value,
                Ok(crate::resource::ValuePathSegmentResult::DeferredMiss(_)) | Err(_) => {
                    access.rebuild_lazy_with_base(base)
                }
            };
        }
        Value::Deferred(DeferredValue::Coalesce {
            value: left,
            default,
        }) => {
            normalize_substituted_lazily(left)?;
            normalize_substituted_lazily(default)?;
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            let expression = expression.clone();
            let mut lhs = expression.lhs().clone();
            let mut rhs = expression.rhs().clone();
            normalize_substituted_lazily(&mut lhs).map_err(nested_placeholder_error)?;
            normalize_substituted_lazily(&mut rhs).map_err(nested_placeholder_error)?;
            *value = expression
                .evaluate_with_operands(lhs, rhs)
                .map_err(|error| PlaceholderAccessError {
                    line: expression.operator_span().line().unwrap_or(0),
                    message: error.to_string(),
                    absence: None,
                })?;
        }
        Value::Deferred(DeferredValue::Secret(inner)) => {
            *inner = inner.try_map(|value| {
                let mut value = value.clone();
                normalize_substituted_lazily(&mut value)?;
                Ok::<_, PlaceholderAccessError>(value)
            })?;
        }
        Value::Deferred(DeferredValue::Placeholder(never)) => match *never {},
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
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod substitute_placeholder_tests {
    use super::*;
    use crate::resource::{
        AbsoluteBindingAddress, AccessPath, ApplyTimeUnknown, AuthoredDataSource,
        AuthoredLiveComposition, AuthoredLiveCompositionSignature, AuthoredResource, AuthoredValue,
        CompositionCall, CompositionCallPath, ConcreteValue, DeferredValue, InterpolationPart,
        RelativeBindingName, ResourceId, RootScope, Value,
    };
    use std::collections::BTreeSet;

    type LoopValue = Value<LoopSlot, AbsoluteBindingAddress>;
    type LoopResource = Resource<ModuleSource, LoopSlot, AbsoluteBindingAddress>;

    fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(binding))
    }

    fn loop_resource_ref(binding: &str, attribute: &str) -> LoopValue {
        LoopValue::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root(binding, attribute),
        })
    }

    #[test]
    fn lazy_coalesce_for_substitution_rejects_non_integer_items_without_panicking() {
        for item in [
            Value::Concrete(ConcreteValue::String("not-an-int".into())),
            Value::Concrete(ConcreteValue::Bool(true)),
        ] {
            let arithmetic: LoopValue = crate::integer_arithmetic::evaluate_integer_values(
                Value::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
                crate::integer_arithmetic::IntegerOp::Add,
                Value::Concrete(ConcreteValue::Int(1)),
                crate::integer_arithmetic::IntegerOperatorSpan::synthetic(),
            )
            .expect("a for-value placeholder is admitted until substitution");
            let value: LoopValue = Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(loop_resource_ref("source", "optional")),
                default: Box::new(arithmetic),
            });

            let error = substitute_placeholder(value, None, None, &item)
                .expect_err("a substituted non-Int arithmetic operand must be typed error");
            assert!(
                error.message.contains("operand must be Int"),
                "unexpected substitution error: {}",
                error.message
            );
        }
    }

    #[test]
    fn module_argument_rewrite_cannot_leave_its_access_base_stale() {
        let string = |value: &str| -> AuthoredValue {
            AuthoredValue::Concrete(ConcreteValue::String(value.into()))
        };
        let call = |value: &str| {
            AuthoredValue::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::upper,
                args: vec![string(value).try_into().unwrap()],
                source_line: (0).into(),
            })
        };
        let mut argument = ModuleArgument::with_access_base(
            crate::resource::PublicValue::admit(call("value")).unwrap(),
            call("access"),
        );

        argument
            .try_rewrite(|value| match value {
                AuthoredValue::Deferred(DeferredValue::FunctionCall { args, .. }) => {
                    Ok::<_, crate::resource::SecretInPublicPosition>(args[0].walker_value().clone())
                }
                other => Ok(other.clone()),
            })
            .unwrap();

        crate::assert_differ_eq!(argument.value(), Some(&string("value")));
        crate::assert_differ_eq!(argument.access_base(), Some(&string("access")));
    }

    #[test]
    fn structural_binding_names_covers_every_non_variable_kind() {
        let mut parsed = ParsedFile::default();

        let mut resource = AuthoredResource::new("mock.compute.Instance", "resource_node");
        resource.binding = Some("resource_name".into());
        parsed.resources.push(resource); // allow: direct — fixture test inspection

        let mut data_source = AuthoredDataSource::new("mock.compute.Instance", "data_node");
        data_source.binding = Some("data_source_name".into());
        parsed.data_sources.push(data_source);

        parsed.compositions.push(AuthoredLiveComposition {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual",
                "composition_node",
            )),
            signature: AuthoredLiveCompositionSignature {
                arguments: IndexMap::new(),
                attributes: IndexMap::new(),
                pending_constraints: Vec::new(),
            },
            binding: Some("composition_name".into()),
            dependency_bindings: BTreeSet::new(),
            module_name: "module_name".to_string(),
            instance: "composition_name".to_string(),
            call_path: CompositionCallPath::direct(CompositionCall {
                id: crate::parser::ModuleCallId::test_dummy_in("composition.crn"),
                module_name: "module_name".to_string(),
                binding: Some("composition_name".into()),
                instance: "composition_name".to_string(),
                module_source: None,
                module_directory: None,
                loop_origin: None,
            }),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        });

        parsed.arguments.push(ArgumentParameter {
            name: "argument_name".to_string(),
            static_type: TypeExpr::String,
            default: None,
            description: None,
            validations: Vec::new(),
        });
        parsed.module_calls.push(ModuleCall::test(
            "module",
            Some("module_call_name".to_string()),
            indexmap::IndexMap::new(),
        ));
        parsed.upstream_states.push(UpstreamState {
            binding: "upstream_name".into(),
            source: "upstream".into(),
        });
        parsed.wait_bindings.push(WaitBinding {
            binding: "wait_name".into(),
            target: "resource_name".into(),
            until_raw: "resource_name.status == 'ready'".to_string(),
            until_predicate: UntilPredicateAst {
                root: "resource_name".into(),
                attribute_segments: vec!["status".to_string()],
                rhs: serde_json::from_value(serde_json::json!({"String": "'ready'"})).unwrap(),
            },
            timeout_secs: None,
            depends_on: Default::default(),
            line: 1,
            declaration: Default::default(),
        });
        parsed.uses.push(UseStatement::dummy(
            "./module".to_string(),
            "use_alias".to_string(),
        ));
        parsed.user_functions.insert(
            "function_name".to_string(),
            UserFunction {
                type_annotations: Vec::new(),
                name: "function_name".to_string(),
                params: Vec::new(),
                return_type: None,
                return_type_span: None,
                annotation_source_file: None,
                local_lets: Vec::new(),
                body: UserFunctionBody {
                    location: ModuleCallId::test_dummy_in("test.crn")
                        .declaration_location()
                        .clone(),
                    value: crate::resource::PublicValue::admit(Value::Concrete(
                        ConcreteValue::Int(1),
                    ))
                    .unwrap(),
                    source_line: 1,
                    source_file: None,
                },
            },
        );
        parsed.providers.push(ProviderConfig {
            name: "mock".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: Some("provider_name".to_string()),
        });
        parsed
            .structural_bindings
            .insert(RelativeBindingName::new("structural_name"));
        parsed.variables.insert(
            "plain_value_name".to_string(),
            crate::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "literal".into(),
            )))
            .unwrap(),
        );

        let names = parsed.structural_binding_names();
        for expected in [
            "resource_name",
            "data_source_name",
            "composition_name",
            "argument_name",
            "module_call_name",
            "upstream_name",
            "wait_name",
            "use_alias",
            "function_name",
            "provider_name",
            "structural_name",
        ] {
            assert!(
                names.contains(expected),
                "structural_binding_names should include {expected}; got {names:?}"
            );
        }
        assert!(
            !names.contains("plain_value_name"),
            "plain value lets must be excluded from structural binding names"
        );

        // Coverage contract: this destructure must remain exhaustive. Adding a
        // field to `File` must fail to compile here until the author classifies
        // it as either binding-bearing (and updates `structural_binding_names`
        // plus this fixture) or explicitly non-binding-bearing. Do not add a
        // `..` rest pattern.
        let File {
            providers: _,
            resources: _,
            data_sources: _,
            compositions: _,
            variables: _,
            uses: _,
            module_calls: _,
            arguments: _,
            attribute_params: _,
            export_params: _,
            backend: _,
            state_blocks: _,
            user_functions: _,
            upstream_states: _,
            wait_bindings: _,
            requires: _,
            structural_bindings: _,
            parser_binding_metadata: _,
            parsed_binding_uses: _,
            warnings: _,
            deferred_for_phase: _,
            template_placeholder: _,
            deferred_module_ifs: _,
            expansion_trace: _,
            authored_inputs: _,
        } = parsed;
    }

    fn assert_admitted_member_pairing(
        declaration: &str,
        header: &str,
        admitted_value: crate::parser::ParsedValue,
        unrelated_value: crate::parser::ParsedValue,
        expected: &[(&str, &str)],
    ) {
        let parsed = crate::parser::parse(
            &format!("arguments {{ items: {declaration} }}\nlet rs = {header} {{ mock.test.resource {{ name = x }} }}"),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let mut deferred = parsed.parsed_deferred_for_expressions()[0].clone();
        let DeferredForTarget::Bound(target) = deferred.target() else {
            panic!("bound fixture");
        };
        let classification = admitted_value
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .unwrap()
            .into_classification();
        let crate::resource::ForAddressAdmission::Admitted(members) =
            crate::resource::admit_bound_for_addresses(
                &deferred.binding,
                target,
                crate::resource::knowledge::ClassifiedRef::from(&classification),
                crate::resource::ForAddressMoment::Validation,
            )
            .unwrap()
        else {
            panic!("fixture members must be admitted");
        };
        // Model a second resolution yielding different elements. Expansion
        // must use the members whose addresses were admitted in the first one.
        deferred.iterable = unrelated_value;
        let children = deferred.expand_admitted_children(members);
        let actual = children
            .iter()
            .map(|child| {
                (
                    child.binding.as_ref().unwrap().as_str(),
                    child.get_attr("name").unwrap().clone(),
                )
            })
            .collect::<Vec<_>>();
        let expected = expected
            .iter()
            .map(|(binding, value)| {
                (
                    *binding,
                    crate::parser::ParsedValue::Concrete(ConcreteValue::String((*value).into())),
                )
            })
            .collect::<Vec<_>>();
        crate::assert_differ_eq!(actual, expected);
    }

    fn paired_list(items: &[&str]) -> crate::parser::ParsedValue {
        crate::parser::ParsedValue::Concrete(ConcreteValue::List(
            items
                .iter()
                .map(|item| {
                    crate::parser::ParsedValue::Concrete(ConcreteValue::String((*item).into()))
                })
                .collect(),
        ))
    }

    #[test]
    fn for_value_keys_admitted_members_keep_list_pairing() {
        assert_admitted_member_pairing(
            "list(String)",
            "for x in items",
            paired_list(&["b", "a"]),
            paired_list(&["a", "b"]),
            &[("rs.b", "b"), ("rs.a", "a")],
        );
    }

    #[test]
    fn for_value_keys_admitted_members_keep_indexed_pairing() {
        assert_admitted_member_pairing(
            "list(String)",
            "for (i, x) in items",
            paired_list(&["b", "a"]),
            paired_list(&["a", "b"]),
            &[("rs[0]", "b"), ("rs[1]", "a")],
        );
    }

    #[test]
    fn for_value_keys_admitted_members_keep_string_list_pairing() {
        assert_admitted_member_pairing(
            "list(String)",
            "for x in items",
            crate::parser::ParsedValue::Concrete(ConcreteValue::StringList(vec![
                "b".into(),
                "a".into(),
            ])),
            paired_list(&["a", "b"]),
            &[("rs.b", "b"), ("rs.a", "a")],
        );
    }

    #[test]
    fn for_value_keys_admitted_members_keep_map_pairing() {
        let map = |pairs: &[(&str, &str)]| {
            crate::parser::ParsedValue::Concrete(ConcreteValue::Map(
                pairs
                    .iter()
                    .map(|(key, value)| {
                        (
                            (*key).into(),
                            crate::parser::ParsedValue::Concrete(ConcreteValue::String(
                                (*value).into(),
                            )),
                        )
                    })
                    .collect(),
            ))
        };
        assert_admitted_member_pairing(
            "map(String)",
            "for k, x in items",
            map(&[("z", "last"), ("a", "first")]),
            map(&[("a", "wrong-a"), ("z", "wrong-z")]),
            &[("rs.a", "first"), ("rs.z", "last")],
        );
    }

    #[test]
    fn expand_deferred_children_returns_shape_mismatch_for_simple_binding_with_map_iterable() {
        let mut template_resource = LoopResource::new("mock.Target", "children");
        template_resource.binding = Some(absolute_binding("children"));
        template_resource.set_attr(
            "name",
            Value::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
        );
        let deferred = DeferredForExpression::new(
            None,
            1,
            "for opt in cert.options".to_string(),
            DeferredForTarget::bound(absolute_binding("children"))
                .expect("fixture binding is valid"),
            Value::root_resource_ref("cert", "options", Vec::new()),
            ForBinding::Simple("opt".to_string()),
            template_resource,
        );

        let err = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::parser::expand_deferred_children_for_test(
                    &deferred,
                    match (Value::Concrete(ConcreteValue::Map(IndexMap::new())))
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                        .unwrap()
                    {
                        crate::resource::knowledge::Classification::Known(value) => {
                            crate::resource::knowledge::PlanIterable::from_known(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::ShapeKnown(value) => {
                            crate::resource::knowledge::PlanIterable::from_shape(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::Pending(_)
                        | crate::resource::knowledge::Classification::Failed(_) => {
                            panic!("fixture collection has exact shape")
                        }
                    },
                    crate::resource::AccessMissPolicy::Error,
                    session,
                )
            },
        )
        .expect_err("simple for-binding over a map must be a shape mismatch");

        let DeferredForExpansionError::ShapeMismatch(err) = err else {
            panic!("expected shape mismatch")
        };

        assert_eq!(err.expected_kind(), "list");
        assert_eq!(err.got_kind(), "map");
    }

    #[test]
    fn expand_deferred_children_consumes_loop_slot_template_values() {
        let mut template_resource = LoopResource::new("mock.Target", "children");
        template_resource.binding = Some(absolute_binding("children"));
        template_resource.set_attr(
            "name",
            Value::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
        );
        let deferred = DeferredForExpression::new(
            None,
            1,
            "for child in source.children".to_string(),
            DeferredForTarget::bound(absolute_binding("children"))
                .expect("fixture binding is valid"),
            Value::root_resource_ref("source", "children", Vec::new()),
            ForBinding::Simple("child".to_string()),
            template_resource,
        );

        let children = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::parser::expand_deferred_children_for_test(
                    &deferred,
                    match (Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String("alpha".into()),
                    )])))
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .unwrap()
                    {
                        crate::resource::knowledge::Classification::Known(value) => {
                            crate::resource::knowledge::PlanIterable::from_known(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::ShapeKnown(value) => {
                            crate::resource::knowledge::PlanIterable::from_shape(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::Pending(_)
                        | crate::resource::knowledge::Classification::Failed(_) => {
                            panic!("fixture collection has exact shape")
                        }
                    },
                    crate::resource::AccessMissPolicy::Error,
                    session,
                )
            },
        )
        .expect("the loop slot must be consumed while the child is materialized");

        crate::assert_differ_eq!(
            children[0].get_attr("name"),
            Some(&Value::Concrete(ConcreteValue::String("alpha".into())))
        );
    }

    #[test]
    fn saved_loop_directive_errors_preserve_the_authored_range() {
        let mut resource: Resource<ModuleSource, ParserPlaceholder> =
            Resource::with_provider("mock", "test.resource", "children", None);
        resource.binding = Some(absolute_binding("children"));
        resource.directives.force_delete = Some(
            crate::resource::DirectiveExpr::new(
                Value::Deferred(DeferredValue::Placeholder(ParserPlaceholder::Loop(
                    LoopSlot::Value,
                ))),
                crate::resource::DiagnosticSourceSpan::authored(
                    "modules/flags/resource.crn".into(),
                    12,
                    34,
                    12,
                    38,
                ),
            )
            .with_argument_sources([crate::resource::DiagnosticSourceSpan::authored(
                "/project/calls.crn".into(),
                4,
                5,
                4,
                20,
            )]),
        );
        let mut deferred = DeferredForExpression::new(
            Some("modules/flags/resource.crn".to_string()),
            10,
            "for flag in flags".to_string(),
            DeferredForTarget::bound(absolute_binding("children")).unwrap(),
            Value::root_resource_ref("source", "flags", Vec::new()),
            ForBinding::Simple("flag".to_string()),
            resource
                .into_loop_template(&crate::schema::SchemaRegistry::new(), None)
                .unwrap(),
        );
        deferred.location = DiagnosticLocation::from_source(
            Path::new("/project/modules/flags/resource.crn"),
            Path::new("/project"),
            10,
        );
        let saved = SavedDeferredForExpression::from(
            deferred
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        );
        let encoded = serde_json::to_value(&saved).unwrap();
        let restored: SavedDeferredForExpression = serde_json::from_value(encoded).unwrap();
        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::parser::expand_deferred_children_for_test(
                    &restored,
                    match (Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String("bad".into()),
                    )])))
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .unwrap()
                    {
                        crate::resource::knowledge::Classification::Known(value) => {
                            crate::resource::knowledge::PlanIterable::from_known(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::ShapeKnown(value) => {
                            crate::resource::knowledge::PlanIterable::from_shape(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::Pending(_)
                        | crate::resource::knowledge::Classification::Failed(_) => {
                            panic!("fixture collection has exact shape")
                        }
                    },
                    crate::resource::AccessMissPolicy::Error,
                    session,
                )
            },
        )
        .expect_err("saved loop directives must still be checked per element");
        let message = error.to_string();
        assert!(message.contains("called at calls.crn:4:5"), "{message}");
        assert!(
            message.contains("modules/flags/resource.crn:12:34:"),
            "{message}"
        );
        assert!(
            message.contains("directives.force_delete") && message.contains("got String"),
            "{message}"
        );
    }

    #[test]
    fn deferred_list_and_map_expansion_produce_distinct_children() {
        let deferred = |binding| {
            DeferredForExpression::new(
                None,
                1,
                "for child in source.children".to_string(),
                DeferredForTarget::bound(absolute_binding("children"))
                    .expect("fixture binding is valid"),
                Value::root_resource_ref("source", "children", Vec::new()),
                binding,
                LoopResource::pending_with_provider("mock", "Target", None),
            )
        };

        let list_deferred = deferred(ForBinding::Indexed(
            "index".to_string(),
            "child".to_string(),
        ));
        let list_children = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::parser::expand_deferred_children_for_test(
                    &list_deferred,
                    match (Value::Concrete(ConcreteValue::List(vec![
                        Value::Concrete(ConcreteValue::String("alpha".into())),
                        Value::Concrete(ConcreteValue::String("beta".into())),
                    ])))
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .unwrap()
                    {
                        crate::resource::knowledge::Classification::Known(value) => {
                            crate::resource::knowledge::PlanIterable::from_known(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::ShapeKnown(value) => {
                            crate::resource::knowledge::PlanIterable::from_shape(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::Pending(_)
                        | crate::resource::knowledge::Classification::Failed(_) => {
                            panic!("fixture collection has exact shape")
                        }
                    },
                    crate::resource::AccessMissPolicy::Error,
                    session,
                )
            },
        )
        .unwrap();
        assert_eq!(
            list_deferred.template_resource_id().identity_str(),
            Some("children[?]")
        );
        assert_eq!(list_children[0].id.identity_str(), Some("children[0]"));
        assert_eq!(list_children[1].id.identity_str(), Some("children[1]"));
        assert_ne!(list_children[0].id, list_children[1].id);

        let map_deferred = deferred(ForBinding::Map("key".to_string(), "child".to_string()));
        let map_children = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::parser::expand_deferred_children_for_test(
                    &map_deferred,
                    match (Value::Concrete(ConcreteValue::Map(IndexMap::from([
                        (
                            "alpha".to_string(),
                            Value::Concrete(ConcreteValue::String("one".into())),
                        ),
                        (
                            "beta".to_string(),
                            Value::Concrete(ConcreteValue::String("two".into())),
                        ),
                    ]))))
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .unwrap()
                    {
                        crate::resource::knowledge::Classification::Known(value) => {
                            crate::resource::knowledge::PlanIterable::from_known(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::ShapeKnown(value) => {
                            crate::resource::knowledge::PlanIterable::from_shape(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::Pending(_)
                        | crate::resource::knowledge::Classification::Failed(_) => {
                            panic!("fixture collection has exact shape")
                        }
                    },
                    crate::resource::AccessMissPolicy::Error,
                    session,
                )
            },
        )
        .unwrap();
        assert_eq!(
            map_deferred.template_resource_id().identity_str(),
            Some("children[?]")
        );
        assert_eq!(map_children[0].id.identity_str(), Some("children.alpha"));
        assert_eq!(map_children[1].id.identity_str(), Some("children.beta"));
        assert_ne!(map_children[0].id, map_children[1].id);
    }

    #[test]
    fn deferred_unbound_children_are_pending_with_origin() {
        let parsed = crate::parser::parse(
            "let upstream = upstream_state { source = '../upstream' }\n\
             for value in upstream.values {\n\
               mock.test.Child { identity_input = value }\n\
             }\n",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred unbound loop parses");
        let parsed = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::module_resolver::resolve_modules_providerless(
                    crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                    &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                    session,
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .expect("deferred fixture crosses the module-resolution seam")
            },
        )
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("template must expand");
        let deferred = &parsed.deferred_for_expressions()[0];
        let children = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::parser::expand_deferred_children_for_test(
                    deferred,
                    match (Value::Concrete(ConcreteValue::List(vec![
                        Value::Concrete(ConcreteValue::String("alpha".into())),
                        Value::Concrete(ConcreteValue::String("beta".into())),
                    ])))
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .unwrap()
                    {
                        crate::resource::knowledge::Classification::Known(value) => {
                            crate::resource::knowledge::PlanIterable::from_known(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::ShapeKnown(value) => {
                            crate::resource::knowledge::PlanIterable::from_shape(value).unwrap()
                        }
                        crate::resource::knowledge::Classification::Pending(_)
                        | crate::resource::knowledge::Classification::Failed(_) => {
                            panic!("fixture collection has exact shape")
                        }
                    },
                    crate::resource::AccessMissPolicy::Error,
                    session,
                )
            },
        )
        .expect("deferred children expand");

        assert_eq!(children.len(), 2);
        for (index, child) in children.iter().enumerate() {
            assert!(child.id.identity_str().is_none());
            assert_eq!(child.binding, None);
            let origin = child
                .loop_provenance
                .direct_origin()
                .expect("unbound deferred child origin");
            assert_eq!(
                origin.kind(),
                &crate::resource::LoopOriginKind::For {
                    element: crate::resource::ForLoopElement::Index(index),
                }
            );
            assert_eq!(
                origin.legacy_address().exact_state_name(),
                format!("_values[{index}]")
            );
        }
    }

    #[test]
    fn deferred_for_expression_serde_omits_absolute_file_but_preserves_line() {
        let deferred: DeferredForExpression = DeferredForExpression::new(
            Some("/abs/path.crn".to_string()),
            42,
            "for opt in cert.options".to_string(),
            DeferredForTarget::bound(absolute_binding("children"))
                .expect("fixture binding is valid"),
            Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(Value::root_resource_ref("cert", "options", Vec::new())),
                default: Box::new(Value::Concrete(ConcreteValue::List(Vec::new()))),
            }),
            ForBinding::Simple("opt".to_string()),
            LoopResource::new("mock.Target", "children"),
        );

        let json = serde_json::to_string(
            &deferred
                .clone()
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        )
        .expect("serialize deferred for expression");
        assert!(
            !json.contains("/abs/path.crn"),
            "saved-plan JSON must not contain machine-local source paths: {json}"
        );

        let decoded = serde_json::from_str::<SavedDeferredForExpression>(&json)
            .expect("deserialize deferred for expression");
        assert_eq!(decoded.file(), None);
        assert_eq!(decoded.line(), 42);
        crate::assert_differ_eq!(decoded.iterable, deferred.iterable);
    }

    #[test]
    fn deferred_for_expression_serde_preserves_relative_diagnostic_location() {
        let deferred: DeferredForExpression = DeferredForExpression::new(
            Some("modules/child/main.crn".to_string()),
            17,
            "for opt in cert.options".to_string(),
            DeferredForTarget::bound(absolute_binding("children"))
                .expect("fixture binding is valid"),
            Value::root_resource_ref("cert", "options", Vec::new()),
            ForBinding::Simple("opt".to_string()),
            Resource::new("mock.Target", "children"),
        );

        let json = serde_json::to_string(
            &deferred
                .clone()
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        )
        .expect("serialize deferred for expression");
        let decoded = serde_json::from_str::<SavedDeferredForExpression>(&json)
            .expect("deserialize deferred for expression");

        assert_eq!(decoded.file(), Some("modules/child/main.crn"));
        assert_eq!(decoded.line(), 17);
    }

    #[test]
    fn deferred_for_wire_requires_both_diagnostic_location_fields() {
        let deferred: DeferredForExpression = DeferredForExpression::new(
            None,
            0,
            "for opt in cert.options".into(),
            DeferredForTarget::bound(absolute_binding("children")).unwrap(),
            Value::root_resource_ref("cert", "options", Vec::new()),
            ForBinding::Simple("opt".into()),
            Resource::new("mock.Target", "children"),
        );
        let wire = serde_json::to_value(
            deferred
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        )
        .unwrap();
        for field in ["file", "line"] {
            assert!(
                wire.get(field).is_some(),
                "required field {field} must be serialized even when empty: {wire}"
            );
            let mut missing = wire.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<SavedDeferredForExpression>(missing).is_err(),
                "missing {field} must be rejected"
            );
        }
    }

    #[test]
    fn deferred_for_wire_rejects_absolute_diagnostic_file() {
        let deferred: DeferredForExpression = DeferredForExpression::new(
            Some("main.crn".into()),
            1,
            "for opt in cert.options".into(),
            DeferredForTarget::bound(absolute_binding("children")).unwrap(),
            Value::root_resource_ref("cert", "options", Vec::new()),
            ForBinding::Simple("opt".into()),
            Resource::new("mock.Target", "children"),
        );
        let mut wire = serde_json::to_value(
            deferred
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        )
        .unwrap();
        wire["file"] = serde_json::json!("/machine/local/main.crn");
        assert!(
            serde_json::from_value::<SavedDeferredForExpression>(wire).is_err(),
            "saved diagnostic files must be relative"
        );
    }

    #[test]
    fn deferred_diagnostic_location_moves_through_resolution_and_saved_conversion() {
        let source = Path::new("/project/modules/child/main.crn");
        let mut parsed = ParsedDeferredForExpression::new(
            (
                None,
                17,
                SourceSpan::dummy(),
                crate::parser::AuthoredExpressionText::test_for_header(
                    "let rows = for item in upstream.items { mock.test.resource {} }",
                ),
            ),
            DeferredForTarget::bound(RelativeBindingName::new("rows")).unwrap(),
            Value::resource_ref("upstream", "items", vec![]),
            ParsedDeferredForIterableState::Deferred,
            ForBinding::Simple("item".into()),
            DeferredForBody::resource(Resource::new("mock.test.resource", "rows")),
        );
        parsed.record_source_location(source, Path::new("/project"));
        let location = parsed.location().clone();
        let expression = parsed
            .resolve_bindings(&mut |binding| RootScope::new().resolve(binding))
            .into_resource_expression(&[])
            .unwrap()
            .into_expanded(
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::retained::judge_expressions(
                    &crate::parser::RootBindingResolvedParsedFile::default(),
                    &crate::schema::SchemaRegistry::new(),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                ),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .unwrap();
        assert_eq!(expression.location(), &location);
        assert_eq!(expression.file(), Some("modules/child/main.crn"));
        assert_eq!(expression.line(), 17);
        assert_eq!(expression.location().source_file(), Some(source));
        let warning = ParseWarning {
            file: Some(source.display().to_string()),
            line: 17,
            kind: WarningKind::DeferredFor,
            span: None,
            message: "deferred".into(),
        };
        assert!(expression.location().matches_deferred_warning(&warning));
        let saved = SavedDeferredForExpression::from(
            expression
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        );
        let wire = serde_json::to_value(&saved).unwrap();
        assert_eq!(wire["file"], "modules/child/main.crn");
        assert_eq!(wire["line"], 17);
        assert!(!wire.to_string().contains("/project"));
        crate::assert_differ_eq!(
            serde_json::from_value::<SavedDeferredForExpression>(wire).unwrap(),
            saved
        );
    }

    #[test]
    fn unbound_deferred_for_round_trips_null_template_identity() {
        let parsed = crate::parser::parse(
            "let upstream = upstream_state { source = '../upstream' }\n\
             for value in upstream.values {\n\
               mock.test.Child { identity_input = value }\n\
             }\n",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("unbound deferred loop parses");
        let parsed = parsed
            .into_expanded(
                &crate::schema::SchemaRegistry::new(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .expect("template must expand");
        let deferred = &parsed.deferred_for_expressions()[0];

        let json = serde_json::to_value(
            deferred
                .clone()
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        )
        .expect("serialize unbound deferred template");
        assert!(json["template_resource"]["id"]["identity"].is_null());
        let decoded = serde_json::from_value::<SavedDeferredForExpression>(json)
            .expect("deserialize unbound deferred template through Resource serde");
        assert!(matches!(
            decoded.target(),
            DeferredForTarget::Unbound { .. }
        ));
        assert_eq!(decoded.template_resource_id().identity(), None);
    }

    fn saved_bound_deferred_expression_fixture() -> CompiledDeferredForExpression {
        let mut resource: Resource<ModuleSource, LoopSlot> =
            Resource::pending_with_provider("mock", "test.resource", None);
        resource.set_attr(
            "name",
            Value::Concrete(ConcreteValue::String("good".into())),
        );
        DeferredForExpression::new(
            None,
            0,
            "for child in parent.children".to_string(),
            DeferredForTarget::bound(absolute_binding("children")).expect("valid bound target"),
            Value::root_resource_ref("parent", "children", Vec::new()),
            ForBinding::Simple("child".to_string()),
            resource,
        )
        .into_compiled(&crate::schema::SchemaRegistry::new())
        .unwrap()
    }

    #[test]
    fn deferred_effect_wire_id_uses_the_resource_id_serializer() {
        let expression = saved_bound_deferred_expression_fixture();
        let wire_id: ResourceId = expression.deferred_effect_wire_id();
        assert_eq!(wire_id.identity_str(), Some("children"));
        assert_eq!(
            expression.deferred_effect_id().identity_str(),
            "children[?]"
        );
        let effect = crate::effect::Effect::DeferredCreate(
            crate::effect::DeferredCreatePayload::new(Box::new(expression), Default::default()),
        );
        let json = serde_json::to_value(effect).expect("serialize deferred effect");
        assert_eq!(
            json["DeferredCreate"]["id"],
            serde_json::to_value(wire_id).unwrap()
        );
    }

    #[test]
    fn saved_deferred_for_rejects_top_level_resource_type_mismatch() {
        let mut json = serde_json::to_value(saved_bound_deferred_expression_fixture())
            .expect("serialize deferred expression");
        json["resource_type"] = serde_json::json!("other.x");

        let error = serde_json::from_value::<SavedDeferredForExpression>(json)
            .expect_err("top-level resource type must match the template")
            .to_string();
        assert!(
            error.contains("Invalid saved plan") && error.contains("resource_type"),
            "unexpected validation error: {error}",
        );
    }

    #[test]
    fn saved_deferred_for_rejects_top_level_attributes() {
        let mut json = serde_json::to_value(saved_bound_deferred_expression_fixture())
            .expect("serialize deferred expression");
        json["attributes"] = serde_json::json!([]);

        let error = serde_json::from_value::<SavedDeferredForExpression>(json)
            .expect_err("attributes must live only in the template resource")
            .to_string();
        assert!(error.contains("unknown field `attributes`"), "{error}");
    }

    #[test]
    fn saved_deferred_for_reports_template_provider_type_mismatch_first() {
        let mut json = serde_json::to_value(saved_bound_deferred_expression_fixture())
            .expect("serialize deferred expression");
        json["template_resource"]["id"]["provider"] = serde_json::json!("other");

        let error = serde_json::from_value::<SavedDeferredForExpression>(json)
            .expect_err("template provider must match the expression resource type")
            .to_string();
        assert!(
            error.contains("Invalid saved plan")
                && error.contains("template resource")
                && error.contains("provider/type"),
            "unexpected validation error: {error}",
        );
    }

    #[test]
    fn deferred_template_resource_equality_covers_the_whole_resource() {
        let left = DeferredForTemplateResource::new(
            Resource::<ModuleSource, LoopSlot>::pending_with_provider(
                "mock",
                "test.resource",
                None,
            ),
        );
        let mut right = left.clone();
        right.resource.binding = Some(absolute_binding("different-derived-binding"));

        crate::assert_differ_ne!(
            left,
            right,
            "wrapper equality must delegate to the complete Resource value",
        );
    }

    #[test]
    fn parsed_deferred_for_rederives_template_identity_from_its_target() {
        let owning_target = DeferredForTarget::bound(RelativeBindingName::new("right"))
            .expect("valid owning target");
        let mut resource =
            Resource::<ModuleSource, ParserPlaceholder, RelativeBindingName>::with_provider(
                "mock",
                "test.resource",
                "wrong[?]",
                None,
            );
        resource.binding = Some(RelativeBindingName::new("wrong[?]"));
        let body = DeferredForBody::resource(resource);

        let parsed = ParsedDeferredForExpression::new(
            (
                None,
                1,
                SourceSpan::dummy(),
                crate::parser::AuthoredExpressionText::test_for_header(
                    "let rows = for item in upstream.items { mock.test.resource {} }",
                ),
            ),
            owning_target,
            crate::resource::Value::<ParserPlaceholder, RelativeBindingName>::resource_ref(
                "upstream",
                "items",
                Vec::new(),
            ),
            ParsedDeferredForIterableState::Deferred,
            ForBinding::Simple("item".to_string()),
            body,
        );
        let DeferredForBody::Resource(template) = parsed.body() else {
            panic!("fixture body must remain a resource")
        };
        assert_eq!(template.id().identity_str(), Some("right[?]"));
        assert_eq!(template.binding(), Some("right[?]"));

        let expression = parsed
            .into_resource_expression(&[])
            .unwrap_or_else(|_| panic!("resource template must resolve"));
        assert_eq!(
            expression.template_resource_id().identity_str(),
            Some("right[?]")
        );
        assert_eq!(expression.template_resource_binding(), Some("right[?]"));
        assert_eq!(expression.deferred_effect_id().identity_str(), "right[?]");
    }

    fn finalization_control(bound: bool, binding: ForBinding, shape_mismatch: bool) {
        let mut parsed = crate::parser::parse(
            "let rs = for x in upstream.items { mock.test.resource { name = x } }",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap()
        .into_parsed_deferred_for_expressions()
        .remove(0);
        parsed.binding = binding;
        if !bound {
            parsed.target = DeferredForTarget::Unbound {
                template: UnboundLoopTemplate::new(
                    crate::resource::LoopSource::authored(
                        Path::new("main.crn"),
                        SourceSpan::dummy(),
                        "for x in upstream.items",
                        crate::resource::LoopKind::For,
                    ),
                    crate::resource::LegacyLoopAddress::new("_for0"),
                ),
            };
        }
        parsed.iterable = if shape_mismatch {
            Value::Concrete(ConcreteValue::Map(IndexMap::new()))
        } else {
            Value::Deferred(DeferredValue::Unavailable {
                name: crate::builtins::BuiltinFunction::env,
                args: vec![],
                reason: crate::resource::UnavailableReason::from_builtin_error(
                    "unavailable".into(),
                ),
                source_line: 0.into(),
            })
        };
        assert!(
            parsed.into_resource_expression(&[]).is_ok(),
            "main preserves the deferred resource template"
        );
    }

    #[test]
    fn for_value_keys_finalization_tolerates_shape_mismatch() {
        finalization_control(true, ForBinding::Simple("x".into()), true);
    }

    #[test]
    fn deferred_unbound_finalization_preserves_failed_knowledge() {
        finalization_control(false, ForBinding::Simple("x".into()), false);
    }

    #[test]
    fn deferred_indexed_finalization_preserves_failed_knowledge() {
        finalization_control(true, ForBinding::Indexed("i".into(), "x".into()), false);
    }

    #[test]
    fn deferred_map_finalization_preserves_failed_knowledge() {
        finalization_control(true, ForBinding::Map("k".into(), "x".into()), false);
    }

    #[test]
    fn parsed_deferred_for_conversion_rederives_template_identity_from_its_target() {
        let target =
            DeferredForTarget::bound(RelativeBindingName::new("right")).expect("valid target");
        let body = DeferredForBody::resource(Resource::<
            ModuleSource,
            ParserPlaceholder,
            RelativeBindingName,
        >::pending_with_provider(
            "mock", "test.resource", None
        ));
        let mut parsed = ParsedDeferredForExpression::new(
            (
                None,
                1,
                SourceSpan::dummy(),
                crate::parser::AuthoredExpressionText::test_for_header(
                    "let rows = for item in upstream.items { mock.test.resource {} }",
                ),
            ),
            target,
            crate::resource::Value::<ParserPlaceholder, RelativeBindingName>::resource_ref(
                "upstream",
                "items",
                Vec::new(),
            ),
            ParsedDeferredForIterableState::Deferred,
            ForBinding::Simple("item".to_string()),
            body,
        );

        let DeferredForBody::Resource(template) = &mut parsed.body else {
            panic!("fixture body must remain a resource")
        };
        template.resource.id =
            ResourceId::with_provider_identity("mock", "test.resource", "wrong[?]", None);
        template.resource.binding = Some(RelativeBindingName::new("wrong[?]"));

        let expression = parsed
            .into_resource_expression(&[])
            .unwrap_or_else(|_| panic!("resource template must resolve"));
        assert_eq!(
            expression.template_resource_id().identity_str(),
            Some("right[?]")
        );
        assert_eq!(expression.template_resource_binding(), Some("right[?]"));
        assert_eq!(expression.deferred_effect_id().identity_str(), "right[?]");
    }

    #[test]
    fn parsed_deferred_for_preserves_an_unbound_template_pending_identity() {
        let target = DeferredForTarget::Unbound {
            template: UnboundLoopTemplate::new(
                crate::resource::LoopSource::authored(
                    std::path::Path::new("main.crn"),
                    SourceSpan::dummy(),
                    "for item in upstream.items",
                    crate::resource::LoopKind::For,
                ),
                crate::resource::LegacyLoopAddress::new("_for0"),
            ),
        };
        let template = DeferredForTemplateResource::new(Resource::<
            ModuleSource,
            ParserPlaceholder,
            RelativeBindingName,
        >::pending_with_provider(
            "mock", "test.resource", None
        ));
        let pending_id = template.id().clone();
        let parsed = ParsedDeferredForExpression::new(
            (
                None,
                1,
                SourceSpan::dummy(),
                crate::parser::AuthoredExpressionText::test_for_header(
                    "let rows = for item in upstream.items { mock.test.resource {} }",
                ),
            ),
            target,
            crate::resource::Value::<ParserPlaceholder, RelativeBindingName>::resource_ref(
                "upstream",
                "items",
                Vec::new(),
            ),
            ParsedDeferredForIterableState::Deferred,
            ForBinding::Simple("item".to_string()),
            DeferredForBody::Resource(Box::new(template)),
        );
        let DeferredForBody::Resource(template) = parsed.body() else {
            panic!("fixture body must remain a resource")
        };
        assert_eq!(template.id(), &pending_id);

        let expression = parsed
            .into_resource_expression(&[])
            .unwrap_or_else(|_| panic!("resource template must resolve"));
        assert_eq!(expression.template_resource_id(), &pending_id);
    }

    #[test]
    fn saved_deferred_for_rejects_non_object_template_resource_without_panicking() {
        for malformed in [
            serde_json::json!(5),
            serde_json::json!([1]),
            serde_json::json!("x"),
        ] {
            let mut json = serde_json::to_value(saved_bound_deferred_expression_fixture())
                .expect("serialize deferred expression");
            json["template_resource"] = malformed;

            let result = std::panic::catch_unwind(|| {
                serde_json::from_value::<SavedDeferredForExpression>(json)
            });
            let error = result
                .expect("malformed saved-plan input must return an error instead of panicking")
                .expect_err("a deferred template resource must be an object")
                .to_string();
            assert!(error.contains("invalid type"), "unexpected error: {error}");
        }
    }

    #[test]
    fn saved_deferred_for_rejects_non_object_template_resource_id_without_panicking() {
        for malformed in [
            serde_json::json!(5),
            serde_json::json!([1]),
            serde_json::json!("x"),
        ] {
            let mut json = serde_json::to_value(saved_bound_deferred_expression_fixture())
                .expect("serialize deferred expression");
            json["template_resource"]["id"] = malformed;

            let result = std::panic::catch_unwind(|| {
                serde_json::from_value::<SavedDeferredForExpression>(json)
            });
            let error = result
                .expect("malformed saved-plan input must return an error instead of panicking")
                .expect_err("a deferred template resource id must be an object")
                .to_string();
            assert!(error.contains("invalid type"), "unexpected error: {error}");
        }
    }

    #[test]
    fn unbound_deferred_for_accepts_legacy_null_name_identity() {
        let parsed = crate::parser::parse(
            "let upstream = upstream_state { source = '../upstream' }\n\
             for value in upstream.values {\n\
               mock.test.Child { identity_input = value }\n\
             }\n",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("unbound deferred loop parses")
        .into_expanded(
            &crate::schema::SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("template must expand");
        let mut json = serde_json::to_value(
            parsed.deferred_for_expressions()[0]
                .clone()
                .into_compiled(&crate::schema::SchemaRegistry::new())
                .unwrap(),
        )
        .expect("serialize unbound deferred template");
        let id = json["template_resource"]["id"]
            .as_object_mut()
            .expect("template resource id");
        id.remove("identity");
        id.insert("name".to_string(), serde_json::Value::Null);

        let decoded = serde_json::from_value::<SavedDeferredForExpression>(json)
            .expect("legacy null name must retain its historical pending-identity meaning");
        assert_eq!(decoded.template_resource_id().identity(), None);
    }

    #[test]
    fn bound_deferred_for_accepts_legacy_null_name_identity() {
        let mut json = serde_json::to_value(saved_bound_deferred_expression_fixture())
            .expect("serialize bound deferred template");
        let id = json["template_resource"]["id"]
            .as_object_mut()
            .expect("template resource id");
        id.remove("identity");
        id.insert("name".to_string(), serde_json::Value::Null);

        let decoded = serde_json::from_value::<SavedDeferredForExpression>(json)
            .expect("legacy null name must derive the bound template identity from its target");
        assert_eq!(
            decoded.template_resource_id().identity_str(),
            Some("children[?]")
        );
    }

    #[test]
    fn bound_deferred_target_rejects_indexed_final_segment() {
        assert_eq!(
            BoundDeferredTarget::new(RelativeBindingName::new("rs[?]")),
            Err(BoundDeferredTargetError::TrailingIndex),
        );
        assert_eq!(
            BoundDeferredTarget::new(RelativeBindingName::new("rs[0]")),
            Err(BoundDeferredTargetError::TrailingIndex),
        );
        assert_eq!(
            BoundDeferredTarget::new(RelativeBindingName::new("rs]")),
            Err(BoundDeferredTargetError::TrailingIndex),
        );
    }

    #[test]
    fn bound_deferred_target_accepts_index_in_earlier_segment() {
        let target =
            BoundDeferredTarget::new(RelativeBindingName::new("ms[0].i_0123456789abcdef.rs"))
                .expect("a nested binding may contain an index before its final segment");
        assert_eq!(target.binding(), "ms[0].i_0123456789abcdef.rs");
        assert_eq!(
            target.template_address().to_string(),
            "ms[0].i_0123456789abcdef.rs[?]"
        );
    }

    #[test]
    fn bound_deferred_target_rejects_unknown_saved_plan_fields() {
        let error = serde_json::from_str::<DeferredForTarget>(
            r#"{"kind":"bound","binding":"children","template":"x"}"#,
        )
        .expect_err("unknown bound target fields must not be ignored")
        .to_string();
        assert!(error.contains("unknown field `template`"), "{error}");
    }

    #[test]
    fn bound_deferred_for_wire_matches_resource_shape_byte_for_byte() {
        #[derive(serde::Serialize)]
        struct ResourceShapedWire<'a> {
            file: Option<&'a str>,
            line: usize,
            header: &'a str,
            resource_type: &'a str,
            target: &'a DeferredForTarget,
            iterable: &'a Value,
            binding: &'a ForBinding,
            template_resource: &'a Resource<ModuleSource, LoopSlot, AbsoluteBindingAddress, ()>,
        }

        let mut resource: Resource<ModuleSource, LoopSlot> =
            Resource::with_provider("mock", "Target", "legacy-independent-identity", None);
        resource.binding = Some(absolute_binding("children[?]"));
        resource.directives = crate::resource::Directives::<AbsoluteBindingAddress>::default()
            .with_prevent_destroy(true)
            .into_loop_template();
        resource.set_attr(
            "tags",
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "Environment".to_string(),
                Value::Concrete(ConcreteValue::String("test".into())),
            )]))),
        );
        resource.default_tag_keys.insert("Environment".to_string());
        let source = crate::resource::LoopSource::authored(
            std::path::Path::new("resource-shaped.crn"),
            SourceSpan {
                start_byte: 0,
                end_byte: 5,
                start_line: 1,
                start_column: 1,
                end_line: 1,
                end_column: 6,
            },
            "for x",
            crate::resource::LoopKind::For,
        );
        resource.loop_provenance =
            crate::resource::LoopProvenance::direct(crate::resource::LoopElementOrigin::new(
                crate::resource::LoopOriginKind::For {
                    element: crate::resource::ForLoopElement::Index(0),
                },
                source,
                crate::resource::LegacyLoopAddress::new("_for0[0]"),
            ));
        let expression = DeferredForExpression::new(
            Some("ignored.crn".to_string()),
            9,
            "for child in parent.children".to_string(),
            DeferredForTarget::bound(absolute_binding("children"))
                .expect("fixture binding is non-empty"),
            Value::root_resource_ref("parent", "children", Vec::new()),
            ForBinding::Simple("child".to_string()),
            resource,
        )
        .into_compiled(&crate::schema::SchemaRegistry::new())
        .unwrap();
        assert_eq!(
            expression.template_resource_id().identity_str(),
            Some("children[?]")
        );
        assert_eq!(expression.template_resource_binding(), Some("children[?]"));
        let resource_type = expression.resource_type();
        let resource_shaped = ResourceShapedWire {
            file: expression.file(),
            line: expression.line(),
            header: &expression.header,
            resource_type,
            target: expression.target(),
            iterable: &expression.iterable,
            binding: &expression.binding,
            template_resource: expression.template_resource().as_resource(),
        };

        assert_eq!(
            serde_json::to_vec(&expression).expect("serialize typed deferred expression"),
            serde_json::to_vec(&resource_shaped).expect("serialize resource-shaped expression"),
        );
        assert_eq!(
            serde_json::to_string(expression.target()).expect("serialize bound target"),
            r#"{"kind":"bound","binding":"children"}"#,
        );
    }

    #[test]
    fn bound_deferred_target_rejects_empty_binding_without_panicking() {
        let construction =
            std::panic::catch_unwind(|| BoundDeferredTarget::new(RelativeBindingName::new("")));
        assert!(
            construction.is_ok(),
            "public construction must not panic for an empty runtime binding"
        );
        assert_eq!(
            construction.unwrap(),
            Err(BoundDeferredTargetError::InvalidIdentity(
                ResourceIdentityError::Empty,
            )),
        );
    }

    #[test]
    fn unbound_deferred_target_requires_serialized_loop_kind() {
        let parsed = crate::parser::parse(
            "let upstream = upstream_state { source = '../upstream' }\n\
             for value in upstream.values {\n\
               mock.test.Child { identity_input = value }\n\
             }\n",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("deferred unbound loop parses");
        let parsed = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::module_resolver::resolve_modules_providerless(
                    crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                    &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                    session,
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .expect("deferred fixture crosses the module-resolution seam")
            },
        );
        let target = parsed.deferred_for_expressions()[0].target();
        let mut json = serde_json::to_value(target).expect("serialize deferred target");
        json["template"]["source"]
            .as_object_mut()
            .expect("loop source object")
            .remove("kind");

        let error = serde_json::from_value::<DeferredForTarget>(json)
            .expect_err("format 29 requires the serialized loop kind");
        assert!(
            error.to_string().contains("missing field `kind`"),
            "{error}"
        );
    }

    #[test]
    fn replaces_for_value_with_bound_value() {
        let v = LoopValue::Deferred(DeferredValue::Placeholder(LoopSlot::Value));
        let v = substitute_placeholder(
            v,
            None,
            None,
            &Value::Concrete(ConcreteValue::String("acct-1".into())),
        )
        .unwrap();
        crate::assert_differ_eq!(v, Value::Concrete(ConcreteValue::String("acct-1".into())));
    }

    fn for_value_field(name: &str) -> LoopValue {
        crate::resource::apply_postfix_access(
            LoopValue::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
            PathSegment::Field {
                name: name.to_string(),
            },
            1,
            crate::resource::AccessMissPolicy::Error,
        )
        .expect("deferred for-value access")
    }

    #[test]
    fn coalesce_placeholder_uses_present_left_without_evaluating_default() {
        let value = LoopValue::Deferred(DeferredValue::Coalesce {
            value: Box::new(for_value_field("name")),
            // This access would fail if the fallback were evaluated eagerly.
            default: Box::new(for_value_field("missing")),
        });
        let item = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("present".into())),
        )])));

        let value = substitute_placeholder(value, None, None, &item).expect("substitute coalesce");
        crate::assert_differ_eq!(
            value,
            Value::Concrete(ConcreteValue::String("present".into())),
        );
    }

    #[test]
    fn coalesce_placeholder_uses_default_for_direct_missing_field() {
        let value = LoopValue::Deferred(DeferredValue::Coalesce {
            value: Box::new(for_value_field("optional")),
            default: Box::new(LoopValue::Concrete(ConcreteValue::String(
                "fallback".into(),
            ))),
        });
        let item = Value::Concrete(ConcreteValue::Map(IndexMap::new()));

        let value = substitute_placeholder(value, None, None, &item).expect("substitute coalesce");
        crate::assert_differ_eq!(
            value,
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );
    }

    #[test]
    fn coalesce_placeholder_substitutes_default_when_left_remains_unknown() {
        let value = LoopValue::Deferred(DeferredValue::Coalesce {
            value: Box::new(loop_resource_ref("up", "optional")),
            default: Box::new(for_value_field("name")),
        });
        let item = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("fallback".into())),
        )])));

        let value = substitute_placeholder(value, None, None, &item).expect("substitute coalesce");
        let Value::Deferred(DeferredValue::Coalesce {
            value: left,
            default,
        }) = value
        else {
            panic!("unknown left must retain coalesce");
        };
        assert!(matches!(
            left.as_ref(),
            Value::Deferred(DeferredValue::ResourceRef { .. })
        ));
        crate::assert_differ_eq!(
            default.as_ref(),
            &Value::Concrete(ConcreteValue::String("fallback".into())),
        );
    }

    #[test]
    fn coalesce_placeholder_defers_missing_default_access_while_left_is_unknown() {
        let value = LoopValue::Deferred(DeferredValue::Coalesce {
            value: Box::new(loop_resource_ref("up", "optional")),
            default: Box::new(for_value_field("missing")),
        });
        let item = Value::Concrete(ConcreteValue::Map(IndexMap::new()));

        let value = substitute_placeholder(value, None, None, &item)
            .expect("an unselected fallback must not raise its access error");

        let Value::Deferred(DeferredValue::Coalesce { default, .. }) = value else {
            panic!("unknown left must retain coalesce")
        };
        assert!(matches!(
            default.as_ref(),
            Value::Deferred(DeferredValue::Access(_))
        ));
    }

    #[test]
    fn replaces_for_key_with_key_string() {
        let v = LoopValue::Deferred(DeferredValue::Placeholder(LoopSlot::Key));
        let v = substitute_placeholder(
            v,
            None,
            Some("east"),
            &Value::Concrete(ConcreteValue::String("ignored".into())),
        )
        .unwrap();
        crate::assert_differ_eq!(v, Value::Concrete(ConcreteValue::String("east".into())));
    }

    #[test]
    fn replaces_for_index_with_integer_index() {
        let v = LoopValue::Deferred(DeferredValue::Placeholder(LoopSlot::Index));
        let v = substitute_placeholder(
            v,
            Some(7),
            None,
            &Value::Concrete(ConcreteValue::String("ignored".into())),
        )
        .unwrap();
        crate::assert_differ_eq!(v, Value::Concrete(ConcreteValue::Int(7)));
    }

    #[test]
    fn leaves_pending_reread_unchanged() {
        let pending = crate::resource::PendingReRead::read_failed("retry");
        let v = LoopValue::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            pending.clone(),
        )));
        let v = substitute_placeholder(
            v,
            Some(0),
            Some("k"),
            &Value::Concrete(ConcreteValue::String("anything".into())),
        )
        .unwrap();
        // Unknowns never compare equal, so inspect the surviving reason.
        match v {
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(actual))) => {
                assert_eq!(actual, pending);
            }
            other => panic!("PendingReRead must pass through unchanged, got {other:?}"),
        }
    }

    #[test]
    fn recurses_into_compound_values() {
        let v = LoopValue::Concrete(ConcreteValue::List(vec![
            LoopValue::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
            LoopValue::Concrete(ConcreteValue::Map({
                let mut m = indexmap::IndexMap::new();
                m.insert(
                    "k".into(),
                    LoopValue::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
                );
                m
            })),
            LoopValue::Deferred(DeferredValue::Interpolation(vec![InterpolationPart::Expr(
                LoopValue::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
            )])),
        ]));
        let v = substitute_placeholder(
            v,
            None,
            None,
            &Value::Concrete(ConcreteValue::String("X".into())),
        )
        .unwrap();
        match &v {
            Value::Concrete(ConcreteValue::List(items)) => {
                crate::assert_differ_eq!(
                    items[0],
                    Value::Concrete(ConcreteValue::String("X".into()))
                );
                match &items[1] {
                    Value::Concrete(ConcreteValue::Map(m)) => {
                        crate::assert_differ_eq!(
                            m["k"],
                            Value::Concrete(ConcreteValue::String("X".into()))
                        );
                    }
                    other => panic!("expected Map, got {:?}", other),
                }
                match &items[2] {
                    Value::Deferred(DeferredValue::Interpolation(parts)) => match &parts[0] {
                        InterpolationPart::Expr(inner) => {
                            crate::assert_differ_eq!(
                                *inner,
                                Value::Concrete(ConcreteValue::String("X".into()))
                            );
                        }
                        _ => panic!("expected Expr part"),
                    },
                    other => panic!("expected Interpolation, got {:?}", other),
                }
            }
            other => panic!("expected List, got {:?}", other),
        }
    }

    #[test]
    fn legacy_string_sentinel_is_no_longer_recognised() {
        // Only a typed loop slot is substituted. A bare string that
        // happens to match the historical sentinel must be left alone.
        let v = LoopValue::Concrete(ConcreteValue::String("(known after upstream apply)".into()));
        let v = substitute_placeholder(
            v,
            None,
            None,
            &Value::Concrete(ConcreteValue::String("X".into())),
        )
        .unwrap();
        crate::assert_differ_eq!(
            v,
            Value::Concrete(ConcreteValue::String("(known after upstream apply)".into()))
        );
    }
}

impl<P: ValueKind, B: BindingAddress> ValidateExpr<P, B> {
    pub(crate) fn try_map_stage<Q: ValueKind, E>(
        &self,
        map: &mut impl FnMut(&Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<ValidateExpr<Q, B>, E> {
        self.try_map_bound_arguments(&mut |_, _, value| map(value))
    }

    pub(crate) fn try_map_bound_arguments<Q: ValueKind, E>(
        &self,
        map: &mut impl FnMut(&str, &str, &Value<P, B>) -> Result<Value<Q, B>, E>,
    ) -> Result<ValidateExpr<Q, B>, E> {
        Ok(match self {
            Self::Bool(v) => ValidateExpr::Bool(*v),
            Self::Int(v) => ValidateExpr::Int(*v),
            Self::Float(v) => ValidateExpr::Float(*v),
            Self::Duration(v) => ValidateExpr::Duration(*v),
            Self::String(v) => ValidateExpr::String(v.clone()),
            Self::Var(v) => ValidateExpr::Var(v.clone()),
            Self::Access { argument, path } => ValidateExpr::Access {
                argument: argument.clone(),
                path: path.clone(),
            },
            Self::BoundArgument {
                argument,
                operand,
                value,
            } => ValidateExpr::BoundArgument {
                argument: argument.clone(),
                operand: operand.clone(),
                value: map(argument, operand, value)?,
            },
            Self::IntegerArithmetic {
                lhs,
                op,
                rhs,
                operator_span,
            } => ValidateExpr::IntegerArithmetic {
                lhs: Box::new(lhs.try_map_bound_arguments(map)?),
                op: *op,
                rhs: Box::new(rhs.try_map_bound_arguments(map)?),
                operator_span: operator_span.clone(),
            },
            Self::Compare { lhs, op, rhs } => ValidateExpr::Compare {
                lhs: Box::new(lhs.try_map_bound_arguments(map)?),
                op: op.clone(),
                rhs: Box::new(rhs.try_map_bound_arguments(map)?),
            },
            Self::And(lhs, rhs) => ValidateExpr::And(
                Box::new(lhs.try_map_bound_arguments(map)?),
                Box::new(rhs.try_map_bound_arguments(map)?),
            ),
            Self::Or(lhs, rhs) => ValidateExpr::Or(
                Box::new(lhs.try_map_bound_arguments(map)?),
                Box::new(rhs.try_map_bound_arguments(map)?),
            ),
            Self::Not(v) => ValidateExpr::Not(Box::new(v.try_map_bound_arguments(map)?)),
            Self::FunctionCall { name, args } => ValidateExpr::FunctionCall {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|arg| arg.try_map_bound_arguments(map))
                    .collect::<Result<_, _>>()?,
            },
            Self::Null => ValidateExpr::Null,
        })
    }

    pub(crate) fn bound_arguments(&self) -> impl Iterator<Item = (&str, &str, &Value<P, B>)> {
        let mut pending = vec![self];
        std::iter::from_fn(move || {
            while let Some(expression) = pending.pop() {
                match expression {
                    Self::BoundArgument {
                        argument,
                        operand,
                        value,
                    } => {
                        return Some((argument.as_str(), operand.as_str(), value));
                    }
                    Self::IntegerArithmetic { lhs, rhs, .. }
                    | Self::Compare { lhs, rhs, .. }
                    | Self::And(lhs, rhs)
                    | Self::Or(lhs, rhs) => {
                        pending.push(rhs.as_ref());
                        pending.push(lhs.as_ref());
                    }
                    Self::Not(inner) => pending.push(inner.as_ref()),
                    Self::FunctionCall { args, .. } => pending.extend(args.iter().rev()),
                    Self::Bool(_)
                    | Self::Int(_)
                    | Self::Float(_)
                    | Self::Duration(_)
                    | Self::String(_)
                    | Self::Var(_)
                    | Self::Access { .. }
                    | Self::Null => {}
                }
            }
            None
        })
    }
}

impl crate::resource::InsideSecret for PlaceholderAccessError {
    fn inside_secret(mut self) -> Self {
        self.message = crate::resource::INSIDE_SECRET_MESSAGE.into();
        self
    }
}

impl<E, T: crate::resource::ValueKind, D>
    File<E, crate::resource::NoPlaceholder, T, D, crate::resource::AbsoluteBindingAddress>
where
    D: DeferredForPhaseTraversal<
            crate::resource::NoPlaceholder,
            T,
            crate::resource::AbsoluteBindingAddress,
        >,
{
    /// Admit the whole desired managed/data-source set, including deferred
    /// templates and conditional branches, before provider initialization.
    pub(crate) fn provider_plan(&self) -> crate::provider::ProviderPlan {
        let mut plan = crate::provider::ProviderPlan::state_only();
        for resource in self.iter_all_resources() {
            match resource {
                ResourceRef::Resource(resource) => {
                    plan.include(&resource.id, resource.attributes.iter())
                }
                ResourceRef::DataSource(source) => {
                    plan.include(&source.id, source.attributes.iter())
                }
                ResourceRef::Deferred { resource, .. } => {
                    plan.include(resource.id(), resource.attributes().iter())
                }
                ResourceRef::LiveComposition(_) => {}
            }
        }
        plan
    }
}

impl<E, P, T, D, B> File<E, P, T, D, B>
where
    P: ValueKind,
    T: ValueKind,
    B: BindingAddress,
{
    /// Immutable parser/admission evidence, independent of public AST mutations.
    pub fn authored_inputs(
        &self,
    ) -> Result<&crate::input_rules::AuthoredInputs, crate::input_rules::AuthoredInputUnavailable>
    {
        self.authored_inputs
            .as_deref()
            .ok_or(crate::input_rules::AuthoredInputUnavailable)
    }
    pub(crate) fn attach_authored_inputs(&mut self, inputs: crate::input_rules::AuthoredInputs) {
        self.authored_inputs = Some(std::sync::Arc::new(inputs));
    }
}

#[cfg(test)]
mod diagnostic_order_tests {
    #[test]
    fn template_metadata_values_keep_resource_declaration_order() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/diagnostic_order/metadata_values");
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let mut parsed = crate::config_loader::parse_directory(
            &crate::paths::ResolvedPath::new(root).unwrap(),
            &context,
        )
        .unwrap()
        .into_parsed();
        parsed.capture_template_dependency_values();
        let mut seen = Vec::new();
        parsed
            .parser_binding_metadata
            .try_visit_values(&mut |value| {
                if let crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
                    value,
                )) = value
                    && let Some(name) = value
                        .diagnostic_literal()
                        .and_then(|value| value.strip_prefix("meta-"))
                {
                    seen.push(name.to_owned());
                }
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(seen, ["zulu", "alpha", "quartz", "bravo", "mango", "delta"]);
    }
}

impl From<crate::resource::SecretInPublicPosition> for PlaceholderAccessError {
    fn from(error: crate::resource::SecretInPublicPosition) -> Self {
        Self {
            line: 0,
            message: error.to_string(),
            absence: None,
        }
    }
}
