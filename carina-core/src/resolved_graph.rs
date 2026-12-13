//! The single fallible transition from authored dependency operands to
//! complete scheduler addresses.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Deref;

use indexmap::IndexMap;

use crate::eval_value::UnexpandedResourceHandle;
use crate::parser::{
    File, ResourceTypePath, UnexpandedCompositionAttribute, UnexpandedDependencies,
    UnexpandedDependencyOperand, WaitBinding,
};
use crate::resource::{
    AbsoluteBindingAddress, AccessMissPolicy, AccessPath, BindingAddress, CanonicalAuthoredPair,
    ConcreteValue, DataSource, DeferredValue, DependencyRoute, InterpolationPart,
    LiveCompositionAttribute, LoopSlot, NoPlaceholder, PathSegment, PersistedDestroyDependencies,
    PlaceholderKind, ResolvedDataSource, ResolvedDependencies, ResolvedDependencyReads,
    ResolvedResource, ResolvedResourceId, Resource, ResourceId, ResourceIdentity,
    SYNTHETIC_TYPE_PREFIX, Value, resolve_resource_ignore_changes,
};
use crate::schema::SchemaRegistry;
use crate::wait::{ManagedWaitTarget, ResolvedWaitBinding};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExpandedGraphResolutionError {
    #[error(transparent)]
    SecretInPublicPosition(#[from] crate::resource::SecretInPublicPosition),
    #[error("{}", crate::resource::INSIDE_SECRET_MESSAGE)]
    InsideSecret,
    #[error("expanded binding '{binding}' resolves to more than one graph address")]
    AmbiguousBinding { binding: String },
    #[error("{owner}: dependency target '{reference}' does not exist")]
    MissingDependency { owner: String, reference: String },
    #[error("{owner}: expected a managed resource handle; '{reference}' is a data source")]
    DataSourceHandle { owner: String, reference: String },
    #[error("{owner}: expected a managed resource handle; '{reference}' is a wait")]
    WaitHandle { owner: String, reference: String },
    #[error(
        "{owner}: expected resource handle {}; got resource handle {} from '{reference}'",
        types.expected(),
        types.actual()
    )]
    HandleTypeMismatch {
        owner: String,
        reference: String,
        types: crate::schema::MismatchTypeNames,
    },
    #[error("module handle output '{output}' belongs to missing composition '{composition}'")]
    MissingComposition { output: String, composition: String },
    #[error("module handle output cycle: {cycle}")]
    HandleCycle { cycle: String },
    #[error("composition dependency cycle: {cycle}")]
    CompositionCycle { cycle: String },
    #[error("destroy-dependency projection cycle: {cycle}")]
    DestroyProjectionCycle { cycle: String },
    #[error(
        "{owner}: module handle output '{reference}' is a resource handle, not a value; select one of its attributes"
    )]
    BareHandleValue { owner: String, reference: String },
    #[error(
        "{owner}: cannot apply access {step} to resource handle '{reference}'; select a resource attribute"
    )]
    InvalidHandleValueAccess {
        owner: String,
        reference: String,
        step: PathSegment,
    },
    #[error("{owner}: failed to rebuild value access after handle resolution: {error}")]
    ValueAccess {
        owner: String,
        error: GraphExpressionError,
    },
    #[error(
        "evaluated resource '{evaluated}' does not match authored dependency source '{authored}'"
    )]
    MismatchedResourcePair {
        evaluated: Box<ResourceId>,
        authored: Box<ResourceId>,
    },
    #[error("bootstrap resource {id} is absent from the parsed configuration")]
    MissingBootstrapResource { id: Box<ResourceId> },
    #[error(transparent)]
    BackendResource(BackendResourceError),
    #[error(transparent)]
    Resource(#[from] crate::resource::ResolvedResourceError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendResourceError {
    #[error("Backend has no resolved bucket name")]
    MissingBucket,
    #[error("invalid backend bucket provider identifier")] // error-chain: caller-renders-sources
    Identifier(#[source] crate::provider::EmptyAppliedIdentifier),
    #[error("invalid backend bucket resource identity")] // error-chain: caller-renders-sources
    Identity(#[source] crate::resource::ResourceIdentityError),
    #[error(
        "No managed resource schema registered for state bucket type '{provider}.{resource_type}'"
    )]
    MissingSchema {
        provider: String,
        resource_type: String,
    },
}

