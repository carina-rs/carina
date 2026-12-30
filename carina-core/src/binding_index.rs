//! Single source of truth for binding-name lookups (#2231 / #2251).
//!
//! Three sibling views live here, each answering a different question
//! about the same set of names declared in a parsed Carina configuration:
//!
//! - [`BindingNameSet`] — "is this identifier in scope at all?" View
//!   for the parser and LSP scope-check pass. Records all eight
//!   declaration kinds the parser tracks (resource, argument, module
//!   call, upstream state, import alias, user function, variable,
//!   structural binding from let-of-if/for/read).
//! - [`BindingIndex`] — "what statically known attribute surface does this
//!   binding point at?" Schema/composition-aware view. Used by validation
//!   and the LSP.
//! - [`ResolvedBindings`] — "what attribute values does this binding
//!   actually carry?" Value-aware view. Used by the resolver and
//!   executor. Includes upstream-state bindings that have no `Resource`
//!   or `ResourceSchema`.
//!
//! The three are separate types rather than fields on one because their
//! invariants differ — `BindingIndex` requires a typed validation target,
//! `ResolvedBindings` requires only attribute values (no schema),
//! `BindingNameSet` requires only the name and an origin tag. Callers that
//! need more than one view hold them side by side.
//!
//! Built once at the parse → validate boundary, then borrowed. Resource
//! discovery is **top-level only** (`iter_top_level_resources`) on purpose:
//! for-body template resources carry a parser-synthesised binding name
//! used for address derivation, but those names are an internal detail
//! and were never visible to validation's `binding_map` pre-#2231.
//! Surfacing them through `BindingIndex` would let ResourceRefs name
//! them, which is a behaviour change neither validation nor the LSP
//! wants. Wait bindings are then layered on top as aliases of their
//! target validation surface because `<wait>.<attr>` is addressable DSL.
//! The LSP still walks `iter_all_resources` separately for its own
//! checks (so for-body type/enum diagnostics fire); only the
//! binding-name table is scoped.
//!
//! ```ignore
//! let index = BindingIndex::from_parsed(&parsed, &registry, &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()));
//! if let Some(entry) = index.get("vpc") {
//!     // entry.target is the statically known validation surface
//! }
//! ```

use crate::data_source_value::{DataSourceValue, DataSourceValues};
use crate::parser::{DeferredIfBody, TopLevelResourceRef};
use crate::resource::composition::CompositionRuntimeRef;
use crate::resource::{
    AbsoluteBindingAddress, AccessPath, BindingAddress, LiveComposition, ModuleSource,
    ParserPlaceholder, PathSegment, PlaceholderKind, PlanInputCurrent, ReferencePathRef,
    RelativeBindingName, ResolvedResource, Resource, ResourceId, SavedComposition,
    SavedModuleSource, State, Subscript, Value,
};
use crate::schema::{
    AttrTypeKind, CompiledAttributeType as AttributeType, CompiledResourceSchema as ResourceSchema,
    SchemaKind, SchemaRegistry, Shape, TypeInSchema, suggest_similar_name,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Statically known validation surface for a binding.
#[derive(Debug)]
pub enum BindingTarget<'a, B: BindingAddress = RelativeBindingName> {
    Schema(&'a ResourceSchema),
    LiveComposition(&'a LiveComposition<ParserPlaceholder, B>),
    ModuleCall(&'a crate::module_resolver::ResolvedModuleSignature),
    Argument(&'a crate::parser::TypeExpr),
    UpstreamState(crate::upstream_exports::UpstreamReferenceExports<'a>),
}

impl<B: BindingAddress> Copy for BindingTarget<'_, B> {}

impl<B: BindingAddress> Clone for BindingTarget<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}

/// One entry in the binding index. The target is non-`Option`: managed/data
/// bindings whose schemas cannot be resolved are skipped, while compositions
/// always carry their declared attribute map directly.
#[derive(Debug)]
pub struct BindingEntry<'a, B: BindingAddress = RelativeBindingName> {
    pub target: BindingTarget<'a, B>,
}

/// Whether a path-shape mismatch is owned by this lookup or by a dedicated
/// diagnostic pass. Ordinary reference compatibility preserves the historic
/// upstream shape diagnostics; postfix validation requests a strict result
/// for schema/value-backed bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReferenceTypeCheck {
    Compatibility,
    PostfixAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvalidAccessPolicy {
    Unchecked,
    Error,
}

impl ReferenceTypeCheck {
    fn invalid_access_policy<B: BindingAddress>(
        self,
        target: BindingTarget<'_, B>,
    ) -> InvalidAccessPolicy {
        match (self, target) {
            // Upstream shape errors carry purpose-built guidance such as
            // "iterate the list" and must remain authoritative.
            (Self::PostfixAccess, BindingTarget::UpstreamState(_)) | (Self::Compatibility, _) => {
                InvalidAccessPolicy::Unchecked
            }
            (
                Self::PostfixAccess,
                BindingTarget::Schema(_)
                | BindingTarget::LiveComposition(_)
                | BindingTarget::ModuleCall(_)
                | BindingTarget::Argument(_),
            ) => InvalidAccessPolicy::Error,
        }
    }
}

/// One type constraint on a reference path, paired with the definition
/// context required to interpret any nested schema `Ref`s.
#[derive(Debug, Clone)]
struct ResolvedTypeConstraint {
    attr_type: Box<AttributeType>,
    defs: BTreeMap<String, AttributeType>,
}

impl ResolvedTypeConstraint {
    fn new(attr_type: AttributeType, defs: BTreeMap<String, AttributeType>) -> Self {
        Self {
            attr_type: Box::new(attr_type),
            defs,
        }
    }

    fn type_in_schema(&self) -> TypeInSchema<'_, crate::schema::Compiled> {
        self.attr_type.in_schema(&self.defs)
    }

    fn narrow<B: BindingAddress>(
        self,
        segments: &[PathSegment],
        path: &AccessPath<B>,
        invalid_access: InvalidAccessPolicy,
    ) -> Result<Option<Self>, RefTypeError> {
        let rendered_path = path.to_dot_string();
        let narrowed = narrow_type(
            &self.attr_type,
            segments,
            &self.defs,
            &rendered_path,
            invalid_access,
        )?
        .cloned();
        Ok(narrowed.map(|attr_type| Self::new(attr_type, self.defs)))
    }
}

/// How the type exposed at the current reference boundary was established.
///
/// The variant is part of the constraint itself so a declared composition
/// boundary cannot lose (or accidentally gain) that provenance independently
/// of its type.
#[derive(Debug, Clone)]
enum AuthoritativeTypeConstraint {
    Direct(ResolvedTypeConstraint),
    DeclaredCompositionAttribute(ResolvedTypeConstraint),
}

impl AuthoritativeTypeConstraint {
    fn constraint(&self) -> &ResolvedTypeConstraint {
        match self {
            Self::Direct(constraint) | Self::DeclaredCompositionAttribute(constraint) => constraint,
        }
    }

    fn into_constraint(self) -> ResolvedTypeConstraint {
        match self {
            Self::Direct(constraint) | Self::DeclaredCompositionAttribute(constraint) => constraint,
        }
    }

    fn narrow<B: BindingAddress>(
        self,
        segments: &[PathSegment],
        path: &AccessPath<B>,
        invalid_access: InvalidAccessPolicy,
    ) -> Result<Option<Self>, RefTypeError> {
        match self {
            Self::Direct(constraint) => Ok(constraint
                .narrow(segments, path, invalid_access)?
                .map(AuthoritativeTypeConstraint::Direct)),
            Self::DeclaredCompositionAttribute(constraint) => Ok(constraint
                .narrow(segments, path, invalid_access)?
                .map(AuthoritativeTypeConstraint::DeclaredCompositionAttribute)),
        }
    }

    fn is_declared_composition_attribute(&self) -> bool {
        matches!(self, Self::DeclaredCompositionAttribute(_))
    }
}

/// A reference-path type together with every constraint preserved across
/// composition boundaries.
///
/// `authoritative` is the source type exposed at the current boundary. For a
/// declared composition attribute it is the lifted declaration; the forwarded
/// source and all constraints accumulated by earlier composition attributes
/// live in `evidence`. Assignability must check both. This prevents an
/// unrefined declaration such as `String` from erasing incompatible refinement
/// evidence while keeping the declaration authoritative for consumers.
#[derive(Debug, Clone)]
pub struct ResolvedRefType {
    authoritative: AuthoritativeTypeConstraint,
    evidence: Vec<ResolvedTypeConstraint>,
}

/// A declared value retains its original reference evidence by construction.
/// This view is created after path narrowing and has no narrowing/erasure API.
/// Every later sink fully judges the declaration and re-admits the original's
/// identified leaves using that sink's catalog and authority. Identity-less
/// leaves keep the declaration's deferred value checks.
pub(crate) struct DeclaredValueSource {
    original: ResolvedRefType,
    declaration: crate::validation::LiftedType,
}

pub(crate) enum DeclaredValueAssignment {
    Assignable,
    Rejected(RefTypeAssignabilityError),
    /// The incoming module boundary rejects this source before a later sink.
    /// Its existing call-boundary diagnostic owns the failure.
    IncomingBoundaryMismatch,
}

impl DeclaredValueAssignment {
    pub(crate) fn from_result(result: Result<(), RefTypeAssignabilityError>) -> Self {
        match result {
            Ok(()) => Self::Assignable,
            Err(error) => Self::Rejected(error),
        }
    }
}

impl DeclaredValueSource {
    pub(crate) fn declaration_type(&self) -> TypeInSchema<'_, crate::schema::Compiled> {
        TypeInSchema::schemaless(&self.declaration)
    }

    pub(crate) fn original(&self) -> &ResolvedRefType {
        &self.original
    }

    pub(crate) fn incoming_mismatch<B: BindingAddress>(
        &self,
        bindings: &BindingIndex<'_, B>,
    ) -> bool {
        self.original.has_proven_mismatch_at(
            self.declaration
                .assignment_sink(&bindings.provider_context().custom_types),
        )
    }

    pub(crate) fn assignment_to_sink<B: BindingAddress>(
        &self,
        sink: crate::schema::AssignmentSink<'_, crate::schema::Compiled>,
        bindings: &BindingIndex<'_, B>,
    ) -> DeclaredValueAssignment {
        TypeInSchema::schemaless(&self.declaration).declared_assignment_to(
            &self.original,
            self.declaration
                .assignment_sink(&bindings.provider_context().custom_types),
            sink,
            bindings,
        )
    }
}

/// The first source constraint that failed assignment to a sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefTypeMismatch {
    types: crate::schema::MismatchTypeNames,
    declared: Option<String>,
}

/// Reference assignment distinguishes a proven mismatch from missing schemas.
#[derive(Debug, Clone, PartialEq)]
pub enum RefTypeAssignabilityError {
    Mismatch(RefTypeMismatch),
    Unchecked(Box<crate::parser::CustomTypeValidationError>),
}

impl RefTypeMismatch {
    pub(crate) fn direct(types: crate::schema::MismatchTypeNames) -> Self {
        Self {
            types,
            declared: None,
        }
    }

    pub fn actual_type_name(&self) -> &str {
        self.types.actual()
    }

    pub fn expected_type_name(&self) -> &str {
        self.types.expected()
    }

    pub fn type_names(&self) -> &crate::schema::MismatchTypeNames {
        &self.types
    }

    /// Present only when forwarded/inferred evidence failed after the
    /// authoritative declared type had already passed.
    pub fn declared_type_name(&self) -> Option<&str> {
        self.declared.as_deref()
    }

    pub fn origin_description<B: BindingAddress>(&self, path: ReferencePathRef<'_, B>) -> String {
        match &self.declared {
            Some(declared) => format!("from {}, declared {}", path.to_dot_string(), declared),
            None => format!("from {}", path.to_dot_string()),
        }
    }
}

impl ResolvedRefType {
    pub(crate) fn iterable_constraints(
        &self,
    ) -> impl Iterator<Item = TypeInSchema<'_, crate::schema::Compiled>> {
        self.constraints().filter_map(|ty| ty.iterable_element())
    }

    pub(crate) fn reference_assignment<'a>(
        &'a self,
        sink: crate::schema::AssignmentSink<'a, crate::schema::Compiled>,
        mut judge: impl FnMut(
            TypeInSchema<'a, crate::schema::Compiled>,
        ) -> crate::schema::assignability::AssignmentRelation<'a>,
    ) -> Result<crate::schema::assignability::AssignmentRelation<'a>, RefTypeMismatch> {
        use crate::schema::assignability::AssignmentRelation;
        let mut relations = Vec::new();
        for (index, constraint) in self.constraints().enumerate() {
            let relation = judge(constraint);
            if let AssignmentRelation::Mismatch = relation {
                return Err(RefTypeMismatch {
                    types: crate::schema::MismatchTypeNames::for_types(*sink, constraint),
                    declared: (index > 0 && self.authoritative.is_declared_composition_attribute())
                        .then(|| self.display_type_name()),
                });
            }
            relations.push(relation);
        }
        Ok(AssignmentRelation::all(relations))
    }

    /// Admission must retain both the declaration and every forwarded source.
    pub(crate) fn constraints(
        &self,
    ) -> impl Iterator<Item = TypeInSchema<'_, crate::schema::Compiled>> {
        std::iter::once(self.authoritative.constraint())
            .chain(&self.evidence)
            .map(ResolvedTypeConstraint::type_in_schema)
    }

    pub(crate) fn mismatch_type_names(
        &self,
        expected: TypeInSchema<'_, crate::schema::Compiled>,
    ) -> crate::schema::MismatchTypeNames {
        crate::schema::MismatchTypeNames::for_types(
            expected,
            self.authoritative.constraint().type_in_schema(),
        )
    }

    /// Retain the original source at a declared value boundary. Every later
    /// sink checks the declaration and re-admits original identities with its
    /// own authority, so an earlier provider's edge cannot be forwarded as proof.
    pub(crate) fn with_value_declaration<B: BindingAddress>(
        self,
        type_expr: &crate::parser::TypeExpr,
        bindings: &BindingIndex<'_, B>,
    ) -> Option<DeclaredValueSource> {
        fn is_value_constraint(type_expr: &crate::parser::TypeExpr) -> bool {
            use crate::parser::TypeExpr;

            match type_expr {
                // Handle annotations do not declare ordinary value types.
                // Unresolved dotted annotations await provider classification.
                TypeExpr::Ref(_path) | TypeExpr::DottedUnresolved(_path) => false,
                TypeExpr::List(inner) | TypeExpr::Map(inner) => is_value_constraint(inner),
                TypeExpr::Struct { fields } => fields
                    .iter()
                    .all(|(_name, field)| is_value_constraint(field)),
                TypeExpr::Union(members) => members.iter().all(is_value_constraint),
                TypeExpr::String
                | TypeExpr::Bool
                | TypeExpr::Int
                | TypeExpr::Float
                | TypeExpr::Duration
                | TypeExpr::Simple(_)
                | TypeExpr::UnloadedSchemaType(_)
                | TypeExpr::SchemaType { owned: _ }
                | TypeExpr::StringLiteral(_) => true,
            }
        }

        if !is_value_constraint(type_expr) {
            return None;
        }
        let resolved = bindings.resolve_declared_type(type_expr).ok()?;
        let declaration = crate::validation::lift_type_expr(&resolved)?;
        Some(DeclaredValueSource {
            original: self,
            declaration,
        })
    }

    fn new(attr_type: AttributeType, defs: BTreeMap<String, AttributeType>) -> Self {
        Self {
            authoritative: AuthoritativeTypeConstraint::Direct(ResolvedTypeConstraint::new(
                attr_type, defs,
            )),
            evidence: Vec::new(),
        }
    }

    fn with_declared_type(declared: ResolvedTypeConstraint, inferred: Option<Self>) -> Self {
        let mut evidence = Vec::new();
        if let Some(inferred) = inferred {
            evidence.push(inferred.authoritative.into_constraint());
            evidence.extend(inferred.evidence);
        }
        Self {
            authoritative: AuthoritativeTypeConstraint::DeclaredCompositionAttribute(declared),
            evidence,
        }
    }

    fn narrow<B: BindingAddress>(
        self,
        segments: &[PathSegment],
        path: &AccessPath<B>,
        invalid_access: InvalidAccessPolicy,
    ) -> Result<Option<Self>, RefTypeError> {
        let Some(authoritative) = self.authoritative.narrow(segments, path, invalid_access)? else {
            return Ok(None);
        };
        let evidence = self
            .evidence
            .into_iter()
            .map(|constraint| constraint.narrow(segments, path, invalid_access))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect();
        Ok(Some(Self {
            authoritative,
            evidence,
        }))
    }

    /// Human-readable name of the authoritative boundary type.
    ///
    /// This is for diagnostics only. Call [`Self::is_assignable_to_sink`] for
    /// type compatibility so inferred evidence is not bypassed.
    pub fn display_type_name(&self) -> String {
        self.authoritative
            .constraint()
            .type_in_schema()
            .resolved_type_name()
    }

    /// The managed resource type when this reference is a bare structural
    /// handle. Value validators use this to preserve the language-level
    /// "handle, not a value" diagnostic instead of presenting the capability
    /// as an ordinary scalar type mismatch.
    pub fn resource_handle_type(&self) -> Option<crate::parser::ResourceTypePath> {
        match self.authoritative.constraint().attr_type.kind() {
            AttrTypeKind::ResourceHandle {
                provider,
                resource_type,
                ..
            } => Some(crate::parser::ResourceTypePath::new(
                provider.clone(),
                resource_type.clone(),
            )),
            AttrTypeKind::UnloadedSchemaType(_)
            | AttrTypeKind::String { .. }
            | AttrTypeKind::Reference {
                identity: _,
                pattern: _,
                length: _,
            }
            | AttrTypeKind::StringLiteralSet { .. }
            | AttrTypeKind::Int { .. }
            | AttrTypeKind::Float { .. }
            | AttrTypeKind::Bool
            | AttrTypeKind::Duration
            | AttrTypeKind::Enum { .. }
            | AttrTypeKind::List { .. }
            | AttrTypeKind::Map { .. }
            | AttrTypeKind::Struct { .. }
            | AttrTypeKind::Union(_)
            | AttrTypeKind::Ref(_) => None,
        }
    }

    /// Require the authoritative boundary type and every inferred constraint
    /// accumulated through forwarded composition attributes to satisfy
    /// `sink`. The returned mismatch identifies the first failing constraint;
    /// inferred failures also retain the current boundary's declaration for
    /// diagnostics.
    pub fn is_assignable_to_sink<B: BindingAddress>(
        &self,
        sink: crate::schema::AssignmentSink<'_, crate::schema::Compiled>,
        bindings: &BindingIndex<'_, B>,
    ) -> Result<(), RefTypeAssignabilityError> {
        self.check_assignment(*sink, |source| bindings.check_type_assignment(source, sink))
    }

    /// Inspect an incoming boundary without consuming or recording deferrals.
    pub(crate) fn has_proven_mismatch_at(
        &self,
        sink: crate::schema::AssignmentSink<'_, crate::schema::Compiled>,
    ) -> bool {
        std::iter::once(self.authoritative.constraint())
            .chain(&self.evidence)
            .any(|source| {
                matches!(
                    source.type_in_schema().assignment_to(sink),
                    crate::schema::TypeAssignability::Mismatch,
                )
            })
    }

    pub(crate) fn check_assignment(
        &self,
        expected: TypeInSchema<'_, crate::schema::Compiled>,
        mut judge: impl FnMut(
            TypeInSchema<'_, crate::schema::Compiled>,
        ) -> Result<bool, crate::parser::CustomTypeValidationError>,
    ) -> Result<(), RefTypeAssignabilityError> {
        let authoritative = self.authoritative.constraint().type_in_schema();
        if !judge(authoritative)
            .map_err(|reason| RefTypeAssignabilityError::Unchecked(Box::new(reason)))?
        {
            return Err(RefTypeAssignabilityError::Mismatch(RefTypeMismatch {
                types: crate::schema::MismatchTypeNames::for_types(expected, authoritative),
                declared: None,
            }));
        }

        for evidence in &self.evidence {
            let evidence = evidence.type_in_schema();
            if !judge(evidence)
                .map_err(|reason| RefTypeAssignabilityError::Unchecked(Box::new(reason)))?
            {
                return Err(RefTypeAssignabilityError::Mismatch(RefTypeMismatch {
                    types: crate::schema::MismatchTypeNames::for_types(expected, evidence),
                    declared: self
                        .authoritative
                        .is_declared_composition_attribute()
                        .then(|| authoritative.resolved_type_name()),
                }));
            }
        }
        Ok(())
    }
}

/// Failure to resolve a statically known attribute path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RefTypeError {
    UnknownAttribute {
        binding: String,
        attribute: String,
        known_attributes: Vec<String>,
        target: RefTargetKind,
    },
    UnknownStructField {
        path: String,
        field: String,
        struct_name: String,
        known_fields: Vec<String>,
    },
    UnknownUpstreamExport {
        binding: String,
        export: String,
        known_exports: Vec<String>,
    },
    InvalidAccess {
        path: String,
        step: PathSegment,
        actual: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RefTargetKind {
    Schema { resource_type: String },
    LiveComposition,
}

impl std::fmt::Display for RefTypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownAttribute {
                binding,
                attribute,
                known_attributes,
                target: _,
            } => {
                let known: Vec<&str> = known_attributes.iter().map(String::as_str).collect();
                write!(
                    f,
                    "unknown attribute '{}' on '{}' in reference {}.{}{}",
                    attribute,
                    binding,
                    binding,
                    attribute,
                    suggestion_suffix(attribute, &known),
                )
            }
            Self::UnknownStructField {
                path,
                field,
                struct_name,
                known_fields,
            } => {
                let known: Vec<&str> = known_fields.iter().map(String::as_str).collect();
                write!(
                    f,
                    "unknown field '{}' on struct '{}' in reference {}; known fields: {}.{}",
                    field,
                    struct_name,
                    path,
                    known.join(", "),
                    suggestion_suffix(field, &known),
                )
            }
            Self::UnknownUpstreamExport {
                binding,
                export,
                known_exports,
            } => {
                let known: Vec<&str> = known_exports.iter().map(String::as_str).collect();
                let suggestion = suggest_similar_name(export, &known, &[])
                    .map(|suggestion| format!(" Did you mean `{}`?", suggestion))
                    .unwrap_or_default();
                write!(
                    f,
                    "upstream_state `{}` does not export `{}`.{}",
                    binding, export, suggestion
                )
            }
            Self::InvalidAccess { path, step, actual } => {
                write!(
                    f,
                    "cannot apply access {step} to {actual} in reference {path}"
                )
            }
        }
    }
}

/// Static result for one complete resource-reference path.
#[derive(Debug, Clone)]
pub enum RefType {
    Typed(ResolvedRefType),
    /// The authored reference judgement owns this error. It supplies no type
    /// to downstream comparisons or additional sink diagnostics.
    InvalidUpstreamExport(Box<crate::upstream_exports::UntypeableExportUse>),
    /// The binding exists but no sound schema type can be represented. This
    /// includes derived composition values and explicitly unchecked static
    /// types.
    Unchecked,
    UnknownBinding {
        binding: String,
        attribute: String,
    },
    UnknownAttribute(RefTypeError),
}

fn suggestion_suffix(unknown: &str, known: &[&str]) -> String {
    suggest_similar_name(unknown, known, &[])
        .map(|suggestion| format!(" Did you mean '{}'?", suggestion))
        .unwrap_or_default()
}

/// Index of `binding_name → validation target` for every named binding
/// declared in `parsed`. Lifetime `'a` ties the index to its inputs so callers
/// can keep it borrowed without cloning.
///
/// `entries` contains typed arguments, upstream exports, compositions,
/// pre-expansion module calls with loaded signatures, and managed/data
/// bindings whose schemas resolved successfully. `known_names` records every
/// named addressable binding even when its type surface is unavailable, so
/// callers can distinguish "unknown binding" from "known but unchecked".
#[derive(Debug)]
pub struct BindingIndex<'a, B: BindingAddress = RelativeBindingName> {
    schemas: &'a SchemaRegistry,
    provider_context: crate::parser::ProviderContext,
    session: Option<&'a dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    entries: HashMap<String, BindingEntry<'a, B>>,
    module_argument_loops: HashMap<String, BindingEntry<'a, B>>,
    known_names: std::collections::HashSet<String>,
    unavailable_upstreams: std::collections::HashSet<String>,
    resource_handles: HashMap<String, AttributeType>,
    /// Handle outputs are deliberately not inserted into a live composition
    /// until the expanded-graph seam can resolve them to complete resource
    /// IDs. Validation still needs their resource schema before that seam, so
    /// keep this index-only view keyed by the visible composition binding.
    pending_composition_handles: HashMap<B, HashMap<String, crate::parser::ResourceTypePath>>,
    registry: &'a SchemaRegistry,
    user_functions: &'a indexmap::IndexMap<String, crate::parser::UserFunction<B>>,
}

impl<'a, B: BindingAddress> BindingIndex<'a, B> {
    /// Build the index from a parsed file and a [`SchemaRegistry`]. The
    /// registry handles the `(provider, resource_type, kind) -> schema`
    /// lookup, including the kind-aware split between managed resources
    /// and data sources.
    ///
    /// Managed/data bindings whose schema is missing from the registry are
    /// silently skipped — callers (validation / LSP) treat unknown resource
    /// types as a separate diagnostic, so reporting them again here would
    /// double-count. LiveComposition bindings do not need a registry lookup.
    pub fn from_parsed<E, D>(
        parsed: &'a crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
        registry: &'a SchemaRegistry,
        provider_context: &crate::parser::ProviderContext,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        Self::build(parsed, registry, None, None, provider_context)
    }

    /// Build the index with the declared output surfaces of imported modules.
    /// This is the pre-expansion authority for references such as `web.url`:
    /// the module call is not a [`LiveComposition`] yet, but its imported
    /// signature already declares the output type.
    pub fn from_parsed_with_module_signatures<E, D>(
        parsed: &'a crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
        registry: &'a SchemaRegistry,
        module_signatures: &'a crate::module_resolver::ResolvedModuleSignatures,
        provider_context: &crate::parser::ProviderContext,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        Self::build(
            parsed,
            registry,
            None,
            Some(module_signatures),
            provider_context,
        )
    }

    /// Build the index with statically resolved `upstream_state` exports.
    /// Bindings whose source could not be loaded are still recorded as known
    /// and therefore resolve to [`RefType::Unchecked`].
    pub fn from_parsed_with_upstream_exports<E, D>(
        parsed: &'a crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
        registry: &'a SchemaRegistry,
        upstream_exports: &'a crate::upstream_exports::UpstreamExports<B>,
        provider_context: &crate::parser::ProviderContext,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        Self::build(
            parsed,
            registry,
            Some(upstream_exports),
            None,
            provider_context,
        )
    }

    /// Build the complete pre-expansion validation index used by the LSP.
    pub fn from_parsed_with_upstream_exports_and_module_signatures<E, D>(
        parsed: &'a crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
        registry: &'a SchemaRegistry,
        upstream_exports: &'a crate::upstream_exports::UpstreamExports<B>,
        module_signatures: &'a crate::module_resolver::ResolvedModuleSignatures,
        provider_context: &crate::parser::ProviderContext,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        Self::build(
            parsed,
            registry,
            Some(upstream_exports),
            Some(module_signatures),
            provider_context,
        )
    }

