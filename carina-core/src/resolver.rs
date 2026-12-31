//! Reference resolution for ResourceRef values
//!
//! Resolves `Value::ResourceRef` references by looking up bound resource attributes
//! from both the DSL definition and current infrastructure state.

use std::cell::RefCell;
use std::collections::HashMap;

use indexmap::IndexMap;

use crate::binding_index::{
    BindingAttributeAbsence, BindingValueSource, ManagedAttributeAbsenceReason,
    ManagedAttributeInputMode, ResolvedBindings,
};
#[cfg(test)]
use crate::resource::State;
use crate::resource::knowledge::AbsenceWitness;
use crate::resource::{
    AbsoluteBindingAddress, AccessMissPolicy, BindingAddress, ConcreteValue, DataSource,
    DeferredValue, InterpolationPart, LiveComposition, NoPlaceholder, PlaceholderKind,
    PlanInputCurrent, Resource, ResourceId, Value, ValueAccessError, ValuePathSegmentResult,
};

#[cfg(test)]
thread_local! {
    static RUNTIME_FUNCTION_DEFINITION_WALK_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn with_runtime_function_definition_walk_count<T>(
    run: impl FnOnce() -> T,
) -> (T, usize) {
    RUNTIME_FUNCTION_DEFINITION_WALK_COUNT.with(|count| {
        count.set(0);
        let result = run();
        (result, count.replace(0))
    })
}

/// Failure to evaluate a reference after selecting its historical input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolutionError {
    #[error(transparent)]
    ProviderFunction(#[from] crate::parser::ProviderFunctionFailure),
    #[error(transparent)]
    SecretInPublicPosition(#[from] crate::resource::SecretInPublicPosition),
    #[error(transparent)]
    CollectionPayload(#[from] crate::resource::CollectionPayload),
    #[error("{}", crate::resource::INSIDE_SECRET_MESSAGE)]
    InsideSecret {},
    #[error(transparent)]
    UnavailableSecret(#[from] crate::resource::UnavailableSecretError),
    #[error(
        "upstream_state '{binding}': export '{export}' is not in the upstream's saved state; apply the upstream first"
    )]
    MissingUpstreamExport { binding: String, export: String },
    #[error(
        "{}",
        missing_managed_attribute_message(binding, attribute, producer, reason, mode)
    )]
    MissingManagedAttribute {
        binding: String,
        attribute: String,
        producer: String,
        reason: ManagedAttributeAbsenceReason,
        mode: ManagedAttributeInputMode,
    },
    #[error("Circular dependency detected: {}", .path.join(" -> "))]
    ReferenceCycle { path: Vec<String> },
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Knowledge(Box<crate::resource::knowledge::KnowledgeDiagnostic>),
    #[error(transparent)]
    AdmissionConstraints(Box<crate::validation::admission::AdmissionFindings>),
    #[error(transparent)]
    DeferredForExpansion(#[from] Box<crate::parser::DeferredForExpansionError>),
    #[error("{context}{error}")]
    Context {
        context: String,
        error: Box<ResolutionError>,
    },
}

fn missing_managed_attribute_message(
    binding: &str,
    attribute: &str,
    producer: &str,
    reason: &ManagedAttributeAbsenceReason,
    mode: &ManagedAttributeInputMode,
) -> String {
    let explanation = match (reason, mode) {
        (ManagedAttributeAbsenceReason::RemovedByPlan, _) => "it is removed by this plan",
        (ManagedAttributeAbsenceReason::NotReturned, ManagedAttributeInputMode::UserSettable) => {
            "it is not set in the configuration and the provider did not return it"
        }
        (
            ManagedAttributeAbsenceReason::NotReturned,
            ManagedAttributeInputMode::ProviderPopulated | ManagedAttributeInputMode::Unknown,
        ) => "the provider did not return it",
    };
    let guidance = match mode {
        ManagedAttributeInputMode::UserSettable => {
            format!("Set `{attribute}` on `{producer}`, or remove the reference.")
        }
        ManagedAttributeInputMode::ProviderPopulated | ManagedAttributeInputMode::Unknown => {
            format!("Remove the reference, or use `{binding}.{attribute} ?? <default>`.")
        }
    };
    format!(
        "`{binding}.{attribute}` refers to an attribute that `{producer}` does not have: {explanation}. {guidance}"
    )
}

/// A required managed read proved absent by the binding view. Construction is
/// confined to the resolver; choosing an authored consumer turns it into an
/// error, while module output evaluation retains its pending value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAttributeRead {
    binding: String,
    attribute: String,
    producer: String,
    reason: ManagedAttributeAbsenceReason,
    mode: ManagedAttributeInputMode,
    location: Option<crate::parser::DeclarationLocation>,
}

impl ManagedAttributeRead {
    pub fn into_error(self) -> ResolutionError {
        let error = ResolutionError::MissingManagedAttribute {
            binding: self.binding,
            attribute: self.attribute,
            producer: self.producer,
            reason: self.reason,
            mode: self.mode,
        };
        match self.location {
            Some(location) => {
                error.with_context(crate::parser::Located::new(location, "").to_string())
            }
            None => error,
        }
    }
}

/// Resolution reports managed absence without choosing the consumer's policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedExpression<T> {
    Value(T),
    ManagedAbsence {
        pending: T,
        absence: ManagedAttributeRead,
    },
}

impl<T> ResolvedExpression<T> {
    pub fn required(self) -> Result<T, ResolutionError> {
        match self {
            Self::Value(value) => Ok(value),
            Self::ManagedAbsence { absence, .. } => Err(absence.into_error()),
        }
    }

    pub(crate) fn deferred(self) -> T {
        match self {
            Self::Value(value) | Self::ManagedAbsence { pending: value, .. } => value,
        }
    }
}

impl ResolutionError {
    /// Attach only typed authored ownership. Arbitrary expression/context text
    /// remains discardable at protected parser and resolution boundaries.
    pub(crate) fn at_provider_function_site(
        self,
        site: Option<&crate::resource::ProviderFunctionSite>,
    ) -> Self {
        match (self.provider_function_error(), site) {
            (Some(error), Some(site)) => Self::ProviderFunction(error.at_site(site)),
            _ => self,
        }
    }
    pub(crate) fn is_secret_in_public_position(&self) -> bool {
        match self {
            Self::SecretInPublicPosition(_) => true,
            Self::Context { error, .. } => error.is_secret_in_public_position(),
            _ => false,
        }
    }

    pub(crate) fn provider_function_error(&self) -> Option<crate::parser::ProviderFunctionFailure> {
        match self {
            Self::ProviderFunction(error) => Some(error.clone()),
            Self::Context { error, .. } => error.provider_function_error(),
            Self::DeferredForExpansion(error) => match error.as_ref() {
                crate::parser::DeferredForExpansionError::Evaluation { error, .. } => {
                    error.provider_function_error()
                }
                crate::parser::DeferredForExpansionError::Knowledge { .. }
                | crate::parser::DeferredForExpansionError::UnavailableSecret(_)
                | crate::parser::DeferredForExpansionError::ForKey(_)
                | crate::parser::DeferredForExpansionError::ShapeMismatch(_)
                | crate::parser::DeferredForExpansionError::Directives(_)
                | crate::parser::DeferredForExpansionError::ValueAccess { .. }
                | crate::parser::DeferredForExpansionError::Resolution { .. } => None,
            },
            Self::SecretInPublicPosition(_)
            | Self::CollectionPayload(_)
            | Self::InsideSecret {}
            | Self::UnavailableSecret(_)
            | Self::MissingUpstreamExport { .. }
            | Self::MissingManagedAttribute { .. }
            | Self::ReferenceCycle { .. }
            | Self::Message(_)
            | Self::Knowledge(_)
            | Self::AdmissionConstraints(_) => None,
        }
    }

    fn is_missing_upstream_export(&self) -> bool {
        match self {
            Self::MissingUpstreamExport { .. } => true,
            Self::Context { error, .. } => error.is_missing_upstream_export(),
            Self::DeferredForExpansion(error) => match error.as_ref() {
                crate::parser::DeferredForExpansionError::Evaluation { error, .. } => {
                    error.is_missing_upstream_export()
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn is_reference_cycle(&self) -> bool {
        match self {
            Self::ReferenceCycle { .. } => true,
            Self::Context { error, .. } => error.is_reference_cycle(),
            Self::DeferredForExpansion(error) => match error.as_ref() {
                crate::parser::DeferredForExpansionError::Evaluation { error, .. } => {
                    error.is_reference_cycle()
                }
                crate::parser::DeferredForExpansionError::ForKey(_)
                | crate::parser::DeferredForExpansionError::UnavailableSecret(_)
                | crate::parser::DeferredForExpansionError::ShapeMismatch(_)
                | crate::parser::DeferredForExpansionError::Directives(_)
                | crate::parser::DeferredForExpansionError::ValueAccess { .. }
                | crate::parser::DeferredForExpansionError::Resolution { .. }
                | crate::parser::DeferredForExpansionError::Knowledge { .. } => false,
            },
            Self::ProviderFunction(_)
            | Self::SecretInPublicPosition(_)
            | Self::CollectionPayload(_)
            | Self::InsideSecret {}
            | Self::UnavailableSecret(_)
            | Self::MissingUpstreamExport { .. }
            | Self::MissingManagedAttribute { .. }
            | Self::Message(_)
            | Self::Knowledge(_)
            | Self::AdmissionConstraints(_) => false,
        }
    }

    fn is_missing_managed_attribute(&self) -> bool {
        match self {
            Self::MissingManagedAttribute { .. } => true,
            Self::Context { error, .. } => error.is_missing_managed_attribute(),
            Self::DeferredForExpansion(error) => match error.as_ref() {
                crate::parser::DeferredForExpansionError::Evaluation { error, .. } => {
                    error.is_missing_managed_attribute()
                }
                crate::parser::DeferredForExpansionError::ForKey(_)
                | crate::parser::DeferredForExpansionError::UnavailableSecret(_)
                | crate::parser::DeferredForExpansionError::ShapeMismatch(_)
                | crate::parser::DeferredForExpansionError::Directives(_)
                | crate::parser::DeferredForExpansionError::ValueAccess { .. }
                | crate::parser::DeferredForExpansionError::Resolution { .. }
                | crate::parser::DeferredForExpansionError::Knowledge { .. } => false,
            },
            Self::ProviderFunction(_)
            | Self::SecretInPublicPosition(_)
            | Self::CollectionPayload(_)
            | Self::InsideSecret {}
            | Self::UnavailableSecret(_)
            | Self::MissingUpstreamExport { .. }
            | Self::ReferenceCycle { .. }
            | Self::Message(_)
            | Self::Knowledge(_)
            | Self::AdmissionConstraints(_) => false,
        }
    }

    fn at_resource_attribute(self, resource: &Resource, attribute: &str) -> Self {
        if self.is_missing_managed_attribute() {
            let label = resource
                .binding
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| match resource.get_attr("name") {
                    Some(Value::Concrete(ConcreteValue::String(name))) => {
                        name.diagnostic_literal().map(|name| {
                            resource
                                .module_source
                                .as_ref()
                                .and_then(crate::resource::ModuleSource::module_call)
                                .map_or_else(
                                    || name.to_owned(),
                                    |source| {
                                        source
                                            .identity_scope()
                                            .resolve(crate::resource::RelativeBindingName::new(
                                                name,
                                            ))
                                            .to_string()
                                    },
                                )
                        })
                    }
                    _ => None,
                })
                .unwrap_or_else(|| resource.id.to_string());
            return self.with_context(format!("resource `{label}`, attribute `{attribute}`: "));
        }
        self.at_public_slot(&resource.authored_slots, attribute)
    }

    pub(crate) fn is_public_boundary_error(&self) -> bool {
        match self {
            Self::SecretInPublicPosition(_) | Self::CollectionPayload(_) => true,
            Self::Context { error, .. } => error.is_public_boundary_error(),
            _ => false,
        }
    }
    fn at_public_slot<B: BindingAddress>(
        self,
        slots: &crate::parser::retained::AuthoredSlots<B>,
        key: &str,
    ) -> Self {
        fn is_public_read(error: &ResolutionError) -> bool {
            match error {
                ResolutionError::SecretInPublicPosition(_) => true,
                ResolutionError::Context { error, .. } => is_public_read(error),
                _ => false,
            }
        }
        if is_public_read(&self)
            && let Ok(slot) = slots.get(key)
        {
            return self.with_context(
                crate::parser::Located::new(slot.declaration_location().clone(), "").to_string(),
            );
        }
        self
    }
    pub(crate) fn with_context(self, context: impl Into<String>) -> Self {
        if let Some(error) = self.provider_function_error() {
            return Self::ProviderFunction(error);
        }
        let context = context.into();
        match self {
            Self::Message(message) => Self::Message(format!("{context}{message}")),
            error => Self::Context {
                context,
                error: Box::new(error),
            },
        }
    }
}

impl<B: BindingAddress> From<crate::resource::knowledge::KnowledgeError<B>> for ResolutionError {
    fn from(error: crate::resource::knowledge::KnowledgeError<B>) -> Self {
        match error {
            crate::resource::knowledge::KnowledgeError::UnavailableHistoricalSecret(error) => {
                Self::UnavailableSecret(error)
            }
            error => Self::Knowledge(Box::new(error.into())),
        }
    }
}

impl crate::resource::InsideSecret for ResolutionError {
    fn inside_secret(self) -> Self {
        if let Some(error) = self.provider_function_error() {
            return Self::ProviderFunction(error);
        }
        match self {
            Self::ProviderFunction(error) => Self::ProviderFunction(error),
            Self::UnavailableSecret(error) => Self::UnavailableSecret(error.inside_secret()),
            error @ (Self::SecretInPublicPosition(_) | Self::CollectionPayload(_)) => error,
            error @ Self::Context { .. } if error.is_public_boundary_error() => error,
            Self::AdmissionConstraints(findings) => {
                Self::AdmissionConstraints(Box::new((*findings).inside_secret()))
            }
            Self::InsideSecret {}
            | Self::MissingUpstreamExport { .. }
            | Self::MissingManagedAttribute { .. }
            | Self::ReferenceCycle { .. }
            | Self::Message(_)
            | Self::Knowledge(_)
            | Self::DeferredForExpansion(_)
            | Self::Context { .. } => Self::InsideSecret {},
        }
    }
}

impl From<&str> for ResolutionError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_owned())
    }
}

impl From<String> for ResolutionError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<ValueAccessError> for ResolutionError {
    fn from(error: ValueAccessError) -> Self {
        match error {
            ValueAccessError::Classification { error } => *error,
            error => Self::Message(error.to_string()),
        }
    }
}

impl From<crate::parser::DeferredForExpansionError> for ResolutionError {
    fn from(error: crate::parser::DeferredForExpansionError) -> Self {
        use crate::parser::DeferredForExpansionError;
        match error {
            DeferredForExpansionError::Evaluation {
                line,
                expression,
                error,
            } => error.with_context(format!(
                "deferred-for iterable `{expression}` at line {line}: "
            )),
            DeferredForExpansionError::Knowledge {
                line,
                expression,
                error,
            } => Self::Knowledge(error).with_context(format!(
                "deferred-for iterable `{expression}` at line {line}: "
            )),
            DeferredForExpansionError::UnavailableSecret(error) => error.into(),
            error @ (DeferredForExpansionError::ForKey(_)
            | DeferredForExpansionError::ShapeMismatch(_)
            | DeferredForExpansionError::Directives(_)
            | DeferredForExpansionError::ValueAccess { .. }
            | DeferredForExpansionError::Resolution { .. }) => {
                Self::DeferredForExpansion(Box::new(error))
            }
        }
    }
}

impl From<crate::parser::ParseError> for ResolutionError {
    fn from(error: crate::parser::ParseError) -> Self {
        use crate::parser::{ParseError, ParseErrorLeaf};

        if let Some(error) = error.provider_function_error() {
            return Self::ProviderFunction(error);
        }

        let leaf = match error {
            ParseError::Located { path, error } => {
                return match Self::from(*error) {
                    Self::Message(message) => {
                        Self::Message(format!("{}: {message}", path.display()))
                    }
                    error @ (Self::SecretInPublicPosition(_)
                    | Self::CollectionPayload(_)
                    | Self::MissingUpstreamExport { .. }
                    | Self::MissingManagedAttribute { .. }
                    | Self::ReferenceCycle { .. }
                    | Self::Knowledge(_)
                    | Self::AdmissionConstraints(_)
                    | Self::DeferredForExpansion(_)
                    | Self::Context { .. }) => error.with_context(format!("{}: ", path.display())),
                    unavailable @ (Self::ProviderFunction(_)
                    | Self::UnavailableSecret(_)
                    | Self::InsideSecret { .. }) => unavailable,
                };
            }
            ParseError::AtElement(finding) => {
                let (location, error) = (*finding).into_parts();
                return match Self::from(error) {
                    Self::Message(message) => {
                        Self::Message(crate::parser::Located::new(location, message).to_string())
                    }
                    error @ (Self::SecretInPublicPosition(_)
                    | Self::CollectionPayload(_)
                    | Self::MissingUpstreamExport { .. }
                    | Self::MissingManagedAttribute { .. }
                    | Self::ReferenceCycle { .. }
                    | Self::Knowledge(_)
                    | Self::AdmissionConstraints(_)
                    | Self::DeferredForExpansion(_)
                    | Self::Context { .. }) => {
                        error.with_context(crate::parser::Located::new(location, "").to_string())
                    }
                    unavailable @ (Self::ProviderFunction(_)
                    | Self::UnavailableSecret(_)
                    | Self::InsideSecret { .. }) => unavailable,
                };
            }
            error @ ParseError::DeferredForBodyTemplate { .. } => {
                return Self::Message(error.to_string());
            }
            ParseError::Leaf(leaf) => leaf,
        };
        match leaf {
            ParseErrorLeaf::ProviderFunction { error, .. } => Self::ProviderFunction(error),
            ParseErrorLeaf::UnavailableSecret(error) => Self::UnavailableSecret(error),
            ParseErrorLeaf::InsideSecret { .. } => Self::InsideSecret {},
            ParseErrorLeaf::Evaluation { line, error } => {
                error.with_context(format!("Invalid expression at line {line}: "))
            }
            error @ (ParseErrorLeaf::ProviderSecret(_)
            | ParseErrorLeaf::RetainedEvidence(_)
            | ParseErrorLeaf::SecretInConstraint { .. }
            | ParseErrorLeaf::InterpolationInConstraintString { .. }
            | ParseErrorLeaf::ValueWalk(_)
            | ParseErrorLeaf::ProtectedFile(_)
            | ParseErrorLeaf::Syntax(_)
            | ParseErrorLeaf::KeywordAsName { .. }
            | ParseErrorLeaf::RequireOutsideArguments { .. }
            | ParseErrorLeaf::InvalidExpression { .. }
            | ParseErrorLeaf::ForKey(_)
            | ParseErrorLeaf::ValueKeyedSubscript { .. }
            | ParseErrorLeaf::ForIterableShape { .. }
            | ParseErrorLeaf::InvalidAuthoredExpression { .. }
            | ParseErrorLeaf::InvalidFloatLiteral { .. }
            | ParseErrorLeaf::IntegerArithmetic { .. }
            | ParseErrorLeaf::UnboundLoopRead { .. }
            | ParseErrorLeaf::DeferredForBodyUnsupported(_)
            | ParseErrorLeaf::UnresolvedDeclarationType { .. }
            | ParseErrorLeaf::UnknownFunction { .. }
            | ParseErrorLeaf::ReservedResourceAttribute { .. }
            | ParseErrorLeaf::BackendValueNotKnown(_)
            | ParseErrorLeaf::SecretDerivedBackendAttribute { .. }
            | ParseErrorLeaf::InterpolationNotAllowedInLiteralString { .. }
            | ParseErrorLeaf::InvalidResourceIdentity { .. }
            | ParseErrorLeaf::InvalidResourceType(_)
            | ParseErrorLeaf::DuplicateBinding { .. }
            | ParseErrorLeaf::UndefinedIdentifier { .. }
            | ParseErrorLeaf::UndefinedDeferredIterable { .. }
            | ParseErrorLeaf::InternalError { .. }
            | ParseErrorLeaf::RecursiveFunction(_)
            | ParseErrorLeaf::CyclicLetBinding { .. }
            | ParseErrorLeaf::UserFunctionError(_)) => Self::Message(error.to_string()),
        }
    }
}

impl From<crate::resource::SnapshotSelectionError> for ResolutionError {
    fn from(error: crate::resource::SnapshotSelectionError) -> Self {
        match error {
            crate::resource::SnapshotSelectionError::UnavailableSecret(error) => error.into(),
            crate::resource::SnapshotSelectionError::Access(error)
            | crate::resource::SnapshotSelectionError::DeferredMiss(error) => error.into(),
        }
    }
}