impl From<BackendResourceError> for ExpandedGraphResolutionError {
    fn from(error: BackendResourceError) -> Self {
        Self::BackendResource(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphExpressionError {
    #[error(transparent)]
    Access(crate::resource::ValueAccessError),
    #[error(transparent)]
    Integer(crate::integer_arithmetic::IntegerOperandError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpandedTarget {
    Managed {
        id: ResolvedResourceId,
        value_binding: AbsoluteBindingAddress,
    },
    DataSource {
        id: ResolvedResourceId,
    },
    Wait {
        id: ResolvedResourceId,
        target: ExpandedWaitTarget,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpandedWaitTarget {
    Managed(ResolvedResourceId),
    // Wait resolution reports invalid/missing targets later, preserving error order.
    Invalid,
}

#[derive(Debug, Clone, Default)]
struct ValueDependencyTargets(BTreeMap<ResolvedResourceId, DependencyRoute>);

impl ValueDependencyTargets {
    fn insert(&mut self, id: ResolvedResourceId, route: DependencyRoute) {
        self.0
            .entry(id)
            .and_modify(|existing| *existing = existing.merge(route))
            .or_insert(route);
    }

    fn extend(&mut self, dependencies: Self) {
        for (id, route) in dependencies {
            self.insert(id, route);
        }
    }
}

impl IntoIterator for ValueDependencyTargets {
    type Item = (ResolvedResourceId, DependencyRoute);
    type IntoIter = std::collections::btree_map::IntoIter<ResolvedResourceId, DependencyRoute>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl ExpandedTarget {
    fn id(&self) -> &ResolvedResourceId {
        match self {
            Self::Managed { id, .. } | Self::DataSource { id } | Self::Wait { id, .. } => id,
        }
    }
}

/// Authored and persisted binding lookups, plus identity-based scheduler targets.
/// Configured bindings take precedence over persisted orphan aliases.
#[derive(Debug, Clone, Default)]
struct ExpandedTargets {
    bindings: HashMap<AbsoluteBindingAddress, ExpandedTarget>,
    identities: HashMap<AbsoluteBindingAddress, Vec<ExpandedTarget>>,
    prior_bindings: HashMap<AbsoluteBindingAddress, Vec<ExpandedTarget>>,
}

impl ExpandedTargets {
    fn insert_into(
        map: &mut HashMap<AbsoluteBindingAddress, ExpandedTarget>,
        name: AbsoluteBindingAddress,
        target: ExpandedTarget,
    ) -> Result<(), ExpandedGraphResolutionError> {
        if let Some(existing) = map.get(&name) {
            if existing == &target {
                return Ok(());
            }
            match (existing, &target) {
                // Preserve the pre-existing address lookup contract: a
                // managed target wins over a data source at the same
                // authored binding.
                (ExpandedTarget::Managed { .. }, ExpandedTarget::DataSource { .. }) => {
                    return Ok(());
                }
                (ExpandedTarget::DataSource { .. }, ExpandedTarget::Managed { .. }) => {
                    map.insert(name, target);
                    return Ok(());
                }
                (ExpandedTarget::Managed { .. }, ExpandedTarget::Managed { .. })
                | (ExpandedTarget::DataSource { .. }, ExpandedTarget::DataSource { .. })
                | (ExpandedTarget::Wait { .. }, ExpandedTarget::Wait { .. })
                | (ExpandedTarget::Managed { .. }, ExpandedTarget::Wait { .. })
                | (ExpandedTarget::DataSource { .. }, ExpandedTarget::Wait { .. })
                | (ExpandedTarget::Wait { .. }, ExpandedTarget::Managed { .. })
                | (ExpandedTarget::Wait { .. }, ExpandedTarget::DataSource { .. }) => {
                    return Err(ExpandedGraphResolutionError::AmbiguousBinding {
                        binding: name.to_string(),
                    });
                }
            }
        }
        map.insert(name, target);
        Ok(())
    }

    fn insert_binding(
        &mut self,
        binding: AbsoluteBindingAddress,
        target: ExpandedTarget,
    ) -> Result<(), ExpandedGraphResolutionError> {
        Self::insert_into(&mut self.bindings, binding, target)
    }

    fn insert_identity(
        &mut self,
        identity: AbsoluteBindingAddress,
        target: ExpandedTarget,
    ) -> Result<(), ExpandedGraphResolutionError> {
        let targets = self.identities.entry(identity).or_default();
        // The scheduler catalog keeps managed targets when identity spellings
        // collide with data sources, including unbound rows. Retain every
        // distinct target within the selected kind.
        match &target {
            ExpandedTarget::Managed { .. } => {
                targets.retain(|existing| !matches!(existing, ExpandedTarget::DataSource { .. }))
            }
            ExpandedTarget::DataSource { .. }
                if targets
                    .iter()
                    .any(|existing| matches!(existing, ExpandedTarget::Managed { .. })) =>
            {
                return Ok(());
            }
            ExpandedTarget::DataSource { .. } | ExpandedTarget::Wait { .. } => {}
        }
        if !targets.contains(&target) {
            targets.push(target);
        }
        Ok(())
    }

    fn get(
        &self,
        reference: &AbsoluteBindingAddress,
    ) -> Result<Option<&ExpandedTarget>, ExpandedGraphResolutionError> {
        if let Some(target) = self.bindings.get(reference) {
            return Ok(Some(target));
        }
        match self.prior_bindings.get(reference).map(Vec::as_slice) {
            Some([target]) => Ok(Some(target)),
            Some([_, _, ..]) => Err(ExpandedGraphResolutionError::AmbiguousBinding {
                binding: reference.to_string(),
            }),
            Some([]) | None => Ok(None),
        }
    }

    fn contains_key(&self, reference: &AbsoluteBindingAddress) -> bool {
        self.bindings.contains_key(reference) || self.prior_bindings.contains_key(reference)
    }

    fn managed(
        &self,
        reference: &AbsoluteBindingAddress,
        owner: &str,
    ) -> Result<ResolvedHandleTarget, ExpandedGraphResolutionError> {
        match self.get(reference)? {
            Some(ExpandedTarget::Managed { id, value_binding }) => Ok(ResolvedHandleTarget {
                id: id.clone(),
                value_binding: value_binding.clone(),
            }),
            Some(ExpandedTarget::DataSource { .. }) => {
                Err(ExpandedGraphResolutionError::DataSourceHandle {
                    owner: owner.to_string(),
                    reference: reference.to_string(),
                })
            }
            Some(ExpandedTarget::Wait { .. }) => Err(ExpandedGraphResolutionError::WaitHandle {
                owner: owner.to_string(),
                reference: reference.to_string(),
            }),
            None => Err(ExpandedGraphResolutionError::MissingDependency {
                owner: owner.to_string(),
                reference: reference.to_string(),
            }),
        }
    }

    fn value_dependency_ids(&self, target: &ExpandedTarget) -> ValueDependencyTargets {
        let mut dependencies = ValueDependencyTargets::default();
        dependencies.insert(target.id().clone(), DependencyRoute::Direct);
        if let ExpandedTarget::Wait {
            target: ExpandedWaitTarget::Managed(id),
            ..
        } = target
        {
            dependencies.insert(id.clone(), DependencyRoute::ThroughWait);
        }
        dependencies
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ValueDependencyTarget {
    Binding(AbsoluteBindingAddress),
    Attribute {
        binding: AbsoluteBindingAddress,
        attribute: String,
    },
}

impl ValueDependencyTarget {
    fn from_path(path: &AccessPath) -> Self {
        Self::Attribute {
            binding: path.binding_address().clone(),
            attribute: path.attribute().to_owned(),
        }
    }

    fn binding(&self) -> &AbsoluteBindingAddress {
        match self {
            Self::Binding(binding) | Self::Attribute { binding, .. } => binding,
        }
    }

    fn diagnostic_name(&self) -> String {
        match self {
            Self::Binding(binding) => binding.to_string(),
            Self::Attribute { binding, attribute } => binding.with_attribute(attribute).to_string(),
        }
    }
}

/// Complete address index built only after module prefixing, provider routing,
/// and anonymous identity assignment have finished.
#[derive(Debug, Clone)]
pub struct ExpandedBindingIndex {
    targets: ExpandedTargets,
    /// Every bound `for` name projected to all of its expanded managed rows.
    /// Exact resource bindings remain in `targets`; this map is consulted only
    /// when an explicit dependency names the collection binding itself.
    managed_groups: HashMap<AbsoluteBindingAddress, ResolvedDependencies>,
    handle_outputs: HashMap<AbsoluteBindingAddress, ResolvedHandleTarget>,
    composition_dependencies: HashMap<ValueDependencyTarget, ValueDependencyTargets>,
    /// Managed-row closure for every plan-scoped data-source and wait ID.
    destroy_closures: HashMap<ResolvedResourceId, PersistedDestroyDependencies>,
    managed_ids: HashSet<ResolvedResourceId>,
    /// Declared upstream-state bindings are value sources, not scheduler
    /// nodes. They are classified here so value-reference provenance can be
    /// consumed without treating a known non-node as a missing dependency.
    upstream_bindings: HashSet<AbsoluteBindingAddress>,
}

/// A bootstrap plan produced by resolving its create against its own graph.
/// The graph remains private through input admission and scheduling.
#[derive(Debug)]
pub struct ResolvedInitialCreatePlan {
    input_resources: Vec<Resource>,
    graph: ExpandedBindingIndex,
    plan: crate::input_rules::FinalizedPlan,
}

/// Input-checked bootstrap intent retaining the graph that resolved its target.
///
/// The readiness graph cannot be replaced after admission:
///
/// ```compile_fail,E0616
/// use carina_core::resolved_graph::{InputCheckedInitialCreatePlan, ExpandedBindingIndex};
/// fn swap_graph(plan: &mut InputCheckedInitialCreatePlan, other: ExpandedBindingIndex) {
///     plan.graph = other;
/// }
/// ```
#[derive(Debug)]
pub struct InputCheckedInitialCreatePlan {
    pub(crate) graph: ExpandedBindingIndex,
    pub(crate) checked: crate::input_rules::InputCheckedPlan,
}

/// One delete resolved against its own immutable graph before admission.
#[derive(Debug)]
pub struct ResolvedInitialDeletePlan {
    graph: ExpandedBindingIndex,
    plan: crate::plan::Plan,
}

/// Admitted delete intent retaining the exact graph used for resolution.
///
/// ```compile_fail,E0616
/// use carina_core::resolved_graph::{AdmittedInitialDeletePlan, ExpandedBindingIndex};
/// fn swap_graph(plan: &mut AdmittedInitialDeletePlan, other: ExpandedBindingIndex) {
///     plan.graph = other;
/// }
/// ```
#[derive(Debug)]
pub struct AdmittedInitialDeletePlan {
    pub(crate) graph: ExpandedBindingIndex,
    pub(crate) admitted: crate::plan::AdmittedPlan,
}

impl ResolvedInitialDeletePlan {
    /// Derive the implicit bucket's target and identifier from the backend configuration.
    /// The CLI authenticates and validates this configuration value. Provider and
    /// resource type select the backend implementation; the bucket field supplies
    /// both the write target and its physical identifier.
    pub fn from_backend_configuration(
        configuration: &crate::parser::ExpandedInferredFile,
        provider: &str,
        resource_type: &str,
        schemas: &SchemaRegistry,
    ) -> Result<Self, ExpandedGraphResolutionError> {
        let name = configuration
            .backend
            .as_ref()
            .and_then(|backend| backend.attributes.get("bucket"))
            .and_then(|value| match value.as_value() {
                Value::Concrete(ConcreteValue::String(name)) => Some(name.expose_plaintext()),
                _ => None,
            })
            .ok_or(BackendResourceError::MissingBucket)?;
        let identity =
            ResourceIdentity::try_from(name.to_owned()).map_err(BackendResourceError::Identity)?;
        let identifier = crate::provider::AppliedIdentifier::new(name)
            .map_err(BackendResourceError::Identifier)?;
        let resource = Resource::from_id(ResourceId::with_provider_identity(
            provider,
            resource_type,
            identity,
            None,
        ));
        if schemas
            .get(provider, resource_type, crate::schema::SchemaKind::Resource)
            .is_none()
        {
            return Err(BackendResourceError::MissingSchema {
                provider: provider.to_owned(),
                resource_type: resource_type.to_owned(),
            }
            .into());
        }
        let mut bucket_configuration = crate::parser::ExpandedInferredFile::default();
        bucket_configuration.resources.push(resource.clone());
        let graph = resolve_expanded_graph(bucket_configuration.into())?;
        graph.initial_delete_plan(resource, identifier, schemas)
    }

    pub fn admit(
        self,
        schemas: &SchemaRegistry,
    ) -> Result<AdmittedInitialDeletePlan, crate::replacement::ReplacementAdmissionError> {
        Ok(AdmittedInitialDeletePlan {
            graph: self.graph,
            admitted: self.plan.admit(schemas)?,
        })
    }
}

impl ResolvedInitialCreatePlan {
    pub(crate) fn input_resources(&self) -> &[Resource] {
        &self.input_resources
    }

    /// Select the bootstrap target and ordering from the supplied configuration.
    /// The CLI authenticates and validates the configuration; this constructor
    /// retains its graph and does not accept a separate resource value.
    pub fn from_configuration(
        configuration: crate::parser::ExpandedInferredFile,
        id: &ResourceId,
        schemas: &SchemaRegistry,
    ) -> Result<Self, ExpandedGraphResolutionError> {
        let resource = configuration
            .resources
            .iter()
            .find(|resource| &resource.id == id)
            .cloned()
            .ok_or_else(|| ExpandedGraphResolutionError::MissingBootstrapResource {
                id: Box::new(id.clone()),
            })?;
        let input_resources = configuration.resources.clone();
        let graph = resolve_expanded_graph(configuration.into())?;
        let mut plan = graph.initial_create_plan(resource, schemas)?;
        plan.input_resources = input_resources;
        Ok(plan)
    }

    /// Admit the resolved effects and retain their input obligations together
    /// with the graph that will judge readiness at dispatch.
    pub fn check_inputs_with_types(
        self,
        schemas: &SchemaRegistry,
        types: &crate::input_rules::InputTypeContext,
    ) -> Result<InputCheckedInitialCreatePlan, crate::input_rules::InputAdmissionFailure> {
        let checked = self
            .plan
            .check_inputs_with_types(schemas, &HashMap::new(), types)?;
        Ok(InputCheckedInitialCreatePlan {
            graph: self.graph,
            checked,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedHandleTarget {
    id: ResolvedResourceId,
    /// Instance-qualified binding used by ordinary deferred value references.
    /// Unlike dependency identity, value resolution still addresses the
    /// managed binding's attribute map by this canonical post-expansion name.
    value_binding: AbsoluteBindingAddress,
}

/// Replace `child.handle.attribute` with an ordinary reference to the
/// concrete managed resource selected by that handle output. The structural
/// `child.handle` prefix is consumed here and can therefore never enter a
/// provider value or a saved composition.
fn rewrite_handle_output_refs<P: PlaceholderKind>(
    value: &Value<P>,
    outputs: &HashMap<AbsoluteBindingAddress, ResolvedHandleTarget>,
    owner: &str,
) -> Result<Value<P>, ExpandedGraphResolutionError> {
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            let reference = path.binding_address().with_attribute(path.attribute());
            let Some(target) = outputs.get(&reference) else {
                return Ok(value.clone());
            };
            let Some((first, rest)) = path.segments().split_first() else {
                return Err(ExpandedGraphResolutionError::BareHandleValue {
                    owner: owner.to_string(),
                    reference: reference.to_string(),
                });
            };
            let PathSegment::Field { name } = first else {
                return Err(ExpandedGraphResolutionError::InvalidHandleValueAccess {
                    owner: owner.to_string(),
                    reference: reference.to_string(),
                    step: first.clone(),
                });
            };
            Ok(Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::from_binding(
                    target.value_binding.clone(),
                    name.clone(),
                    rest.to_vec(),
                ),
            }))
        }
        Value::Concrete(ConcreteValue::List(items)) => Ok(Value::Concrete(ConcreteValue::List(
            items
                .iter()
                .map(|item| rewrite_handle_output_refs(item, outputs, owner))
                .collect::<Result<Vec<_>, _>>()?,
        ))),
        Value::Concrete(ConcreteValue::Map(entries)) => Ok(Value::Concrete(ConcreteValue::Map(
            entries
                .iter()
                .map(|(key, entry)| {
                    rewrite_handle_output_refs(entry, outputs, owner)
                        .map(|rewritten| (key.clone(), rewritten))
                })
                .collect::<Result<_, _>>()?,
        ))),
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            Ok(Value::Deferred(DeferredValue::Interpolation(
                parts
                    .iter()
                    .map(|part| match part {
                        InterpolationPart::Literal(literal) => {
                            Ok(InterpolationPart::Literal(literal.clone()))
                        }
                        InterpolationPart::Expr(expression) => {
                            rewrite_handle_output_refs(expression, outputs, owner)
                                .map(InterpolationPart::Expr)
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )))
        }
        Value::Deferred(DeferredValue::FunctionCall { .. } | DeferredValue::Unavailable { .. }) => {
            let mut rewritten = value.clone();
            let Value::Deferred(
                DeferredValue::FunctionCall { args, .. } | DeferredValue::Unavailable { args, .. },
            ) = &mut rewritten
            else {
                unreachable!("matched a built-in call")
            };
            *args = args
                .iter()
                .map(|argument| {
                    argument
                        .try_map_value(|value| rewrite_handle_output_refs(value, outputs, owner))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rewritten)
        }
        Value::Deferred(DeferredValue::ResolvedFunctionCall {
            function,
            functions,
            args,
            source_line,
        }) => Ok(Value::Deferred(DeferredValue::ResolvedFunctionCall {
            function: function.clone(),
            functions: functions.clone(),
            args: args
                .iter()
                .map(|argument| {
                    argument
                        .try_map_value(|value| rewrite_handle_output_refs(value, outputs, owner))
                })
                .collect::<Result<Vec<_>, _>>()?,
            source_line: *source_line,
        })),
        Value::Deferred(DeferredValue::Access(access)) => {
            let base = rewrite_handle_output_refs(access.base(), outputs, owner)?;
            access
                .rebuild_with_base(base, AccessMissPolicy::Error)
                .map_err(|error| ExpandedGraphResolutionError::ValueAccess {
                    owner: owner.to_string(),
                    error: GraphExpressionError::Access(error),
                })
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            Ok(Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(rewrite_handle_output_refs(value, outputs, owner)?),
                default: Box::new(rewrite_handle_output_refs(default, outputs, owner)?),
            }))
        }
        Value::Deferred(DeferredValue::Secret(inner)) => {
            Ok(Value::Deferred(DeferredValue::Secret(inner.try_map(
                |value| rewrite_handle_output_refs(value, outputs, owner),
            )?)))
        }
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            Ok(Value::Deferred(DeferredValue::ModuleIf(Box::new(
                deferred.try_map(|value| rewrite_handle_output_refs(value, outputs, owner))?,
            ))))
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            let lhs = rewrite_handle_output_refs(expression.lhs(), outputs, owner)?;
            let rhs = rewrite_handle_output_refs(expression.rhs(), outputs, owner)?;
            let expression = expression.rebuild(lhs, rhs).map_err(|error| {
                ExpandedGraphResolutionError::ValueAccess {
                    owner: owner.to_string(),
                    error: GraphExpressionError::Integer(error),
                }
            })?;
            Ok(Value::Deferred(DeferredValue::IntegerArithmetic(
                expression,
            )))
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
            DeferredValue::BindingRef { .. }
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        ) => Ok(value.clone()),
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

impl ExpandedBindingIndex {
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn initial_create_plan_for_test(
        &self,
        resource: Resource,
        schemas: &SchemaRegistry,
    ) -> Result<ResolvedInitialCreatePlan, ExpandedGraphResolutionError> {
        self.initial_create_plan(resource, schemas)
    }

    /// Resolve a standalone delete and retain this graph through dispatch.
    pub(crate) fn initial_delete_plan(
        &self,
        resource: Resource,
        identifier: crate::provider::AppliedIdentifier,
        schemas: &SchemaRegistry,
    ) -> Result<ResolvedInitialDeletePlan, ExpandedGraphResolutionError> {
        let target = self.resolve_resource(resource, schemas)?;
        let mut plan = crate::plan::Plan::new();
        let mut dependencies = target.persisted_value_destroy_dependencies().clone();
        dependencies.extend_projected(target.persisted_explicit_destroy_dependencies());
        plan.add(crate::effect::Effect::Delete {
            id: target.resolved_id(),
            identifier,
            generation: crate::effect::EffectGeneration::Current,
            directives: target.directives.clone(),
            binding: target.binding.clone(),
            dependencies,
            explicit_dependencies: target.explicit_dependencies().clone(),
            blocked_by_updates: Default::default(),
        });
        Ok(ResolvedInitialDeletePlan {
            graph: self.clone(),
            plan,
        })
    }

    /// Resolve and finalize one bootstrap create, retaining this exact graph
    /// for the executor's dependency-ready release. No resolved plan can be
    /// attached by the caller after this transition.
    pub(crate) fn initial_create_plan(
        &self,
        resource: Resource,
        schemas: &SchemaRegistry,
    ) -> Result<ResolvedInitialCreatePlan, ExpandedGraphResolutionError> {
        let input_resources = vec![resource.clone()];
        let target = self.resolve_resource(resource, schemas)?;
        let mut plan = crate::plan::Plan::new();
        plan.add(crate::effect::Effect::Create(target));
        Ok(ResolvedInitialCreatePlan {
            input_resources,
            graph: self.clone(),
            plan: crate::input_rules::FinalizedPlan::new(plan),
        })
    }

    /// Declared inputs outside a subset plan remain known graph targets. This
    /// catalog never removes edges to endpoints present in that plan.
    pub(crate) fn scheduler_target_ids(&self) -> impl Iterator<Item = &ResolvedResourceId> {
        self.targets
            .bindings
            .values()
            .chain(self.targets.identities.values().flatten())
            .map(ExpandedTarget::id)
    }

    fn managed_target(
        &self,
        reference: &AbsoluteBindingAddress,
        owner: &str,
    ) -> Result<(ResolvedResourceId, ResourceTypePath), ExpandedGraphResolutionError> {
        if let Some(target) = self.handle_outputs.get(reference) {
            return Ok((
                target.id.clone(),
                ResourceTypePath::new(target.id.provider(), target.id.resource_type()),
            ));
        }
        let target = self.targets.managed(reference, owner)?;
        let resource_type = ResourceTypePath::new(target.id.provider(), target.id.resource_type());
        Ok((target.id, resource_type))
    }

    pub fn resolve_handle(
        &self,
        handle: &UnexpandedResourceHandle<AbsoluteBindingAddress>,
        owner: &str,
    ) -> Result<ResolvedResourceId, ExpandedGraphResolutionError> {
        let reference = handle.canonical_binding();
        let (id, actual) = self.managed_target(reference, owner)?;
        if &actual != handle.resource_type() {
            return Err(ExpandedGraphResolutionError::HandleTypeMismatch {
                owner: owner.to_string(),
                reference: handle.diagnostic_name().to_string(),
                types: crate::schema::MismatchTypeNames::for_resource_types(
                    handle.resource_type(),
                    &actual,
                ),
            });
        }
        Ok(id)
    }

    fn resolve_explicit_operand(
        &self,
        operand: &UnexpandedDependencyOperand<AbsoluteBindingAddress>,
        owner: &str,
    ) -> Result<ResolvedDependencies, ExpandedGraphResolutionError> {
        match operand {
            UnexpandedDependencyOperand::Handle(handle) => {
                Ok(std::iter::once(self.resolve_handle(handle, owner)?).collect())
            }
            UnexpandedDependencyOperand::BareBinding(binding) => {
                if let Some(group) = self.managed_groups.get(binding) {
                    return Ok(group.clone());
                }
                self.managed_target(binding, owner)
                    .map(|(id, _resource_type)| std::iter::once(id).collect())
            }
            UnexpandedDependencyOperand::AttributeSelection { binding, attribute } => {
                let reference = binding.with_attribute(attribute);
                self.managed_target(&reference, owner)
                    .map(|(id, _resource_type)| std::iter::once(id).collect())
            }
        }
    }

    fn resolve_explicit_operands(
        &self,
        operands: &UnexpandedDependencies<AbsoluteBindingAddress>,
        owner: &str,
    ) -> Result<ResolvedDependencies, ExpandedGraphResolutionError> {
        let mut dependencies = ResolvedDependencies::default();
        for operand in operands {
            dependencies.extend(self.resolve_explicit_operand(operand, owner)?);
        }
        Ok(dependencies)
    }

    fn resolve_implicit_target(
        &self,
        reference: &ValueDependencyTarget,
        owner: &str,
    ) -> Result<ValueDependencyTargets, ExpandedGraphResolutionError> {
        let binding = reference.binding();
        if let Some(target) = self.handle_outputs.get(binding) {
            let mut dependencies = ValueDependencyTargets::default();
            dependencies.insert(target.id.clone(), DependencyRoute::Direct);
            return Ok(dependencies);
        }
        if let Some(target) = self.targets.get(binding)? {
            return Ok(self.targets.value_dependency_ids(target));
        }
        if let Some(dependencies) = self.composition_dependencies.get(reference) {
            return Ok(dependencies.clone());
        }
        if self.upstream_bindings.contains(binding) {
            return Ok(ValueDependencyTargets::default());
        }
        Err(ExpandedGraphResolutionError::MissingDependency {
            owner: owner.to_string(),
            reference: binding.to_string(),
        })
    }

    fn project_resolved_dependencies(
        &self,
        dependencies: &ResolvedDependencies,
        owner: &str,
    ) -> Result<PersistedDestroyDependencies, ExpandedGraphResolutionError> {
        let mut projected = PersistedDestroyDependencies::default();
        for dependency in dependencies.iter() {
            if self.managed_ids.contains(dependency) {
                projected.extend_projected(&PersistedDestroyDependencies::from_graph_projection(
                    std::iter::once(dependency.clone()),
                ));
                continue;
            }
            let closure = self.destroy_closures.get(dependency).ok_or_else(|| {
                ExpandedGraphResolutionError::MissingDependency {
                    owner: owner.to_string(),
                    reference: dependency.to_string(),
                }
            })?;
            projected.extend_projected(closure);
        }
        Ok(projected)
    }

    fn resolve_value_dependencies<'a, P: PlaceholderKind + 'a>(
        &self,
        values: impl Iterator<Item = (&'a str, &'a Value<P>)>,
        snapshots: impl Iterator<Item = &'a AbsoluteBindingAddress>,
        owner: &str,
    ) -> Result<(ResolvedDependencies, ResolvedDependencyReads), ExpandedGraphResolutionError> {
        self.resolve_value_dependencies_with(values, snapshots, |target| {
            self.resolve_implicit_target(target, owner)
        })
    }

    fn resolve_module_argument_dependencies(
        &self,
        value: &Value,
        owner: &str,
    ) -> Result<ResolvedDependencies, ExpandedGraphResolutionError> {
        let value = rewrite_handle_output_refs(value, &self.handle_outputs, owner)?;
        let (dependencies, _) = self.resolve_value_dependencies_with(
            std::iter::once(("argument", &value)),
            std::iter::empty(),
            |target| {
                match self.resolve_implicit_target(target, owner) {
                    Err(ExpandedGraphResolutionError::MissingDependency { .. })
                        if !self.targets.contains_key(target.binding())
                            && !self.composition_dependencies.contains_key(
                                &ValueDependencyTarget::Binding(target.binding().clone()),
                            ) =>
                    {
                        // Unused, undeclared argument roots retain their terminal
                        // constraint diagnostic. Continue walking the other references:
                        // a missing output on a declared module is always an error.
                        Ok(ValueDependencyTargets::default())
                    }
                    result => result,
                }
            },
        )?;
        Ok(dependencies)
    }

    fn resolve_value_dependencies_with<'a, P: PlaceholderKind + 'a>(
        &self,
        values: impl Iterator<Item = (&'a str, &'a Value<P>)>,
        snapshots: impl Iterator<Item = &'a AbsoluteBindingAddress>,
        mut resolve_target: impl FnMut(
            &ValueDependencyTarget,
        )
            -> Result<ValueDependencyTargets, ExpandedGraphResolutionError>,
    ) -> Result<(ResolvedDependencies, ResolvedDependencyReads), ExpandedGraphResolutionError> {
        let mut dependencies = ResolvedDependencies::default();
        let mut reads = ResolvedDependencyReads::default();
        let mut referenced_bindings = HashSet::new();

        for (attribute, value) in values {
            let mut result: Result<(), ExpandedGraphResolutionError> = Ok(());
            value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
                if result.is_err() {
                    return;
                }
                let hint = if matches!(value, Value::Deferred(DeferredValue::Interpolation(_))) {
                    crate::value::format_value(value)
                } else {
                    reference.head_path().to_dot_string()
                };
                result = reference.check(|path| {
                    let binding = path.binding_address();
                    referenced_bindings.insert(binding.clone());
                    let direct = self.targets.contains_key(binding)
                        || self.handle_outputs.contains_key(binding);
                    for (id, route) in resolve_target(&ValueDependencyTarget::from_path(path))? {
                        dependencies.insert(id.clone());
                        reads.record_reference(
                            id,
                            direct.then(|| path.attribute()),
                            attribute,
                            &hint,
                            route,
                        );
                    }
                    Ok(())
                });
            });
            result?;
            let mut result: Result<(), ExpandedGraphResolutionError> = Ok(());
            value.visit_binding_refs_for_diagnostics(&mut |reference| {
                if result.is_err() {
                    return;
                }
                let hint = reference.diagnostic_path().to_dot_string();
                result = reference.check(|binding| {
                    referenced_bindings.insert(binding.clone());
                    for (id, route) in
                        resolve_target(&ValueDependencyTarget::Binding(binding.clone()))?
                    {
                        dependencies.insert(id.clone());
                        reads.record_reference(id, None, attribute, &hint, route);
                    }
                    Ok(())
                });
            });
            result?;
        }

        // Snapshots are resource-wide, not per attribute. Parsing precedes
        // module expansion, so authored module selections remain structural;
        // later folding only changes the evaluated copy. The paired
        // *_with_dependency_source transitions recover every attribute's edges
        // from that authored tree, including partially folded inputs.
        // Snapshots recover other bindings lost during evaluation. A surviving
        // reference already resolves its binding precisely; widening it to the
        // whole composition would add unrelated outputs' dependencies.
        for binding in snapshots.filter(|binding| !referenced_bindings.contains(*binding)) {
            for (id, route) in resolve_target(&ValueDependencyTarget::Binding(binding.clone()))? {
                dependencies.insert(id.clone());
                reads.ensure_unknown(id, route);
            }
        }

        Ok((dependencies, reads))
    }

    pub fn resolve_resource<S>(
        &self,
        mut resource: Resource<S>,
        schemas: &SchemaRegistry,
    ) -> Result<ResolvedResource<S>, ExpandedGraphResolutionError> {
        let owner = resource
            .binding
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| resource.id.to_string());
        for value in resource.attributes.values_mut() {
            *value = rewrite_handle_output_refs(value, &self.handle_outputs, &owner)?;
        }
        resolve_resource_ignore_changes(&mut resource, schemas)?;
        let (value_dependencies, value_dependency_reads) = self.resolve_value_dependencies(
            resource
                .attributes
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
            resource.dependencies.value_bindings.iter(),
            &owner,
        )?;
        let explicit_dependencies =
            self.resolve_explicit_operands(&resource.dependencies.depends_on, &owner)?;
        let persisted_value_destroy_dependencies =
            self.project_resolved_dependencies(&value_dependencies, &owner)?;
        let persisted_explicit_destroy_dependencies =
            self.project_resolved_dependencies(&explicit_dependencies, &owner)?;
        let resource = resource.with_dependency_phase(());
        Ok(ResolvedResource::from_resolved_parts_with_reads(
            resource,
            value_dependencies,
            explicit_dependencies,
            value_dependency_reads,
        )
        .with_persisted_destroy_dependencies(
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
        ))
    }

    /// Resolve an evaluated provider payload together with the authored value
    /// tree that supplied its dependency provenance.
    ///
    /// Evaluation can replace `parent.attribute` with its concrete value while
    /// retaining only a conservative dependency snapshot. Scheduling still
    /// needs the authored access path to prove that two updates touch disjoint
    /// attributes. This transition keeps the evaluated payload and takes all
    /// graph metadata from its exactly paired authored resource.
    pub fn resolve_resource_with_dependency_source<S>(
        &self,
        pair: CanonicalAuthoredPair<S>,
        schemas: &SchemaRegistry,
    ) -> Result<ResolvedResource<S>, ExpandedGraphResolutionError> {
        let (evaluated, authored) = pair.into_parts();
        if evaluated.id != authored.id {
            return Err(ExpandedGraphResolutionError::MismatchedResourcePair {
                evaluated: Box::new(evaluated.id),
                authored: Box::new(authored.id),
            });
        }

        let evaluated = self.resolve_resource(evaluated, schemas)?;
        let authored = self.resolve_resource(authored, schemas)?;
        let (evaluated, _, _, _, _, _) = evaluated.into_parts();
        let (
            _,
            value_dependencies,
            explicit_dependencies,
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
            value_dependency_reads,
        ) = authored.into_parts();
        Ok(ResolvedResource::from_resolved_parts_with_reads(
            evaluated,
            value_dependencies,
            explicit_dependencies,
            value_dependency_reads,
        )
        .with_persisted_destroy_dependencies(
            persisted_value_destroy_dependencies,
            persisted_explicit_destroy_dependencies,
        ))
    }

    pub fn resolve_data_source<S>(
        &self,
        mut data_source: DataSource<S>,
    ) -> Result<ResolvedDataSource<S>, ExpandedGraphResolutionError> {
        let owner = data_source
            .binding
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| data_source.id.to_string());
        for value in data_source.attributes.values_mut() {
            *value = rewrite_handle_output_refs(value, &self.handle_outputs, &owner)?;
        }
        let (value_dependencies, value_dependency_reads) = self.resolve_value_dependencies(
            data_source
                .attributes
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
            data_source.dependencies.value_bindings.iter(),
            &owner,
        )?;
        let explicit_dependencies =
            self.resolve_explicit_operands(&data_source.dependencies.depends_on, &owner)?;
        let data_source = data_source.with_dependency_phase(());
        Ok(ResolvedDataSource::from_resolved_parts_with_reads(
            data_source,
            value_dependencies,
            explicit_dependencies,
            value_dependency_reads,
        ))
    }

    /// Keep evaluated read inputs paired with the expressions that supplied
    /// their dependency provenance, including module attribute selections.
    pub fn resolve_data_source_with_dependency_source<S>(
        &self,
        evaluated: DataSource<S>,
        authored: DataSource<S>,
    ) -> Result<ResolvedDataSource<S>, ExpandedGraphResolutionError> {
        if evaluated.id != authored.id {
            return Err(ExpandedGraphResolutionError::MismatchedResourcePair {
                evaluated: Box::new(evaluated.id),
                authored: Box::new(authored.id),
            });
        }
        let evaluated = self.resolve_data_source(evaluated)?.into_inner();
        let (_, value_dependencies, explicit_dependencies, reads) =
            self.resolve_data_source(authored)?.into_parts();
        Ok(ResolvedDataSource::from_resolved_parts_with_reads(
            evaluated,
            value_dependencies,
            explicit_dependencies,
            reads,
        ))
    }

    pub fn resolve_wait_binding(
        &self,
        wait: &WaitBinding<AbsoluteBindingAddress>,
    ) -> Result<ResolvedWaitBinding, ExpandedGraphResolutionError> {
        let owner = format!("wait '{}'", wait.binding);
        let target = self.targets.managed(&wait.target, &owner)?;
        let explicit_dependencies = self.resolve_explicit_operands(&wait.depends_on, &owner)?;
        let id = wait_scheduler_id(&wait.binding);
        Ok(ResolvedWaitBinding {
            id,
            target_id: ManagedWaitTarget::from_resolved_id(target.id),
            until_raw: wait.until_raw.clone(),
            until_predicate: wait.until_predicate.clone(),
            timeout_secs: wait.timeout_secs,
            explicit_dependencies,
            line: wait.line,
        })
    }

    pub fn compile_deferred_for<S>(
        &self,
        mut template: crate::parser::DeferredForExpression<S>,
    ) -> Result<
        (
            crate::parser::CompiledDeferredForExpression<S>,
            crate::resource::DeferredDependencyTemplate,
        ),
        ExpandedGraphResolutionError,
    > {
        let owner = format!("deferred for '{}'", template.target().scheduler_key());
        template.iterable =
            rewrite_handle_output_refs(&template.iterable, &self.handle_outputs, &owner)?;
        for value in template.template_attributes_mut().values_mut() {
            *value = rewrite_handle_output_refs(value, &self.handle_outputs, &owner)?;
        }
        let (value, reads) = self.resolve_deferred_for_values(&template, &owner)?;
        let explicit = self.resolve_explicit_operands(
            &template.template_resource().dependencies().depends_on,
            &owner,
        )?;
        let persisted_value = self.project_resolved_dependencies(&value, &owner)?;
        let persisted_explicit = self.project_resolved_dependencies(&explicit, &owner)?;
        Ok((
            template.into_compiled(),
            crate::resource::DeferredDependencyTemplate::from_graph(
                value,
                explicit,
                persisted_value,
                persisted_explicit,
                reads,
            ),
        ))
    }

    fn resolve_deferred_for_values<S>(
        &self,
        template: &crate::parser::DeferredForExpression<S>,
        owner: &str,
    ) -> Result<(ResolvedDependencies, ResolvedDependencyReads), ExpandedGraphResolutionError> {
        let (mut dependencies, mut reads) = self.resolve_value_dependencies(
            template
                .attributes()
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
            template
                .template_resource()
                .dependencies()
                .value_bindings
                .iter(),
            owner,
        )?;
        let (iterable, iterable_reads) = self.resolve_value_dependencies(
            std::iter::once(("iterable", &template.iterable)),
            std::iter::empty(),
            owner,
        )?;
        dependencies.extend(iterable);
        reads.extend_unknown(iterable_reads);
        Ok((dependencies, reads))
    }
}

/// Declaration evidence needed before deferred-for expansion and final graph
/// validation. Keeping it opaque preserves loop groups, handle outputs, and
/// upstream roots when provisional reads are classified from resource slices.
#[derive(Debug, Clone, Default)]
pub struct DataSourceReadGraphMetadata {
    loop_groups: std::collections::BTreeSet<AbsoluteBindingAddress>,
    handle_outputs: Vec<UnexpandedCompositionAttribute<AbsoluteBindingAddress>>,
    upstream_bindings: HashSet<AbsoluteBindingAddress>,
}

impl DataSourceReadGraphMetadata {
    pub fn from_expanded<E, D>(
        file: &File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<
                NoPlaceholder,
                LoopSlot,
                AbsoluteBindingAddress,
            >,
    {
        Self {
            loop_groups: declared_loop_groups(file),
            handle_outputs: file
                .parser_binding_metadata
                .unexpanded_composition_attributes
                .clone(),
            upstream_bindings: file
                .upstream_states
                .iter()
                .map(|upstream| upstream.binding.clone())
                .collect(),
        }
    }
}

/// Binding registration is shared by provisional reads and the final graph.
/// Body validation and destroy-dependency projection belong to the final graph.
struct ExpandedGraphTargets {
    targets: ExpandedTargets,
    managed_groups: HashMap<AbsoluteBindingAddress, ResolvedDependencies>,
    managed_ids: HashSet<ResolvedResourceId>,
    handle_outputs: HashMap<AbsoluteBindingAddress, ResolvedHandleTarget>,
}

fn build_expanded_targets<'a, S>(
    managed: impl IntoIterator<Item = &'a Resource>,
    compositions: &[crate::resource::LiveComposition],
    data_sources: &[DataSource<S>],
    wait_bindings: impl IntoIterator<Item = (&'a AbsoluteBindingAddress, &'a AbsoluteBindingAddress)>,
    metadata: &DataSourceReadGraphMetadata,
    prior_orphans: &crate::differ::Orphans,
) -> Result<ExpandedGraphTargets, ExpandedGraphResolutionError> {
    let mut targets = ExpandedTargets::default();
    let mut managed_groups = metadata
        .loop_groups
        .iter()
        .map(|binding| (binding.clone(), ResolvedDependencies::default()))
        .collect::<HashMap<_, _>>();
    let mut managed_ids = HashSet::new();
    let mut managed_by_id = HashMap::new();
    for resource in managed {
        let id = require_resolved_id(&resource.id)?;
        managed_ids.insert(id.clone());
        managed_by_id.insert(&resource.id, resource);
        let target = ExpandedTarget::Managed {
            value_binding: resource
                .binding
                .clone()
                .unwrap_or_else(|| id.binding_address()),
            id: id.clone(),
        };
        if let Some(binding) = &resource.binding {
            targets.insert_binding(binding.clone(), target.clone())?;
            for group in loop_group_bindings_in(&metadata.loop_groups, binding) {
                if let Some(members) = managed_groups.get_mut(&group) {
                    members.insert(id.clone());
                }
            }
        }
        targets.insert_identity(id.binding_address(), target)?;
    }
    for source in data_sources {
        let id = require_resolved_id(&source.id)?;
        let target = ExpandedTarget::DataSource { id: id.clone() };
        if let Some(binding) = &source.binding {
            targets.insert_binding(binding.clone(), target.clone())?;
        }
        targets.insert_identity(id.binding_address(), target)?;
    }
    for (binding, target) in wait_bindings {
        let target = match targets.get(target) {
            Ok(Some(ExpandedTarget::Managed { id, .. })) => ExpandedWaitTarget::Managed(id.clone()),
            _ => ExpandedWaitTarget::Invalid,
        };
        targets.insert_binding(
            binding.clone(),
            ExpandedTarget::Wait {
                id: wait_scheduler_id(binding).as_resolved().clone(),
                target,
            },
        )?;
    }
    // Value resolution already exposes persisted orphan bindings during
    // refresh. Carry the same managed targets into dependency resolution,
    // with configured bindings taking precedence. Ambiguous orphan aliases
    // fail only when used, rather than invalidating unrelated graph nodes.
    let configured_non_row_bindings = compositions
        .iter()
        .map(|composition| composition.binding_address())
        .chain(metadata.upstream_bindings.iter().cloned())
        .chain(managed_groups.keys().cloned())
        .collect::<HashSet<_>>();
    for (id, orphan) in prior_orphans {
        let id = require_resolved_id(id)?;
        managed_ids.insert(id.clone());
        let value_binding = orphan
            .binding_address()
            .cloned()
            .unwrap_or_else(|| id.binding_address());
        let target = ExpandedTarget::Managed {
            id: id.clone(),
            value_binding: value_binding.clone(),
        };
        for binding in [value_binding, id.binding_address()] {
            if configured_non_row_bindings.contains(&binding) {
                continue;
            }
            let candidates = targets.prior_bindings.entry(binding).or_default();
            if !candidates.contains(&target) {
                candidates.push(target.clone());
            }
        }
    }

    let pending = metadata
        .handle_outputs
        .iter()
        .cloned()
        .map(|output| {
            if !compositions
                .iter()
                .any(|composition| composition.binding_address() == output.composition_binding)
            {
                return Err(ExpandedGraphResolutionError::MissingComposition {
                    output: output.name.clone(),
                    composition: output.composition_binding.to_string(),
                });
            }
            Ok((
                output.composition_binding.with_attribute(&output.name),
                output,
            ))
        })
        .collect::<Result<IndexMap<_, _>, ExpandedGraphResolutionError>>()?;
    let mut handle_outputs = HashMap::new();
    for composition in compositions {
        for (name, attribute) in &composition.signature.attributes {
            if let Some(id) = attribute.handle() {
                let reference = composition.binding_address().with_attribute(name);
                if pending.contains_key(&reference) {
                    continue;
                }
                let target = managed_by_id.get(id.as_inner()).ok_or_else(|| {
                    ExpandedGraphResolutionError::MissingDependency {
                        owner: format!("module handle output '{reference}'"),
                        reference: id.to_string(),
                    }
                })?;
                handle_outputs.insert(
                    reference,
                    ResolvedHandleTarget {
                        id: id.clone(),
                        value_binding: target
                            .binding
                            .clone()
                            .unwrap_or_else(|| id.binding_address()),
                    },
                );
            }
        }
    }
    for key in pending.keys() {
        resolve_pending_output(
            key,
            &pending,
            &targets,
            &mut handle_outputs,
            &mut Vec::new(),
        )?;
    }
    Ok(ExpandedGraphTargets {
        targets,
        managed_groups,
        managed_ids,
        handle_outputs,
    })
}

/// Resolve value edges for provisional data-source reads. This phase has not
/// expanded deferred resources or checked every module constraint, so it indexes
/// the available managed rows and read bindings without validating resource bodies.
/// Final planning still crosses the complete expanded-graph boundary.
pub fn resolve_data_source_read_dependencies<S: Clone>(
    managed: &[&Resource],
    prior_orphans: &crate::differ::Orphans,
    compositions: &[crate::resource::LiveComposition],
    data_sources: &[DataSource<S>],
    remote_bindings: &crate::upstream_exports::AdmittedRemoteBindings,
    wait_aliases: &[crate::binding_index::WaitAliasSpec],
    metadata: &DataSourceReadGraphMetadata,
) -> Result<Vec<ResolvedDataSource<S>>, ExpandedGraphResolutionError> {
    if data_sources.is_empty() {
        return Ok(Vec::new());
    }
    // Anonymous rows whose names consume a read receive their identities
    // after phase 2. They cannot be referenced before that reconciliation.
    let ExpandedGraphTargets {
        targets,
        managed_groups,
        managed_ids,
        handle_outputs,
    } = build_expanded_targets(
        managed
            .iter()
            .copied()
            .filter(|resource| resource.binding.is_some() || resource.id.identity_str().is_some()),
        compositions,
        data_sources,
        wait_aliases
            .iter()
            .map(|wait| (&wait.binding, &wait.target)),
        metadata,
        prior_orphans,
    )?;
    let mut upstream_bindings = metadata.upstream_bindings.clone();
    upstream_bindings.extend(
        remote_bindings
            .keys()
            .map(|binding| crate::resource::RootScope::new().resolve(binding.as_str().into())),
    );
    let mut roots = Vec::new();
    for source in data_sources {
        let mut referenced_bindings = HashSet::new();
        for value in source.attributes.values() {
            let value = rewrite_handle_output_refs(value, &handle_outputs, &source.id.to_string())?;
            value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
                let _: Result<(), std::convert::Infallible> = reference.check(|path| {
                    referenced_bindings.insert(path.binding_address().clone());
                    roots.push(ValueDependencyTarget::from_path(path));
                    Ok(())
                });
            });
            value.visit_binding_refs_for_diagnostics(&mut |reference| {
                let _: Result<(), std::convert::Infallible> = reference.check(|binding| {
                    referenced_bindings.insert(binding.clone());
                    roots.push(ValueDependencyTarget::Binding(binding.clone()));
                    Ok(())
                });
            });
        }
        roots.extend(
            source
                .dependencies
                .value_bindings
                .iter()
                .filter(|binding| !referenced_bindings.contains(*binding))
                .cloned()
                .map(ValueDependencyTarget::Binding),
        );
    }
    let composition_dependencies = composition_value_dependencies(
        compositions,
        &targets,
        &handle_outputs,
        &upstream_bindings,
        Some(&roots),
    )?;
    let graph = ExpandedBindingIndex {
        targets,
        managed_ids,
        handle_outputs,
        composition_dependencies,
        upstream_bindings,
        managed_groups,
        destroy_closures: HashMap::new(),
    };
    data_sources
        .iter()
        .cloned()
        .map(|source| graph.resolve_data_source(source))
        .collect()
}

/// A wait scheduler identity constructed from a binding or checked saved-plan input.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct WaitSchedulerId(ResolvedResourceId);

impl WaitSchedulerId {
    pub fn as_resolved(&self) -> &ResolvedResourceId {
        &self.0
    }

    /// Reload a wait scheduler identity at the saved-plan decoding boundary.
    pub(crate) fn from_recorded(scheduler_id: ResolvedResourceId) -> Result<Self, &'static str> {
        if !scheduler_id.provider().is_empty()
            || scheduler_id.provider_instance().is_some()
            || scheduler_id.resource_type() != format!("{SYNTHETIC_TYPE_PREFIX}wait")
        {
            return Err("satisfied wait scheduler_id must be a wait scheduler id");
        }
        Ok(Self(scheduler_id))
    }
}

pub fn wait_scheduler_id(binding: &AbsoluteBindingAddress) -> WaitSchedulerId {
    let identity = ResourceIdentity::try_from(binding.to_string())
        .expect("parser binding names are non-empty scheduler identities");
    WaitSchedulerId(ResolvedResourceId::with_identity(
        format!("{SYNTHETIC_TYPE_PREFIX}wait"),
        identity,
    ))
}

/// Return only authored loop groups that own this existing binding.
pub fn loop_group_bindings<E, P, T, D, B>(
    parsed: &crate::parser::File<E, P, T, D, B>,
    binding: &B,
) -> Vec<B>
where
    P: crate::resource::ValueKind,
    T: crate::resource::ValueKind,
    B: BindingAddress,
    D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
{
    loop_group_bindings_in(&declared_loop_groups(parsed), binding)
}

fn declared_loop_groups<E, P, T, D, B>(
    parsed: &crate::parser::File<E, P, T, D, B>,
) -> std::collections::BTreeSet<B>
where
    P: crate::resource::ValueKind,
    T: crate::resource::ValueKind,
    B: BindingAddress,
    D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
{
    parsed
        .parser_binding_metadata
        .structural_handles()
        .iter()
        .filter(|(_, handle)| handle.is_for_binding())
        .map(|(binding, _)| binding.clone())
        .chain(
            parsed
                .deferred_for_sites()
                .filter_map(|site| site.target.bound_binding_address().cloned()),
        )
        .collect()
}

fn loop_group_bindings_in<B: BindingAddress>(
    actual_groups: &std::collections::BTreeSet<B>,
    binding: &B,
) -> Vec<B> {
    let Some(address) = crate::resource::decompose_binding_address(binding.as_str()) else {
        return Vec::new();
    };
    address
        .candidate_ancestors()
        .filter_map(|ancestor| {
            actual_groups
                .iter()
                .find(|group| group.as_str() == ancestor)
                .cloned()
        })
        .collect()
}

fn resolve_pending_output(
    key: &AbsoluteBindingAddress,
    pending: &IndexMap<
        AbsoluteBindingAddress,
        UnexpandedCompositionAttribute<AbsoluteBindingAddress>,
    >,
    direct_targets: &ExpandedTargets,
    resolved: &mut HashMap<AbsoluteBindingAddress, ResolvedHandleTarget>,
    visiting: &mut Vec<AbsoluteBindingAddress>,
) -> Result<ResolvedHandleTarget, ExpandedGraphResolutionError> {
    if let Some(output) = resolved.get(key) {
        return Ok(output.clone());
    }
    if visiting.iter().any(|entry| entry == key) {
        visiting.push(key.clone());
        return Err(ExpandedGraphResolutionError::HandleCycle {
            cycle: visiting
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" -> "),
        });
    }
    let output =
        pending
            .get(key)
            .ok_or_else(|| ExpandedGraphResolutionError::MissingDependency {
                owner: format!("module output '{key}'"),
                reference: key.to_string(),
            })?;
    visiting.push(key.clone());
    let reference = output.handle.canonical_binding();
    // An output may deliberately reuse its local resource's name, for
    // example `attributes { validation_record = validation_record }`.
    // Expansion gives both the resource and the output the qualified spelling
    // `producer.validation_record`; in that one collision the local managed
    // target is the RHS, not a self-referential output. Other pending-output
    // references continue to resolve transitively.
    let names_colliding_local_target = reference == key && direct_targets.contains_key(reference);
    let actual = if pending.contains_key(reference) && !names_colliding_local_target {
        resolve_pending_output(reference, pending, direct_targets, resolved, visiting)?
    } else {
        direct_targets.managed(reference, &format!("module output '{key}'"))?
    };
    visiting.pop();
    let actual_resource_type =
        ResourceTypePath::new(actual.id.provider(), actual.id.resource_type());
    if &actual_resource_type != output.handle.resource_type() {
        return Err(ExpandedGraphResolutionError::HandleTypeMismatch {
            owner: format!("module output '{key}'"),
            reference: output.handle.diagnostic_name().to_string(),
            types: crate::schema::MismatchTypeNames::for_resource_types(
                output.handle.resource_type(),
                &actual_resource_type,
            ),
        });
    }
    let result = ResolvedHandleTarget {
        id: actual.id,
        value_binding: actual.value_binding,
    };
    resolved.insert(key.clone(), result.clone());
    Ok(result)
}

fn resolve_composition_dependencies(
    reference: &ValueDependencyTarget,
    raw: &IndexMap<ValueDependencyTarget, Vec<ValueDependencyTarget>>,
    targets: &ExpandedTargets,
    outputs: &HashMap<AbsoluteBindingAddress, ResolvedHandleTarget>,
    upstream_bindings: &HashSet<AbsoluteBindingAddress>,
    resolved: &mut HashMap<ValueDependencyTarget, ValueDependencyTargets>,
    visiting: &mut Vec<ValueDependencyTarget>,
) -> Result<ValueDependencyTargets, ExpandedGraphResolutionError> {
    if let Some(dependencies) = resolved.get(reference) {
        return Ok(dependencies.clone());
    }
    if visiting.iter().any(|entry| entry == reference) {
        visiting.push(reference.clone());
        return Err(ExpandedGraphResolutionError::CompositionCycle {
            cycle: visiting
                .iter()
                .map(ValueDependencyTarget::diagnostic_name)
                .collect::<Vec<_>>()
                .join(" -> "),
        });
    }
    visiting.push(reference.clone());
    let mut dependencies = ValueDependencyTargets::default();
    for dependency in raw.get(reference).into_iter().flatten() {
        if let Some(target) = outputs.get(dependency.binding()) {
            dependencies.insert(target.id.clone(), DependencyRoute::Direct);
        } else if let Some(target) = targets.get(dependency.binding())? {
            dependencies.extend(targets.value_dependency_ids(target));
        } else if raw.contains_key(dependency) {
            dependencies.extend(resolve_composition_dependencies(
                dependency,
                raw,
                targets,
                outputs,
                upstream_bindings,
                resolved,
                visiting,
            )?);
        } else if upstream_bindings.contains(dependency.binding()) {
            // Upstream state is an external value source, not an effect in
            // this plan. Its declaration is the typed proof that the absent
            // scheduler target is intentional rather than a dropped edge.
        } else {
            return Err(ExpandedGraphResolutionError::MissingDependency {
                owner: format!("composition '{}'", reference.diagnostic_name()),
                reference: dependency.diagnostic_name(),
            });
        }
    }
    visiting.pop();
    resolved.insert(reference.clone(), dependencies.clone());
    Ok(dependencies)
}

fn composition_value_dependencies(
    compositions: &[crate::resource::LiveComposition],
    targets: &ExpandedTargets,
    handle_outputs: &HashMap<AbsoluteBindingAddress, ResolvedHandleTarget>,
    upstream_bindings: &HashSet<AbsoluteBindingAddress>,
    roots: Option<&[ValueDependencyTarget]>,
) -> Result<HashMap<ValueDependencyTarget, ValueDependencyTargets>, ExpandedGraphResolutionError> {
    let mut raw_composition_dependencies = IndexMap::new();
    for composition in compositions {
        let Some(binding) = &composition.binding else {
            continue;
        };
        let mut whole = Vec::new();
        for (attribute, output) in &composition.signature.attributes {
            let Some(value) = output.value() else {
                continue;
            };
            let value = rewrite_handle_output_refs(
                &value,
                handle_outputs,
                &format!("composition '{binding}'"),
            )?;
            let key = ValueDependencyTarget::Attribute {
                binding: binding.clone(),
                attribute: attribute.clone(),
            };
            let mut dependencies = Vec::new();
            value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
                let _: Result<(), std::convert::Infallible> = reference.check(|path| {
                    dependencies.push(ValueDependencyTarget::from_path(path));
                    Ok(())
                });
            });
            value.visit_binding_refs_for_diagnostics(&mut |reference| {
                let _: Result<(), std::convert::Infallible> = reference.check(|binding| {
                    dependencies.push(ValueDependencyTarget::Binding(binding.clone()));
                    Ok(())
                });
            });
            whole.push(key.clone());
            raw_composition_dependencies.insert(key, dependencies);
        }
        // Module calls initialize this set empty. Retained composition-wide
        // snapshots have no attribute provenance, so only bare references
        // consume them; assigning them to every output would widen constants.
        whole.extend(
            composition
                .dependency_bindings
                .iter()
                .cloned()
                .map(ValueDependencyTarget::Binding),
        );
        raw_composition_dependencies.insert(ValueDependencyTarget::Binding(binding.clone()), whole);
    }
    let mut composition_dependencies = HashMap::new();
    let roots = roots
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| raw_composition_dependencies.keys().cloned().collect());
    for binding in &roots {
        if !raw_composition_dependencies.contains_key(binding) {
            continue;
        }
        resolve_composition_dependencies(
            binding,
            &raw_composition_dependencies,
            targets,
            handle_outputs,
            upstream_bindings,
            &mut composition_dependencies,
            &mut Vec::new(),
        )?;
    }

    Ok(composition_dependencies)
}

fn project_destroy_closure(
    id: &ResolvedResourceId,
    managed_ids: &HashSet<ResolvedResourceId>,
    ephemeral_dependencies: &HashMap<ResolvedResourceId, ResolvedDependencies>,
    projected: &mut HashMap<ResolvedResourceId, PersistedDestroyDependencies>,
    visiting: &mut Vec<ResolvedResourceId>,
) -> Result<PersistedDestroyDependencies, ExpandedGraphResolutionError> {
    if managed_ids.contains(id) {
        return Ok(PersistedDestroyDependencies::from_graph_projection(
            std::iter::once(id.clone()),
        ));
    }
    if let Some(existing) = projected.get(id) {
        return Ok(existing.clone());
    }
    if visiting.iter().any(|entry| entry == id) {
        visiting.push(id.clone());
        return Err(ExpandedGraphResolutionError::DestroyProjectionCycle {
            cycle: visiting
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" -> "),
        });
    }
    let dependencies = ephemeral_dependencies.get(id).ok_or_else(|| {
        ExpandedGraphResolutionError::MissingDependency {
            owner: format!("destroy projection for '{id}'"),
            reference: id.to_string(),
        }
    })?;
    visiting.push(id.clone());
    let mut closure = PersistedDestroyDependencies::default();
    for dependency in dependencies.iter() {
        closure.extend_projected(&project_destroy_closure(
            dependency,
            managed_ids,
            ephemeral_dependencies,
            projected,
            visiting,
        )?);
    }
    visiting.pop();
    projected.insert(id.clone(), closure.clone());
    Ok(closure)
}