    pub fn from_parsed_with_upstream_exports_and_module_signatures_in_session<E, D>(
        parsed: &'a crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
        registry: &'a SchemaRegistry,
        upstream_exports: Option<&'a crate::upstream_exports::UpstreamExports<B>>,
        module_signatures: &'a crate::module_resolver::ResolvedModuleSignatures,
        session: &'a dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        let mut index = Self::build(
            parsed,
            registry,
            upstream_exports,
            Some(module_signatures),
            session.catalog(),
        );
        index.session = Some(session);
        index
    }

    fn build<E, D>(
        parsed: &'a crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
        registry: &'a SchemaRegistry,
        upstream_exports: Option<&'a crate::upstream_exports::UpstreamExports<B>>,
        module_signatures: Option<&'a crate::module_resolver::ResolvedModuleSignatures>,
        provider_context: &crate::parser::ProviderContext,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        let mut entries = HashMap::new();
        let mut known_names = std::collections::HashSet::new();
        let mut unavailable_upstreams = std::collections::HashSet::new();
        let mut resource_handles = HashMap::new();
        let mut pending_composition_handles: HashMap<
            B,
            HashMap<String, crate::parser::ResourceTypePath>,
        > = HashMap::new();
        for attribute in &parsed
            .parser_binding_metadata
            .unexpanded_composition_attributes
        {
            pending_composition_handles
                .entry(attribute.composition_binding.clone())
                .or_default()
                .insert(
                    attribute.name.clone(),
                    attribute.handle.resource_type().clone(),
                );
        }
        // Walk top-level resources only — managed resources, data
        // sources, and compositions (carina#3181: `iter_top_level_resources`
        // chains the typed slices and excludes deferred for-body
        // templates). The parser auto-generates a synthetic `binding` for
        // anonymous for-body templates (used for resource address
        // derivation), but those names are an internal detail — they were
        // never visible to validation's binding map pre-#2231 and
        // surfacing them here would be an unintended behaviour change for
        // ResourceRef lookups. The LSP and validation both still walk
        // `iter_all_resources` *separately* for their own checks; only
        // the binding-name table is scoped to top-level here.
        for rref in parsed.iter_top_level_resources() {
            let Some(binding_name) = rref.binding() else {
                continue;
            };
            known_names.insert(binding_name.to_string());
            if !matches!(rref, TopLevelResourceRef::LiveComposition(_)) {
                let id = rref.id();
                resource_handles.insert(
                    binding_name.to_string(),
                    AttributeType::resource_handle(id.provider.clone(), id.resource_type.clone()),
                );
            }
            // Schema lookup routes by the typestate arm: managed resources
            // via `get_for`, data sources via `get_for_data_source`.
            // Compositions carry their own statically known attribute map.
            let target = match rref {
                TopLevelResourceRef::Resource(m) => registry
                    .get_for(m)
                    .map(|schema| BindingTarget::Schema(schema.schema().as_schema())),
                TopLevelResourceRef::DataSource(d) => registry
                    .get_for_data_source(d)
                    .map(|schema| BindingTarget::Schema(schema.schema().as_schema())),
                TopLevelResourceRef::LiveComposition(c) => Some(BindingTarget::LiveComposition(c)),
            };
            let Some(target) = target else {
                continue;
            };
            entries.insert(binding_name.to_string(), BindingEntry { target });
        }
        // Structural `if` branches are declarations in the reusable module's
        // lexical scope even though a caller argument may later remove one of
        // them. Record every branch binding before validating the template so
        // references are treated as conditionally available, not as unknown.
        // Expansion then rebuilds the index from the selected graph, while the
        // resolver's dropped-binding check owns the false-branch diagnostic.
        for body in parsed
            .deferred_module_ifs
            .iter()
            .flat_map(|deferred| deferred.branches())
        {
            match body {
                DeferredIfBody::Resource(resource) => {
                    let Some(binding_name) = resource.binding.as_ref() else {
                        continue;
                    };
                    known_names.insert(binding_name.to_string());
                    resource_handles.insert(
                        binding_name.to_string(),
                        AttributeType::resource_handle(
                            resource.id.provider.clone(),
                            resource.id.resource_type.clone(),
                        ),
                    );
                    if let Some(schema) = registry.get_for(resource) {
                        entries
                            .entry(binding_name.to_string())
                            .or_insert(BindingEntry {
                                target: BindingTarget::Schema(schema.schema().as_schema()),
                            });
                    }
                }
                DeferredIfBody::DataSource(data_source) => {
                    let Some(binding_name) = data_source.binding.as_ref() else {
                        continue;
                    };
                    known_names.insert(binding_name.to_string());
                    resource_handles.insert(
                        binding_name.to_string(),
                        AttributeType::resource_handle(
                            data_source.id.provider.clone(),
                            data_source.id.resource_type.clone(),
                        ),
                    );
                    if let Some(schema) = registry.get_for_data_source(data_source) {
                        entries
                            .entry(binding_name.to_string())
                            .or_insert(BindingEntry {
                                target: BindingTarget::Schema(schema.schema().as_schema()),
                            });
                    }
                }
                DeferredIfBody::ModuleCall(call) => {
                    let Some(binding_name) = call.binding_name.as_ref() else {
                        continue;
                    };
                    known_names.insert(binding_name.to_string());
                    if let Some(signature) =
                        module_signatures.and_then(|signatures| signatures.get(&call.module_name))
                    {
                        entries
                            .entry(binding_name.to_string())
                            .or_insert(BindingEntry {
                                target: BindingTarget::ModuleCall(signature),
                            });
                    }
                }
            }
        }
        // Module-call bindings expose the imported module's declared output
        // surface before expansion. Record the binding even when its import
        // could not be loaded, preserving the known-but-untyped distinction.
        // Resource/composition entries above retain precedence on malformed
        // duplicate names.
        for call in &parsed.module_calls {
            let Some(binding_name) = call.binding_name.as_ref() else {
                continue;
            };
            known_names.insert(binding_name.to_string());
            if let Some(signature) =
                module_signatures.and_then(|signatures| signatures.get(&call.module_name))
            {
                entries
                    .entry(binding_name.to_string())
                    .or_insert(BindingEntry {
                        target: BindingTarget::ModuleCall(signature),
                    });
            }
        }

        // Wait bindings are addressable aliases for their target
        // resource (`let ready = wait cert { ... }` means
        // `ready.certificate_arn` has the same validation surface as
        // `cert.certificate_arn`). The target binding has already been
        // processed above for managed resources and data sources. If the
        // target lacks an entry (unknown resource type or future parser
        // expansion), keep the wait name in `known_names` so callers preserve
        // the "known binding, validation target absent" diagnostic split.
        for wb in &parsed.wait_bindings {
            let wait_name = wb.binding.as_str();
            known_names.insert(wait_name.to_string());
            if let Some(target) = entries.get(wb.target.as_str()).map(|entry| entry.target) {
                entries.insert(wait_name.to_string(), BindingEntry { target });
            }
            if let Some(handle) = resource_handles.get(wb.target.as_str()).cloned() {
                resource_handles.insert(wait_name.to_string(), handle);
            }
        }

        // Module arguments are typed bindings in their own module scope.
        // Explicit Ref declarations are handles by construction. During the
        // bootstrap pass, dotted declarations have not yet been rewritten to
        // Ref, so classify one as a handle only when the managed-resource
        // registry proves that interpretation. They come after addressable
        // resource bindings so malformed duplicate-name input preserves
        // BindingNameSet's resource-first precedence.
        for argument in &parsed.arguments {
            known_names.insert(argument.name.clone());
            let resource_type = match &argument.static_type {
                crate::parser::TypeExpr::Ref(resource_type) => Some(resource_type),
                crate::parser::TypeExpr::DottedUnresolved(resource_type) => registry
                    .get(
                        &resource_type.provider,
                        &resource_type.resource_type,
                        SchemaKind::Resource,
                    )
                    .map(|_| resource_type),
                crate::parser::TypeExpr::String
                | crate::parser::TypeExpr::Bool
                | crate::parser::TypeExpr::Int
                | crate::parser::TypeExpr::Float
                | crate::parser::TypeExpr::Duration
                | crate::parser::TypeExpr::Simple(_)
                | crate::parser::TypeExpr::UnloadedSchemaType(_)
                | crate::parser::TypeExpr::List(_)
                | crate::parser::TypeExpr::Map(_)
                | crate::parser::TypeExpr::SchemaType { .. }
                | crate::parser::TypeExpr::Struct { .. }
                | crate::parser::TypeExpr::StringLiteral(_)
                | crate::parser::TypeExpr::Union(_) => None,
            };
            if let Some(resource_type) = resource_type {
                resource_handles
                    .entry(argument.name.clone())
                    .or_insert_with(|| {
                        AttributeType::resource_handle(
                            resource_type.provider.clone(),
                            resource_type.resource_type.clone(),
                        )
                    });
            }
            entries
                .entry(argument.name.clone())
                .or_insert(BindingEntry {
                    target: BindingTarget::Argument(&argument.static_type),
                });
        }

        // An upstream binding is addressable only when its source directory
        // resolved. Missing/unloadable sources remain known-but-untyped, while
        // a successfully loaded empty export map is a typed surface on which
        // every field access produces the canonical "does not export" error.
        for upstream in &parsed.upstream_states {
            known_names.insert(upstream.binding.to_string());
            if let Some(exports) =
                upstream_exports.and_then(|all_exports| all_exports.get(&upstream.binding))
            {
                entries
                    .entry(upstream.binding.to_string())
                    .or_insert(BindingEntry {
                        target: BindingTarget::UpstreamState(
                            crate::upstream_exports::UpstreamReferenceExports::new(
                                exports,
                                parsed.parser_binding_metadata.syntax().provider_kinds(),
                            ),
                        ),
                    });
            } else {
                unavailable_upstreams.insert(upstream.binding.to_string());
            }
        }
        let mut module_argument_loops = HashMap::new();
        for site in parsed.deferred_for_sites() {
            if !matches!(site.binding, crate::parser::ForBinding::Simple(_)) {
                continue;
            }
            let Some(bound) = site.target.bound_binding_address() else {
                continue;
            };
            let crate::parser::DeferredForTarget::Bound(target) = site.target else {
                continue;
            };
            if let Some(resource) =
                parsed
                    .iter_all_resources()
                    .find_map(|resource| match resource {
                        crate::parser::ResourceRef::Deferred { resource, .. }
                            if resource.id().identity_str()
                                == Some(target.template_address().resource_identity().as_str()) =>
                        {
                            Some(resource)
                        }
                        _ => None,
                    })
                && let Some(schema) = registry.get_for(resource.as_resource())
            {
                module_argument_loops.insert(
                    bound.to_string(),
                    BindingEntry {
                        target: BindingTarget::Schema(schema.schema().as_schema()),
                    },
                );
            }
        }
        Self {
            schemas: registry,
            provider_context: provider_context.clone(),
            session: None,
            entries,
            module_argument_loops,
            known_names,
            unavailable_upstreams,
            resource_handles,
            pending_composition_handles,
            registry,
            user_functions: &parsed.user_functions,
        }
    }

    pub fn get(&self, name: &str) -> Option<&BindingEntry<'a, B>> {
        self.entries.get(name).or_else(|| {
            let address = crate::resource::decompose_binding_address(name)?;
            address.candidate_ancestors().find_map(|parent| {
                address
                    .is_direct_child_of(parent)
                    .then(|| self.module_argument_loops.get(parent))
                    .flatten()
            })
        })
    }

    pub(crate) fn provider_context(&self) -> &crate::parser::ProviderContext {
        &self.provider_context
    }

    pub(crate) fn upstream_is_unavailable(&self, name: &str) -> bool {
        self.unavailable_upstreams.contains(name)
    }

    /// Consume assignment with this index's provider authority. Loaded paths
    /// propagate missing evidence; bootstrap paths explicitly allow it.
    pub fn check_type_assignment(
        &self,
        source: TypeInSchema<'_, crate::schema::Compiled>,
        sink: crate::schema::AssignmentSink<'_, crate::schema::Compiled>,
    ) -> Result<bool, crate::parser::CustomTypeValidationError> {
        self.consume_type_assignment(source.assignment_to(sink))
    }

    pub(crate) fn consume_type_assignment(
        &self,
        assignment: crate::schema::TypeAssignability<'_>,
    ) -> Result<bool, crate::parser::CustomTypeValidationError> {
        if self.provider_context.custom_types_loaded() {
            assignment.require_loaded()
        } else {
            match self.session {
                Some(session) => Ok(assignment.record_unchecked(session)),
                None => assignment.require_loaded(),
            }
        }
    }

    fn lift_declared_type(&self, ty: &crate::parser::TypeExpr) -> Option<AttributeType> {
        match self.resolve_declared_type(ty) {
            Ok(resolved) => crate::validation::lift_type_expr(&resolved)
                .map(crate::validation::LiftedType::into_attribute_type),
            // Conflicting declarations cannot supply a sound constraint;
            // authoritative declaration resolution owns their diagnostic.
            Err(
                crate::static_type::StaticTypeResolutionError::ConflictingScalarKinds { .. }
                | crate::static_type::StaticTypeResolutionError::MissingDeclaration { .. }
                | crate::static_type::StaticTypeResolutionError::UnknownCustomType { .. }
                | crate::static_type::StaticTypeResolutionError::UnknownCustomTypeWithSuggestion {
                    ..
                },
            ) => None,
        }
    }

    pub(crate) fn resolve_declared_type(
        &self,
        ty: &crate::parser::TypeExpr,
    ) -> Result<crate::parser::TypeExpr, crate::static_type::StaticTypeResolutionError> {
        crate::parser::resolve_type_expr_from_schemas(ty, self.schemas, &self.provider_context)
    }

    pub(crate) fn user_function(&self, name: &str) -> Option<&'a crate::parser::UserFunction<B>> {
        self.user_functions.get(name)
    }

    /// Resolve the static type of one complete reference path.
    ///
    /// Schema bindings are narrowed through the path directly. LiveComposition
    /// bindings preserve a liftable declared boundary type together with all
    /// inferable forwarded-source constraints; otherwise a forwarded output
    /// recursively inherits the target path's type. Derived values and
    /// typed unchecked reasons remain unchecked. The active path set bounds
    /// malformed/cyclic forwarded chains.
    pub fn ref_type<'p>(&self, path: impl Into<ReferencePathRef<'p, B>>) -> RefType {
        self.ref_type_inner(
            path.into(),
            &mut HashSet::new(),
            ReferenceTypeCheck::Compatibility,
        )
    }

    /// Attribute access through a managed/data/wait binding is always a value,
    /// even when no provider schema is loaded. It cannot transport a handle.
    pub(crate) fn references_resource_attribute(&self, reference: ReferencePathRef<'_, B>) -> bool {
        !matches!(reference, ReferencePathRef::Binding(_))
            && self.resource_handles.contains_key(reference.binding())
    }

    /// Resolve a reference for postfix type checking. Schema-backed bindings
    /// (including wait aliases) report wrong-shape suffixes, while upstream
    /// bindings retain their dedicated shape-diagnostic authority.
    pub(crate) fn postfix_ref_type<'p>(&self, path: impl Into<ReferencePathRef<'p, B>>) -> RefType {
        self.ref_type_inner(
            path.into(),
            &mut HashSet::new(),
            ReferenceTypeCheck::PostfixAccess,
        )
    }

    /// Schema-backed attribute authority for a restored source reference.
    /// Resource-handle recognition alone does not prove a schema.
    pub(crate) fn is_schema_attribute_source(&self, binding: &str) -> bool {
        matches!(
            self.entries.get(binding).map(|entry| entry.target),
            Some(BindingTarget::Schema(_))
        )
    }

    fn ref_type_inner(
        &self,
        reference: ReferencePathRef<'_, B>,
        visiting: &mut HashSet<String>,
        check: ReferenceTypeCheck,
    ) -> RefType {
        let key = reference.to_plaintext_dot_string();
        if !visiting.insert(key.clone()) {
            return RefType::Unchecked;
        }

        if let ReferencePathRef::Binding(binding) = reference
            && let Some(handle) = self.resource_handles.get(binding.as_str())
        {
            visiting.remove(&key);
            return RefType::Typed(ResolvedRefType::new(
                handle.clone(),
                crate::schema::empty_defs_for_schema_walks().clone(),
            ));
        }

        if let ReferencePathRef::Access(path) = reference
            && let Some(resource_type) = self
                .pending_composition_handles
                .get(path.binding_address())
                .and_then(|attributes| attributes.get(path.attribute()))
        {
            let result = self.resource_handle_output_ref_type(path, resource_type, check);
            visiting.remove(&key);
            return result;
        }

        let result = match self.get(reference.binding()) {
            None if self.known_names.contains(reference.binding()) => RefType::Unchecked,
            None => RefType::UnknownBinding {
                binding: reference.binding().to_string(),
                attribute: match reference {
                    ReferencePathRef::Access(path) => path.attribute().to_string(),
                    ReferencePathRef::Binding(_) | ReferencePathRef::BindingAccess { .. } => {
                        String::new()
                    }
                },
            },
            Some(entry) => match entry.target {
                BindingTarget::Schema(schema) => {
                    let invalid_access = check.invalid_access_policy(entry.target);
                    let ReferencePathRef::Access(path) = reference else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let Some(attribute) = schema.attributes.get(path.attribute()) else {
                        visiting.remove(&key);
                        return RefType::UnknownAttribute(unknown_attribute(
                            path,
                            schema.attributes.keys(),
                            RefTargetKind::Schema {
                                resource_type: schema.resource_type.clone(),
                            },
                        ));
                    };
                    let rendered_path = path.to_dot_string();
                    match narrow_type(
                        &attribute.attr_type,
                        path.segments(),
                        &schema.defs,
                        &rendered_path,
                        invalid_access,
                    ) {
                        Ok(Some(attr_type)) => RefType::Typed(ResolvedRefType::new(
                            attr_type.clone(),
                            schema.defs.clone(),
                        )),
                        Ok(None) => RefType::Unchecked,
                        Err(error) => RefType::UnknownAttribute(error),
                    }
                }
                BindingTarget::LiveComposition(composition) => {
                    let invalid_access = check.invalid_access_policy(entry.target);
                    let ReferencePathRef::Access(path) = reference else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let Some(attribute) = composition.signature.attributes.get(path.attribute())
                    else {
                        visiting.remove(&key);
                        return RefType::UnknownAttribute(unknown_attribute(
                            path,
                            composition.signature.attributes.keys(),
                            RefTargetKind::LiveComposition,
                        ));
                    };

                    if let Some(handle) = attribute.handle() {
                        let resource_type = crate::parser::ResourceTypePath::new(
                            handle.provider(),
                            handle.resource_type(),
                        );
                        self.resource_handle_output_ref_type(path, &resource_type, check)
                    } else {
                        match attribute.declared_type() {
                            Some(crate::static_type::StaticType::Known(resolved)) => {
                                let Some(declared) = self.lift_declared_type(resolved.type_expr())
                                else {
                                    visiting.remove(&key);
                                    return RefType::Unchecked;
                                };
                                let defs = crate::schema::empty_defs_for_schema_walks();
                                let rendered_path = path.to_dot_string();
                                match narrow_type(
                                    &declared,
                                    path.segments(),
                                    defs,
                                    &rendered_path,
                                    invalid_access,
                                ) {
                                    Ok(Some(attr_type)) => {
                                        let inferred =
                                            attribute.forwarded_path().and_then(|forwarded| {
                                                match self.ref_type_inner(
                                                    ReferencePathRef::Access(forwarded),
                                                    visiting,
                                                    check,
                                                ) {
                                                    RefType::Typed(resolved) => resolved
                                                        .narrow(
                                                            path.segments(),
                                                            path,
                                                            invalid_access,
                                                        )
                                                        .ok()
                                                        .flatten(),
                                                    RefType::InvalidUpstreamExport(_)
                                                    | RefType::Unchecked
                                                    | RefType::UnknownBinding { .. }
                                                    | RefType::UnknownAttribute(_) => None,
                                                }
                                            });
                                        RefType::Typed(ResolvedRefType::with_declared_type(
                                            ResolvedTypeConstraint::new(
                                                attr_type.clone(),
                                                defs.clone(),
                                            ),
                                            inferred,
                                        ))
                                    }
                                    Ok(None) => RefType::Unchecked,
                                    Err(error) => RefType::UnknownAttribute(error),
                                }
                            }
                            Some(crate::static_type::StaticType::Unchecked(_reason))
                                if attribute.source_argument().is_some() =>
                            {
                                RefType::Unchecked
                            }
                            Some(crate::static_type::StaticType::Unchecked(_)) | None => {
                                if let Some(forwarded) = attribute.forwarded_path() {
                                    match self.ref_type_inner(
                                        ReferencePathRef::Access(forwarded),
                                        visiting,
                                        check,
                                    ) {
                                        RefType::Typed(resolved) => {
                                            match resolved.narrow(
                                                path.segments(),
                                                path,
                                                invalid_access,
                                            ) {
                                                Ok(Some(resolved)) => RefType::Typed(resolved),
                                                Ok(None) => RefType::Unchecked,
                                                Err(error) => RefType::UnknownAttribute(error),
                                            }
                                        }
                                        other => other,
                                    }
                                } else {
                                    RefType::Unchecked
                                }
                            }
                        }
                    }
                }
                BindingTarget::ModuleCall(signature) => {
                    let invalid_access = check.invalid_access_policy(entry.target);
                    let ReferencePathRef::Access(path) = reference else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let Some(declared) = signature.attributes.get(path.attribute()) else {
                        visiting.remove(&key);
                        return RefType::UnknownAttribute(unknown_attribute(
                            path,
                            signature.attributes.keys(),
                            RefTargetKind::LiveComposition,
                        ));
                    };
                    let Some(static_type) = declared.as_ref() else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let Some(type_expr) = static_type.known() else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    if let crate::parser::TypeExpr::Ref(resource_type) = type_expr {
                        return self.resource_handle_output_ref_type(path, resource_type, check);
                    }
                    let Some(declared) = self.lift_declared_type(type_expr) else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let defs = crate::schema::empty_defs_for_schema_walks();
                    let rendered_path = path.to_dot_string();
                    match narrow_type(
                        &declared,
                        path.segments(),
                        defs,
                        &rendered_path,
                        invalid_access,
                    ) {
                        Ok(Some(attr_type)) => {
                            RefType::Typed(ResolvedRefType::new(attr_type.clone(), defs.clone()))
                        }
                        Ok(None) => RefType::Unchecked,
                        Err(error) => RefType::UnknownAttribute(error),
                    }
                }
                BindingTarget::Argument(type_expr) => {
                    let invalid_access = check.invalid_access_policy(entry.target);
                    // A resource-handle argument is substituted with the
                    // caller's concrete resource binding during module
                    // expansion. Its `.attribute` suffix therefore belongs
                    // to that resource schema, not to the string-backed
                    // transport type used for the module boundary. Keep the
                    // pre-expansion source-local check neutral; the expanded
                    // ResourceRef is checked against the caller schema.
                    if matches!(
                        type_expr,
                        crate::parser::TypeExpr::Ref(_)
                            | crate::parser::TypeExpr::DottedUnresolved(_)
                    ) && !matches!(reference, ReferencePathRef::Binding(_))
                    {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    }
                    let Some(declared) = self.lift_declared_type(type_expr) else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let defs = crate::schema::empty_defs_for_schema_walks();
                    match reference {
                        ReferencePathRef::Binding(_) => {
                            RefType::Typed(ResolvedRefType::new(declared, defs.clone()))
                        }
                        ReferencePathRef::Access(path) => {
                            let mut segments = Vec::with_capacity(path.segments().len() + 1);
                            segments.push(PathSegment::Field {
                                name: path.attribute().to_string(),
                            });
                            segments.extend_from_slice(path.segments());
                            let rendered_path = path.to_dot_string();
                            match narrow_type(
                                &declared,
                                &segments,
                                defs,
                                &rendered_path,
                                invalid_access,
                            ) {
                                Ok(Some(attr_type)) => RefType::Typed(ResolvedRefType::new(
                                    attr_type.clone(),
                                    defs.clone(),
                                )),
                                Ok(None) => RefType::Unchecked,
                                Err(error) => RefType::UnknownAttribute(error),
                            }
                        }
                        ReferencePathRef::BindingAccess { segments, .. } => {
                            let rendered_path = reference.to_dot_string();
                            match narrow_type(
                                &declared,
                                segments,
                                defs,
                                &rendered_path,
                                invalid_access,
                            ) {
                                Ok(Some(attr_type)) => RefType::Typed(ResolvedRefType::new(
                                    attr_type.clone(),
                                    defs.clone(),
                                )),
                                Ok(None) => RefType::Unchecked,
                                Err(error) => RefType::UnknownAttribute(error),
                            }
                        }
                    }
                }
                BindingTarget::UpstreamState(exports) => {
                    let invalid_access = check.invalid_access_policy(entry.target);
                    let ReferencePathRef::Access(path) = reference else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let export = match exports.resolve(path.binding(), path.attribute()) {
                        Ok(export) => export,
                        Err(error) => {
                            visiting.remove(&key);
                            return RefType::InvalidUpstreamExport(error);
                        }
                    };
                    let Some(export) = export else {
                        let mut known_exports: Vec<String> = exports.keys().cloned().collect();
                        known_exports.sort();
                        visiting.remove(&key);
                        return RefType::UnknownAttribute(RefTypeError::UnknownUpstreamExport {
                            binding: path.binding().to_string(),
                            export: path.attribute().to_string(),
                            known_exports,
                        });
                    };
                    let Some(type_expr) = export.declared_known() else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let Some(declared) = self.lift_declared_type(type_expr) else {
                        visiting.remove(&key);
                        return RefType::Unchecked;
                    };
                    let defs = crate::schema::empty_defs_for_schema_walks();
                    let rendered_path = path.to_dot_string();
                    match narrow_type(
                        &declared,
                        path.segments(),
                        defs,
                        &rendered_path,
                        invalid_access,
                    ) {
                        Ok(Some(attr_type)) => {
                            RefType::Typed(ResolvedRefType::new(attr_type.clone(), defs.clone()))
                        }
                        Ok(None) => RefType::Unchecked,
                        Err(error) => RefType::UnknownAttribute(error),
                    }
                }
            },
        };

        visiting.remove(&key);
        result
    }

    /// Resolve a module output whose boundary type is a resource handle.
    /// The output name consumes the `binding.attribute` head; any remaining
    /// path starts at the managed resource's schema. A bare output remains a
    /// handle so ordinary value sinks reject it through normal type checking.
    /// Resolve a module output whose boundary type is a resource handle.
    /// The output name consumes the `binding.attribute` head; any remaining
    /// path starts at the managed resource's schema. A bare output remains a
    /// handle so ordinary value sinks reject it through normal type checking.
    fn resource_handle_output_ref_type(
        &self,
        path: &AccessPath<B>,
        resource_type: &crate::parser::ResourceTypePath,
        check: ReferenceTypeCheck,
    ) -> RefType {
        let Some((first, rest)) = path.segments().split_first() else {
            return RefType::Typed(ResolvedRefType::new(
                AttributeType::resource_handle(
                    resource_type.provider.clone(),
                    resource_type.resource_type.clone(),
                ),
                crate::schema::empty_defs_for_schema_walks().clone(),
            ));
        };
        let PathSegment::Field { name } = first else {
            return RefType::UnknownAttribute(RefTypeError::InvalidAccess {
                path: path.to_dot_string(),
                step: first.clone(),
                actual: format!("resource handle {resource_type}"),
            });
        };
        let Some(schema) = self.registry.get(
            &resource_type.provider,
            &resource_type.resource_type,
            SchemaKind::Resource,
        ) else {
            return RefType::Unchecked;
        };
        let schema = schema.schema().as_schema();
        let Some(attribute) = schema.attributes.get(name) else {
            return RefType::UnknownAttribute(RefTypeError::UnknownAttribute {
                binding: format!("{}.{}", path.binding(), path.attribute()),
                attribute: name.clone(),
                known_attributes: schema.attributes.keys().cloned().collect(),
                target: RefTargetKind::Schema {
                    resource_type: resource_type.to_string(),
                },
            });
        };
        let rendered_path = path.to_dot_string();
        match narrow_type(
            &attribute.attr_type,
            rest,
            &schema.defs,
            &rendered_path,
            check.invalid_access_policy(BindingTarget::<B>::Schema(schema)),
        ) {
            Ok(Some(attr_type)) => {
                RefType::Typed(ResolvedRefType::new(attr_type.clone(), schema.defs.clone()))
            }
            Ok(None) => RefType::Unchecked,
            Err(error) => RefType::UnknownAttribute(error),
        }
    }

    /// True iff a binding by this name was declared anywhere in the parsed
    /// file, *even if its schema could not be resolved*. Used to
    /// distinguish "unknown binding" diagnostics from "known binding but
    /// schema missing" (which is a different diagnostic surface).
    pub fn is_declared(&self, name: &str) -> bool {
        self.known_names.contains(name)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Borrow-valued projection — `binding_name → &ResourceSchema`. Lets
    /// callers that previously took a `HashMap<String, ResourceSchema>` of
    /// schema clones switch to a borrow-only map without changing their
    /// signatures' shape (just the value type). Saves a per-binding,
    /// per-keystroke `ResourceSchema::clone()` on the LSP path.
    pub fn schemas_by_name(&self) -> HashMap<&str, &'a ResourceSchema> {
        self.entries
            .iter()
            .filter_map(|(name, entry)| match entry.target {
                BindingTarget::Schema(schema) => Some((name.as_str(), schema)),
                BindingTarget::LiveComposition(_)
                | BindingTarget::ModuleCall(_)
                | BindingTarget::Argument(_)
                | BindingTarget::UpstreamState(_) => None,
            })
            .collect()
    }
}

fn unknown_attribute<'a, B: BindingAddress>(
    path: &AccessPath<B>,
    known: impl IntoIterator<Item = &'a String>,
    target: RefTargetKind,
) -> RefTypeError {
    RefTypeError::UnknownAttribute {
        binding: path.binding().to_string(),
        attribute: path.attribute().to_string(),
        known_attributes: known.into_iter().cloned().collect(),
        target,
    }
}

pub(crate) fn narrow_type<'a, R: crate::schema::PatternForm>(
    start: &'a crate::schema::PatternAttributeType<R>,
    segments: &[PathSegment],
    defs: &'a BTreeMap<String, crate::schema::PatternAttributeType<R>>,
    full_path: &str,
    invalid_access: InvalidAccessPolicy,
) -> Result<Option<&'a crate::schema::PatternAttributeType<R>>, RefTypeError> {
    let mut current = start;
    for segment in segments {
        current = match (segment, current.shape_with_defs(defs)) {
            (PathSegment::Field { name }, Shape::Struct { name: struct_name }) => {
                let fields = crate::schema::struct_fields_with_defs(current, defs)
                    .expect("Shape::Struct must expose struct fields internally");
                let Some(field) = fields.field(name) else {
                    return Err(RefTypeError::UnknownStructField {
                        path: full_path.to_string(),
                        field: name.clone(),
                        struct_name: struct_name.to_string(),
                        known_fields: fields.iter().map(|field| field.name.clone()).collect(),
                    });
                };
                &field.field_type
            }
            (PathSegment::Field { .. }, Shape::Map { value, .. }) => value,
            (
                PathSegment::Subscript {
                    index: Subscript::Int { .. },
                },
                Shape::List { element_type, .. },
            ) => element_type,
            (
                PathSegment::Subscript {
                    index: Subscript::Str { .. },
                },
                Shape::Map { value, .. },
            ) => value,
            (_, Shape::Union) => return Ok(None),
            _ => match invalid_access {
                // Existing upstream reference paths have dedicated shape
                // diagnostics. Preserve that richer message by leaving the
                // compatibility lookup unchecked.
                InvalidAccessPolicy::Unchecked => return Ok(None),
                InvalidAccessPolicy::Error => {
                    return Err(RefTypeError::InvalidAccess {
                        path: full_path.to_string(),
                        step: segment.clone(),
                        actual: current.in_schema(defs).resolved_type_name(),
                    });
                }
            },
        };
    }
    Ok(Some(current))
}

/// Origin of a binding name in [`BindingNameSet`]. Eight kinds, one per
/// declaration form a parsed Carina configuration can introduce.
///
/// Lives on `BindingNameSet` (the scope-only view) rather than on
/// [`BindingValueSource`] (the value-aware view) because not every kind
/// has a value: `Use` (import alias) and `UserFunction` are pure
/// identifiers that the resolver/executor never need to look up
/// attributes on.
///
/// Not `Copy`: `Wait` carries an owned `RelativeBindingName` (the wait→target
/// edge is a typed value, carina#3085 — not a string convention). The
/// enum is read out by reference (`kind()` / `iter()`); the only
/// in-crate consumers are within this module, so dropping `Copy` is
/// contained.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BindingNameKind {
    /// `let <name> = ...` resource binding.
    Resource,
    /// `argument <name> { ... }` module argument.
    Argument,
    /// `module <name> "..." { ... }` call site.
    ModuleCall,
    /// `upstream_state <name> "..." { ... }` data source.
    UpstreamState,
    /// `use <alias> from "..."` import.
    Use,
    /// `function <name>(...) { ... }` user-defined function.
    UserFunction,
    /// `variable <name> { ... }` config variable.
    Variable,
    /// Iteration / condition binding from `for <name> in ...` or
    /// equivalent structural form. Recorded for scope checks but not
    /// addressable by `ResourceRef` (see the module doc for the
    /// pre-existing invariant).
    Structural,
    /// `let <name> = wait <target> { ... }` wait binding (carina#3085).
    /// Unlike `Structural`, a wait binding **is** addressable by
    /// `ResourceRef`: `<name>.<attr>` is a passthrough to
    /// `<target>.<attr>` (see `notes/specs/2026-05-09-wait-construct-design.md`
    /// value semantics). The `target` is the binding name of the
    /// resource the wait observes; carried here as a typed
    /// [`RelativeBindingName`] so the wait→target edge cannot be confused with
    /// an arbitrary string or point at a non-existent name undetected.
    Wait { target: RelativeBindingName },
}

/// Name-only scope view: every identifier a parsed Carina configuration
/// has brought into scope, tagged with its declaration kind.
///
/// This is the canonical replacement for the parser's
/// `collect_known_bindings_merged` helper (#2104 / #2301). The two
/// views ([`BindingIndex`] and [`ResolvedBindings`]) carry richer data
/// (schema; resolved values) but are restricted to bindings that
/// actually carry such data. `BindingNameSet` is the broadest of the
/// three — it answers "is this identifier in scope at all?" for
/// parser- and LSP-side identifier-scope diagnostics.
///
/// The set is built once from a [`ParsedFile`] (the merged
/// directory-level view) and borrowed thereafter; names are owned
/// `String`s so the set survives independent of the source.
#[derive(Debug, Default, Clone)]
pub struct BindingNameSet {
    by_name: HashMap<String, BindingNameKind>,
}

impl BindingNameSet {
    /// Build the set from a merged [`ParsedFile`], populating every
    /// declaration form the parser tracks.
    ///
    /// **Kind precedence on collisions**: a single name can appear in
    /// more than one parser-side map by design — for example, a `let
    /// vpc = aws.ec2.Vpc { ... }` registers `vpc` in both
    /// `parsed.resources` (as a resource binding) *and*
    /// `parsed.variables` (as a let-value binding, holding a
    /// placeholder ref). To keep the kind label meaningful, sources are
    /// inserted in **most-specific-first** order and the first
    /// `insert` wins (later sources call `entry().or_insert`).
    ///
    /// The order — `Resource` → `ModuleCall` → `UpstreamState` →
    /// `Argument` → `Use` → `UserFunction` → `Structural` → `Variable`
    /// — keeps `Variable` last because `parsed.variables` is the
    /// catch-all "any `let`-RHS placeholder lives here" map, while the
    /// preceding sources are narrower declaration forms.
    pub fn from_parsed<E, D>(
        parsed: &crate::parser::File<
            E,
            crate::resource::ParserPlaceholder,
            crate::resource::ParserPlaceholder,
            D,
            RelativeBindingName,
        >,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<
                crate::resource::ParserPlaceholder,
                crate::resource::ParserPlaceholder,
                RelativeBindingName,
            >,
    {
        let mut by_name: HashMap<String, BindingNameKind> = HashMap::new();

        // carina#3181: walk the typed top-level slices — managed
        // resources, data sources, and compositions all register a
        // `Resource`-kind binding name (a data source declared as
        // `let x = read ...` is addressable by `ResourceRef`, and a
        // composition binding was a `Resource`-kind name before the
        // typestate split too).
        for rref in parsed.iter_top_level_resources() {
            if let Some(name) = rref.binding() {
                by_name
                    .entry(name.to_string())
                    .or_insert(BindingNameKind::Resource);
            }
        }
        // Wait bindings register right after resources: a wait binding
        // is addressable by `ResourceRef` (passthrough to its target),
        // so it belongs with the addressable forms, not with
        // `Structural`. The parser enforces distinct binding names, so
        // a name is a wait binding xor a resource binding — ordering
        // here is documentation, not correctness-critical (carina#3085).
        for wb in &parsed.wait_bindings {
            by_name
                .entry(wb.binding.as_str().to_string())
                .or_insert(BindingNameKind::Wait {
                    target: wb.target.clone(),
                });
        }
        for call in &parsed.module_calls {
            if let Some(name) = call.binding_name.as_ref() {
                by_name
                    .entry(name.to_string())
                    .or_insert(BindingNameKind::ModuleCall);
            }
        }
        for upstream in &parsed.upstream_states {
            by_name
                .entry(upstream.binding.to_string())
                .or_insert(BindingNameKind::UpstreamState);
        }
        for arg in &parsed.arguments {
            by_name
                .entry(arg.name.clone())
                .or_insert(BindingNameKind::Argument);
        }
        for use_decl in &parsed.uses {
            by_name
                .entry(use_decl.alias.clone())
                .or_insert(BindingNameKind::Use);
        }
        for fn_name in parsed.user_functions.keys() {
            by_name
                .entry(fn_name.clone())
                .or_insert(BindingNameKind::UserFunction);
        }
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: structural names have fixed declaration-kind precedence
        for structural in &parsed.structural_bindings {
            by_name
                .entry(structural.to_string())
                .or_insert(BindingNameKind::Structural);
        }
        // Parser-classified structural handles include aliases such as
        // `let network = vpc`. Aliases do not have their own resource row and
        // deliberately stay out of `parsed.variables`, so the parser metadata
        // is their declaration authority. This metadata is merged across all
        // sibling files by the directory loader.
        for structural in parsed.parser_binding_metadata.structural_handles().keys() {
            by_name
                .entry(structural.as_str().to_owned())
                .or_insert(BindingNameKind::Structural);
        }
        for var_name in parsed.variables.keys() {
            by_name
                .entry(var_name.clone())
                .or_insert(BindingNameKind::Variable);
        }

        Self { by_name }
    }

    /// `true` iff `name` is declared somewhere in the parsed file.
    pub fn contains(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// Declaration kind for `name`, or `None` if the name is not
    /// in scope.
    pub fn kind(&self, name: &str) -> Option<&BindingNameKind> {
        self.by_name.get(name)
    }

    /// Iterate every in-scope name. Order is unspecified.
    pub fn iter_names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }

    /// Iterate every (name, kind) pair. Order is unspecified.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &BindingNameKind)> {
        self.by_name.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}

/// A `wait` binding's value-layer contract: `binding`'s
/// `<binding>.<attr>` is a passthrough to `<target>.<attr>`
/// (carina#3085). Both sides of [`WaitAliasSpec<B>`] retain the binding
/// phase `B`; expanded aliases use [`AbsoluteBindingAddress`], so the
/// wait→target edge cannot be confused with an arbitrary string.
///
/// This is the *only* thing `ResolvedBindings` needs from a wait
/// declaration — deliberately **not** the full parser
/// [`crate::parser::WaitBinding`] (which also carries the `until`
/// predicate, timeout, `depends_on`, source line — all effect-layer /
/// diagnostics concerns irrelevant to value resolution). Decoupling
/// here means: (a) carina-core resolution does not depend on the
/// parser AST shape, and (b) the apply-from-plan-file path — which
/// reconstructs from a serialized `PlanFile` and has no `WaitBinding`
/// — can supply the same typed spec without resurrecting the AST.
/// `WaitBinding` provides a `From` conversion (the plan path); the
/// plan-file path builds it from its serialized `(binding, target)`
/// pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitAliasSpec<B: BindingAddress = AbsoluteBindingAddress> {
    pub binding: B,
    pub target: B,
}

impl<B: BindingAddress> From<&crate::parser::WaitBinding<B>> for WaitAliasSpec<B> {
    fn from(wb: &crate::parser::WaitBinding<B>) -> Self {
        Self {
            binding: wb.binding.clone(),
            target: wb.target.clone(),
        }
    }
}

/// Where the values for a binding came from. `Managed` is a managed resource;
/// data sources and compositions retain their distinct reference semantics.
/// `Upstream` brings values in from another state file.
///
/// Not `Copy`: `WaitAlias` carries an owned absolute binding address (the
/// wait→target edge is a typed value, carina#3085). `source()` returns
/// a borrow; the only in-crate value-position use is a `matches!`
/// (`Copy`-independent), so dropping `Copy` is contained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingValueSource<B: BindingAddress = AbsoluteBindingAddress> {
    Managed,
    DataSource,
    Composition,
    Upstream,
    /// The binding is a `wait` binding whose `<name>.<attr>` is a
    /// passthrough to `target`'s attributes (carina#3085). The
    /// attributes stored alongside this source are a snapshot of the
    /// target's resolved attributes at construction time (see
    /// `notes/specs/2026-05-09-wait-construct-design.md` value
    /// semantics — "snapshot of the target captured by the read() that
    /// satisfied until"). Retained as a distinct source (not flattened
    /// to `Managed`) so "did this value come *through* a wait?" stays
    /// observable — the dependency edge is handled separately by
    /// `Effect::Wait` lowering and is not affected by this value-layer
    /// alias.
    WaitAlias {
        target: B,
        source: Box<BindingValueSource<B>>,
    },
}

/// Why a managed resource cannot supply a missing attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedAttributeAbsenceReason {
    RemovedByPlan,
    NotReturned,
}

/// Effective producer-schema permission retained for a missing managed read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedAttributeInputMode {
    UserSettable,
    ProviderPopulated,
    Unknown,
}

/// Schema-derived modes travel with observations, including attributes absent
/// from the returned snapshot. Unknown schemas never prove a field settable.
#[derive(Debug, Clone, Default)]
pub(crate) struct ManagedAttributeModes(
    std::sync::Arc<BTreeMap<String, ManagedAttributeInputMode>>,
);

impl ManagedAttributeModes {
    pub(crate) fn from_schema(schema: Option<&crate::schema::ValidatedResourceSchema>) -> Self {
        Self(std::sync::Arc::new(
            schema
                .into_iter()
                .flat_map(|schema| schema.effective_attributes())
                .map(|attribute| {
                    let mode = match attribute.effective_input_mode() {
                        crate::schema::InputMode::Optional | crate::schema::InputMode::Required => {
                            ManagedAttributeInputMode::UserSettable
                        }
                        crate::schema::InputMode::ProviderPopulated => {
                            ManagedAttributeInputMode::ProviderPopulated
                        }
                    };
                    (attribute.name().to_owned(), mode)
                })
                .collect(),
        ))
    }

    fn get(&self, attribute: &str) -> ManagedAttributeInputMode {
        self.0
            .get(attribute)
            .copied()
            .unwrap_or(ManagedAttributeInputMode::Unknown)
    }
}

/// A binding miss retains both its proof and its required-read semantics.
/// Only managed resources (including their wait aliases) mint `Managed`.
#[derive(Debug)]
pub(crate) enum BindingAttributeAbsence<B: BindingAddress> {
    Managed {
        witness: crate::resource::knowledge::RequiredAbsenceWitness<B>,
        producer: String,
        reason: ManagedAttributeAbsenceReason,
        mode: ManagedAttributeInputMode,
    },
    Upstream(crate::resource::knowledge::AbsenceWitness<B>),
    OtherLocal(crate::resource::knowledge::AbsenceWitness<B>),
    PendingRequired(crate::resource::knowledge::AbsenceWitness<B>),
}

impl<B: BindingAddress> BindingAttributeAbsence<B> {
    pub(crate) fn into_witness(self) -> crate::resource::knowledge::AbsenceWitness<B> {
        match self {
            Self::Managed { witness, .. } => witness.into_fallback(),
            Self::Upstream(witness)
            | Self::OtherLocal(witness)
            | Self::PendingRequired(witness) => witness,
        }
    }
}

impl<B: BindingAddress> BindingValueSource<B> {
    pub(crate) fn expression_position(&self) -> BindingExpressionPosition {
        match self {
            Self::Composition => BindingExpressionPosition::ModuleOutput,
            Self::Managed | Self::DataSource | Self::Upstream => {
                BindingExpressionPosition::Enclosing
            }
            Self::WaitAlias { source, .. } => source.expression_position(),
        }
    }
    fn managed_alias_depth(&self) -> Option<usize> {
        match self {
            Self::Managed => Some(0),
            Self::WaitAlias { source, .. } => source.managed_alias_depth().map(|depth| depth + 1),
            Self::DataSource | Self::Composition | Self::Upstream => None,
        }
    }

    fn attribute_absence(
        &self,
        binding: &str,
        witness: crate::resource::knowledge::RequiredAbsenceWitness<B>,
        reason: ManagedAttributeAbsenceReason,
        mode: ManagedAttributeInputMode,
    ) -> BindingAttributeAbsence<B> {
        match self {
            Self::Managed => BindingAttributeAbsence::Managed {
                witness,
                producer: binding.to_owned(),
                reason,
                mode,
            },
            Self::Upstream => BindingAttributeAbsence::Upstream(witness.into_fallback()),
            Self::DataSource | Self::Composition => {
                BindingAttributeAbsence::OtherLocal(witness.into_fallback())
            }
            Self::WaitAlias { target, source } => {
                match source.attribute_absence(target.as_str(), witness, reason, mode) {
                    managed @ BindingAttributeAbsence::Managed { .. } => managed,
                    // Non-managed aliases keep their historical deferred reads.
                    BindingAttributeAbsence::Upstream(witness)
                    | BindingAttributeAbsence::OtherLocal(witness)
                    | BindingAttributeAbsence::PendingRequired(witness) => {
                        BindingAttributeAbsence::OtherLocal(witness)
                    }
                }
            }
        }
    }
}