/// Resolve all ResourceRef values in resources using current state.
///
/// Builds a binding map from resource attributes and state, then resolves
/// all ResourceRef values across all resources.
///
/// Before resolving, saves dependency binding names in the typed
/// `Resource::dependency_bindings` field. This preserves dependency information
/// that would otherwise be lost when ResourceRef values are replaced with plain
/// strings.
///
/// `remote_bindings` provides external bindings from upstream state data sources.
/// Each entry maps an upstream_state binding name to a map of resource binding names
/// to their attributes. For example, `network -> { vpc -> { vpc_id -> "vpc-123" } }`.
pub fn resolve_refs_with_state(
    resources: &mut [Resource],
    managed_current: &HashMap<ResourceId, PlanInputCurrent>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), ResolutionError> {
    let bindings = crate::binding_index::ResolvedBindings::pre_apply_live(
        crate::binding_index::LivePreApplyInputs {
            managed: resources,
            compositions: &[],
            managed_current,
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
    );
    resolve_refs_with_state_and_remote(resources, &bindings, config)
}

/// Resolve all `ResourceRef` values in `resources` against a
/// pre-built `ResolvedBindings` view. carina#3248: the caller is
/// responsible for assembling the bindings view via
/// [`ResolvedBindings::pre_apply`], so this entry point is a pure
/// transform that takes the view as input.
///
pub fn resolve_refs_with_state_and_remote(
    resources: &mut [Resource],
    bindings: &ResolvedBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), ResolutionError> {
    // Save dependency bindings before resolution destroys ResourceRef values.
    // This metadata is used by plan tree building to recover parent-child
    // relationships (see build_plan_tree in display.rs and app.rs).
    for resource in resources.iter_mut() {
        let deps = crate::deps::get_resource_value_ref_dependencies(crate::parser::ResourceRef::<
            '_,
            crate::resource::ModuleSource,
            NoPlaceholder,
            NoPlaceholder,
            crate::parser::ResolvedDeferredForPhase<
                NoPlaceholder,
                NoPlaceholder,
                AbsoluteBindingAddress,
            >,
            AbsoluteBindingAddress,
        >::Resource(resource));
        if !deps.is_empty() {
            resource.dependencies.value_bindings = deps.into_iter().collect();
        }
    }

    // Resolve ResourceRef values in all resources. Stay in `IndexMap`
    // so the user's authored attribute order survives resolution
    // (#2222).
    for resource in resources.iter_mut() {
        let mut resolved_attrs: indexmap::IndexMap<String, Value> = indexmap::IndexMap::new();
        for (key, value) in &resource.attributes {
            let resolved = resolve_required_ref_value(value, bindings, config)
                .map_err(|error| error.at_resource_attribute(resource, key))?;
            resolved_attrs.insert(key.clone(), resolved);
        }
        resource.attributes = resolved_attrs;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Typed resolver entry points (#3175 / typestate split)
// ---------------------------------------------------------------------------

/// Pre-apply path: resolve `ResourceRef` values across a slice of
/// `Resource`s.
///
/// carina#3248: compositions and data sources are first-class binding
/// sources on the pre-apply path. `bindings` must therefore include
/// all kinds the configuration declares, via
/// [`ResolvedBindings::pre_apply`]. A managed attribute referencing
/// `<module_instance>.<attr>` (a composition binding) chains through the
/// composition's attribute map to the managed sibling literal that backs
/// it. The earlier "wait / upstream-state passthrough" guidance for
/// this shape (referring to cross-stack consumption) does not apply
/// to same-stack module attribute references — those resolve through
/// the in-process composition binding directly.
pub fn resolve_managed_refs_with_state_and_remote(
    managed: &mut [Resource],
    bindings: &ResolvedBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), ResolutionError> {
    resolve_refs_with_state_and_remote(managed, bindings, config)
}

/// Resolve desired expression roots after upstream loading and before provider
/// I/O. Keep authored inputs intact for dependency tracking and later resolution
/// against refreshed local values. Optionality is decided by the value resolver.
pub fn resolve_loaded_inputs<E>(
    parsed: &crate::parser::ExpandedFile<E>,
    remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), ResolutionError>
where
    E: crate::parser::ExportParamLike<NoPlaceholder, AbsoluteBindingAddress> + Clone,
{
    if remote_bindings.is_empty() {
        return Ok(());
    }
    let wait_aliases = parsed
        .wait_bindings
        .iter()
        .map(crate::binding_index::WaitAliasSpec::from)
        .collect::<Vec<_>>();
    let bindings = ResolvedBindings::pre_data_source_read_live(
        crate::binding_index::LivePreDataSourceReadInputs {
            managed: &parsed.resources,
            compositions: &parsed.compositions,
            data_sources: &parsed.data_sources,
            managed_current: &HashMap::new(),
            remote_bindings,
            wait_aliases: &wait_aliases,
        },
    );
    for deferred in parsed.deferred_for_expressions().iter() {
        resolve_deferred_ref_value(&deferred.iterable, &bindings, config)?;
    }
    // Materialize bodies whose iterable is known from loaded inputs. The
    // existing expander selects module conditionals and substitutes loop slots;
    // empty loops therefore have no required child values to resolve.
    let mut expanded = parsed.clone();
    expanded.expand_deferred_for_expressions(&bindings.project_iterable_bindings(), config)?;
    let crate::parser::ExpandedFile {
        providers,
        resources,
        data_sources,
        compositions,
        variables: _variables, // Unused bindings are allowed; consumers carry their values.
        uses: _uses,           // Module paths and aliases contain no value expressions.
        module_calls: _module_calls, // Expanded compositions retain outputs and bound constraints.
        arguments,
        attribute_params,
        export_params,
        backend,
        state_blocks,
        user_functions: _user_functions, // Bodies and defaults are checked through call sites in consumer roots.
        upstream_states: _upstream_states, // Source paths and binding addresses are literals.
        wait_bindings: _wait_bindings, // Predicates contain a local target and a closed scalar RHS.
        requires,
        structural_bindings: _structural_bindings, // Binding addresses only.
        parser_binding_metadata: _parser_binding_metadata, // Type/dependency evidence mirrors the checked roots.
        parsed_binding_uses: _parsed_binding_uses, // Retained use-site evidence mirrors the checked roots.
        warnings: _warnings,                       // Diagnostics contain no expressions.
        deferred_for_phase,
        template_placeholder: _template_placeholder, // PhantomData has no runtime values.
        deferred_module_ifs,
        authored_inputs: _authored_inputs, // Immutable admission evidence mirrors the checked roots.
        expansion_trace: _expansion_trace, // Expansion provenance, not expression roots.
    } = &expanded;
    for provider in providers {
        provider.try_map_value_stage(&mut |value| {
            resolve_deferred_ref_value(value, &bindings, config)
        })?;
    }
    for resource in resources {
        resolve_managed_refs_with_state_and_remote(
            std::slice::from_mut(&mut resource.clone()),
            &bindings,
            config,
        )?;
    }
    for source in data_sources {
        resolve_data_source_refs(std::slice::from_mut(&mut source.clone()), &bindings, config)?;
    }
    for composition in compositions {
        // Constraints consume their bound operands even when no module body or
        // output reads the argument. Unused arguments are not expression roots.
        for constraint in &composition.signature.pending_constraints {
            for (_, _, value) in constraint.expression().bound_arguments() {
                resolve_deferred_ref_value(value, &bindings, config)?;
            }
        }
        for attribute in composition.signature.attributes.values() {
            if let Some(value) = attribute.value() {
                resolve_deferred_ref_value(&value, &bindings, config)?;
            }
        }
    }
    for argument in arguments {
        if let Some(value) = &argument.default {
            resolve_deferred_ref_value(value, &bindings, config)?;
        }
        for validation in &argument.validations {
            for (_, _, value) in validation.condition.bound_arguments() {
                resolve_deferred_ref_value(value, &bindings, config)?;
            }
        }
    }
    for attribute in attribute_params {
        if let Some(value) = attribute
            .value
            .as_ref()
            .and_then(crate::parser::BoundaryExpression::value)
        {
            resolve_deferred_ref_value(value, &bindings, config)?;
        }
    }
    for export in export_params {
        if let Some(value) = export.value() {
            resolve_deferred_ref_value(value, &bindings, config)?;
        }
    }
    if let Some(backend) = backend {
        for value in backend.attributes.values() {
            resolve_deferred_ref_value(value, &bindings, config)?;
        }
    }
    for block in state_blocks {
        if let crate::parser::StateBlock::Import { id, .. } = block {
            resolve_deferred_ref_value(id, &bindings, config)?;
        }
    }
    for require in requires {
        for (_, _, value) in require.condition.bound_arguments() {
            resolve_deferred_ref_value(value, &bindings, config)?;
        }
    }
    let template_bindings = bindings.with_placeholder_type()?;
    for deferred in deferred_for_phase.expressions.iter() {
        resolve_deferred_ref_value(&deferred.iterable, &bindings, config)?;
        // Loop slots and local apply-time reads remain pending. Upstream misses
        // are definitive even when the iterable cannot yet materialize a child.
        for value in deferred.attributes().values() {
            resolve_deferred_ref_value(value, &template_bindings, config)?;
        }
    }
    for deferred in deferred_module_ifs {
        resolve_deferred_ref_value(deferred.condition().value(), &bindings, config)?;
        for branch in deferred.branches() {
            match branch {
                crate::parser::DeferredIfBody::Resource(resource) => {
                    resolve_managed_refs_with_state_and_remote(
                        std::slice::from_mut(&mut *resource.clone()),
                        &bindings,
                        config,
                    )?;
                }
                crate::parser::DeferredIfBody::DataSource(source) => {
                    resolve_data_source_refs(
                        std::slice::from_mut(&mut *source.clone()),
                        &bindings,
                        config,
                    )?;
                }
                crate::parser::DeferredIfBody::ModuleCall(call) => {
                    for (_, argument) in call.arguments() {
                        argument.try_visit_values(&mut |value| {
                            resolve_deferred_ref_value(value, &bindings, config).map(|_| ())
                        })?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Resolve `ResourceRef` values in a slice of [`DataSource`]s against
/// a pre-built `ResolvedBindings` view (carina#3248).
///
/// Data sources are read-only; their input attributes (`read aws.iam.user
/// { user_name = some_let.name }`) reference managed resources, compositions,
/// or other data sources, so the binding map the caller passes must
/// include all kinds via [`ResolvedBindings::pre_apply`]. Each data
/// source's `dependency_bindings` is recorded before resolution
/// destroys the `ResourceRef` values, mirroring [`resolve_refs_with_state_and_remote`].
pub fn resolve_data_source_refs(
    data_sources: &mut [DataSource],
    bindings: &ResolvedBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), ResolutionError> {
    for data_source in data_sources.iter_mut() {
        let deps =
            crate::deps::get_resource_value_ref_dependencies(crate::parser::ResourceRef::<
                '_,
                crate::resource::ModuleSource,
                NoPlaceholder,
                NoPlaceholder,
                crate::parser::ResolvedDeferredForPhase<
                    NoPlaceholder,
                    NoPlaceholder,
                    AbsoluteBindingAddress,
                >,
                AbsoluteBindingAddress,
            >::DataSource(data_source));
        if !deps.is_empty() {
            data_source.dependencies.value_bindings = deps.into_iter().collect();
        }
    }
    for data_source in data_sources.iter_mut() {
        let mut resolved_attrs: IndexMap<String, Value> = IndexMap::new();
        for (key, value) in &data_source.attributes {
            let resolved = resolve_required_ref_value(value, bindings, config)
                .map_err(|error| error.at_public_slot(&data_source.authored_slots, key))?;
            resolved_attrs.insert(key.clone(), resolved);
        }
        data_source.attributes = resolved_attrs;
    }
    Ok(())
}

/// Post-apply path: resolve `ResourceRef` values across a slice of
/// `LiveComposition`s using a `ResolvedBindings` view that the caller
/// has already built against the post-apply state.
///
/// Calling this against pre-apply state would re-introduce the
/// #3169 exports-drift bug, so the caller is responsible for the
/// post-apply ordering. The signature is structurally distinct from
/// [`resolve_managed_refs_with_state_and_remote`] (takes a built
/// bindings view, not the raw state inputs) to make accidental
/// pre-apply use harder to write.
///
/// `dependency_bindings` is left untouched: composition→resource edges are
/// already recorded during the pre-apply pass, and the post-apply
/// resolution only needs to materialise the attribute values.
pub fn resolve_live_composition_refs_post_apply(
    compositions: &mut [LiveComposition],
    bindings: &ResolvedBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), ResolutionError> {
    for v in compositions.iter_mut() {
        v.signature.attributes =
            resolve_composition_attributes(&v.signature.attributes, bindings, config)?;
    }
    Ok(())
}

pub fn resolve_saved_composition_refs_post_apply(
    compositions: &mut [crate::resource::SavedComposition<crate::resource::NoPlaceholder>],
    bindings: &ResolvedBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<(), ResolutionError> {
    for composition in compositions {
        composition.signature.attributes =
            resolve_composition_attributes(&composition.signature.attributes, bindings, config)?;
    }
    Ok(())
}

trait RuntimeCompositionAttribute: Sized + Clone {
    fn runtime_value(&self) -> Option<Value>;
    fn with_runtime_value(&self, value: crate::resource::PublicValue) -> Self;
}

impl RuntimeCompositionAttribute for crate::resource::LiveCompositionAttribute {
    fn runtime_value(&self) -> Option<Value> {
        self.value()
    }

    fn with_runtime_value(&self, value: crate::resource::PublicValue) -> Self {
        self.with_value(value)
    }
}

impl RuntimeCompositionAttribute
    for crate::resource::SavedCompositionAttribute<crate::resource::NoPlaceholder>
{
    fn runtime_value(&self) -> Option<Value> {
        Some(self.to_value())
    }

    fn with_runtime_value(&self, value: crate::resource::PublicValue) -> Self {
        self.with_value(value)
    }
}

fn resolve_composition_attributes<A: RuntimeCompositionAttribute>(
    attributes: &IndexMap<String, A>,
    bindings: &ResolvedBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<IndexMap<String, A>, ResolutionError> {
    attributes
        .iter()
        .map(|(key, attribute)| {
            // Reify the typed attribute into a value, resolve it, then
            // reclassify it in the same lifecycle. A forwarded reference that
            // resolves to a literal becomes derived; one that remains a
            // reference stays forwarded.
            let Some(value) = attribute.runtime_value() else {
                return Ok((key.clone(), attribute.clone()));
            };
            let resolved = crate::resource::PublicValue::admit(resolve_deferred_ref_value(
                &value, bindings, config,
            )?)?;
            Ok((key.clone(), attribute.with_runtime_value(resolved)))
        })
        .collect()
}

/// Resolve display/import metadata while deferring managed absence and failed
/// live expressions. Typed upstream and public-boundary errors still propagate.
pub fn resolve_deferred_value_for_plan(
    value: &Value,
    bindings: &ResolvedBindings,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Value, ResolutionError> {
    let resolved =
        match resolve_ref_value(value, bindings, config).map(ResolvedExpression::deferred) {
            Ok(value) => value,
            Err(error)
                if error.is_public_boundary_error()
                    || error.is_missing_upstream_export()
                    || error.is_missing_managed_attribute()
                    || error.is_reference_cycle()
                    || error.provider_function_error().is_some() =>
            {
                return Err(error);
            }
            Err(
                error @ (ResolutionError::ProviderFunction(_)
                | ResolutionError::UnavailableSecret(_)
                | ResolutionError::SecretInPublicPosition(_)
                | ResolutionError::CollectionPayload(_)
                | ResolutionError::MissingUpstreamExport { .. }
                | ResolutionError::ReferenceCycle { .. }
                | ResolutionError::MissingManagedAttribute { .. }),
            ) => return Err(error),
            Err(
                ResolutionError::Message(_)
                | ResolutionError::InsideSecret { .. }
                | ResolutionError::Knowledge(_)
                | ResolutionError::AdmissionConstraints(_)
                | ResolutionError::DeferredForExpansion(_)
                | ResolutionError::Context { .. },
            ) => value.clone(),
        };
    Ok(resolved)
}

/// Recursively resolve a single Value, replacing ResourceRef with the referenced value.
///
/// Missing exports in a loaded upstream are errors in required positions.
/// Other references that are not yet available are returned as-is.
/// Returns an error if a builtin function fails with fully-resolved arguments.
pub fn resolve_ref_value<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<ResolvedExpression<Value<P, B>>, ResolutionError> {
    resolve_ref_value_inner(value, bindings, RuntimeContext::Session(config))
}

/// Resolve an authored resource attribute or data-source input.
pub fn resolve_required_ref_value<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Value<P, B>, ResolutionError> {
    resolve_ref_value(value, bindings, config)?.required()
}

pub(crate) fn resolve_deferred_ref_value<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Value<P, B>, ResolutionError> {
    Ok(resolve_ref_value(value, bindings, config)?.deferred())
}

/// Project binding data without evaluating user functions. Their annotated
/// call nodes remain values that must be checked by a runtime session.
pub(crate) fn project_ref_value_status<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    context: &crate::parser::ProviderContext,
) -> Result<ResolvedExpression<ExpressionResolution<P, B>>, ResolutionError> {
    resolve_ref_value_status_inner(value, bindings, RuntimeContext::Projection(context), false)
}

pub(crate) fn project_deferred_ref_value_status<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    context: &crate::parser::ProviderContext,
) -> Result<ExpressionResolution<P, B>, ResolutionError> {
    project_ref_value_status(value, bindings, context).map(ResolvedExpression::deferred)
}

#[derive(Clone, Copy)]
pub(crate) enum RuntimeContext<'a> {
    Session(&'a dyn crate::validation::deferred_types::ProviderTypeCheckContext),
    Projection(&'a crate::parser::ProviderContext),
}

impl<'a> RuntimeContext<'a> {
    fn catalog(self) -> &'a crate::parser::ProviderContext {
        match self {
            Self::Session(session) => session.catalog(),
            Self::Projection(context) => context,
        }
    }
}

/// Three-state lookup/evaluation result. The payloads retain the evidence
/// appropriate to each boundary, including borrowed binding snapshots.
/// A missing value is not interchangeable with an incomplete snapshot.
#[derive(Debug, Clone)]
pub enum ValueResolution<T = Value, A = AbsenceWitness, U = T> {
    Present(T),
    Absent(A),
    Unknown(U),
}

/// Expression resolution retains an absence witness in the binding domain.
pub type ExpressionResolution<P = NoPlaceholder, B = AbsoluteBindingAddress> =
    ValueResolution<Value<P, B>, AbsenceWitness<B>>;

impl<T: crate::resource::DifferEq, A: PartialEq, U: crate::resource::DifferEq>
    crate::resource::DifferEq for ValueResolution<T, A, U>
{
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Present(left_0), Self::Present(right_0)) => {
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            (Self::Absent(left_0), Self::Absent(right_0)) => left_0 == right_0,
            (Self::Unknown(left_0), Self::Unknown(right_0)) => {
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            (Self::Present(_left_0), Self::Absent(_right_0)) => false,
            (Self::Present(_left_0), Self::Unknown(_right_0)) => false,
            (Self::Absent(_left_0), Self::Present(_right_0)) => false,
            (Self::Absent(_left_0), Self::Unknown(_right_0)) => false,
            (Self::Unknown(_left_0), Self::Present(_right_0)) => false,
            (Self::Unknown(_left_0), Self::Absent(_right_0)) => false,
        }
    }
}

/// The single plan-time reference decision. Consumers supply expression
/// evaluation, but binding definitiveness and selection are decided here.
pub(crate) enum PlanReferenceResolution<P: PlaceholderKind, B: BindingAddress> {
    Present(Value<P, B>),
    Pending(crate::resource::knowledge::Phase),
    Absent(BindingAttributeAbsence<B>),
    SelectionError {
        error: ValueAccessError,
        absence_is_definitive: bool,
    },
}
pub(crate) enum ReferenceEvaluation<P: PlaceholderKind, B: BindingAddress> {
    Known(Value<P, B>),
    Pending(crate::resource::knowledge::Phase),
}
pub(crate) enum ReferenceError<E> {
    Evaluation(E),
    Historical(crate::resource::UnavailableSecretError),
}

// The evaluator receives the number of access segments already selected, or
// None for a definitive whole binding that needs no recursive resolution.
pub(crate) fn plan_reference_status<P: PlaceholderKind, B: BindingAddress, E>(
    binding: &B,
    selection: Option<&crate::resource::AccessPath<B>>,
    bindings: &ResolvedBindings<P, B>,
    mut evaluate: impl FnMut(Value<P, B>, Option<usize>) -> Result<ReferenceEvaluation<P, B>, E>,
) -> Result<PlanReferenceResolution<P, B>, ReferenceError<E>> {
    use crate::resource::knowledge::Phase;
    let pending = || PlanReferenceResolution::Pending(Phase::Apply);
    let Some(attributes) = bindings.get(binding.as_str()) else {
        return Ok(pending());
    };
    let Some(path) = selection else {
        if !bindings.binding_is_fully_definitive(binding.as_str()) {
            return Ok(pending());
        }
        let mut keys = attributes.keys().collect::<Vec<_>>();
        keys.sort();
        let values = keys
            .into_iter()
            .map(|key| {
                attributes[key]
                    .to_value_at(format!("{binding}.{key}"))
                    .map(|value| (key.clone(), value))
            })
            .collect::<Result<_, _>>()
            .map_err(ReferenceError::Historical)?;
        return evaluate(Value::Concrete(ConcreteValue::Map(values)), None)
            .map(|read| match read {
                ReferenceEvaluation::Known(value) => PlanReferenceResolution::Present(value),
                ReferenceEvaluation::Pending(phase) => PlanReferenceResolution::Pending(phase),
            })
            .map_err(ReferenceError::Evaluation);
    };
    let attribute = match bindings.lookup_attribute(path) {
        ValueResolution::Present(attribute) => attribute,
        ValueResolution::Absent(absence) => return Ok(PlanReferenceResolution::Absent(absence)),
        ValueResolution::Unknown(()) => return Ok(pending()),
    };
    if !bindings.attribute_value_is_definitive(binding.as_str(), path.attribute()) {
        return Ok(pending());
    }
    let absence_is_definitive =
        bindings.attribute_snapshot_absence_is_definitive(binding.as_str(), path.attribute());
    let selection_error = |error| PlanReferenceResolution::SelectionError {
        error,
        absence_is_definitive,
    };
    let root_path = format!("{}.{}", path.binding(), path.attribute());
    let mut selected_segments = 0;
    let selected = loop {
        match attribute.select_path(
            &path.segments()[..selected_segments],
            &root_path,
            AccessMissPolicy::Error,
        ) {
            Ok(value) => break value,
            Err(crate::resource::SnapshotSelectionError::UnavailableSecret(_))
                if selected_segments < path.segments().len() =>
            {
                selected_segments += 1
            }
            Err(crate::resource::SnapshotSelectionError::UnavailableSecret(error)) => {
                return Err(ReferenceError::Historical(error));
            }
            Err(crate::resource::SnapshotSelectionError::Access(error)) => {
                return Ok(selection_error(error));
            }
            Err(crate::resource::SnapshotSelectionError::DeferredMiss(_)) => return Ok(pending()),
        }
    };
    let mut selected = match evaluate(selected, Some(selected_segments))
        .map_err(ReferenceError::Evaluation)?
    {
        ReferenceEvaluation::Known(value) => value,
        ReferenceEvaluation::Pending(phase) => return Ok(PlanReferenceResolution::Pending(phase)),
    };
    // The root was admitted once. Selecting its children only needs the shallow
    // access operation; it cannot introduce an unevaluated sibling.
    for segment in &path.segments()[selected_segments..] {
        selected = match crate::resource::apply_value_path_segment(
            selected,
            segment.clone(),
            0,
            AccessMissPolicy::Error,
        ) {
            Ok(ValuePathSegmentResult::Resolved(value)) => value,
            Ok(ValuePathSegmentResult::Deferred(_) | ValuePathSegmentResult::DeferredMiss(_)) => {
                return Ok(pending());
            }
            Err(error) => return Ok(selection_error(error)),
        };
    }
    Ok(PlanReferenceResolution::Present(selected))
}

/// Resolve a value while preserving the distinction required by `??`.
pub fn resolve_ref_value_status<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<ResolvedExpression<ExpressionResolution<P, B>>, ResolutionError> {
    resolve_ref_value_status_inner(value, bindings, RuntimeContext::Session(config), false)
}

pub fn resolve_required_ref_value_status<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<ExpressionResolution<P, B>, ResolutionError> {
    resolve_ref_value_status(value, bindings, config)?.required()
}

/// Select the miss policy for a path-shaped reference. A missing source is not
/// evidence of a partially-known local value, so it uses the strict policy.
fn binding_access_miss_policy<P: PlaceholderKind, B: BindingAddress>(
    binding: &str,
    bindings: &ResolvedBindings<P, B>,
) -> AccessMissPolicy {
    let Some(source) = bindings.source(binding) else {
        return AccessMissPolicy::Error;
    };
    match source {
        BindingValueSource::Managed
        | BindingValueSource::DataSource
        | BindingValueSource::Composition => AccessMissPolicy::Defer,
        BindingValueSource::Upstream => AccessMissPolicy::Error,
        BindingValueSource::WaitAlias { .. } => AccessMissPolicy::Defer,
    }
}

#[derive(Clone, PartialEq, Eq)]
struct BindingReadKey {
    binding: String,
    selection: Option<(String, Vec<crate::resource::PathSegment>)>,
}

impl BindingReadKey {
    fn new<B: BindingAddress>(
        binding: &str,
        selection: Option<&crate::resource::AccessPath<B>>,
        selected_segments: usize,
    ) -> Self {
        Self {
            binding: binding.to_owned(),
            selection: selection.map(|path| {
                (
                    path.attribute().to_owned(),
                    path.segments()[..selected_segments].to_vec(),
                )
            }),
        }
    }
}

impl std::fmt::Display for BindingReadKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.binding)?;
        if let Some((attribute, segments)) = &self.selection {
            write!(f, ".{attribute}")?;
            for segment in segments {
                match segment {
                    crate::resource::PathSegment::Subscript {
                        index: crate::resource::Subscript::Str { key },
                    } if key.is_diagnostic_sensitive() => write!(f, "[<sensitive>]")?,
                    segment => write!(f, "{segment}")?,
                }
            }
        }
        Ok(())
    }
}

// Keep both shared structures together so every nested scope inherits the
// active reads along with the function definition memo.
struct ResolutionState<B: BindingAddress> {
    definitions: crate::value_walk::DefinitionMemo<B>,
    reads: RefCell<Vec<BindingReadKey>>,
}

impl<B: BindingAddress> Default for ResolutionState<B> {
    fn default() -> Self {
        Self {
            definitions: Default::default(),
            reads: Default::default(),
        }
    }
}

impl<B: BindingAddress> ResolutionState<B> {
    fn begin_read(&self, key: BindingReadKey) -> Result<BindingReadGuard<'_>, ResolutionError> {
        let mut reads = self.reads.borrow_mut();
        if let Some(start) = reads.iter().position(|read| read == &key) {
            let mut path = reads[start..]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            path.push(key.to_string());
            return Err(ResolutionError::ReferenceCycle { path });
        }
        reads.push(key);
        Ok(BindingReadGuard(&self.reads))
    }
}

struct BindingReadGuard<'a>(&'a RefCell<Vec<BindingReadKey>>);

impl Drop for BindingReadGuard<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

// All recursive resolution shares state, including across module outputs and
// runtime function evaluations. Managed absence remains local to each scope.
struct ResolutionContext<'a, B: BindingAddress> {
    runtime: RuntimeContext<'a>,
    state: &'a ResolutionState<B>,
    managed_absence: &'a RefCell<Option<ManagedAttributeRead>>,
}
impl<B: BindingAddress> Copy for ResolutionContext<'_, B> {}
impl<B: BindingAddress> Clone for ResolutionContext<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<'a, B: BindingAddress> ResolutionContext<'a, B> {
    fn catalog(self) -> &'a crate::parser::ProviderContext {
        self.runtime.catalog()
    }
}

fn resolve_ref_value_inner<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: RuntimeContext<'_>,
) -> Result<ResolvedExpression<Value<P, B>>, ResolutionError> {
    resolve_in_scope(config, &Default::default(), |context| {
        resolve_ref_value_in(value, bindings, context)
    })
}

fn resolve_ref_value_status_inner<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: RuntimeContext<'_>,
    allow_absent_default: bool,
) -> Result<ResolvedExpression<ExpressionResolution<P, B>>, ResolutionError> {
    resolve_in_scope(config, &Default::default(), |context| {
        resolve_ref_value_status_in(value, bindings, context, allow_absent_default)
    })
}

fn resolve_in_scope<B: BindingAddress, T>(
    runtime: RuntimeContext<'_>,
    state: &ResolutionState<B>,
    evaluate: impl FnOnce(ResolutionContext<'_, B>) -> Result<T, ResolutionError>,
) -> Result<ResolvedExpression<T>, ResolutionError> {
    let managed_absence = RefCell::new(None);
    let value = evaluate(ResolutionContext {
        runtime,
        state,
        managed_absence: &managed_absence,
    })?;
    Ok(match managed_absence.into_inner() {
        Some(absence) => ResolvedExpression::ManagedAbsence {
            pending: value,
            absence,
        },
        None => ResolvedExpression::Value(value),
    })
}

enum HistoricalSelectionError {
    Access(ValueAccessError),
    Resolution(ResolutionError),
}

/// A module output is its own expression position. Its unresolved managed
/// reads remain values instead of becoming failures of the outer consumer.
fn resolve_binding_value<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    read: BindingReadKey,
    bindings: &ResolvedBindings<P, B>,
    config: ResolutionContext<'_, B>,
) -> Result<Value<P, B>, ResolutionError> {
    use crate::binding_index::BindingExpressionPosition;
    let Some(source) = bindings.source(&read.binding) else {
        return Ok(value.clone());
    };
    let _read = config.state.begin_read(read)?;
    match source.expression_position() {
        BindingExpressionPosition::Enclosing => resolve_ref_value_in(value, bindings, config),
        BindingExpressionPosition::ModuleOutput => {
            resolve_in_scope(config.runtime, config.state, |scope| {
                resolve_ref_value_in(value, bindings, scope)
            })
            .map(ResolvedExpression::deferred)
        }
    }
}

/// The sole attribute-to-public projection. Complete selection precedes
/// admission, so a public sibling never requires admitting its protected parent.
pub(crate) fn project_public_binding_read<P: PlaceholderKind, B: BindingAddress>(
    binding: &Value<P, B>,
    complete_path: &[crate::resource::PathSegment],
    policy: AccessMissPolicy,
) -> Result<crate::resource::PublicValue<P, B>, ResolutionError> {
    let mut selected = binding.clone();
    for step in complete_path {
        selected = crate::resource::apply_value_path_segment(selected, step.clone(), 0, policy)?
            .into_value()?;
    }
    crate::resource::PublicValue::admit(selected).map_err(Into::into)
}

fn authored_read_error<B: BindingAddress>(
    error: ResolutionError,
    path: &crate::resource::AccessPath<B>,
) -> ResolutionError {
    match path.reference_locations() {
        Some(locations) => error.with_context(
            crate::parser::Located::new(locations.occurrence().clone(), "").to_string(),
        ),
        None => error,
    }
}

impl<B: BindingAddress> BindingAttributeAbsence<B> {
    fn observe_required_read(
        self,
        path: &crate::resource::AccessPath<B>,
        config: ResolutionContext<'_, B>,
    ) -> Result<Option<AbsenceWitness<B>>, ResolutionError> {
        match self {
            Self::Managed {
                witness,
                producer,
                reason,
                mode,
            } => {
                config
                    .managed_absence
                    .borrow_mut()
                    .get_or_insert_with(|| ManagedAttributeRead {
                        binding: path.binding().to_owned(),
                        attribute: path.attribute().to_owned(),
                        producer,
                        reason,
                        mode,
                        location: path
                            .reference_locations()
                            .map(|locations| locations.occurrence().clone()),
                    });
                Ok(Some(witness.into_fallback()))
            }
            Self::Upstream(_) => Err(authored_read_error(
                ResolutionError::MissingUpstreamExport {
                    binding: path.binding().to_owned(),
                    export: path.attribute().to_owned(),
                },
                path,
            )),
            Self::OtherLocal(witness) => Ok(Some(witness)),
            Self::PendingRequired(_) => Ok(None),
        }
    }
}

/// Resolve ordinary expressions before applying access steps, as for live
/// bindings. If a hash blocks whole-attribute conversion, select the requested
/// subtree first so unrelated historical evidence remains opaque.
fn resolve_public_binding_selection<P: PlaceholderKind, B: BindingAddress>(
    attribute: &crate::resource::SnapshotValue<P, B>,
    path: &crate::resource::AccessPath<B>,
    bindings: &ResolvedBindings<P, B>,
    config: ResolutionContext<'_, B>,
    policy: AccessMissPolicy,
) -> Result<Option<crate::resource::PublicValue<P, B>>, HistoricalSelectionError> {
    let root_path = format!("{}.{}", path.binding(), path.attribute());
    // Find the first selectable subtree that can cross the checked conversion.
    // Resolve its live expressions before applying the remaining access steps.
    // In particular, a hash sibling must not change deferral behavior beneath
    // an ordinary child selected from the same historical container.
    let mut selected_segments = 0;
    let selected = loop {
        match attribute.select_path(&path.segments()[..selected_segments], &root_path, policy) {
            Ok(value) => break value,
            Err(crate::resource::SnapshotSelectionError::UnavailableSecret(_))
                if selected_segments < path.segments().len() =>
            {
                selected_segments += 1;
            }
            Err(crate::resource::SnapshotSelectionError::UnavailableSecret(error)) => {
                return Err(HistoricalSelectionError::Resolution(error.into()));
            }
            Err(crate::resource::SnapshotSelectionError::Access(error)) => {
                return Err(HistoricalSelectionError::Access(error));
            }
            Err(crate::resource::SnapshotSelectionError::DeferredMiss(_)) => return Ok(None),
        }
    };
    let mut resolved = resolve_binding_value(
        &selected,
        BindingReadKey::new(path.binding(), Some(path), selected_segments),
        bindings,
        config,
    )
    .map_err(HistoricalSelectionError::Resolution)?;
    for segment in &path.segments()[selected_segments..] {
        selected_segments += 1;
        resolved =
            match crate::resource::apply_value_path_segment(resolved, segment.clone(), 0, policy) {
                Ok(ValuePathSegmentResult::Resolved(next)) => resolve_binding_value(
                    &next,
                    BindingReadKey::new(path.binding(), Some(path), selected_segments),
                    bindings,
                    config,
                )
                .map_err(HistoricalSelectionError::Resolution)?,
                Ok(
                    ValuePathSegmentResult::Deferred(_) | ValuePathSegmentResult::DeferredMiss(_),
                ) => {
                    return Ok(None);
                }
                Err(error) => return Err(HistoricalSelectionError::Access(error)),
            };
    }
    // Creation intent belongs to the producer. Keep the consumer's reference
    // using the existing deferred-selection path until the producer publishes
    // its value; copying this leaf would turn a consumer into another producer.
    // PendingReRead remains an observed unknown with its existing semantics.
    if matches!(
        resolved,
        Value::Deferred(DeferredValue::Unknown(
            crate::resource::ApplyTimeUnknown::PendingPrefixName(_)
        ))
    ) {
        return Ok(None);
    }
    Ok(Some(
        project_public_binding_read(&resolved, &[], policy)
            .map_err(HistoricalSelectionError::Resolution)?,
    ))
}

fn resolve_plan_reference<P: PlaceholderKind, B: BindingAddress>(
    original: &Value<P, B>,
    binding: &B,
    selection: Option<&crate::resource::AccessPath<B>>,
    bindings: &ResolvedBindings<P, B>,
    config: ResolutionContext<'_, B>,
    allow_absent_default: bool,
) -> Result<ExpressionResolution<P, B>, ResolutionError> {
    use crate::resource::knowledge::{Classification, KnowledgeContext, Phase};
    let status = plan_reference_status(binding, selection, bindings, |value, selected_segments| {
        let value = if let Some(selected_segments) = selected_segments {
            resolve_binding_value(
                &value,
                BindingReadKey::new(binding.as_str(), selection, selected_segments),
                bindings,
                config,
            )?
        } else {
            value
        };
        let classification = value
            .knowledge(&KnowledgeContext::plan(bindings))
            .map(|proof| proof.into_classification())?;
        let phase = if classification.apply_required() {
            Phase::Apply
        } else {
            Phase::Plan
        };
        let known = matches!(classification, Classification::Known(_));
        if let Some(error) = classification.failure() {
            return Err(ResolutionError::from(error));
        }
        Ok(if known {
            ReferenceEvaluation::Known(value)
        } else {
            ReferenceEvaluation::Pending(phase)
        })
    })
    .map_err(|error| match error {
        ReferenceError::Evaluation(error) => error,
        ReferenceError::Historical(error) => error.into(),
    })?;
    match status {
        PlanReferenceResolution::Present(value) => {
            let value = project_public_binding_read(&value, &[], AccessMissPolicy::Error).map_err(
                |error| {
                    selection.map_or_else(
                        || error.clone(),
                        |path| authored_read_error(error.clone(), path),
                    )
                },
            )?;
            Ok(ValueResolution::Present(value.into_value()))
        }
        PlanReferenceResolution::Pending(_) => Ok(ValueResolution::Unknown(original.clone())),
        PlanReferenceResolution::Absent(absence) => match selection {
            Some(path) if !allow_absent_default => {
                Ok(match absence.observe_required_read(path, config)? {
                    Some(witness) => ValueResolution::Absent(witness),
                    None => ValueResolution::Unknown(original.clone()),
                })
            }
            Some(_) | None => Ok(ValueResolution::Absent(absence.into_witness())),
        },
        PlanReferenceResolution::SelectionError {
            error,
            absence_is_definitive,
        } => {
            let miss_policy = if allow_absent_default {
                AccessMissPolicy::Defer
            } else {
                binding_access_miss_policy(binding.as_str(), bindings)
            };
            match (miss_policy, AbsenceWitness::selection_miss(&error)) {
                (AccessMissPolicy::Defer, Some(witness)) if absence_is_definitive => {
                    Ok(ValueResolution::Absent(witness))
                }
                (AccessMissPolicy::Defer, Some(_)) => {
                    Ok(ValueResolution::Unknown(original.clone()))
                }
                (AccessMissPolicy::Error, _) | (AccessMissPolicy::Defer, None) => Err(error
                    .format_for_path(
                        &selection
                            .map(ToString::to_string)
                            .unwrap_or_else(|| binding.to_string()),
                    )
                    .into()),
            }
        }
    }
}

fn resolve_ref_value_status_in<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: ResolutionContext<'_, B>,
    allow_absent_default: bool,
) -> Result<ExpressionResolution<P, B>, ResolutionError> {
    match value {
        Value::Deferred(DeferredValue::ModuleIf(_)) => Err(
            "unresolved module-template conditional reached runtime resolver"
                .to_string()
                .into(),
        ),
        Value::Deferred(DeferredValue::Coalesce {
            value: left,
            default,
        }) => {
            let left_resolution = if let Some(operand) = left.optional_operand() {
                resolve_ref_value_status_in(operand.value(), bindings, config, true)?
            } else {
                resolve_required_value_status(left, bindings, config)?
            };
            match left_resolution {
                ValueResolution::Present(selected) => {
                    match selected
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::plan(
                            bindings,
                        ))
                        .map(|proof| proof.into_classification())
                        .map_err(ResolutionError::from)?
                    {
                        crate::resource::knowledge::Classification::Known(proof) => {
                            Ok(ValueResolution::Present(
                                crate::resource::knowledge::take_present(proof),
                            ))
                        }
                        crate::resource::knowledge::Classification::Failed(value) => {
                            Err(value.error().into())
                        }
                        crate::resource::knowledge::Classification::ShapeKnown(_)
                        | crate::resource::knowledge::Classification::Pending(_) => Ok(
                            ValueResolution::Unknown(Value::Deferred(DeferredValue::Coalesce {
                                value: Box::new(selected),
                                default: default.clone(),
                            })),
                        ),
                    }
                }
                ValueResolution::Absent(_witness)
                    if allow_absent_default && default.optional_operand().is_some() =>
                {
                    resolve_ref_value_status_in(default, bindings, config, true)
                }
                ValueResolution::Absent(witness) => {
                    crate::resource::knowledge::take_fallback(witness, || {
                        match resolve_required_value_status(default, bindings, config)? {
                            ValueResolution::Present(value) | ValueResolution::Unknown(value) => {
                                Ok(value)
                            }
                            ValueResolution::Absent(_) => {
                                unreachable!("required resolution cannot produce absence")
                            }
                        }
                    })
                    .and_then(|selected| {
                        match selected
                            .knowledge(&crate::resource::knowledge::KnowledgeContext::plan(
                                bindings,
                            ))
                            .map(|proof| proof.into_classification())
                        {
                            Ok(crate::resource::knowledge::Classification::Known(_)) => {
                                Ok(ValueResolution::Present(selected))
                            }
                            Ok(
                                crate::resource::knowledge::Classification::ShapeKnown(_)
                                | crate::resource::knowledge::Classification::Pending(_),
                            ) => Ok(ValueResolution::Unknown(selected)),
                            Ok(crate::resource::knowledge::Classification::Failed(value)) => {
                                Err(value.error().into())
                            }
                            Err(error) => Err(error.into()),
                        }
                    })
                }
                ValueResolution::Unknown(_) => {
                    // Value presence still requires Known. A definitive
                    // reference can nevertheless expose collection membership:
                    // retain that classified shape inside the unresolved
                    // coalesce for the PlanIterable consumer, without selecting
                    // either operand or granting a known-value proof.
                    let shape = match left.as_ref() {
                        Value::Deferred(DeferredValue::ResourceRef { path })
                            if bindings.attribute_value_is_definitive(
                                path.binding(),
                                path.attribute(),
                            ) =>
                        {
                            let selected = resolve_ref_value_in(left, bindings, config)?;
                            match selected
                                .knowledge(&crate::resource::knowledge::KnowledgeContext::plan(
                                    bindings,
                                ))
                                .map(|proof| proof.into_classification())
                                .map_err(ResolutionError::from)?
                            {
                                crate::resource::knowledge::Classification::ShapeKnown(shape) => {
                                    Some(shape.to_value())
                                }
                                crate::resource::knowledge::Classification::Known(_)
                                | crate::resource::knowledge::Classification::Pending(_)
                                | crate::resource::knowledge::Classification::Failed(_) => None,
                            }
                        }
                        Value::Deferred(DeferredValue::Secret(_)) => None,
                        Value::Concrete(_)
                        | Value::Deferred(
                            DeferredValue::ModuleIf(_)
                            | DeferredValue::Interpolation(_)
                            | DeferredValue::IntegerArithmetic(_)
                            | DeferredValue::FunctionCall { .. }
                            | DeferredValue::ResolvedFunctionCall { .. }
                            | DeferredValue::BindingRef { .. }
                            | DeferredValue::Access(_)
                            | DeferredValue::ProviderFunction(_)
                            | DeferredValue::Unknown(_)
                            | DeferredValue::Placeholder(_)
                            | DeferredValue::Unavailable { .. }
                            | DeferredValue::Coalesce { .. }
                            | DeferredValue::ResourceRef { .. },
                        ) => None,
                        crate::resource::Value::Reference(never) => {
                            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(
                                never,
                            ) {}
                        }
                        crate::resource::Value::Conversion(never) => {
                            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(
                                never,
                            ) {}
                        }
                    };
                    Ok(ValueResolution::Unknown(match shape {
                        Some(shape) => Value::Deferred(DeferredValue::Coalesce {
                            value: Box::new(shape),
                            default: default.clone(),
                        }),
                        None => value.clone(),
                    }))
                }
            }
        }
        Value::Deferred(DeferredValue::ResourceRef { path }) => resolve_plan_reference(
            value,
            path.binding_address(),
            Some(path),
            bindings,
            config,
            allow_absent_default,
        ),
        Value::Deferred(DeferredValue::BindingRef { binding }) => {
            resolve_plan_reference(value, binding, None, bindings, config, allow_absent_default)
        }
        Value::Deferred(DeferredValue::Access(access)) => {
            let resolved_base = match resolve_ref_value_status_in(
                access.base(),
                bindings,
                config,
                allow_absent_default,
            )? {
                ValueResolution::Present(value) => value,
                ValueResolution::Absent(witness) => return Ok(ValueResolution::Absent(witness)),
                ValueResolution::Unknown(_) => {
                    return Ok(ValueResolution::Unknown(value.clone()));
                }
            };
            match access.rebuild_result(
                resolved_base,
                access.step().clone(),
                AccessMissPolicy::Error,
            ) {
                Ok(ValuePathSegmentResult::Resolved(value)) => {
                    resolve_ref_value_status_in(&value, bindings, config, allow_absent_default)
                }
                Ok(
                    ValuePathSegmentResult::Deferred(_) | ValuePathSegmentResult::DeferredMiss(_),
                ) => Ok(ValueResolution::Unknown(value.clone())),
                Err(error) => {
                    match crate::resource::knowledge::AbsenceWitness::selection_miss(&error) {
                        Some(witness) => Ok(ValueResolution::Absent(witness)),
                        None => Err(error
                            .format_for_path(&crate::value::format_value(value))
                            .into()),
                    }
                }
            }
        }
        Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_)) => {
            Ok(ValueResolution::Unknown(value.clone()))
        }
        Value::Deferred(DeferredValue::Unavailable { name, reason, .. }) => {
            Err(format!("{name}(): {reason}").into())
        }
        Value::Concrete(_)
        | Value::Deferred(
            DeferredValue::Interpolation(_)
            | DeferredValue::IntegerArithmetic(_)
            | DeferredValue::FunctionCall { .. }
            | DeferredValue::ResolvedFunctionCall { .. }
            | DeferredValue::Secret(_),
        ) => {
            let resolved = resolve_ref_value_in(value, bindings, config)?;
            if !resolved
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .is_ok_and(|value| value.into_known().is_ok())
            {
                Ok(ValueResolution::Unknown(resolved))
            } else {
                Ok(ValueResolution::Present(resolved))
            }
        }
        Value::Deferred(DeferredValue::Placeholder(_)) => {
            Ok(ValueResolution::Unknown(value.clone()))
        }
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
}