fn require_resolved_id(
    id: &ResourceId,
) -> Result<ResolvedResourceId, ExpandedGraphResolutionError> {
    ResolvedResourceId::try_new(id.clone()).ok_or_else(|| {
        crate::resource::ResolvedResourceError::from(
            crate::resource::PendingResourceIdentityError::new(id.clone()),
        )
        .into()
    })
}

/// Read-only configuration metadata retained after its graph input is consumed.
/// There is deliberately no transition back to a graph-resolution input.
#[derive(Debug)]
pub struct GraphConfiguration<E, D>(File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>);

impl<E, D> GraphConfiguration<E, D> {
    /// Seal metadata for a diagnostic outcome which has no executable graph.
    pub fn for_diagnostics(
        parsed: File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
    ) -> Self {
        Self(parsed)
    }

    pub fn parsed(&self) -> &File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress> {
        &self.0
    }
}

/// A strictly validated graph and the metadata produced by that same resolution.
#[derive(Debug)]
pub struct ResolvedExpandedGraph<E, D> {
    configuration: GraphConfiguration<E, D>,
    index: ExpandedBindingIndex,
}

impl<E, D> ResolvedExpandedGraph<E, D> {
    pub fn configuration(&self) -> &File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress> {
        self.configuration.parsed()
    }