pub(crate) enum BindingExpressionPosition {
    Enclosing,
    ModuleOutput,
}

/// One entry in [`ResolvedBindings`]: the merged attribute map and the
/// source it came from. Stored as a single struct (rather than two
/// parallel maps) so the type system enforces "every name has attributes,
/// provenance, and an explicit completeness state".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedOperation {
    Create,
    Update,
}

impl AppliedOperation {
    pub(crate) fn past_tense(self) -> &'static str {
        match self {
            Self::Create => "created",
            Self::Update => "updated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialReadBack {
    operation: AppliedOperation,
    reason: crate::provider_text::DiagnosticText,
    missing_attributes: HashSet<String>,
    end: crate::provider::ReadBackEnd,
}

impl PartialReadBack {
    pub(crate) fn from_diagnostic(
        operation: AppliedOperation,
        diagnostic: &crate::provider::HostPartialReadDiagnostic,
        end: crate::provider::ReadBackEnd,
    ) -> Self {
        Self {
            operation,
            reason: diagnostic.reason(),
            missing_attributes: diagnostic
                .missing_attributes()
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
            end,
        }
    }

    pub fn operation(&self) -> AppliedOperation {
        self.operation
    }

    pub(crate) fn reason(&self) -> &str {
        &self.reason
    }

    pub(crate) fn attribute_is_missing(&self, attribute: &str) -> bool {
        self.missing_attributes.contains(attribute)
    }

    pub(crate) fn attribute_key_is_missing(
        &self,
        key: &crate::resource::DependencyKey<String>,
    ) -> bool {
        key.is_in(&self.missing_attributes)
    }

    pub(crate) fn end(&self) -> crate::provider::ReadBackEnd {
        self.end
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingCompleteness {
    /// The snapshot was successfully loaded/read/applied. A missing key is
    /// definitive absence and may select a coalesce default.
    Complete,
    /// Refreshed values are readable, but the plan's stability is not known.
    /// Required missing reads await plan refinement; observed absence may
    /// already select a coalesce fallback.
    Unplanned,
    /// A prior complete snapshot belongs to a resource this plan recreates.
    /// Prior provider values are unavailable to the replacement's consumers.
    Replaced,
    /// The snapshot is provisional or unavailable. A missing key is unknown
    /// and must not select a coalesce default.
    Incomplete,
    /// A create or update finished, but its read-back left values unresolved.
    PartialReadBack(PartialReadBack),
}

impl BindingCompleteness {
    fn attribute_known(&self, attribute: &str) -> bool {
        match self {
            Self::Complete | Self::Unplanned => true,
            Self::Incomplete | Self::Replaced => false,
            Self::PartialReadBack(partial) => !partial.attribute_is_missing(attribute),
        }
    }

    fn attribute_absence_known(&self, attribute: &str) -> bool {
        match self {
            Self::Complete | Self::Unplanned => true,
            Self::Incomplete => false,
            // The replacement policy lives here: its provider may return a
            // previously absent attribute. New resources stay Incomplete.
            Self::Replaced => false,
            Self::PartialReadBack(partial) => !partial.attribute_is_missing(attribute),
        }
    }

    fn permits_required_absence(&self) -> bool {
        match self {
            Self::Unplanned => false,
            Self::Complete | Self::Incomplete | Self::Replaced | Self::PartialReadBack(_) => true,
        }
    }

    fn all_attributes_known(&self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// Plan-derived knowledge about a managed resource's refreshed attributes.
///
/// A successful refresh is a complete snapshot when the differ schedules no
/// mutation. During an update, directly changed attributes identify where the
/// desired view must replace (or remove) the refreshed value. Provider-
/// populated attributes retain a present refreshed value but do not make a
/// missing value definitive. Every other refreshed value and absence remains
/// authoritative. Creates, replacements, and unavailable current rows use
/// [`Self::Unavailable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedBindingStability {
    NoPlannedEffect,
    Updating {
        /// Attributes directly written or removed by the planned update.
        /// Their authored desired values/absence override refreshed state;
        /// unresolved authored values remain deferred through ordinary value
        /// resolution.
        changed_attributes: HashSet<String>,
        /// Provider-populated attributes which may be refreshed as a side
        /// effect of the update. A value present in refreshed prior state is
        /// still usable (matching ordinary reference resolution), while a
        /// missing value is not definitive absence.
        refreshable_attributes: HashSet<String>,
    },
    Unavailable,
}

impl ManagedBindingStability {
    fn binding_completeness(&self) -> BindingCompleteness {
        match self {
            Self::NoPlannedEffect | Self::Updating { .. } => BindingCompleteness::Complete,
            Self::Unavailable => BindingCompleteness::Replaced,
        }
    }
}

/// Known plan effects and a pending stability pass grant different evidence
/// about missing managed attributes. Observations use a separate input type.
#[derive(Clone, Copy)]
enum ManagedBindingKnowledge<'a> {
    /// Plan stability has not yet been installed in this binding view.
    Unplanned,
    Planned(&'a HashMap<ResourceId, ManagedBindingStability>),
}

impl ManagedBindingKnowledge<'_> {
    fn get(&self, id: &ResourceId) -> Option<&ManagedBindingStability> {
        match self {
            Self::Unplanned => None,
            Self::Planned(stability) => stability.get(id),
        }
    }

    fn completeness(&self, id: &ResourceId) -> BindingCompleteness {
        match self {
            Self::Unplanned => BindingCompleteness::Unplanned,
            Self::Planned(stability) => stability.get(id).map_or(
                BindingCompleteness::Complete,
                ManagedBindingStability::binding_completeness,
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedBinding<
    P: PlaceholderKind = crate::resource::NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    pub attributes: BTreeMap<String, crate::resource::SnapshotValue<P, B>>,
    pub source: BindingValueSource<B>,
    pub completeness: BindingCompleteness,
    /// Attributes whose present values are authoritative even when the
    /// surrounding snapshot is incomplete. Pre-apply managed views track
    /// configured keys; post-observation views track only observed keys.
    definitive_attributes: HashSet<String>,
    /// Attributes directly changed by a planned update. This records which
    /// refreshed keys were replaced/removed by the authored desired view.
    changed_attributes: HashSet<String>,
    /// Provider-populated attributes which may be refreshed by a planned
    /// update. Present prior-state values remain usable; only their absence
    /// is unknown until refresh/apply completes.
    refreshable_attributes: HashSet<String>,
    /// Secret-bearing refreshed attributes that this update explicitly
    /// removes. They are absent from the effective desired view, but callers
    /// which validate required pre-apply references must retain the taint so
    /// an unresolved reference cannot make a secret export appear public.
    removed_sensitive_attributes: HashSet<String>,
    recorded: BTreeMap<String, crate::value::SecretProtection>,
    attribute_modes: ManagedAttributeModes,
}

impl<P: PlaceholderKind, B: BindingAddress> ResolvedBinding<P, B> {
    fn attribute_absence_is_definitive(&self, attribute: &str) -> bool {
        !self.refreshable_attributes.contains(attribute)
            && (self.changed_attributes.contains(attribute)
                || self.definitive_attributes.contains(attribute)
                || self.completeness.attribute_absence_known(attribute))
    }

    /// Changed authored values describe the desired view, not a provider
    /// snapshot: nested provider-filled fields can still be unpublished.
    fn attribute_snapshot_is_known(&self, attribute: &str) -> bool {
        !self.changed_attributes.contains(attribute) && self.completeness.attribute_known(attribute)
    }
    fn attribute_key_snapshot_is_known(
        &self,
        key: &crate::resource::DependencyKey<String>,
    ) -> bool {
        !key.is_in(&self.changed_attributes)
            && match &self.completeness {
                BindingCompleteness::Complete | BindingCompleteness::Unplanned => true,
                BindingCompleteness::Incomplete | BindingCompleteness::Replaced => false,
                BindingCompleteness::PartialReadBack(partial) => {
                    !partial.attribute_key_is_missing(key)
                }
            }
    }
}

/// Attribute values whose provider plaintext has been reconciled with the
/// fully resolved desired secret shape.
///
/// The inner map is deliberately private. Executor binding updates accept
/// this witness instead of an arbitrary `HashMap`, so provider-ready values
/// (whose `Secret` wrappers have already been removed) cannot accidentally be
/// installed as the source for downstream references.
#[derive(Default, Debug, Clone)]
pub struct SecretPreservingAttributes {
    attributes: BTreeMap<String, crate::resource::SnapshotValue>,
}

impl crate::resource::DifferEq for SecretPreservingAttributes {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            attributes: left_attributes,
        } = self;
        let Self {
            attributes: right_attributes,
        } = other;
        crate::resource::DifferEq::differ_eq(left_attributes, right_attributes)
    }
}

impl SecretPreservingAttributes {
    pub(crate) fn from_planned_values<'a, P: crate::resource::StateValueLeaf + 'a>(
        values: impl IntoIterator<Item = (&'a String, &'a Value<P>)>,
    ) -> Self {
        Self {
            attributes: values
                .into_iter()
                .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value)))
                .collect(),
        }
    }

    /// Combine resolved desired values with the provider-facing values made
    /// from them. Desired-only keys are retained (notably write-only inputs),
    /// while provider values win after inheriting every secret marker.
    pub(crate) fn from_provider_values<
        'a,
        P: crate::resource::StateValueLeaf + 'a,
        Q: crate::resource::StateValueLeaf + 'a,
    >(
        resolved_shapes: impl IntoIterator<Item = (&'a String, &'a Value<P>)>,
        provider_values: impl IntoIterator<Item = (&'a String, &'a Value<Q>)>,
    ) -> Self {
        let resolved_shapes = Self::from_planned_values(resolved_shapes).attributes;
        let provider_values = Self::from_planned_values(provider_values).attributes;
        let mut attributes = resolved_shapes.clone();
        for (key, value) in &provider_values {
            let protected = resolved_shapes.get(key).map_or_else(
                || value.clone(),
                |shape| crate::value::SecretProtection::from_resolved_shape(shape).mask(value),
            );
            attributes.insert(key.clone(), protected);
        }
        Self { attributes }
    }

    /// Read-only access for state writeback. Construction remains confined to
    /// the secret-preserving resolution paths above.
    pub fn values(&self) -> &BTreeMap<String, crate::resource::SnapshotValue> {
        &self.attributes
    }
}

/// Owns one table of resource facts, built before execution.
/// Updates and waits read it to stay consistent; callers state only what happened.
#[derive(Debug, Clone)]
pub struct ExecutionBindings {
    bindings: ResolvedBindings,
    resources: HashMap<ResourceId, ReferenceFacts>,
}

#[derive(Default, Debug, Clone)]
struct ReferenceFacts {
    protection: BTreeMap<String, crate::value::SecretProtection>,
    untrusted: BTreeSet<String>,
    configured: SecretPreservingAttributes,
}

impl ReferenceFacts {
    fn from_row(row: &crate::provider::PersistedAttributes) -> Self {
        Self {
            protection: row
                .to_values()
                .into_iter()
                .filter_map(|(key, value)| {
                    let protection = crate::value::SecretProtection::for_persisted_binding(&value);
                    protection.is_secret().then_some((key, protection))
                })
                .collect(),
            ..Self::default()
        }
    }

    fn provider_value_stands(&self, key: &str) -> bool {
        self.configured.values().contains_key(key) && !self.untrusted.contains(key)
    }
}

/// The operation that produced a resource observation; never a trust judgement.
#[derive(Clone, Copy)]
pub enum BindingOperation<'a> {
    Created,
    Updated,
    TakenOver { from: Option<&'a ResourceId> },
}

impl std::ops::Deref for ExecutionBindings {
    type Target = ResolvedBindings;
    fn deref(&self) -> &Self::Target {
        &self.bindings
    }
}

impl ExecutionBindings {
    pub fn new<S>(
        bindings: ResolvedBindings,
        managed: &[crate::resource::ResolvedResource<S>],
        plan: &crate::plan::Plan<S>,
        rows: Option<&dyn crate::value::BindingState>,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Self {
        let mut resources: HashMap<_, _> = rows
            .into_iter()
            .flat_map(|rows| rows.observation_rows())
            .map(|(id, row)| (id, ReferenceFacts::from_row(row)))
            .collect();
        for resource in managed {
            let mut facts = crate::value::observation_history_for_plan(plan, rows, &resource.id)
                .map(ReferenceFacts::from_row)
                .unwrap_or_default();
            facts.configured =
                SecretPreservingAttributes::from_planned_values(&resource.attributes);
            facts.untrusted.extend(
                resource
                    .ignore_changes()
                    .iter()
                    .map(|path| path.attribute().to_owned()),
            );
            if let Some(schema) = schemas.get_for(resource.as_resource()) {
                facts.untrusted.extend(
                    schema
                        .effective_attributes()
                        .filter(|attribute| attribute.keyed_partial_update().is_some())
                        .map(|attribute| attribute.name().to_owned()),
                );
            }
            resources.insert(resource.id.clone(), facts);
        }
        Self {
            bindings,
            resources,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(bindings: ResolvedBindings) -> Self {
        Self {
            bindings,
            resources: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn protect_for_test(
        &mut self,
        id: &ResourceId,
        row: &crate::provider::PersistedAttributes,
        configured: &SecretPreservingAttributes,
        untrusted: BTreeSet<String>,
    ) {
        self.resources.insert(
            id.clone(),
            ReferenceFacts {
                configured: configured.clone(),
                untrusted,
                ..ReferenceFacts::from_row(row)
            },
        );
    }

    pub fn record_applied<P: crate::resource::StateValueLeaf>(
        &mut self,
        binding: Option<&str>,
        attributes: &SecretPreservingAttributes,
        state: &State<P>,
        completeness: BindingCompleteness,
        schemas: &crate::schema::SchemaRegistry,
        operation: BindingOperation<'_>,
    ) {
        let protection = match operation {
            BindingOperation::Created => Some(BTreeMap::new()),
            BindingOperation::Updated => None,
            BindingOperation::TakenOver { from } => Some(
                self.resources
                    .get(from.unwrap_or(&state.id))
                    .map(|facts| facts.protection.clone())
                    .unwrap_or_default(),
            ),
        };
        let facts = self.resources.entry(state.id.clone()).or_default();
        if let Some(protection) = protection {
            facts.protection = protection;
        }
        if matches!(operation, BindingOperation::TakenOver { .. }) {
            facts.untrusted.extend(facts.protection.keys().cloned());
        }
        facts.configured = attributes.clone();
        self.record_observation(
            binding,
            attributes,
            state,
            completeness,
            BindingValueSource::Managed,
            Some(schemas),
        );
    }

    pub fn record_wait<P: crate::resource::StateValueLeaf>(
        &mut self,
        binding: &str,
        target: &AbsoluteBindingAddress,
        state: &State<P>,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<(), String> {
        let snapshot = self.bindings.by_name.get(target.as_str()).ok_or_else(|| {
            format!("wait target binding `{target}` is unavailable after completion")
        })?;
        let attributes = SecretPreservingAttributes {
            attributes: snapshot.attributes.clone(),
        };
        let source = BindingValueSource::WaitAlias {
            target: target.clone(),
            source: Box::new(snapshot.source.clone()),
        };
        self.record_observation(
            Some(binding),
            &attributes,
            state,
            BindingCompleteness::Complete,
            source,
            Some(schemas),
        );
        Ok(())
    }

    pub(crate) fn record_data_source_read<P: crate::resource::StateValueLeaf>(
        &mut self,
        binding: Option<&str>,
        attributes: &SecretPreservingAttributes,
        state: &State<P>,
    ) {
        self.record_observation(
            binding,
            attributes,
            state,
            BindingCompleteness::Complete,
            BindingValueSource::DataSource,
            None,
        );
    }
    fn record_observation<P: crate::resource::StateValueLeaf>(
        &mut self,
        binding: Option<&str>,
        resource_attrs: &SecretPreservingAttributes,
        state: &State<P>,
        completeness: BindingCompleteness,
        source: BindingValueSource,
        schemas: Option<&crate::schema::SchemaRegistry>,
    ) {
        let Some(name) = binding else {
            return;
        };
        let schema = schemas.and_then(|schemas| {
            schemas.get(
                &state.id.provider,
                &state.id.resource_type,
                crate::schema::SchemaKind::Resource,
            )
        });
        let public = ReferenceFacts::default();
        let facts = if matches!(source, BindingValueSource::DataSource) {
            &public
        } else {
            self.resources.get(&state.id).unwrap_or(&public)
        };
        let mut remaining = facts.protection.clone();
        remaining.retain(|key, _| !facts.provider_value_stands(key));
        let mut observed = resource_attrs.values().clone();
        observed.extend(
            state
                .attributes
                .iter()
                .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value))),
        );
        // Project the starting snapshot too: it may contain old provider values
        // for attributes absent from the configuration, even if this read omits them.
        let merged = observed
            .into_iter()
            .filter_map(|(key, value)| {
                let desired = facts.configured.values().get(&key);
                let (value, retained) = match facts.protection.get(&key) {
                    Some(protection) => protection.project_applied(
                        &value,
                        desired,
                        facts.provider_value_stands(&key),
                    ),
                    None => (Some(value), None),
                };
                if let Some(retained) = retained {
                    remaining.insert(key.clone(), retained);
                }
                value.map(|value| {
                    let shape = desired.or_else(|| resource_attrs.values().get(&key));
                    let value = shape.map_or_else(
                        || value.clone(),
                        |shape| crate::value::project_binding_secret_shape(&value, shape),
                    );
                    (key, value)
                })
            })
            .collect();
        self.bindings.by_name.insert(
            name.to_string(),
            ResolvedBinding {
                attributes: merged,
                source,
                completeness,
                definitive_attributes: HashSet::new(),
                changed_attributes: HashSet::new(),
                refreshable_attributes: HashSet::new(),
                removed_sensitive_attributes: HashSet::new(),
                recorded: remaining,
                attribute_modes: ManagedAttributeModes::from_schema(schema.as_deref()),
            },
        );
    }
}

/// Value-aware sibling of [`BindingIndex`]. See the module-level doc for
/// why this is a separate type.
///
/// Owned, not borrowed: building the merged map requires combining
/// `Resource.attributes` with `State.attributes`, and there is no single
/// upstream `BTreeMap<String, BTreeMap<String, Value>>` already on hand to
/// borrow from. Owning the merged map avoids a self-referential
/// structure.
#[derive(Debug, Clone)]
pub struct ResolvedBindings<
    P: PlaceholderKind = crate::resource::NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    by_name: HashMap<String, ResolvedBinding<P, B>>,
}

/// Upstream evidence retained by the pre-apply export check. Local and wait
/// bindings must instead be rebuilt from post-apply observations.
#[derive(Debug, Clone)]
pub(crate) struct UpstreamBindingSnapshot<
    P: PlaceholderKind = crate::resource::NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    by_name: HashMap<String, ResolvedBinding<P, B>>,
}

impl<P: PlaceholderKind, B: BindingAddress> Default for ResolvedBindings<P, B> {
    fn default() -> Self {
        Self {
            by_name: HashMap::new(),
        }
    }
}

impl ResolvedBindings {
    /// Reuse the same snapshots when resolving templates with unbound slots.
    /// Preserve secret hashes and completeness without evaluating any values.
    pub(crate) fn with_placeholder_type<P: PlaceholderKind>(
        &self,
    ) -> Result<ResolvedBindings<P>, crate::resource::SecretInPublicPosition> {
        let mut by_name = HashMap::new();
        #[allow(clippy::iter_over_hash_type)]
        // Keyed rebuild: each independent binding retains its existing metadata.
        for (name, binding) in &self.by_name {
            let ResolvedBinding {
                attributes,
                source,
                completeness,
                definitive_attributes,
                changed_attributes,
                refreshable_attributes,
                removed_sensitive_attributes,
                recorded,
                attribute_modes,
            } = binding;
            let attributes = attributes
                .iter()
                .map(|(key, value)| {
                    let value = value.clone().try_map_placeholder(&mut |leaf| match leaf {
                        crate::resource::SnapshotLeaf::Expression(never) => match never {},
                        crate::resource::SnapshotLeaf::RedactedSecret { hash } => {
                            Ok(crate::resource::SnapshotValue::<P>::redacted(hash))
                        }
                    })?;
                    Ok((key.clone(), value))
                })
                .collect::<Result<_, crate::resource::SecretInPublicPosition>>()?;
            by_name.insert(
                name.clone(),
                ResolvedBinding {
                    attributes,
                    source: source.clone(),
                    completeness: completeness.clone(),
                    definitive_attributes: definitive_attributes.clone(),
                    changed_attributes: changed_attributes.clone(),
                    refreshable_attributes: refreshable_attributes.clone(),
                    removed_sensitive_attributes: removed_sensitive_attributes.clone(),
                    recorded: recorded.clone(),
                    attribute_modes: attribute_modes.clone(),
                },
            );
        }
        Ok(ResolvedBindings { by_name })
    }

    /// Diagnose an authored pending payload before reporting a source-contract
    /// failure. This provisional snapshot never escapes or installs bindings.
    pub(crate) fn check_authored_payloads_for_snapshot(
        binding: &str,
        values: &BTreeMap<String, Value>,
        authored: &[Value],
        context: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<(), crate::resolver::ResolutionError> {
        let provisional = Self {
            by_name: HashMap::from([(
                binding.to_owned(),
                ResolvedBinding {
                    attributes: values
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_snapshot()))
                        .collect(),
                    source: BindingValueSource::Upstream,
                    completeness: BindingCompleteness::Complete,
                    definitive_attributes: HashSet::new(),
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            )]),
        };
        for value in authored {
            if let Err(error) =
                crate::resolver::resolve_required_ref_value(value, &provisional, context)
                && error.is_public_boundary_error()
            {
                return Err(error);
            }
        }
        Ok(())
    }
}

impl<P: PlaceholderKind, B: BindingAddress> ResolvedBindings<P, B> {
    pub(crate) fn upstream_snapshot(&self) -> UpstreamBindingSnapshot<P, B> {
        #[allow(clippy::iter_over_hash_type)]
        // Keyed projection: snapshot membership does not depend on traversal order.
        UpstreamBindingSnapshot {
            by_name: self
                .by_name
                .iter()
                .filter(|(_, binding)| matches!(binding.source, BindingValueSource::Upstream))
                .map(|(name, binding)| (name.clone(), binding.clone()))
                .collect(),
        }
    }

    pub(crate) fn install_upstream_snapshot(&mut self, snapshot: &UpstreamBindingSnapshot<P, B>) {
        self.by_name.extend(snapshot.by_name.clone());
    }

    pub fn get(
        &self,
        name: &str,
    ) -> Option<&BTreeMap<String, crate::resource::SnapshotValue<P, B>>> {
        self.by_name.get(name).map(|binding| &binding.attributes)
    }

    /// Look up the root attribute before selecting or evaluating its value.
    /// Bare reads and coalescing share the existing absence proof boundary.
    pub(crate) fn lookup_attribute(
        &self,
        path: &AccessPath<B>,
    ) -> crate::resolver::ValueResolution<
        &crate::resource::SnapshotValue<P, B>,
        BindingAttributeAbsence<B>,
        (),
    > {
        use crate::resolver::ValueResolution;
        let Some(binding) = self.by_name.get(path.binding()) else {
            return ValueResolution::Unknown(());
        };
        if let Some(value) = binding.attributes.get(path.attribute()) {
            return ValueResolution::Present(value);
        }
        match crate::resource::knowledge::BindingMissEvidence::binding_miss(path, self) {
            Some(crate::resource::knowledge::BindingMissEvidence::Required(witness)) => {
                ValueResolution::Absent(binding.source.attribute_absence(
                    path.binding(),
                    witness,
                    if binding.changed_attributes.contains(path.attribute()) {
                        ManagedAttributeAbsenceReason::RemovedByPlan
                    } else {
                        ManagedAttributeAbsenceReason::NotReturned
                    },
                    binding.attribute_modes.get(path.attribute()),
                ))
            }
            Some(crate::resource::knowledge::BindingMissEvidence::FallbackOnly(witness)) => {
                ValueResolution::Absent(BindingAttributeAbsence::PendingRequired(witness))
            }
            None => ValueResolution::Unknown(()),
        }
    }

    pub fn source(&self, name: &str) -> Option<&BindingValueSource<B>> {
        self.by_name.get(name).map(|binding| &binding.source)
    }

    pub fn completeness(&self, name: &str) -> Option<&BindingCompleteness> {
        self.by_name.get(name).map(|binding| &binding.completeness)
    }

    /// Whether a present attribute value can be consumed before apply.
    pub fn attribute_value_is_definitive(&self, name: &str, attribute: &str) -> bool {
        self.by_name.get(name).is_some_and(|binding| {
            binding.definitive_attributes.contains(attribute)
                || binding.attribute_snapshot_is_known(attribute)
        })
    }

    /// Whether a missing attribute can fail a required authored read.
    pub fn attribute_absence_is_definitive(&self, name: &str, attribute: &str) -> bool {
        self.by_name.get(name).is_some_and(|binding| {
            binding.completeness.permits_required_absence()
                && binding.attribute_absence_is_definitive(attribute)
        })
    }

    pub(crate) fn attribute_snapshot_absence_is_definitive(
        &self,
        name: &str,
        attribute: &str,
    ) -> bool {
        self.by_name
            .get(name)
            .is_some_and(|binding| binding.attribute_absence_is_definitive(attribute))
    }

    pub fn removed_attribute_was_sensitive(&self, name: &str, attribute: &str) -> bool {
        self.by_name
            .get(name)
            .is_some_and(|binding| binding.removed_sensitive_attributes.contains(attribute))
    }

    pub fn binding_is_fully_definitive(&self, name: &str) -> bool {
        self.by_name.get(name).is_some_and(|binding| {
            binding.completeness.all_attributes_known() && binding.refreshable_attributes.is_empty()
        })
    }

    fn layer_typed_wait_aliases(&mut self, wait_aliases: &[WaitAliasSpec<B>]) {
        for spec in wait_aliases {
            let Some(target) = self.by_name.get(spec.target.as_str()).cloned() else {
                continue;
            };
            self.by_name.insert(
                spec.binding.as_str().to_string(),
                ResolvedBinding {
                    attributes: target.attributes,
                    source: BindingValueSource::WaitAlias {
                        target: spec.target.clone(),
                        source: Box::new(target.source),
                    },
                    completeness: target.completeness,
                    definitive_attributes: target.definitive_attributes,
                    changed_attributes: target.changed_attributes,
                    refreshable_attributes: target.refreshable_attributes,
                    removed_sensitive_attributes: target.removed_sensitive_attributes,
                    recorded: target.recorded,
                    attribute_modes: target.attribute_modes,
                },
            );
        }
    }
}

/// Required inputs for [`ResolvedBindings::pre_apply`] (carina#3248).
///
/// All fields are mandatory; no `Default`, no `Option`. This shape
/// turns "forgot compositions at a new call site" into a compile error —
/// a struct-literal with a missing field fails to compile, so the
/// pre-apply path cannot be silently constructed without the kind
/// of binding sources it needs (carina#3246).
///
/// Slices and maps are borrowed: the constructor reads them once and
/// stores owned copies internally, so the caller retains ownership
/// without forcing a clone at the API boundary.
pub struct LivePreApplyInputs<'a, D = crate::resource::UnexpandedDependencyFields> {
    pub managed: &'a [Resource<
        ModuleSource,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >],
    pub compositions: &'a [LiveComposition],
    pub managed_current: &'a HashMap<ResourceId, PlanInputCurrent>,
    pub data_source_values: &'a DataSourceValues,
    pub remote_bindings: &'a crate::upstream_exports::AdmittedRemoteBindings,
    pub wait_aliases: &'a [WaitAliasSpec],
}

/// Managed bindings whose values come exclusively from current observations.
///
/// Binding identities carry no desired attributes. The private map can only
/// be built from typed current state, so an unobserved resource cannot acquire
/// configured values when constructing the post-observation view.
/// Persisted accepted nested write-only leaves complete present observations;
/// their record never makes an absent resource present.
/// Observed attributes preserve saved secret protection using persisted binding correspondence.
pub struct ObservedManagedBindings {
    by_name: HashMap<String, ResolvedBinding>,
}

impl ObservedManagedBindings {
    pub fn from_current<'a>(
        identities: impl IntoIterator<Item = (&'a ResourceId, &'a AbsoluteBindingAddress)>,
        current: &HashMap<ResourceId, PlanInputCurrent>,
        accepted: &crate::provider::LiftedSavedAttrs,
    ) -> Self {
        let mut by_name = HashMap::new();
        for (id, binding) in identities {
            let Some(current) = current.get(id) else {
                continue;
            };
            let (state, completeness) = match current.current() {
                crate::resource::Current::Present(present) => {
                    (present.state(), BindingCompleteness::Complete)
                }
                crate::resource::Current::MissingIdentifier(unidentified) => {
                    (unidentified.state(), BindingCompleteness::Incomplete)
                }
                crate::resource::Current::Absent(_)
                | crate::resource::Current::CreateInFlight(_)
                | crate::resource::Current::CreateOutcomeUnknown(_) => continue,
            };
            let mut attributes = state.attributes.clone();
            accepted
                .nested_write_only(id)
                .extend_observed_attributes(&mut attributes);
            if let Some(saved) = accepted.get(id) {
                for (key, value) in &mut attributes {
                    if let Some(shape) = saved.get(key) {
                        *value = crate::value::SecretProtection::for_persisted_binding(shape)
                            .mask(value);
                    }
                }
            }
            let definitive_attributes = attributes.keys().cloned().collect();
            by_name.insert(
                binding.to_string(),
                ResolvedBinding {
                    attributes,
                    source: BindingValueSource::Managed,
                    completeness,
                    definitive_attributes,
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: current.attribute_modes().clone(),
                },
            );
        }
        Self { by_name }
    }
}

/// Post-apply/refresh inputs cannot supply desired managed attributes.
pub struct LivePostObservationInputs<'a, D = crate::resource::UnexpandedDependencyFields> {
    pub managed: ObservedManagedBindings,
    pub compositions: &'a [LiveComposition],
    pub data_source_values: &'a DataSourceValues<ModuleSource, D>,
    pub remote_bindings: &'a crate::upstream_exports::AdmittedRemoteBindings,
    pub wait_aliases: &'a [WaitAliasSpec],
}

/// Complete live state inputs for pre-apply binding construction. The only
/// product returned is a binding view; masked state values stay inside core.
pub struct LivePreApplyStateInputs<'a> {
    /// Resolved inputs keep resources without planned effects at their current values.
    pub managed: &'a [ResolvedResource],
    pub compositions: &'a [LiveComposition],
    pub managed_current: &'a HashMap<ResourceId, crate::resource::Current>,
    pub data_source_values: &'a DataSourceValues,
    pub remote_bindings: &'a crate::upstream_exports::AdmittedRemoteBindings,
    pub wait_aliases: &'a [WaitAliasSpec],
}

/// Plan-time export values, isolated from resource and module inputs.
///
/// This view deliberately exposes no underlying `ResolvedBindings` or conversion
/// to them. Only export checking can consume its observed ignored values.
///
/// ```compile_fail,E0308
/// use carina_core::{binding_index::ExportProjectionBindings, resource::Resource};
/// use carina_core::validation::deferred_types::ProviderTypeCheckContext;
/// fn resource_inputs(resources: &mut [Resource], exports: &ExportProjectionBindings,
///                    context: &dyn ProviderTypeCheckContext) {
///     carina_core::resolver::resolve_refs_with_state_and_remote(resources, exports, context).unwrap();
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ExportProjectionBindings {
    bindings: ResolvedBindings,
}

impl ExportProjectionBindings {
    /// Build the export projection from current observations and final plan
    /// evidence. Retained instances expose observed readable ignored leaves;
    /// creates and replacements retain their configured inputs.
    pub fn from_live_state(
        inputs: LivePreApplyStateInputs<'_>,
        plan: &crate::plan::Plan,
        schemas: &SchemaRegistry,
        persisted: Option<&dyn crate::value::BindingState>,
    ) -> Result<Self, crate::resource::ResolvedResourceError> {
        let mut current = inputs.managed_current.clone();
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: each attribute uses the persisted shape at its identity
        for (id, current) in &mut current {
            let Some(previous) = crate::value::observation_history_for_plan(plan, persisted, id)
            else {
                continue;
            };
            if let Some(attributes) = current.attributes_mut() {
                for (key, value) in attributes {
                    *value =
                        crate::value::project_persisted_binding_attribute(value, previous, key);
                }
            }
        }
        let managed: Vec<_> = inputs
            .managed
            .iter()
            .map(|resource| resource.as_inner().clone())
            .collect();
        let current = crate::resource::into_plan_input_current_map(current, schemas, &managed);
        let stability = managed_binding_stability_from_plan(&managed, plan, schemas);
        let mut bindings = ResolvedBindings::pre_apply_live_with_stability(
            LivePreApplyInputs {
                managed: &managed,
                compositions: inputs.compositions,
                managed_current: &current,
                data_source_values: inputs.data_source_values,
                remote_bindings: inputs.remote_bindings,
                wait_aliases: inputs.wait_aliases,
            },
            &stability,
        );
        // Cascade effects retain references that eager input resolution may
        // already have replaced with values from the previous generation.
        for effect in plan.effects() {
            let resource = match effect {
                crate::effect::Effect::Create(resource)
                | crate::effect::Effect::ResumeCreate { resource, .. }
                | crate::effect::Effect::Update { to: resource, .. } => resource,
                crate::effect::Effect::Read { .. }
                | crate::effect::Effect::Delete { .. }
                | crate::effect::Effect::Import { .. }
                | crate::effect::Effect::Remove { .. }
                | crate::effect::Effect::Move(_)
                | crate::effect::Effect::ReleaseListKeys { .. }
                | crate::effect::Effect::Wait { .. }
                | crate::effect::Effect::DeferredCreate(_)
                | crate::effect::Effect::DeferredReplace(_) => continue,
            };
            let Some(stability) = stability.get(&resource.id) else {
                continue;
            };
            let Some(binding) = resource
                .binding
                .as_ref()
                .and_then(|name| bindings.by_name.get_mut(name.as_str()))
            else {
                continue;
            };
            binding.definitive_attributes = resource.attributes.keys().cloned().collect();
            binding.attributes.retain(|key, value| {
                let retain = binding.definitive_attributes.contains(key)
                    || (!matches!(stability, ManagedBindingStability::Unavailable)
                        && !binding.changed_attributes.contains(key));
                if !retain && crate::value::contains_secret(value) {
                    binding.removed_sensitive_attributes.insert(key.clone());
                }
                retain
            });
            binding.attributes.extend(
                resource
                    .attributes
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_snapshot())),
            );
        }
        for resource in &managed {
            if resource.directives.ignore_changes.is_empty() {
                continue;
            }
            match stability.get(&resource.id) {
                Some(ManagedBindingStability::Unavailable) => continue,
                None
                | Some(
                    ManagedBindingStability::NoPlannedEffect
                    | ManagedBindingStability::Updating { .. },
                ) => {}
            }
            let Some(current) = current.get(&resource.id) else {
                continue;
            };
            let observed = match current.current() {
                crate::resource::Current::Present(present) => &present.state().attributes,
                crate::resource::Current::MissingIdentifier(unidentified) => {
                    &unidentified.state().attributes
                }
                crate::resource::Current::Absent(_)
                | crate::resource::Current::CreateInFlight(_)
                | crate::resource::Current::CreateOutcomeUnknown(_) => continue,
            };
            let Some(binding_name) = resource.binding.as_ref() else {
                continue;
            };
            let Some(binding) = bindings.by_name.get_mut(binding_name.as_str()) else {
                continue;
            };
            // Graft observed ignored leaves after stability has restored changed siblings.
            let schema = schemas.get_for(resource).ok_or_else(|| {
                crate::resource::ResolvedResourceError::MissingSchema {
                    id: resource.id.clone(),
                }
            })?;
            let ignored =
                crate::resource::resolve_ignore_changes(resource, &schema).map_err(|errors| {
                    crate::resource::ResolvedResourceError::InvalidIgnoreChanges {
                        id: resource.id.clone(),
                        errors,
                    }
                })?;
            ignored.mask_observed_readable_leaves(&mut binding.attributes, observed);
        }
        bindings.refresh_managed_wait_aliases();
        Ok(Self { bindings })
    }

    /// Check exports and retain their authored expressions for observed
    /// writeback, without exposing this projection to other input resolvers.
    pub fn check_exports<E>(
        &self,
        export_params: &[E],
        context: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<crate::validation::ExportsCheckedPreApply<E>, String>
    where
        E: crate::parser::ExportParamLike<crate::resource::NoPlaceholder, AbsoluteBindingAddress>
            + Clone,
    {
        crate::validation::check_export_values_pre_apply(
            export_params,
            &self.bindings,
            context,
            crate::parser::retained::ProjectedPhase::plan_context(
                &crate::resource::knowledge::KnowledgeContext::plan(&self.bindings),
            ),
        )
    }
}