/// Resolve a required expression without interpreting a direct miss as the
/// absence of an enclosing coalesce operand.
fn resolve_required_value_status<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: ResolutionContext<'_, B>,
) -> Result<ExpressionResolution<P, B>, ResolutionError> {
    let resolved = resolve_ref_value_in(value, bindings, config)?;
    if resolved
        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
        .map(|proof| proof.into_classification())
        .is_ok_and(|value| value.into_known().is_ok())
    {
        Ok(ValueResolution::Present(resolved))
    } else {
        Ok(ValueResolution::Unknown(resolved))
    }
}

fn locate_user_function_error<B: BindingAddress>(
    function: &crate::parser::UserFunction<B>,
    error: crate::parser::ParseError,
) -> crate::parser::ParseError {
    match &function.body.source_file {
        Some(path) => error.in_file(path.clone()),
        None => error,
    }
}

fn user_function_runtime_error(
    line: usize,
    error: impl Into<ResolutionError>,
) -> crate::parser::ParseError {
    crate::parser::ParseError::from_resolution(error.into(), line)
}

fn function_annotation_site<B: BindingAddress>(
    function: &crate::parser::UserFunction<B>,
    kind: crate::validation::TypeResolutionDeclarationKind,
    name: &str,
    context: String,
) -> crate::validation::deferred_types::ProviderTypeCheckSite {
    use crate::validation::deferred_types::ProviderTypeCheckSite;
    let annotation = crate::validation::TypeResolutionContext::Declaration {
        kind,
        name: name.to_string(),
    };
    let location = function
        .type_annotations
        .iter()
        .find(|finding| finding.detail() == &annotation)
        .expect("function annotation parser provenance")
        .location();
    ProviderTypeCheckSite::new(location.clone(), context)
}