    pub fn into_parts(self) -> (GraphConfiguration<E, D>, ExpandedBindingIndex) {
        (self.configuration, self.index)
    }
}

impl<E, D> Deref for ResolvedExpandedGraph<E, D> {
    type Target = ExpandedBindingIndex;
    fn deref(&self) -> &Self::Target {
        &self.index
    }
}

/// Configuration and persisted-only binding targets remain separate: orphan
/// references are addressable without making those rows configured resources.
pub struct ConfiguredGraphInput<E, D> {
    configuration: File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>,
    prior_orphans: crate::differ::Orphans,
}

impl<E, D> ConfiguredGraphInput<E, D> {
    /// Add persisted managed aliases without granting configured membership.
    pub fn with_prior_orphans(mut self, prior_orphans: crate::differ::Orphans) -> Self {
        self.prior_orphans = prior_orphans;
        self
    }
}

impl<E, D> From<File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>>
    for ConfiguredGraphInput<E, D>
{
    fn from(configuration: File<E, NoPlaceholder, LoopSlot, D, AbsoluteBindingAddress>) -> Self {
        Self {
            configuration,
            prior_orphans: crate::differ::Orphans::new(),
        }
    }
}

/// Resolve all module handle outputs and build the address index used by every
/// subsequent resource, data-source, and wait transition.
///
/// ```compile_fail,E0382
/// use carina_core::{parser::ExpandedParsedFile, resolved_graph::resolve_expanded_graph};
/// let parsed = ExpandedParsedFile::default();
/// let first = resolve_expanded_graph(parsed.into());
/// let second = resolve_expanded_graph(parsed.into());
/// ```
pub fn resolve_expanded_graph<E, D>(
    configuration: ConfiguredGraphInput<E, D>,
) -> Result<ResolvedExpandedGraph<E, D>, ExpandedGraphResolutionError>
where
    D: crate::parser::DeferredForPhaseTraversal<NoPlaceholder, LoopSlot, AbsoluteBindingAddress>,
{
    let ConfiguredGraphInput {
        configuration: mut parsed,
        prior_orphans,
    } = configuration;
    let metadata = DataSourceReadGraphMetadata::from_expanded(&parsed);
    let ExpandedGraphTargets {
        targets,
        managed_groups,
        managed_ids,
        handle_outputs,
    } = build_expanded_targets(
        &parsed.resources,
        &parsed.compositions,
        &parsed.data_sources,
        parsed
            .wait_bindings
            .iter()
            .map(|wait| (&wait.binding, &wait.target)),
        &metadata,
        &prior_orphans,
    )?;
    for attribute in &metadata.handle_outputs {
        let key = attribute
            .composition_binding
            .with_attribute(&attribute.name);
        let target = handle_outputs
            .get(&key)
            .expect("every pending output was resolved")
            .clone();
        let composition = parsed
            .compositions
            .iter_mut()
            .find(|composition| composition.binding_address() == attribute.composition_binding)
            .ok_or_else(|| ExpandedGraphResolutionError::MissingComposition {
                output: key.to_string(),
                composition: attribute.composition_binding.to_string(),
            })?;
        composition.signature.attributes.insert(
            attribute.name.clone(),
            LiveCompositionAttribute::from_handle_with_static_type(
                target.id,
                attribute.declared_type.clone(),
                attribute.source_argument.clone(),
            ),
        );
    }
    for composition in &mut parsed.compositions {
        let owner = composition
            .binding
            .as_ref()
            .map(AbsoluteBindingAddress::as_str)
            .unwrap_or(composition.instance.as_str())
            .to_string();
        for attribute in composition.signature.attributes.values_mut() {
            let Some(value) = attribute.value() else {
                continue;
            };
            let rewritten = rewrite_handle_output_refs(&value, &handle_outputs, &owner)?;
            *attribute = attribute.with_value(crate::resource::PublicValue::admit(rewritten)?);
        }
    }
    parsed
        .parser_binding_metadata
        .unexpanded_composition_attributes
        .clear();

    let upstream_bindings = metadata.upstream_bindings;
    let composition_dependencies = composition_value_dependencies(
        &parsed.compositions,
        &targets,
        &handle_outputs,
        &upstream_bindings,
        None,
    )?;
    let mut index = ExpandedBindingIndex {
        targets,
        managed_groups,
        handle_outputs,
        composition_dependencies,
        destroy_closures: HashMap::new(),
        managed_ids,
        upstream_bindings,
    };

    // Build scheduler dependencies for every plan-scoped node first, then
    // recursively project those nodes to managed state rows. Managed resource
    // references are leaves: a consumer depends on that row, not recursively
    // on everything the row itself consumes.
    let mut ephemeral_dependencies = HashMap::new();
    for data_source in &parsed.data_sources {
        let owner = data_source
            .binding
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| data_source.id.to_string());
        let attributes = data_source
            .attributes
            .iter()
            .map(|(name, value)| {
                rewrite_handle_output_refs(value, &index.handle_outputs, &owner)
                    .map(|value| (name, value))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (mut dependencies, _reads) = index.resolve_value_dependencies(
            attributes
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
            data_source.dependencies.value_bindings.iter(),
            &owner,
        )?;
        dependencies
            .extend(index.resolve_explicit_operands(&data_source.dependencies.depends_on, &owner)?);
        let id = require_resolved_id(&data_source.id)?;
        ephemeral_dependencies.insert(id, dependencies);
    }
    let mut invalid_ephemeral_ids = HashSet::new();
    let mut wait_error = None;
    for wait in &parsed.wait_bindings {
        let owner = format!("wait '{}'", wait.binding);
        let id = wait_scheduler_id(&wait.binding);
        let dependencies = (|| {
            let target = index.targets.managed(&wait.target, &owner)?;
            let mut dependencies: ResolvedDependencies = std::iter::once(target.id).collect();
            dependencies.extend(index.resolve_explicit_operands(&wait.depends_on, &owner)?);
            Ok(dependencies)
        })();
        match dependencies {
            Ok(dependencies) => {
                ephemeral_dependencies.insert(id.as_resolved().clone(), dependencies);
            }
            Err(error) => {
                wait_error.get_or_insert(error);
                invalid_ephemeral_ids.insert(id.as_resolved().clone());
            }
        }
    }
    if wait_error.is_some() {
        loop {
            let newly_invalid = ephemeral_dependencies
                .iter()
                .filter(|(id, dependencies)| {
                    !invalid_ephemeral_ids.contains(*id)
                        && dependencies
                            .iter()
                            .any(|dependency| invalid_ephemeral_ids.contains(dependency))
                })
                .map(|(id, _dependencies)| id.clone())
                .collect::<Vec<_>>();
            if newly_invalid.is_empty() {
                break;
            }
            invalid_ephemeral_ids.extend(newly_invalid);
        }
        ephemeral_dependencies.retain(|id, _dependencies| !invalid_ephemeral_ids.contains(id));
    }
    let ephemeral_ids = ephemeral_dependencies.keys().cloned().collect::<Vec<_>>();
    for id in ephemeral_ids {
        project_destroy_closure(
            &id,
            &index.managed_ids,
            &ephemeral_dependencies,
            &mut index.destroy_closures,
            &mut Vec::new(),
        )?;
    }

    // Validate every module argument before reporting a deferred wait error.
    for composition in &parsed.compositions {
        for (argument_name, argument) in &composition.signature.arguments {
            let reference = composition
                .binding
                .clone()
                .unwrap_or_else(|| composition.id.binding_address())
                .with_attribute(argument_name);
            let owner = format!("module argument '{reference}'");
            let dependencies =
                index.resolve_module_argument_dependencies(argument.value(), &owner)?;
            if dependencies
                .iter()
                .any(|dependency| invalid_ephemeral_ids.contains(dependency))
            {
                continue;
            }
            index.project_resolved_dependencies(&dependencies, &owner)?;
        }
    }

    if let Some(error) = wait_error {
        return Err(error);
    }

    for resource in &parsed.resources {
        let owner = resource
            .binding
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| resource.id.to_string());
        let attributes = resource
            .attributes
            .iter()
            .map(|(name, value)| {
                rewrite_handle_output_refs(value, &index.handle_outputs, &owner)
                    .map(|value| (name, value))
            })
            .collect::<Result<Vec<_>, _>>()?;
        index.resolve_value_dependencies(
            attributes
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
            resource.dependencies.value_bindings.iter(),
            &owner,
        )?;
        index.resolve_explicit_operands(&resource.dependencies.depends_on, &owner)?;
    }
    Ok(ResolvedExpandedGraph {
        configuration: GraphConfiguration(parsed),
        index,
    })
}