/// Saved-plan counterpart of [`LivePreApplyInputs`]. The distinct type keeps
/// value-only saved compositions out of validation and live-expansion seams.
pub struct SavedPreApplyInputs<'a> {
    pub managed: &'a [Resource<
        SavedModuleSource,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        (),
    >],
    pub compositions: &'a [SavedComposition<crate::resource::NoPlaceholder>],
    pub managed_current: &'a HashMap<ResourceId, PlanInputCurrent>,
    pub data_source_values: &'a DataSourceValues<SavedModuleSource, ()>,
    pub remote_bindings: &'a crate::upstream_exports::AdmittedRemoteBindings,
    pub wait_aliases: &'a [WaitAliasSpec],
}

/// Inputs available while data-source queries are still being resolved.
///
/// This is deliberately distinct from [`LivePreApplyInputs`]: data sources in
/// this view contribute only their authored input attributes and are always
/// incomplete. Once provider reads have been classified, all plan/apply
/// binding construction must cross the total [`DataSourceValues`] boundary.
pub struct LivePreDataSourceReadInputs<'a> {
    pub managed: &'a [Resource],
    pub compositions: &'a [LiveComposition],
    pub data_sources: &'a [crate::resource::DataSource],
    pub managed_current: &'a HashMap<ResourceId, PlanInputCurrent>,
    pub remote_bindings: &'a crate::upstream_exports::AdmittedRemoteBindings,
    pub wait_aliases: &'a [WaitAliasSpec],
}

impl ResolvedBindings<ParserPlaceholder> {
    /// Build the parser-placeholder validation view while resolving every
    /// authored binding name into the caller-provided root scope.
    pub(crate) fn for_root_validation<E, D>(
        parsed: &crate::parser::File<
            E,
            ParserPlaceholder,
            ParserPlaceholder,
            D,
            RelativeBindingName,
        >,
        root: &crate::resource::RootScope,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<
                ParserPlaceholder,
                ParserPlaceholder,
                RelativeBindingName,
            >,
    {
        Self::build_validation(
            parsed,
            |value: &Value<ParserPlaceholder, RelativeBindingName>| {
                value
                    .clone()
                    .resolve_bindings(&mut |binding| root.resolve(binding))
            },
            |binding| root.resolve(binding.clone()),
        )
    }

    pub(crate) fn build_validation<E, B: BindingAddress, Out: BindingAddress, D>(
        parsed: &crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
        mut map_value: impl FnMut(&Value<ParserPlaceholder, B>) -> Value<ParserPlaceholder, Out>,
        mut map_binding: impl FnMut(&B) -> Out,
    ) -> ResolvedBindings<ParserPlaceholder, Out>
    where
        D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        let mut by_name = HashMap::new();

        for resource in &parsed.resources {
            let Some(binding) = resource.binding.as_ref() else {
                continue;
            };
            let attributes = resource
                .attributes
                .iter()
                .map(|(name, value)| (name.clone(), map_value(value).to_snapshot()))
                .collect::<BTreeMap<_, _>>();
            let definitive_attributes = attributes.keys().cloned().collect();
            by_name.insert(
                map_binding(binding).to_string(),
                ResolvedBinding {
                    attributes,
                    source: BindingValueSource::Managed,
                    completeness: BindingCompleteness::Incomplete,
                    definitive_attributes,
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            );
        }

        for data_source in &parsed.data_sources {
            let Some(binding) = data_source.binding.as_ref() else {
                continue;
            };
            let attributes = data_source
                .attributes
                .iter()
                .map(|(name, value)| (name.clone(), map_value(value).to_snapshot()))
                .collect::<BTreeMap<_, _>>();
            let definitive_attributes = attributes.keys().cloned().collect();
            by_name.insert(
                map_binding(binding).to_string(),
                ResolvedBinding {
                    attributes,
                    source: BindingValueSource::DataSource,
                    completeness: BindingCompleteness::Incomplete,
                    definitive_attributes,
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            );
        }

        for composition in &parsed.compositions {
            let Some(binding) = composition.binding.as_ref() else {
                continue;
            };
            let attributes = composition
                .signature
                .attributes
                .iter()
                .filter_map(|(name, attribute)| {
                    attribute
                        .value()
                        .map(|value| (name.clone(), map_value(&value).to_snapshot()))
                })
                .collect::<BTreeMap<_, _>>();
            let definitive_attributes = attributes.keys().cloned().collect();
            by_name.insert(
                map_binding(binding).to_string(),
                ResolvedBinding {
                    attributes,
                    source: BindingValueSource::Composition,
                    completeness: BindingCompleteness::Incomplete,
                    definitive_attributes,
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            );
        }

        let mut bindings = ResolvedBindings { by_name };
        let wait_aliases = parsed
            .wait_bindings
            .iter()
            .map(|wait| WaitAliasSpec {
                binding: map_binding(&wait.binding),
                target: map_binding(&wait.target),
            })
            .collect::<Vec<_>>();
        bindings.layer_typed_wait_aliases(&wait_aliases);
        bindings
    }

    /// Build the same incomplete validation view after scope expansion.
    pub fn for_expanded_validation<E, D>(
        parsed: &crate::parser::File<
            E,
            ParserPlaceholder,
            ParserPlaceholder,
            D,
            AbsoluteBindingAddress,
        >,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<
                ParserPlaceholder,
                ParserPlaceholder,
                AbsoluteBindingAddress,
            >,
    {
        ResolvedBindings::<ParserPlaceholder>::build_validation(
            parsed,
            |value| value.clone(),
            |binding| binding.clone(),
        )
    }
}

impl ResolvedBindings<ParserPlaceholder, RelativeBindingName> {
    /// Build the incomplete validation view without crossing the root-binding
    /// expansion seam. Editor/source diagnostics use this view while their
    /// values still carry authored relative names.
    pub fn for_authored_validation<E, D>(
        parsed: &crate::parser::File<
            E,
            ParserPlaceholder,
            ParserPlaceholder,
            D,
            RelativeBindingName,
        >,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<
                ParserPlaceholder,
                ParserPlaceholder,
                RelativeBindingName,
            >,
    {
        ResolvedBindings::<ParserPlaceholder>::build_validation(
            parsed,
            |value| value.clone(),
            |binding| binding.clone(),
        )
    }
}

impl ResolvedBindings {
    /// Query inputs use observed values and fallback absence while required
    /// managed misses await plan stability. Unread query outputs stay incomplete.
    pub fn pre_data_source_read_live(inputs: LivePreDataSourceReadInputs<'_>) -> Self {
        let mut bindings = Self::build_managed_core(
            inputs.managed,
            inputs.managed_current,
            inputs.remote_bindings,
            ManagedBindingKnowledge::Unplanned,
        );
        bindings.layer_unread_data_source_bindings(inputs.data_sources);
        bindings.layer_live_compositions(inputs.compositions);
        bindings.layer_wait_aliases(inputs.wait_aliases);
        bindings
    }

    /// Borrowing variant for a managed view assembled from multiple owners.
    pub fn pre_data_source_read_from_managed<'a>(
        managed: impl IntoIterator<Item = &'a Resource>,
        compositions: &[LiveComposition],
        data_sources: &[crate::resource::DataSource],
        managed_current: &HashMap<ResourceId, PlanInputCurrent>,
        remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
        wait_aliases: &[WaitAliasSpec],
    ) -> Self {
        let mut bindings = Self::build_managed_core_from_iter(
            managed,
            managed_current,
            remote_bindings,
            ManagedBindingKnowledge::Unplanned,
        );
        bindings.layer_unread_data_source_bindings(data_sources);
        bindings.layer_live_compositions(compositions);
        bindings.layer_wait_aliases(wait_aliases);
        bindings
    }

    /// Borrowing query-input view with observed managed snapshots and completed
    /// typed data-source outcomes, for subsequent reads in the same refresh.
    pub fn pre_apply_from_managed<'a>(
        managed: impl IntoIterator<Item = &'a Resource>,
        compositions: &[LiveComposition],
        managed_current: &HashMap<ResourceId, PlanInputCurrent>,
        data_source_values: &DataSourceValues,
        remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
        wait_aliases: &[WaitAliasSpec],
    ) -> Self {
        let mut bindings = Self::build_managed_core_from_iter(
            managed,
            managed_current,
            remote_bindings,
            ManagedBindingKnowledge::Unplanned,
        );
        bindings.layer_data_source_bindings(data_source_values);
        bindings.layer_live_compositions(compositions);
        bindings.layer_wait_aliases(wait_aliases);
        bindings
    }

    /// Single typed pre-apply constructor (carina#3248).
    ///
    /// Builds the bindings view from every kind of binding that
    /// reference resolution can name — managed resources, composition
    /// resources (module-call attribute containers), and data
    /// sources — plus the managed/data-source state maps, `remote_bindings`,
    /// and `wait_aliases` inputs the legacy entries took.
    ///
    /// The required-fields `LivePreApplyInputs` struct turns "forgot to
    /// include compositions at a new call site" into a compile error
    /// rather than a runtime symptom: any missing field on the
    /// struct-literal fails to compile, so a new pre-apply call site
    /// cannot accidentally lose the composition / data-source layer the
    /// way the previous managed-only constructor + opt-in
    /// `add_compositions` shape allowed (carina#3246).
    ///
    /// Layering order: managed first (merged with `managed_current`),
    /// then data sources, then compositions,
    /// then wait aliases. The post-apply layering in
    /// `state_writeback.rs` uses the same order, so a same-stack
    /// collision resolves identically on the pre-apply and post-apply
    /// sides. Same-file collisions are rejected by the parser and
    /// cross-file collisions by the directory loader's duplicate-
    /// declaration validation, so the order is observable only in test
    /// code that constructs colliding inputs by hand.
    pub fn pre_apply_live<D>(inputs: LivePreApplyInputs<'_, D>) -> Self {
        let mut bindings = Self::build_managed_core(
            inputs.managed,
            inputs.managed_current,
            inputs.remote_bindings,
            ManagedBindingKnowledge::Unplanned,
        );
        bindings.layer_data_source_bindings(inputs.data_source_values);
        bindings.layer_live_compositions(inputs.compositions);
        bindings.layer_wait_aliases(inputs.wait_aliases);
        bindings
    }

    /// Build observed managed values after apply or refresh. Missing
    /// observations contribute no binding, including for compositions and waits.
    pub fn post_observation_live<D: Clone>(inputs: LivePostObservationInputs<'_, D>) -> Self {
        let mut bindings = Self {
            by_name: inputs.managed.by_name,
        };
        bindings.layer_remote_bindings(inputs.remote_bindings);
        bindings.layer_data_source_bindings(inputs.data_source_values);
        bindings.layer_live_compositions(inputs.compositions);
        bindings.layer_wait_aliases(inputs.wait_aliases);
        bindings
    }

    /// Build the provisional saved-plan view before `apply_plan_stability`
    /// installs the saved effects. Post-execution exports use observed inputs.
    pub fn pre_apply_saved(inputs: SavedPreApplyInputs<'_>) -> Self {
        let mut bindings = Self::build_managed_core(
            inputs.managed,
            inputs.managed_current,
            inputs.remote_bindings,
            ManagedBindingKnowledge::Unplanned,
        );
        bindings.layer_data_source_bindings(inputs.data_source_values);
        bindings.layer_saved_compositions(inputs.compositions);
        bindings.layer_wait_aliases(inputs.wait_aliases);
        bindings
    }

    /// Build the pre-apply view with plan-derived per-resource stability.
    ///
    /// An omitted entry means that no mutating effect is planned for a
    /// successfully refreshed resource. Callers which already have a plan (or
    /// the differ's pre-expansion projection) pass every mutating resource in
    /// `managed_stability`.
    pub fn pre_apply_live_with_stability<D>(
        inputs: LivePreApplyInputs<'_, D>,
        managed_stability: &HashMap<ResourceId, ManagedBindingStability>,
    ) -> Self {
        let mut bindings = Self::build_managed_core(
            inputs.managed,
            inputs.managed_current,
            inputs.remote_bindings,
            ManagedBindingKnowledge::Planned(managed_stability),
        );
        bindings.layer_data_source_bindings(inputs.data_source_values);
        bindings.layer_live_compositions(inputs.compositions);
        bindings.layer_wait_aliases(inputs.wait_aliases);
        bindings
    }

    /// Shared managed + remote-bindings layering used by both the
    /// pre-apply constructor and the legacy entries during the
    /// migration window. Wait-aliases are layered separately by the
    /// caller after data sources / compositions so a wait whose target is
    /// a data source or composition still snapshots the resolved attrs.
    fn build_managed_core<S, D>(
        managed: &[Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >],
        managed_current: &HashMap<ResourceId, PlanInputCurrent>,
        remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
        managed_knowledge: ManagedBindingKnowledge<'_>,
    ) -> Self {
        Self::build_managed_core_from_iter(
            managed.iter(),
            managed_current,
            remote_bindings,
            managed_knowledge,
        )
    }

    fn build_managed_core_from_iter<'a, S: 'a, D: 'a>(
        managed: impl IntoIterator<
            Item = &'a Resource<
                S,
                crate::resource::NoPlaceholder,
                crate::resource::AbsoluteBindingAddress,
                D,
            >,
        >,
        managed_current: &HashMap<ResourceId, PlanInputCurrent>,
        remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
        managed_knowledge: ManagedBindingKnowledge<'_>,
    ) -> Self {
        let mut by_name: HashMap<String, ResolvedBinding> = HashMap::new();

        for resource in managed {
            let Some(binding_name) = resource.binding.as_ref() else {
                continue;
            };
            let mut merged = resource
                .resolved_attributes()
                .into_iter()
                .map(|(key, value)| (key, value.to_snapshot()))
                .collect::<BTreeMap<_, _>>();
            let definitive_attributes: HashSet<String> = merged.keys().cloned().collect();
            let (changed_attributes, refreshable_attributes) = match managed_knowledge
                .get(&resource.id)
            {
                Some(ManagedBindingStability::Updating {
                    changed_attributes,
                    refreshable_attributes,
                }) => (changed_attributes.clone(), refreshable_attributes.clone()),
                None
                | Some(
                    ManagedBindingStability::NoPlannedEffect | ManagedBindingStability::Unavailable,
                ) => (HashSet::new(), HashSet::new()),
            };
            let mut completeness = BindingCompleteness::Incomplete;
            let mut removed_sensitive_attributes = HashSet::new();
            let attribute_modes = managed_current
                .get(&resource.id)
                .map(|current| current.attribute_modes().clone())
                .unwrap_or_default();
            if let Some(current) = managed_current.get(&resource.id) {
                match current.current() {
                    crate::resource::Current::Absent(_absent) => {}
                    crate::resource::Current::Present(present) => {
                        completeness = managed_knowledge.completeness(&resource.id);
                        for (k, v) in &present.state().attributes {
                            if changed_attributes.contains(k) && !definitive_attributes.contains(k)
                            {
                                // The update removes this authored key. Do
                                // not resurrect its refreshed prior value.
                                if crate::value::contains_secret(v) {
                                    removed_sensitive_attributes.insert(k.clone());
                                }
                                continue;
                            }
                            merged.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                    }
                    crate::resource::Current::CreateInFlight(_pending) => {}
                    crate::resource::Current::CreateOutcomeUnknown(_unknown) => {}
                    crate::resource::Current::MissingIdentifier(unidentified) => {
                        for (k, v) in &unidentified.state().attributes {
                            merged.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                    }
                }
            }
            by_name.insert(
                binding_name.to_string(),
                ResolvedBinding {
                    attributes: merged,
                    source: BindingValueSource::Managed,
                    completeness,
                    definitive_attributes,
                    changed_attributes,
                    refreshable_attributes,
                    removed_sensitive_attributes,
                    recorded: BTreeMap::new(),
                    attribute_modes,
                },
            );
        }

        let mut bindings = Self { by_name };
        bindings.layer_remote_bindings(remote_bindings);
        bindings
    }

    fn layer_remote_bindings(
        &mut self,
        remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
    ) {
        for (remote_binding, remote_attrs) in remote_bindings {
            self.by_name.insert(
                remote_binding.clone(),
                ResolvedBinding {
                    attributes: remote_attrs
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_snapshot()))
                        .collect(),
                    source: BindingValueSource::Upstream,
                    completeness: BindingCompleteness::Complete,
                    definitive_attributes: HashSet::new(),
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            );
        }
    }

    /// Layer wait aliases on the view. Extracted from
    /// `pre_apply` so `pre_apply` can sequence the
    /// layering (managed → data sources → compositions → wait aliases)
    /// without duplicating the alias logic.
    fn layer_wait_aliases(&mut self, wait_aliases: &[WaitAliasSpec]) {
        for spec in wait_aliases {
            self.layer_wait_alias(spec.binding.as_str(), &spec.target);
        }
    }

    fn layer_wait_alias(&mut self, binding: &str, target: &AbsoluteBindingAddress) {
        let Some(target_entry) = self.by_name.get(target.as_str()).cloned() else {
            return;
        };
        self.by_name.insert(
            binding.to_owned(),
            ResolvedBinding {
                source: BindingValueSource::WaitAlias {
                    target: target.clone(),
                    source: Box::new(target_entry.source),
                },
                ..target_entry
            },
        );
    }

    /// Typed post-apply layering (#3176): add composition
    /// bindings onto an existing view.
    ///
    /// **Scope:** post-apply increment layering (carina#3248). The
    /// canonical caller is `state_writeback.rs`, which re-resolves
    /// compositions against post-apply state via
    /// `resolve_live_composition_refs_post_apply` and then layers them on top
    /// of the pre-apply binding view for export resolution. Pre-apply
    /// call sites must use [`ResolvedBindings::pre_apply`] instead —
    /// that constructor lays compositions in once at the start and makes
    /// "forgot compositions" a compile error.
    ///
    /// **Ordering contract**: must be called *after* the managed-side
    /// bindings have been constructed, so any composition whose
    /// attributes contain a `ResourceRef` to a managed sibling
    /// resolves against the up-to-date managed view. The caller is
    /// responsible for that ordering; the function itself just
    /// appends.
    ///
    /// Unlike `pre_apply`, this entry does **not** merge
    /// `managed_current`: compositions have no provider-side state to
    /// merge. The composition's own attribute map (as authored, after
    /// `resolve_live_composition_refs_post_apply` materialised any refs) is
    /// recorded verbatim.
    ///
    /// Same-name collisions favour the composition entry (it is inserted
    /// last) — consistent with the design-doc rule that the
    /// post-apply view is layered *on top of* the pre-apply view.
    ///
    /// Returns `Result<(), String>` to match the design-doc signature;
    /// today the only failure mode (an ordering-precondition check)
    /// is left to the caller, so this currently always returns
    /// `Ok(())`. The Result shape lets future validation (e.g. a
    /// hard error on a same-name collision when the post-apply layer
    /// expects to merge rather than overwrite) be added without
    /// breaking the signature.
    pub fn layer_live_compositions_post_apply(
        &mut self,
        compositions: &[LiveComposition],
    ) -> Result<(), String> {
        self.layer_live_compositions(compositions);
        Ok(())
    }

    pub fn layer_saved_compositions_post_apply(
        &mut self,
        compositions: &[SavedComposition<crate::resource::NoPlaceholder>],
    ) -> Result<(), String> {
        self.layer_saved_compositions(compositions);
        Ok(())
    }

    fn layer_live_compositions(&mut self, compositions: &[LiveComposition]) {
        self.layer_composition_views(compositions.iter().map(CompositionRuntimeRef::Live));
    }

    fn layer_saved_compositions(
        &mut self,
        compositions: &[SavedComposition<crate::resource::NoPlaceholder>],
    ) {
        self.layer_composition_views(compositions.iter().map(CompositionRuntimeRef::Saved));
    }

    fn layer_composition_views<'a>(
        &mut self,
        compositions: impl IntoIterator<Item = CompositionRuntimeRef<'a>>,
    ) {
        for composition in compositions {
            let Some(binding_name) = composition.binding() else {
                continue;
            };
            let value_attrs: indexmap::IndexMap<String, crate::resource::Value> = composition
                .attributes()
                .map(|(name, value)| (name.clone(), value))
                .collect();
            let definitive_attributes = value_attrs.keys().cloned().collect();
            self.by_name.insert(
                binding_name.to_string(),
                ResolvedBinding {
                    attributes: value_attrs
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_snapshot()))
                        .collect(),
                    source: BindingValueSource::Composition,
                    completeness: BindingCompleteness::Complete,
                    definitive_attributes,
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            );
        }
    }

    /// Layer data-source bindings onto the view. carina#3181: a
    /// `let x = read aws.iam.user { ... }` binding is addressable by a
    /// `ResourceRef` (`x.user_id`), and an `exports { y = x.user_id }`
    /// must see the data source's resolved attribute map. Data sources
    /// are a distinct typestate from managed resources, so they are
    /// layered in explicitly rather than collapsed into the managed
    /// slice.
    ///
    /// # State merging (carina#3252)
    ///
    /// Each data-source binding carries two layers, in this order:
    ///
    /// 1. `DataSource.attributes` — the parsed DSL attributes (input
    ///    filters like `path_prefix` / `name_regex`). Resource type identity
    ///    lives on `DataSource.id`, outside the provider-facing map.
    /// 2. `state.attributes` in the data source's `DataSourceValue::Read`
    ///    outcome — the provider result: `arns`, `user_id`, `account_id`, etc.
    ///    Populated by `read_data_source_with_retry` (apply path) or
    ///    `resolve_data_source_refs_for_refresh` (plan path). Without
    ///    this layer the read attributes are missing from the binding
    ///    entirely; a downstream `ResourceRef` like
    ///    `admin_access_roles.arns` resolves to nothing and the
    ///    executor's `assert_known_attribute` rejects it with the
    ///    misleading "add a `wait` block" message that does not apply
    ///    to data sources.
    ///
    /// Layer 2 wins on key collision — same direction as
    /// `record_applied` (post-apply, provider value is truth), but
    /// gated on `state.exists`; managed state uses its typed `Current`
    /// variant for the equivalent decision (an absent row must not contribute
    /// attributes). `record_applied` itself has no such
    /// gate because its caller only fires it on a successful apply
    /// result. The merge direction deliberately diverges from
    /// [`Self::build_managed_core`] (which is DSL-wins because the
    /// managed-resource DSL attributes *are* the user-authored desired
    /// state): a data source has no desired-state authoring, only a
    /// filter input and a provider-returned result, so the provider's
    /// value is the source of truth. The two layers don't typically
    /// share keys anyway (inputs are filters, outputs are produced
    /// values).
    ///
    /// The shared structural pattern with [`Self::build_managed_core`]
    /// is that *both* merge their provider-read value into the binding —
    /// the carina#3252 gap was a data-source binding that dropped state
    /// entirely. The merge-direction divergence above is intentional.
    ///
    /// **Scope:** the only documented caller is
    /// [`ResolvedBindings::pre_apply`]. The function is `pub(crate)`
    /// so a new call site cannot recreate the carina#3252 gap by bypassing
    /// the total [`DataSourceValues`] collection.
    pub(crate) fn layer_data_source_bindings<S: Clone, D: Clone>(
        &mut self,
        data_source_values: &DataSourceValues<S, D>,
    ) {
        for (d, value) in data_source_values.iter() {
            let Some(binding_name) = d.binding.as_ref() else {
                continue;
            };
            let mut merged = d
                .attributes
                .iter()
                .map(|(key, value)| (key.clone(), value.to_snapshot()))
                .collect::<BTreeMap<_, _>>();
            let definitive_attributes = merged.keys().cloned().collect();
            let mut completeness = BindingCompleteness::Incomplete;
            match value {
                DataSourceValue::Read(state) => {
                    // A completed not-found read contributes no attributes,
                    // but its missing outputs are still definitive absence.
                    completeness = BindingCompleteness::Complete;
                    if state.exists {
                        for (k, v) in &state.attributes {
                            merged.insert(k.clone(), v.clone());
                        }
                    }
                }
                DataSourceValue::DeferredToApply(_) | DataSourceValue::BlockedByPlanError => {}
            }
            self.by_name.insert(
                binding_name.to_string(),
                ResolvedBinding {
                    attributes: merged,
                    source: BindingValueSource::DataSource,
                    completeness,
                    definitive_attributes,
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            );
        }
    }

    fn layer_unread_data_source_bindings(&mut self, data_sources: &[crate::resource::DataSource]) {
        for data_source in data_sources {
            let Some(binding_name) = data_source.binding.as_ref() else {
                continue;
            };
            let attributes = data_source
                .attributes
                .iter()
                .map(|(key, value)| (key.clone(), value.to_snapshot()))
                .collect::<BTreeMap<_, _>>();
            let definitive_attributes = attributes.keys().cloned().collect();
            self.by_name.insert(
                binding_name.to_string(),
                ResolvedBinding {
                    attributes,
                    source: BindingValueSource::DataSource,
                    completeness: BindingCompleteness::Incomplete,
                    definitive_attributes,
                    changed_attributes: HashSet::new(),
                    refreshable_attributes: HashSet::new(),
                    removed_sensitive_attributes: HashSet::new(),
                    recorded: BTreeMap::new(),
                    attribute_modes: ManagedAttributeModes::default(),
                },
            );
        }
    }

    /// Apply the final plan's managed-resource effects to an existing binding
    /// view. This is the authoritative post-diff refinement used by export
    /// checks and apply scheduling; it also includes cascade-generated updates
    /// that a pre-expansion differ projection cannot know about.
    pub fn apply_plan_stability<S, D>(
        &mut self,
        managed: &[Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >],
        managed_current: &HashMap<ResourceId, PlanInputCurrent>,
        plan: &crate::plan::Plan<S>,
        schemas: &crate::schema::SchemaRegistry,
    ) {
        let stability = managed_binding_stability_from_plan(managed, plan, schemas);
        for resource in managed {
            let Some(binding_name) = resource.binding.as_ref() else {
                continue;
            };
            let Some(binding) = self.by_name.get_mut(binding_name.as_str()) else {
                continue;
            };
            match stability.get(&resource.id) {
                None | Some(ManagedBindingStability::NoPlannedEffect) => {
                    binding.changed_attributes.clear();
                    binding.refreshable_attributes.clear();
                    binding.removed_sensitive_attributes.clear();
                    if managed_current.get(&resource.id).is_some_and(|current| {
                        matches!(current.current(), crate::resource::Current::Present(_))
                    }) {
                        binding.completeness = BindingCompleteness::Complete;
                    }
                }
                Some(ManagedBindingStability::Updating {
                    changed_attributes,
                    refreshable_attributes,
                }) => {
                    binding.completeness = BindingCompleteness::Complete;
                    binding.changed_attributes = changed_attributes.clone();
                    binding.refreshable_attributes = refreshable_attributes.clone();
                    let desired = resource.resolved_attributes();
                    binding.definitive_attributes = desired.keys().cloned().collect();
                    binding.removed_sensitive_attributes.clear();
                    #[allow(clippy::iter_over_hash_type)]
                    // keyed rebuild: distinct changed keys update independent attributes and memberships
                    for attribute in changed_attributes {
                        if let Some(value) = desired.get(attribute) {
                            binding
                                .attributes
                                .insert(attribute.clone(), value.to_snapshot());
                        } else {
                            if binding
                                .attributes
                                .get(attribute)
                                .is_some_and(crate::value::contains_secret)
                            {
                                binding
                                    .removed_sensitive_attributes
                                    .insert(attribute.clone());
                            }
                            binding.attributes.remove(attribute);
                        }
                    }
                }
                Some(stability @ ManagedBindingStability::Unavailable) => {
                    binding.completeness =
                        if managed_current.get(&resource.id).is_some_and(|current| {
                            matches!(current.current(), crate::resource::Current::Present(_))
                        }) {
                            stability.binding_completeness()
                        } else {
                            BindingCompleteness::Incomplete
                        };
                    binding.changed_attributes.clear();
                    binding.refreshable_attributes.clear();
                    binding.removed_sensitive_attributes.clear();
                }
            }
        }

        // Create-first admission can replace a reconciled prefix name with a
        // pending new generation. Refine only those keys; all other binding
        // attributes keep the usual plan view, including observed outputs.
        for effect in plan.effects() {
            let crate::effect::Effect::Create(resource) = effect else {
                continue;
            };
            if !stability.contains_key(&resource.id) {
                continue;
            }
            let Some(binding_name) = resource.binding.as_ref() else {
                continue;
            };
            let Some(binding) = self.by_name.get_mut(binding_name.as_str()) else {
                continue;
            };
            for key in resource.prefixes.keys() {
                if let Some(value) = resource.get_attr(key) {
                    binding.attributes.insert(key.clone(), value.to_snapshot());
                    binding.definitive_attributes.insert(key.clone());
                }
            }
        }

        self.refresh_managed_wait_aliases();
    }

    fn refresh_managed_wait_aliases(&mut self) {
        // Alias snapshots must receive the same final plan evidence as their
        // managed targets. Process inner aliases before aliases of aliases.
        let mut aliases = self
            .by_name
            .iter()
            .filter_map(|(name, binding)| {
                let BindingValueSource::WaitAlias { target, .. } = &binding.source else {
                    return None;
                };
                binding
                    .source
                    .managed_alias_depth()
                    .map(|depth| (depth, name.clone(), target.clone()))
            })
            .collect::<Vec<_>>();
        aliases.sort_by_key(|(depth, _, _)| *depth);
        for (_, binding, target) in aliases {
            self.layer_wait_alias(&binding, &target);
        }
    }

    pub fn access_miss_policy_for_value(&self, value: &Value) -> crate::resource::AccessMissPolicy {
        let mut definitive = true;
        value.visit_resource_refs(&mut |path, _usage| {
            definitive &= path
                .binding_key()
                .lookup_by_name(&self.by_name)
                .is_some_and(|binding| {
                    binding.attribute_key_snapshot_is_known(&path.attribute_key())
                        && !path.attribute_key().is_in(&binding.refreshable_attributes)
                });
        });
        value.visit_binding_refs(&mut |name| {
            definitive &= name.lookup_by_name(&self.by_name).is_some_and(|binding| {
                binding.completeness.all_attributes_known()
                    && binding.refreshable_attributes.is_empty()
            });
        });
        if definitive {
            crate::resource::AccessMissPolicy::Error
        } else {
            crate::resource::AccessMissPolicy::Defer
        }
    }

    pub(crate) fn reference_was_withheld(&self, path: &AccessPath) -> bool {
        self.by_name
            .get(path.binding())
            .and_then(|binding| binding.recorded.get(path.attribute()))
            .is_some_and(|protection| protection.protects_reference(path.segments()))
    }

    /// Set a binding directly to the given attribute map and source.
    /// Replaces any existing entry with the same name.
    ///
    /// Used by call sites that already hold a fully-resolved attribute
    /// map and don't need the `record_applied` state-merge path — for
    /// example, post-apply state writeback that hydrates bindings
    /// straight out of `StateFile.resources[].attributes`.
    ///
    /// The name is `set` rather than `insert` to avoid sounding like
    /// `HashMap::insert` (which returns the previous value); this method
    /// is fire-and-forget.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set(
        &mut self,
        name: &str,
        attrs: impl IntoIterator<Item = (String, Value)>,
        source: BindingValueSource,
    ) {
        let completeness = match source {
            BindingValueSource::Upstream => BindingCompleteness::Complete,
            BindingValueSource::Managed
            | BindingValueSource::DataSource
            | BindingValueSource::Composition
            | BindingValueSource::WaitAlias { .. } => BindingCompleteness::Incomplete,
        };
        self.set_with_completeness(name, attrs, source, completeness);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_with_completeness(
        &mut self,
        name: &str,
        attrs: impl IntoIterator<Item = (String, Value)>,
        source: BindingValueSource,
        completeness: BindingCompleteness,
    ) {
        self.set_values_with_completeness(name, attrs, source, completeness);
    }

    pub(crate) fn install_upstream(
        &mut self,
        remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
    ) {
        for (binding, exports) in remote_bindings {
            self.set_values_with_completeness(
                binding,
                (**exports).clone(),
                BindingValueSource::Upstream,
                BindingCompleteness::Complete,
            );
        }
    }

    pub(crate) fn set_values_with_completeness(
        &mut self,
        name: &str,
        attrs: impl IntoIterator<Item = (String, Value)>,
        source: BindingValueSource,
        completeness: BindingCompleteness,
    ) {
        self.set_historical_with_completeness(
            name,
            attrs
                .into_iter()
                .map(|(key, value)| (key, value.to_snapshot()))
                .collect(),
            source,
            completeness,
        );
    }

    /// Install historical binding evidence. Resolution selects an attribute
    /// before the snapshot-to-value conversion, so unrelated hashes stay opaque.
    pub(crate) fn set_historical_with_completeness(
        &mut self,
        name: &str,
        attrs: BTreeMap<String, crate::resource::SnapshotValue>,
        source: BindingValueSource,
        completeness: BindingCompleteness,
    ) {
        let definitive_attributes = attrs.keys().cloned().collect();
        self.by_name.insert(
            name.to_string(),
            ResolvedBinding {
                attributes: attrs,
                source,
                completeness,
                definitive_attributes,
                changed_attributes: HashSet::new(),
                refreshable_attributes: HashSet::new(),
                removed_sensitive_attributes: HashSet::new(),
                recorded: BTreeMap::new(),
                attribute_modes: ManagedAttributeModes::default(),
            },
        );
    }

    /// Project this resolved view into the [`IterableBindings`] a
    /// deferred-for expansion consumes.
    ///
    /// Every entry's merged attribute map (local DSL ⊕ refreshed state,
    /// with upstream and wait-alias entries already folded in by
    /// [`Self::pre_apply`]) is exposed under its binding
    /// name. This is the *only* same-config-aware constructor of
    /// `IterableBindings`: a deferred-for iterable resolves against the
    /// exact post-refresh view every non-loop `ResourceRef` resolves
    /// against (carina#3132 — one resolution timing, no upstream-only
    /// carve-out). The projection borrows the already-built merged view; no
    /// per-call clone or second join exists.
    pub fn project_iterable_bindings(&self) -> IterableBindings<'_> {
        IterableBindings {
            bindings: std::borrow::Cow::Borrowed(self),
        }
    }
}

pub fn managed_binding_stability_from_plan<S, D>(
    managed: &[Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >],
    plan: &crate::plan::Plan<S>,
    schemas: &crate::schema::SchemaRegistry,
) -> HashMap<ResourceId, ManagedBindingStability> {
    use crate::effect::Effect;
    use crate::schema::SchemaKind;

    let managed_ids: HashSet<&ResourceId> = managed.iter().map(|resource| &resource.id).collect();
    let mut result: HashMap<ResourceId, ManagedBindingStability> = managed
        .iter()
        .map(|resource| {
            (
                resource.id.clone(),
                ManagedBindingStability::NoPlannedEffect,
            )
        })
        .collect();
    for effect in plan.effects() {
        match effect {
            Effect::Update {
                to,
                changed_attributes,
                ..
            } if managed_ids.contains(&to.id) => {
                let changed_attributes = changed_attributes.iter().cloned().collect();
                let refreshable_attributes = schemas
                    .get(&to.id.provider, &to.id.resource_type, SchemaKind::Resource)
                    .map(|schema| schema.schema().as_schema().read_only_attributes())
                    .unwrap_or_default()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                result.insert(
                    to.id.clone(),
                    ManagedBindingStability::Updating {
                        changed_attributes,
                        refreshable_attributes,
                    },
                );
            }
            Effect::Create(resource) if managed_ids.contains(&resource.id) => {
                result.insert(resource.id.clone(), ManagedBindingStability::Unavailable);
            }
            Effect::ResumeCreate { resource, .. } if managed_ids.contains(&resource.id) => {
                result.insert(resource.id.clone(), ManagedBindingStability::Unavailable);
            }
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => {}
        }
    }
    result
}

/// The set of every binding a deferred-for iterable may legally
/// reference: same-config `let` resources (post-refresh), `upstream_state`
/// data, and `wait` aliases — all merged.
///
/// Exists as a distinct newtype, rather than a bare
/// `BTreeMap<String, BTreeMap<String, Value>>`, so the input to
/// [`File::expand_deferred_for_expressions`] *names* its contract. Before
/// carina#3132 the expander took the raw map and the only caller passed
/// the upstream-only `remote_bindings`; a same-config `let cert`'s
/// refreshed `domain_validation_options` was therefore never in scope and
/// the loop stayed deferred forever. Routing construction through
/// [`ResolvedBindings::project_iterable_bindings`] (the merged view) —
/// or the explicitly-named [`Self::from_upstream_only`] for the
/// upstream-only unit tests — makes "iterable resolved against the wrong
/// map" unrepresentable.
#[derive(Debug, Clone)]
pub struct IterableBindings<'a> {
    bindings: std::borrow::Cow<'a, ResolvedBindings>,
}

impl Default for IterableBindings<'_> {
    fn default() -> Self {
        Self {
            bindings: std::borrow::Cow::Owned(ResolvedBindings::default()),
        }
    }
}