fn evaluate_runtime_user_function<B: BindingAddress>(
    function: &crate::parser::UserFunction<B>,
    args: &[crate::resource::FunctionArgument<crate::resource::ParserPlaceholder, B>],
    bindings: &ResolvedBindings<crate::resource::ParserPlaceholder, B>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    call_line: usize,
) -> Result<Value<crate::resource::ParserPlaceholder, B>, crate::parser::ParseError> {
    evaluate_runtime_user_function_in(
        function,
        args,
        bindings,
        config,
        call_line,
        &Default::default(),
    )
}

fn evaluate_runtime_user_function_in<B: BindingAddress>(
    function: &crate::parser::UserFunction<B>,
    args: &[crate::resource::FunctionArgument<crate::resource::ParserPlaceholder, B>],
    bindings: &ResolvedBindings<crate::resource::ParserPlaceholder, B>,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    call_line: usize,
    state: &ResolutionState<B>,
) -> Result<Value<crate::resource::ParserPlaceholder, B>, crate::parser::ParseError> {
    #[cfg(test)]
    RUNTIME_FUNCTION_DEFINITION_WALK_COUNT.with(|count| count.set(count.get() + 1));
    let managed_absence = RefCell::new(None);
    let runtime = ResolutionContext {
        runtime: RuntimeContext::Session(config),
        state,
        managed_absence: &managed_absence,
    };
    let required = function
        .params
        .iter()
        .filter(|parameter| parameter.default.is_none())
        .count();
    if args.len() < required || args.len() > function.params.len() {
        return Err(user_function_runtime_error(
            call_line,
            format!(
                "function '{}' expects {}..={} argument(s), got {}",
                function.name,
                required,
                function.params.len(),
                args.len()
            ),
        ));
    }

    let provider_config = config;
    let mut substitutions = HashMap::new();
    for (index, parameter) in function.params.iter().enumerate() {
        let argument = match args.get(index) {
            Some(argument) => argument.clone(),
            None => crate::resource::FunctionArgument::from_value(
                parameter
                    .default
                    .clone()
                    .expect("required function arguments were checked"),
            ),
        };
        let argument = argument
            .try_map_value(|value| resolve_ref_value_in(value, bindings, runtime))
            .map_err(|message| user_function_runtime_error(call_line, message))?;
        if let Some(expected) = &parameter.param_type {
            let resolved_parameter = crate::validation::resolve_parameter_type_for_check(
                expected,
                provider_config.catalog(),
            )
            .map_err(|message| {
                user_function_runtime_error(
                    call_line,
                    format!(
                        "function '{}': parameter '{}': {message}",
                        function.name, parameter.name
                    ),
                )
            })?;
            if let (Some(resolved_parameter), Some(handle)) =
                (resolved_parameter.as_ref(), argument.handle())
            {
                crate::validation::check_handle_sink(handle, resolved_parameter).map_err(
                    |error| {
                        user_function_runtime_error(
                            call_line,
                            format!(
                                "function '{}': parameter '{}': {error}",
                                function.name, parameter.name
                            ),
                        )
                    },
                )?;
            } else if argument.pending_parameter().is_none()
                && let Some(value) = argument.value()
                && let Some(resolved_constraints) = (value)
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .ok()
                    .and_then(|value| value.into_known().ok())
            {
                crate::validation::typecheck::TypecheckProviderContext::for_session(
                    provider_config,
                )
                .check_resolved_constraints_at(
                    &resolved_parameter
                        .map_or_else(|| expected.clone(), |resolved| resolved.as_type_expr()),
                    &resolved_constraints,
                    function_annotation_site(
                        function,
                        crate::validation::TypeResolutionDeclarationKind::FunctionParameter,
                        &format!("{}' parameter '{}", function.name, parameter.name),
                        format!(
                            "function '{}' parameter '{}'",
                            function.name, parameter.name
                        ),
                    ),
                )
                .map_err(|error| {
                    user_function_runtime_error(
                        call_line,
                        format!(
                            "function '{}': parameter '{}': {error}",
                            function.name, parameter.name
                        ),
                    )
                })?;
            }
        }
        substitutions.insert(parameter.name.clone(), argument);
    }

    for (name, expression, source_line) in &function.local_lets {
        let substituted = crate::value_walk::substitute_function_parameters(
            expression,
            &substitutions,
            *source_line,
            crate::value_walk::RewritePosition::Value,
            &state.definitions,
        )
        .map_err(|error| locate_user_function_error(function, error))?;
        let resolved = resolve_ref_value_in(&substituted, bindings, runtime)
            .map_err(|message| user_function_runtime_error(*source_line, message))
            .map_err(|error| locate_user_function_error(function, error))?;
        substitutions.insert(
            name.clone(),
            crate::resource::FunctionArgument::from_value(
                crate::resource::PublicValue::admit(resolved).map_err(|error| {
                    user_function_runtime_error(*source_line, ResolutionError::from(error))
                })?,
            ),
        );
    }

    let substituted = crate::value_walk::substitute_function_parameters(
        &function.body.value,
        &substitutions,
        function.body.source_line,
        crate::value_walk::RewritePosition::Value,
        &state.definitions,
    )
    .map_err(|error| locate_user_function_error(function, error))?;
    let result = resolve_ref_value_in(&substituted, bindings, runtime)
        .map_err(|message| user_function_runtime_error(function.body.source_line, message))
        .map_err(|error| locate_user_function_error(function, error))?;
    if let Some(expected) = &function.return_type
        && let Some(resolved_constraints) = result
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .ok()
            .and_then(|value| value.into_known().ok())
    {
        crate::validation::typecheck::TypecheckProviderContext::for_session(provider_config)
            .check_resolved_constraints_at(
                expected,
                &resolved_constraints,
                function_annotation_site(
                    function,
                    crate::validation::TypeResolutionDeclarationKind::FunctionReturn,
                    &function.name,
                    format!("function '{}' return value", function.name),
                ),
            )
            .map_err(|error| {
                user_function_runtime_error(
                    function.body.source_line,
                    format!("function '{}': return value: {error}", function.name),
                )
            })
            .map_err(|error| locate_user_function_error(function, error))?;
    }

    Ok(result)
}

pub(crate) fn evaluate_module_resolved_user_function(
    function: &crate::parser::UserFunction<AbsoluteBindingAddress>,
    arguments: &[crate::resource::FunctionArgument<
        crate::resource::ParserPlaceholder,
        AbsoluteBindingAddress,
    >],
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    call_line: usize,
) -> Result<
    Value<crate::resource::ParserPlaceholder, AbsoluteBindingAddress>,
    crate::parser::ParseError,
> {
    evaluate_runtime_user_function(
        function,
        arguments,
        &ResolvedBindings::default(),
        config,
        call_line,
    )
}

fn parser_stage_function_arguments<P: PlaceholderKind, B: BindingAddress>(
    args: &[crate::resource::FunctionArgument<P, B>],
) -> Option<Vec<crate::resource::FunctionArgument<crate::resource::ParserPlaceholder, B>>> {
    let expanded = args
        .iter()
        .cloned()
        .map(crate::resource::FunctionArgument::try_into_expanded)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(
        expanded
            .into_iter()
            .map(crate::resource::FunctionArgument::into_placeholder_type)
            .collect(),
    )
}

fn resolve_function_arguments<P: PlaceholderKind, B: BindingAddress>(
    args: &[crate::resource::FunctionArgument<P, B>],
    bindings: &ResolvedBindings<P, B>,
    config: ResolutionContext<'_, B>,
) -> Result<Vec<crate::resource::FunctionArgument<P, B>>, ResolutionError> {
    args.iter()
        .map(|argument| {
            argument.try_map_value(|value| resolve_ref_value_in(value, bindings, config))
        })
        .collect()
}