#[cfg(any(test, feature = "test-utils"))]
impl ExpandedBindingIndex {
    pub fn for_test_resources<S>(
        resources: &[Resource<S>],
    ) -> Result<Self, ExpandedGraphResolutionError> {
        let configuration = crate::parser::ExpandedParsedFile::default().with_resources_for_test(
            resources
                .iter()
                .map(|resource| Resource {
                    id: resource.id.clone(),
                    attributes: resource.attributes.clone(),
                    directives: resource.directives.clone(),
                    resolved_ignore_changes: resource.resolved_ignore_changes.clone(),
                    prefixes: resource.prefixes.clone(),
                    binding: resource.binding.clone(),
                    dependencies: resource.dependencies.clone(),
                    module_source: None,
                    default_tag_keys: resource.default_tag_keys.clone(),
                    loop_provenance: resource.loop_provenance.clone(),
                    quoted_string_attrs: resource.quoted_string_attrs.clone(),
                    authored_slots: resource.authored_slots.clone(),
                    declaration: resource.declaration.clone(),
                })
                .collect(),
        );
        resolve_expanded_graph(configuration.into()).map(|graph| graph.into_parts().1)
    }
}

impl crate::resource::InsideSecret for ExpandedGraphResolutionError {
    fn inside_secret(self) -> Self {
        Self::InsideSecret
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn absolute(name: &str) -> AbsoluteBindingAddress {
        crate::resource::RootScope::new().resolve(name.into())
    }

    fn binding_value(name: &str) -> Value {
        Value::Deferred(DeferredValue::BindingRef {
            binding: absolute(name),
        })
    }

    fn composition_with_outputs(
        binding: &str,
        outputs: impl IntoIterator<Item = (&'static str, Value)>,
        snapshots: &[&str],
    ) -> crate::resource::LiveComposition {
        crate::resource::LiveComposition {
            id: ResolvedResourceId::with_identity("_virtual", ResourceIdentity::new(binding)),
            signature: crate::resource::LiveCompositionSignature {
                arguments: IndexMap::new(),
                attributes: outputs
                    .into_iter()
                    .map(|(name, value)| {
                        (
                            name.to_owned(),
                            LiveCompositionAttribute::from_value(
                                crate::resource::PublicValue::admit(value).unwrap(),
                                None,
                            ),
                        )
                    })
                    .collect(),
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute(binding)),
            dependency_bindings: snapshots.iter().map(|binding| absolute(binding)).collect(),
            module_name: "module".into(),
            instance: binding.into(),
            call_path: Default::default(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        }
    }

    #[test]
    fn composition_attributes_are_precise_and_bare_references_keep_snapshots() {
        let resources = ["r", "other", "snapshot"].map(|binding| {
            Resource::with_provider(
                "mock",
                "test.Managed",
                ResourceIdentity::new(format!("address-{binding}")),
                None,
            )
            .with_absolute_binding(absolute(binding))
        });
        let ids = resources
            .each_ref()
            .map(|resource| ResolvedResourceId::new(resource.id.clone()));
        let mut parsed = crate::parser::ExpandedInferredFile::default()
            .with_resources_for_test(resources.to_vec());
        parsed.compositions = vec![
            composition_with_outputs(
                "inner",
                [("rid", Value::root_resource_ref("r", "identifier", vec![]))],
                &[],
            ),
            composition_with_outputs(
                "m",
                [
                    ("rid", Value::root_resource_ref("inner", "rid", vec![])),
                    (
                        "lit",
                        Value::Concrete(ConcreteValue::String("fixed".into())),
                    ),
                    (
                        "other",
                        Value::root_resource_ref("other", "identifier", vec![]),
                    ),
                ],
                &["snapshot"],
            ),
        ];
        let graph = resolve_expanded_graph(parsed.into()).unwrap();
        let mut consumer = Resource::new("test.Consumer", "consumer")
            .with_attribute("name", Value::root_resource_ref("m", "rid", vec![]))
            .with_attribute("comment", Value::root_resource_ref("m", "lit", vec![]))
            .with_attribute("extra", Value::root_resource_ref("m", "other", vec![]));
        consumer.dependencies.value_bindings.insert(absolute("m"));
        let consumer = graph
            .resolve_resource(consumer, &SchemaRegistry::new())
            .unwrap();
        assert_eq!(
            consumer.value_dependencies(),
            &ids[..2].iter().cloned().collect()
        );
        assert_eq!(
            consumer.referencing_attributes(&ids[0]).collect::<Vec<_>>(),
            [("name", "m.rid")]
        );
        assert_eq!(
            consumer.referencing_attributes(&ids[1]).collect::<Vec<_>>(),
            [("extra", "m.other")]
        );

        let mut constant = Resource::new("test.Consumer", "constant")
            .with_attribute("name", Value::root_resource_ref("m", "lit", vec![]));
        constant.dependencies.value_bindings.insert(absolute("m"));
        let constant = graph
            .resolve_resource(constant, &SchemaRegistry::new())
            .unwrap();
        assert!(
            constant.value_dependencies().is_empty(),
            "constant outputs must not add scheduling or replacement edges"
        );

        let whole =
            Resource::new("test.Consumer", "whole").with_attribute("input", binding_value("m"));
        let whole = graph
            .resolve_resource(whole, &SchemaRegistry::new())
            .unwrap();
        assert_eq!(whole.value_dependencies(), &ids.iter().cloned().collect());

        let template = crate::parser::ExpandedDeferredForExpression::new(
            None,
            1,
            "for item in m.rid".into(),
            crate::parser::DeferredForTarget::bound(absolute("children")).unwrap(),
            Value::root_resource_ref("m", "rid", vec![]),
            crate::parser::ForBinding::Simple("item".into()),
            Resource::new("test.Consumer", "children").with_attribute(
                "name",
                Value::root_resource_ref("m", "lit", vec![]).into_placeholder_type(),
            ),
        );
        let expected = std::iter::once(ids[0].clone()).collect();
        let (_, dependencies) = graph.compile_deferred_for(template).unwrap();
        assert_eq!(
            dependencies.dependencies(),
            expected,
            "the iterable's output selection must survive a different selection in the body"
        );
    }

    #[test]
    fn partially_folded_module_inputs_keep_all_authored_attribute_dependencies() {
        let resources = ["r", "other", "unrelated"].map(|binding| {
            Resource::with_provider("mock", "test.Managed", binding, None)
                .with_absolute_binding(absolute(binding))
        });
        let expected = resources[..2]
            .iter()
            .map(|resource| ResolvedResourceId::new(resource.id.clone()))
            .collect();
        let mut parsed = crate::parser::ExpandedInferredFile::default()
            .with_resources_for_test(resources.to_vec());
        parsed.compositions.push(composition_with_outputs(
            "m",
            [
                ("rid", Value::root_resource_ref("r", "identifier", vec![])),
                ("x", Value::root_resource_ref("other", "identifier", vec![])),
                (
                    "extra",
                    Value::root_resource_ref("unrelated", "identifier", vec![]),
                ),
            ],
            &[],
        ));
        let graph = resolve_expanded_graph(parsed.into()).unwrap();
        let authored = Resource::new("test.Consumer", "consumer")
            .with_attribute("input", Value::root_resource_ref("m", "rid", vec![]))
            .with_attribute("folded", Value::root_resource_ref("m", "x", vec![]));
        let mut evaluated = authored.clone();
        evaluated.attributes.insert(
            "folded".into(),
            Value::Concrete(ConcreteValue::String("known".into())),
        );
        evaluated.dependencies.value_bindings.insert(absolute("m"));
        let resolved = graph
            .resolve_resource_with_dependency_source(
                CanonicalAuthoredPair::for_test(&evaluated, authored.clone()),
                &SchemaRegistry::new(),
            )
            .unwrap();
        assert_eq!(resolved.value_dependencies(), &expected);
        assert_eq!(
            resolved
                .referencing_attributes(&ResolvedResourceId::new(resources[1].id.clone()))
                .collect::<Vec<_>>(),
            [("folded", "m.x")]
        );
        let mut authored_read = DataSource::with_provider("mock", "test.Lookup", "q", None);
        authored_read.attributes = authored.attributes;
        let mut evaluated_read = authored_read.clone();
        evaluated_read.attributes = evaluated.attributes;
        evaluated_read.dependencies = evaluated.dependencies;
        let read = graph
            .resolve_data_source_with_dependency_source(evaluated_read, authored_read)
            .unwrap();
        assert_eq!(read.value_dependencies(), &expected);
    }

    #[test]
    fn folded_data_source_inputs_keep_authored_attribute_provenance() {
        let r = Resource::with_provider("mock", "test.Managed", "address-r", None)
            .with_absolute_binding(absolute("r"));
        let other = Resource::with_provider("mock", "test.Managed", "address-other", None)
            .with_absolute_binding(absolute("other"));
        let id = ResolvedResourceId::new(r.id.clone());
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(vec![r, other]);
        parsed.compositions.push(composition_with_outputs(
            "m",
            [
                ("rid", Value::root_resource_ref("r", "identifier", vec![])),
                (
                    "lit",
                    Value::Concrete(ConcreteValue::String("fixed".into())),
                ),
                (
                    "other",
                    Value::root_resource_ref("other", "identifier", vec![]),
                ),
            ],
            &[],
        ));
        let mut authored = DataSource::with_provider("mock", "test.Lookup", "q", None)
            .with_attribute("input", Value::root_resource_ref("m", "rid", vec![]))
            .with_attribute("filter", Value::root_resource_ref("m", "lit", vec![]));
        authored.binding = Some(absolute("q"));
        let mut authored_constant =
            DataSource::with_provider("mock", "test.Lookup", "constant", None)
                .with_attribute("input", Value::root_resource_ref("m", "lit", vec![]));
        authored_constant.binding = Some(absolute("constant"));
        parsed.data_sources = vec![authored.clone(), authored_constant.clone()];
        let graph = resolve_expanded_graph(parsed.into()).unwrap();
        let mut evaluated = authored.clone();
        evaluated
            .attributes
            .values_mut()
            .for_each(|value| *value = Value::Concrete(ConcreteValue::String("old".into())));
        evaluated.dependencies.value_bindings.insert(absolute("m"));
        let source = graph
            .resolve_data_source_with_dependency_source(evaluated, authored)
            .unwrap();
        assert_eq!(
            source.value_dependencies(),
            &std::iter::once(id.clone()).collect()
        );
        let saved = crate::resource::SavedResolvedDataSource::from(source);
        let wire = serde_json::to_value(&saved).unwrap();
        assert_eq!(
            wire["value_dependency_reads"][0]["references"],
            serde_json::json!({"input": "m.rid"})
        );
        let restored: crate::resource::SavedResolvedDataSource =
            serde_json::from_value(wire).unwrap();
        assert_eq!(restored, saved);
        assert_eq!(
            restored.value_dependencies(),
            &std::iter::once(id.clone()).collect()
        );

        let mut evaluated = authored_constant.clone();
        evaluated.attributes.insert(
            "input".into(),
            Value::Concrete(ConcreteValue::String("fixed".into())),
        );
        evaluated.dependencies.value_bindings.insert(absolute("m"));
        let constant = graph
            .resolve_data_source_with_dependency_source(evaluated, authored_constant)
            .unwrap();
        assert!(
            constant.value_dependencies().is_empty(),
            "folding a literal output must not add replacement-sensitive read dependencies"
        );

        for (binding, expected) in [("q", vec![id]), ("constant", vec![])] {
            let consumer = Resource::with_provider("mock", "test.Consumer", "consumer", None)
                .with_attribute("input", Value::root_resource_ref(binding, "names", vec![]));
            let consumer = graph
                .resolve_resource(consumer, &SchemaRegistry::new())
                .unwrap();
            assert_eq!(consumer.value_dependencies().len(), 1);
            assert_eq!(
                consumer
                    .persisted_value_destroy_dependencies()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                expected,
                "destroy projection must use the same authored read dependencies for {binding}"
            );
        }
    }

    #[test]
    fn composition_cycles_follow_attribute_selections() {
        let mut parsed = crate::parser::ExpandedInferredFile {
            compositions: vec![
                composition_with_outputs(
                    "m",
                    [
                        ("first", Value::root_resource_ref("n", "first", vec![])),
                        (
                            "lit",
                            Value::Concrete(ConcreteValue::String("fixed".into())),
                        ),
                    ],
                    &[],
                ),
                composition_with_outputs(
                    "n",
                    [("first", Value::root_resource_ref("m", "lit", vec![]))],
                    &[],
                ),
            ],
            ..Default::default()
        };
        assert!(resolve_expanded_graph(parsed.clone().into()).is_ok());
        parsed.compositions[0].signature.attributes.insert(
            "lit".into(),
            LiveCompositionAttribute::from_value(
                crate::resource::PublicValue::admit(Value::root_resource_ref("n", "first", vec![]))
                    .unwrap(),
                None,
            ),
        );
        let error = resolve_expanded_graph(parsed.into()).unwrap_err();
        let ExpandedGraphResolutionError::CompositionCycle { cycle } = error else {
            panic!("{error:?}")
        };
        assert!(
            cycle.contains("m.lit") && cycle.contains("n.first"),
            "{cycle}"
        );
    }

    fn configuration_with_argument(value: Value) -> crate::parser::ExpandedInferredFile {
        use crate::resource::{LiveComposition, LiveCompositionArgument, LiveCompositionSignature};
        let mut parsed = crate::parser::ExpandedInferredFile::default();
        parsed.compositions.push(LiveComposition {
            id: ResolvedResourceId::new(ResourceId::with_identity("_virtual", "example")),
            signature: LiveCompositionSignature {
                arguments: IndexMap::from([(
                    "input".into(),
                    LiveCompositionArgument::from_value(
                        crate::resource::PublicValue::admit(value).unwrap(),
                        crate::validation::resolve_consumer_static_type_for_signature(
                            &crate::parser::TypeExpr::String,
                            &crate::parser::ProviderContext::new(
                                crate::EnvironmentSnapshot::empty(),
                            ),
                        ),
                        crate::parser::ArgumentOrigin::Defaulted,
                    ),
                )]),
                attributes: IndexMap::new(),
                pending_constraints: Vec::new(),
            },
            binding: Some(absolute("example")),
            dependency_bindings: BTreeSet::new(),
            module_name: "module".into(),
            instance: "example".into(),
            call_path: Default::default(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        });
        parsed
    }

    fn wait(binding: &str, target: &str) -> WaitBinding<AbsoluteBindingAddress> {
        WaitBinding {
            binding: absolute(binding),
            target: absolute(target),
            until_raw: format!("{target}.ready == true"),
            until_predicate: crate::parser::UntilPredicateAst {
                root: absolute(target),
                attribute_segments: vec!["ready".into()],
                rhs: Value::Concrete(ConcreteValue::Bool(true))
                    .try_into()
                    .unwrap(),
            },
            timeout_secs: None,
            depends_on: Default::default(),
            line: 1,
            declaration: Default::default(),
        }
    }

    #[test]
    fn wait_value_dependencies_include_target_and_read_provenance() {
        let target = Resource::with_provider("mock", "test.Managed", "cert-row", None)
            .with_absolute_binding(absolute("cert"));
        let target_id = ResolvedResourceId::new(target.id.clone());
        let wait_id = wait_scheduler_id(&absolute("cert_issued"))
            .as_resolved()
            .clone();
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(vec![target]);
        parsed.wait_bindings.push(wait("cert_issued", "cert"));
        let graph = resolve_expanded_graph(parsed.into()).unwrap();
        let consumer = graph
            .resolve_resource(
                Resource::new("test.Consumer", "dist").with_attribute(
                    "comment",
                    Value::root_resource_ref("cert_issued", "identifier", vec![]),
                ),
                &SchemaRegistry::new(),
            )
            .unwrap();

        assert_eq!(
            consumer.value_dependencies(),
            &[wait_id.clone(), target_id.clone()].into_iter().collect()
        );
        for id in [&wait_id, &target_id] {
            assert_eq!(
                consumer.referencing_attributes(id).collect::<Vec<_>>(),
                [("comment", "cert_issued.identifier")]
            );
            assert_eq!(
                consumer.known_dependency_reads(id),
                Some(&BTreeSet::from(["identifier".into()]))
            );
        }
        assert!(consumer.is_through_wait_only(&target_id));
        assert!(!consumer.is_through_wait_only(&wait_id));
    }

    #[test]
    fn deferred_for_wait_iterable_retains_routes_and_unknown_reads() {
        let target = Resource::with_provider("mock", "test.Managed", "cert-row", None)
            .with_absolute_binding(absolute("cert"));
        let target_id = ResolvedResourceId::new(target.id.clone());
        let wait_id = wait_scheduler_id(&absolute("ready")).as_resolved().clone();
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(vec![target]);
        parsed.wait_bindings.push(wait("ready", "cert"));
        let graph = resolve_expanded_graph(parsed.into()).unwrap();

        for body_binding in [None, Some("ready"), Some("cert")] {
            let mut child = Resource::new("test.Consumer", "ds");
            if let Some(binding) = body_binding {
                child = child.with_attribute(
                    "input",
                    Value::root_resource_ref(binding, "identifier", vec![]).into_placeholder_type(),
                );
            }
            let template = crate::parser::ExpandedDeferredForExpression::new(
                None,
                1,
                "for item in ready.items".into(),
                crate::parser::DeferredForTarget::bound(absolute("ds")).unwrap(),
                Value::root_resource_ref("ready", "items", vec![]),
                crate::parser::ForBinding::Simple("item".into()),
                child,
            );
            let (template, dependencies) = graph.compile_deferred_for(template).unwrap();
            let consumer =
                dependencies.with_resource(template.template_resource().as_resource().clone());

            assert_eq!(
                consumer.value_dependencies(),
                &[target_id.clone(), wait_id.clone()].into_iter().collect(),
                "{body_binding:?}"
            );
            assert_eq!(
                consumer.is_through_wait_only(&target_id),
                body_binding != Some("cert"),
                "a direct body reference must win over the iterable's wait route"
            );
            assert!(!consumer.is_through_wait_only(&wait_id));
            let known_reads = BTreeSet::from(["identifier".to_string()]);
            assert_eq!(
                consumer.known_dependency_reads(&target_id),
                body_binding.map(|_| &known_reads),
                "{body_binding:?}"
            );
            assert_eq!(
                consumer.known_dependency_reads(&wait_id),
                (body_binding == Some("ready")).then_some(&known_reads),
                "{body_binding:?}"
            );
        }
    }

    #[test]
    fn composition_wait_value_dependencies_include_managed_target() {
        let target = Resource::with_provider("mock", "test.Managed", "cert-row", None)
            .with_absolute_binding(absolute("cert"));
        let target_id = ResolvedResourceId::new(target.id.clone());
        let wait_id = wait_scheduler_id(&absolute("cert_issued"))
            .as_resolved()
            .clone();
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(vec![target]);
        parsed.wait_bindings.push(wait("cert_issued", "cert"));
        parsed.compositions.push(composition_with_outputs(
            "m",
            [(
                "rid",
                Value::root_resource_ref("cert_issued", "identifier", vec![]),
            )],
            &[],
        ));
        let graph = resolve_expanded_graph(parsed.into()).unwrap();
        let consumer = graph
            .resolve_resource(
                Resource::new("test.Consumer", "dist")
                    .with_attribute("comment", Value::root_resource_ref("m", "rid", vec![])),
                &SchemaRegistry::new(),
            )
            .unwrap();

        assert_eq!(
            consumer.value_dependencies(),
            &[wait_id.clone(), target_id.clone()].into_iter().collect()
        );
        assert_eq!(
            consumer
                .referencing_attributes(&target_id)
                .collect::<Vec<_>>(),
            [("comment", "m.rid")]
        );
        assert!(consumer.is_through_wait_only(&target_id));
        assert!(!consumer.is_through_wait_only(&wait_id));
    }

    #[test]
    fn composition_direct_output_keeps_direct_route_alongside_wait_output() {
        let target = Resource::with_provider("mock", "test.Managed", "cert-row", None)
            .with_absolute_binding(absolute("cert"));
        let target_id = ResolvedResourceId::new(target.id.clone());
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(vec![target]);
        parsed.wait_bindings.push(wait("cert_issued", "cert"));
        parsed.compositions.push(composition_with_outputs(
            "m",
            [
                (
                    "rid",
                    Value::root_resource_ref("cert_issued", "identifier", vec![]),
                ),
                (
                    "direct",
                    Value::root_resource_ref("cert", "identifier", vec![]),
                ),
            ],
            &[],
        ));
        let graph = resolve_expanded_graph(parsed.into()).unwrap();
        for value in [
            Value::root_resource_ref("m", "direct", vec![]),
            binding_value("m"),
        ] {
            let consumer = graph
                .resolve_resource(
                    Resource::new("test.Consumer", "dist").with_attribute("comment", value),
                    &SchemaRegistry::new(),
                )
                .unwrap();
            assert!(consumer.value_dependencies().contains(&target_id));
            assert!(!consumer.is_through_wait_only(&target_id));
        }
    }

    fn configuration_with_handle_argument(value: Value) -> crate::parser::ExpandedInferredFile {
        let mut parsed = configuration_with_argument(value);
        parsed = parsed.with_resources_for_test(vec![
            Resource::with_provider("mock", "test.Managed", "row", None)
                .with_absolute_binding(absolute("r")),
        ]);
        parsed
            .compositions
            .push(composition_with_outputs("other", [], &[]));
        parsed
            .parser_binding_metadata
            .unexpanded_composition_attributes
            .push(UnexpandedCompositionAttribute {
                composition_binding: absolute("other"),
                name: "h".into(),
                handle: UnexpandedResourceHandle::new(
                    "r",
                    ResourceTypePath::new("mock", "test.Managed"),
                )
                .resolve_bindings(&mut |binding| {
                    crate::resource::RootScope::new().resolve(binding)
                }),
                declared_type: None,
                source_argument: None,
                source_file: "main.crn".into(),
                source_span: crate::parser::SourceSpan::dummy(),
            });
        parsed
    }

    #[test]
    fn module_argument_handle_output_access_is_validated_before_destroy_projection() {
        let parsed = configuration_with_handle_argument(Value::root_resource_ref(
            "other",
            "h",
            vec!["field".into()],
        ));
        let graph =
            resolve_expanded_graph(parsed.into()).expect("a handle field argument must resolve");
        let value = Value::Concrete(ConcreteValue::List(vec![
            binding_value("undeclared"),
            Value::root_resource_ref("other", "h", vec!["field".into()]),
        ]));
        let dependencies = graph
            .resolve_module_argument_dependencies(&value, "module argument 'example.input'")
            .unwrap();
        assert_eq!(
            dependencies,
            std::iter::once(ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Managed",
                "row",
                None
            ))
            .collect()
        );
        assert_eq!(
            graph
                .project_resolved_dependencies(&dependencies, "module argument 'example.input'")
                .unwrap()
                .len(),
            1
        );

        let parsed =
            configuration_with_handle_argument(Value::root_resource_ref("other", "h", vec![]));
        let error = resolve_expanded_graph(parsed.into()).unwrap_err();
        assert_eq!(
            error,
            ExpandedGraphResolutionError::BareHandleValue {
                owner: "module argument 'example.input'".into(),
                reference: "other.h".into(),
            }
        );
    }

    #[test]
    fn module_argument_missing_output_of_declared_composition_is_not_dropped() {
        let missing_output = Value::root_resource_ref("other", "missing", vec![]);
        for value in [
            missing_output.clone(),
            Value::Concrete(ConcreteValue::List(vec![
                binding_value("undeclared"),
                missing_output,
            ])),
        ] {
            let mut parsed = configuration_with_argument(value);
            parsed.compositions.push(composition_with_outputs(
                "other",
                [(
                    "literal",
                    Value::Concrete(ConcreteValue::String("value".into())),
                )],
                &[],
            ));
            assert_eq!(
                resolve_expanded_graph(parsed.into()).unwrap_err(),
                ExpandedGraphResolutionError::MissingDependency {
                    owner: "module argument 'example.input'".into(),
                    reference: "other".into(),
                }
            );
        }
    }

    #[test]
    fn provisional_read_graph_resolves_explicit_loop_group_dependencies() {
        for (group, member_bindings) in [
            ("rs", vec!["rs.x"]),
            ("rs", vec!["rs.x", "rs['y.z']"]),
            ("module.rs", vec!["module.rs[0]"]),
            ("rs", vec![]),
        ] {
            let members = member_bindings
                .iter()
                .enumerate()
                .map(|(index, binding)| {
                    Resource::with_provider(
                        "mock",
                        "test.Managed",
                        ResourceIdentity::new(format!("member-{index}")),
                        None,
                    )
                    .with_absolute_binding(absolute(binding))
                })
                .collect::<Vec<_>>();
            let expected = members
                .iter()
                .map(|member| ResolvedResourceId::new(member.id.clone()))
                .collect();
            let mut parsed =
                crate::parser::ExpandedInferredFile::default().with_resources_for_test(members);
            let template = crate::parser::ExpandedDeferredForExpression::new(
                None,
                1,
                "for k in names".into(),
                crate::parser::DeferredForTarget::bound(absolute(group)).unwrap(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("x".into()),
                )])),
                crate::parser::ForBinding::Simple("k".into()),
                Resource::with_provider("mock", "test.Managed", "template", None),
            );
            parsed.replace_deferred_for_expressions(
                crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([
                    template,
                ]),
            );
            let mut source = DataSource::with_provider("mock", "test.Lookup", "query", None)
                .with_attribute(
                    "input",
                    Value::Concrete(ConcreteValue::String("literal".into())),
                );
            source.dependencies.depends_on = UnexpandedDependencies::new_for_test(vec![
                UnexpandedDependencyOperand::BareBinding(absolute(group)),
            ]);
            parsed.data_sources.push(source.clone());
            let graph = resolve_expanded_graph(parsed.clone().into()).unwrap();
            assert_eq!(
                graph
                    .resolve_data_source(source.clone())
                    .unwrap()
                    .explicit_dependencies(),
                &expected,
            );
            let metadata = DataSourceReadGraphMetadata::from_expanded(&parsed);
            let resolved = resolve_data_source_read_dependencies(
                &parsed.resources.iter().collect::<Vec<_>>(), // allow: direct — fixture test inspection; deferred-for templates are not provisional managed rows
                &Default::default(),
                &[],
                &[source],
                &Default::default(),
                &[],
                &metadata,
            )
            .unwrap();
            assert_eq!(resolved[0].explicit_dependencies(), &expected);
        }
    }