impl<'a> IterableBindings<'a> {
    /// Construct from an upstream-only binding map.
    ///
    /// Named to make the upstream-only nature explicit at the call site:
    /// the runtime plan/apply paths must use
    /// [`ResolvedBindings::project_iterable_bindings`] so same-config
    /// `let` reads are in scope. This constructor exists for the
    /// carina-core parser tests that exercise the `upstream_state`
    /// iterable path with hand-built bindings.
    pub fn from_upstream_only(
        remote_bindings: crate::upstream_exports::AdmittedRemoteBindings,
    ) -> Self {
        Self {
            bindings: std::borrow::Cow::Owned(ResolvedBindings {
                by_name: remote_bindings
                    .into_iter()
                    .map(|(name, attributes)| {
                        (
                            name,
                            ResolvedBinding {
                                attributes: attributes
                                    .iter()
                                    .map(|(key, value)| (key.clone(), value.to_snapshot()))
                                    .collect(),
                                source: BindingValueSource::Upstream,
                                completeness: BindingCompleteness::Complete,
                                definitive_attributes: HashSet::new(),
                                changed_attributes: HashSet::new(),
                                refreshable_attributes: HashSet::new(),
                                removed_sensitive_attributes: HashSet::new(),
                                recorded: BTreeMap::new(),
                                attribute_modes: ManagedAttributeModes::default(),
                            },
                        )
                    })
                    .collect(),
            }),
        }
    }

    /// Resolve a binding's attribute map (the iterable's source).
    pub fn get(&self, binding: &str) -> Option<&BTreeMap<String, crate::resource::SnapshotValue>> {
        self.bindings.get(binding)
    }

    /// Provenance of the iterable container. Expansion uses this to retain
    /// missing local desired-side fields while treating loaded upstream data
    /// as final.
    pub fn source(&self, binding: &str) -> Option<&BindingValueSource> {
        self.bindings.source(binding)
    }

    pub fn knowledge_context(
        &self,
    ) -> crate::resource::knowledge::KnowledgeContext<
        '_,
        crate::resource::NoPlaceholder,
        AbsoluteBindingAddress,
        crate::resource::knowledge::Plan,
    > {
        crate::resource::knowledge::KnowledgeContext::plan(self.bindings.as_ref())
    }

    /// Resolve a complete deferred iterable through the same three-state
    /// evaluator used by ordinary resource attributes.
    pub fn resolve_value(
        &self,
        value: &Value,
        context: &crate::parser::ProviderContext,
    ) -> Result<crate::resolver::ValueResolution, crate::resolver::ResolutionError> {
        crate::resolver::project_deferred_ref_value_status(value, self.bindings.as_ref(), context)
    }

    /// Missing selections may be treated as final only when every binding
    /// reachable from the iterable is complete.
    pub fn access_miss_policy(&self, value: &Value) -> crate::resource::AccessMissPolicy {
        self.bindings.as_ref().access_miss_policy_for_value(value)
    }
}

#[cfg(test)]
mod tests {
    static TEST_OWNER: std::sync::LazyLock<crate::parser::SchemaTypeOwner> =
        std::sync::LazyLock::new(|| crate::parser::SchemaTypeOwner::Provider("test".into()));