fn resolve_ref_value_in<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    bindings: &ResolvedBindings<P, B>,
    config: ResolutionContext<'_, B>,
) -> Result<Value<P, B>, ResolutionError> {
    match value {
        Value::Deferred(DeferredValue::ModuleIf(_)) => Err(
            "unresolved module-template conditional reached runtime resolver"
                .to_string()
                .into(),
        ),
        Value::Deferred(DeferredValue::Coalesce { .. }) => {
            match resolve_ref_value_status_in(value, bindings, config, false)? {
                ValueResolution::Present(value) | ValueResolution::Unknown(value) => Ok(value),
                // Keep the original expression if a future resolver adds an
                // absent default form. Residual coalesces are rejected at
                // provider/state boundaries, so this cannot silently cross a
                // concrete-value boundary.
                ValueResolution::Absent(_) => Ok(value.clone()),
            }
        }
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            let binding_name = path.binding();
            match bindings.lookup_attribute(path) {
                ValueResolution::Present(attr_value) => {
                    let miss_policy = binding_access_miss_policy(binding_name, bindings);
                    match resolve_public_binding_selection(
                        attr_value,
                        path,
                        bindings,
                        config,
                        miss_policy,
                    ) {
                        Ok(Some(selected)) => Ok(selected.into_value()),
                        Ok(None) => Ok(value.clone()),
                        Err(HistoricalSelectionError::Access(error)) => {
                            Err(error.format_for_path(&path.to_string()).into())
                        }
                        Err(HistoricalSelectionError::Resolution(error)) => {
                            Err(authored_read_error(error, path))
                        }
                    }
                }
                ValueResolution::Absent(absence) => {
                    absence.observe_required_read(path, config)?;
                    Ok(value.clone())
                }
                ValueResolution::Unknown(()) => Ok(value.clone()),
            }
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            let lhs = resolve_ref_value_in(expression.lhs(), bindings, config)?;
            let rhs = resolve_ref_value_in(expression.rhs(), bindings, config)?;
            expression
                .evaluate_with_operands(lhs, rhs)
                .map_err(|error| {
                    let span = expression.operator_span();
                    ResolutionError::from(match (span.line(), span.column()) {
                        (Some(line), Some(column)) => {
                            format!("at line {line}, column {column}: {error}")
                        }
                        _ => error.to_string(),
                    })
                })
        }
        Value::Deferred(DeferredValue::BindingRef { .. }) => Ok(value.clone()),
        Value::Concrete(ConcreteValue::List(items)) => {
            let resolved: Result<Vec<Value<P, B>>, ResolutionError> = items
                .iter()
                .map(|v| resolve_ref_value_in(v, bindings, config))
                .collect();
            Ok(Value::Concrete(ConcreteValue::List(resolved?)))
        }
        Value::Concrete(ConcreteValue::Map(map)) => {
            let mut resolved: IndexMap<String, Value<P, B>> = IndexMap::new();
            for (k, v) in map {
                resolved.insert(k.clone(), resolve_ref_value_in(v, bindings, config)?);
            }
            Ok(Value::Concrete(ConcreteValue::Map(resolved)))
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            let resolved_parts: Result<Vec<InterpolationPart<P, B>>, ResolutionError> = parts
                .iter()
                .map(|p| match p {
                    InterpolationPart::Expr(v) => Ok(InterpolationPart::Expr(
                        resolve_ref_value_in(v, bindings, config)?,
                    )),
                    other => Ok(other.clone()),
                })
                .collect();
            Ok(Value::Deferred(DeferredValue::Interpolation(resolved_parts?)).canonicalize())
        }
        Value::Deferred(DeferredValue::FunctionCall {
            name,
            args,
            source_line,
        }) => {
            let resolved_args = resolve_function_arguments(args, bindings, config)?;
            let candidate = Value::Deferred(DeferredValue::FunctionCall {
                name: *name,
                args: resolved_args.clone(),
                source_line: *source_line,
            });
            let knowledge = candidate
                .knowledge(&crate::resource::knowledge::KnowledgeContext::plan(
                    bindings,
                ))
                .map(|proof| proof.into_classification())
                .map_err(ResolutionError::from)?;
            if !knowledge.permits_static_evaluation() {
                return Ok(candidate);
            }

            // Evaluate the built-in function; propagate errors since args are resolved.
            // The evaluator boundary is `EvalValue::into_value` — a closure
            // returned here would mean `evaluate_builtin_with_config` saw fewer args
            // than the function's arity, which can only happen if a
            // partial application leaked through parsing. The parser is
            // supposed to surface that as a parse error, so treat any
            // closure here as a resolver-level invariant break.
            use crate::eval_value::EvalValue;
            let Some(parser_args) = parser_stage_function_arguments(&resolved_args) else {
                return Ok(Value::Deferred(DeferredValue::FunctionCall {
                    name: *name,
                    args: resolved_args,
                    source_line: *source_line,
                }));
            };
            let eval_args: Vec<EvalValue<B>> = parser_args
                .iter()
                .map(crate::parser::function_argument_as_eval)
                .collect();
            let evaluated = crate::builtins::evaluate_builtin_with_config(
                name,
                &eval_args,
                config.catalog(),
                *source_line,
            );
            match evaluated {
                Ok(result) => result
                    .into_value()
                    .map_err(|error| format!("{name}(): {error}"))?
                    .into_expanded()
                    .map(|value| value.into_placeholder_type())
                    .map_err(|error| ResolutionError::from(format!("{name}(): {error}"))),
                Err(error) => Err(error.with_context(format!("{name}(): "))),
            }
        }
        Value::Deferred(DeferredValue::Unavailable { name, reason, .. }) => {
            Err(format!("{name}(): {reason}").into())
        }
        Value::Deferred(DeferredValue::ResolvedFunctionCall {
            function,
            functions,
            args,
            source_line,
        }) => {
            let session = match config.runtime {
                RuntimeContext::Session(session) => session,
                RuntimeContext::Projection(_context) => return Ok(value.clone()),
            };

            // Declaration resolution already owns this failure. Preserve the
            // call just as the parser's pending-function path does.
            if session.function_declaration_failed(function) {
                return Ok(value.clone());
            }

            let resolved_args = resolve_function_arguments(args, bindings, config)?;
            if !resolved_args.iter().all(|argument| {
                argument.handle().is_some()
                    || argument.value().is_some_and(|value| {
                        value
                            .knowledge(&crate::resource::knowledge::KnowledgeContext::plan(
                                bindings,
                            ))
                            .map(|proof| proof.into_classification())
                            .is_ok_and(|knowledge| knowledge.into_known().is_ok())
                    })
            }) {
                return Ok(Value::Deferred(DeferredValue::ResolvedFunctionCall {
                    function: function.clone(),
                    functions: functions.clone(),
                    args: resolved_args,
                    source_line: *source_line,
                }));
            }

            let Some(parser_args) = parser_stage_function_arguments(&resolved_args) else {
                return Ok(Value::Deferred(DeferredValue::ResolvedFunctionCall {
                    function: function.clone(),
                    functions: functions.clone(),
                    args: resolved_args,
                    source_line: *source_line,
                }));
            };
            let evaluated = evaluate_runtime_user_function_in(
                function,
                &parser_args,
                &ResolvedBindings::default(),
                session,
                source_line.get().unwrap_or(function.body.source_line),
                config.state,
            )
            .map_err(ResolutionError::from)?;
            let evaluated = evaluated
                .into_expanded()
                .map(Value::into_placeholder_type)
                .map_err(|error| error.to_string())?;
            resolve_ref_value_in(&evaluated, bindings, config)
        }
        Value::Deferred(DeferredValue::Access(access)) => {
            let access_expression = crate::value::format_value(value);
            let resolved_base = resolve_ref_value_in(access.base(), bindings, config)?;
            // Construction canonicalizes reference-rooted access into a
            // ResourceRef/BindingRef. Every surviving Access therefore has a
            // computed container, whose missing element is a final error.
            access
                .rebuild_with_base(resolved_base, AccessMissPolicy::Error)
                .map_err(|error| {
                    let message = error.format_for_path(&access_expression);
                    ResolutionError::from(if access.source_line() == 0 {
                        message
                    } else {
                        format!("at line {}: {message}", access.source_line())
                    })
                })
        }
        Value::Deferred(DeferredValue::Secret(inner)) => inner
            .resolve(config.catalog(), |value| {
                resolve_ref_value_in(value, bindings, config)
            })
            .map(|inner| Value::Deferred(DeferredValue::Secret(inner))),
        // `Value::Unknown` is the result of stamping a previously-
        // unresolved upstream ref; it cannot be resolved further.
        // Only desired preparation owns the call capability. General reference
        // resolution preserves the opaque recipe, including in read-only flows.
        Value::Deferred(DeferredValue::ProviderFunction(_)) => Ok(value.clone()),
        Value::Deferred(DeferredValue::Unknown(_)) => Ok(value.clone()),
        Value::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_),
        ) => Ok(value.clone()),
        Value::Deferred(DeferredValue::Placeholder(_)) => Ok(value.clone()),
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{
        resolve_required_ref_value as resolve_ref_value,
        resolve_required_ref_value_status as resolve_ref_value_status,
    };
    use crate::binding_index::{BindingCompleteness, SecretPreservingAttributes};
    use crate::parser::ParseErrorLeaf;
    use crate::resource::ResourceId;
    use std::collections::HashSet;

    #[test]
    fn fixed_provider_function_errors_discard_context_and_remain_terminal_resolution_failures() {
        use crate::resource::InsideSecret;
        use std::error::Error;
        {
            let failure = crate::parser::ProviderFunctionFailure::from(
                crate::provider::HostError::internal("provider function failed"),
            );
            let expected = ResolutionError::ProviderFunction(failure.clone());
            let contextual = ResolutionError::Context {
                context: "OUTER_CONTEXT_CANARY".into(),
                error: Box::new(ResolutionError::Context {
                    context: "INNER_CONTEXT_CANARY".into(),
                    error: Box::new(expected.clone()),
                }),
            };
            assert_eq!(contextual.clone().inside_secret(), expected);
            assert_eq!(
                contextual.with_context("ADDITIONAL_CONTEXT_CANARY"),
                expected
            );
            let expansion = crate::parser::DeferredForExpansionError::resolution(
                7,
                "EXPRESSION_CANARY".into(),
                expected.clone(),
            );
            assert_eq!(ResolutionError::from(expansion), expected);
            assert!(expected.source().is_none());
            assert_eq!(
                crate::executor::render_error_chain(&expected),
                failure.to_string()
            );
            assert!(!format!("{expected:?}").contains("CANARY"));
        }
    }

    type Value = crate::resource::ExpandedValue;
    type ConcreteValue = crate::resource::ExpandedConcreteValue;
    type DeferredValue = crate::resource::ExpandedDeferredValue;

    fn absolute_binding(binding: &str) -> crate::resource::AbsoluteBindingAddress {
        crate::resource::RootScope::new()
            .resolve(crate::resource::RelativeBindingName::new(binding))
    }

    fn make_resource(name: &str, binding: Option<&str>, attrs: Vec<(&str, Value)>) -> Resource {
        let mut r = Resource::new(
            "test.resource",
            crate::resource::ResourceIdentity::try_from(name.to_string()).unwrap(),
        );
        r.attributes = attrs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        r.binding = binding.map(absolute_binding);
        r
    }

    /// Build a `ResolvedBindings` from a flat `binding_name → attributes`
    /// map. Each entry is dropped in via `pre_apply` so the resulting
    /// view is identical to what production code constructs — there is
    /// no test-only back door into the type.
    fn bindings_from(entries: Vec<(&str, Vec<(&str, Value)>)>) -> ResolvedBindings {
        let resources: Vec<Resource> = entries
            .into_iter()
            .map(|(binding, attrs)| {
                make_resource(&format!("{}-resource", binding), Some(binding), attrs)
            })
            .collect();
        ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &resources,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        })
    }

    #[test]
    fn pending_prefix_reference_retains_the_consumer_expression_until_publication() {
        let reference = Value::root_resource_ref("source", "name", vec![]);
        for (wire, expected) in [
            (
                serde_json::json!({"Unknown":{"PendingPrefixName":{"prefix":"a-"}}}),
                serde_json::to_value(&reference).unwrap(),
            ),
            (
                serde_json::json!({"String":"a-fixed"}),
                serde_json::json!({"String":"a-fixed"}),
            ),
            (
                serde_json::json!({"Unknown":{"PendingReRead":{"reason":{"kind":"not_found"}}}}),
                serde_json::json!({"Unknown":{"PendingReRead":{"reason":{"kind":"not_found"}}}}),
            ),
        ] {
            let value: Value = serde_json::from_value(wire).unwrap();
            let bindings = bindings_from(vec![("source", vec![("name", value)])]);
            let resolved = crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&reference, &bindings, session),
            )
            .unwrap();
            assert_eq!(serde_json::to_value(resolved).unwrap(), expected);
        }
    }

    #[test]
    fn historical_status_requires_the_whole_selected_tree_to_be_known() {
        let bindings = bindings_from(vec![(
            "source",
            vec![(
                "items",
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::String("known".into())),
                    Value::root_resource_ref("future", "identifier", vec![]),
                ])),
            )],
        )]);
        let value = Value::root_resource_ref("source", "items", vec![]);
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                assert!(matches!(
                    resolve_ref_value_status(&value, &bindings, session).unwrap(),
                    ValueResolution::Unknown(_)
                ));
                let element = Value::Deferred(DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                        "source",
                        "items",
                        vec![],
                        vec![crate::resource::Subscript::Int { index: 0 }],
                    ),
                });
                assert!(matches!(
                    resolve_ref_value_status(&element, &bindings, session).unwrap(),
                    ValueResolution::Unknown(_)
                ));
            },
        );
    }

    #[test]
    fn historical_access_classifies_its_root_once() {
        let mut nested = Value::Concrete(ConcreteValue::Int(7));
        for _ in 0..20 {
            nested = Value::Concrete(ConcreteValue::List(vec![nested]));
        }
        let bindings = bindings_from(vec![("source", vec![("items", nested)])]);
        let reference = Value::Deferred(DeferredValue::ResourceRef {
            path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                "source",
                "items",
                vec![],
                vec![crate::resource::Subscript::Int { index: 0 }; 20],
            ),
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                crate::resource::knowledge::with_classification_budget(32, || {
                    crate::assert_differ_eq!(
                        resolve_ref_value_status(&reference, &bindings, session).unwrap(),
                        ValueResolution::Present(Value::Concrete(ConcreteValue::Int(7)))
                    );
                });
            },
        );
    }

    fn coalesce(value: Value, default: Value) -> Value {
        Value::Deferred(DeferredValue::Coalesce {
            value: Box::new(value),
            default: Box::new(default),
        })
    }

    fn integer_expression(
        lhs: Value,
        op: crate::integer_arithmetic::IntegerOp,
        rhs: Value,
    ) -> Value {
        crate::integer_arithmetic::evaluate_integer_values(
            lhs,
            op,
            rhs,
            crate::integer_arithmetic::IntegerOperatorSpan::synthetic(),
        )
        .expect("test integer expression should be structurally valid")
    }

    #[test]
    fn deferred_integer_arithmetic_resolves_known_deferred_and_nested_operands() {
        use crate::integer_arithmetic::IntegerOp;

        let expression = integer_expression(
            integer_expression(
                Value::root_resource_ref("source", "seconds", vec![]),
                IntegerOp::Add,
                Value::Concrete(ConcreteValue::Int(30)),
            ),
            IntegerOp::Divide,
            Value::root_resource_ref("config", "divisor", vec![]),
        );
        assert_eq!(
            expression.root_bindings(),
            [absolute_binding("config"), absolute_binding("source")].into(),
            "dependency discovery must recurse into both arithmetic operands",
        );
        let bindings = bindings_from(vec![
            (
                "source",
                vec![("seconds", Value::Concrete(ConcreteValue::Int(90)))],
            ),
            (
                "config",
                vec![("divisor", Value::Concrete(ConcreteValue::Int(60)))],
            ),
        ]);

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&expression, &bindings, session)
            ),
            Ok(Value::Concrete(ConcreteValue::Int(2)))
        );

        let partial = bindings_from(vec![(
            "source",
            vec![("seconds", Value::Concrete(ConcreteValue::Int(90)))],
        )]);
        assert!(matches!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&expression, &partial, session)
            ),
            Ok(Value::Deferred(DeferredValue::IntegerArithmetic(_)))
        ));
    }

    #[test]
    fn deferred_integer_arithmetic_reports_runtime_zero_and_overflow() {
        use crate::integer_arithmetic::IntegerOp;

        let divide_by_deferred_zero = integer_expression(
            Value::Concrete(ConcreteValue::Int(100)),
            IntegerOp::Divide,
            Value::root_resource_ref("source", "value", vec![]),
        );
        let zero = bindings_from(vec![(
            "source",
            vec![("value", Value::Concrete(ConcreteValue::Int(0)))],
        )]);
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&divide_by_deferred_zero, &zero, session)
            ),
            Err(ResolutionError::Message(
                "integer division by zero".to_string()
            ))
        );

        let overflow = integer_expression(
            Value::root_resource_ref("source", "value", vec![]),
            IntegerOp::Divide,
            Value::Concrete(ConcreteValue::Int(-1)),
        );
        let minimum = bindings_from(vec![(
            "source",
            vec![("value", Value::Concrete(ConcreteValue::Int(i64::MIN)))],
        )]);
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&overflow, &minimum, session)
            ),
            Err(ResolutionError::Message(
                "integer arithmetic overflow".to_string()
            ))
        );
    }

    #[test]
    fn integer_rebuild_rejects_protected_operands_before_upstream_stamping() {
        use crate::integer_arithmetic::{
            IntegerOp, IntegerOperandError, IntegerOperatorSpan, ValidatedIntegerExpr,
        };
        let expression = ValidatedIntegerExpr::new(
            Value::root_resource_ref("source", "left", vec![]),
            IntegerOp::Divide,
            Value::root_resource_ref("source", "right", vec![]),
            IntegerOperatorSpan::synthetic(),
        )
        .unwrap();
        let error = expression
            .rebuild(
                Value::Deferred(DeferredValue::Secret(
                    crate::resource::SecretPayload::from_observation(Value::Concrete(
                        ConcreteValue::Int(1),
                    )),
                )),
                Value::Concrete(ConcreteValue::Int(0)),
            )
            .unwrap_err();
        assert!(matches!(error, IntegerOperandError::Public(_)));
    }

    #[test]
    fn user_function_errors_preserve_unavailable_secret_through_parser_context() {
        let snapshot = crate::value::redact_secrets_in_value(&Value::Deferred(
            DeferredValue::Secret(crate::resource::SecretPayload::from_observation(
                Value::Concrete(ConcreteValue::String("historical secret".into())),
            )),
        ))
        .unwrap();
        let unavailable = snapshot.to_value_at("state.credentials.token").unwrap_err();
        let located =
            user_function_runtime_error(8, ResolutionError::UnavailableSecret(unavailable.clone()))
                .in_file("/project/functions.crn");
        assert_eq!(
            ResolutionError::from(located),
            ResolutionError::UnavailableSecret(unavailable),
        );

        let ordinary = user_function_runtime_error(8, "ordinary failure".to_string())
            .in_file("/project/functions.crn");
        assert_eq!(
            ResolutionError::from(ordinary).to_string(),
            "/project/functions.crn: Invalid expression at line 8: ordinary failure",
        );
    }

    #[test]
    fn element_owned_function_errors_preserve_unavailable_secret() {
        let parsed = crate::config_loader::parse_directory_files(
            &[
                ("/project/main.crn".into(), "let unrelated = 'main'".into()),
                (
                    "/project/functions.crn".into(),
                    "fn identity() { 'value' }".into(),
                ),
            ],
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap()
        .remove(1)
        .1
        .into_inner();
        let snapshot = crate::value::redact_secrets_in_value(&Value::Deferred(
            DeferredValue::Secret(crate::resource::SecretPayload::from_observation(
                Value::Concrete(ConcreteValue::String("historical secret".into())),
            )),
        ))
        .unwrap();
        let unavailable = snapshot.to_value_at("state.credentials.token").unwrap_err();
        let error = crate::parser::ParseError::AtElement(Box::new(crate::parser::Located::new(
            parsed.user_functions["identity"].body.location.clone(),
            crate::parser::ParseError::Leaf(ParseErrorLeaf::UnavailableSecret(unavailable.clone())),
        )));
        assert_eq!(
            ResolutionError::from(error),
            ResolutionError::UnavailableSecret(unavailable)
        );
    }

    #[test]
    fn coalesce_resolution_is_present_absent_or_unknown() {
        let default = Value::Concrete(ConcreteValue::List(Vec::new()));
        let accounts = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("a".into()),
        )]));
        let expression = coalesce(
            Value::root_resource_ref("up", "accounts", Vec::new()),
            default.clone(),
        );

        let mut present = ResolvedBindings::default();
        present.set(
            "up",
            HashMap::from([("accounts".to_string(), accounts.clone())]),
            BindingValueSource::Upstream,
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&expression, &present, session)
            ),
            Ok(ValueResolution::Present(accounts)),
        );

        let mut absent = ResolvedBindings::default();
        absent.set("up", HashMap::new(), BindingValueSource::Upstream);
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&expression, &absent, session)
            ),
            Ok(ValueResolution::Present(default)),
        );

        let mut unknown = ResolvedBindings::default();
        unknown.set_with_completeness(
            "up",
            HashMap::new(),
            BindingValueSource::Upstream,
            BindingCompleteness::Incomplete,
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&expression, &unknown, session)
            ),
            Ok(ValueResolution::Unknown(expression)),
        );
    }

    #[test]
    fn deferred_for_expansion_conversion_preserves_typed_cause() {
        use std::error::Error;

        let expansion = crate::parser::DeferredForExpansionError::Resolution {
            line: 7,
            expression: "items".into(),
            message: "cannot resolve iterable".into(),
        };
        let resolution = ResolutionError::from(expansion.clone());
        assert_eq!(resolution.to_string(), expansion.to_string());
        // Terminal diagnostics retain typed causes without repeating their
        // rendered text through Error::source (the repository error contract).
        assert!(resolution.source().is_none());
        assert!(matches!(
            resolution,
            ResolutionError::DeferredForExpansion(error) if *error == expansion
        ));
    }

    #[test]
    fn deferred_for_expansion_preserves_missing_export_through_typed_wrapper() {
        use std::error::Error;

        let missing = ResolutionError::MissingUpstreamExport {
            binding: "up".into(),
            export: "extra".into(),
        };
        let expansion = crate::parser::DeferredForExpansionError::resolution(
            7,
            "up.extra".into(),
            missing.clone(),
        );
        let resolution = ResolutionError::from(Box::new(expansion));
        assert!(resolution.is_missing_upstream_export());
        assert!(resolution.to_string().contains(&missing.to_string()));
        assert!(resolution.source().is_none());
        assert!(matches!(
            resolution,
            ResolutionError::DeferredForExpansion(error)
                if matches!(error.as_ref(),
                    crate::parser::DeferredForExpansionError::Evaluation { error, .. }
                        if error.as_ref() == &missing)
        ));
    }

    #[test]
    fn required_missing_upstream_export_is_a_typed_error() {
        let mut bindings = ResolvedBindings::default();
        bindings.set("up", HashMap::new(), BindingValueSource::Upstream);
        let reference = Value::root_resource_ref("up", "extra", Vec::new());
        let expected = ResolutionError::MissingUpstreamExport {
            binding: "up".into(),
            export: "extra".into(),
        };
        let expansion_error = crate::parser::DeferredForExpansionError::resolution(
            3,
            "up.extra".into(),
            expected.clone(),
        );
        assert!(ResolutionError::from(expansion_error).is_missing_upstream_export());
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                crate::assert_differ_eq!(
                    resolve_ref_value(&reference, &bindings, session),
                    Err(expected.clone()),
                );
                crate::assert_differ_eq!(
                    resolve_deferred_value_for_plan(&reference, &bindings, session),
                    Err(expected.clone()),
                    "import IDs must propagate the error instead of stamping a placeholder",
                );
            },
        );
        let message = expected.to_string();
        assert!(message.contains("upstream_state 'up'"), "{message}");
        assert!(message.contains("export 'extra'"), "{message}");
        assert!(
            message.contains("not in the upstream's saved state"),
            "{message}"
        );
        assert!(message.contains("apply the upstream first"), "{message}");
    }

    #[test]
    fn missing_managed_attribute_recognizes_context_and_deferred_wrappers() {
        let missing = ResolutionError::MissingManagedAttribute {
            binding: "src".into(),
            attribute: "comment".into(),
            producer: "src".into(),
            reason: ManagedAttributeAbsenceReason::NotReturned,
            mode: ManagedAttributeInputMode::UserSettable,
        };
        let deferred = ResolutionError::DeferredForExpansion(Box::new(
            crate::parser::DeferredForExpansionError::Evaluation {
                line: 1,
                expression: "src.comment".into(),
                error: Box::new(missing.clone()),
            },
        ));
        for error in [
            missing.clone(),
            ResolutionError::Context {
                context: "outer: ".into(),
                error: Box::new(missing),
            },
            deferred.clone(),
            ResolutionError::Context {
                context: "outer: ".into(),
                error: Box::new(deferred),
            },
        ] {
            assert!(error.is_missing_managed_attribute());
        }
        for error in [
            ResolutionError::Message("ordinary failure".into()),
            ResolutionError::MissingUpstreamExport {
                binding: "up".into(),
                export: "comment".into(),
            },
            ResolutionError::DeferredForExpansion(Box::new(
                crate::parser::DeferredForExpansionError::Resolution {
                    line: 1,
                    expression: "other".into(),
                    message: "ordinary failure".into(),
                },
            )),
        ] {
            assert!(!error.is_missing_managed_attribute());
        }
    }

    #[test]
    fn required_missing_managed_attribute_errors_and_other_bindings_stay_deferred() {
        let reference = Value::root_resource_ref("up", "extra", Vec::new());
        let mut local = ResolvedBindings::default();
        local.set_with_completeness(
            "up",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Complete,
        );
        let expected = ResolutionError::MissingManagedAttribute {
            binding: "up".into(),
            attribute: "extra".into(),
            producer: "up".into(),
            reason: ManagedAttributeAbsenceReason::NotReturned,
            mode: ManagedAttributeInputMode::Unknown,
        };
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                crate::assert_differ_eq!(
                    resolve_ref_value(&reference, &local, session),
                    Err(expected.clone()),
                );
                crate::assert_differ_eq!(
                    resolve_deferred_value_for_plan(&reference, &local, session),
                    Ok(reference.clone()),
                );
                crate::assert_differ_eq!(
                    resolve_ref_value_status(&reference, &local, session),
                    Err(expected),
                );
                for (source, completeness) in [
                    (BindingValueSource::Managed, BindingCompleteness::Incomplete),
                    (
                        BindingValueSource::Upstream,
                        BindingCompleteness::Incomplete,
                    ),
                    (
                        BindingValueSource::DataSource,
                        BindingCompleteness::Complete,
                    ),
                    (
                        BindingValueSource::Composition,
                        BindingCompleteness::Complete,
                    ),
                ] {
                    let mut bindings = ResolvedBindings::default();
                    bindings.set_with_completeness("up", HashMap::new(), source, completeness);
                    crate::assert_differ_eq!(
                        resolve_ref_value(&reference, &bindings, session),
                        Ok(reference.clone()),
                    );
                    crate::assert_differ_eq!(
                        resolve_deferred_value_for_plan(&reference, &bindings, session),
                        Ok(reference.clone()),
                    );
                }
                crate::assert_differ_eq!(
                    resolve_ref_value(&reference, &ResolvedBindings::default(), session),
                    Ok(reference.clone()),
                );
            },
        );
    }

    #[test]
    fn required_missing_upstream_export_inside_coalesce_is_not_optional() {
        let mut bindings = ResolvedBindings::default();
        bindings.set("up", HashMap::new(), BindingValueSource::Upstream);
        let reference = Value::root_resource_ref("up", "extra", Vec::new());
        let default = Value::Concrete(ConcreteValue::String("fallback".into()));
        let function = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::upper,
            args: vec![reference.clone().try_into().unwrap()],
            source_line: 1.into(),
        });
        let interpolation =
            Value::Deferred(DeferredValue::Interpolation(vec![InterpolationPart::Expr(
                reference.clone(),
            )]));
        let map = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "key".into(),
            reference.clone(),
        )])));
        for expression in [
            coalesce(function, default.clone()),
            coalesce(interpolation, default.clone()),
            coalesce(map, default),
            coalesce(reference.clone(), reference.clone()),
        ] {
            crate::assert_differ_eq!(
                crate::validation::deferred_types::with_session_for_test(
                    &crate::parser::LoadedProviderContext::empty_for_test(),
                    |session| resolve_ref_value(&expression, &bindings, session),
                ),
                Err(ResolutionError::MissingUpstreamExport {
                    binding: "up".into(),
                    export: "extra".into(),
                }),
            );
        }
    }

    #[test]
    fn coalesce_keeps_missing_upstream_exports_optional_and_defaults_lazy() {
        let mut bindings = ResolvedBindings::default();
        let saved = Value::Concrete(ConcreteValue::String("saved".into()));
        bindings.set(
            "up",
            HashMap::from([("name".into(), saved.clone())]),
            BindingValueSource::Upstream,
        );
        let missing = Value::root_resource_ref("up", "extra", Vec::new());
        let fallback = Value::Concrete(ConcreteValue::String("fallback".into()));
        for (expression, expected) in [
            (
                coalesce(missing.clone(), fallback.clone()),
                fallback.clone(),
            ),
            (
                coalesce(coalesce(missing.clone(), missing.clone()), fallback.clone()),
                fallback,
            ),
            (
                coalesce(Value::root_resource_ref("up", "name", Vec::new()), missing),
                saved,
            ),
        ] {
            crate::assert_differ_eq!(
                crate::validation::deferred_types::with_session_for_test(
                    &crate::parser::LoadedProviderContext::empty_for_test(),
                    |session| resolve_ref_value(&expression, &bindings, session),
                ),
                Ok(expected),
            );
        }
    }

    #[test]
    fn required_missing_upstream_export_in_iterable_uses_the_same_error() {
        let mut bindings = ResolvedBindings::default();
        bindings.set("up", HashMap::new(), BindingValueSource::Upstream);
        let iterables = bindings.project_iterable_bindings();
        let reference = Value::root_resource_ref("up", "names", Vec::new());
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        crate::assert_differ_eq!(
            iterables.resolve_value(&reference, &context),
            Err(ResolutionError::MissingUpstreamExport {
                binding: "up".into(),
                export: "names".into(),
            }),
        );
        let fallback = Value::Concrete(ConcreteValue::List(Vec::new()));
        crate::assert_differ_eq!(
            iterables.resolve_value(&coalesce(reference, fallback.clone()), &context),
            Ok(ValueResolution::Present(fallback)),
        );
    }

    #[test]
    fn coalesce_groupings_propagate_absence_associatively() {
        let first = Value::root_resource_ref("r", "comment", Vec::new());
        let second = Value::root_resource_ref("r", "parent", Vec::new());
        let fallback = Value::Concrete(ConcreteValue::String("default".into()));
        let left_grouped = coalesce(coalesce(first.clone(), second.clone()), fallback.clone());
        let right_grouped = coalesce(first, coalesce(second, fallback.clone()));
        let cases = [
            (
                HashMap::from([
                    (
                        "comment".to_string(),
                        Value::Concrete(ConcreteValue::String("first".into())),
                    ),
                    (
                        "parent".to_string(),
                        Value::Concrete(ConcreteValue::String("second".into())),
                    ),
                ]),
                Value::Concrete(ConcreteValue::String("first".into())),
            ),
            (
                HashMap::from([(
                    "parent".to_string(),
                    Value::Concrete(ConcreteValue::String("second".into())),
                )]),
                Value::Concrete(ConcreteValue::String("second".into())),
            ),
            (HashMap::new(), fallback.clone()),
        ];

        for (attributes, expected) in cases {
            let mut bindings = ResolvedBindings::default();
            bindings.set_with_completeness(
                "r",
                attributes,
                BindingValueSource::Managed,
                BindingCompleteness::Complete,
            );
            for expression in [&left_grouped, &right_grouped] {
                crate::assert_differ_eq!(
                    crate::validation::deferred_types::with_session_for_test(
                        &crate::parser::LoadedProviderContext::empty_for_test(),
                        |session| resolve_ref_value_status(expression, &bindings, session)
                    ),
                    Ok(ValueResolution::Present(expected.clone())),
                );
            }
        }
    }

    #[test]
    fn coalesce_does_not_treat_explicit_unknown_as_absent() {
        let unknown_reason = crate::resource::ApplyTimeUnknown::PendingReRead(
            crate::resource::PendingReRead::incomplete("provider read incomplete"),
        );
        let expression = coalesce(
            Value::Deferred(DeferredValue::Unknown(unknown_reason)),
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value_status(&expression, &ResolvedBindings::default(), session),
        )
        .expect("unknown coalesce must remain resolvable");
        assert!(matches!(
            resolved,
            ValueResolution::Unknown(Value::Deferred(DeferredValue::Coalesce { .. }))
        ));
    }

    #[test]
    fn coalesce_does_not_evaluate_function_with_unknown_argument() {
        let function = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::upper,
            args: vec![
                Value::Deferred(DeferredValue::Unknown(
                    crate::resource::ApplyTimeUnknown::PendingReRead(
                        crate::resource::PendingReRead::incomplete("producer still running"),
                    ),
                ))
                .try_into()
                .unwrap(),
            ],
            source_line: 1.into(),
        });
        let expression = coalesce(
            function,
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );

        assert!(matches!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(
                    &expression,
                    &ResolvedBindings::default(),
                    session
                )
            ),
            Ok(ValueResolution::Unknown(Value::Deferred(
                DeferredValue::Coalesce { .. }
            )))
        ));
    }

    #[test]
    fn coalesce_does_not_treat_function_error_as_absence() {
        let expression = coalesce(
            Value::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::upper,
                args: vec![Value::Concrete(ConcreteValue::Int(1)).try_into().unwrap()],
                source_line: 1.into(),
            }),
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value_status(&expression, &ResolvedBindings::default(), session),
        )
        .expect_err("function errors must not select the coalesce default");
        assert!(
            error.to_string().contains("upper()"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn selected_coalesce_fallback_propagates_unavailable_builtin_error() {
        let missing = "CARINA_TEST_ISSUE_3974_SELECTED_FALLBACK_MISSING";
        let expression = coalesce(
            Value::root_resource_ref("r", "comment", Vec::new()),
            Value::Deferred(DeferredValue::Unavailable {
                name: crate::builtins::BuiltinFunction::env,
                args: vec![
                    Value::Concrete(ConcreteValue::String(missing.into()))
                        .try_into()
                        .unwrap(),
                ],
                reason: crate::resource::UnavailableReason::from_builtin_error(format!(
                    "environment variable '{missing}' is not set"
                )),
                source_line: 1.into(),
            }),
        );
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "r",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Complete,
        );

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&expression, &bindings, session)
            ),
            Err(ResolutionError::Message(format!(
                "env(): environment variable '{missing}' is not set"
            ))),
        );
    }

    #[test]
    fn incomplete_binding_distinguishes_desired_values_from_provisional_outputs() {
        let resource = make_resource(
            "up-resource",
            Some("up"),
            vec![
                ("name", Value::Concrete(ConcreteValue::String("new".into()))),
                (
                    "stable",
                    Value::Concrete(ConcreteValue::String("same".into())),
                ),
            ],
        );
        let state = State::existing(
            resource.id.clone(),
            HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("old".into())),
                ),
                (
                    "accounts".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String("old-account".into()),
                    )])),
                ),
                (
                    "stable".to_string(),
                    Value::Concrete(ConcreteValue::String("same".into())),
                ),
                (
                    "removed".to_string(),
                    Value::Concrete(ConcreteValue::String("old".into())),
                ),
            ]),
        )
        .with_identifier("up-id");
        let current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([(resource.id.clone(), state)]),
            &crate::schema::SchemaRegistry::new(),
            std::slice::from_ref(&resource),
        );
        let stability = HashMap::from([(
            resource.id.clone(),
            crate::binding_index::ManagedBindingStability::Updating {
                changed_attributes: HashSet::from(["name".to_string(), "removed".to_string()]),
                refreshable_attributes: HashSet::from([
                    "accounts".to_string(),
                    "missing_output".to_string(),
                ]),
            },
        )]);
        let bindings = ResolvedBindings::pre_apply_live_with_stability(
            crate::binding_index::LivePreApplyInputs {
                managed: std::slice::from_ref(&resource),
                compositions: &[],
                managed_current: &current,
                data_source_values: &crate::data_source_value::DataSourceValues::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[],
            },
            &stability,
        );

        let changed = coalesce(
            Value::root_resource_ref("up", "name", vec![]),
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&changed, &bindings, session)
            ),
            Ok(ValueResolution::Present(Value::Concrete(
                ConcreteValue::String("new".into()),
            ))),
            "a resolved authored desired value overrides refreshed state during its update",
        );

        let removed_default = Value::Concrete(ConcreteValue::String("removed-default".into()));
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(
                    &coalesce(
                        Value::root_resource_ref("up", "removed", vec![]),
                        removed_default.clone(),
                    ),
                    &bindings,
                    session
                )
            ),
            Ok(ValueResolution::Present(removed_default)),
            "an attribute removed by the update is definitively absent",
        );

        let provisional = coalesce(
            Value::root_resource_ref("up", "accounts", vec![]),
            Value::Concrete(ConcreteValue::List(Vec::new())),
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&provisional, &bindings, session)
            ),
            Ok(ValueResolution::Present(Value::Concrete(
                ConcreteValue::List(vec![Value::Concrete(ConcreteValue::String(
                    "old-account".into(),
                ))]),
            ))),
            "a present provider-populated value remains usable during an unrelated update",
        );

        let missing_refreshable = coalesce(
            Value::root_resource_ref("up", "missing_output", vec![]),
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&missing_refreshable, &bindings, session)
            ),
            Ok(ValueResolution::Unknown(missing_refreshable)),
            "a refreshable output stays pending for coalesce as well as required reads",
        );

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(
                    &coalesce(
                        Value::root_resource_ref("up", "stable", vec![]),
                        Value::Concrete(ConcreteValue::String("fallback".into())),
                    ),
                    &bindings,
                    session
                )
            ),
            Ok(ValueResolution::Present(Value::Concrete(
                ConcreteValue::String("same".into()),
            ))),
            "an unchanged attribute remains definitive during an update",
        );
        let missing_default = Value::Concrete(ConcreteValue::String("fallback".into()));
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(
                    &coalesce(
                        Value::root_resource_ref("up", "unrelated_optional", vec![]),
                        missing_default.clone(),
                    ),
                    &bindings,
                    session
                )
            ),
            Ok(ValueResolution::Present(missing_default)),
            "absence of an attribute the update cannot change remains definitive",
        );
    }

    #[test]
    fn unchanged_ref_authored_producer_has_complete_refreshed_outputs() {
        let source = make_resource(
            "source",
            Some("source"),
            vec![(
                "name",
                Value::Concrete(ConcreteValue::String("seed".into())),
            )],
        );
        let producer = make_resource(
            "producer",
            Some("producer"),
            vec![(
                "parent_name",
                Value::root_resource_ref("source", "name", vec![]),
            )],
        );
        let source_state = State::existing(
            source.id.clone(),
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("seed".into())),
            )]),
        )
        .with_identifier("source-id");
        let producer_state = State::existing(
            producer.id.clone(),
            HashMap::from([(
                "parent_name".to_string(),
                Value::Concrete(ConcreteValue::String("seed".into())),
            )]),
        )
        .with_identifier("producer-id");
        let resources = [source, producer];
        let current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([
                (resources[0].id.clone(), source_state),
                (resources[1].id.clone(), producer_state),
            ]),
            &crate::schema::SchemaRegistry::new(),
            &resources,
        );
        let bindings = ResolvedBindings::pre_apply_live_with_stability(
            crate::binding_index::LivePreApplyInputs::<crate::resource::UnexpandedDependencyFields> {
                managed: &resources,
                compositions: &[],
                managed_current: &current,
                data_source_values: &crate::data_source_value::DataSourceValues::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[],
            },
            &HashMap::new(),
        );
        let fallback = Value::Concrete(ConcreteValue::String("d".into()));
        let expression = coalesce(
            Value::root_resource_ref("producer", "comment", vec![]),
            fallback.clone(),
        );

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&expression, &bindings, session)
            ),
            Ok(ValueResolution::Present(fallback)),
            "a successful refresh with no planned effect makes a missing output definitively absent",
        );
    }

    #[test]
    fn post_apply_complete_binding_treats_missing_output_as_absent() {
        let resource = make_resource("producer", Some("producer"), vec![]);
        let state: crate::resource::State =
            State::existing(resource.id.clone(), HashMap::new()).with_identifier("provider-id");
        let mut bindings = ResolvedBindings::default();
        let empty: HashMap<String, Value> = HashMap::new();
        let resolved = SecretPreservingAttributes::from_provider_values(&empty, &empty);
        bindings.record_applied(
            Some("producer"),
            &resolved,
            &state,
            crate::binding_index::BindingCompleteness::Complete,
            crate::binding_index::BindingValueSource::Managed,
            &crate::schema::SchemaRegistry::new(),
        );
        let default = Value::Concrete(ConcreteValue::String("fallback".into()));
        let expression = coalesce(
            Value::root_resource_ref("producer", "optional", vec![]),
            default.clone(),
        );

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(&expression, &bindings, session)
            ),
            Ok(ValueResolution::Present(default)),
        );
    }

    #[test]
    fn coalesce_propagates_wrong_shape_errors() {
        use crate::resource::{AccessPath, PathSegment};

        let mut bindings = ResolvedBindings::default();
        bindings.set(
            "up",
            HashMap::from([(
                "accounts".to_string(),
                Value::Concrete(ConcreteValue::String("not-a-map".into())),
            )]),
            BindingValueSource::Upstream,
        );
        let expression = coalesce(
            Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::root_with_segments(
                    "up",
                    "accounts",
                    vec![PathSegment::Field {
                        name: "missing".to_string(),
                    }],
                ),
            }),
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value_status(&expression, &bindings, session),
        )
        .expect_err("wrong-shaped access must remain an error");
        assert!(
            error.to_string().contains("cannot apply access"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn coalesce_does_not_treat_missing_field_on_computed_value_as_optional() {
        use crate::resource::{AccessMissPolicy, PathSegment, apply_postfix_access};

        let mut choices = IndexMap::new();
        choices.insert(
            "selected".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "present".to_string(),
                Value::Concrete(ConcreteValue::String("value".into())),
            )]))),
        );
        let computed = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::lookup,
            args: vec![
                Value::Concrete(ConcreteValue::Map(choices))
                    .try_into()
                    .unwrap(),
                Value::root_resource_ref("selector", "key", vec![])
                    .try_into()
                    .unwrap(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new()))
                    .try_into()
                    .unwrap(),
            ],
            source_line: 1.into(),
        });
        let missing = apply_postfix_access(
            computed,
            PathSegment::Field {
                name: "missing".to_string(),
            },
            1,
            AccessMissPolicy::Error,
        )
        .expect("deferred computed access");
        let expression = coalesce(
            missing,
            Value::Concrete(ConcreteValue::String("fallback".into())),
        );
        let mut bindings = ResolvedBindings::default();
        bindings.set(
            "selector",
            HashMap::from([(
                "key".to_string(),
                Value::Concrete(ConcreteValue::String("selected".into())),
            )]),
            BindingValueSource::Upstream,
        );

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value_status(&expression, &bindings, session),
        )
        .expect_err("only an access chain rooted at a reference is optional");
        assert!(
            error.to_string().contains("missing"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn local_bare_binding_ref_stays_typed_during_general_resolution() {
        let bindings = bindings_from(vec![("vpc", vec![])]);
        let reference = Value::Deferred(DeferredValue::BindingRef {
            binding: absolute_binding("vpc"),
        });

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&reference, &bindings, session)
            ),
            Ok(reference)
        );
    }

    /// Test-only adapter that preserves the pre-#3248 four-arg
    /// signature so the bulky test corpus migrates mechanically.
    /// Builds the bindings view here, then delegates to the new
    /// signature.
    fn resolve_refs_with_state_and_remote_legacy(
        resources: &mut [Resource],
        current_states: &HashMap<ResourceId, State>,
        remote_bindings: &HashMap<String, HashMap<String, Value>>,
        wait_aliases: &[crate::binding_index::WaitAliasSpec],
    ) -> Result<(), ResolutionError> {
        let plan_input_states = crate::resource::into_plan_input_current_map_from_states(
            current_states.clone(),
            &crate::schema::SchemaRegistry::new(),
            &[],
        );
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: resources,
            compositions: &[],
            managed_current: &plan_input_states,
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &crate::upstream_exports::remote_bindings_for_test(
                remote_bindings.clone(),
            ),
            wait_aliases,
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_refs_with_state_and_remote(resources, &bindings, session),
        )
    }

    #[test]
    fn test_resolve_subscript_descends_into_list() {
        // `orgs.accounts[0]` against `accounts: [a, b]` resolves to `a`.
        let bindings = bindings_from(vec![(
            "orgs",
            vec![(
                "accounts",
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::String("alpha".into())),
                    Value::Concrete(ConcreteValue::String("beta".into())),
                ])),
            )],
        )]);
        let path = crate::resource::AccessPath::root_with_fields_and_subscripts(
            "orgs",
            "accounts",
            Vec::new(),
            vec![crate::resource::Subscript::Int { index: 0 }],
        );
        let ref_value = Value::Deferred(DeferredValue::ResourceRef { path });
        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("alpha".into()))
        );
    }

    #[test]
    fn test_resolve_chained_subscript_then_field_descends_into_struct() {
        // carina#3025 reproduction: `cert.list[0].name` against
        // `list: [ { name = "alpha" }, { name = "beta" } ]` resolves
        // to `"alpha"`. The resolver walks segments in source order
        // (Subscript then Field), so the post-subscript field access
        // descends into the inner map.
        use crate::resource::{AccessPath, PathSegment, Subscript};
        let inner_alpha: indexmap::IndexMap<String, Value> = vec![(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("alpha".into())),
        )]
        .into_iter()
        .collect();
        let inner_beta: indexmap::IndexMap<String, Value> = vec![(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("beta".into())),
        )]
        .into_iter()
        .collect();
        let bindings = bindings_from(vec![(
            "cert",
            vec![(
                "list",
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::Map(inner_alpha)),
                    Value::Concrete(ConcreteValue::Map(inner_beta)),
                ])),
            )],
        )]);
        let path = AccessPath::root_with_segments(
            "cert",
            "list",
            vec![
                PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                },
                PathSegment::Field {
                    name: "name".to_string(),
                },
            ],
        );
        let ref_value = Value::Deferred(DeferredValue::ResourceRef { path });
        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("alpha".into()))
        );
    }

    #[test]
    fn test_resolve_subscript_descends_into_map() {
        // `orgs.accounts["alpha"]` against `accounts: { alpha = "1", beta = "2" }`
        // resolves to `"1"`.
        let map: indexmap::IndexMap<String, Value> = vec![
            (
                "alpha".to_string(),
                Value::Concrete(ConcreteValue::String("1".into())),
            ),
            (
                "beta".to_string(),
                Value::Concrete(ConcreteValue::String("2".into())),
            ),
        ]
        .into_iter()
        .collect();
        let bindings = bindings_from(vec![(
            "orgs",
            vec![("accounts", Value::Concrete(ConcreteValue::Map(map)))],
        )]);
        let path = crate::resource::AccessPath::root_with_fields_and_subscripts(
            "orgs",
            "accounts",
            Vec::new(),
            vec![crate::resource::Subscript::Str {
                key: "alpha".into(),
            }],
        );
        let ref_value = Value::Deferred(DeferredValue::ResourceRef { path });
        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(resolved, Value::Concrete(ConcreteValue::String("1".into())));
    }

    #[test]
    fn test_resolve_subscript_out_of_range_keeps_ref() {
        // `orgs.accounts[5]` against a one-element local list keeps the
        // reference: a local desired-side view may still be incomplete.
        let bindings = bindings_from(vec![(
            "orgs",
            vec![(
                "accounts",
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("a".into()),
                )])),
            )],
        )]);
        let path = crate::resource::AccessPath::root_with_fields_and_subscripts(
            "orgs",
            "accounts",
            Vec::new(),
            vec![crate::resource::Subscript::Int { index: 5 }],
        );
        let ref_value = Value::Deferred(DeferredValue::ResourceRef { path });
        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(resolved, ref_value);
    }

    #[test]
    fn test_resolve_simple_resource_ref() {
        let bindings = bindings_from(vec![(
            "my_vpc",
            vec![(
                "id",
                Value::Concrete(ConcreteValue::String("vpc-123".into())),
            )],
        )]);

        let ref_value = Value::root_resource_ref("my_vpc".to_string(), "id".to_string(), vec![]);

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("vpc-123".into()))
        );
    }

    #[test]
    fn test_resolve_ref_value_rejects_cyclic_bindings() {
        let bindings = bindings_from(vec![
            (
                "a",
                vec![("comment", Value::root_resource_ref("b", "comment", vec![]))],
            ),
            (
                "b",
                vec![("comment", Value::root_resource_ref("a", "comment", vec![]))],
            ),
            (
                "reader",
                vec![("comment", Value::root_resource_ref("a", "comment", vec![]))],
            ),
        ]);
        let expected = ResolutionError::ReferenceCycle {
            path: vec!["a.comment".into(), "b.comment".into(), "a.comment".into()],
        };
        assert_eq!(
            expected.to_string(),
            "Circular dependency detected: a.comment -> b.comment -> a.comment",
        );
        for binding in ["a", "reader"] {
            let reference = Value::root_resource_ref(binding, "comment", vec![]);
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| {
                    assert_eq!(
                        super::resolve_ref_value(&reference, &bindings, session).unwrap_err(),
                        expected,
                    );
                    assert_eq!(
                        super::resolve_ref_value_status(&reference, &bindings, session)
                            .unwrap_err(),
                        expected,
                    );
                },
            );
        }
    }

    #[test]
    fn test_resolve_ref_value_cycle_error_clears_active_reads() {
        let reference = Value::root_resource_ref("a", "comment", vec![]);
        let cyclic = bindings_from(vec![
            (
                "a",
                vec![("comment", Value::root_resource_ref("b", "comment", vec![]))],
            ),
            ("b", vec![("comment", reference.clone())]),
        ]);
        let recovered = Value::Concrete(ConcreteValue::String("recovered".into()));
        let repaired = bindings_from(vec![("a", vec![("comment", recovered.clone())])]);
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                resolve_in_scope(
                    RuntimeContext::Session(session),
                    &Default::default(),
                    |context| {
                        assert!(matches!(
                            resolve_ref_value_in(&reference, &cyclic, context),
                            Err(ResolutionError::ReferenceCycle { .. }),
                        ));
                        crate::assert_differ_eq!(
                            resolve_ref_value_in(&reference, &repaired, context)?,
                            recovered,
                        );
                        crate::assert_differ_eq!(
                            resolve_ref_value_in(&reference, &repaired, context)?,
                            recovered,
                        );
                        Ok(())
                    },
                )
                .unwrap();
            },
        );
    }

    #[test]
    fn test_resolve_ref_value_same_binding_different_attributes_is_acyclic() {
        let expected = Value::Concrete(ConcreteValue::String("resolved".into()));
        let bindings = bindings_from(vec![(
            "a",
            vec![
                ("comment", Value::root_resource_ref("a", "name", vec![])),
                ("name", expected.clone()),
            ],
        )]);
        let reference = Value::root_resource_ref("a", "comment", vec![]);
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&reference, &bindings, session),
            ),
            Ok(expected),
        );
    }

    #[test]
    fn test_resolve_nested_refs_in_list() {
        let bindings = bindings_from(vec![(
            "my_sg",
            vec![(
                "id",
                Value::Concrete(ConcreteValue::String("sg-456".into())),
            )],
        )]);

        let list = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("static".into())),
            Value::root_resource_ref("my_sg".to_string(), "id".to_string(), vec![]),
        ]));

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&list, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::String("static".into())),
                Value::Concrete(ConcreteValue::String("sg-456".into())),
            ]))
        );
    }

    #[test]
    fn test_resolve_nested_refs_in_map() {
        let bindings = bindings_from(vec![(
            "my_subnet",
            vec![(
                "id",
                Value::Concrete(ConcreteValue::String("subnet-789".into())),
            )],
        )]);

        let map = Value::Concrete(ConcreteValue::Map(
            vec![(
                "subnet_id".to_string(),
                Value::root_resource_ref("my_subnet".to_string(), "id".to_string(), vec![]),
            )]
            .into_iter()
            .collect(),
        ));

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&map, &bindings, session),
        )
        .unwrap();
        if let Value::Concrete(ConcreteValue::Map(m)) = resolved {
            crate::assert_differ_eq!(
                m.get("subnet_id"),
                Some(&Value::Concrete(ConcreteValue::String("subnet-789".into())))
            );
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_unresolved_ref_stays_as_is() {
        let bindings: ResolvedBindings = ResolvedBindings::default();

        let ref_value =
            Value::root_resource_ref("nonexistent".to_string(), "id".to_string(), vec![]);

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(resolved, ref_value);
    }

    #[test]
    fn test_resolve_interpolation_all_resolved() {
        let bindings = bindings_from(vec![(
            "my_vpc",
            vec![(
                "vpc_id",
                Value::Concrete(ConcreteValue::String("vpc-123".into())),
            )],
        )]);

        let interp = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("subnet-".into()),
            InterpolationPart::Expr(Value::root_resource_ref(
                "my_vpc".to_string(),
                "vpc_id".to_string(),
                vec![],
            )),
        ]));

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&interp, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("subnet-vpc-123".into()))
        );
    }

    #[test]
    fn test_resolve_interpolation_partially_unresolved() {
        let bindings: ResolvedBindings = ResolvedBindings::default();

        let interp = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("subnet-".into()),
            InterpolationPart::Expr(Value::root_resource_ref(
                "my_vpc".to_string(),
                "vpc_id".to_string(),
                vec![],
            )),
        ]));

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&interp, &bindings, session),
        )
        .unwrap();
        // Should remain as Interpolation since the ref couldn't be resolved
        assert!(matches!(
            resolved,
            Value::Deferred(DeferredValue::Interpolation(_))
        ));
    }

    #[test]
    fn test_resolve_interpolation_with_non_string_types() {
        let bindings: ResolvedBindings = ResolvedBindings::default();

        let interp = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("port-".into()),
            InterpolationPart::Expr(Value::Concrete(ConcreteValue::Int(8080))),
            InterpolationPart::Literal("-enabled-".into()),
            InterpolationPart::Expr(Value::Concrete(ConcreteValue::Bool(true))),
        ]));

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&interp, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("port-8080-enabled-true".into()))
        );
    }

    #[test]
    fn test_state_attributes_merged_into_binding_map() {
        let rid = ResourceId::with_identity("test.resource", "my-vpc");
        let mut resources = vec![
            make_resource(
                "my-vpc",
                Some("my_vpc"),
                vec![(
                    "cidr_block",
                    Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
                )],
            ),
            make_resource(
                "my-subnet",
                None,
                vec![(
                    "vpc_id",
                    Value::root_resource_ref("my_vpc".to_string(), "vpc_id".to_string(), vec![]),
                )],
            ),
        ];

        let mut current_states = HashMap::new();
        current_states.insert(
            rid.clone(),
            State {
                id: rid,
                identifier: None,
                exists: true,
                attributes: vec![(
                    "vpc_id".to_string(),
                    Value::Concrete(ConcreteValue::String("vpc-abc".into())),
                )]
                .into_iter()
                .collect(),
                dependency_bindings: Default::default(),

                partial_read: None,
            },
        );

        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                resolve_refs_with_state(
                    &mut resources,
                    &crate::resource::into_plan_input_current_map_from_states(
                        current_states.clone(),
                        &crate::schema::SchemaRegistry::new(),
                        &[],
                    ),
                    session,
                )
            },
        )
        .unwrap();

        // The subnet's vpc_id should be resolved from state
        crate::assert_differ_eq!(
            resources[1].get_attr("vpc_id"),
            Some(&Value::Concrete(ConcreteValue::String("vpc-abc".into())))
        );
    }

    #[test]
    fn test_resolve_function_call_join() {
        let bindings: ResolvedBindings = ResolvedBindings::default();

        let func = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::join,
            args: vec![
                Value::Concrete(ConcreteValue::String("-".into()))
                    .try_into()
                    .unwrap(),
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::String("a".into())),
                    Value::Concrete(ConcreteValue::String("b".into())),
                    Value::Concrete(ConcreteValue::String("c".into())),
                ]))
                .try_into()
                .unwrap(),
            ],
            source_line: (0).into(),
        });

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&func, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("a-b-c".into()))
        );
    }

    #[test]
    fn test_resolve_function_call_with_resource_ref() {
        let bindings = bindings_from(vec![(
            "vpc",
            vec![(
                "id",
                Value::Concrete(ConcreteValue::String("vpc-123".into())),
            )],
        )]);

        // join("-", ["prefix", vpc.id]) should resolve vpc.id first, then evaluate
        let func = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::join,
            args: vec![
                Value::Concrete(ConcreteValue::String("-".into()))
                    .try_into()
                    .unwrap(),
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::String("prefix".into())),
                    Value::root_resource_ref("vpc".to_string(), "id".to_string(), vec![]),
                ]))
                .try_into()
                .unwrap(),
            ],
            source_line: (0).into(),
        });

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&func, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("prefix-vpc-123".into()))
        );
    }

    #[test]
    fn access_over_deferred_function_base_reduces_after_reference_resolution() {
        use crate::resource::{PathSegment, Subscript};

        let bindings = bindings_from(vec![(
            "queue",
            vec![(
                "arn",
                Value::Concrete(ConcreteValue::String(
                    "arn:aws:sqs:region:account:name".into(),
                )),
            )],
        )]);
        let value = crate::resource::apply_postfix_access(
            Value::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::split,
                args: vec![
                    Value::Concrete(ConcreteValue::String(":".into()))
                        .try_into()
                        .unwrap(),
                    Value::root_resource_ref("queue", "arn", vec![])
                        .try_into()
                        .unwrap(),
                ],
                source_line: (0).into(),
            }),
            PathSegment::Subscript {
                index: Subscript::Int { index: 5 },
            },
            0,
            AccessMissPolicy::Error,
        )
        .unwrap();

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&value, &bindings, session)
            )
            .unwrap(),
            Value::Concrete(ConcreteValue::String("name".into()))
        );
    }

    #[test]
    fn access_over_deferred_function_base_reports_out_of_range_after_resolution() {
        use crate::binding_index::BindingValueSource;
        use crate::resource::{PathSegment, Subscript};

        let mut attrs = HashMap::new();
        attrs.insert(
            "arn".to_string(),
            Value::Concrete(ConcreteValue::String("a:b:c".into())),
        );
        let mut bindings = ResolvedBindings::default();
        bindings.set("queue", attrs, BindingValueSource::Upstream);
        let value = crate::resource::apply_postfix_access(
            Value::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::split,
                args: vec![
                    Value::Concrete(ConcreteValue::String(":".into()))
                        .try_into()
                        .unwrap(),
                    Value::root_resource_ref("queue", "arn", vec![])
                        .try_into()
                        .unwrap(),
                ],
                source_line: (0).into(),
            }),
            PathSegment::Subscript {
                index: Subscript::Int { index: 5 },
            },
            0,
            AccessMissPolicy::Error,
        )
        .unwrap();

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&value, &bindings, session),
        )
        .expect_err("apply-time out-of-range access must be an error");
        assert!(
            error
                .to_string()
                .contains("index 5 out of range for list of length 3"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn computed_access_over_local_reference_reports_out_of_range_immediately() {
        use crate::binding_index::BindingValueSource;
        use crate::resource::{PathSegment, Subscript};

        let mut attrs = HashMap::new();
        attrs.insert(
            "identifier".to_string(),
            Value::Concrete(ConcreteValue::String("a-b-c".into())),
        );
        let mut bindings = ResolvedBindings::default();
        bindings.set("q", attrs, BindingValueSource::Managed);
        let value = crate::resource::apply_postfix_access(
            Value::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::split,
                args: vec![
                    Value::Concrete(ConcreteValue::String("-".into()))
                        .try_into()
                        .unwrap(),
                    Value::root_resource_ref("q", "identifier", vec![])
                        .try_into()
                        .unwrap(),
                ],
                source_line: (0).into(),
            }),
            PathSegment::Subscript {
                index: Subscript::Int { index: 5 },
            },
            7,
            AccessMissPolicy::Error,
        )
        .unwrap();

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&value, &bindings, session),
        )
        .expect_err("a computed list is final even when an input ref is local");
        assert!(
            error
                .to_string()
                .contains("index 5 out of range for list of length 3"),
            "unexpected error: {error}"
        );
        assert!(
            !error.to_string().contains("wait"),
            "range errors must not suggest wait: {error}"
        );
    }

    #[test]
    fn local_resource_path_and_postfix_access_both_defer_missing_map_key() {
        use crate::resource::{AccessPath, PathSegment, Subscript};

        let mut tags = IndexMap::new();
        tags.insert(
            "present".to_string(),
            Value::Concrete(ConcreteValue::String("value".into())),
        );
        let tags_value = Value::Concrete(ConcreteValue::Map(tags));
        let bindings = bindings_from(vec![("res", vec![("tags", tags_value.clone())])]);
        let step = PathSegment::Subscript {
            index: Subscript::Str {
                key: "missing".into(),
            },
        };
        let resource_path = Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments("res", "tags", vec![step.clone()]),
        });
        let postfix_access = crate::resource::apply_postfix_access(
            Value::root_resource_ref("res".to_string(), "tags".to_string(), vec![]),
            step,
            0,
            AccessMissPolicy::Error,
        )
        .unwrap();

        crate::assert_differ_eq!(postfix_access, resource_path);

        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&resource_path, &bindings, session)
            ),
            Ok(resource_path.clone())
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&postfix_access, &bindings, session)
            ),
            Ok(resource_path.clone())
        );
    }

    #[test]
    fn upstream_resource_path_and_postfix_access_both_error_on_missing_map_key() {
        use crate::binding_index::BindingValueSource;
        use crate::resource::{AccessPath, PathSegment, Subscript};

        let mut tags = IndexMap::new();
        tags.insert(
            "present".to_string(),
            Value::Concrete(ConcreteValue::String("value".into())),
        );
        let mut attrs = HashMap::new();
        attrs.insert(
            "tags".to_string(),
            Value::Concrete(ConcreteValue::Map(tags)),
        );
        let mut bindings = ResolvedBindings::default();
        bindings.set("res", attrs, BindingValueSource::Upstream);
        let step = PathSegment::Subscript {
            index: Subscript::Str {
                key: "missing".into(),
            },
        };
        let resource_path = Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments("res", "tags", vec![step.clone()]),
        });
        let postfix_access = crate::resource::apply_postfix_access(
            Value::root_resource_ref("res".to_string(), "tags".to_string(), vec![]),
            step,
            0,
            AccessMissPolicy::Error,
        )
        .unwrap();

        crate::assert_differ_eq!(postfix_access, resource_path);

        let expected = Err(ResolutionError::Message(
            "res.tags['missing']: key not found; available keys: 'present'".to_string(),
        ));
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&resource_path, &bindings, session)
            ),
            expected
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&postfix_access, &bindings, session)
            ),
            expected
        );
        for reference in [&resource_path, &postfix_access] {
            let error = crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value_status(reference, &bindings, session),
            )
            .expect_err("required upstream selections must keep their strict access error");
            assert_eq!(error, expected.clone().unwrap_err());
        }
    }

    #[test]
    fn resource_path_and_postfix_access_both_index_string_lists() {
        use crate::resource::{AccessPath, PathSegment, Subscript};

        let bindings = bindings_from(vec![(
            "res",
            vec![(
                "names",
                Value::Concrete(ConcreteValue::StringList(vec!["a".into(), "b".into()])),
            )],
        )]);
        let step = PathSegment::Subscript {
            index: Subscript::Int { index: 1 },
        };
        let resource_path = Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments("res", "names", vec![step.clone()]),
        });
        let postfix_access = crate::resource::apply_postfix_access(
            Value::root_resource_ref("res".to_string(), "names".to_string(), vec![]),
            step,
            0,
            AccessMissPolicy::Error,
        )
        .unwrap();

        crate::assert_differ_eq!(postfix_access, resource_path);

        let expected = Ok(Value::Concrete(ConcreteValue::String("b".into())));
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&resource_path, &bindings, session)
            ),
            expected
        );
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| resolve_ref_value(&postfix_access, &bindings, session)
            ),
            expected
        );
    }

    #[test]
    fn local_reference_wrong_shape_is_never_deferred_as_a_missing_value() {
        use crate::resource::{AccessPath, PathSegment, Subscript};

        let bindings = bindings_from(vec![(
            "q",
            vec![(
                "identifier",
                Value::Concrete(ConcreteValue::String("q-123".into())),
            )],
        )]);
        let value = Value::Deferred(DeferredValue::ResourceRef {
            path: AccessPath::root_with_segments(
                "q",
                "identifier",
                vec![PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                }],
            ),
        });

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&value, &bindings, session),
        )
        .expect_err("a String cannot become indexable after apply");
        assert!(
            error
                .to_string()
                .contains("cannot apply access [0] to string"),
            "unexpected apply-time error: {error}",
        );
        assert!(
            !error.to_string().contains("wait"),
            "wrong-shape access must never be reported as a deferred miss: {error}",
        );
    }

    #[test]
    fn test_resolve_function_call_unresolved_ref_kept() {
        let bindings: ResolvedBindings = ResolvedBindings::default();

        // If a ResourceRef in the args can't be resolved, the FunctionCall is kept
        let func = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::join,
            args: vec![
                Value::Concrete(ConcreteValue::String("-".into()))
                    .try_into()
                    .unwrap(),
                Value::Concrete(ConcreteValue::List(vec![Value::root_resource_ref(
                    "unknown".to_string(),
                    "id".to_string(),
                    vec![],
                )]))
                .try_into()
                .unwrap(),
            ],
            source_line: (0).into(),
        });

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&func, &bindings, session),
        )
        .unwrap();
        assert!(matches!(
            resolved,
            Value::Deferred(DeferredValue::FunctionCall { .. })
        ));
    }

    #[test]
    fn test_resolve_chained_field_access() {
        // web binding has a nested map: network = { vpc_id = "vpc-123" }
        let mut network_map = IndexMap::new();
        network_map.insert(
            "vpc_id".to_string(),
            Value::Concrete(ConcreteValue::String("vpc-123".into())),
        );
        let bindings = bindings_from(vec![(
            "web",
            vec![("network", Value::Concrete(ConcreteValue::Map(network_map)))],
        )]);

        // web.network.vpc_id should resolve to "vpc-123"
        let ref_value = Value::root_resource_ref(
            "web".to_string(),
            "network".to_string(),
            vec!["vpc_id".to_string()],
        );

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("vpc-123".into()))
        );
    }

    #[test]
    fn test_resolve_deeply_chained_field_access() {
        // web.output.network.vpc_id
        let mut inner_map = IndexMap::new();
        inner_map.insert(
            "vpc_id".to_string(),
            Value::Concrete(ConcreteValue::String("vpc-456".into())),
        );
        let mut output_map = IndexMap::new();
        output_map.insert(
            "network".to_string(),
            Value::Concrete(ConcreteValue::Map(inner_map)),
        );
        let bindings = bindings_from(vec![(
            "web",
            vec![("output", Value::Concrete(ConcreteValue::Map(output_map)))],
        )]);

        let ref_value = Value::root_resource_ref(
            "web".to_string(),
            "output".to_string(),
            vec!["network".to_string(), "vpc_id".to_string()],
        );

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("vpc-456".into()))
        );
    }

    #[test]
    fn test_resolve_chained_field_missing_key_keeps_ref() {
        let mut network_map = IndexMap::new();
        network_map.insert(
            "vpc_id".to_string(),
            Value::Concrete(ConcreteValue::String("vpc-123".into())),
        );
        let bindings = bindings_from(vec![(
            "web",
            vec![("network", Value::Concrete(ConcreteValue::Map(network_map)))],
        )]);

        // A local desired-side view may not contain provider-populated fields yet.
        let ref_value = Value::root_resource_ref(
            "web".to_string(),
            "network".to_string(),
            vec!["nonexistent".to_string()],
        );

        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(resolved, ref_value);
    }

    #[test]
    fn resolve_builtin_error_propagated_when_args_resolved() {
        // env() with a var name that is extremely unlikely to be set should propagate error
        let bindings: ResolvedBindings = ResolvedBindings::default();
        let value = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::env,
            args: vec![
                Value::Concrete(ConcreteValue::String(
                    "CARINA_RESOLVER_TEST_NONEXISTENT_VAR_12345"
                        .to_string()
                        .into(),
                ))
                .try_into()
                .unwrap(),
            ],
            source_line: (0).into(),
        });

        let result = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&value, &bindings, session),
        );
        assert!(
            result.is_err(),
            "Expected error for env() with missing var, got: {:?}",
            result
        );
        let err_msg = result.unwrap_err();
        assert!(
            err_msg
                .to_string()
                .contains("CARINA_RESOLVER_TEST_NONEXISTENT_VAR_12345"),
            "Error should mention the missing env var, got: {}",
            err_msg
        );
    }

    #[test]
    fn resolve_builtin_with_unresolved_ref_stays_as_function_call() {
        // join("-", vpc.tags) should stay as FunctionCall when vpc.tags is unresolved
        let bindings: ResolvedBindings = ResolvedBindings::default();
        let value = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::join,
            args: vec![
                Value::Concrete(ConcreteValue::String("-".into()))
                    .try_into()
                    .unwrap(),
                Value::root_resource_ref("vpc".to_string(), "tags".to_string(), vec![])
                    .try_into()
                    .unwrap(),
            ],
            source_line: (0).into(),
        });

        let result = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&value, &bindings, session),
        );
        assert!(result.is_ok(), "Unresolved ref should not cause error");
        match result.unwrap() {
            Value::Deferred(DeferredValue::FunctionCall { name, .. }) => assert_eq!(name, "join"),
            other => panic!("Expected FunctionCall, got: {:?}", other),
        }
    }

    #[test]
    fn resolve_refs_with_state_propagates_builtin_error() {
        let mut resources = vec![make_resource(
            "test",
            None,
            vec![(
                "value",
                Value::Deferred(DeferredValue::FunctionCall {
                    name: crate::builtins::BuiltinFunction::env,
                    args: vec![
                        Value::Concrete(ConcreteValue::String(
                            "CARINA_RESOLVER_STATE_TEST_NONEXISTENT_VAR_12345"
                                .to_string()
                                .into(),
                        ))
                        .try_into()
                        .unwrap(),
                    ],
                    source_line: (0).into(),
                }),
            )],
        )];

        let current_states: HashMap<ResourceId, State> = HashMap::new();
        let result = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                resolve_refs_with_state(
                    &mut resources,
                    &crate::resource::into_plan_input_current_map_from_states(
                        current_states.clone(),
                        &crate::schema::SchemaRegistry::new(),
                        &[],
                    ),
                    session,
                )
            },
        );
        assert!(
            result.is_err(),
            "Expected error from resolve_refs_with_state, got Ok"
        );
        let err_msg = result.unwrap_err();
        assert!(
            err_msg
                .to_string()
                .contains("CARINA_RESOLVER_STATE_TEST_NONEXISTENT_VAR_12345"),
            "Error should mention the missing env var, got: {}",
            err_msg
        );
    }

    #[test]
    fn test_resolve_upstream_state_binding() {
        // Simulate a resource that references an upstream_state binding:
        // network.vpc.vpc_id where network is an upstream_state
        let mut resources = vec![make_resource(
            "web-sg",
            None,
            vec![(
                "vpc_id",
                // network.vpc.vpc_id -> ResourceRef { binding: "network", attribute: "vpc", field_path: ["vpc_id"] }
                Value::root_resource_ref(
                    "network".to_string(),
                    "vpc".to_string(),
                    vec!["vpc_id".to_string()],
                ),
            )],
        )];

        let current_states: HashMap<ResourceId, State> = HashMap::new();

        // Build remote bindings: network -> { vpc -> Map { vpc_id -> "vpc-123" } }
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        let mut vpc_attrs = IndexMap::new();
        vpc_attrs.insert(
            "vpc_id".to_string(),
            Value::Concrete(ConcreteValue::String("vpc-123".into())),
        );
        vpc_attrs.insert(
            "cidr_block".to_string(),
            Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
        );
        let mut network_map = HashMap::new();
        network_map.insert(
            "vpc".to_string(),
            Value::Concrete(ConcreteValue::Map(vpc_attrs)),
        );
        remote_bindings.insert("network".to_string(), network_map);

        resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &current_states,
            &remote_bindings,
            &[],
        )
        .unwrap();

        crate::assert_differ_eq!(
            resources[0].get_attr("vpc_id"),
            Some(&Value::Concrete(ConcreteValue::String("vpc-123".into())))
        );
    }

    #[test]
    fn test_resolve_upstream_state_map_subscript_substitutes_value() {
        // Issue #2435: `${orgs.accounts['registry_dev']}` against an
        // upstream that exports `accounts: map(AwsAccountId)` must
        // resolve to the concrete account id, not the literal substring
        // or an unresolved ref.
        let mut resources = vec![make_resource(
            "policy",
            None,
            vec![(
                "principal_arn",
                // orgs.accounts["registry_dev"]
                Value::Deferred(DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                        "orgs",
                        "accounts",
                        Vec::new(),
                        vec![crate::resource::Subscript::Str {
                            key: "registry_dev".into(),
                        }],
                    ),
                }),
            )],
        )];

        let mut accounts_map: IndexMap<String, Value> = IndexMap::new();
        accounts_map.insert(
            "registry_prod".to_string(),
            Value::Concrete(ConcreteValue::String("111111111111".into())),
        );
        accounts_map.insert(
            "registry_dev".to_string(),
            Value::Concrete(ConcreteValue::String("222222222222".into())),
        );
        let mut orgs_attrs = HashMap::new();
        orgs_attrs.insert(
            "accounts".to_string(),
            Value::Concrete(ConcreteValue::Map(accounts_map)),
        );
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("orgs".to_string(), orgs_attrs);

        resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &HashMap::new(),
            &remote_bindings,
            &[],
        )
        .unwrap();

        crate::assert_differ_eq!(
            resources[0].get_attr("principal_arn"),
            Some(&Value::Concrete(ConcreteValue::String(
                "222222222222".into()
            ))),
        );
    }

    #[test]
    fn test_resolve_upstream_state_map_subscript_missing_key_errors() {
        // Issue #2435 acceptance: when the upstream map IS loaded
        // (concrete `Value::Map`) but the requested string key is not
        // among its entries, the resolver must surface a clear error
        // naming the binding, attribute, and key — otherwise a typo
        // silently leaves the missing export unresolved.
        let mut resources = vec![make_resource(
            "policy",
            None,
            vec![(
                "principal_arn",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                        "orgs",
                        "accounts",
                        Vec::new(),
                        vec![crate::resource::Subscript::Str {
                            key: "registry_qa".into(),
                        }],
                    ),
                }),
            )],
        )];

        let mut accounts_map: IndexMap<String, Value> = IndexMap::new();
        accounts_map.insert(
            "registry_prod".to_string(),
            Value::Concrete(ConcreteValue::String("111111111111".into())),
        );
        accounts_map.insert(
            "registry_dev".to_string(),
            Value::Concrete(ConcreteValue::String("222222222222".into())),
        );
        let mut orgs_attrs = HashMap::new();
        orgs_attrs.insert(
            "accounts".to_string(),
            Value::Concrete(ConcreteValue::Map(accounts_map)),
        );
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("orgs".to_string(), orgs_attrs);

        let err = resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &HashMap::new(),
            &remote_bindings,
            &[],
        )
        .expect_err("missing key in concrete upstream map must error");
        assert!(
            err.to_string().contains("registry_qa"),
            "error must name the missing key, got: {err}"
        );
        // Should also list available keys so the user can fix the typo.
        assert!(
            err.to_string().contains("registry_prod") && err.to_string().contains("registry_dev"),
            "error should list known keys, got: {err}"
        );
    }

    #[test]
    fn test_resolve_upstream_state_map_subscript_empty_map_errors() {
        // Empty `Value::Map` exists but has no keys — the error must
        // still fire and the available-keys list must say so explicitly
        // ("<no keys>") rather than render an empty string.
        let mut orgs_attrs = HashMap::new();
        orgs_attrs.insert(
            "accounts".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        );
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("orgs".to_string(), orgs_attrs);

        let mut resources = vec![make_resource(
            "policy",
            None,
            vec![(
                "principal_arn",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                        "orgs",
                        "accounts",
                        Vec::new(),
                        vec![crate::resource::Subscript::Str {
                            key: "registry_dev".into(),
                        }],
                    ),
                }),
            )],
        )];
        let err = resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &HashMap::new(),
            &remote_bindings,
            &[],
        )
        .expect_err("empty map subscript must error");
        assert!(
            err.to_string().contains("<no keys>"),
            "empty-map error must say '<no keys>', got: {err}"
        );
    }

    #[test]
    fn test_resolve_upstream_state_map_subscript_unloaded_keeps_ref() {
        // The new missing-key error must NOT fire when the upstream
        // binding itself is not in the resolver's input view. Keep the ref
        // until the caller installs bindings. This guards against a refactor that
        // hoists the subscript walk above the binding-presence check.
        let mut resources = vec![make_resource(
            "policy",
            None,
            vec![(
                "principal_arn",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                        "orgs",
                        "accounts",
                        Vec::new(),
                        vec![crate::resource::Subscript::Str {
                            key: "anything".into(),
                        }],
                    ),
                }),
            )],
        )];

        let remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &HashMap::new(),
            &remote_bindings,
            &[],
        )
        .expect("unloaded upstream subscript must not error");
        assert!(
            matches!(
                resources[0].get_attr("principal_arn"),
                Some(Value::Deferred(DeferredValue::ResourceRef { .. }))
            ),
            "ref must stay as ResourceRef when upstream is not loaded"
        );
    }

    #[test]
    fn test_resolve_upstream_state_chained_subscripts() {
        // `orgs.regions['us'][0]` against a `map(list(String))` should
        // walk the map, then index into the list, returning the leaf.
        let inner_list = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("aza".into())),
            Value::Concrete(ConcreteValue::String("azb".into())),
        ]));
        let mut regions_map: IndexMap<String, Value> = IndexMap::new();
        regions_map.insert("us".to_string(), inner_list);
        let mut orgs_attrs = HashMap::new();
        orgs_attrs.insert(
            "regions".to_string(),
            Value::Concrete(ConcreteValue::Map(regions_map)),
        );
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("orgs".to_string(), orgs_attrs);

        let mut resources = vec![make_resource(
            "policy",
            None,
            vec![(
                "az",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                        "orgs",
                        "regions",
                        Vec::new(),
                        vec![
                            crate::resource::Subscript::Str { key: "us".into() },
                            crate::resource::Subscript::Int { index: 0 },
                        ],
                    ),
                }),
            )],
        )];
        resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &HashMap::new(),
            &remote_bindings,
            &[],
        )
        .unwrap();
        crate::assert_differ_eq!(
            resources[0].get_attr("az"),
            Some(&Value::Concrete(ConcreteValue::String("aza".into())))
        );
    }

    #[test]
    fn test_resolve_upstream_state_chained_subscript_missing_key_errors() {
        // `orgs.regions['eu'][0]` where map has only 'us' — the missing
        // string key surfaces the same key-not-found error as the
        // single-subscript case.
        let mut regions_map: IndexMap<String, Value> = IndexMap::new();
        regions_map.insert(
            "us".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("aza".into()),
            )])),
        );
        let mut orgs_attrs = HashMap::new();
        orgs_attrs.insert(
            "regions".to_string(),
            Value::Concrete(ConcreteValue::Map(regions_map)),
        );
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("orgs".to_string(), orgs_attrs);

        let mut resources = vec![make_resource(
            "policy",
            None,
            vec![(
                "az",
                Value::Deferred(DeferredValue::ResourceRef {
                    path: crate::resource::AccessPath::root_with_fields_and_subscripts(
                        "orgs",
                        "regions",
                        Vec::new(),
                        vec![
                            crate::resource::Subscript::Str { key: "eu".into() },
                            crate::resource::Subscript::Int { index: 0 },
                        ],
                    ),
                }),
            )],
        )];
        let err = resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &HashMap::new(),
            &remote_bindings,
            &[],
        )
        .expect_err("chained subscript with missing key must error");
        assert!(
            err.to_string().contains("eu") && err.to_string().contains("us"),
            "error must mention the missing key and known keys, got: {err}"
        );
    }

    #[test]
    fn test_resolve_upstream_state_missing_export_errors() {
        let mut resources = vec![make_resource(
            "web-sg",
            None,
            vec![(
                "vpc_id",
                Value::root_resource_ref(
                    "network".to_string(),
                    "nonexistent".to_string(),
                    vec!["vpc_id".to_string()],
                ),
            )],
        )];

        let current_states: HashMap<ResourceId, State> = HashMap::new();
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("network".to_string(), HashMap::new());

        assert_eq!(
            resolve_refs_with_state_and_remote_legacy(
                &mut resources,
                &current_states,
                &remote_bindings,
                &[],
            ),
            Err(ResolutionError::MissingUpstreamExport {
                binding: "network".into(),
                export: "nonexistent".into(),
            }),
        );
    }

    /// Loaded upstream misses must fail before the display stamping pass.
    #[test]
    fn test_resolve_refs_for_plan_rejects_top_level_missing_upstream_export() {
        let mut resources = vec![make_resource(
            "web-sg",
            None,
            vec![(
                "vpc_id",
                Value::root_resource_ref(
                    "network".to_string(),
                    "vpc".to_string(),
                    vec!["vpc_id".to_string()],
                ),
            )],
        )];
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("network".to_string(), HashMap::new());

        assert_eq!(
            resolve_refs_with_state_and_remote_legacy(
                &mut resources,
                &HashMap::new(),
                &remote_bindings,
                &[]
            ),
            Err(ResolutionError::MissingUpstreamExport {
                binding: "network".into(),
                export: "vpc".into(),
            }),
        );
    }

    /// Apply uses the same required-reference boundary as plan.
    #[test]
    fn test_resolve_refs_with_state_and_remote_rejects_missing_upstream_export() {
        let mut resources = vec![make_resource(
            "web-sg",
            None,
            vec![(
                "vpc_id",
                Value::root_resource_ref(
                    "network".to_string(),
                    "vpc".to_string(),
                    vec!["vpc_id".to_string()],
                ),
            )],
        )];
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("network".to_string(), HashMap::new());

        assert_eq!(
            resolve_refs_with_state_and_remote_legacy(
                &mut resources,
                &HashMap::new(),
                &remote_bindings,
                &[],
            ),
            Err(ResolutionError::MissingUpstreamExport {
                binding: "network".into(),
                export: "vpc".into(),
            }),
        );
    }

    /// Refs to non-upstream bindings must not be marked, so existing
    /// diagnostics for in-DSL `let` typos keep working.
    #[test]
    fn test_resolve_refs_for_plan_leaves_non_upstream_refs() {
        let mut resources = vec![make_resource(
            "web-sg",
            None,
            vec![(
                "vpc_id",
                Value::root_resource_ref("main".to_string(), "vpc_id".to_string(), Vec::new()),
            )],
        )];
        let remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();

        resolve_refs_with_state_and_remote_legacy(
            &mut resources,
            &HashMap::new(),
            &remote_bindings,
            &[],
        )
        .unwrap();

        assert!(matches!(
            resources[0].get_attr("vpc_id"),
            Some(Value::Deferred(DeferredValue::ResourceRef { .. }))
        ));
    }

    /// Required upstream refs nested inside a `List` must be reached too — e.g.
    /// `security_group_ids = [network.public_sg, network.private_sg]`.
    #[test]
    fn test_resolve_refs_for_plan_rejects_missing_upstream_export_inside_list() {
        let mut resources = vec![make_resource(
            "instance",
            None,
            vec![(
                "security_group_ids",
                Value::Concrete(ConcreteValue::List(vec![
                    Value::root_resource_ref(
                        "network".to_string(),
                        "public_sg".to_string(),
                        Vec::new(),
                    ),
                    Value::root_resource_ref(
                        "network".to_string(),
                        "private_sg".to_string(),
                        Vec::new(),
                    ),
                ])),
            )],
        )];
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("network".to_string(), HashMap::new());

        assert_eq!(
            resolve_refs_with_state_and_remote_legacy(
                &mut resources,
                &HashMap::new(),
                &remote_bindings,
                &[]
            ),
            Err(ResolutionError::MissingUpstreamExport {
                binding: "network".into(),
                export: "public_sg".into(),
            }),
        );
    }

    /// Even a rejected upstream reference retains its dependency metadata.
    #[test]
    fn test_resolve_refs_for_plan_preserves_dependency_bindings_on_missing_export() {
        let mut resources = vec![make_resource(
            "web-sg",
            None,
            vec![(
                "vpc_id",
                Value::root_resource_ref(
                    "network".to_string(),
                    "vpc".to_string(),
                    vec!["vpc_id".to_string()],
                ),
            )],
        )];
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("network".to_string(), HashMap::new());

        assert_eq!(
            resolve_refs_with_state_and_remote_legacy(
                &mut resources,
                &HashMap::new(),
                &remote_bindings,
                &[]
            ),
            Err(ResolutionError::MissingUpstreamExport {
                binding: "network".into(),
                export: "vpc".into(),
            }),
        );

        assert!(
            resources[0]
                .dependencies
                .value_bindings
                .contains(&absolute_binding("network")),
            "dependency_bindings must record the upstream binding even after rejection"
        );
    }

    /// Required upstream refs nested inside `Map` must reach the same error.
    #[test]
    fn test_resolve_refs_for_plan_rejects_missing_upstream_export_inside_map() {
        let inner = Value::root_resource_ref(
            "network".to_string(),
            "vpc".to_string(),
            vec!["vpc_id".to_string()],
        );
        let mut tag_map: indexmap::IndexMap<String, Value> = indexmap::IndexMap::new();
        tag_map.insert("VpcId".to_string(), inner);
        let mut resources = vec![make_resource(
            "web-sg",
            None,
            vec![("tags", Value::Concrete(ConcreteValue::Map(tag_map)))],
        )];
        let mut remote_bindings: HashMap<String, HashMap<String, Value>> = HashMap::new();
        remote_bindings.insert("network".to_string(), HashMap::new());

        assert_eq!(
            resolve_refs_with_state_and_remote_legacy(
                &mut resources,
                &HashMap::new(),
                &remote_bindings,
                &[]
            ),
            Err(ResolutionError::MissingUpstreamExport {
                binding: "network".into(),
                export: "vpc".into(),
            }),
        );
    }

    /// carina#3085 design Test plan item 3: `resolve_ref_value` on a
    /// `<wait-binding>.<attr>` ResourceRef resolves through the
    /// materialised wait alias to the target's value — not left as an
    /// unresolved ref. Exercises the resolver layer directly (the
    /// real-pipeline E2E lives in `tests/wait_downstream_apply.rs`).
    #[test]
    fn resolve_ref_value_resolves_wait_binding_passthrough() {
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
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &[cert],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[crate::binding_index::WaitAliasSpec {
                binding: absolute_binding("cert_issued"),
                target: absolute_binding("cert"),
            }],
        });
        let path = crate::resource::AccessPath::root("cert_issued", "certificate_arn");
        let ref_value = Value::Deferred(DeferredValue::ResourceRef { path });
        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String(
                "arn:aws:acm:us-east-1:1:certificate/abc".into()
            )),
            "cert_issued.certificate_arn must resolve through the wait \
             alias to cert's value, not stay an unresolved ResourceRef"
        );
    }

    /// A wait binding whose target is absent: the ref is left intact
    /// (the existing `Ok(value.clone())` fallthrough), so the existing
    /// PlanError path — not a panic — surfaces it.
    #[test]
    fn resolve_ref_value_wait_binding_absent_target_left_intact() {
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &[] as &[Resource],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[crate::binding_index::WaitAliasSpec {
                binding: absolute_binding("cert_issued"),
                target: absolute_binding("nonexistent"),
            }],
        });
        let path = crate::resource::AccessPath::root("cert_issued", "certificate_arn");
        let ref_value = Value::Deferred(DeferredValue::ResourceRef { path });
        let resolved = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value(&ref_value, &bindings, session),
        )
        .unwrap();
        crate::assert_differ_eq!(
            resolved,
            ref_value,
            "no alias when target absent → ref stays intact (existing PlanError surfaces it)"
        );
    }

    #[test]
    fn public_builtin_reads_admit_only_the_selected_observation() {
        let mut bindings = ResolvedBindings::default();
        bindings.set(
            "source",
            HashMap::from([(
                "tags".into(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([
                    (
                        "pub".into(),
                        Value::Concrete(ConcreteValue::String("visible".into())),
                    ),
                    (
                        "private".into(),
                        Value::Deferred(DeferredValue::Secret(
                            crate::resource::SecretPayload::from_observation(Value::Concrete(
                                ConcreteValue::Bool(true),
                            )),
                        )),
                    ),
                ]))),
            )]),
            BindingValueSource::Managed,
        );
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let reference = |key: Option<&str>| {
            Value::root_resource_ref(
                "source",
                "tags",
                key.into_iter().map(str::to_owned).collect(),
            )
        };
        let call = |name, value: Value| {
            Value::Deferred(DeferredValue::FunctionCall {
                name,
                args: vec![value.try_into().unwrap()],
                source_line: 0.into(),
            })
        };
        for value in [
            call(crate::builtins::BuiltinFunction::keys, reference(None)),
            call(
                crate::builtins::BuiltinFunction::upper,
                reference(Some("private")),
            ),
        ] {
            let error =
                crate::validation::deferred_types::with_session_for_test(&config, |session| {
                    resolve_ref_value(&value, &bindings, session)
                })
                .unwrap_err();
            assert!(matches!(error, ResolutionError::SecretInPublicPosition(_)));
        }
        let value = call(
            crate::builtins::BuiltinFunction::upper,
            reference(Some("pub")),
        );
        let resolved =
            crate::validation::deferred_types::with_session_for_test(&config, |session| {
                resolve_ref_value(&value, &bindings, session)
            })
            .unwrap();
        crate::assert_differ_eq!(
            resolved,
            Value::Concrete(ConcreteValue::String("VISIBLE".into()))
        );
    }
}