    #[test]
    fn provisional_read_graph_matches_orphan_precedence_for_composition_binding() {
        let managed = Resource::with_provider("mock", "test.Managed", "new-row", None)
            .with_absolute_binding(absolute("m.r"));
        let orphan_resource: Resource =
            Resource::with_provider("mock", "test.Managed", "old-row", None)
                .with_absolute_binding(absolute("m"));
        let orphan_id = ResolvedResourceId::new(orphan_resource.id.clone());
        let orphans = crate::differ::Orphans::from([(
            orphan_id,
            crate::differ::Orphan::from_state(
                crate::resource::State::existing(
                    orphan_resource.id.clone(),
                    HashMap::<String, Value>::new(),
                )
                .with_identifier("old-id"),
                orphan_resource.binding.clone(),
                Default::default(),
            ),
        )]);
        let mut parsed = crate::parser::ExpandedInferredFile::default()
            .with_resources_for_test(vec![managed.clone()]);
        parsed.compositions.push(composition_with_outputs(
            "m",
            [("rid", Value::root_resource_ref("m.r", "identifier", vec![]))],
            &[],
        ));
        let source = DataSource::with_provider("mock", "test.Lookup", "q", None)
            .with_attribute("input", Value::root_resource_ref("m", "rid", vec![]));
        parsed.data_sources.push(source.clone());
        let final_graph = resolve_expanded_graph(
            ConfiguredGraphInput::from(parsed.clone()).with_prior_orphans(orphans.clone()),
        )
        .unwrap();
        let expected = final_graph.resolve_data_source(source).unwrap();
        let provisional = resolve_data_source_read_dependencies(
            &[&managed],
            &orphans,
            &parsed.compositions,
            &parsed.data_sources,
            &Default::default(),
            &[],
            &DataSourceReadGraphMetadata::from_expanded(&parsed),
        )
        .unwrap();
        assert_eq!(
            provisional[0].value_dependencies(),
            expected.value_dependencies()
        );
        assert_eq!(
            provisional[0].value_dependencies(),
            &std::iter::once(ResolvedResourceId::new(managed.id)).collect()
        );
    }