    use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};
    #[test]
    fn round11_declared_widening_checks_identity_bound_containment() {
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::ParsedFile::default();
        let schemas = SchemaRegistry::new();
        let bindings = BindingIndex::from_parsed(&parsed, &schemas, &context);
        for id in ["aws.iam.Role.Arn", "aws.Arn"] {
            let wide = AttributeType::refined_string(
                Some(TypeIdentity::from_dotted(id)),
                None,
                Some((Some(1), Some(2048))),
                None,
            );
            let exact = TypeExpr::SchemaType {
                owned: crate::parser::ResolvedSchemaType::from_schema_declaration("test", &wide)
                    .unwrap(),
            };
            let source = ResolvedRefType::new(wide, BTreeMap::new())
                .with_value_declaration(&exact, &bindings)
                .unwrap();
            let narrow = AttributeType::refined_string(
                Some(TypeIdentity::from_dotted("aws.Arn")),
                None,
                Some((Some(1), Some(10))),
                None,
            );
            let sink = TypeInSchema::schemaless(&narrow).with_authority(
                &context.custom_types,
                crate::schema::SinkAuthority::Owner(&TEST_OWNER),
            );
            assert!(
                matches!(
                    source.assignment_to_sink(sink, &bindings),
                    DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(_))
                ),
                "{id} identity bounds cannot widen into 1..=10"
            );
        }
        for id in ["aws.Count", "aws.service.Counter.Count"] {
            let wide = AttributeType::refined_int(
                Some(TypeIdentity::from_dotted(id)),
                Some((Some(0), Some(2048))),
            );
            let exact = TypeExpr::SchemaType {
                owned: crate::parser::ResolvedSchemaType::from_schema_declaration("test", &wide)
                    .unwrap(),
            };
            let source = ResolvedRefType::new(wide, BTreeMap::new())
                .with_value_declaration(&exact, &bindings)
                .unwrap();
            let narrow = AttributeType::refined_int(
                Some(TypeIdentity::from_dotted("aws.Count")),
                Some((Some(0), Some(10))),
            );
            let sink = TypeInSchema::schemaless(&narrow).with_authority(
                &context.custom_types,
                crate::schema::SinkAuthority::Owner(&TEST_OWNER),
            );
            assert!(
                matches!(
                    source.assignment_to_sink(sink, &bindings),
                    DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(_))
                ),
                "{id} identity ranges cannot widen into 0..=10"
            );
        }
    }

    #[test]
    fn inferred_evidence_mismatch_keeps_constraints_after_the_declaration_passes() {
        let identity = TypeIdentity::from_dotted("aws.iam.Role.Name");
        let wide = AttributeType::refined_string(
            Some(identity.clone()),
            None,
            Some((Some(1), Some(128))),
            None,
        );
        let narrow =
            AttributeType::refined_string(Some(identity), None, Some((Some(8), Some(64))), None);
        let source = ResolvedRefType::with_declared_type(
            ResolvedTypeConstraint::new(narrow.clone(), BTreeMap::new()),
            Some(ResolvedRefType::new(wide, BTreeMap::new())),
        );
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::ParsedFile::default();
        let schemas = SchemaRegistry::new();
        let bindings = BindingIndex::from_parsed(&parsed, &schemas, &context);
        let sink = TypeInSchema::schemaless(&narrow).with_authority(
            &context.custom_types,
            crate::schema::SinkAuthority::Owner(&TEST_OWNER),
        );
        let RefTypeAssignabilityError::Mismatch(mismatch) =
            source.is_assignable_to_sink(sink, &bindings).unwrap_err()
        else {
            panic!("evidence must fail the sink after the declaration passes")
        };
        assert_eq!(
            mismatch.expected_type_name(),
            "aws.iam.Role.Name (length 8..=64)"
        );
        assert_eq!(
            mismatch.actual_type_name(),
            "aws.iam.Role.Name (length 1..=128)"
        );
        assert_eq!(mismatch.declared_type_name(), Some("aws.iam.Role.Name"));
    }

    #[test]
    fn inferred_evidence_mismatch_keeps_constraints_after_the_declaration_passes_disjoint() {
        let identity = TypeIdentity::from_dotted("aws.iam.Role.Name");
        let wide = AttributeType::refined_string(
            Some(identity.clone()),
            None,
            Some((Some(100), Some(128))),
            None,
        );
        let narrow =
            AttributeType::refined_string(Some(identity), None, Some((Some(8), Some(64))), None);
        let source = ResolvedRefType::with_declared_type(
            ResolvedTypeConstraint::new(narrow.clone(), BTreeMap::new()),
            Some(ResolvedRefType::new(wide, BTreeMap::new())),
        );
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::ParsedFile::default();
        let schemas = SchemaRegistry::new();
        let bindings = BindingIndex::from_parsed(&parsed, &schemas, &context);
        let sink = TypeInSchema::schemaless(&narrow).with_authority(
            &context.custom_types,
            crate::schema::SinkAuthority::Owner(&TEST_OWNER),
        );
        let RefTypeAssignabilityError::Mismatch(mismatch) =
            source.is_assignable_to_sink(sink, &bindings).unwrap_err()
        else {
            panic!("evidence must fail the sink after the declaration passes")
        };
        assert_eq!(
            mismatch.expected_type_name(),
            "aws.iam.Role.Name (length 8..=64)"
        );
        assert_eq!(
            mismatch.actual_type_name(),
            "aws.iam.Role.Name (length 100..=128)"
        );
        assert_eq!(mismatch.declared_type_name(), Some("aws.iam.Role.Name"));
    }

    #[test]
    fn review_declared_source_mismatch_preserves_both_constraint_names() {
        let identity = TypeIdentity::from_dotted("aws.iam.Role.Name");
        let wide = AttributeType::refined_string(
            Some(identity.clone()),
            None,
            Some((Some(1), Some(128))),
            None,
        );
        let narrow =
            AttributeType::refined_string(Some(identity), None, Some((Some(8), Some(64))), None);
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::ParsedFile::default();
        let schemas = SchemaRegistry::new();
        let bindings = BindingIndex::from_parsed(&parsed, &schemas, &context);
        let exact = TypeExpr::SchemaType {
            owned: crate::parser::ResolvedSchemaType::from_schema_declaration("test", &wide)
                .unwrap(),
        };
        let source = ResolvedRefType::new(wide, BTreeMap::new())
            .with_value_declaration(&exact, &bindings)
            .unwrap();
        let sink = TypeInSchema::schemaless(&narrow).with_authority(
            &context.custom_types,
            crate::schema::SinkAuthority::Owner(&TEST_OWNER),
        );
        let DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(mismatch)) =
            source.assignment_to_sink(sink, &bindings)
        else {
            panic!("declaration must fail assignment")
        };
        assert_eq!(
            mismatch.actual_type_name(),
            "aws.iam.Role.Name (length 1..=128)"
        );
        assert_eq!(
            mismatch.expected_type_name(),
            "aws.iam.Role.Name (length 8..=64)"
        );
    }

    #[test]
    fn review_declared_source_mismatch_preserves_both_constraint_names_disjoint() {
        let identity = TypeIdentity::from_dotted("aws.iam.Role.Name");
        let wide = AttributeType::refined_string(
            Some(identity.clone()),
            None,
            Some((Some(100), Some(128))),
            None,
        );
        let narrow =
            AttributeType::refined_string(Some(identity), None, Some((Some(8), Some(64))), None);
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::ParsedFile::default();
        let schemas = SchemaRegistry::new();
        let bindings = BindingIndex::from_parsed(&parsed, &schemas, &context);
        let exact = TypeExpr::SchemaType {
            owned: crate::parser::ResolvedSchemaType::from_schema_declaration("test", &wide)
                .unwrap(),
        };
        let source = ResolvedRefType::new(wide, BTreeMap::new())
            .with_value_declaration(&exact, &bindings)
            .unwrap();
        let sink = TypeInSchema::schemaless(&narrow).with_authority(
            &context.custom_types,
            crate::schema::SinkAuthority::Owner(&TEST_OWNER),
        );
        let DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(mismatch)) =
            source.assignment_to_sink(sink, &bindings)
        else {
            panic!("declaration must fail assignment")
        };
        assert_eq!(
            mismatch.actual_type_name(),
            "aws.iam.Role.Name (length 100..=128)"
        );
        assert_eq!(
            mismatch.expected_type_name(),
            "aws.iam.Role.Name (length 8..=64)"
        );
    }

    #[test]
    fn declaration_mismatch_in_unloaded_session_reports_only_the_mismatch() {
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let terminal = crate::validation::deferred_types::TypeCheckSession::run(
            &context,
            |session| {
                let parsed = crate::parser::ParsedFile::default();
                let schemas = SchemaRegistry::new();
                let signatures = crate::module_resolver::ResolvedModuleSignatures::default();
                let index = BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(
                &parsed, &schemas, None, &signatures, session,
            );
                let source = ResolvedRefType::new(
                    AttributeType::refined_string(
                        Some(TypeIdentity::bare("Source")),
                        None,
                        None,
                        None,
                    ),
                    BTreeMap::new(),
                )
                .with_value_declaration(&TypeExpr::Int, &index)
                .unwrap();
                let sink = AttributeType::refined_string(
                    Some(TypeIdentity::bare("Sink")),
                    None,
                    None,
                    None,
                );
                source.assignment_to_sink(
                    TypeInSchema::schemaless(&sink).with_authority(
                        &session.catalog().custom_types,
                        crate::schema::SinkAuthority::Owner(&TEST_OWNER),
                    ),
                    &index,
                )
            },
        );
        let mut deferred = Vec::new();
        let result = terminal.publish(&mut deferred);
        assert!(
            matches!(result, DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(ref mismatch)) if mismatch.actual_type_name() == "Int")
        );
        assert_eq!(
            1 + deferred.len(),
            1,
            "only the declaration mismatch should be diagnosed: {deferred:?}"
        );
    }

    #[test]
    fn original_mismatch_does_not_record_an_incoming_boundary_deferral() {
        // Both leaves are identified: rule 7 must still reject 1..20 -> 1..10
        // even though original identity-less refinements are no longer rechecked.
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let terminal = crate::validation::deferred_types::TypeCheckSession::run(
            &context,
            |session| {
                let parsed = crate::parser::ParsedFile::default();
                let schemas = SchemaRegistry::new();
                let signatures = crate::module_resolver::ResolvedModuleSignatures::default();
                let index = BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(
                &parsed, &schemas, None, &signatures, session,
            );
                let declaration = crate::parser::parse_type_expr_str("Declared", &context).unwrap();
                let source = ResolvedRefType::new(
                    AttributeType::refined_string(
                        Some(TypeIdentity::bare("Sink")),
                        None,
                        Some((Some(1), Some(20))),
                        None,
                    ),
                    BTreeMap::new(),
                )
                .with_value_declaration(&declaration, &index)
                .unwrap();
                let sink = AttributeType::refined_string(
                    Some(TypeIdentity::bare("Sink")),
                    None,
                    Some((Some(1), Some(10))),
                    None,
                );
                source.assignment_to_sink(
                    TypeInSchema::schemaless(&sink).with_authority(
                        &session.catalog().custom_types,
                        crate::schema::SinkAuthority::Owner(&TEST_OWNER),
                    ),
                    &index,
                )
            },
        );
        let mut deferred = Vec::new();
        let result = terminal.publish(&mut deferred);
        assert!(matches!(
            result,
            DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(_))
        ));
        assert_eq!(
            deferred.len(),
            1,
            "only declaration-to-sink evidence should be deferred: {deferred:?}"
        );
    }

    #[test]
    fn original_mismatch_does_not_record_an_incoming_boundary_deferral_disjoint() {
        // Both leaves are identified: disjoint bounds must reject 20..30 -> 1..10
        // even though original identity-less refinements are no longer rechecked.
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let terminal = crate::validation::deferred_types::TypeCheckSession::run(
            &context,
            |session| {
                let parsed = crate::parser::ParsedFile::default();
                let schemas = SchemaRegistry::new();
                let signatures = crate::module_resolver::ResolvedModuleSignatures::default();
                let index = BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(
                &parsed, &schemas, None, &signatures, session,
            );
                let declaration = crate::parser::parse_type_expr_str("Declared", &context).unwrap();
                let source = ResolvedRefType::new(
                    AttributeType::refined_string(
                        Some(TypeIdentity::bare("Sink")),
                        None,
                        Some((Some(20), Some(30))),
                        None,
                    ),
                    BTreeMap::new(),
                )
                .with_value_declaration(&declaration, &index)
                .unwrap();
                let sink = AttributeType::refined_string(
                    Some(TypeIdentity::bare("Sink")),
                    None,
                    Some((Some(1), Some(10))),
                    None,
                );
                source.assignment_to_sink(
                    TypeInSchema::schemaless(&sink).with_authority(
                        &session.catalog().custom_types,
                        crate::schema::SinkAuthority::Owner(&TEST_OWNER),
                    ),
                    &index,
                )
            },
        );
        let mut deferred = Vec::new();
        let result = terminal.publish(&mut deferred);
        assert!(matches!(
            result,
            DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(_))
        ));
        assert_eq!(
            deferred.len(),
            1,
            "only declaration-to-sink evidence should be deferred: {deferred:?}"
        );
    }

    #[test]
    fn value_declaration_resolves_the_catalog_scalar_kind_before_lifting() {
        let declaration = crate::parser::parse_type_expr_str(
            "Count",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let parsed = crate::parser::ParsedFile::default();
        let schemas = SchemaRegistry::new();
        let provider_context = crate::parser::ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                    "test",
                    crate::schema::TypeIdentity::bare("Count"),
                    crate::schema::RefinedScalarKind::Int,
                )]),
                Box::new(|_, _| Ok(())),
            ),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        };
        let index = BindingIndex::from_parsed(&parsed, &schemas, &provider_context);
        let source = ResolvedRefType::new(AttributeType::int(), BTreeMap::new())
            .with_value_declaration(&declaration, &index)
            .unwrap();
        assert!(
            matches!(
                source.assignment_to_sink(
                    (TypeInSchema::schemaless(&AttributeType::int())).with_authority(
                        crate::schema::assignment_catalog_without_edges_for_test(),
                        crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                    ),
                    &index
                ),
                DeclaredValueAssignment::Assignable
            ),
            "the declaration must resolve to an Int before it becomes authoritative"
        );
        assert!(matches!(
            source.assignment_to_sink(
                (TypeInSchema::schemaless(&AttributeType::string())).with_authority(
                    crate::schema::assignment_catalog_without_edges_for_test(),
                    crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                ),
                &index
            ),
            DeclaredValueAssignment::Rejected(RefTypeAssignabilityError::Mismatch(_))
        ));
    }

    #[test]
    fn binding_assignment_requires_loaded_evidence_or_explicitly_allows_unchecked() {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                let declaration = crate::parser::parse_type_expr_str(
                    "Count",
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .unwrap();
                let source = crate::validation::lift_type_expr(&declaration).unwrap();
                let sink = AttributeType::int();
                let parsed = crate::parser::ParsedFile::default();
                let schemas = SchemaRegistry::new();
                let loaded = crate::parser::ProviderContext {
                    custom_types: crate::parser::ProviderCustomTypes::loaded(
                        HashSet::new(),
                        Box::new(|_, _| Ok(())),
                    ),
                    ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
                };
                let strict = BindingIndex::from_parsed(&parsed, &schemas, &loaded);
                let signatures = crate::module_resolver::ResolvedModuleSignatures::default();
                let bootstrap = BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(&parsed, &schemas, None, &signatures, session);
                assert_eq!(
                    strict.check_type_assignment(
                        TypeInSchema::schemaless(&source),
                        (TypeInSchema::schemaless(&sink)).with_authority(
                            crate::schema::assignment_catalog_without_edges_for_test(),
                            crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                        )
                    ),
                    Err(crate::parser::CustomTypeValidationError::ProvidersNotLoaded)
                );
                assert_eq!(
                    bootstrap.check_type_assignment(
                        TypeInSchema::schemaless(&source),
                        (TypeInSchema::schemaless(&sink)).with_authority(
                            crate::schema::assignment_catalog_without_edges_for_test(),
                            crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                        )
                    ),
                    Ok(true)
                );
            },
        )
    }

    #[test]
    fn value_declaration_source_keeps_legacy_handle_values_inferred() {
        use crate::parser::{ResourceTypePath, TypeExpr};

        let parsed = crate::parser::ParsedFile::default();
        let schemas = SchemaRegistry::new();
        let index = BindingIndex::from_parsed(
            &parsed,
            &schemas,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        let handle = TypeExpr::Ref(ResourceTypePath::new("aws", "ec2.Vpc"));
        for declaration in [
            handle.clone(),
            TypeExpr::List(Box::new(handle.clone())),
            TypeExpr::Map(Box::new(handle.clone())),
            TypeExpr::Struct {
                fields: vec![("value".to_string(), handle.clone())],
            },
            TypeExpr::Union(vec![TypeExpr::String, handle]),
        ] {
            assert!(
                super::ResolvedRefType::new(AttributeType::int(), BTreeMap::new())
                    .with_value_declaration(&declaration, &index)
                    .is_none(),
                "a legacy handle annotation must not erase substituted value evidence: {declaration:?}",
            );
        }
        assert!(
            super::ResolvedRefType::new(AttributeType::string(), BTreeMap::new())
                .with_value_declaration(&TypeExpr::String, &index)
                .is_some()
        );
    }

    use super::*;
    use crate::parser::{
        ArgumentParameter, RelativeBindingName, ResourceTypePath, TypeExpr, UntilPredicateAst,
        UpstreamState, WaitBinding, parse,
    };
    use crate::resource::{
        AuthoredAccessPath as AccessPath, AuthoredCompositionCall, AuthoredCompositionCallPath,
        AuthoredConcreteValue as ConcreteValue, AuthoredLiveComposition,
        AuthoredLiveCompositionAttribute as LiveCompositionAttribute,
        AuthoredLiveCompositionSignature as LiveCompositionSignature, AuthoredValue as Value,
    };
    use crate::schema::{CompiledAttributeType as AttributeType, TypeIdentity, TypeInSchema};

    fn consumer_type(type_expr: TypeExpr) -> crate::static_type::ConsumerStaticType {
        crate::validation::resolve_consumer_static_type_for_signature(
            &type_expr,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
    }

    fn consumer_inferred_type(type_expr: TypeExpr) -> crate::static_type::ConsumerInferredType {
        match consumer_type(type_expr) {
            crate::static_type::StaticType::Known(resolved) => resolved.into(),
            crate::static_type::StaticType::Unchecked(reason) => {
                panic!("inferred fixture type must resolve: {reason:?}")
            }
        }
    }

    fn vpc_schema<R: crate::schema::PatternForm>() -> crate::schema::PatternResourceSchema<R> {
        PatternResourceSchema::new("ec2.Vpc")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional("cidr_block", PatternAttributeType::string())
                    .build(),
            )
    }

    fn registry_with_vpc() -> SchemaRegistry {
        let mut r = SchemaRegistry::new();
        r.insert(
            "aws",
            (vpc_schema())
                .validate()
                .expect("schema fixture must be valid"),
        );
        r
    }

    fn composition(binding: &'static str) -> AuthoredLiveComposition {
        AuthoredLiveComposition {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", binding,
            )),
            signature: LiveCompositionSignature {
                arguments: indexmap::IndexMap::new(),
                attributes: indexmap::indexmap! {
                    "target_group_arn".to_string() => LiveCompositionAttribute::from_value(
                        crate::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                            "arn:example".into(),
                        ))).unwrap(),
                        None,
                    ),
                },
                pending_constraints: Vec::new(),
            },
            binding: Some(RelativeBindingName::new(binding)),
            dependency_bindings: Default::default(),
            module_name: "test_module".to_string(),
            instance: binding.to_string(),
            call_path: AuthoredCompositionCallPath::direct(AuthoredCompositionCall {
                id: crate::parser::ModuleCallId::test_dummy_in(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
                ),
                module_name: "test_module".to_string(),
                binding: Some(RelativeBindingName::new(binding)),
                instance: binding.to_string(),
                module_source: None,
                module_directory: None,
                loop_origin: None,
            }),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        }
    }

    #[test]
    fn build_indexes_named_let_binding() {
        let src = r#"
let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = registry_with_vpc();

        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        let entry = index.get("vpc").expect("vpc binding present");
        let BindingTarget::Schema(schema) = entry.target else {
            panic!("managed binding must carry a schema target");
        };
        assert_eq!(schema.resource_type, "ec2.Vpc");
        assert!(index.is_declared("vpc"));
        assert_eq!(index.len(), 1);
    }

    /// carina#3181 PR C: `read` (data-source) bindings must appear in the
    /// `BindingIndex` — `from_parsed` walks the typed `data_sources`
    /// slice, not just managed `resources`.
    #[test]
    fn build_indexes_data_source_binding() {
        let src = r#"
let existing = read aws.ec2.Vpc {
    name = "v"
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "aws",
            (vpc_schema().as_data_source())
                .validate()
                .expect("schema fixture must be valid"),
        );

        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        let entry = index
            .get("existing")
            .expect("data-source binding present in index");
        let BindingTarget::Schema(schema) = entry.target else {
            panic!("data-source binding must carry a schema target");
        };
        assert_eq!(schema.resource_type, "ec2.Vpc");
        assert!(index.is_declared("existing"));
    }

    #[test]
    fn build_indexes_composition_but_excludes_it_from_schema_projection() {
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.compositions.push(composition("instance"));

        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let entry = index
            .get("instance")
            .expect("composition binding must have a typed BindingIndex entry");
        let BindingTarget::LiveComposition(indexed) = entry.target else {
            panic!("composition binding must carry a composition target");
        };
        assert!(std::ptr::eq(indexed, &parsed.compositions[0]));
        assert!(index.is_declared("instance"));
        assert!(
            !index.schemas_by_name().contains_key("instance"),
            "schema-only projection must exclude composition entries",
        );
    }

    #[test]
    fn pre_expansion_module_call_binding_exposes_declared_attribute_types() {
        let parsed = parse(
            "let m = use { source = './m' }\nlet x = m {}\n",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("module-call fixture must parse");
        let signatures = HashMap::from([(
            "m".to_string(),
            crate::module_resolver::ResolvedModuleSignature {
                arguments: Vec::new(),
                attributes: indexmap::indexmap! {
                    "count".to_string() => Some(consumer_type(TypeExpr::Int)),
                    "name".to_string() => Some(consumer_type(TypeExpr::String)),
                },
                requires: Vec::new(),
            },
        )]);
        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed_with_module_signatures(
            &parsed,
            &registry,
            &signatures,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let RefType::Typed(count) = index.ref_type(&AccessPath::new("x", "count")) else {
            panic!("module output must be typed before composition expansion");
        };
        assert_eq!(count.display_type_name(), "Int");
        assert!(
            count
                .is_assignable_to_sink(
                    (TypeInSchema::schemaless(&AttributeType::int())).with_authority(
                        crate::schema::assignment_catalog_without_edges_for_test(),
                        crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                    ),
                    &index
                )
                .is_ok()
        );
        assert!(
            count
                .is_assignable_to_sink(
                    (TypeInSchema::schemaless(&AttributeType::string())).with_authority(
                        crate::schema::assignment_catalog_without_edges_for_test(),
                        crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                    ),
                    &index
                )
                .is_err()
        );

        assert!(matches!(
            index.ref_type(&AccessPath::new("x", "missing")),
            RefType::UnknownAttribute(RefTypeError::UnknownAttribute { .. })
        ));
        assert!(
            !index.schemas_by_name().contains_key("x"),
            "module signatures are typed surfaces, not provider schemas",
        );
    }

    #[test]
    fn wait_binding_aliases_composition_target() {
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.compositions.push(composition("instance"));
        parsed.wait_bindings.push(WaitBinding {
            binding: RelativeBindingName::from("ready"),
            target: RelativeBindingName::from("instance"),
            until_raw: "instance.target_group_arn == 'ready'".to_string(),
            until_predicate: UntilPredicateAst {
                root: RelativeBindingName::new("instance"),
                attribute_segments: vec!["target_group_arn".to_string()],
                rhs: serde_json::from_value(serde_json::json!({"String": "'ready'"})).unwrap(),
            },
            timeout_secs: None,
            depends_on: Default::default(),
            line: 1,
            declaration: Default::default(),
        });

        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let entry = index
            .get("ready")
            .expect("wait binding must alias a composition BindingTarget");
        let BindingTarget::LiveComposition(indexed) = entry.target else {
            panic!("wait binding must preserve the composition target arm");
        };
        assert!(std::ptr::eq(indexed, &parsed.compositions[0]));
        assert!(!index.schemas_by_name().contains_key("ready"));
    }

    #[test]
    fn build_skips_anonymous_resources() {
        // No `let` binding — anonymous resources never appear in the index
        // because they cannot be referenced by name.
        let src = r#"
aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = registry_with_vpc();

        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(index.is_empty());
    }

    #[test]
    fn build_skips_bindings_with_unknown_schema() {
        // The Vpc binding exists but its schema is not registered. Callers
        // (validation / LSP) raise a separate "unknown resource type"
        // diagnostic, so `get` returns None — but `contains_name` still
        // says yes, so a "unknown binding" diagnostic is not double-fired
        // on top of the "unknown resource type" one.
        let src = r#"
let vpc = aws.ec2.Vpc {
    name = "v"
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = SchemaRegistry::new();

        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(index.get("vpc").is_none());
        assert!(
            index.is_declared("vpc"),
            "binding declared in source must show up in `known_names`",
        );
    }

    #[test]
    fn build_records_wait_binding_name_when_target_schema_is_unknown() {
        let src = r#"
let cert = aws.acm.Certificate {
    name = "cert"
}

let cert_issued = wait cert {
    until = cert.status == "issued"
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = SchemaRegistry::new();

        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(index.get("cert").is_none());
        assert!(index.get("cert_issued").is_none());
        assert!(index.is_declared("cert"));
        assert!(
            index.is_declared("cert_issued"),
            "wait binding declared in source must show up in `known_names`",
        );
    }

    #[test]
    fn build_includes_only_named_top_level_bindings_not_for_body_templates() {
        // For-body template resources never carry a `binding`, so they
        // must not appear in the index — the iter walks all resources
        // (top-level and for-body) for parity with `iter_all_resources`,
        // but the binding filter weeds out the unnamed ones.
        let src = r#"
let net = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}

for _, n in some_iterable {
    aws.ec2.Vpc {
        name = n
        cidr_block = "10.0.0.0/16"
    }
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = registry_with_vpc();

        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(index.get("net").is_some(), "named let binding indexed");
        assert!(
            !index.is_declared("n"),
            "for-body iteration variable is not a binding the index should know about",
        );
        // For-body templates carry parser-synthesised internal bindings
        // (used for address derivation) — those names never surfaced in
        // the pre-#2231 validation map and `BindingIndex::from_parsed`
        // preserves that contract by walking top-level only.
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn schemas_by_name_returns_borrowed_schemas() {
        let src = r#"
let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = registry_with_vpc();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let by_name = index.schemas_by_name();
        let schema = by_name.get("vpc").expect("vpc projection present");
        assert_eq!(schema.resource_type, "ec2.Vpc");
        // The projection borrows the schema held by the matching target.
        let BindingTarget::Schema(indexed) = index.get("vpc").unwrap().target else {
            panic!("managed binding must carry a schema target");
        };
        assert!(std::ptr::eq(*schema, indexed));
    }

    #[test]
    fn get_returns_none_for_unknown_name() {
        let src = r#"
let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#;
        let parsed = parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = registry_with_vpc();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );
        assert!(index.get("missing").is_none());
    }

    #[test]
    fn ref_type_infers_unannotated_forwarded_composition_attribute() {
        let mut parsed = parse(
            r#"
let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let mut output = composition("instance");
        output.signature.attributes.insert(
            "cidr".to_string(),
            LiveCompositionAttribute::from_value(
                crate::resource::PublicValue::admit(Value::resource_ref(
                    "vpc".to_string(),
                    "cidr_block",
                    vec![],
                ))
                .unwrap(),
                None,
            ),
        );
        parsed.compositions.push(output);
        let registry = registry_with_vpc();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let RefType::Typed(resolved) = index.ref_type(&AccessPath::new("instance", "cidr")) else {
            panic!("forwarded composition attribute must inherit its source type");
        };
        assert_eq!(resolved.display_type_name(), "String");
    }

    #[test]
    fn ref_type_infers_forwarded_composition_attribute_with_unnameable_declaration() {
        let mut parsed = parse(
            r#"
let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let mut output = composition("instance");
        output.signature.attributes.insert(
            "cidr".to_string(),
            LiveCompositionAttribute::from_value_with_static_type(
                crate::resource::PublicValue::admit(Value::resource_ref(
                    "vpc".to_string(),
                    "cidr_block",
                    vec![],
                ))
                .unwrap(),
                Some(crate::validation::resolve_consumer_static_type(
                    &TypeExpr::DottedUnresolved(ResourceTypePath::new("some", "unnameable.Type")),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )),
            ),
        );
        parsed.compositions.push(output);
        let registry = registry_with_vpc();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let RefType::Typed(resolved) = index.ref_type(&AccessPath::new("instance", "cidr")) else {
            panic!("plain forwarded alias must inherit its source type");
        };
        assert_eq!(resolved.display_type_name(), "String");
    }

    #[derive(Clone)]
    struct ChainType {
        name: &'static str,
        attr: crate::schema::AttributeType,
        declaration: Option<TypeExpr>,
    }

    fn composition_chain_type_universe() -> Vec<ChainType> {
        let string = crate::schema::AttributeType::string();
        let bool_ = crate::schema::AttributeType::bool();
        let vpc_id = crate::schema::AttributeType::refined_string(
            Some(TypeIdentity::from_schema_type("aws", "ec2.Vpc", "Id")),
            None,
            None,
            None,
        );
        let security_group_id = crate::schema::AttributeType::refined_string(
            Some(TypeIdentity::from_schema_type(
                "aws",
                "ec2.SecurityGroup",
                "Id",
            )),
            None,
            None,
            None,
        );

        vec![
            ChainType {
                name: "String",
                attr: string.clone(),
                declaration: Some(TypeExpr::String),
            },
            ChainType {
                name: "Bool",
                attr: bool_.clone(),
                declaration: Some(TypeExpr::Bool),
            },
            ChainType {
                name: "String(pattern=alpha)",
                attr: crate::schema::AttributeType::refined_string(
                    None,
                    Some(crate::schema::PatternSpec::new(
                        "^[a-z]+$".to_string(),
                        crate::schema::PatternMatch::Full,
                    )),
                    None,
                    None,
                ),
                declaration: None,
            },
            ChainType {
                name: "String(pattern=digits)",
                attr: crate::schema::AttributeType::refined_string(
                    None,
                    Some(crate::schema::PatternSpec::new(
                        "^[0-9]+$".to_string(),
                        crate::schema::PatternMatch::Full,
                    )),
                    None,
                    None,
                ),
                declaration: None,
            },
            ChainType {
                name: "String(length=..1024)",
                attr: crate::schema::AttributeType::refined_string(
                    None,
                    None,
                    Some((None, Some(1024))),
                    None,
                ),
                declaration: None,
            },
            ChainType {
                name: "aws.ec2.Vpc.Id",
                attr: vpc_id.clone(),
                declaration: Some(TypeExpr::SchemaType {
                    owned: crate::parser::OwnedTypeIdentity::provider(
                        "aws",
                        crate::schema::TypeIdentity::from_schema_type("aws", "ec2.Vpc", "Id"),
                        crate::schema::RefinedScalarKind::String,
                    )
                    .unbounded_witness_for_test(),
                }),
            },
            ChainType {
                name: "aws.ec2.SecurityGroup.Id",
                attr: security_group_id.clone(),
                declaration: Some(TypeExpr::SchemaType {
                    owned: crate::parser::OwnedTypeIdentity::provider(
                        "aws",
                        crate::schema::TypeIdentity::from_schema_type(
                            "aws",
                            "ec2.SecurityGroup",
                            "Id",
                        ),
                        crate::schema::RefinedScalarKind::String,
                    )
                    .unbounded_witness_for_test(),
                }),
            },
            ChainType {
                name: "List<String>",
                attr: crate::schema::AttributeType::list(string.clone()),
                declaration: Some(TypeExpr::List(Box::new(TypeExpr::String))),
            },
            ChainType {
                name: "List<String(pattern=alpha)>",
                attr: crate::schema::AttributeType::list(
                    crate::schema::AttributeType::refined_string(
                        None,
                        Some(crate::schema::PatternSpec::new(
                            "^[a-z]+$".to_string(),
                            crate::schema::PatternMatch::Full,
                        )),
                        None,
                        None,
                    ),
                ),
                declaration: None,
            },
            ChainType {
                name: "Map<String>",
                attr: crate::schema::AttributeType::map(string.clone()),
                declaration: Some(TypeExpr::Map(Box::new(TypeExpr::String))),
            },
            ChainType {
                name: "Union<String | Bool>",
                attr: crate::schema::AttributeType::union(vec![string, bool_]),
                declaration: Some(TypeExpr::Union(vec![TypeExpr::String, TypeExpr::Bool])),
            },
        ]
    }

    /// A composition declaration is a contract, not a cast. For every actual
    /// source A, liftable declared boundary B, and sink C in this finite
    /// universe, the checker may accept A ->(declared B)-> C only when both
    /// A -> C and B -> C hold in the directional relation.
    #[test]
    fn composition_attribute_chain_requires_declared_and_inferred_types() {
        let universe = composition_chain_type_universe();
        let compiled = crate::schema::ValidatedConfigSchema::validate(
            universe
                .iter()
                .map(|ty| (ty.name.to_string(), ty.attr.clone()))
                .collect(),
        )
        .unwrap();

        for actual in &universe {
            for declared in &universe {
                let Some(declaration) = &declared.declaration else {
                    continue;
                };
                let mut parsed = parse(
                    "let source = test.source.Node { }",
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("source fixture must parse");
                let mut middle = composition("middle");
                middle.signature.attributes.clear();
                middle.signature.attributes.insert(
                    "value".to_string(),
                    LiveCompositionAttribute::from_value(
                        crate::resource::PublicValue::admit(Value::resource_ref(
                            "source".to_string(),
                            "value",
                            vec![],
                        ))
                        .unwrap(),
                        Some(consumer_type(declaration.clone())),
                    ),
                );
                parsed.compositions.push(middle);

                let mut registry = SchemaRegistry::new();
                for named in &universe {
                    if let Some(TypeExpr::SchemaType { owned }) = &named.declaration {
                        registry.insert(
                            owned.provider_names().next().unwrap(),
                            PatternResourceSchema::new(named.name)
                                .attribute(
                                    PatternAttributeSchema::optional("value", named.attr.clone())
                                        .build(),
                                )
                                .validate()
                                .unwrap(),
                        );
                    }
                }
                registry.insert(
                    "test",
                    (PatternResourceSchema::new("source.Node").attribute(
                        PatternAttributeSchema::optional("value", actual.attr.clone()).build(),
                    ))
                    .validate()
                    .expect("schema fixture must be valid"),
                );
                let index = BindingIndex::from_parsed(
                    &parsed,
                    &registry,
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                );
                let RefType::Typed(chain) = index.ref_type(&AccessPath::new("middle", "value"))
                else {
                    panic!(
                        "composition chain must be typed: {} ->(declared {})",
                        actual.name, declared.name,
                    );
                };

                for sink in &universe {
                    let accepted = chain
                        .is_assignable_to_sink(
                            (TypeInSchema::schemaless(&compiled.parts()[sink.name]))
                                .with_authority(
                                    crate::schema::assignment_catalog_without_edges_for_test(),
                                    crate::schema::SinkAuthority::Owner(&TEST_OWNER),
                                ),
                            &index,
                        )
                        .is_ok();
                    let actual_accepts = TypeInSchema::schemaless(&compiled.parts()[actual.name])
                        .is_assignable_to(
                            (TypeInSchema::schemaless(&compiled.parts()[sink.name]))
                                .with_authority(
                                    crate::schema::assignment_catalog_without_edges_for_test(),
                                    crate::schema::SinkAuthority::Owner(&TEST_OWNER),
                                ),
                        );
                    let declared_accepts =
                        TypeInSchema::schemaless(&compiled.parts()[declared.name])
                            .is_assignable_to(
                                (TypeInSchema::schemaless(&compiled.parts()[sink.name]))
                                    .with_authority(
                                        crate::schema::assignment_catalog_without_edges_for_test(),
                                        crate::schema::SinkAuthority::Owner(&TEST_OWNER),
                                    ),
                            );
                    assert!(
                        !accepted || (actual_accepts && declared_accepts),
                        "checker accepted {} ->(declared {})→ {}, but direct constraints were actual={} declared={}",
                        actual.name,
                        declared.name,
                        sink.name,
                        actual_accepts,
                        declared_accepts,
                    );
                }
            }
        }
    }

    #[test]
    fn ref_type_resolves_bare_and_struct_field_module_arguments() {
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.arguments.extend([
            ArgumentParameter {
                name: "name".to_string(),
                static_type: TypeExpr::String,
                default: None,
                description: None,
                validations: Vec::new(),
            },
            ArgumentParameter {
                name: "cfg".to_string(),
                static_type: TypeExpr::Struct {
                    fields: vec![("enabled".to_string(), TypeExpr::Bool)],
                },
                default: None,
                description: None,
                validations: Vec::new(),
            },
        ]);
        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let name_binding = RelativeBindingName::new("name");
        let RefType::Typed(name) = index.ref_type(&name_binding) else {
            panic!("bare module argument must resolve to its declared type");
        };
        assert_eq!(name.display_type_name(), "String");

        let RefType::Typed(enabled) = index.ref_type(&AccessPath::new("cfg", "enabled")) else {
            panic!("field access into a struct argument must narrow its declared type");
        };
        assert_eq!(enabled.display_type_name(), "Bool");
    }

    #[test]
    fn ref_type_lifts_resource_handle_argument_and_enforces_boundary_matrix() {
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.arguments.push(ArgumentParameter {
            name: "vpc".to_string(),
            static_type: TypeExpr::Ref(ResourceTypePath::new("aws", "ec2.Vpc")),
            default: None,
            description: None,
            validations: Vec::new(),
        });
        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let vpc_binding = RelativeBindingName::new("vpc");
        let RefType::Typed(vpc) = index.ref_type(&vpc_binding) else {
            panic!("Ref-typed module argument must resolve to a resource handle");
        };
        let same = crate::validation::lift_type_expr(&TypeExpr::Ref(ResourceTypePath::new(
            "aws", "ec2.Vpc",
        )))
        .expect("Ref must be liftable");
        let different = crate::validation::lift_type_expr(&TypeExpr::Ref(ResourceTypePath::new(
            "aws",
            "ec2.Subnet",
        )))
        .expect("Ref must be liftable");
        let literal_union = crate::validation::lift_type_expr(&TypeExpr::Union(vec![
            TypeExpr::StringLiteral("dev".to_string()),
            TypeExpr::StringLiteral("prod".to_string()),
        ]))
        .expect("literal union must be liftable");

        assert!(
            vpc.is_assignable_to_sink(
                (TypeInSchema::schemaless(&same)).with_authority(
                    crate::schema::assignment_catalog_without_edges_for_test(),
                    crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                ),
                &index
            )
            .is_ok(),
            "a matching resource handle must satisfy the boundary"
        );
        for rejected in [
            AttributeType::string(),
            AttributeType::int(),
            different.into_attribute_type(),
            literal_union.into_attribute_type(),
        ] {
            assert!(
                vpc.is_assignable_to_sink(
                    (TypeInSchema::schemaless(&rejected)).with_authority(
                        crate::schema::assignment_catalog_without_edges_for_test(),
                        crate::schema::SinkAuthority::Owner(&TEST_OWNER)
                    ),
                    &index
                )
                .is_err(),
                "resource handles must not flow into value or different-handle sinks"
            );
        }
    }

    #[test]
    fn ref_type_classifies_bootstrap_dotted_module_argument_as_managed_handle() {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                let mut parsed = parse(
                    "",
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("parse");
                let resource_type = ResourceTypePath::new("aws", "ec2.Vpc");
                parsed.arguments.push(ArgumentParameter {
                    name: "vpc".to_string(),
                    static_type: TypeExpr::DottedUnresolved(resource_type.clone()),
                    default: None,
                    description: None,
                    validations: Vec::new(),
                });
                let registry = registry_with_vpc();
                let signatures = crate::module_resolver::ResolvedModuleSignatures::default();
                let index = BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(&parsed, &registry, None, &signatures, session);

                let RefType::Typed(vpc) = index.ref_type(&RelativeBindingName::new("vpc")) else {
                    panic!("a dotted module argument naming a managed schema must be a handle");
                };
                assert_eq!(vpc.resource_handle_type(), Some(resource_type));
            },
        );
    }

    #[test]
    fn ref_type_lifts_bare_resource_binding_as_a_handle() {
        let parsed = parse(
            r#"
let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        let registry = registry_with_vpc();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let vpc_binding = RelativeBindingName::new("vpc");
        let RefType::Typed(vpc) = index.ref_type(&vpc_binding) else {
            panic!("a bare resource binding must resolve to its resource-handle type");
        };
        assert_eq!(vpc.display_type_name(), "aws.ec2.Vpc");
    }

    #[test]
    fn ref_type_resolves_upstream_export_and_reports_missing_export() {
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.upstream_states.push(UpstreamState {
            binding: RelativeBindingName::new("up"),
            source: "../upstream".into(),
        });
        let exports = HashMap::from([(
            RelativeBindingName::new("up"),
            HashMap::from([(
                "vpc".to_string(),
                crate::upstream_exports::UpstreamExportEntry {
                    static_type: crate::upstream_exports::UpstreamExportType::Static(
                        crate::static_type::ConsumerExportStaticType::Declared(consumer_type(
                            TypeExpr::SchemaType {
                                owned: crate::parser::OwnedTypeIdentity::provider(
                                    "aws",
                                    crate::schema::TypeIdentity::from_schema_type(
                                        "aws", "ec2.Vpc", "Id",
                                    ),
                                    crate::schema::RefinedScalarKind::String,
                                )
                                .unbounded_witness_for_test(),
                            },
                        )),
                    ),
                    value: None,
                },
            )]),
        )]);
        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed_with_upstream_exports(
            &parsed,
            &registry,
            &exports,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        let RefType::Typed(vpc) = index.ref_type(&AccessPath::new("up", "vpc")) else {
            panic!("annotated upstream export must resolve to its declared type");
        };
        assert_eq!(vpc.display_type_name(), "aws.ec2.Vpc.Id");

        assert!(matches!(
            index.ref_type(&AccessPath::new("up", "missing")),
            RefType::UnknownAttribute(RefTypeError::UnknownUpstreamExport {
                binding,
                export,
                ..
            }) if binding == "up" && export == "missing"
        ));
    }

    #[test]
    fn ref_type_leaves_inferred_but_unannotated_upstream_export_unchecked() {
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.upstream_states.push(UpstreamState {
            binding: RelativeBindingName::new("up"),
            source: "../upstream".into(),
        });
        let exports = HashMap::from([(
            RelativeBindingName::new("up"),
            HashMap::from([(
                "opaque".to_string(),
                crate::upstream_exports::UpstreamExportEntry {
                    static_type: crate::upstream_exports::UpstreamExportType::Static(
                        crate::static_type::ConsumerExportStaticType::Inferred(
                            consumer_inferred_type(TypeExpr::String),
                        ),
                    ),
                    value: None,
                },
            )]),
        )]);
        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed_with_upstream_exports(
            &parsed,
            &registry,
            &exports,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        assert!(matches!(
            index.ref_type(&AccessPath::new("up", "opaque")),
            RefType::Unchecked
        ));
    }

    #[test]
    fn ref_type_leaves_unloadable_upstream_binding_unchecked() {
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.upstream_states.push(UpstreamState {
            binding: RelativeBindingName::new("up"),
            source: "../missing".into(),
        });
        let exports = HashMap::new();
        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed_with_upstream_exports(
            &parsed,
            &registry,
            &exports,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        assert!(matches!(
            index.ref_type(&AccessPath::new("up", "anything")),
            RefType::Unchecked
        ));
    }

    #[test]
    fn ref_type_forwarded_composition_cycle_is_unchecked() {
        let make_forwarder = |binding: &'static str, target: &str| AuthoredLiveComposition {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", binding,
            )),
            signature: LiveCompositionSignature {
                arguments: indexmap::IndexMap::new(),
                attributes: indexmap::indexmap! {
                    "out".to_string() => LiveCompositionAttribute::from_value(
                        crate::resource::PublicValue::admit(Value::resource_ref(target.to_string(), "out", vec![])).unwrap(),
                        None,
                    ),
                },
                pending_constraints: Vec::new(),
            },
            binding: Some(RelativeBindingName::new(binding)),
            dependency_bindings: Default::default(),
            module_name: "cycle".to_string(),
            instance: binding.to_string(),
            call_path: AuthoredCompositionCallPath::direct(AuthoredCompositionCall {
                id: crate::parser::ModuleCallId::test_dummy_in(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
                ),
                module_name: "cycle".to_string(),
                binding: Some(RelativeBindingName::new(binding)),
                instance: binding.to_string(),
                module_source: None,
                module_directory: None,
                loop_origin: None,
            }),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        };
        let mut parsed = parse(
            "",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse");
        parsed.compositions.push(make_forwarder("a", "b"));
        parsed.compositions.push(make_forwarder("b", "a"));
        let registry = SchemaRegistry::new();
        let index = BindingIndex::from_parsed(
            &parsed,
            &registry,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        );

        assert!(matches!(
            index.ref_type(&AccessPath::new("a", "out")),
            RefType::Unchecked
        ));
    }
}

#[cfg(test)]
mod resolved_bindings_tests {
    use super::*;
    use crate::data_source_value::{DataSourceValue, DataSourceValues};
    use crate::resource::{
        ApplyTimeUnknown, ExpandedConcreteValue as ConcreteValue, ExpandedDataSource as DataSource,
        ExpandedDeferredValue as DeferredValue, ExpandedResource as Resource,
        ExpandedValue as Value, PartialReadMarker, PendingReRead, ResourceId, RootScope, State,
    };
    use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};
    fn secret_preserving(attributes: &HashMap<String, Value>) -> SecretPreservingAttributes {
        SecretPreservingAttributes::from_provider_values(attributes, attributes)
    }

    #[test]
    fn wait_snapshot_carries_alias_and_target_provenance() {
        for source in [
            BindingValueSource::Managed,
            BindingValueSource::DataSource,
            BindingValueSource::Composition,
            BindingValueSource::Upstream,
        ] {
            for alias_present in [false, true] {
                let mut bindings = ResolvedBindings::default();
                bindings.set_with_completeness(
                    "target",
                    HashMap::new(),
                    source.clone(),
                    BindingCompleteness::Complete,
                );
                if alias_present {
                    bindings.layer_wait_aliases(&[WaitAliasSpec {
                        binding: absolute_binding("ready"),
                        target: absolute_binding("target"),
                    }]);
                }
                let expected = BindingValueSource::WaitAlias {
                    target: absolute_binding("target"),
                    source: Box::new(source.clone()),
                };
                let state = State::existing(
                    ResourceId::with_identity("test.resource", "target"),
                    HashMap::<String, Value>::new(),
                );
                let mut bindings = crate::binding_index::ExecutionBindings::for_test(bindings);
                bindings
                    .record_wait(
                        "ready",
                        &absolute_binding("target"),
                        &state,
                        &crate::schema::SchemaRegistry::new(),
                    )
                    .unwrap();
                assert_eq!(bindings.source("ready"), Some(&expected));
            }
        }
    }

    #[test]
    fn record_applied_keeps_explicit_data_source_origin_without_prior_binding() {
        let mut bindings = ExecutionBindings::for_test(ResolvedBindings::default());
        let state = State::existing(
            ResourceId::with_identity("test.Lookup", "query"),
            HashMap::<String, Value>::new(),
        );
        bindings.record_observation(
            Some("query"),
            &secret_preserving(&HashMap::new()),
            &state,
            BindingCompleteness::Complete,
            BindingValueSource::DataSource,
            None,
        );
        assert_eq!(
            bindings.source("query"),
            Some(&BindingValueSource::DataSource)
        );
        let reference = Value::root_resource_ref("query", "result", vec![]);
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                crate::assert_differ_eq!(
                    crate::resolver::resolve_required_ref_value(&reference, &bindings, session),
                    Ok(reference.clone()),
                );
            },
        );
    }

    #[test]
    fn after_apply_bindings_mask_local_authored_secret_leaves() {
        use crate::schema::{
            PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
        };
        fn provider_plain(value: &Value) -> Value {
            match value {
                Value::Deferred(DeferredValue::Secret(payload)) => {
                    provider_plain(payload.value().plaintext_for_test())
                }
                Value::Concrete(ConcreteValue::Map(fields)) => Value::Concrete(ConcreteValue::Map(
                    fields
                        .iter()
                        .map(|(key, value)| (key.clone(), provider_plain(value)))
                        .collect(),
                )),
                Value::Concrete(ConcreteValue::List(items)) => Value::Concrete(
                    ConcreteValue::List(items.iter().map(provider_plain).collect()),
                ),
                _ => value.clone(),
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let token = directory.path().file_name().unwrap().to_os_string();
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::new([(
            "BINDING_MASK_TOKEN".into(),
            token,
        )]));
        std::fs::write(
            directory.path().join("main.crn"),
            r#"let top = mock.Widget {
  name = "top"
  comment = secret(env("BINDING_MASK_TOKEN"))
  tags = { private = secret(env("BINDING_MASK_TOKEN")) public = "visible" }
  rules = [{ action = secret(env("BINDING_MASK_TOKEN")) public = "visible" }]
}
let source = mock.Widget { name = "source" }
let component = use { source = "./component" }
let local = component { value = env("BINDING_MASK_TOKEN") }
let children = for x in source.values {
  mock.Widget { name = "child-${x}" comment = secret(x) }
}
"#,
        )
        .unwrap();
        std::fs::create_dir(directory.path().join("component")).unwrap();
        std::fs::write(
            directory.path().join("component/main.crn"),
            r#"arguments { value: String }
let item = mock.Widget { name = "local" comment = secret(value) }
"#,
        )
        .unwrap();
        let string = PatternAttributeType::string;
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            PatternResourceSchema::new("Widget")
                .attribute(PatternAttributeSchema::required("name", string()).build())
                .attribute(PatternAttributeSchema::optional("comment", string()).build())
                .attribute(
                    PatternAttributeSchema::optional("tags", PatternAttributeType::map(string()))
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "rules",
                        PatternAttributeType::list(PatternAttributeType::struct_(
                            "Rule",
                            vec![
                                PatternStructField::required("action", string()).build(),
                                PatternStructField::required("public", string()).build(),
                            ],
                        )),
                    )
                    .build(),
                )
                .attribute(
                    PatternAttributeSchema::provider_populated(
                        "values",
                        PatternAttributeType::list(string()),
                    )
                    .build(),
                )
                .validate()
                .unwrap(),
        );
        let root = crate::paths::ResolvedPath::new(directory.path()).unwrap();
        let parsed = crate::config_loader::parse_directory(&root, &context).unwrap();
        crate::validation::deferred_types::with_session_for_test(&context, |session| {
            let graph = crate::module_resolver::resolve_modules_with_providerless_config(
                parsed,
                &root,
                session,
                &schemas,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            )
            .unwrap();
            let mut file = crate::validation::resolve_bare_binding_uses_in_session(
                graph,
                &schemas,
                session,
                &Default::default(),
            )
            .unwrap()
            .into_file();
            assert_eq!(file.deferred_for_expressions().len(), 1);
            let mut bindings = ResolvedBindings::default();
            bindings.set(
                "source",
                HashMap::from([(
                    "values".into(),
                    Value::Concrete(ConcreteValue::StringList(vec!["a".into(), "b".into()])),
                )]),
                BindingValueSource::Managed,
            );
            file.expand_deferred_for_expressions(&bindings.project_iterable_bindings(), session)
                .unwrap();
            assert!(file.deferred_for_expressions().is_empty());
            let mut bindings = ExecutionBindings::for_test(bindings);
            let mut protected = 0;
            for resource in &file.resources {
                if resource
                    .binding
                    .as_ref()
                    .is_none_or(|name| name.as_str() == "source")
                {
                    continue;
                }
                let shape = &resource.attributes;
                // Providers receive plaintext, and return fresh plaintext values.
                let plain: HashMap<String, Value> = resource
                    .resolved_attributes()
                    .iter()
                    .map(|(key, value)| (key.clone(), provider_plain(value)))
                    .collect();
                let state = State::existing(resource.id.clone(), plain);
                let witness =
                    SecretPreservingAttributes::from_provider_values(shape, &state.attributes);
                bindings.record_applied(
                    resource.binding.as_ref().map(|name| name.as_str()),
                    &witness,
                    &state,
                    BindingCompleteness::Complete,
                    &crate::schema::SchemaRegistry::new(),
                    crate::binding_index::BindingOperation::Created,
                );
                let attributes = bindings
                    .get(resource.binding.as_ref().unwrap().as_str())
                    .unwrap();
                assert!(matches!(
                    attributes["comment"],
                    crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(_))
                ));
                if let Some(tags) = attributes.get("tags") {
                    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(tags)) =
                        tags
                    else {
                        panic!("map shape")
                    };
                    assert!(matches!(
                        tags["private"],
                        crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(_))
                    ));
                    assert!(!crate::value::contains_secret(&tags["public"]));
                    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(
                        rules,
                    )) = &attributes["rules"]
                    else {
                        panic!("list shape")
                    };
                    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(rule)) =
                        &rules[0]
                    else {
                        panic!("struct shape")
                    };
                    assert!(matches!(
                        rule["action"],
                        crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(_))
                    ));
                    assert!(!crate::value::contains_secret(&rule["public"]));
                }
                protected += 1;
            }
            assert_eq!(
                protected, 4,
                "root, module local, and both instantiated children"
            );
        });
    }

    fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(binding))
    }

    fn test_data_source_values(
        data_sources: &[DataSource],
        states: &HashMap<ResourceId, State>,
    ) -> DataSourceValues {
        DataSourceValues::from_data_sources(data_sources, |data_source| {
            states.get(&data_source.id).map_or_else(
                || DataSourceValue::deferred_to_apply(Vec::new()),
                |state| DataSourceValue::read(state.to_snapshot()),
            )
        })
    }

    fn make_resource(
        name: &'static str,
        binding: Option<&str>,
        attrs: Vec<(&str, Value)>,
    ) -> Resource {
        let mut r = Resource::new("test.resource", name);
        r.attributes = attrs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        r.binding = binding.map(absolute_binding);
        r
    }

    #[test]
    fn shared_pre_apply_views_keep_authored_ignored_values() {
        use crate::resource::{ParsedIgnorePath, ParsedIgnorePathSegment};
        use crate::schema::{
            PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
        };

        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let object = |entries: &[(&str, &str)]| {
            Value::Concrete(ConcreteValue::Map(
                entries
                    .iter()
                    .map(|(key, value)| (key.to_string(), string(value)))
                    .collect(),
            ))
        };
        let mut resource = make_resource(
            "r",
            Some("r"),
            vec![
                ("comment", string("configured")),
                (
                    "config",
                    object(&[
                        ("ignored", "configured-nested"),
                        ("changed", "configured-sibling"),
                    ]),
                ),
                (
                    "labels",
                    object(&[("Env", "configured-map"), ("Other", "configured-other")]),
                ),
            ],
        );
        resource.directives.ignore_changes = vec![
            ParsedIgnorePath::new(vec![ParsedIgnorePathSegment::Attribute("comment".into())]),
            ParsedIgnorePath::new(vec![
                ParsedIgnorePathSegment::Attribute("config".into()),
                ParsedIgnorePathSegment::Attribute("ignored".into()),
            ]),
            ParsedIgnorePath::new(vec![
                ParsedIgnorePathSegment::Attribute("labels".into()),
                ParsedIgnorePathSegment::MapKey("Env".into()),
            ]),
        ];
        let schema = PatternResourceSchema::new("test.resource")
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Config",
                        vec![
                            PatternStructField::optional("ignored", PatternAttributeType::string())
                                .build(),
                            PatternStructField::optional("changed", PatternAttributeType::string())
                                .build(),
                        ],
                    ),
                )
                .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "labels",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .build(),
            )
            .validate()
            .unwrap();
        let mut schemas = SchemaRegistry::new();
        schemas.insert(&resource.id.provider, schema);
        crate::resource::resolve_resource_ignore_changes(&mut resource, &schemas).unwrap();
        let observed: State = State::existing(
            resource.id.clone(),
            [
                ("comment".into(), string("observed")),
                (
                    "config".into(),
                    object(&[
                        ("ignored", "observed-nested"),
                        ("changed", "observed-sibling"),
                    ]),
                ),
                (
                    "labels".into(),
                    object(&[("Env", "observed-map"), ("Other", "observed-other")]),
                ),
            ],
        )
        .with_identifier("r-id");
        let managed = [resource.clone()];
        let saved = [crate::resource::SavedResource::from(
            resource.clone().with_dependency_phase(()),
        )];
        let aliases = [WaitAliasSpec {
            binding: absolute_binding("ready"),
            target: absolute_binding("r"),
        }];
        let assert_projection = |bindings: &ResolvedBindings, existing: bool| {
            for name in ["r", "ready"] {
                let attrs = bindings.get(name).unwrap();
                crate::assert_differ_eq!(
                    attrs["comment"],
                    string(if existing { "observed" } else { "configured" }).to_snapshot()
                );
                let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(config)) =
                    &attrs["config"]
                else {
                    panic!("config must remain an object");
                };
                crate::assert_differ_eq!(
                    config["ignored"],
                    string(if existing {
                        "observed-nested"
                    } else {
                        "configured-nested"
                    })
                    .to_snapshot()
                );
                crate::assert_differ_eq!(
                    config["changed"],
                    string("configured-sibling").to_snapshot()
                );
                let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(labels)) =
                    &attrs["labels"]
                else {
                    panic!("labels must remain a map");
                };
                crate::assert_differ_eq!(
                    labels["Env"],
                    string(if existing {
                        "observed-map"
                    } else {
                        "configured-map"
                    })
                    .to_snapshot()
                );
                crate::assert_differ_eq!(labels["Other"], string("configured-other").to_snapshot());
            }
        };
        for state in [
            None,
            Some(State::not_found(resource.id.clone())),
            Some(observed.clone()),
        ] {
            let existing = state.as_ref().is_some_and(|state| state.exists);
            let current = crate::resource::into_plan_input_current_map_from_states(
                state
                    .map(|state| HashMap::from([(resource.id.clone(), state)]))
                    .unwrap_or_default(),
                &schemas,
                &managed,
            );
            let data_source_values = DataSourceValues::empty();
            let remote = Default::default();
            let inputs = || LivePreApplyInputs {
                managed: &managed,
                compositions: &[],
                managed_current: &current,
                data_source_values: &data_source_values,
                remote_bindings: &remote,
                wait_aliases: &aliases,
            };
            let mut views = [
                ResolvedBindings::pre_apply_live(inputs()),
                ResolvedBindings::pre_apply_saved(SavedPreApplyInputs {
                    managed: &saved,
                    compositions: &[],
                    managed_current: &current,
                    data_source_values: &DataSourceValues::empty(),
                    remote_bindings: &Default::default(),
                    wait_aliases: &aliases,
                }),
                ResolvedBindings::pre_data_source_read_live(LivePreDataSourceReadInputs {
                    managed: &managed,
                    compositions: &[],
                    data_sources: &[],
                    managed_current: &current,
                    remote_bindings: &Default::default(),
                    wait_aliases: &aliases,
                }),
            ];
            for bindings in &mut views {
                assert_projection(bindings, false);
                if existing {
                    let mut update = crate::plan::Plan::new();
                    update.add(crate::effect::Effect::Update {
                        from: Box::new(observed.to_snapshot()),
                        identifier: crate::provider::fixture_applied_identifier("r-id"),
                        to: crate::resource::ResolvedResource::new(
                            resource.clone().with_dependency_phase(()),
                        ),
                        changed_attributes: vec!["config".into(), "labels".into()],
                    });
                    bindings.apply_plan_stability(&managed, &current, &update, &schemas);
                    assert_projection(bindings, false);
                    let mut replacement = crate::plan::Plan::new();
                    replacement.add(crate::effect::Effect::Create(
                        crate::resource::ResolvedResource::new(
                            resource.clone().with_dependency_phase(()),
                        ),
                    ));
                    bindings.apply_plan_stability(&managed, &current, &replacement, &schemas);
                    assert_projection(bindings, false);
                }
            }
            let replacing = ResolvedBindings::pre_apply_live_with_stability(
                inputs(),
                &HashMap::from([(resource.id.clone(), ManagedBindingStability::Unavailable)]),
            );
            assert_projection(&replacing, false);

            let live_managed = [crate::resource::ResolvedResource::new(
                resource.clone().with_dependency_phase(()),
            )];
            let observations = current
                .iter()
                .map(|(id, current)| (id.clone(), current.current().clone()))
                .collect();
            let project = |plan: &crate::plan::Plan| {
                ExportProjectionBindings::from_live_state(
                    LivePreApplyStateInputs {
                        managed: &live_managed,
                        compositions: &[],
                        managed_current: &observations,
                        data_source_values: &data_source_values,
                        remote_bindings: &remote,
                        wait_aliases: &aliases,
                    },
                    plan,
                    &schemas,
                    None,
                )
                .unwrap()
            };
            assert_projection(&project(&crate::plan::Plan::new()).bindings, existing);
            if existing {
                let mut update = crate::plan::Plan::new();
                update.add(crate::effect::Effect::Update {
                    from: Box::new(observed.to_snapshot()),
                    identifier: crate::provider::fixture_applied_identifier("r-id"),
                    to: crate::resource::ResolvedResource::new(
                        resource.clone().with_dependency_phase(()),
                    ),
                    changed_attributes: vec!["config".into(), "labels".into()],
                });
                assert_projection(&project(&update).bindings, true);
                let mut replacement = crate::plan::Plan::new();
                replacement.add(crate::effect::Effect::Create(
                    crate::resource::ResolvedResource::new(
                        resource.clone().with_dependency_phase(()),
                    ),
                ));
                assert_projection(&project(&replacement).bindings, false);
            }
        }
        crate::assert_differ_eq!(resource.attributes["comment"], string("configured"));
    }

    #[test]
    fn export_projection_uses_plan_authority_for_unavailable_values() {
        use crate::effect::Effect;
        use crate::parser::{ExpandedInferredExportParam, TypeExpr};
        use crate::resource::{
            CompositionCall, CompositionCallPath, InterpolationPart, LiveCompositionAttribute,
            LiveCompositionSignature, PublicValue, ResolvedResource, ResolvedResourceId,
            SecretPayload,
        };
        use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};

        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let reference = |binding, attribute| Value::root_resource_ref(binding, attribute, vec![]);
        let param = |name: &str, type_expr, value| {
            ExpandedInferredExportParam::for_test(
                name,
                crate::static_type::ExportStaticType::Declared(type_expr),
                Some(value),
            )
        };
        let r = make_resource(
            "r",
            Some("r"),
            vec![("name", string("configured")), ("comment", string("new"))],
        );
        let d = make_resource(
            "d",
            Some("d"),
            vec![("name", string("d")), ("comment", string("old-id"))],
        );
        let observed = State::existing(
            r.id.clone(),
            [
                ("name".into(), string("configured")),
                ("comment".into(), string("old")),
                ("identifier".into(), string("old-id")),
                (
                    "sensitive".into(),
                    Value::Concrete(ConcreteValue::List(vec![Value::Deferred(
                        DeferredValue::Secret(SecretPayload::from_observation(string("private"))),
                    )])),
                ),
            ],
        )
        .with_identifier("old-id");
        let dependent =
            State::existing(d.id.clone(), d.resolved_attributes()).with_identifier("d-id");
        let current = crate::resource::current_map_from_states(HashMap::from([
            (r.id.clone(), observed.clone()),
            (d.id.clone(), dependent.clone()),
        ]));
        let managed = [r.clone(), d.clone()]
            .map(|resource| ResolvedResource::new(resource.with_dependency_phase(())));
        let compositions = [LiveComposition {
            id: ResolvedResourceId::new(ResourceId::with_identity("_virtual", "i")),
            signature: LiveCompositionSignature {
                arguments: Default::default(),
                attributes: indexmap::indexmap! {
                    "id".into() => LiveCompositionAttribute::from_value(
                        PublicValue::admit(reference("r", "identifier")).unwrap(),
                        None,
                    ),
                },
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute_binding("i")),
            dependency_bindings: Default::default(),
            module_name: "m".into(),
            instance: "i".into(),
            call_path: CompositionCallPath::direct(CompositionCall {
                id: crate::parser::ModuleCallId::test_dummy_in(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
                ),
                module_name: "m".into(),
                binding: Some(absolute_binding("i")),
                instance: "i".into(),
                module_source: None,
                module_directory: None,
                loop_origin: None,
            }),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        }];
        let aliases = [WaitAliasSpec {
            binding: absolute_binding("ready"),
            target: absolute_binding("r"),
        }];
        let exports = [
            param("alone", TypeExpr::String, reference("r", "identifier")),
            param(
                "interpolation",
                TypeExpr::String,
                Value::Deferred(DeferredValue::Interpolation(vec![
                    InterpolationPart::Literal("id/".into()),
                    InterpolationPart::Expr(reference("r", "identifier")),
                ])),
            ),
            param("wait", TypeExpr::String, reference("ready", "identifier")),
            param("composition", TypeExpr::String, reference("i", "id")),
            param("dependent", TypeExpr::String, reference("d", "comment")),
            param("authored", TypeExpr::String, reference("r", "name")),
        ];
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            &r.id.provider,
            PatternResourceSchema::new("test.resource")
                .attribute(
                    PatternAttributeSchema::required("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional("comment", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::provider_populated(
                        "identifier",
                        PatternAttributeType::string(),
                    )
                    .build(),
                )
                .validate()
                .unwrap(),
        );
        for effect in ["none", "update", "create"] {
            let mut plan = crate::plan::Plan::new();
            match effect {
                "create" => {
                    plan.add(Effect::Create(ResolvedResource::new(
                        r.clone().with_dependency_phase(()),
                    )));
                    let desired = d
                        .clone()
                        .with_attribute("comment", reference("r", "identifier"));
                    plan.add(Effect::Update {
                        from: Box::new(dependent.to_snapshot()),
                        identifier: crate::provider::fixture_applied_identifier("d-id"),
                        to: ResolvedResource::new(desired.with_dependency_phase(())),
                        changed_attributes: vec!["comment".into()],
                    });
                }
                "update" => plan.add(Effect::Update {
                    from: Box::new(observed.to_snapshot()),
                    identifier: crate::provider::fixture_applied_identifier("old-id"),
                    to: ResolvedResource::new(r.clone().with_dependency_phase(())),
                    changed_attributes: vec!["comment".into()],
                }),
                _ => {}
            }
            let bindings = ExportProjectionBindings::from_live_state(
                LivePreApplyStateInputs {
                    managed: &managed,
                    compositions: &compositions,
                    managed_current: &current,
                    data_source_values: &DataSourceValues::empty(),
                    remote_bindings: &Default::default(),
                    wait_aliases: &aliases,
                },
                &plan,
                &schemas,
                None,
            )
            .unwrap();
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| {
                    let checked = bindings.check_exports(&exports, session).unwrap();
                    let export = |name: &str| {
                        checked
                            .display_values()
                            .iter()
                            .find(|param| param.name == name)
                            .unwrap()
                    };
                    for name in ["alone", "interpolation", "wait", "composition", "dependent"] {
                        let param = export(name);
                        let mut deferred = false;
                        param
                            .value
                            .as_ref()
                            .unwrap()
                            .visit_resource_refs(&mut |_, _| deferred = true);
                        assert_eq!(deferred, effect == "create", "{effect}: {}", param.name);
                    }
                    crate::assert_differ_eq!(
                        export("authored").value.as_deref(),
                        Some(&string("configured"))
                    );
                    if effect != "create" {
                        crate::assert_differ_eq!(
                            export("alone").value.as_deref(),
                            Some(&string("old-id"))
                        );
                    } else {
                        for binding in ["r", "ready"] {
                            let error = bindings
                                .check_exports(
                                    &[param(
                                        "secret",
                                        TypeExpr::List(Box::new(TypeExpr::String)),
                                        reference(binding, "sensitive"),
                                    )],
                                    session,
                                )
                                .expect_err("removed observations must retain secret taint");
                            assert!(error.contains("cannot hold a secret value"), "{error}");
                        }
                    }
                },
            );
        }
    }

    #[test]
    fn local_binding_carries_dsl_attributes() {
        let resources = vec![make_resource(
            "my-vpc",
            Some("vpc"),
            vec![(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )],
        )];
        let remote: HashMap<String, HashMap<String, Value>> = HashMap::new();

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });

        let attrs = resolved.get("vpc").expect("vpc binding present");
        crate::assert_differ_eq!(
            attrs.get("cidr_block"),
            Some(&(Value::Concrete(ConcreteValue::String("10.0.0.0/16".into()))).to_snapshot())
        );
        assert_eq!(resolved.source("vpc"), Some(&BindingValueSource::Managed));
    }

    #[test]
    fn local_binding_merges_state_attributes_when_dsl_missing_them() {
        let rid = ResourceId::with_identity("test.resource", "my-vpc");
        let resources = vec![make_resource(
            "my-vpc",
            Some("vpc"),
            vec![(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )],
        )];
        let mut states: HashMap<ResourceId, State> = HashMap::new();
        states.insert(
            rid.clone(),
            State {
                id: rid,
                identifier: None,
                exists: true,
                attributes: vec![
                    (
                        "id".to_string(),
                        Value::Concrete(ConcreteValue::String("vpc-abc".into())),
                    ),
                    // conflicting key — DSL value should win
                    (
                        "cidr_block".to_string(),
                        Value::Concrete(ConcreteValue::String("WRONG".into())),
                    ),
                ]
                .into_iter()
                .collect(),
                dependency_bindings: Default::default(),

                partial_read: None,
            },
        );
        let remote: HashMap<String, HashMap<String, Value>> = HashMap::new();

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map_from_states(
                states.clone(),
                &crate::schema::SchemaRegistry::new(),
                &[],
            ),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });

        let attrs = resolved.get("vpc").expect("vpc binding present");
        crate::assert_differ_eq!(
            attrs.get("id"),
            Some(&(Value::Concrete(ConcreteValue::String("vpc-abc".into()))).to_snapshot()),
            "state-only attribute must be merged in",
        );
        crate::assert_differ_eq!(
            attrs.get("cidr_block"),
            Some(&(Value::Concrete(ConcreteValue::String("10.0.0.0/16".into()))).to_snapshot()),
            "DSL value must win when both sides define a key",
        );
    }

    #[test]
    fn pre_apply_materializes_partial_read_unknown_for_sibling_ref() {
        let id_a = ResourceId::with_identity("test.resource", "a");
        let id_b = ResourceId::with_identity("test.resource", "b");
        let a = make_resource("a", Some("a"), vec![]);
        let b = make_resource(
            "b",
            Some("b"),
            vec![("target", Value::root_resource_ref("a", "dns_name", vec![]))],
        );
        let mut partial_a =
            State::existing(id_a.clone(), HashMap::new()).with_identifier("aws-id-A");
        partial_a.partial_read = PartialReadMarker::new(
            PendingReRead::incomplete("read after create did not return dns_name"),
            ["dns_name".to_string()].into_iter().collect(),
        );
        let states: HashMap<ResourceId, State> = [
            (id_a, partial_a),
            (id_b.clone(), State::existing(id_b, HashMap::new())),
        ]
        .into_iter()
        .collect();
        let plan_input_states = crate::resource::into_plan_input_current_map_from_states(
            states,
            &crate::schema::SchemaRegistry::new(),
            &[],
        );
        let remote: HashMap<String, HashMap<String, Value>> = HashMap::new();
        let mut resources = vec![a, b];

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &plan_input_states,
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });

        let a_dns_name = resolved
            .get("a")
            .and_then(|attrs| attrs.get("dns_name"))
            .expect("partial-read missing attribute must be materialized");
        assert!(matches!(
            a_dns_name,
            crate::resource::Value::Deferred(crate::resource::DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(pending)))
                if pending == &PendingReRead::incomplete("read after create did not return dns_name")
        ));

        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                crate::resolver::resolve_refs_with_state_and_remote(
                    &mut resources,
                    &resolved,
                    session,
                )
            },
        )
        .expect("sibling ref should resolve through the binding view");
        let target = resources[1]
            .attributes
            .get("target")
            .expect("target attribute should remain present");
        assert!(matches!(
            target,
            crate::resource::Value::Deferred(crate::resource::DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(pending)))
                if pending == &PendingReRead::incomplete("read after create did not return dns_name")
        ));
    }

    #[test]
    fn upstream_state_binding_is_first_class() {
        // Upstream-state bindings have no `Resource` and no `ResourceSchema`,
        // which is the case `BindingIndex` cannot represent.
        let resources: Vec<Resource> = Vec::new();
        let states: HashMap<ResourceId, State> = HashMap::new();
        let mut remote: HashMap<String, HashMap<String, Value>> = HashMap::new();
        let mut network_attrs = HashMap::new();
        network_attrs.insert(
            "vpc_id".to_string(),
            Value::Concrete(ConcreteValue::String("vpc-123".into())),
        );
        remote.insert("network".to_string(), network_attrs);

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map_from_states(
                states.clone(),
                &crate::schema::SchemaRegistry::new(),
                &[],
            ),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });

        let attrs = resolved.get("network").expect("upstream binding present");
        crate::assert_differ_eq!(
            attrs.get("vpc_id"),
            Some(&(Value::Concrete(ConcreteValue::String("vpc-123".into()))).to_snapshot())
        );
        assert_eq!(
            resolved.source("network"),
            Some(&BindingValueSource::Upstream)
        );
    }

    #[test]
    fn unbound_resources_are_excluded() {
        let resources = vec![make_resource(
            "anonymous",
            None,
            vec![(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )],
        )];
        let states: HashMap<ResourceId, State> = HashMap::new();
        let remote: HashMap<String, HashMap<String, Value>> = HashMap::new();

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map_from_states(
                states.clone(),
                &crate::schema::SchemaRegistry::new(),
                &[],
            ),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });
        assert!(resolved.get("anonymous").is_none());
    }

    #[test]
    fn upstream_overrides_local_on_name_collision() {
        // The pre-#2299 resolver inserted remote bindings *after* local
        // ones, so upstream wins when both define the same name. This is
        // load-bearing behaviour — preserving it makes #2299 a no-op for
        // configurations that already rely on it.
        let resources = vec![make_resource(
            "my-local",
            Some("shared"),
            vec![(
                "kind",
                Value::Concrete(ConcreteValue::String("local".into())),
            )],
        )];
        let states: HashMap<ResourceId, State> = HashMap::new();
        let mut remote: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote.insert(
            "shared".to_string(),
            vec![(
                "kind".to_string(),
                Value::Concrete(ConcreteValue::String("upstream".into())),
            )]
            .into_iter()
            .collect(),
        );

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map_from_states(
                states.clone(),
                &crate::schema::SchemaRegistry::new(),
                &[],
            ),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });
        let attrs = resolved.get("shared").expect("shared binding present");
        crate::assert_differ_eq!(
            attrs.get("kind"),
            Some(&(Value::Concrete(ConcreteValue::String("upstream".into()))).to_snapshot()),
            "upstream binding must override local one with the same name",
        );
        assert_eq!(
            resolved.source("shared"),
            Some(&BindingValueSource::Upstream),
        );
    }

    #[test]
    fn destroyed_state_does_not_contribute_attributes() {
        // `State.exists = false` represents a tombstone (resource was
        // destroyed since the last apply). The resolver must not merge
        // its attributes — they describe a no-longer-real resource.
        let rid = ResourceId::with_identity("test.resource", "my-vpc");
        let resources = vec![make_resource(
            "my-vpc",
            Some("vpc"),
            vec![(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )],
        )];
        let mut states: HashMap<ResourceId, State> = HashMap::new();
        states.insert(
            rid.clone(),
            State {
                id: rid,
                identifier: None,
                exists: false,
                attributes: vec![(
                    "id".to_string(),
                    Value::Concrete(ConcreteValue::String("vpc-stale".into())),
                )]
                .into_iter()
                .collect(),
                dependency_bindings: Default::default(),

                partial_read: None,
            },
        );
        let remote: HashMap<String, HashMap<String, Value>> = HashMap::new();

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map_from_states(
                states.clone(),
                &crate::schema::SchemaRegistry::new(),
                &[],
            ),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });
        let attrs = resolved.get("vpc").expect("vpc binding present");
        assert!(
            attrs.get("id").is_none(),
            "tombstoned state must not contribute attributes",
        );
    }

    fn assert_same_binding_attributes(
        actual: &BTreeMap<String, crate::resource::SnapshotValue>,
        expected: &BTreeMap<String, crate::resource::SnapshotValue>,
    ) {
        assert_eq!(
            actual.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>()
        );
        for (key, expected) in expected {
            match (&actual[key], expected) {
                // Value equality deliberately treats unknowns as unequal,
                // even to themselves. Compare their exact typed reasons here.
                (
                    crate::resource::Value::Deferred(crate::resource::DeferredValue::Unknown(
                        actual,
                    )),
                    crate::resource::Value::Deferred(crate::resource::DeferredValue::Unknown(
                        expected,
                    )),
                ) => assert_eq!(actual, expected, "{key}"),
                (actual, expected) => crate::assert_differ_eq!(actual, expected, "{key}"),
            }
        }
    }

    #[test]
    fn post_observation_omits_unobserved_managed_bindings_and_wait_aliases() {
        let resource = make_resource(
            "r",
            Some("r"),
            vec![(
                "comment",
                Value::Concrete(ConcreteValue::String("cfg".into())),
            )],
        );
        for states in [
            HashMap::<ResourceId, State>::new(),
            HashMap::from([(resource.id.clone(), State::not_found(resource.id.clone()))]),
        ] {
            let current = crate::resource::into_plan_input_current_map_from_states(
                states,
                &SchemaRegistry::new(),
                &[],
            );
            let bindings = ResolvedBindings::post_observation_live(LivePostObservationInputs {
                managed: ObservedManagedBindings::from_current(
                    [(&resource.id, resource.binding.as_ref().unwrap())],
                    &current,
                    &crate::provider::RawSavedAttrs::default().lift(&SchemaRegistry::new()),
                ),
                compositions: &[],
                data_source_values: &DataSourceValues::<ModuleSource>::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[WaitAliasSpec {
                    binding: absolute_binding("ready"),
                    target: absolute_binding("r"),
                }],
            });
            assert!(bindings.get("r").is_none());
            assert!(bindings.get("ready").is_none());
        }
    }

    #[test]
    fn post_observation_uses_read_back_values_for_managed_bindings_and_wait_aliases() {
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let resource = make_resource("r", Some("r"), vec![("comment", string("new"))]);
        let current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([(
                resource.id.clone(),
                State::existing(
                    resource.id.clone(),
                    HashMap::from([("comment".into(), string("old"))]),
                )
                .with_identifier("r-id"),
            )]),
            &SchemaRegistry::new(),
            &[],
        );
        let bindings = ResolvedBindings::post_observation_live(LivePostObservationInputs {
            managed: ObservedManagedBindings::from_current(
                [(&resource.id, resource.binding.as_ref().unwrap())],
                &current,
                &crate::provider::RawSavedAttrs::default().lift(&SchemaRegistry::new()),
            ),
            compositions: &[],
            data_source_values: &DataSourceValues::<ModuleSource>::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[WaitAliasSpec {
                binding: absolute_binding("ready"),
                target: absolute_binding("r"),
            }],
        });
        for name in ["r", "ready"] {
            crate::assert_differ_eq!(
                bindings.get(name).unwrap()["comment"],
                string("old").to_snapshot(),
            );
        }
    }

    #[test]
    fn post_observation_protects_saved_secret_attributes_and_preserves_public_siblings() {
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let resource = make_resource("r", Some("r"), vec![]);
        let schemas = SchemaRegistry::new();
        let current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([(
                resource.id.clone(),
                State::existing(
                    resource.id.clone(),
                    HashMap::from([
                        ("comment".into(), string("PXold9")),
                        ("name".into(), string("public")),
                    ]),
                )
                .with_identifier("r-id"),
            )]),
            &schemas,
            &[],
        );
        let hash = crate::resource::RedactedSecretHash::generate(br#""PXold9""#);
        let saved = crate::provider::RawSavedAttrs::from_persisted(
            HashMap::from([(
                resource.id.clone(),
                crate::provider::PersistedAttributes::from_encoded([
                    ("comment".into(), serde_json::json!({ "$secret": hash })),
                    ("name".into(), serde_json::json!("public")),
                ])
                .unwrap(),
            )]),
            HashMap::new(),
        )
        .lift(&schemas);
        assert!(crate::value::contains_secret(
            &saved.get(&resource.id).unwrap()["comment"]
        ));
        let observed = ObservedManagedBindings::from_current(
            [(&resource.id, resource.binding.as_ref().unwrap())],
            &current,
            &saved,
        );
        let attributes = &observed.by_name["r"].attributes;
        assert!(crate::value::contains_secret(&attributes["comment"]));
        assert!(crate::resource::PublicValue::admit(attributes["comment"].clone()).is_err());
        assert!(!crate::value::contains_secret(&attributes["name"]));
        assert!(crate::resource::PublicValue::admit(attributes["name"].clone()).is_ok());
        crate::assert_differ_eq!(attributes["name"], string("public").to_snapshot());
    }

    #[test]
    fn post_observation_restores_accepted_nested_write_only_values_only_for_present_resources() {
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let resource = make_resource(
            "r",
            Some("r"),
            vec![(
                "oidc_config",
                Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                    ("client_secret".into(), string("cs-2")),
                    ("issuer".into(), string("desired-issuer")),
                ]))),
            )],
        );
        let record = serde_json::from_value(serde_json::json!({
            "oidc_config": [[[{"kind": "struct_field", "value": "client_secret"}], "cs-1"]],
            "oidc_configs": [[[
                {"kind": "list_index", "value": 0},
                {"kind": "struct_field", "value": "client_secret"}
            ], "cs-list"]],
            "oidc_map": [[[
                {"kind": "map_key", "value": "prod"},
                {"kind": "struct_field", "value": "client_secret"}
            ], "cs-map"]]
        }))
        .unwrap();
        let accepted = crate::provider::RawSavedAttrs::from_persisted(
            HashMap::from([(
                resource.id.clone(),
                crate::provider::PersistedAttributes::from_encoded(BTreeMap::new()).unwrap(),
            )]),
            HashMap::from([(resource.id.clone(), record)]),
        )
        .lift(&SchemaRegistry::new());
        for attributes in [
            BTreeMap::new(),
            BTreeMap::from([(
                "oidc_config".into(),
                Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                    "issuer".into(),
                    string("observed-issuer"),
                )]))),
            )]),
        ] {
            for exists in [true, false] {
                let mut state: State = State::existing(resource.id.clone(), attributes.clone())
                    .with_identifier("r-id");
                state.exists = exists;
                let current = crate::resource::into_plan_input_current_map_from_states(
                    HashMap::from([(resource.id.clone(), state)]),
                    &SchemaRegistry::new(),
                    &[],
                );
                let bindings = ResolvedBindings::post_observation_live(LivePostObservationInputs {
                    managed: ObservedManagedBindings::from_current(
                        [(&resource.id, resource.binding.as_ref().unwrap())],
                        &current,
                        &accepted,
                    ),
                    compositions: &[],
                    data_source_values: &DataSourceValues::<ModuleSource>::empty(),
                    remote_bindings: &Default::default(),
                    wait_aliases: &[WaitAliasSpec {
                        binding: absolute_binding("ready"),
                        target: absolute_binding("r"),
                    }],
                });
                for name in ["r", "ready"] {
                    if !exists {
                        assert!(bindings.get(name).is_none());
                        continue;
                    }
                    let binding = bindings.get(name).unwrap();
                    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(
                        fields,
                    )) = &binding["oidc_config"]
                    else {
                        panic!("accepted leaf must reconstruct its containing object");
                    };
                    crate::assert_differ_eq!(fields["client_secret"], string("cs-1").to_snapshot());
                    assert_eq!(
                        fields.contains_key("issuer"),
                        attributes.contains_key("oidc_config"),
                    );
                    if let Some(issuer) = fields.get("issuer") {
                        crate::assert_differ_eq!(issuer, &string("observed-issuer").to_snapshot());
                    }
                    let crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(
                        items,
                    )) = &binding["oidc_configs"]
                    else {
                        panic!("accepted list index must retain its container");
                    };
                    crate::assert_differ_eq!(
                        items[0],
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                            "client_secret".into(),
                            string("cs-list"),
                        )])))
                        .to_snapshot(),
                    );
                    crate::assert_differ_eq!(
                        binding["oidc_map"],
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                            "prod".into(),
                            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                                "client_secret".into(),
                                string("cs-map"),
                            )]))),
                        )])))
                        .to_snapshot(),
                    );
                }
            }
        }
    }

    #[test]
    fn post_observation_preserves_data_source_and_composition_values() {
        use crate::resource::{
            LiveCompositionAttribute, LiveCompositionSignature, ResolvedResourceId,
        };
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let mut resource = make_resource("r", Some("r"), vec![("name", string("a-authored"))]);
        resource.prefixes.insert("name".into(), "a-".into());
        let current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([(
                resource.id.clone(),
                State::existing(
                    resource.id.clone(),
                    HashMap::from([("name".into(), string("a-observed"))]),
                )
                .with_identifier("managed-id"),
            )]),
            &SchemaRegistry::new(),
            &[],
        );
        let mut query = DataSource::with_provider("mock", "test.Lookup", "query", None);
        query.binding = Some(absolute_binding("query"));
        query
            .attributes
            .insert("name".into(), string("query-authored"));
        let query_state = State::existing(
            query.id.clone(),
            HashMap::from([("name".into(), string("query-observed"))]),
        );
        let data_sources = test_data_source_values(
            &[query],
            &HashMap::from([(query_state.id.clone(), query_state)]),
        );
        let compositions = [LiveComposition {
            id: ResolvedResourceId::new(ResourceId::with_identity("_virtual.module", "component")),
            signature: LiveCompositionSignature {
                arguments: indexmap::IndexMap::new(),
                attributes: indexmap::indexmap! {
                    "name".into() => LiveCompositionAttribute::from_value(
                        crate::resource::PublicValue::admit(string("composition-name")).unwrap(), None,
                    ),
                },
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute_binding("component")),
            dependency_bindings: Default::default(),
            module_name: "component".into(),
            instance: "component".into(),
            call_path: Default::default(),
            quoted_string_attrs: Default::default(),
            declaration: Default::default(),
        }];
        let remote = crate::upstream_exports::remote_bindings_for_test(HashMap::from([(
            "upstream".into(),
            HashMap::from([("name".into(), string("upstream-name"))]),
        )]));
        let aliases = ["query", "component", "upstream"].map(|target| WaitAliasSpec {
            binding: absolute_binding(&format!("{target}_ready")),
            target: absolute_binding(target),
        });
        let managed = [resource];
        let inputs = || LivePreApplyInputs {
            managed: &managed,
            compositions: &compositions,
            managed_current: &current,
            data_source_values: &data_sources,
            remote_bindings: &remote,
            wait_aliases: &aliases,
        };
        let before = ResolvedBindings::pre_apply_live(inputs());
        let after = ResolvedBindings::post_observation_live(LivePostObservationInputs {
            managed: ObservedManagedBindings::from_current(
                [(&managed[0].id, managed[0].binding.as_ref().unwrap())],
                &current,
                &crate::provider::RawSavedAttrs::default().lift(&SchemaRegistry::new()),
            ),
            compositions: &compositions,
            data_source_values: &data_sources,
            remote_bindings: &remote,
            wait_aliases: &aliases,
        });
        for binding in [
            "query",
            "component",
            "upstream",
            "query_ready",
            "component_ready",
            "upstream_ready",
        ] {
            assert_same_binding_attributes(
                after.get(binding).unwrap(),
                before.get(binding).unwrap(),
            );
            assert_eq!(after.source(binding), before.source(binding));
        }
        crate::assert_differ_eq!(
            after.get("r").unwrap()["name"],
            string("a-observed").to_snapshot()
        );
        crate::assert_differ_eq!(
            before.get("r").unwrap()["name"],
            string("a-authored").to_snapshot()
        );
    }

    #[test]
    fn post_observation_keeps_only_read_back_attributes_and_observed_completeness() {
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let pending = Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
            crate::resource::PendingPrefixName::new("a-".into()),
        )));
        for desired_name in [pending, string("a-previous-generation")] {
            for generated in [false, true] {
                let mut desired = make_resource(
                    "r",
                    Some("r"),
                    vec![
                        ("name", desired_name.clone()),
                        ("comment", string("desired-comment").into_secret()),
                        ("password", string("desired-write-only").into_secret()),
                        (
                            "oidc_config",
                            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                                ("issuer".into(), string("desired-issuer")),
                                (
                                    "client_secret".into(),
                                    string("desired-nested-write-only").into_secret(),
                                ),
                            ]))),
                        ),
                    ],
                );
                if generated {
                    desired.prefixes.insert("name".into(), "a-".into());
                }
                let mut observed = State::existing(
                    desired.id.clone(),
                    HashMap::from([
                        ("name".into(), string("a-observed-generation")),
                        ("comment".into(), string("observed-comment")),
                        (
                            "oidc_config".into(),
                            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                                "issuer".into(),
                                string("observed-issuer"),
                            )]))),
                        ),
                        ("identifier".into(), string("observed-id")),
                    ]),
                );
                observed.partial_read = PartialReadMarker::new(
                    PendingReRead::incomplete("computed missing from readback"),
                    ["computed".to_string()].into(),
                );
                let present = observed.clone().with_identifier("provider-id");
                for state in [
                    None,
                    Some(State::not_found(desired.id.clone())),
                    Some(observed),
                    Some(present),
                ] {
                    let current = crate::resource::into_plan_input_current_map_from_states(
                        state
                            .map(|state| HashMap::from([(desired.id.clone(), state)]))
                            .unwrap_or_default(),
                        &SchemaRegistry::new(),
                        &[],
                    );
                    let managed = [desired.clone()];
                    let data_sources = DataSourceValues::<ModuleSource>::empty();
                    let remote = Default::default();
                    let aliases = [WaitAliasSpec {
                        binding: absolute_binding("ready"),
                        target: absolute_binding("r"),
                    }];
                    let actual =
                        ResolvedBindings::post_observation_live(LivePostObservationInputs {
                            managed: ObservedManagedBindings::from_current(
                                [(&managed[0].id, managed[0].binding.as_ref().unwrap())],
                                &current,
                                &crate::provider::RawSavedAttrs::default()
                                    .lift(&SchemaRegistry::new()),
                            ),
                            compositions: &[],
                            data_source_values: &data_sources,
                            remote_bindings: &remote,
                            wait_aliases: &aliases,
                        });
                    let expected =
                        current
                            .get(&managed[0].id)
                            .and_then(|current| match current.current() {
                                crate::resource::Current::Present(present) => Some((
                                    &present.state().attributes,
                                    BindingCompleteness::Complete,
                                )),
                                crate::resource::Current::MissingIdentifier(unidentified) => {
                                    Some((
                                        &unidentified.state().attributes,
                                        BindingCompleteness::Incomplete,
                                    ))
                                }
                                crate::resource::Current::Absent(_)
                                | crate::resource::Current::CreateInFlight(_)
                                | crate::resource::Current::CreateOutcomeUnknown(_) => None,
                            });
                    for binding in ["r", "ready"] {
                        match &expected {
                            Some((attributes, completeness)) => {
                                assert_same_binding_attributes(
                                    actual.get(binding).unwrap(),
                                    attributes,
                                );
                                assert_eq!(actual.completeness(binding), Some(completeness));
                            }
                            None => {
                                assert!(actual.get(binding).is_none());
                                assert!(actual.completeness(binding).is_none());
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn plan_admitted_create_changes_only_recorded_prefix_keys() {
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        for generated in [false, true] {
            let mut desired = make_resource(
                "r",
                Some("r"),
                vec![
                    ("name", string("a-old")),
                    ("comment", string("desired-comment")),
                ],
            );
            if generated {
                desired.prefixes.insert("name".into(), "a-".into());
            }
            let current = crate::resource::into_plan_input_current_map_from_states(
                HashMap::from([(
                    desired.id.clone(),
                    State::existing(
                        desired.id.clone(),
                        HashMap::from([
                            ("name".into(), string("a-old")),
                            ("identifier".into(), string("old-id")),
                        ]),
                    )
                    .with_identifier("old-provider-id"),
                )]),
                &SchemaRegistry::new(),
                &[],
            );
            let mut create = desired.clone();
            create.set_attr(
                "name",
                Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
                    crate::resource::PendingPrefixName::new("a-".into()),
                ))),
            );
            create.set_attr("comment", string("admitted-comment"));
            let mut plan = crate::plan::Plan::new();
            plan.add(crate::effect::Effect::Create(
                crate::resource::ResolvedResource::new(create.with_dependency_phase(())),
            ));
            let managed = [desired];
            let mut bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
                managed: &managed,
                compositions: &[],
                managed_current: &current,
                data_source_values: &DataSourceValues::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[],
            });
            let mut expected = bindings.get("r").unwrap().clone();
            if generated {
                expected.insert(
                    "name".into(),
                    Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
                        crate::resource::PendingPrefixName::new("a-".into()),
                    )))
                    .to_snapshot(),
                );
            }
            bindings.apply_plan_stability(&managed, &current, &plan, &SchemaRegistry::new());
            assert_same_binding_attributes(bindings.get("r").unwrap(), &expected);
            crate::assert_differ_eq!(
                bindings.get("r").unwrap()["identifier"],
                string("old-id").to_snapshot()
            );
            crate::assert_differ_eq!(
                bindings.get("r").unwrap()["comment"],
                string("desired-comment").to_snapshot()
            );
            assert_eq!(
                bindings.completeness("r"),
                Some(&BindingCompleteness::Replaced)
            );
        }
    }

    #[test]
    fn record_applied_inserts_state_winning_merge() {
        // Post-apply semantics: the freshly returned `State.attributes`
        // must override the DSL `resource_attrs` on conflict — the
        // provider just told us the real value (e.g. an auto-assigned
        // `id` differs from the placeholder, or `arn` materialises). The
        // executor relied on this in `update_binding_map`, so the
        // `ResolvedBindings` API has to preserve it byte-for-byte.
        let mut resolved =
            crate::binding_index::ExecutionBindings::for_test(ResolvedBindings::default());
        let resource_attrs: HashMap<String, Value> = vec![
            (
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("vpc-dsl".into())),
            ),
            (
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            ),
        ]
        .into_iter()
        .collect();
        let state = State {
            id: ResourceId::with_identity("test.resource", "my-vpc"),
            identifier: None,
            exists: true,
            attributes: vec![
                // overrides DSL value
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("vpc-applied".into())),
                ),
                // adds a state-only key
                (
                    "id".to_string(),
                    Value::Concrete(ConcreteValue::String("vpc-abc".into())),
                ),
            ]
            .into_iter()
            .collect(),
            dependency_bindings: Default::default(),

            partial_read: None,
        };

        resolved.record_applied(
            Some("vpc"),
            &secret_preserving(&resource_attrs),
            &state,
            BindingCompleteness::Complete,
            &crate::schema::SchemaRegistry::new(),
            crate::binding_index::BindingOperation::Created,
        );

        let attrs = resolved.get("vpc").expect("vpc binding present");
        crate::assert_differ_eq!(
            attrs.get("name"),
            Some(&(Value::Concrete(ConcreteValue::String("vpc-applied".into()))).to_snapshot()),
            "state must win over resource_attrs on conflict",
        );
        crate::assert_differ_eq!(
            attrs.get("id"),
            Some(&(Value::Concrete(ConcreteValue::String("vpc-abc".into()))).to_snapshot())
        );
        crate::assert_differ_eq!(
            attrs.get("cidr_block"),
            Some(&(Value::Concrete(ConcreteValue::String("10.0.0.0/16".into()))).to_snapshot()),
        );
        assert_eq!(resolved.source("vpc"), Some(&BindingValueSource::Managed));
    }

    #[test]
    fn record_applied_ignored_struct_leaf_uses_configured_value_and_provider_siblings() {
        let history = binding_history(serde_json::json!({
            "config": { "nested": { "secret": old_binding_secret(), "sibling": "before" } }
        }));
        let ignored = BTreeSet::from(["config".into()]);
        let bindings = record_binding_fixture(
            serde_json::json!({"config": {"nested": {"secret": "n", "sibling": "configured"}}}),
            serde_json::json!({"config": {"nested": {"secret": "EXAMPLEoldsecret", "sibling": "provider"}}}),
            &history,
            &ignored,
            &SchemaRegistry::new(),
        );
        crate::assert_differ_eq!(
            bindings.get("r").unwrap()["config"],
            binding_fixture_attributes(
                serde_json::json!({"config": {"nested": {"secret": "n", "sibling": "provider"}}})
            )["config"]
                .to_snapshot()
        );
        assert_wait_matches_recorded_binding(
            bindings,
            serde_json::json!({"config": {"nested": {"secret": "EXAMPLEoldsecret", "sibling": "provider"}}}),
        );
    }

    #[test]
    fn record_applied_unignored_map_withholds_protected_kept_key() {
        let history = binding_history(
            serde_json::json!({"tags": {"a": old_binding_secret(), "b": "before"}}),
        );
        let ignored = BTreeSet::new();
        let bindings = record_binding_fixture(
            serde_json::json!({"tags": {"b": "configured", "desired_only": "not-returned"}}),
            serde_json::json!({"tags": {"a": "EXAMPLEoldsecret", "b": "provider"}}),
            &history,
            &ignored,
            &SchemaRegistry::new(),
        );
        crate::assert_differ_eq!(
            bindings.get("r").unwrap()["tags"],
            binding_fixture_attributes(serde_json::json!({"tags": {"b": "provider"}}))["tags"]
                .to_snapshot()
        );
        assert!(
            bindings.reference_was_withheld(&AccessPath::root_with_fields(
                "r",
                "tags",
                vec!["a".into()]
            ))
        );
        assert!(bindings.reference_was_withheld(&AccessPath::root("r", "tags")));
        assert!(
            bindings.reference_was_withheld(&AccessPath::root_with_segments(
                "r",
                "tags",
                vec![PathSegment::Subscript {
                    index: Subscript::Str { key: "a".into() }
                }],
            ))
        );
        assert!(
            !bindings.reference_was_withheld(&AccessPath::root_with_fields(
                "r",
                "tags",
                vec!["b".into()],
            ))
        );
    }

    #[test]
    fn record_applied_ignored_reversed_list_uses_whole_configured_list() {
        let history = binding_history(
            serde_json::json!({"rules": [{"action": old_binding_secret()}, {"action": "old-public"}]}),
        );
        let ignored = BTreeSet::from(["rules".into()]);
        let desired =
            serde_json::json!({"rules": [{"action": "n"}, {"action": "configured-sibling"}]});
        let bindings = record_binding_fixture(
            desired.clone(),
            serde_json::json!({"rules": [{"action": "old-public"}, {"action": "EXAMPLEoldsecret"}]}),
            &history,
            &ignored,
            &SchemaRegistry::new(),
        );
        crate::assert_differ_eq!(
            bindings.get("r").unwrap()["rules"],
            binding_fixture_attributes(desired)["rules"].to_snapshot()
        );
        assert!(
            bindings.reference_was_withheld(&AccessPath::root_with_segments(
                "r",
                "rules",
                vec![
                    PathSegment::Subscript {
                        index: Subscript::Int { index: 2 }
                    },
                    PathSegment::Field {
                        name: "action".into()
                    },
                ]
            ))
        );
    }

    #[test]
    fn record_applied_unignored_keyed_partial_list_keeps_protection() {
        let history = binding_history(serde_json::json!({"items": [
            {"key": "a", "value": old_binding_secret()}, {"key": "b", "value": "before"}
        ]}));
        let ignored = BTreeSet::new();
        let schema = PatternResourceSchema::new("test.Item")
            .attribute(
                PatternAttributeSchema::optional(
                    "items",
                    PatternAttributeType::list(PatternAttributeType::struct_(
                        "Item",
                        vec![
                            crate::schema::StructField::required(
                                "key",
                                PatternAttributeType::string(),
                            )
                            .build(),
                            crate::schema::StructField::required(
                                "value",
                                PatternAttributeType::string(),
                            )
                            .build(),
                        ],
                    )),
                )
                .keyed_partial_update("key")
                .build(),
            )
            .validate()
            .unwrap();
        let mut schemas = SchemaRegistry::new();
        schemas.insert("mock", schema);
        let desired = serde_json::json!({"items": [{"key": "b", "value": "pub"}]});
        let bindings = record_binding_fixture(
            desired.clone(),
            serde_json::json!({"items": [{"key": "a", "value": "EXAMPLEoldsecret"}, {"key": "b", "value": "pub"}]}),
            &history,
            &ignored,
            &schemas,
        );
        crate::assert_differ_eq!(
            bindings.get("r").unwrap()["items"],
            binding_fixture_attributes(desired)["items"].to_snapshot()
        );
        assert!(bindings.by_name["r"].recorded.contains_key("items"));
        assert_wait_matches_recorded_binding(
            bindings,
            serde_json::json!({"items": [{"key": "a", "value": "EXAMPLEoldsecret"}, {"key": "b", "value": "pub"}]}),
        );
    }

    #[test]
    fn record_applied_unsent_unignored_list_keeps_provider_fields_and_secret_shape() {
        let history = binding_history(serde_json::json!({
            "items": [{"value": old_binding_secret()}], "description": "a"
        }));
        let mut desired = binding_fixture_attributes(serde_json::json!({
            "items": [{"value": "EXAMPLEoldsecret"}], "description": "b"
        }));
        let Value::Concrete(ConcreteValue::List(items)) = desired.get_mut("items").unwrap() else {
            panic!("configured list");
        };
        let Value::Concrete(ConcreteValue::Map(fields)) = &mut items[0] else {
            panic!("configured element");
        };
        let value = fields.get_mut("value").unwrap();
        *value = value.clone().into_secret();
        let state = State::existing(
            ResourceId::with_provider_identity("mock", "test.Item", "r", None),
            binding_fixture_attributes(serde_json::json!({
                "items": [
                    {"value": "EXAMPLEoldsecret", "computed": "provider-only"},
                    {"value": "lb_cookie"}
                ], "description": "b"
            })),
        );
        let ignored = BTreeSet::new();
        let mut bindings = ExecutionBindings::for_test(ResolvedBindings::default());
        bindings.protect_for_test(
            &state.id,
            &history,
            &SecretPreservingAttributes::from_planned_values(&desired),
            ignored.clone(),
        );
        bindings.record_applied(
            Some("r"),
            &SecretPreservingAttributes::from_planned_values(&desired),
            &state,
            BindingCompleteness::Complete,
            &SchemaRegistry::new(),
            BindingOperation::Updated,
        );
        let crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(items)) =
            &bindings.get("r").unwrap()["items"]
        else {
            panic!("published list");
        };
        let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(first)) =
            &items[0]
        else {
            panic!("published element");
        };
        assert!(crate::value::contains_secret(&first["value"]));
        let expected = binding_fixture_attributes(serde_json::json!({
            "computed": "provider-only", "extra": {"value": "lb_cookie"}
        }));
        crate::assert_differ_eq!(first["computed"], expected["computed"].to_snapshot());
        crate::assert_differ_eq!(items[1], expected["extra"].to_snapshot());
    }

    #[test]
    fn record_applied_removed_attribute_kept_by_provider_is_withheld() {
        let history = binding_history(serde_json::json!({"comment": old_binding_secret()}));
        let ignored = BTreeSet::new();
        let bindings = record_binding_fixture(
            serde_json::json!({}),
            serde_json::json!({"comment": "EXAMPLEoldsecret", "identifier": "provider-id"}),
            &history,
            &ignored,
            &SchemaRegistry::new(),
        );
        assert!(!bindings.get("r").unwrap().contains_key("comment"));
        assert!(bindings.reference_was_withheld(&AccessPath::root("r", "comment")));
        crate::assert_differ_eq!(
            bindings.get("r").unwrap()["identifier"],
            binding_fixture_attributes(serde_json::json!({"identifier": "provider-id"}))["identifier"]
                .to_snapshot()
        );
    }

    #[test]
    fn record_applied_create_releases_former_list_protection() {
        let history = binding_history(serde_json::json!({"items": [old_binding_secret()]}));
        let schemas = SchemaRegistry::new();
        let mut bindings = record_binding_fixture(
            serde_json::json!({}),
            serde_json::json!({}),
            &history,
            &BTreeSet::new(),
            &schemas,
        );
        assert!(bindings.reference_was_withheld(&AccessPath::root("r", "items")));
        let observed = serde_json::json!({"items": ["provider-new", "provider-added"]});
        record_binding_fixture_into(
            &mut bindings,
            serde_json::json!({"items": ["n"]}),
            observed.clone(),
            BindingOperation::Created,
            &schemas,
        );
        crate::assert_differ_eq!(
            bindings.get("r").unwrap()["items"],
            binding_fixture_attributes(observed)["items"].to_snapshot()
        );
        assert!(bindings.by_name["r"].recorded.is_empty());
    }

    #[test]
    fn record_applied_create_publishes_provider_default_for_former_secret_key() {
        let history = binding_history(serde_json::json!({"config": {"x": old_binding_secret()}}));
        let schemas = SchemaRegistry::new();
        let mut bindings = record_binding_fixture(
            serde_json::json!({}),
            serde_json::json!({}),
            &history,
            &BTreeSet::new(),
            &schemas,
        );
        let reference = AccessPath::root_with_fields("r", "config", vec!["x".into()]);
        assert!(bindings.reference_was_withheld(&reference));
        let observed = serde_json::json!({
            "config": {"x": "provider-default", "sibling": "provider-value"}
        });
        record_binding_fixture_into(
            &mut bindings,
            serde_json::json!({"config": {"sibling": "configured"}}),
            observed.clone(),
            BindingOperation::Created,
            &schemas,
        );
        crate::assert_differ_eq!(
            bindings.get("r").unwrap()["config"],
            binding_fixture_attributes(observed)["config"].to_snapshot()
        );
        assert!(!bindings.reference_was_withheld(&reference));
    }

    #[test]
    fn takeover_then_wait_keeps_protection_from_origin() {
        let from = ResourceId::with_provider_identity("mock", "test.Item", "old", None);
        let id = ResourceId::with_provider_identity("mock", "test.Item", "r", None);
        let history = binding_history(serde_json::json!({"comment": old_binding_secret()}));
        let observed =
            serde_json::json!({"comment": "EXAMPLEoldsecret", "identifier": "provider-id"});
        let state = State::existing(id.clone(), binding_fixture_attributes(observed.clone()));
        for configured in [true, false] {
            let desired = if configured {
                serde_json::json!({"comment": "n"})
            } else {
                serde_json::json!({})
            };
            let desired = SecretPreservingAttributes::from_planned_values(
                &binding_fixture_attributes(desired),
            );
            let mut bindings = ExecutionBindings::for_test(ResolvedBindings::default());
            bindings.protect_for_test(
                &from,
                &history,
                &SecretPreservingAttributes::default(),
                BTreeSet::new(),
            );
            bindings.record_applied(
                Some("r"),
                &desired,
                &state,
                BindingCompleteness::Complete,
                &SchemaRegistry::new(),
                BindingOperation::TakenOver { from: Some(&from) },
            );
            if configured {
                crate::assert_differ_eq!(
                    bindings.get("r").unwrap()["comment"],
                    desired.values()["comment"]
                );
            } else {
                assert!(!bindings.get("r").unwrap().contains_key("comment"));
                assert!(bindings.reference_was_withheld(&AccessPath::root("r", "comment")));
            }
            crate::assert_differ_eq!(
                bindings.get("r").unwrap()["identifier"],
                state.attributes["identifier"].to_snapshot()
            );
            assert_wait_matches_recorded_binding(bindings, observed.clone());
        }
    }

    #[test]
    fn wait_after_unignored_update_uses_provider_value_without_old_protection() {
        let history = binding_history(serde_json::json!({"comment": old_binding_secret()}));
        let ignored = BTreeSet::new();
        let schemas = SchemaRegistry::new();
        let mut bindings = record_binding_fixture(
            serde_json::json!({"comment": "n"}),
            serde_json::json!({"comment": "provider-new"}),
            &history,
            &ignored,
            &schemas,
        );
        assert_wait_matches_recorded_binding(
            bindings.clone(),
            serde_json::json!({"comment": "provider-new"}),
        );
        let state = State::existing(
            ResourceId::with_provider_identity("mock", "test.Item", "r", None),
            binding_fixture_attributes(serde_json::json!({"comment": "provider-later"})),
        );
        bindings
            .record_wait("w", &absolute_binding("r"), &state, &schemas)
            .unwrap();
        crate::assert_differ_eq!(
            bindings.get("w").unwrap()["comment"],
            binding_fixture_attributes(serde_json::json!({"comment": "provider-later"}))["comment"]
                .to_snapshot()
        );
    }

    #[test]
    fn wait_before_any_in_run_record_uses_persisted_protection() {
        let history = binding_history(serde_json::json!({"comment": old_binding_secret()}));
        let mut bindings = ResolvedBindings::default();
        bindings.set(
            "r",
            binding_fixture_attributes(serde_json::json!({"comment": "n"})),
            BindingValueSource::Managed,
        );
        let state = State::existing(
            ResourceId::with_provider_identity("mock", "test.Item", "r", None),
            binding_fixture_attributes(serde_json::json!({"comment": "EXAMPLEoldsecret"})),
        );
        let configured =
            SecretPreservingAttributes::from_planned_values(bindings.get("r").unwrap());
        let mut bindings = ExecutionBindings::for_test(bindings);
        bindings.protect_for_test(
            &state.id,
            &history,
            &configured,
            BTreeSet::from(["comment".into()]),
        );
        bindings
            .record_wait("w", &absolute_binding("r"), &state, &SchemaRegistry::new())
            .unwrap();
        crate::assert_differ_eq!(
            bindings.get("w").unwrap()["comment"],
            binding_fixture_attributes(serde_json::json!({"comment": "n"}))["comment"]
                .to_snapshot()
        );
    }

    #[test]
    fn wait_withholds_unconfigured_secret_even_when_read_omits_it() {
        let id = ResourceId::with_provider_identity("mock", "test.Item", "r", None);
        let history = binding_history(serde_json::json!({"comment": old_binding_secret()}));
        for observed in [
            serde_json::json!({}),
            serde_json::json!({"comment": "EXAMPLEoldsecret"}),
        ] {
            let mut raw = ResolvedBindings::default();
            raw.set(
                "r",
                binding_fixture_attributes(serde_json::json!({"comment": "EXAMPLEoldsecret"})),
                BindingValueSource::Managed,
            );
            let mut bindings = ExecutionBindings::for_test(raw);
            bindings.protect_for_test(
                &id,
                &history,
                &SecretPreservingAttributes::default(),
                BTreeSet::new(),
            );
            let state = State::existing(id.clone(), binding_fixture_attributes(observed));
            bindings
                .record_wait("w", &absolute_binding("r"), &state, &SchemaRegistry::new())
                .unwrap();
            assert!(!bindings.get("w").unwrap().contains_key("comment"));
            assert!(bindings.reference_was_withheld(&AccessPath::root("w", "comment")));
        }
    }

    #[test]
    fn record_applied_fallback_shapes_preserve_new_secrets_and_withhold_missing_values() {
        for previous in [
            old_binding_secret(),
            serde_json::json!({"nested": old_binding_secret()}),
            serde_json::json!([old_binding_secret()]),
        ] {
            let history = binding_history(serde_json::json!({"comment": previous}));
            let state = State::existing(
                ResourceId::with_provider_identity("mock", "test.Item", "r", None),
                binding_fixture_attributes(serde_json::json!({"comment": "EXAMPLEoldsecret"})),
            );
            for configured in [true, false] {
                let desired = if configured {
                    BTreeMap::from([(
                        "comment".into(),
                        Value::Concrete(ConcreteValue::String("n".into())).into_secret(),
                    )])
                } else {
                    BTreeMap::new()
                };
                let mut bindings = ExecutionBindings::for_test(ResolvedBindings::default());
                bindings.protect_for_test(
                    &state.id,
                    &history,
                    &SecretPreservingAttributes::from_planned_values(&desired),
                    BTreeSet::from(["comment".into()]),
                );
                bindings.record_applied(
                    Some("r"),
                    &SecretPreservingAttributes::from_planned_values(&desired),
                    &state,
                    BindingCompleteness::Complete,
                    &SchemaRegistry::new(),
                    BindingOperation::Updated,
                );
                if configured {
                    crate::assert_differ_eq!(
                        bindings.get("r").unwrap()["comment"],
                        desired["comment"].to_snapshot()
                    );
                    assert!(crate::value::contains_secret(
                        &bindings.get("r").unwrap()["comment"]
                    ));
                } else {
                    assert!(!bindings.get("r").unwrap().contains_key("comment"));
                    let path = AccessPath::root("r", "comment");
                    assert!(bindings.reference_was_withheld(&path));
                    assert!(matches!(
                        bindings.lookup_attribute(&path),
                        crate::resolver::ValueResolution::Absent(_)
                    ));
                }
            }
        }
    }

    fn binding_fixture_attributes(values: serde_json::Value) -> BTreeMap<String, Value> {
        values
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    crate::value::json_to_dsl_value(value).unwrap().unwrap(),
                )
            })
            .collect()
    }

    fn old_binding_secret() -> serde_json::Value {
        crate::value::value_to_json(
            &Value::Concrete(ConcreteValue::String("EXAMPLEoldsecret".into())).into_secret(),
        )
        .unwrap()
    }

    fn binding_history(values: serde_json::Value) -> crate::provider::PersistedAttributes {
        crate::provider::PersistedAttributes::from_encoded(
            values
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
        .unwrap()
    }

    fn assert_wait_matches_recorded_binding(
        mut bindings: ExecutionBindings,
        observed: serde_json::Value,
    ) {
        let expected = bindings.get("r").unwrap().clone();
        let state = State::existing(
            ResourceId::with_provider_identity("mock", "test.Item", "r", None),
            binding_fixture_attributes(observed),
        );
        bindings
            .record_wait("w", &absolute_binding("r"), &state, &SchemaRegistry::new())
            .unwrap();
        crate::assert_differ_eq!(bindings.get("w").unwrap(), &expected);
    }

    fn record_binding_fixture(
        desired: serde_json::Value,
        observed: serde_json::Value,
        history: &crate::provider::PersistedAttributes,
        ignored: &BTreeSet<String>,
        schemas: &SchemaRegistry,
    ) -> ExecutionBindings {
        let desired_values = SecretPreservingAttributes::from_planned_values(
            &binding_fixture_attributes(desired.clone()),
        );
        let id = ResourceId::with_provider_identity("mock", "test.Item", "r", None);
        let mut bindings = ExecutionBindings::for_test(ResolvedBindings::default());
        let mut untrusted = ignored.clone();
        if let Some(schema) = schemas.get(
            &id.provider,
            &id.resource_type,
            crate::schema::SchemaKind::Resource,
        ) {
            untrusted.extend(
                schema
                    .effective_attributes()
                    .filter(|a| a.keyed_partial_update().is_some())
                    .map(|a| a.name().to_owned()),
            );
        }
        bindings.protect_for_test(&id, history, &desired_values, untrusted);
        record_binding_fixture_into(
            &mut bindings,
            desired,
            observed,
            BindingOperation::Updated,
            schemas,
        );
        bindings
    }

    fn record_binding_fixture_into(
        bindings: &mut ExecutionBindings,
        desired: serde_json::Value,
        observed: serde_json::Value,
        operation: BindingOperation<'_>,
        schemas: &SchemaRegistry,
    ) {
        let desired =
            SecretPreservingAttributes::from_planned_values(&binding_fixture_attributes(desired));
        let state = State::existing(
            ResourceId::with_provider_identity("mock", "test.Item", "r", None),
            binding_fixture_attributes(observed),
        );
        bindings.record_applied(
            Some("r"),
            &desired,
            &state,
            BindingCompleteness::Complete,
            schemas,
            operation,
        );
    }

    #[test]
    fn record_applied_keeps_secret_sensitivity_on_provider_values() {
        let mut resolved =
            crate::binding_index::ExecutionBindings::for_test(ResolvedBindings::default());
        let plaintext = Value::Concrete(ConcreteValue::String("sensitive".into()));
        let resource_attrs = HashMap::from([(
            "comment".to_string(),
            Value::Deferred(crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(plaintext.clone()),
            )),
        )]);
        let state = State {
            id: ResourceId::with_identity("test.resource", "secret"),
            identifier: None,
            exists: true,
            attributes: std::collections::BTreeMap::from([(
                "comment".to_string(),
                plaintext.clone(),
            )]),
            dependency_bindings: Default::default(),
            partial_read: None,
        };

        resolved.record_applied(
            Some("secret"),
            &secret_preserving(&resource_attrs),
            &state,
            BindingCompleteness::Complete,
            &crate::schema::SchemaRegistry::new(),
            crate::binding_index::BindingOperation::Created,
        );

        crate::assert_differ_eq!(
            resolved
                .get("secret")
                .and_then(|attrs| attrs.get("comment")),
            Some(
                &(Value::Deferred(crate::resource::DeferredValue::Secret(
                    crate::resource::SecretPayload::from_observation(plaintext)
                )))
                .to_snapshot()
            )
        );
    }

    // R2 PIN on the previous behavior; RED on #4479: item.l[1] stays public after
    // post-apply and wait observations grow a secret-bearing list.
    #[test]
    fn reference_binding_list_growth_preserves_public_downstream_index() {
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let authored = HashMap::from([(
            "l".into(),
            Value::Concrete(ConcreteValue::List(vec![
                string("a").into_secret(),
                string("b"),
            ])),
        )]);
        let state = State::existing(
            ResourceId::with_identity("test.Item", "item"),
            HashMap::from([(
                "l".into(),
                Value::Concrete(ConcreteValue::List(vec![
                    string("observed-a"),
                    string("b"),
                    string("extra"),
                ])),
            )]),
        );
        let mut bindings =
            crate::binding_index::ExecutionBindings::for_test(ResolvedBindings::default());
        bindings.record_applied(
            Some("item"),
            &secret_preserving(&authored),
            &state,
            BindingCompleteness::Complete,
            &crate::schema::SchemaRegistry::new(),
            crate::binding_index::BindingOperation::Created,
        );
        let reference = crate::resource::apply_postfix_access(
            Value::root_resource_ref("item", "l", Vec::new()),
            crate::resource::PathSegment::Subscript {
                index: crate::resource::Subscript::Int { index: 1 },
            },
            0,
            crate::resource::AccessMissPolicy::Error,
        )
        .unwrap();
        let resolve = |bindings: &ResolvedBindings| {
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| {
                    crate::resolver::resolve_required_ref_value_status(
                        &reference, bindings, session,
                    )
                },
            )
            .unwrap()
        };
        crate::assert_differ_eq!(
            resolve(&bindings),
            crate::resolver::ValueResolution::Present(string("b")),
            "item.l[1] must keep its original public secrecy"
        );
        bindings
            .record_wait(
                "item",
                &absolute_binding("item"),
                &state,
                &crate::schema::SchemaRegistry::new(),
            )
            .unwrap();
        crate::assert_differ_eq!(
            resolve(&bindings),
            crate::resolver::ValueResolution::Present(string("b"))
        );
        assert!(crate::value::contains_secret(
            &bindings.get("item").unwrap()["l"]
        ));
    }

    // R2 PIN on the previous behavior; the wait snapshot follows the same positional rule.
    #[test]
    fn wait_binding_list_growth_keeps_public_positions() {
        let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "item",
            HashMap::from([(
                "l".into(),
                Value::Concrete(ConcreteValue::List(vec![
                    string("a").into_secret(),
                    string("b"),
                ])),
            )]),
            BindingValueSource::Managed,
            BindingCompleteness::Complete,
        );
        let state = State::existing(
            ResourceId::with_identity("test.Item", "item"),
            HashMap::from([(
                "l".into(),
                Value::Concrete(ConcreteValue::List(vec![
                    string("observed-a"),
                    string("b"),
                    string("extra"),
                ])),
            )]),
        );
        let mut bindings = crate::binding_index::ExecutionBindings::for_test(bindings);
        bindings
            .record_wait(
                "ready",
                &absolute_binding("item"),
                &state,
                &SchemaRegistry::new(),
            )
            .unwrap();
        assert_eq!(
            bindings.source("ready"),
            Some(&BindingValueSource::WaitAlias {
                target: absolute_binding("item"),
                source: Box::new(BindingValueSource::Managed)
            })
        );
        let crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(values)) =
            &bindings.get("ready").unwrap()["l"]
        else {
            panic!("wait must keep the positional binding list")
        };
        assert!(crate::value::contains_secret(&values[0]));
        crate::assert_differ_eq!(values[1], string("b").to_snapshot());
        crate::assert_differ_eq!(values[2], string("extra").to_snapshot());
    }

    #[test]
    fn record_applied_with_no_binding_is_a_noop() {
        let mut resolved =
            crate::binding_index::ExecutionBindings::for_test(ResolvedBindings::default());
        let attrs: HashMap<String, Value> = HashMap::new();
        let state: crate::resource::State = State {
            id: ResourceId::with_identity("test.resource", "anon"),
            identifier: None,
            exists: true,
            attributes: std::collections::BTreeMap::new(),
            dependency_bindings: Default::default(),

            partial_read: None,
        };

        resolved.record_applied(
            None,
            &secret_preserving(&attrs),
            &state,
            BindingCompleteness::Complete,
            &crate::schema::SchemaRegistry::new(),
            crate::binding_index::BindingOperation::Created,
        );
        assert!(resolved.get("anon").is_none());
    }

    #[test]
    fn cloned_view_does_not_share_storage_with_original() {
        // The phased / replace executor paths snapshot the binding map
        // for cascade frames: `local_binding_map = binding_snapshot.clone()`.
        // After #2300 the same pattern relies on `ResolvedBindings: Clone`,
        // and the clone must be independent so frame-local mutations
        // don't leak back into the parent snapshot.
        let resources = vec![make_resource(
            "vpc",
            Some("vpc"),
            vec![(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )],
        )];
        let states: HashMap<ResourceId, State> = HashMap::new();
        let remote: HashMap<String, HashMap<String, Value>> = HashMap::new();
        let parent = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map_from_states(
                states.clone(),
                &crate::schema::SchemaRegistry::new(),
                &[],
            ),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[],
        });

        let mut child = crate::binding_index::ExecutionBindings::for_test(parent.clone());
        let extra_state = State {
            id: ResourceId::with_identity("test.resource", "subnet"),
            identifier: None,
            exists: true,
            attributes: vec![(
                "id".to_string(),
                Value::Concrete(ConcreteValue::String("subnet-1".into())),
            )]
            .into_iter()
            .collect(),
            dependency_bindings: Default::default(),

            partial_read: None,
        };
        child.record_applied(
            Some("subnet"),
            &secret_preserving(&HashMap::new()),
            &extra_state,
            BindingCompleteness::Complete,
            &crate::schema::SchemaRegistry::new(),
            crate::binding_index::BindingOperation::Created,
        );

        assert!(child.get("subnet").is_some());
        assert!(
            parent.get("subnet").is_none(),
            "child mutation must not leak into the parent snapshot",
        );
    }

    #[test]
    fn set_replaces_entry_and_records_source() {
        // `set` is the no-merge counterpart to `record_applied` — used
        // when the caller already holds a fully-resolved attribute map
        // (e.g. post-apply state-writeback hydrating exports). Verify
        // it overwrites any existing entry and records the given source.
        let mut resolved = ResolvedBindings::default();
        let initial: HashMap<String, Value> = vec![(
            "kind".to_string(),
            Value::Concrete(ConcreteValue::String("first".into())),
        )]
        .into_iter()
        .collect();
        resolved.set("registry", initial, BindingValueSource::Upstream);
        assert_eq!(
            resolved.source("registry"),
            Some(&BindingValueSource::Upstream)
        );
        crate::assert_differ_eq!(
            resolved.get("registry").and_then(|a| a.get("kind")),
            Some(&(Value::Concrete(ConcreteValue::String("first".into()))).to_snapshot())
        );

        let replacement: HashMap<String, Value> = vec![(
            "kind".to_string(),
            Value::Concrete(ConcreteValue::String("second".into())),
        )]
        .into_iter()
        .collect();
        resolved.set("registry", replacement, BindingValueSource::Managed);
        assert_eq!(
            resolved.source("registry"),
            Some(&BindingValueSource::Managed),
            "set must replace the source as well as the attributes",
        );
        crate::assert_differ_eq!(
            resolved.get("registry").and_then(|a| a.get("kind")),
            Some(&(Value::Concrete(ConcreteValue::String("second".into()))).to_snapshot())
        );
    }

    // ---- carina#3085: wait-binding passthrough alias ----

    fn wait_spec(binding: &str, target: &str) -> WaitAliasSpec {
        WaitAliasSpec {
            binding: absolute_binding(binding),
            target: absolute_binding(target),
        }
    }

    /// Test plan item 1: a wait binding resolves to its target's
    /// attribute map, sourced as `WaitAlias { target }`.
    #[test]
    fn wait_alias_resolves_to_target_attributes() {
        let cert = make_resource(
            "cert",
            Some("cert"),
            vec![(
                "certificate_arn",
                Value::Concrete(ConcreteValue::String(
                    "arn:aws:acm:us-east-1:1:certificate/abc".into(),
                )),
            )],
        );
        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[cert],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[wait_spec("cert_issued", "cert")],
        });
        crate::assert_differ_eq!(
            resolved
                .get("cert_issued")
                .and_then(|a| a.get("certificate_arn")),
            Some(
                &(Value::Concrete(ConcreteValue::String(
                    "arn:aws:acm:us-east-1:1:certificate/abc".into()
                )))
                .to_snapshot()
            ),
            "cert_issued.certificate_arn must passthrough to cert's value"
        );
        assert_eq!(
            resolved.source("cert_issued"),
            Some(&BindingValueSource::WaitAlias {
                target: absolute_binding("cert"),
                source: Box::new(BindingValueSource::Managed),
            }),
            "source must record the wait→target edge, not flatten to Managed"
        );
    }

    /// Test plan item 1 (negative): a wait whose target has no entry
    /// (typo / scoped-out) creates no alias — the ref stays unresolved
    /// and the existing PlanError path (not a panic) surfaces it.
    #[test]
    fn wait_alias_absent_target_creates_no_entry() {
        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[] as &[Resource],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[wait_spec("cert_issued", "nonexistent")],
        });
        assert!(
            resolved.get("cert_issued").is_none(),
            "no alias when target is absent (ref stays unresolved → existing PlanError)"
        );
    }

    /// The target may be an upstream binding, not just a resource —
    /// the alias must still mirror it (aliases materialise after both
    /// local and upstream entries exist).
    #[test]
    fn wait_alias_target_can_be_upstream() {
        let mut remote = HashMap::new();
        let mut attrs = HashMap::new();
        attrs.insert(
            "id".to_string(),
            Value::Concrete(ConcreteValue::String("up-1".into())),
        );
        remote.insert("up".to_string(), attrs);
        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[] as &[Resource],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(remote.clone()),
            wait_aliases: &[wait_spec("waited", "up")],
        });
        crate::assert_differ_eq!(
            resolved.get("waited").and_then(|a| a.get("id")),
            Some(&(Value::Concrete(ConcreteValue::String("up-1".into()))).to_snapshot())
        );
    }

    /// Test plan item 5: the alias is an independent snapshot — a
    /// later `set("cert", …)` write-back must not mutate the alias,
    /// and vice versa (design: read-time snapshot).
    #[test]
    fn wait_alias_is_independent_snapshot() {
        let cert = make_resource(
            "cert",
            Some("cert"),
            vec![(
                "certificate_arn",
                Value::Concrete(ConcreteValue::String("arn:old".into())),
            )],
        );
        let mut resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[cert],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[wait_spec("cert_issued", "cert")],
        });
        let mut new_attrs = HashMap::new();
        new_attrs.insert(
            "certificate_arn".to_string(),
            Value::Concrete(ConcreteValue::String("arn:new".into())),
        );
        resolved.set("cert", new_attrs, BindingValueSource::Managed);
        crate::assert_differ_eq!(
            resolved
                .get("cert_issued")
                .and_then(|a| a.get("certificate_arn")),
            Some(&(Value::Concrete(ConcreteValue::String("arn:old".into()))).to_snapshot()),
            "wait alias is a snapshot: a later set('cert', …) must not mutate it"
        );
    }

    /// Design Risks (multiple downstream consumers): the single wait
    /// alias entry resolves consistently for every consumer that reads
    /// it — there is one `cert_issued` entry, so N downstream resources
    /// referencing `cert_issued.*` all see the same value. (The single
    /// `Effect::Wait` fan-out to all consumers is the dependency-graph
    /// machinery's job, unchanged by this value-layer alias and
    /// covered by the wait_downstream_apply E2E.)
    #[test]
    fn wait_alias_resolves_consistently_for_repeated_lookups() {
        let cert = make_resource(
            "cert",
            Some("cert"),
            vec![(
                "certificate_arn",
                Value::Concrete(ConcreteValue::String("arn:shared".into())),
            )],
        );
        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[cert],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[wait_spec("cert_issued", "cert")],
        });
        // Two independent consumers both resolve the same value.
        let a = resolved
            .get("cert_issued")
            .and_then(|m| m.get("certificate_arn"))
            .cloned();
        let b = resolved
            .get("cert_issued")
            .and_then(|m| m.get("certificate_arn"))
            .cloned();
        crate::assert_differ_eq!(a, b);
        crate::assert_differ_eq!(
            a,
            Some((Value::Concrete(ConcreteValue::String("arn:shared".into()))).to_snapshot())
        );
    }

    /// carina#3252: a `read aws.X` data-source binding must expose the
    /// attributes that `read_data_source_with_retry` wrote into
    /// the data source's `Read` outcome, not just the DSL-side input filters.
    ///
    /// Pre-fix: `layer_data_sources_post_apply` recorded only
    /// `DataSource.attributes` (the `path_prefix` / `name_regex` filters),
    /// so a downstream managed resource referencing
    /// `admin_access_roles.arns` saw nothing in the binding map and the
    /// executor's `assert_known_attribute` rejected the unresolved
    /// `ResourceRef` with the misleading "add a `wait` block" message.
    ///
    /// The fix mirrors `build_managed_core`: pre-apply layering for a
    /// data-source binding must merge the read-result `State.attributes`
    /// (the actual output: `arns`, `user_id`, ...) on top of the DSL
    /// input map. Read-result wins on key collision — the input map is
    /// just the filter set the provider was *given*; the state map is
    /// what the provider *returned*.
    #[test]
    fn data_source_binding_merges_state_attributes() {
        let ds_id = ResourceId::with_identity("aws.iam.Roles", "admin_access_roles");
        let mut ds = DataSource::new("aws.iam.Roles", "admin_access_roles");
        ds.id = ds_id.clone();
        ds.binding = Some(absolute_binding("admin_access_roles"));
        ds.attributes.insert(
            "path_prefix".to_string(),
            Value::Concrete(ConcreteValue::String(
                "/aws-reserved/sso.amazonaws.com/".into(),
            )),
        );
        ds.attributes.insert(
            "name_regex".to_string(),
            Value::Concrete(ConcreteValue::String(
                "^AWSReservedSSO_AdministratorAccess_[0-9a-f]{16}$"
                    .to_string()
                    .into(),
            )),
        );

        let mut states: HashMap<ResourceId, State> = HashMap::new();
        states.insert(
            ds_id.clone(),
            State {
                id: ds_id,
                identifier: None,
                exists: true,
                attributes: vec![(
                    "arns".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![
                        Value::Concrete(ConcreteValue::String(
                            "arn:aws:iam::111111111111:role/aws-reserved/sso.amazonaws.com/AWSReservedSSO_AdministratorAccess_abcdef0123456789".into(),
                        )),
                    ])),
                )]
                .into_iter()
                .collect(),
                dependency_bindings: Default::default(),

                partial_read: None,

                },
        );

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs::<()> {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &test_data_source_values(&[ds], &states),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });

        let attrs = resolved
            .get("admin_access_roles")
            .expect("data-source binding present");
        // The DSL-input filter survives — useful for plan-display refs
        // that name the input field.
        assert!(
            attrs.get("path_prefix").is_some(),
            "DSL input filter must remain visible in the binding",
        );
        // The read result must be visible so downstream resource refs
        // (e.g. `role.assume_role_policy_document = admin_access_roles.arns`)
        // resolve to a concrete `List<String>` at apply time.
        let arns = attrs
            .get("arns")
            .expect("read-state attribute `arns` must be visible on the binding");
        match arns {
            crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(items)) => {
                assert_eq!(items.len(), 1, "one role arn returned");
            }
            other => panic!("expected concrete List, got {:?}", other),
        }
        assert_eq!(
            resolved.source("admin_access_roles"),
            Some(&BindingValueSource::DataSource)
        );
    }

    #[test]
    fn completed_not_found_data_source_makes_missing_output_absent() {
        let id = ResourceId::with_identity("test.Lookup", "lookup");
        let mut data_source = DataSource::new("test.Lookup", "lookup");
        data_source.id = id.clone();
        data_source.binding = Some(absolute_binding("lookup"));
        let states = HashMap::from([(id.clone(), State::not_found(id))]);

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[] as &[Resource],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &test_data_source_values(&[data_source], &states),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        assert_eq!(
            resolved.completeness("lookup"),
            Some(&BindingCompleteness::Complete),
        );

        let fallback = Value::Concrete(ConcreteValue::String("fallback".into()));
        let expression = Value::Deferred(DeferredValue::Coalesce {
            value: Box::new(Value::root_resource_ref("lookup", "result", Vec::new())),
            default: Box::new(fallback.clone()),
        });
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| crate::resolver::resolve_required_ref_value_status(
                    &expression,
                    &resolved,
                    session
                )
            ),
            Ok(crate::resolver::ValueResolution::Present(fallback)),
        );
    }

    #[test]
    fn identifierless_data_source_remains_valid_in_separate_map() {
        let id = ResourceId::with_identity("aws.sts.CallerIdentity", "caller");
        let mut data_source = DataSource::new("aws.sts.CallerIdentity", "caller");
        data_source.id = id.clone();
        data_source.binding = Some(absolute_binding("caller"));
        let data_source_states = HashMap::from([(
            id.clone(),
            State::existing(
                id,
                HashMap::from([(
                    "account_id".to_string(),
                    Value::Concrete(ConcreteValue::String("111111111111".into())),
                )]),
            ),
        )]);

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[] as &[Resource],
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map::<
                crate::resource::ModuleSource,
                crate::resource::UnexpandedDependencyFields,
            >(
                HashMap::new(), &crate::schema::SchemaRegistry::new(), &[]
            ),
            data_source_values: &test_data_source_values(&[data_source], &data_source_states),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });

        crate::assert_differ_eq!(
            resolved
                .get("caller")
                .and_then(|attributes| attributes.get("account_id")),
            Some(&(Value::Concrete(ConcreteValue::String("111111111111".into()))).to_snapshot())
        );
    }

    /// carina#3252 follow-up: when the data-source DSL input map and the
    /// read state share a key, the read state must win — it is the value
    /// the provider returned. Mirrors `record_applied`'s "state wins"
    /// rule for managed resources. The two maps don't normally collide
    /// (inputs are filters, outputs are produced values), but a provider
    /// is allowed to echo an input back into its state and the binding
    /// view must surface the post-read value, not the pre-read filter.
    #[test]
    fn data_source_binding_state_wins_on_key_collision() {
        let ds_id = ResourceId::with_identity("aws.example.Echo", "echo");
        let mut ds = DataSource::new("aws.example.Echo", "echo");
        ds.id = ds_id.clone();
        ds.binding = Some(absolute_binding("echo"));
        ds.attributes.insert(
            "filter".to_string(),
            Value::Concrete(ConcreteValue::String("dsl-input".into())),
        );

        let mut states: HashMap<ResourceId, State> = HashMap::new();
        states.insert(
            ds_id.clone(),
            State {
                id: ds_id,
                identifier: None,
                exists: true,
                attributes: vec![(
                    "filter".to_string(),
                    Value::Concrete(ConcreteValue::String("provider-result".into())),
                )]
                .into_iter()
                .collect(),
                dependency_bindings: Default::default(),

                partial_read: None,
            },
        );

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &[] as &[Resource],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &test_data_source_values(&[ds], &states),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        let attrs = resolved.get("echo").expect("echo binding present");
        crate::assert_differ_eq!(
            attrs.get("filter"),
            Some(&(Value::Concrete(ConcreteValue::String("provider-result".into()))).to_snapshot()),
            "read-state attribute must override DSL input on collision",
        );
    }

    /// carina#3252: cover the no-DSL-input shape (e.g.
    /// `read aws.sts.CallerIdentity {}` — failure path (b)/(c) in the
    /// issue comment). The DSL attribute map is empty; the binding's
    /// entire visible content comes from the data source's `Read` outcome. A
    /// regression that re-broke state merging would still
    /// pass [`data_source_binding_merges_state_attributes`] because that
    /// test also asserts the DSL filter survives — this test does not,
    /// so it pins the state-only variant.
    #[test]
    fn data_source_binding_with_no_dsl_inputs_exposes_state_only() {
        let ds_id = ResourceId::with_provider_identity("aws", "sts.CallerIdentity", "caller", None);
        let mut ds = DataSource::with_provider("aws", "sts.CallerIdentity", "caller", None);
        ds.id = ds_id.clone();
        ds.binding = Some(absolute_binding("caller"));
        assert!(
            ds.attributes.is_empty(),
            "this test covers the no-DSL-input shape",
        );

        let mut states: HashMap<ResourceId, State> = HashMap::new();
        states.insert(
            ds_id.clone(),
            State::existing(
                ds_id,
                vec![(
                    "account_id".to_string(),
                    Value::Concrete(ConcreteValue::String("111111111111".into())),
                )]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
            ),
        );

        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs::<()> {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &test_data_source_values(&[ds], &states),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        let attrs = resolved.get("caller").expect("caller binding present");
        crate::assert_differ_eq!(
            attrs.get("account_id"),
            Some(&(Value::Concrete(ConcreteValue::String("111111111111".into()))).to_snapshot()),
            "with no DSL inputs, the binding's content is entirely the \
             read state's attributes",
        );
    }
}