#[cfg(test)]
mod runtime_provider_type_tests {
    use super::*;
    use crate::parser::{OwnedTypeIdentity, ProviderContext, ProviderCustomTypes, parse_file};
    use crate::schema::{RefinedScalarKind, TypeIdentity};
    use crate::validation::deferred_types::ProviderTypeCheckDiagnostic;

    #[test]
    fn settlement_runtime_function_arguments_and_returns_use_catalog_authority() {
        for source in [
            "fn f(x: ready.ReadyId) { x }",
            "fn f(x: String): ready.ReadyId { x }",
        ] {
            let mut parsed = parse_file(
                source,
                std::path::Path::new("/project/functions.crn"),
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            )
            .unwrap();
            let mut function = parsed.user_functions.shift_remove("f").unwrap();
            function.body.source_file = Some(std::path::PathBuf::from("/project/functions.crn"));
            let arguments = [crate::resource::FunctionArgument::from_value(
                crate::resource::PublicValue::admit(crate::resource::AuthoredValue::Concrete(
                    crate::resource::AuthoredConcreteValue::String("bad".into()),
                ))
                .unwrap(),
            )];
            let bindings = ResolvedBindings::for_authored_validation(&parsed);
            let loaded = ProviderContext {
                custom_types: ProviderCustomTypes::loaded(
                    std::collections::HashSet::from([OwnedTypeIdentity::provider(
                        "ready",
                        TypeIdentity::new(Some("ready"), Vec::<String>::new(), "ReadyId"),
                        RefinedScalarKind::String,
                    )]),
                    Box::new(|target, _| {
                        Err(crate::parser::fixture_custom_type_rejection(
                            target,
                            "rejected by ready",
                        ))
                    }),
                ),
                ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
            };
            let error =
                crate::validation::deferred_types::with_session_for_test(&loaded, |session| {
                    evaluate_runtime_user_function(&function, &arguments, &bindings, session, 8)
                })
                .unwrap_err();
            assert!(error.to_string().contains("rejected by ready"), "{error}");
            let partial = ProviderContext {
                custom_types: loaded
                    .custom_types
                    .with_failed_providers(std::collections::BTreeSet::from(["broken".into()])),
                ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
            };
            let error =
                crate::validation::deferred_types::with_session_for_test(&partial, |session| {
                    evaluate_runtime_user_function(&function, &arguments, &bindings, session, 8)
                })
                .unwrap_err();
            assert!(error.to_string().contains("rejected by ready"), "{error}");

            let result = crate::validation::deferred_types::TypeCheckSession::run(
                &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                |unloaded| {
                    evaluate_runtime_user_function(&function, &arguments, &bindings, unloaded, 8)
                        .unwrap();
                },
            );
            assert!(
                matches!(result.diagnostics(), [ProviderTypeCheckDiagnostic::Deferred(warning)] if warning.file.as_deref() == Some("/project/functions.crn")),
                "{:?}",
                result.diagnostics()
            );
        }
    }
}