    #[test]
    fn provisional_read_graph_matches_full_graph_binding_targets() {
        let mut parsed = configuration_with_handle_argument(Value::Concrete(
            ConcreteValue::String("unused".into()),
        ));
        parsed.wait_bindings.push(wait("ready", "r"));
        parsed.upstream_states.push(crate::parser::UpstreamState {
            binding: absolute("remote"),
            source: "../remote".into(),
        });
        parsed.compositions.push(composition_with_outputs(
            "m",
            [("rid", Value::root_resource_ref("r", "identifier", vec![]))],
            &[],
        ));
        let mut lookup = DataSource::with_provider("mock", "test.Lookup", "lookup", None);
        lookup.binding = Some(absolute("lookup"));
        let mut source = DataSource::with_provider("mock", "test.Lookup", "query", None);
        for (name, binding, attribute, tail) in [
            ("managed", "r", "identifier", vec![]),
            ("lookup", "lookup", "identifier", vec![]),
            ("wait", "ready", "identifier", vec![]),
            ("module_value", "m", "rid", vec![]),
            ("handle", "other", "h", vec!["identifier".into()]),
            ("upstream", "remote", "export", vec![]),
        ] {
            source =
                source.with_attribute(name, Value::root_resource_ref(binding, attribute, tail));
        }
        source.dependencies.depends_on = UnexpandedDependencies::new_for_test(vec![
            UnexpandedDependencyOperand::BareBinding(absolute("r")),
            UnexpandedDependencyOperand::AttributeSelection {
                binding: absolute("other"),
                attribute: "h".into(),
            },
        ]);
        parsed.data_sources = vec![lookup, source.clone()];
        let graph = resolve_expanded_graph(parsed.clone().into()).unwrap();
        let expected = graph.resolve_data_source(source).unwrap();
        // The same targets must resolve both before and after pending handle
        // declarations have been compiled into composition attributes.
        for configuration in [&parsed, graph.configuration()] {
            let metadata = DataSourceReadGraphMetadata::from_expanded(configuration);
            let waits = configuration
                .wait_bindings
                .iter()
                .map(crate::binding_index::WaitAliasSpec::from)
                .collect::<Vec<_>>();
            let resolved = resolve_data_source_read_dependencies(
                &configuration.resources.iter().collect::<Vec<_>>(),
                &Default::default(),
                &configuration.compositions,
                &configuration.data_sources,
                &Default::default(),
                &waits,
                &metadata,
            )
            .unwrap();
            assert_eq!(resolved[1].attributes, expected.attributes);
            assert_eq!(
                resolved[1].value_dependencies(),
                expected.value_dependencies()
            );
            assert_eq!(
                resolved[1].explicit_dependencies(),
                expected.explicit_dependencies(),
            );
        }
    }