#[cfg(test)]
mod binding_name_set_tests {
    use super::*;
    use crate::parser::{ParsedFile, parse};

    fn parsed_with(src: &str) -> ParsedFile {
        parse(
            src,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse")
    }

    #[test]
    fn records_resource_let_bindings_as_resource_kind() {
        let src = r#"
let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        assert!(names.contains("vpc"));
        assert_eq!(names.kind("vpc"), Some(&BindingNameKind::Resource));
    }

    #[test]
    fn records_upstream_state_with_upstream_kind() {
        let src = r#"
let network = upstream_state {
    source = "../network"
}
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        assert!(names.contains("network"));
        assert_eq!(names.kind("network"), Some(&BindingNameKind::UpstreamState));
    }

    #[test]
    fn records_top_level_let_value_with_variable_kind() {
        // `let <name> = <Value>` (non-resource RHS) is captured under
        // `parsed.variables` and surfaces as `Variable` in the name set.
        let src = r#"
let region = "ap-northeast-1"
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        assert!(names.contains("region"));
        assert_eq!(names.kind("region"), Some(&BindingNameKind::Variable));
    }

    #[test]
    fn records_arguments_block_entries_with_argument_kind() {
        let src = r#"
arguments {
    env: String
}
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        assert!(names.contains("env"));
        assert_eq!(names.kind("env"), Some(&BindingNameKind::Argument));
    }

    #[test]
    fn records_fn_def_with_user_function_kind() {
        let src = r#"
fn double(x: Int) {
    x
}
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        assert!(names.contains("double"));
        assert_eq!(names.kind("double"), Some(&BindingNameKind::UserFunction));
    }

    #[test]
    fn records_module_call_with_module_call_kind() {
        let src = r#"
let cluster = module {
    source = "../cluster"
}
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        assert!(
            names.contains("cluster"),
            "module-call binding must be in scope; got {:?}",
            names.iter_names().collect::<Vec<_>>()
        );
        assert_eq!(names.kind("cluster"), Some(&BindingNameKind::ModuleCall));
    }

    #[test]
    fn matches_collect_known_bindings_merged_byte_for_byte() {
        // BindingNameSet is the canonical replacement for
        // `collect_known_bindings_merged`. The set of names must be
        // identical so the replacement is a pure refactor.
        let src = r#"
arguments {
    env: String
}

let region = "ap-northeast-1"

let vpc = aws.ec2.Vpc {
    name = "v"
    cidr_block = "10.0.0.0/16"
}

let network = upstream_state {
    source = "../network"
}

fn double(x: Int) {
    x
}
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);
        let legacy = crate::parser::collect_known_bindings_merged(&parsed);

        let from_set: std::collections::HashSet<&str> = names.iter_names().collect();
        let legacy_set: std::collections::HashSet<&str> = legacy.into_iter().collect();
        assert_eq!(from_set, legacy_set);
    }