    #[test]
    fn provisional_read_graph_retains_handle_and_upstream_declarations() {
        let mut parsed = configuration_with_handle_argument(Value::root_resource_ref(
            "other",
            "h",
            vec!["field".into()],
        ));
        parsed.upstream_states.push(crate::parser::UpstreamState {
            binding: absolute("orgs"),
            source: "../organizations".into(),
        });
        // A provisional read only needs the outputs reachable from its inputs.
        // Final graph validation owns this unrelated output's diagnostic.
        parsed.compositions.push(composition_with_outputs(
            "unrelated",
            [("output", binding_value("missing"))],
            &[],
        ));
        parsed
            .resources
            .push(Resource::from_id(ResourceId::pending_with_provider(
                "mock",
                "test.Managed",
                None,
            )));
        let metadata = DataSourceReadGraphMetadata::from_expanded(&parsed);
        let source = DataSource::with_provider("mock", "test.Lookup", "query", None)
            .with_attribute(
                "input",
                Value::root_resource_ref("other", "h", vec!["field".into()]),
            )
            .with_attribute(
                "remote",
                Value::root_resource_ref("orgs", "accounts", vec!["name".into()]),
            );
        let resolved = resolve_data_source_read_dependencies(
            &parsed
                .iter_all_resources()
                .filter_map(|resource| match resource {
                    crate::parser::ResourceRef::Resource(resource) => Some(resource),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            &Default::default(),
            &parsed.compositions,
            &[source],
            &Default::default(),
            &[],
            &metadata,
        )
        .unwrap();
        assert_eq!(
            resolved[0].value_dependencies(),
            &std::iter::once(ResolvedResourceId::new(parsed.resources[0].id.clone())).collect()
        );
        assert_eq!(
            resolved[0].attributes["input"],
            Value::root_resource_ref("r", "field", vec![])
        );
    }

    #[test]
    fn compile_deferred_for_rewrites_handle_outputs_in_iterable_and_body() {
        let parsed = configuration_with_handle_argument(Value::root_resource_ref(
            "other",
            "h",
            vec!["field".into()],
        ));
        let graph = resolve_expanded_graph(parsed.into()).unwrap();
        let template = crate::parser::ExpandedDeferredForExpression::new(
            None,
            1,
            "for item in other.h.items".into(),
            crate::parser::DeferredForTarget::bound(absolute("children")).unwrap(),
            Value::root_resource_ref("other", "h", vec!["items".into()]),
            crate::parser::ForBinding::Simple("item".into()),
            Resource::new("test.Consumer", "children").with_attribute(
                "name",
                Value::root_resource_ref("other", "h", vec!["field".into()])
                    .into_placeholder_type(),
            ),
        );
        let (_, dependencies) = graph.compile_deferred_for(template).unwrap();
        assert_eq!(
            dependencies.dependencies(),
            std::iter::once(ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Managed",
                "row",
                None
            ))
            .collect()
        );
    }

    #[test]
    fn expanded_graph_checks_unused_module_arguments_but_defers_missing_dependencies() {
        let parsed = configuration_with_argument(binding_value("missing"));
        resolve_expanded_graph(parsed.into()).expect("unused missing arguments are deferred");

        let secret = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(binding_value("private")),
        ));
        assert!(crate::resource::PublicValue::admit(secret).is_err());
    }

    #[test]
    fn expanded_graph_projects_independent_closures_before_invalid_wait_errors() {
        let managed = Resource::with_provider("mock", "test.Managed", "managed", None)
            .with_absolute_binding(absolute("managed"));
        let expected = HashSet::from([ResolvedResourceId::new(managed.id.clone())]);
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(vec![managed]);
        parsed.wait_bindings.push(wait("ready", "managed"));
        let mut lookup = DataSource::with_provider("mock", "test.Lookup", "lookup", None)
            .with_attribute("input", binding_value("ready"));
        lookup.binding = Some(absolute("lookup"));
        let lookup_id = ResolvedResourceId::new(lookup.id.clone());
        parsed.data_sources.push(lookup);
        let (_, index) = resolve_expanded_graph(parsed.clone().into())
            .unwrap()
            .into_parts();
        for id in [
            wait_scheduler_id(&absolute("ready")).as_resolved().clone(),
            lookup_id,
        ] {
            assert_eq!(
                index.destroy_closures[&id]
                    .iter()
                    .cloned()
                    .collect::<HashSet<_>>(),
                expected,
                "wait and data-source closures must retain the managed target"
            );
        }

        parsed.wait_bindings.push(wait("invalid", "missing"));
        for (name, dependency) in [("first", "second"), ("second", "first")] {
            let mut source = DataSource::with_provider("mock", "test.Lookup", name, None)
                .with_attribute("input", binding_value(dependency));
            source.binding = Some(absolute(name));
            parsed.data_sources.push(source);
        }
        let error = resolve_expanded_graph(parsed.into()).unwrap_err();
        assert!(
            matches!(
                error,
                ExpandedGraphResolutionError::DestroyProjectionCycle { .. }
            ),
            "the independent projection error must precede the invalid wait: {error:?}"
        );
    }

    #[test]
    fn expanded_graph_defers_invalid_waits_through_dependent_nodes_and_arguments() {
        let mut parsed = configuration_with_argument(binding_value("second"))
            .with_resources_for_test(vec![
                Resource::with_provider("mock", "test.Managed", "consumer", None)
                    .with_attribute("input", binding_value("also_missing")),
            ]);
        parsed.wait_bindings.push(wait("invalid", "missing"));
        for (name, dependency) in [("first", "invalid"), ("second", "first")] {
            let mut source = DataSource::with_provider("mock", "test.Lookup", name, None)
                .with_attribute("input", binding_value(dependency));
            source.binding = Some(absolute(name));
            parsed.data_sources.push(source);
        }
        assert_eq!(
            resolve_expanded_graph(parsed.into()).unwrap_err(),
            ExpandedGraphResolutionError::MissingDependency {
                owner: "wait 'invalid'".into(),
                reference: "missing".into(),
            },
            "the original wait error precedes module projection and resource validation errors"
        );
    }

    #[test]
    fn expanded_graph_prefers_managed_binding_over_data_source_binding() {
        let managed = Resource::with_provider("mock", "test.Managed", "managed", None)
            .with_absolute_binding(absolute("shared"));
        let expected = HashSet::from([ResolvedResourceId::new(managed.id.clone())]);
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(vec![managed]);
        let mut lookup = DataSource::with_provider("mock", "test.Lookup", "lookup", None);
        lookup.binding = Some(absolute("shared"));
        parsed.data_sources.push(lookup);

        let (_, index) = resolve_expanded_graph(parsed.into()).unwrap().into_parts();
        let reference = binding_value("shared");
        let (dependencies, _) = index
            .resolve_value_dependencies(
                std::iter::once(("input", &reference)),
                std::iter::empty(),
                "consumer",
            )
            .unwrap();
        assert_eq!(
            dependencies.iter().cloned().collect::<HashSet<_>>(),
            expected
        );
    }

    #[test]
    fn scheduler_target_catalog_preserves_managed_identity_precedence_for_unbound_rows() {
        let mut resources = Vec::new();
        let mut expected = HashSet::new();
        for resource_type in ["test.First", "test.Second"] {
            let resource = Resource::with_provider("mock", resource_type, "shared", None);
            expected.insert(ResolvedResourceId::new(resource.id.clone()));
            resources.push(resource);
        }
        let mut parsed =
            crate::parser::ExpandedInferredFile::default().with_resources_for_test(resources);
        let unbound = DataSource::with_provider("mock", "test.Unbound", "shared", None);
        let mut bound = DataSource::with_provider("mock", "test.Bound", "shared", None);
        bound.binding = Some(absolute("lookup"));
        let distinct = DataSource::with_provider("mock", "test.Distinct", "distinct", None);
        expected.insert(ResolvedResourceId::new(bound.id.clone()));
        expected.insert(ResolvedResourceId::new(distinct.id.clone()));
        parsed.data_sources.extend([unbound, bound, distinct]);

        let (_, index) = resolve_expanded_graph(parsed.into()).unwrap().into_parts();
        assert_eq!(
            index
                .scheduler_target_ids()
                .cloned()
                .collect::<HashSet<_>>(),
            expected
        );
    }

    #[test]
    fn backend_identity_error_retains_typed_source() {
        use std::error::Error;
        let configuration = crate::parser::ExpandedInferredFile {
            backend: Some(crate::parser::BackendConfig {
                backend_type: "s3".into(),
                attributes: (HashMap::<String, _>::from([(
                    "bucket".into(),
                    Value::Concrete(ConcreteValue::String("".into())),
                )]))
                .into_iter()
                .collect::<indexmap::IndexMap<_, _>>()
                .try_into()
                .unwrap(),
                attribute_spans: Default::default(),
            }),
            ..Default::default()
        };
        let error = ResolvedInitialDeletePlan::from_backend_configuration(
            &configuration,
            "mock",
            "test.Bucket",
            &SchemaRegistry::new(),
        )
        .unwrap_err();
        let mut source = error.source();
        while let Some(error) = source {
            if error.is::<crate::resource::ResourceIdentityError>() {
                return;
            }
            source = error.source();
        }
        panic!("the backend error chain must preserve ResourceIdentityError");
    }

    #[test]
    fn review2_f8_dependency_resolution_inventory_protects_secret_binding_errors() {
        let index =
            ExpandedBindingIndex::for_test_resources::<crate::resource::ModuleSource>(&[]).unwrap();
        let reference: Value = Value::Deferred(DeferredValue::BindingRef {
            binding: crate::resource::RootScope::new().resolve("private_producer".into()),
        });
        let error = index
            .resolve_value_dependencies(
                std::iter::once(("input", &reference)),
                std::iter::empty(),
                "consumer",
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "consumer: dependency target 'private_producer' does not exist"
        );
        let secret = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(reference),
        ));
        let error = index
            .resolve_value_dependencies(
                std::iter::once(("input", &secret)),
                std::iter::empty(),
                "consumer",
            )
            .unwrap_err();
        assert!(!format!("{error} {error:?}").contains("private_producer"));
    }

    #[test]
    fn value_access_error_retains_typed_cause_without_duplicate_source() {
        for cause in [
            GraphExpressionError::Access(crate::resource::ValueAccessError::IndexOutOfRange {
                index: 2,
                len: 1,
            }),
            GraphExpressionError::Integer(
                crate::integer_arithmetic::IntegerOperandError::NonInteger {
                    side: crate::integer_arithmetic::IntegerOperandSide::Left,
                    actual: "String",
                },
            ),
        ] {
            let error = ExpandedGraphResolutionError::ValueAccess {
                owner: "consumer".to_string(),
                error: cause.clone(),
            };
            assert_eq!(
                error.to_string(),
                format!(
                    "consumer: failed to rebuild value access after handle resolution: {cause}"
                )
            );
            assert!(std::error::Error::source(&error).is_none());
            let ExpandedGraphResolutionError::ValueAccess {
                error: retained, ..
            } = error
            else {
                panic!("value access failures must retain their typed cause");
            };
            assert_eq!(retained, cause);
        }
    }

    #[test]
    fn deferred_for_over_upstream_state_dotted_root_resolves_without_external_binding_set() {
        let root = crate::resource::RootScope::new();
        let absolute = |name| root.resolve(crate::resource::RelativeBindingName::new(name));
        let mut parsed = crate::parser::ExpandedInferredFile::default();
        parsed.upstream_states.push(crate::parser::UpstreamState {
            binding: absolute("orgs"),
            source: "../organizations".into(),
        });
        let graph = resolve_expanded_graph(parsed.into()).expect("upstream-only graph");
        let template = crate::parser::ExpandedDeferredForExpression::new(
            Some("main.crn".into()),
            4,
            "for name in orgs.accounts.names".into(),
            crate::parser::DeferredForTarget::bound(absolute("children")).unwrap(),
            crate::resource::ExpandedValue::root_resource_ref(
                "orgs",
                "accounts",
                vec!["names".to_string()],
            ),
            crate::parser::ForBinding::Simple("name".into()),
            Resource::with_provider("mock", "test.resource", "child", None)
                .with_absolute_binding(absolute("children")),
        );
        let (_, template) = graph
            .compile_deferred_for(template)
            .expect("upstream loop compiles");
        assert!(template.dependencies().is_empty());
    }
}

#[cfg(test)]
mod for_value_keys_membership_tests {
    use super::*;
    use crate::resource::RelativeBindingName;

    #[test]
    fn for_value_keys_membership_boundaries() {
        for (binding, expected) in [
            ("rs.a", vec!["rs"]),
            ("rs['a.b']", vec!["rs"]),
            ("rs['a[b].c']", vec!["rs"]),
            ("rs[0].child", vec!["rs", "rs[0]"]),
            ("module.rs.a", vec!["module", "module.rs"]),
            ("rs_extra.a", vec!["rs_extra"]),
        ] {
            let address = crate::resource::decompose_binding_address(binding).unwrap();
            assert_eq!(address.candidate_ancestors().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn for_value_keys_membership_resolves_actual_loop_handles() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("child")).unwrap();
        for (file, source) in [
            ("providers.crn", "provider mock {}\n"),
            (
                "calls.crn",
                "let child = use { source = './child' }\nlet ordinary = child {}\n",
            ),
            (
                "resources.crn",
                "let rs = for x in ['a'] { mock.test.resource { name = x } }\n",
            ),
            (
                "child/main.crn",
                "arguments { name: String = 'ordinary' }\nlet resource = mock.test.resource { name = name }\nlet nested = for x in ['b'] { mock.test.resource { name = x } }\n",
            ),
        ] {
            std::fs::write(directory.path().join(file), source).unwrap();
        }
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let loaded = crate::config_loader::load_configuration_with_config(
            &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
            &context,
            &SchemaRegistry::new(),
        )
        .unwrap();
        let resolved =
            crate::validation::deferred_types::with_session_for_test(&context, |session| {
                crate::module_resolver::resolve_modules_with_providerless_config(
                    loaded.parsed,
                    &crate::paths::ResolvedPath::new(directory.path()).unwrap(),
                    session,
                    &SchemaRegistry::new(),
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .map_err(Box::new)
            })
            .unwrap();
        let tree = crate::parser::AnalysisTree::try_from(&resolved).unwrap();
        assert!(tree.is_loop_group("rs"));
        assert!(tree.is_loop_group("ordinary.nested"));
        assert!(!tree.is_loop_group("ordinary"));
        assert!(!tree.is_loop_group("ordinary.resource"));
    }

    #[test]
    fn for_value_keys_deferred_old_index_rows() {
        let target = crate::parser::DeferredForTarget::Bound(
            crate::parser::BoundDeferredTarget::new(RelativeBindingName::new("rs")).unwrap(),
        );
        for binding in ["rs[0]", "rs.a", "rs['a.b']"] {
            assert!(crate::differ::binding_matches_deferred_template(
                &RelativeBindingName::new(binding),
                &target
            ));
        }
        for binding in ["rs_extra[0]", "rs.a.child", "rs['a.b'].child", "rs[0][1]"] {
            assert!(!crate::differ::binding_matches_deferred_template(
                &RelativeBindingName::new(binding),
                &target
            ));
        }
    }
}