    #[test]
    fn structural_binding_is_in_scope_but_not_addressable_by_resource_ref() {
        // The pre-#2301 invariant: when a `let` binds the result of an
        // `if` / `for` / `read` expression, the parser flags the
        // binding `is_structural` and records the name in
        // `parsed.structural_bindings` (so unused-binding warnings
        // don't fire). Such names are visible to scope checks but not
        // surfaced through `ResolvedBindings` — the executor /
        // resolver address bindings by their attribute map, and a
        // structural binding's "value" is the entire if/for branch,
        // not an attribute set.
        let src = r#"
let chosen = if true { "primary" } else { "fallback" }
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        // Scope-side: `chosen` is in scope as a Structural kind.
        assert!(
            names.contains("chosen"),
            "structural binding must be in scope; got {:?}",
            names.iter_names().collect::<Vec<_>>()
        );
        assert_eq!(names.kind("chosen"), Some(&BindingNameKind::Structural));

        // Value-side: `ResolvedBindings` does NOT carry an entry for
        // `chosen`, so a `ResourceRef` to `chosen.foo` cannot resolve.
        let resolved = ResolvedBindings::pre_apply_live(LivePreApplyInputs::<()> {
            managed: &[],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        assert!(
            resolved.get("chosen").is_none(),
            "structural bindings must stay invisible to ResourceRef resolution",
        );
    }

    /// carina#3085 Test plan item 2: a `wait` binding registers as
    /// `BindingNameKind::Wait { target }` and — unlike `Structural` —
    /// **is** addressable (`contains` is true), because
    /// `<wait-binding>.<attr>` is a passthrough to its target.
    #[test]
    fn wait_binding_registers_as_wait_kind_and_is_addressable() {
        let src = r#"
let cert = aws.acm.Certificate {
    domain_name       = "registry.example.com"
    validation_method = "DNS"
}

let cert_issued = wait cert {
    until = cert.status == aws.acm.Certificate.Status.Issued
}
"#;
        let parsed = parsed_with(src);
        let names = BindingNameSet::from_parsed(&parsed);

        assert!(
            names.contains("cert_issued"),
            "a wait binding is addressable (passthrough), unlike Structural; got {:?}",
            names.iter_names().collect::<Vec<_>>()
        );
        assert_eq!(
            names.kind("cert_issued"),
            Some(&BindingNameKind::Wait {
                target: RelativeBindingName::new("cert")
            }),
            "wait binding must carry its typed target edge"
        );
        // The target itself is still a plain resource binding.
        assert_eq!(names.kind("cert"), Some(&BindingNameKind::Resource));
    }
}
