//! Plan generation from diffs and cascading update logic.

use crate::resource::{PersistedDirectives, ResolvedDependencies};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::effect::deps::ApplyGraphInputs;
use crate::explicit::PriorAuthoring;
use crate::identifier::OtherInstanceMatches;

use crate::effect::{
    ChangedCreateOnly, DeferredCreatePayload, DeferredReplaceDelete, DeferredReplacePayload,
    Effect, EffectGeneration, NonEmptyDeletes, OutcomeUnknownImportReplacement,
};
#[cfg(test)]
use crate::parser::DeferredForExpression;
use crate::parser::ResolvedDeferredForExpressions;
use crate::plan::{
    CreateBeforeDestroyError, Plan, PlanError, PlanErrorKind, PreventDestroyAction,
    PriorConsumerUpdateBlock, ReplacementGroup, SatisfiedWait,
};
use crate::provider::{InFlightCreate, LiftedSavedAttrs, ProviderRouter, UnknownCreateOutcome};
use crate::replacement::{Dependent, Dependents, ReplacementRequest, resolve_replacement};
use crate::resolved_graph::{ExpandedBindingIndex, ExpandedGraphResolutionError};
#[cfg(any(test, feature = "test-utils"))]
use crate::resource::plan_input_desired_resources;
use crate::resource::{
    AbsoluteBindingAddress, ConcreteValue, Current, Directives, MaskedComparisonAttributes,
    PlanInputCurrent, PlanInputDesired, PlanInputDesiredResources, PresentResourceState,
    ResolvedDataSource, ResolvedResource, ResolvedResourceId, Resource, ResourceId,
    SnapshotState as State, Value,
};
use crate::row_protection::{DeclaredProtections, RowDeletionProtection};
use crate::schema::{
    AttrTypeKind, CompiledAttributeType as AttributeType, CompiledResourceSchema as ResourceSchema,
    SchemaKind, SchemaRegistry, WAIT_DEFAULT_INTERVAL, WAIT_DEFAULT_TIMEOUT,
};
use crate::wait::ResolvedWaitBinding;
use crate::wait::augment::satisfier_augmentation;
use crate::wait::predicate::{WaitPredicate, resolve_wait_predicate};

use super::replacement_reads::{PlannedReader, ReplacementReadView};

use super::{
    ExistingComparisonInputs, PlanInputSavedAttributes, PlanPriorStates, PlannedListKeyRelease,
    PlanningComparison, PresentDiff,
    comparison::{AuthoredAttributeViews, AuthoredRemovalEvidence, planned_values_equal},
    diff_present_with_releases,
};

#[cfg(test)]
#[path = "deferred_tests.rs"]
mod deferred_tests;

#[cfg(test)]
#[path = "creation_tests.rs"]
mod creation_tests;

#[cfg(test)]
#[path = "cascade_source_tests.rs"]
mod cascade_source_tests;

#[cfg(test)]
#[path = "wait_tests.rs"]
mod wait_tests;

/// The apply-time target set retained for one planning call.
///
/// Partition finalized loops with [`Self::partition_for_expansion`], which may
/// produce an empty set. Within one planning call, CBD promotion inspects the
/// same owned set that deferred-effect emission consumes exactly once. The
/// private, non-cloneable owner carries that set from [`CascadeDependents`] to
/// [`PendingCascadePlan::try_finish`].
///
/// ```compile_fail,E0423
/// use carina_core::differ::DeferredCreateTargets;
/// let targets = DeferredCreateTargets(Vec::new());
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::differ::DeferredCreateTargets;
/// let targets = DeferredCreateTargets::default();
/// ```
///
/// The retained owner cannot be reused for another planning call.
///
/// ```compile_fail,E0382
/// use carina_core::data_source_value::DataSourceValues;
/// use carina_core::differ::{CascadeDependents, ResolvedDeferredCreateTargets};
/// fn reuse(targets: ResolvedDeferredCreateTargets) {
///     let first = CascadeDependents::new(&[], targets, &DataSourceValues::empty());
///     let second = CascadeDependents::new(&[], targets, &DataSourceValues::empty());
/// }
/// ```
#[derive(Debug)]
pub struct DeferredCreateTargets(ResolvedDeferredForExpressions);

impl DeferredCreateTargets {
    /// Select plan-time expansion candidates and retain the complementary
    /// target set as one owner. This is also how a no-deferred configuration
    /// produces its (empty) target set; callers cannot substitute an iterator.
    pub fn partition_for_expansion(
        expressions: ResolvedDeferredForExpressions,
        bindings: &crate::binding_index::IterableBindings<'_>,
        config: &crate::parser::ProviderContext,
    ) -> (ResolvedDeferredForExpressions, Self) {
        use crate::resource::knowledge::Classification;
        let context = bindings.knowledge_context();
        let (selected, retained) = expressions.partition(|deferred| {
            let value = match bindings.resolve_value(&deferred.iterable, config) {
                Ok(
                    crate::resolver::ValueResolution::Present(value)
                    | crate::resolver::ValueResolution::Unknown(value),
                ) => value,
                Ok(crate::resolver::ValueResolution::Absent(_)) => return false,
                // The replay owner supplies its existing located resolution error.
                Err(_) => return true,
            };
            match value
                .knowledge(&context)
                .map(|proof| proof.into_classification())
            {
                Ok(Classification::Known(_)) => true,
                Ok(Classification::ShapeKnown(_)) => true,
                Ok(Classification::Pending(_)) => false,
                Ok(Classification::Failed(_)) | Err(_) => true,
            }
        });
        (selected, Self(retained))
    }

    /// Restrict an already-retained effect inventory without minting a new
    /// readiness decision. Used by isolated fixture routing.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn restrict_to_bindings(&mut self, bindings: &HashSet<AbsoluteBindingAddress>) {
        self.0 = self
            .0
            .clone()
            .partition(|template| {
                template
                    .root_bindings()
                    .iter()
                    .any(|binding| bindings.contains(binding))
            })
            .0;
    }

    /// Read-only templates, also retained in the expanded parser view for
    /// diagnostics and validation. Only planning may emit their effects.
    pub fn templates(&self) -> &ResolvedDeferredForExpressions {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The retained target owner after binding-to-row graph resolution.
#[derive(Debug, Default, Clone)]
pub struct ResolvedDeferredCreateTargets(Vec<CompiledDeferredCreate>);

impl ResolvedDeferredCreateTargets {
    fn templates(&self) -> impl Iterator<Item = &crate::parser::CompiledDeferredForExpression> {
        self.0.iter().map(|target| &target.template)
    }
}
#[derive(Debug, Clone)]
struct CompiledDeferredCreate {
    template: crate::parser::CompiledDeferredForExpression,
    dependencies: crate::resource::DeferredDependencyTemplate,
}
impl DeferredCreateTargets {
    pub fn resolve_graph(
        self,
        index: &crate::resolved_graph::ExpandedBindingIndex,
        schemas: &SchemaRegistry,
    ) -> Result<ResolvedDeferredCreateTargets, crate::resolved_graph::ExpandedGraphResolutionError>
    {
        self.0
            .into_iter()
            .map(|template| {
                index
                    .compile_deferred_for(template, schemas)
                    .map(|(template, dependencies)| CompiledDeferredCreate {
                        template,
                        dependencies,
                    })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(ResolvedDeferredCreateTargets)
    }
}

/// A cascade value source paired with its authored dependency provenance.
///
/// Values retain authored expressions with canonical prefixes and reconciled
/// destination values carried from the canonical resource. Dependencies and
/// attribute reads come from the uncarried authored snapshot, including any
/// consumed prefix-companion references.
#[derive(Debug)]
pub struct CascadeSource {
    pub(super) resource: ResolvedResource,
    pub(super) authored_prefixes: BTreeMap<String, Value>,
}

impl CascadeSource {
    /// Pair a canonical resource with its uncarried authored snapshot and resolve
    /// both against the expanded graph. The authored identity may precede name
    /// assignment, but its provider, resource type, and provider instance must
    /// match the canonical resource.
    pub fn new(
        canonical: &Resource,
        mut authored: Resource,
        graph: &ExpandedBindingIndex,
        schemas: &SchemaRegistry,
    ) -> Result<Self, ExpandedGraphResolutionError> {
        assert_eq!(
            canonical.id.provider, authored.id.provider,
            "paired resolved resource resources must keep provider order stable"
        );
        assert_eq!(
            canonical.id.resource_type, authored.id.resource_type,
            "paired resolved resource resources must keep type order stable"
        );
        assert_eq!(
            canonical.id.provider_instance, authored.id.provider_instance,
            "paired resolved resource resources must keep provider instance order stable"
        );
        authored.id.clone_from(&canonical.id);
        let authored_prefixes = canonical
            .prefixes
            .keys()
            .filter_map(|base| {
                let attribute = format!("{base}_prefix");
                authored
                    .get_attr(&attribute)
                    .cloned()
                    .map(|value| (attribute, value))
            })
            .collect();
        let carried =
            crate::identifier::resource_with_canonical_prefixes(canonical, authored.clone());
        graph
            .resolve_resource_with_dependency_source(carried, authored, schemas)
            .map(|resource| Self {
                resource,
                authored_prefixes,
            })
    }

    /// Adapt resources whose cascade provenance is already resolved, with no
    /// uncarried authored snapshot, so no authored prefix companions are recorded.
    /// This is the input `create_plan` has because it does not run the cascade.
    pub fn from_resolved_provenance(resources: &[ResolvedResource]) -> Vec<Self> {
        resources
            .iter()
            .cloned()
            .map(|resource| Self {
                resource,
                authored_prefixes: BTreeMap::new(),
            })
            .collect()
    }
}

/// Dependents and the owned deferred targets used by replacement planning.
///
/// The same target owner is consulted before replacement decomposition and
/// consumed afterward to emit DeferredCreate/DeferredReplace effects.
///
/// ```compile_fail,E0308
/// use carina_core::data_source_value::DataSourceValues;
/// use carina_core::differ::CascadeDependents;
/// let dependents = CascadeDependents::new(&[], std::iter::empty(), &DataSourceValues::empty());
/// ```
///
/// Plain resolved resources do not prove that cascade values carry canonical
/// prefixes while retaining uncarried authored dependency provenance.
///
/// ```compile_fail,E0308
/// use carina_core::data_source_value::DataSourceValues;
/// use carina_core::differ::{CascadeDependents, ResolvedDeferredCreateTargets};
/// use carina_core::resource::ResolvedResource;
/// fn plain_resolved_resources_are_not_cascade_sources(managed: &[ResolvedResource]) {
///     let _ = CascadeDependents::new(
///         managed,
///         ResolvedDeferredCreateTargets::default(),
///         &DataSourceValues::empty(),
///     );
/// }
/// ```
pub struct CascadeDependents<'a> {
    managed: &'a [CascadeSource],
    deferred: ResolvedDeferredCreateTargets,
    apply_time_reads: ApplyGraphInputs,
}

impl<'a> CascadeDependents<'a> {
    /// Only deferred outcomes contribute read-through dependencies. Completed
    /// reads keep their concrete values even when their recorded inputs change.
    pub fn new(
        managed: &'a [CascadeSource],
        deferred: ResolvedDeferredCreateTargets,
        values: &crate::data_source_value::DataSourceValues,
    ) -> Self {
        Self {
            managed,
            deferred,
            apply_time_reads: values.apply_graph_inputs(),
        }
    }

    pub(crate) fn managed(&self) -> impl Iterator<Item = &'a ResolvedResource> {
        self.managed.iter().map(|source| &source.resource)
    }

    // Replaying a provisional computation must not consume the caller's
    // deferred target owner. Only the clean plan is released by preparation.
    pub(crate) fn for_recording_run(&self) -> Self {
        Self {
            managed: self.managed,
            deferred: self.deferred.clone(),
            apply_time_reads: self.apply_time_reads.clone(),
        }
    }
}

/// Cascaded diff awaiting the remaining, caller-owned planning effects.
///
/// The retained targets stay with this builder until [`Self::try_finish`] adds
/// their effects after deposed cleanup and state-block adjustments. The owned
/// pending-wait plan then decides wait emission from the completed effects.
/// Its fields are private; finalization consumes the builder.
///
/// ```compile_fail,E0616
/// use carina_core::differ::PendingCascadePlan;
/// use carina_core::plan::Plan;
/// fn bypass(builder: PendingCascadePlan) -> Plan { builder.plan }
/// ```
///
/// Finalization always requires the complete desired-ID set, including
/// unchanged resources that have no effect in the plan.
///
/// ```compile_fail,E0061
/// use carina_core::differ::PendingCascadePlan;
/// fn omit_desired_ids(builder: PendingCascadePlan) {
///     let _ = builder.try_finish();
/// }
/// ```
///
/// ```compile_fail,E0382
/// use carina_core::differ::PendingCascadePlan;
/// fn finish_twice(builder: PendingCascadePlan) {
///     let first = builder.try_finish(std::iter::empty(), |_| {});
///     let second = builder.try_finish(std::iter::empty(), |_| {});
/// }
/// ```
#[must_use = "finish planning to emit the retained deferred targets"]
pub struct PendingCascadePlan {
    plan: PendingWaitPlan,
    deferred: ResolvedDeferredCreateTargets,
    registry: SchemaRegistry,
    provider: ProviderRouter,
}

impl PendingCascadePlan {
    /// Complete the remaining planning steps, then emit the very same deferred
    /// targets already consulted during CBD promotion. The callback receives a
    /// restricted view for state-derived ancillary edits, in their historical order.
    pub fn try_finish<'a>(
        self,
        desired_ids: impl IntoIterator<Item = &'a ResolvedResourceId>,
        complete: impl FnOnce(&mut crate::planning_state::PlanFinalization<'_>),
    ) -> super::PlanComparisonResult<crate::input_rules::FinalizedPlan> {
        let Self {
            plan,
            deferred,
            registry,
            provider,
        } = self;
        let (mut plan, apply_inputs) = plan.finish(&registry, &provider, |plan| {
            complete(&mut crate::planning_state::PlanFinalization { plan });
            add_deferred_create_effects(plan, deferred);
            plan.own_deferred_child_ops();
        })?;
        let analysis = plan.dependency_analysis(desired_ids, &apply_inputs);
        let analysis = match analysis {
            Ok(analysis) => analysis,
            Err(failure) => failure.into_parts().0,
        };
        plan.record_unresolved_delete_ordering_analysis(&analysis);
        crate::planning_state::validate_plan_import_objects(&mut plan);
        Ok(crate::input_rules::FinalizedPlan::new(plan))
    }

    /// Unit fixtures use the same fallible finalization and treat provider
    /// failures as fixture setup failures.
    #[cfg(test)]
    pub(crate) fn finish<'a>(
        self,
        desired_ids: impl IntoIterator<Item = &'a ResolvedResourceId>,
        complete: impl FnOnce(&mut crate::planning_state::PlanFinalization<'_>),
    ) -> crate::input_rules::FinalizedPlan {
        self.try_finish(desired_ids, complete)
            .expect("fixture wait finalization must succeed")
    }
}

fn prepare_plan_replacements(plan: &mut Plan, registry: &SchemaRegistry) {
    if let Err(error) = plan.prepare_replacements(registry) {
        plan.add_replacement_errors(error);
    }
}

fn add_key_releases(plan: &mut Plan, id: &ResourceId, releases: Vec<PlannedListKeyRelease>) {
    for release in releases {
        plan.add(Effect::ReleaseListKeys {
            id: ResolvedResourceId::new(id.clone()),
            attribute: release.attribute,
            key_field: release.key_field,
            keys: release.keys,
        });
    }
}

struct RefAttr {
    attribute: String,
    hint: String,
}

fn contains_authored_create_only_value<P: crate::resource::StateValueLeaf>(
    attr_type: &AttributeType,
    value: &Value<P>,
    schema: &ResourceSchema,
) -> bool {
    contains_authored_create_only_value_on_path(attr_type, value, schema, &mut Vec::new())
}

fn contains_authored_create_only_value_on_path<'schema, P: crate::resource::StateValueLeaf>(
    attr_type: &'schema AttributeType,
    value: &Value<P>,
    schema: &'schema ResourceSchema,
    ref_chain: &mut Vec<&'schema str>,
) -> bool {
    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => false,
        AttrTypeKind::Ref(name) => {
            if ref_chain.contains(&name.as_str()) {
                return false;
            }
            let Some(definition) = schema.defs.get(name) else {
                return false;
            };
            ref_chain.push(name);
            let contains =
                contains_authored_create_only_value_on_path(definition, value, schema, ref_chain);
            ref_chain.pop();
            contains
        }
        AttrTypeKind::List { element_type, .. } => {
            let Value::Concrete(ConcreteValue::List(items)) = value else {
                return false;
            };
            items.iter().any(|item| {
                contains_authored_create_only_value_on_path(element_type, item, schema, ref_chain)
            })
        }
        AttrTypeKind::Map {
            value: value_type, ..
        } => {
            let Value::Concrete(ConcreteValue::Map(entries)) = value else {
                return false;
            };
            entries.values().any(|entry| {
                contains_authored_create_only_value_on_path(value_type, entry, schema, ref_chain)
            })
        }
        AttrTypeKind::Struct { fields, .. } => {
            let Value::Concrete(ConcreteValue::Map(entries)) = value else {
                return false;
            };
            fields.iter().any(|field| {
                entries.get(&field.name).is_some_and(|field_value| {
                    field.create_only
                        || contains_authored_create_only_value_on_path(
                            &field.field_type,
                            field_value,
                            schema,
                            ref_chain,
                        )
                })
            })
        }
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::Union(_)
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => false,
    }
}

struct UnorderedCreateOnlyMatcher<
    'items,
    'schema,
    'context,
    'comparison,
    P: crate::resource::StateValueLeaf,
> {
    desired_items: &'items [(usize, &'items Value<P>)],
    current_items: &'items [Value<P>],
    element_type: &'schema AttributeType,
    schema: &'schema ResourceSchema,
    context: &'context PlanningComparison<'comparison>,
    removal_evidence: AuthoredRemovalEvidence,
    current_matches: &'items mut [Option<usize>],
}

impl<P: crate::resource::StateValueLeaf> UnorderedCreateOnlyMatcher<'_, '_, '_, '_, P> {
    fn matches(&mut self, desired_index: usize, seen_current: &mut [bool]) -> bool {
        for current_index in 0..self.current_items.len() {
            if seen_current[current_index]
                || !create_only_values_compatible(
                    self.element_type,
                    &self.current_items[current_index],
                    self.desired_items[desired_index].1,
                    self.schema,
                    &self.context.at_paths(
                        &self
                            .context
                            .index_paths(current_index, self.desired_items[desired_index].0),
                    ),
                    self.removal_evidence,
                )
            {
                continue;
            }
            seen_current[current_index] = true;
            if self.current_matches[current_index]
                .is_none_or(|previous_desired| self.matches(previous_desired, seen_current))
            {
                self.current_matches[current_index] = Some(desired_index);
                return true;
            }
        }
        false
    }
}

fn create_only_values_compatible<P: crate::resource::StateValueLeaf>(
    attr_type: &AttributeType,
    current: &Value<P>,
    desired: &Value<P>,
    schema: &ResourceSchema,
    context: &PlanningComparison<'_>,
    removal_evidence: AuthoredRemovalEvidence,
) -> bool {
    create_only_values_compatible_on_path(
        attr_type,
        current,
        desired,
        schema,
        context,
        removal_evidence,
        &mut Vec::new(),
    )
}

fn authored_create_only_value_is_compatible<P: crate::resource::StateValueLeaf>(
    attr_type: &AttributeType,
    current: Option<&Value<P>>,
    desired: &Value<P>,
    schema: &ResourceSchema,
    context: &PlanningComparison<'_>,
    removal_evidence: AuthoredRemovalEvidence,
) -> bool {
    !contains_authored_create_only_value(attr_type, desired, schema)
        || current.is_some_and(|current| {
            create_only_values_compatible(
                attr_type,
                current,
                desired,
                schema,
                context,
                removal_evidence,
            )
        })
}

fn create_only_values_compatible_on_path<'schema, P: crate::resource::StateValueLeaf>(
    attr_type: &'schema AttributeType,
    current: &Value<P>,
    desired: &Value<P>,
    schema: &'schema ResourceSchema,
    context: &PlanningComparison<'_>,
    removal_evidence: AuthoredRemovalEvidence,
    ref_chain: &mut Vec<&'schema str>,
) -> bool {
    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => true,
        AttrTypeKind::Ref(name) => {
            if ref_chain.contains(&name.as_str()) {
                return true;
            }
            let Some(definition) = schema.defs.get(name) else {
                return true;
            };
            ref_chain.push(name);
            let compatible = create_only_values_compatible_on_path(
                definition,
                current,
                desired,
                schema,
                context,
                removal_evidence,
                ref_chain,
            );
            ref_chain.pop();
            compatible
        }
        AttrTypeKind::List {
            element_type,
            ordered,
            ..
        } => {
            let Value::Concrete(ConcreteValue::List(desired_items)) = desired else {
                return true;
            };
            let Value::Concrete(ConcreteValue::List(current_items)) = current else {
                return !desired_items
                    .iter()
                    .any(|item| contains_authored_create_only_value(element_type, item, schema));
            };
            if *ordered {
                desired_items.iter().enumerate().all(|(index, desired)| {
                    authored_create_only_value_is_compatible(
                        element_type,
                        current_items.get(index),
                        desired,
                        schema,
                        &context.at_paths(&context.index_paths(index, index)),
                        removal_evidence,
                    )
                })
            } else {
                let desired_items = desired_items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| {
                        contains_authored_create_only_value(element_type, item, schema)
                    })
                    .collect::<Vec<_>>();
                let mut current_matches = vec![None; current_items.len()];
                let mut matcher = UnorderedCreateOnlyMatcher {
                    desired_items: &desired_items,
                    current_items,
                    element_type,
                    schema,
                    context,
                    removal_evidence,
                    current_matches: &mut current_matches,
                };
                (0..desired_items.len()).all(|desired_index| {
                    matcher.matches(desired_index, &mut vec![false; current_items.len()])
                })
            }
        }
        AttrTypeKind::Map {
            value: value_type, ..
        } => {
            let Value::Concrete(ConcreteValue::Map(desired_entries)) = desired else {
                return true;
            };
            let Value::Concrete(ConcreteValue::Map(current_entries)) = current else {
                return !desired_entries
                    .values()
                    .any(|entry| contains_authored_create_only_value(value_type, entry, schema));
            };
            desired_entries.iter().all(|(key, desired)| {
                authored_create_only_value_is_compatible(
                    value_type,
                    current_entries.get(key),
                    desired,
                    schema,
                    &context.at_paths(&context.map_key_paths(key)),
                    removal_evidence,
                )
            })
        }
        AttrTypeKind::Struct { fields, .. } => {
            let Value::Concrete(ConcreteValue::Map(desired_fields)) = desired else {
                return true;
            };
            let Value::Concrete(ConcreteValue::Map(current_fields)) = current else {
                return !contains_authored_create_only_value(attr_type, desired, schema);
            };
            fields.iter().all(|field| {
                let Some(desired) = desired_fields.get(&field.name) else {
                    return match removal_evidence {
                        AuthoredRemovalEvidence::Recorded => {
                            current_fields.get(&field.name).is_none_or(|current| {
                                !field.create_only
                                    && !contains_authored_create_only_value(
                                        &field.field_type,
                                        current,
                                        schema,
                                    )
                            })
                        }
                        AuthoredRemovalEvidence::Unrecorded => true,
                    };
                };
                if field.create_only {
                    return current_fields.get(&field.name).is_some_and(|current| {
                        planned_values_equal(
                            current,
                            desired,
                            Some(&field.field_type),
                            &schema.defs,
                            &context.at_paths(&context.field_paths(&field.name)),
                        )
                    });
                }
                authored_create_only_value_is_compatible(
                    &field.field_type,
                    current_fields.get(&field.name),
                    desired,
                    schema,
                    &context.at_paths(&context.field_paths(&field.name)),
                    removal_evidence,
                )
            })
        }
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::Union(_)
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => true,
    }
}

pub(super) fn find_changed_create_only<S>(
    changed_attributes: &[String],
    desired: &ResolvedResource<S>,
    views: &AuthoredAttributeViews<'_>,
    schema: &ResourceSchema,
    context: &PlanningComparison<'_>,
) -> Vec<String> {
    find_changed_create_only_for_resource(
        changed_attributes,
        desired.as_resource(),
        views,
        schema,
        context,
    )
}

pub(super) fn find_changed_create_only_for_resource<S, D>(
    changed_attributes: &[String],
    desired: &Resource<S, crate::resource::NoPlaceholder, AbsoluteBindingAddress, D>,
    views: &AuthoredAttributeViews<'_>,
    schema: &ResourceSchema,
    context: &PlanningComparison<'_>,
) -> Vec<String> {
    let context = context.with_left_origins(&views.current_origins);
    let context = &context;
    let current_attributes = views.current();
    let removal_evidence = views.removal_evidence();
    let top_level = schema.create_only_attributes();
    changed_attributes
        .iter()
        .filter(|attribute| {
            if top_level.contains(&attribute.as_str()) {
                return true;
            }

            let Some(attribute_schema) = schema.attributes().get(attribute.as_str()) else {
                return false;
            };
            let Some(desired_value) = views.desired().get(attribute.as_str()) else {
                // An authored empty struct canonicalizes to absence, but it
                // still removes any previously authored create-only leaves.
                // Keep comparison absence from inventing additions of empty
                // nested create-only structs during unrelated updates.
                return removal_evidence == AuthoredRemovalEvidence::Recorded
                    && desired.attributes.contains_key(attribute.as_str())
                    && current_attributes
                        .get(attribute.as_str())
                        .is_some_and(|current| {
                            contains_authored_create_only_value(
                                attribute_schema.attr_type(),
                                current,
                                schema,
                            )
                        });
            };
            let Some(current) = current_attributes.get(attribute.as_str()) else {
                return contains_authored_create_only_value(
                    attribute_schema.attr_type(),
                    desired_value,
                    schema,
                );
            };
            !create_only_values_compatible(
                attribute_schema.attr_type(),
                current,
                desired_value,
                schema,
                &context.at_path(attribute),
                removal_evidence,
            )
        })
        .cloned()
        .collect()
}

fn cascade_ref_attrs(
    resource: &ResolvedResource,
    dependency: &ResolvedResourceId,
    masked: &MaskedComparisonAttributes,
) -> Vec<RefAttr> {
    resource
        .referencing_attributes(dependency)
        .filter(|(attribute, _)| !masked.is_fully_masked(attribute))
        .map(|(attribute, hint)| RefAttr {
            attribute: attribute.to_owned(),
            hint: hint.to_owned(),
        })
        .collect()
}

pub(super) struct KeptAttributeChanges {
    changed_attributes: Vec<String>,
    changed_create_only: Option<ChangedCreateOnly>,
}

impl KeptAttributeChanges {
    pub(super) fn into_parts(self) -> (Vec<String>, Option<ChangedCreateOnly>) {
        (self.changed_attributes, self.changed_create_only)
    }
}

/// Keep the complete change inventory or reject a previously authored removal.
/// Non-removable inputs can be omitted when another change requires replacement.
pub(super) fn check_attribute_removals<S, D>(
    to: &Resource<S, crate::resource::NoPlaceholder, crate::resource::AbsoluteBindingAddress, D>,
    changed_attributes: Vec<String>,
    views: &AuthoredAttributeViews<'_>,
    schema: Option<&ResourceSchema>,
    context: &PlanningComparison<'_>,
) -> Result<KeptAttributeChanges, crate::plan::AttributeRemovalError> {
    let Some(schema) = schema else {
        return Ok(KeptAttributeChanges {
            changed_attributes,
            changed_create_only: None,
        });
    };
    let removable = schema.removable_attributes();
    // Removable create-only omissions retain their replacement semantics.
    // Non-removable omissions require replacement for another change.
    let changed_create_only = ChangedCreateOnly::new(
        find_changed_create_only_for_resource(&changed_attributes, to, views, schema, context)
            .into_iter()
            .filter(|attribute| {
                to.attributes.contains_key(attribute) || removable.contains(&attribute.as_str())
            })
            .collect(),
    );
    if changed_create_only.is_none() {
        let create_only = schema.create_only_attributes();
        let rejected = changed_attributes
            .iter()
            .filter(|attribute| {
                !to.attributes.contains_key(*attribute)
                    && views.was_previously_authored(attribute)
                    && !removable.contains(&attribute.as_str())
            })
            .map(|attribute| {
                let restriction = if create_only.contains(&attribute.as_str()) {
                    crate::plan::AttributeRemovalRestriction::CreateOnly
                } else {
                    crate::plan::AttributeRemovalRestriction::NonRemovable
                };
                crate::plan::RejectedAttributeRemoval::new(attribute.clone(), restriction)
            })
            .collect();
        if let Some(error) = crate::plan::AttributeRemovalError::new(&to.id, rejected) {
            return Err(error);
        }
    }
    Ok(KeptAttributeChanges {
        changed_attributes,
        changed_create_only,
    })
}

/// Compute Diff for multiple resources and generate a Plan
///
/// The `directives_map` provides prior directives for desired resources so
/// update-before-delete ordering can recover removed `depends_on` edges.
/// Orphans carry their own directives alongside their provider state in the
/// typed `orphans` input.
///
/// The `saved_attrs` map provides the last-known attribute values from the state file.
/// This is used to merge unmanaged nested fields into desired values before comparison,
/// preventing false diffs when AWS returns extra fields not specified in the .crn file.
///
/// The `prev_explicit` map provides the per-resource authoring tree that
/// the user wrote in their `.crn` during the last apply. The differ uses
/// it both to project the actual-state side (hiding server-side defaults
/// the user never wrote, refs awscc#206) and to detect attribute
/// removals: if a top-level key was previously in the user's desired
/// state but is now absent, it means the user intentionally removed it.
///
/// # Typestate invariants
///
/// compositions are intentionally not an input. The compile-fail doctest
/// below pins that — passing a [`LiveComposition`](crate::resource::LiveComposition)
/// slice must fail to type-check, so the post-apply-only composition class
/// (carina#3169) cannot accidentally reach pre-apply differ logic.
///
/// ```compile_fail
/// use std::collections::HashMap;
/// use carina_core::differ::{Orphans, PlanPriorStates, create_plan};
/// use carina_core::provider::RawSavedAttrs;
/// use carina_core::resource::{LiveComposition, Current, ResourceId, into_plan_input_current_map};
/// use carina_core::schema::SchemaRegistry;
/// let compositions: Vec<LiveComposition> = vec![];
/// let registry = SchemaRegistry::default();
/// let saved_attrs = RawSavedAttrs::default().lift(&registry);
/// let states = HashMap::<ResourceId, Current>::new();
/// let plan_states = into_plan_input_current_map(states, &registry, &[]);
/// let orphans = Orphans::new();
/// let references = futures::executor::block_on(carina_core::references::ReferencePreparation::default().prepare(
///     &[], &HashMap::new(), &registry, &RawSavedAttrs::default().lift(&registry),
///     &carina_core::provider::ProviderRouter::new(),
/// )).unwrap();
/// let _ = create_plan(
///     &compositions,
///     &[],
///     &carina_core::provider::ProviderRouter::new(),
///     PlanPriorStates::new(&plan_states, &orphans),
///     &HashMap::new(),
///     &registry,
///     &saved_attrs,
///     &HashMap::new(),
///     &[],
///     &references,
/// );
/// ```
///
/// Raw [`State`] maps cannot be passed directly to planning. Callers must pair
/// planning-ready managed current states and typed orphans in [`PlanPriorStates`],
/// which lets the differ own same-id orphan promotion.
///
/// ```compile_fail
/// use std::collections::HashMap;
/// use carina_core::differ::create_plan;
/// use carina_core::provider::{ProviderRouter, RawSavedAttrs};
/// use carina_core::resource::{ResolvedResource, ResourceId, State};
/// use carina_core::schema::SchemaRegistry;
///
/// let resources: Vec<ResolvedResource> = vec![];
/// let states: HashMap<ResourceId, State> = HashMap::new();
/// let registry = SchemaRegistry::default();
/// let saved_attrs = RawSavedAttrs::default().lift(&registry);
/// let references = futures::executor::block_on(carina_core::references::ReferencePreparation::default().prepare(
///     &[], &HashMap::new(), &registry, &RawSavedAttrs::default().lift(&registry),
///     &carina_core::provider::ProviderRouter::new(),
/// )).unwrap();
/// let _ = create_plan(
///     &resources,
///     &[],
///     &ProviderRouter::new(),
///     &states,
///     &HashMap::new(),
///     &registry,
///     &saved_attrs,
///     &HashMap::new(),
///     &[],
///     &references,
/// );
/// ```
///
/// Persisted [`RawSavedAttrs`](crate::provider::RawSavedAttrs) cannot reach
/// the differ before schema lifting.
///
/// ```compile_fail
/// use std::collections::HashMap;
/// use carina_core::differ::{Orphans, PlanPriorStates, create_plan};
/// use carina_core::provider::{ProviderRouter, RawSavedAttrs};
/// use carina_core::resource::{Current, ResolvedResource, ResourceId, into_plan_input_current_map};
/// use carina_core::schema::SchemaRegistry;
///
/// let resources: Vec<ResolvedResource> = vec![];
/// let states = HashMap::<ResourceId, Current>::new();
/// let orphans = Orphans::new();
/// let registry = SchemaRegistry::default();
/// let plan_states = into_plan_input_current_map(states, &registry, &[]);
/// let raw_saved_attrs = RawSavedAttrs::default();
/// let references = futures::executor::block_on(carina_core::references::ReferencePreparation::default().prepare(
///     &[], &HashMap::new(), &registry, &RawSavedAttrs::default().lift(&registry),
///     &carina_core::provider::ProviderRouter::new(),
/// )).unwrap();
/// let _ = create_plan(
///     &resources,
///     &[],
///     &ProviderRouter::new(),
///     PlanPriorStates::new(&plan_states, &orphans),
///     &HashMap::new(),
///     &registry,
///     &raw_saved_attrs,
///     &HashMap::new(),
///     &[],
///     &references,
/// );
/// ```
#[allow(clippy::too_many_arguments)]
/// Reference preparation is a required input, even for a caller with all
/// other planning inputs available:
///
/// ```compile_fail,E0061
/// use std::collections::HashMap;
/// use carina_core::{differ::{create_plan, PlanPriorStates}, provider::{ProviderRouter, LiftedSavedAttrs},
///     resource::{ResolvedResource, ResourceId, Directives}, schema::SchemaRegistry};
/// fn without_preparation(resources: &[ResolvedResource], provider: &ProviderRouter,
///     prior: PlanPriorStates<'_>, registry: &SchemaRegistry, saved: &LiftedSavedAttrs) {
///     let _ = create_plan(resources, &[], provider, prior, &HashMap::new(), registry,
///         saved, &HashMap::new(), &[]);
/// }
/// ```
/// This low-level entry does not pre-read data sources: every supplied query
/// remains apply-time work. Callers with pre-read outcomes use
/// [`create_plan_with_cascades`] and retain those outcomes in [`CascadeDependents`].
#[cfg(any(test, feature = "test-utils"))]
pub fn create_plan(
    managed: &[ResolvedResource],
    data_sources: &[ResolvedDataSource],
    provider: &ProviderRouter,
    prior_states: PlanPriorStates<'_>,
    directives_map: &HashMap<ResourceId, PersistedDirectives>,
    registry: &SchemaRegistry,
    saved_attrs: &LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
    wait_bindings: &[ResolvedWaitBinding],
    references: &crate::references::ResolvedReferences,
) -> super::PlanComparisonResult<Plan> {
    create_plan_with_provider(
        managed,
        data_sources,
        provider,
        provider,
        prior_states,
        directives_map,
        registry,
        saved_attrs,
        prev_explicit,
        wait_bindings,
        references,
    )
}

/// Test-only entry point for focused provider fixtures that do not model an
/// initialized provider instance. Comparison routes are admitted from fixture resources.
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn create_plan_for_test(
    managed: &[ResolvedResource],
    data_sources: &[ResolvedDataSource],
    provider: &dyn crate::provider::HostProvider,
    prior_states: PlanPriorStates<'_>,
    directives_map: &HashMap<ResourceId, PersistedDirectives>,
    registry: &SchemaRegistry,
    saved_attrs: &LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
    wait_bindings: &[ResolvedWaitBinding],
) -> super::PlanComparisonResult<Plan> {
    let (registry, comparison_provider) = crate::provider::comparison_fixture_for_test(
        registry,
        managed.iter().map(|resource| &resource.id),
    );
    let current = prior_states.materialize_current_states(managed, &registry);
    let references =
        futures::executor::block_on(crate::references::ReferencePreparation::default().prepare(
            managed,
            &current,
            &registry,
            saved_attrs,
            &comparison_provider,
        ))?;
    create_plan_with_provider(
        managed,
        data_sources,
        provider,
        &comparison_provider,
        prior_states,
        directives_map,
        &registry,
        saved_attrs,
        prev_explicit,
        wait_bindings,
        &references,
    )
}

#[cfg(any(test, feature = "test-utils"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_plan_with_provider(
    managed: &[ResolvedResource],
    data_sources: &[ResolvedDataSource],
    provider: &dyn crate::provider::HostProvider,
    comparison_provider: &ProviderRouter,
    prior_states: PlanPriorStates<'_>,
    directives_map: &HashMap<ResourceId, PersistedDirectives>,
    registry: &SchemaRegistry,
    saved_attrs: &LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
    wait_bindings: &[ResolvedWaitBinding],
    references: &crate::references::ResolvedReferences,
) -> super::PlanComparisonResult<Plan> {
    let desired = plan_input_desired_resources(managed, registry);
    let managed_current = prior_states.materialize_current_states(desired.authored(), registry);
    let build = create_plan_parts(
        &desired,
        &ResolvedDeferredCreateTargets::default(),
        data_sources,
        comparison_provider,
        &managed_current,
        registry,
        saved_attrs,
        prev_explicit,
        prior_states.orphans(),
        &HashSet::new(),
        &OtherInstanceMatches::empty(),
        references,
    )?;
    let plan = build.lower_replacements(
        managed,
        &CascadeSource::from_resolved_provenance(managed),
        data_sources,
        ApplyGraphInputs::before_reads(),
        managed_current,
        wait_bindings,
        directives_map,
    );
    plan.finish(registry, provider, |_| {})
        .map(|(plan, _)| plan)
}

/// Cascade replacements and retain their deferred targets in the returned
/// builder. Finalization emits those targets after the remaining planning
/// effects; they cannot be added through a separate public planning pass.
///
/// ```compile_fail,E0432
/// use carina_core::differ::add_deferred_create_effects;
/// ```
#[allow(clippy::too_many_arguments)]
pub fn create_plan_with_cascades(
    managed: &PlanInputDesiredResources<'_>,
    dependents: CascadeDependents<'_>,
    data_sources: &[ResolvedDataSource],
    provider: &ProviderRouter,
    prior_states: PlanPriorStates<'_>,
    directives_map: &HashMap<ResourceId, PersistedDirectives>,
    registry: &SchemaRegistry,
    saved_attrs: &LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
    wait_bindings: &[ResolvedWaitBinding],
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
    other_instance_matches: &OtherInstanceMatches,
    references: &crate::references::ResolvedReferences,
) -> super::PlanComparisonResult<PendingCascadePlan> {
    let managed_current = prior_states.materialize_current_states(managed.authored(), registry);
    let mut build = create_plan_parts(
        managed,
        &dependents.deferred,
        data_sources,
        provider,
        &managed_current,
        registry,
        saved_attrs,
        prev_explicit,
        prior_states.orphans(),
        outcome_unknown_import_replacements,
        other_instance_matches,
        references,
    )?;
    cascade_dependent_updates(
        &mut build.plan,
        &mut build.pending_replaces,
        managed.authored(),
        &dependents,
        &managed_current,
        prev_explicit,
        registry,
        provider,
        outcome_unknown_import_replacements,
        references,
    )?;
    let plan = build.lower_replacements(
        managed.authored(),
        dependents.managed,
        data_sources,
        dependents.apply_time_reads,
        managed_current,
        wait_bindings,
        directives_map,
    );
    Ok(PendingCascadePlan {
        plan,
        deferred: dependents.deferred,
        registry: registry.clone(),
        provider: provider.clone(),
    })
}

/// Add apply-time deferred-for re-expansion effects to the plan.
///
/// Matching orphan `Delete` effects are absorbed into `DeferredReplace`; targets
/// with no matching deletes remain plain `DeferredCreate` effects.
fn add_deferred_create_effects(plan: &mut Plan, targets: ResolvedDeferredCreateTargets) {
    let mut deletes_to_absorb: HashSet<ResourceId> = HashSet::new();
    let mut deferred_effects = Vec::new();
    for CompiledDeferredCreate {
        template,
        dependencies,
    } in targets.0
    {
        let deletes: Vec<DeferredReplaceDelete> = plan
            .effects()
            .iter()
            .filter_map(|effect| {
                let Effect::Delete {
                    id,
                    generation: EffectGeneration::Current,
                    binding,
                    ..
                } = effect
                else {
                    return None;
                };

                if deletes_to_absorb.contains(id.as_inner())
                    || id.provider != template.template_resource_id().provider
                    || id.resource_type != template.template_resource_id().resource_type
                    || id.provider_instance != template.template_resource_id().provider_instance
                {
                    return None;
                }
                let matches = binding.as_ref().is_some_and(|binding| {
                    super::binding_matches_deferred_template(binding, template.target())
                });
                if !matches {
                    return None;
                }
                effect.to_delete_payload(|instance| {
                    plan.previous_delete_attributes(instance)
                        .unwrap_or_default()
                })
            })
            .collect();

        if deletes.is_empty() {
            deferred_effects.push(Effect::DeferredCreate(DeferredCreatePayload::new(
                Box::new(template),
                dependencies,
            )));
        } else {
            deletes_to_absorb.extend(deletes.iter().map(|delete| delete.id.clone().into_inner()));
            let payload = DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(deletes).expect("planner checked non-empty deletes"),
                Box::new(template),
                dependencies,
            );
            deferred_effects.push(Effect::DeferredReplace(Box::new(payload)));
        }
    }

    if !deletes_to_absorb.is_empty() {
        plan.retain(|effect| match effect {
            Effect::Delete {
                id,
                generation: EffectGeneration::Current,
                ..
            } => !deletes_to_absorb.contains(id),
            Effect::Delete {
                generation: EffectGeneration::Deposed(_),
                ..
            }
            | Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => true,
        });
    }

    for effect in deferred_effects {
        plan.add(effect);
    }
}

struct PlanBuild {
    plan: Plan,
    pending_replaces: HashMap<ResolvedResourceId, ReplacementGroup>,
}

enum PlanningRow<'a, 'r> {
    Declared {
        desired: &'a PlanInputDesired<'r>,
        current: Option<&'a PlanInputCurrent>,
    },
    Orphan {
        id: &'a ResourceId,
        orphan: &'a super::Orphan,
    },
    /// No declaration exists yet at plan; today only the source row of a move
    /// into a deferred loop child can reach this case.
    NoDeclarationYet { current: &'a PlanInputCurrent },
}

fn classify_plan_rows<'a, 'r>(
    managed: &'a PlanInputDesiredResources<'r>,
    current_states: &'a HashMap<ResourceId, PlanInputCurrent>,
    orphans: &'a super::Orphans,
) -> Vec<PlanningRow<'a, 'r>> {
    let mut current_worklist = current_states.iter().collect::<HashMap<_, _>>();
    let mut orphan_worklist = orphans
        .iter()
        .enumerate()
        .map(|(order, (id, orphan))| (id, (order, orphan)))
        .collect::<HashMap<_, _>>();
    let mut rows = Vec::new();
    for desired in managed.iter() {
        let id = &desired.authored().id;
        let current = current_worklist.remove(id);
        if orphan_worklist.remove(id).is_some() && current.is_none() {
            unreachable!(
                "PlanPriorStates::materialize_current_states must materialize same-id managed orphans before row classification"
            );
        }
        rows.push(PlanningRow::Declared { desired, current });
    }
    let ordered_orphans = orphan_worklist
        .into_iter()
        .map(|(id, (order, orphan))| (order, (id, orphan)))
        .collect::<BTreeMap<_, _>>();
    rows.extend(
        ordered_orphans
            .into_values()
            .map(|(id, orphan)| PlanningRow::Orphan { id, orphan }),
    );
    #[allow(clippy::iter_over_hash_type)]
    // Sort before planning; equal pending-id projections must retain every row.
    let mut ordered_current = current_worklist.into_iter().collect::<Vec<_>>();
    ordered_current.sort_by(|(left, _), (right, _)| {
        (
            &left.provider,
            &left.resource_type,
            left.identity_str(),
            &left.provider_instance,
        )
            .cmp(&(
                &right.provider,
                &right.resource_type,
                right.identity_str(),
                &right.provider_instance,
            ))
    });
    rows.extend(
        ordered_current
            .into_iter()
            .map(|(_id, current)| PlanningRow::NoDeclarationYet { current }),
    );
    rows
}

enum JudgedCurrent<'a> {
    Absent,
    Present(&'a PresentResourceState),
    CreateInFlight(&'a InFlightCreate),
}

fn judge_current<'a>(
    plan: &mut Plan,
    current: &'a Current,
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
) -> Option<JudgedCurrent<'a>> {
    match current {
        Current::Absent(_) => Some(JudgedCurrent::Absent),
        Current::Present(present) => Some(JudgedCurrent::Present(present)),
        Current::CreateInFlight(pending) => Some(JudgedCurrent::CreateInFlight(pending)),
        Current::CreateOutcomeUnknown(unknown) => {
            add_outcome_unknown_error(plan, unknown, outcome_unknown_import_replacements);
            None
        }
        Current::MissingIdentifier(unidentified) => {
            plan.add_error(PlanError::missing_provider_identifier(unidentified));
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn create_plan_parts(
    managed: &PlanInputDesiredResources<'_>,
    deferred: &ResolvedDeferredCreateTargets,
    data_sources: &[ResolvedDataSource],
    comparison_provider: &ProviderRouter,
    current_states: &HashMap<ResourceId, PlanInputCurrent>,
    registry: &SchemaRegistry,
    saved_attrs: &LiftedSavedAttrs,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
    orphans: &super::Orphans,
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
    other_instance_matches: &OtherInstanceMatches,
    references: &crate::references::ResolvedReferences,
) -> super::PlanComparisonResult<PlanBuild> {
    let rows = classify_plan_rows(managed, current_states, orphans);
    let mut plan = Plan::new();
    let mut pending_replaces = HashMap::new();
    let authored_managed = managed.authored();
    // Moves have already projected persisted rows to their new addresses here.
    // Only retained loops participate: known-list removals remain ordinary deletes.
    let protections = DeclaredProtections::new(
        authored_managed.iter().map(ResolvedResource::as_resource),
        deferred.templates(),
        &crate::effect::ResolvedMovePairs::from_addressed_moves(
            crate::effect::AddressedMoves::preserve_addresses(&[]),
        ),
        other_instance_matches,
        registry,
    );
    plan.retain_observation_desired(
        authored_managed
            .iter()
            .map(|resource| (&resource.id, &resource.attributes)),
    );
    let comparison_saved = PlanInputSavedAttributes::new(saved_attrs, registry);

    // Data sources only generate Read effects; the typestate split
    // routes them through their own slice so the legacy
    // `if resource.is_data_source() { continue; }` runtime guard is no
    // longer reachable from this loop (carina#3179).
    for ds in data_sources {
        plan.add(Effect::Read {
            resource: ds.clone(),
        });
    }

    for row in rows {
        match row {
            PlanningRow::Declared {
                desired: comparison_desired,
                current,
            } => {
                let resource = comparison_desired.authored();
                let current = current
                    .cloned()
                    .unwrap_or_else(|| PlanInputCurrent::absent(resource.id.clone()));
                let saved = comparison_saved.get(&resource.id);
                let prev_explicit_for_resource =
                    PriorAuthoring::from_plan(prev_explicit, &resource.id);
                let Some(judged) = judge_current(
                    &mut plan,
                    current.current(),
                    outcome_unknown_import_replacements,
                ) else {
                    continue;
                };
                match judged {
                    JudgedCurrent::Absent => plan.add(Effect::Create(resource.clone())),
                    JudgedCurrent::CreateInFlight(pending) => {
                        if pending.id() == &resource.id {
                            plan.add_resume_create(resource.clone(), pending.started_at().clone());
                        } else {
                            plan.add_error(PlanError::new(
                                resource.id.clone(),
                                PlanErrorKind::ResumeCreateRoutingMismatch {
                                    persisted: pending.id().clone(),
                                },
                            ));
                        }
                    }
                    JudgedCurrent::Present(present) => {
                        let current_attributes = current.comparison_attributes();
                        let resolved_comparison =
                            comparison_provider.comparison_for(registry, &resource.id)?;
                        let owner_schema = resolved_comparison.owner_schema();
                        let validated_schema = owner_schema.schema();
                        let schema = validated_schema.as_schema();
                        let masked = comparison_desired.masked_comparison(
                            current_attributes,
                            saved,
                            Some(schema),
                        );
                        let result = PlanningComparison::with_references(
                            references,
                            &resource.id,
                            |context| {
                                diff_present_with_releases(
                                    comparison_desired,
                                    present,
                                    ExistingComparisonInputs {
                                        masked: &masked,
                                        current_attributes,
                                        saved,
                                        nested_write_only: saved_attrs
                                            .nested_write_only(&resource.id),
                                        prev_explicit: &prev_explicit_for_resource,
                                        schema: Some(schema),
                                        context,
                                        observations: &context.observation(),
                                    },
                                    validated_schema,
                                )
                            },
                        )?;
                        match result.diff {
                            PresentDiff::Update {
                                id,
                                from,
                                to,
                                changes,
                                ignored_readable_differences,
                            } => {
                                plan.record_ignored_readable_differences(
                                    id.clone(),
                                    ignored_readable_differences,
                                );
                                let to = *to;
                                let (changed_attributes, changed_create_only) =
                                    changes.into_parts();

                                if !resource.ignore_changes().is_empty()
                                    && let Err(error) = crate::provider::plan_update_patch(
                                        &changed_attributes,
                                        resource,
                                        &from,
                                        schema,
                                    )
                                    .map(|planned| planned.to_patch())
                                {
                                    plan.add_error(PlanError::new(id, error.into()));
                                    continue;
                                }

                                let identifier = present.identifier().clone();
                                if let Some(changed_create_only) = changed_create_only {
                                    let prevent_destroy_source = owner_schema
                                        .resolve_directives(&resource.directives)
                                        .prevent_destroy_source();
                                    if let Some(source) = prevent_destroy_source {
                                        plan.add_error(PlanError::prevent_destroy(
                                            id.clone(),
                                            PreventDestroyAction::Replace,
                                            source,
                                        ));
                                        continue;
                                    }
                                    let to = resource.replace_inner(to);
                                    match pending_replace_from_parts(
                                        from,
                                        identifier,
                                        to,
                                        resource.directives.clone(),
                                        changed_create_only,
                                        Vec::new(),
                                        registry,
                                    ) {
                                        Ok(pending) => {
                                            pending_replaces.insert(
                                                pending.replacement.target().resolved_id(),
                                                pending,
                                            );
                                        }
                                        Err(err) => plan.add_error(PlanError::new(id, err.into())),
                                    }
                                } else {
                                    plan.add(Effect::Update {
                                        from,
                                        identifier,
                                        to: resource.replace_inner(to),
                                        changed_attributes,
                                    });
                                    add_key_releases(&mut plan, &resource.id, result.releases);
                                }
                            }
                            PresentDiff::RejectedAttributeRemoval {
                                error,
                                ignored_readable_differences,
                            } => {
                                plan.record_ignored_readable_differences(
                                    resource.id.clone(),
                                    ignored_readable_differences,
                                );
                                plan.add_error(error.into());
                            }
                            PresentDiff::NoChange {
                                ignored_readable_differences,
                            } => {
                                plan.record_ignored_readable_differences(
                                    resource.id.clone(),
                                    ignored_readable_differences,
                                );
                                add_key_releases(&mut plan, &resource.id, result.releases);
                            }
                        }
                    }
                }
            }
            PlanningRow::Orphan { id, orphan } => {
                let (state, identifier) = match judge_current(
                    &mut plan,
                    orphan.current(),
                    outcome_unknown_import_replacements,
                ) {
                    Some(JudgedCurrent::Absent) | None => continue,
                    Some(JudgedCurrent::Present(present)) => {
                        (present.state(), present.identifier().clone())
                    }
                    Some(JudgedCurrent::CreateInFlight(pending)) => {
                        plan.add_error(PlanError::create_in_flight_orphan(pending));
                        continue;
                    }
                };
                let permit = match protections.deletion_permit(orphan, registry) {
                    Ok(permit) => permit,
                    Err(RowDeletionProtection::Declared(protection)) => {
                        plan.add_error(PlanError::new(
                            id.clone(),
                            PlanErrorKind::DeclaredPreventDestroy(protection),
                        ));
                        continue;
                    }
                    Err(RowDeletionProtection::Existing(source)) => {
                        plan.add_error(PlanError::prevent_destroy(
                            id.clone(),
                            PreventDestroyAction::DeleteRemovedFromConfiguration,
                            source,
                        ));
                        continue;
                    }
                };
                plan.add_delete(permit.orphan_delete(orphan, identifier, state.attributes.clone()));
            }
            PlanningRow::NoDeclarationYet { current } => {
                if let Some(JudgedCurrent::CreateInFlight(pending)) = judge_current(
                    &mut plan,
                    current.current(),
                    outcome_unknown_import_replacements,
                ) {
                    plan.add_error(PlanError::create_in_flight_orphan(pending));
                }
            }
        }
    }

    Ok(PlanBuild {
        plan,
        pending_replaces,
    })
}

/// Add apply-time ordering from consumer updates to deletes using each consumer's prior
/// dependencies.
///
/// The reference is absent from the new desired resource when a user removes it, so the desired
/// dependency graph cannot recover this edge. `Effect::Update::from` preserves prior value-ref
/// bindings, while `prior_directives` restores prior ordering-only `depends_on` bindings.
/// Value dependencies must remain in the desired dependencies; ordering-only edges may also
/// remain in the desired destroy closure through a wait. Removed dependencies give the inverse
/// edge needed by `Effect::Delete::blocked_by_updates`.
///
/// For current-generation deletes, a new inverse edge is skipped when the desired consumer still
/// depends on the delete binding.
/// The guard is required because:
///
/// 1. a delete-before-create replacement with a still-referencing consumer would otherwise form
///    `Update(consumer) -> Create(producer) -> Delete(producer) -> Update(consumer)`;
/// 2. a binding reused by a declaration that produces no effect can make the scheduler's
///    create-or-delete lookup choose the delete and close the same cycle; and
/// 3. still-referencing consumers of create-before-destroy replacements are already ordered by
///    the replacement machinery's `consumer_updates`.
///
/// Existing `blocked_by_updates` entries are preserved; this pass only adds missing inverse edges.
pub fn block_deletes_on_prior_consumer_updates(
    plan: &mut Plan,
    prior_directives: &HashMap<ResourceId, PersistedDirectives>,
    wait_bindings: &[ResolvedWaitBinding],
) {
    struct PriorConsumer {
        id: ResolvedResourceId,
        value_dependencies: crate::resource::StateDestroyDependencies,
        explicit_dependencies: crate::resource::PersistedDestroyDependencies,
        desired_dependencies: ResolvedDependencies,
        desired_closure: crate::resource::StateDestroyDependencies,
    }

    let consumers: Vec<_> = plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            Effect::Update { from, to, .. } => Some(PriorConsumer {
                id: to.resolved_id(),
                value_dependencies: from.dependency_bindings.clone().into_state(),
                explicit_dependencies: prior_directives
                    .get(&from.id)
                    .map(|directives| directives.depends_on.clone())
                    .unwrap_or_default(),
                desired_dependencies: to.all_dependencies().cloned().collect(),
                desired_closure: {
                    let mut closure = to.state_value_destroy_dependencies().clone();
                    closure.extend_projected(to.state_explicit_destroy_dependencies());
                    closure
                },
            }),
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => None,
        })
        .collect();

    let mut blocks = BTreeMap::new();
    for effect in plan.effects_mut() {
        let Effect::Delete {
            id,
            generation,
            binding: _,
            blocked_by_updates,
            ..
        } = effect
        else {
            continue;
        };
        for consumer in &consumers {
            if consumer.id == *id {
                continue;
            }
            let cause = match (
                consumer.value_dependencies.kind(id),
                consumer.explicit_dependencies.contains(id),
            ) {
                (kind, explicit) if !generation.is_current() && (kind.is_some() || explicit) => {
                    // Desired edges name the current generation.
                    Some(
                        if matches!(kind, Some(crate::resource::StateDependencyKind::Value)) {
                            PriorConsumerUpdateBlock::PriorValue
                        } else {
                            PriorConsumerUpdateBlock::DependencyRemoved
                        },
                    )
                }
                (Some(crate::resource::StateDependencyKind::OrderOnlyThroughWait), _)
                | (None, true)
                    if !consumer.desired_closure.contains(id) =>
                {
                    Some(PriorConsumerUpdateBlock::DependencyRemoved)
                }
                (Some(crate::resource::StateDependencyKind::Value), _)
                    if !consumer.desired_dependencies.contains(id) =>
                {
                    let waits = wait_bindings
                        .iter()
                        .filter(|wait| {
                            consumer.desired_closure.contains(id)
                                && consumer
                                    .desired_dependencies
                                    .contains(wait.id.as_resolved())
                                && wait.destroy_dependencies.contains(id)
                        })
                        .map(|wait| wait.binding.clone())
                        .collect::<BTreeSet<_>>();
                    Some(if waits.is_empty() {
                        PriorConsumerUpdateBlock::PriorValue
                    } else {
                        PriorConsumerUpdateBlock::PriorValueNowThroughWait { waits }
                    })
                }
                (Some(crate::resource::StateDependencyKind::NotRecorded), _)
                    if !consumer.desired_dependencies.contains(id) =>
                {
                    Some(if consumer.desired_closure.contains(id) {
                        PriorConsumerUpdateBlock::PriorNotRecorded
                    } else {
                        PriorConsumerUpdateBlock::DependencyRemoved
                    })
                }
                _ => None,
            };
            if let Some(cause) = cause {
                blocked_by_updates.insert(consumer.id.clone());
                blocks.insert((id.clone(), consumer.id.clone()), cause);
            }
        }
    }
    plan.prior_consumer_update_blocks.extend(blocks);
}

fn pending_replace_from_parts(
    from: Box<State>,
    identifier: crate::provider::AppliedIdentifier,
    to: ResolvedResource,
    directives: Directives,
    changed_create_only: ChangedCreateOnly,
    cascade_ref_hints: Vec<(String, String)>,
    registry: &SchemaRegistry,
) -> Result<ReplacementGroup, CreateBeforeDestroyError> {
    let old = DeferredReplaceDelete {
        generation: crate::effect::EffectGeneration::Current,
        id: ResolvedResourceId::new(from.id.clone()),
        identifier,
        directives,
        binding: to.binding.clone(),
        dependencies: from.dependency_bindings.clone(),
        explicit_dependencies: to.explicit_dependencies().clone(),
        blocked_by_updates: Default::default(),
        previous_attributes: from.attributes.clone(),
    };
    Ok(ReplacementGroup {
        replacement: resolve_replacement(
            ReplacementRequest::new(
                to,
                NonEmptyDeletes::try_new(vec![old]).expect("one old instance"),
            ),
            registry,
        )?,
        changed_create_only,
        cascade_ref_hints,
        consumer_updates: Default::default(),
    })
}

impl PlanBuild {
    #[allow(clippy::too_many_arguments)]
    fn lower_replacements(
        self,
        authored_managed: &[ResolvedResource],
        sources: &[CascadeSource],
        data_sources: &[ResolvedDataSource],
        apply_inputs: ApplyGraphInputs,
        current_states: HashMap<ResourceId, PlanInputCurrent>,
        wait_bindings: &[ResolvedWaitBinding],
        prior_directives: &HashMap<ResourceId, PersistedDirectives>,
    ) -> PendingWaitPlan {
        let readers = ReplacementReadView::new(
            authored_managed,
            sources,
            &self.pending_replaces,
            &current_states,
        );
        let Self {
            mut plan,
            pending_replaces,
        } = self;
        let mut pending_replaces: Vec<_> = pending_replaces.into_values().collect();
        pending_replaces.sort_by_key(|pending| pending.replacement.target().id.to_string());
        for mut pending in pending_replaces {
            pending.replacement.project_prior_explicit(prior_directives);
            plan.add_replacement(pending);
        }
        readers.apply_to_effects(&mut plan);
        block_deletes_on_prior_consumer_updates(&mut plan, prior_directives, wait_bindings);
        PendingWaitPlan {
            plan,
            wait_bindings: wait_bindings.to_vec(),
            apply_inputs,
            current_states,
            known_bindings: known_binding_names(authored_managed, data_sources),
        }
    }
}

/// Replacement effects with their owned, not-yet-lowered wait declarations.
///
/// There is no raw-plan accessor or conversion. Completing all remaining
/// effects and lowering waits is one consuming transition, shared by the direct
/// and cascading planning routes.
struct PendingWaitPlan {
    plan: Plan,
    wait_bindings: Vec<ResolvedWaitBinding>,
    apply_inputs: ApplyGraphInputs,
    current_states: HashMap<ResourceId, PlanInputCurrent>,
    known_bindings: HashMap<AbsoluteBindingAddress, ResolvedResourceId>,
}

#[cfg(test)]
impl PendingWaitPlan {
    /// Hand-built admission fixtures have no authored wait declarations.
    fn for_test(plan: Plan) -> Self {
        Self {
            plan,
            wait_bindings: Vec::new(),
            apply_inputs: ApplyGraphInputs::before_reads(),
            current_states: HashMap::new(),
            known_bindings: HashMap::new(),
        }
    }
}

impl PendingWaitPlan {
    fn finish(
        self,
        registry: &SchemaRegistry,
        provider: &dyn crate::provider::HostProvider,
        complete: impl FnOnce(&mut Plan),
    ) -> super::PlanComparisonResult<(Plan, ApplyGraphInputs)> {
        let Self {
            mut plan,
            wait_bindings,
            apply_inputs,
            current_states,
            known_bindings,
        } = self;
        complete(&mut plan);
        // Lower each `wait` declaration into an `Effect::Wait`.
        //
        // Target and explicit dependencies crossed the fallible address
        // resolution boundary before the differ.
        for wb in wait_bindings {
            let target = wb.target_id.clone();
            let target_id = target.id();
            let diagnostic_id = target_id.as_inner().clone();
            let wait_binding = wb.id.as_resolved().identity_str();

            // Once the managed target is known, resolve the full nested attribute
            // path. The same function drives validation (and therefore LSP
            // diagnostics), so resolution and wording cannot drift between those
            // entry points.
            let schema = registry.get(
                target_id.provider(),
                target_id.resource_type(),
                SchemaKind::Resource,
            );
            let until = match resolve_wait_predicate(
                &wb.until_predicate.root,
                &wb.until_predicate.attribute_segments,
                wb.until_predicate.rhs.clone(),
                schema.as_deref(),
            ) {
                Ok(until) => until,
                Err(error) => {
                    plan.add_error(PlanError::new(
                        diagnostic_id,
                        PlanErrorKind::WaitPredicateInvalid {
                            wait_binding: wait_binding.to_string(),
                            reason: error.to_string().into(),
                        },
                    ));
                    continue;
                }
            };
            let attr = until
                .watched_attrs()
                .into_iter()
                .next()
                .expect("Equals wait predicate must expose its attribute")
                .clone();
            // carina#3101: an unused wait gates nothing. Inspect the scheduler's
            // edges only after every ordinary and deferred effect exists.
            let gates_a_pending_change = plan.effects().iter().any(|effect| {
                effect.scheduler_id() != *wb.id.as_resolved()
                    && apply_inputs
                        .apply_edges(effect)
                        .wait_gating_edges()
                        .iter()
                        .any(|edge| edge.target() == wb.id.as_resolved())
            });
            let has_completed_reader = plan.effects().iter().any(|effect| {
                matches!(effect, Effect::Read { resource }
                    if !apply_inputs.read_runs_at_apply(&resource.id)
                        && resource.value_dependencies().contains(wb.id.as_resolved()))
            });
            if !gates_a_pending_change && !has_completed_reader {
                continue;
            }
            // The finished-plan read loop reclassifies completed readers and
            // replans before apply. This pass lowers only scheduled readers.
            let wait_has_work = match wait_has_work(&plan, &current_states, &wb, &until) {
                Ok(work) => work,
                Err(error) => {
                    plan.add_error(PlanError::new(
                        diagnostic_id,
                        PlanErrorKind::UnavailableSecret(error),
                    ));
                    continue;
                }
            };
            if !gates_a_pending_change {
                continue;
            }
            let schema_timeout = schema.and_then(|s| s.as_schema().default_wait_timeout);
            let schema_interval = schema.and_then(|s| s.as_schema().default_wait_interval);
            let timeout = wb
                .timeout_secs
                .map(std::time::Duration::from_secs)
                .or(schema_timeout)
                .unwrap_or(WAIT_DEFAULT_TIMEOUT);
            let interval = schema_interval.unwrap_or(WAIT_DEFAULT_INTERVAL);
            if !wait_has_work {
                let authority = super::SatisfiedWaitAuthority(());
                plan.record_satisfied_wait(
                    SatisfiedWait::from_cached_state(wb.id.clone(), &authority),
                    &authority,
                );
                continue;
            }
            let mut explicit_dependencies = wb.explicit_dependencies.clone();
            // Provider hints supplement user-authored ordering. They are additive
            // because `depends_on` is the user's source of truth and must never be
            // weakened by provider-derived knowledge.
            explicit_dependencies.extend(satisfier_augmentation(
                provider,
                target_id.as_inner(),
                &attr,
                &known_bindings,
            )?);

            plan.add(Effect::Wait {
                id: wb.id.as_resolved().clone(),
                target_id: target,
                until,
                until_surface: wb.until_raw.clone(),
                timeout,
                interval,
                explicit_dependencies,
            });
        }
        prepare_plan_replacements(&mut plan, registry);
        Ok((plan, apply_inputs))
    }
}

/// The shared work predicate for finished-plan read deferral and wait lowering
/// (#3358 / #4706 / #4708). Missing state, a pending remote mutation of the
/// target or an explicit dependency, or an unsatisfied cached predicate requires
/// work. Secret evaluation failures remain typed.
pub fn wait_has_work(
    plan: &Plan,
    current_states: &HashMap<ResourceId, PlanInputCurrent>,
    wait: &ResolvedWaitBinding,
    until: &WaitPredicate,
) -> Result<bool, crate::resource::UnavailableSecretError> {
    let target_id = wait.target_id.id();
    let cached_state = current_states
        .get(target_id.as_inner())
        .and_then(|current| match current.current() {
            Current::Absent(_absent) => None,
            Current::Present(present) => Some(present.state()),
            Current::CreateInFlight(_pending) => None,
            Current::CreateOutcomeUnknown(_unknown) => None,
            Current::MissingIdentifier(unidentified) => Some(unidentified.state()),
        });
    let cached_inputs = cached_state
        .map(|state| crate::wait::evaluation_inputs(until, &state.attributes))
        .transpose()?;
    Ok(cached_inputs
        .as_ref()
        .map(|inputs| {
            let prerequisites_may_change = plan.effects().iter().any(|effect| {
                effect.can_change_remote_attributes()
                    && (effect.resource_id() == target_id.as_inner()
                        || wait.explicit_dependencies.contains(&effect.scheduler_id()))
            });
            let target_needs_wait = !until.evaluate(inputs);
            prerequisites_may_change || target_needs_wait
        })
        .unwrap_or(true))
}

fn known_binding_names(
    managed: &[ResolvedResource],
    data_sources: &[ResolvedDataSource],
) -> HashMap<AbsoluteBindingAddress, ResolvedResourceId> {
    managed
        .iter()
        .filter_map(|resource| {
            resource
                .binding
                .clone()
                .map(|binding| (binding, resource.resolved_id()))
        })
        .chain(data_sources.iter().filter_map(|resource| {
            resource
                .binding
                .clone()
                .map(|binding| (binding, ResolvedResourceId::new(resource.id.clone())))
        }))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn cascade_dependent_updates(
    plan: &mut Plan,
    pending_replaces: &mut HashMap<ResolvedResourceId, ReplacementGroup>,
    managed: &[ResolvedResource],
    dependents: &CascadeDependents<'_>,
    current_states: &HashMap<ResourceId, PlanInputCurrent>,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
    registry: &SchemaRegistry,
    comparison_provider: &ProviderRouter,
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
    references: &crate::references::ResolvedReferences,
) -> super::PlanComparisonResult<()> {
    let errors_before_cascade = plan.errors().len();
    loop {
        if pending_replaces.is_empty() {
            return Ok(());
        }

        let promoted = promote_pending_replaces_for_dependents(
            plan,
            pending_replaces,
            managed,
            // Deferred children have no concrete desired identities here.
            // Their prior rows are orphan deletes grouped into DeferredReplace
            // by this planner, which replaces them at materialization, including
            // template attributes with create-only producer references.
            dependents.managed,
            current_states,
            prev_explicit,
            registry,
            comparison_provider,
            outcome_unknown_import_replacements,
            references,
        )?;

        if !promoted {
            break;
        }
    }

    // Settle cascade replacements and their protection errors before order
    // admission. Admission preserves targets, so it cannot change this closure.
    if plan.errors().len() == errors_before_cascade {
        let _ = promote_referenced_replaces_to_cbd(
            plan,
            pending_replaces,
            dependents,
            current_states,
            registry,
        );
    }
    Ok(())
}

fn promote_referenced_replaces_to_cbd(
    plan: &mut Plan,
    pending_replaces: &mut HashMap<ResolvedResourceId, ReplacementGroup>,
    dependents: &CascadeDependents<'_>,
    current_states: &HashMap<ResourceId, PlanInputCurrent>,
    registry: &SchemaRegistry,
) -> std::ops::ControlFlow<()> {
    let mut outcome = std::ops::ControlFlow::Continue(());
    let mut promote: BTreeMap<ResolvedResourceId, BTreeSet<Dependent>> = BTreeMap::new();
    let read_dependencies = plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            Effect::Read { resource }
                if dependents.apply_time_reads.read_runs_at_apply(&resource.id) =>
            {
                Some((
                    ResolvedResourceId::new(resource.id.clone()),
                    resource
                        .all_dependencies()
                        .cloned()
                        .collect::<ResolvedDependencies>(),
                ))
            }
            _ => None,
        })
        .collect::<HashMap<_, _>>();

    let managed_dependencies = dependents.managed().map(|resource| {
        let masked = current_states
            .get(&resource.id)
            .filter(|current| {
                matches!(current.current(), Current::Present(_))
                    && !pending_replaces.contains_key(&resource.resolved_id())
                    && !plan.effects().iter().any(|effect| {
                        matches!(effect, Effect::Create(created) | Effect::ResumeCreate { resource: created, .. }
                            if created.id == resource.id)
                    })
            })
            .map(|current| {
                let schema = registry
                    .get(
                        &resource.id.provider,
                        &resource.id.resource_type,
                        SchemaKind::Resource,
                    )
                    .map(|schema| schema.schema().as_schema());
                PlanInputDesired::with_resource_schema(resource, schema)
                    .masked_comparison(current.comparison_attributes(), None, schema)
            });
        (
            Dependent::new(resource.resolved_id()),
            resource
                .all_dependencies()
                .filter(|dependency| {
                    let Some(masked) = &masked else {
                        return true;
                    };
                    if resource.explicit_dependencies().contains(dependency) {
                        return true;
                    }
                    if resource.referencing_attributes(dependency).next().is_none() {
                        return true;
                    }
                    let binding = dependents
                        .managed()
                        .find(|producer| producer.resolved_id() == **dependency)
                        .and_then(|producer| producer.binding.as_ref());
                    cascade_ref_attrs(resource, dependency, masked)
                        .iter()
                        .any(|reference| {
                            let Some(original) = resource.get_attr(&reference.attribute) else {
                                return true;
                            };
                            let roots = original.root_bindings();
                            if roots.is_empty() {
                                return true;
                            }
                            let Some(value) = masked.desired().get(&reference.attribute) else {
                                return false;
                            };
                            let remaining = value.root_bindings();
                            // Folded or indirect provenance remains conservative.
                            match binding.filter(|binding| roots.contains(*binding)) {
                                Some(binding) => remaining.contains(binding),
                                None => !remaining.is_empty(),
                            }
                        })
                })
                .cloned()
                .collect::<ResolvedDependencies>(),
        )
    });
    let deferred_dependencies = dependents.deferred.0.iter().map(|compiled| {
        (
            Dependent::new(compiled.template.deferred_effect_id().clone()),
            compiled.dependencies.dependencies(),
        )
    });
    for (dependent, dependencies) in managed_dependencies.chain(deferred_dependencies) {
        // Follow only reads whose outcomes are deferred in this plan. Their
        // inputs may already be folded literals, so refs alone cannot tell us
        // whether a read runs at apply. The same closure serves both consumers.
        let mut remaining = dependencies.into_iter().collect::<Vec<_>>();
        let mut visited = HashSet::new();
        while let Some(dependency) = remaining.pop() {
            if !visited.insert(dependency.clone()) {
                continue;
            }
            if let Some(inputs) = read_dependencies.get(&dependency) {
                remaining.extend(inputs.iter().cloned());
            }
            let Some(pending) = pending_replaces.get(&dependency) else {
                continue;
            };
            if pending.replacement.is_create_first()
                || dependent == Dependent::new(pending.replacement.target().resolved_id())
            {
                continue;
            }
            promote
                .entry(dependency)
                .or_default()
                .insert(dependent.clone());
        }
    }

    for (identity, dependents) in promote {
        let dependents = Dependents::try_from(dependents).expect("every promotion has a dependent");
        let result = pending_replaces.get_mut(&identity).map(|pending| {
            mark_pending_create_before_destroy(pending, registry, dependents.clone())
        });
        if let Some(Err(err)) = result
            && let Some(pending) = pending_replaces.get(&identity)
        {
            outcome = std::ops::ControlFlow::Break(());
            // Retain the rejected endpoints so final admission can also diagnose
            // prior-value consumers that now read this producer through a wait.
            plan.add_error(PlanError::new(
                pending.replacement.target().id.clone(),
                PlanErrorKind::CreateBeforeDestroyRequiredByDependent {
                    dependents,
                    cause: err,
                },
            ));
        }
    }
    outcome
}

fn mark_pending_create_before_destroy(
    pending: &mut ReplacementGroup,
    registry: &SchemaRegistry,
    dependents: Dependents,
) -> Result<(), CreateBeforeDestroyError> {
    if pending.replacement.is_create_first() {
        return Ok(());
    }
    let request = pending
        .replacement
        .clone()
        .into_request()
        .require_create_first(dependents);
    pending.replacement = resolve_replacement(request, registry)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn promote_pending_replaces_for_dependents(
    plan: &mut Plan,
    pending_replaces: &mut HashMap<ResolvedResourceId, ReplacementGroup>,
    managed: &[ResolvedResource],
    unresolved_managed: &[CascadeSource],
    current_states: &HashMap<ResourceId, PlanInputCurrent>,
    prev_explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
    registry: &SchemaRegistry,
    comparison_provider: &ProviderRouter,
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
    references: &crate::references::ResolvedReferences,
) -> super::PlanComparisonResult<bool> {
    let mut promoted = false;
    let mut readers = ReplacementReadView::new(
        managed,
        unresolved_managed,
        pending_replaces,
        current_states,
    );

    for source in unresolved_managed {
        let reader = readers.reader(source);
        let resource = reader.resource();
        let consumer_identity = resource.resolved_id();
        for dependency in resource.value_dependencies().iter() {
            if !pending_replaces.contains_key(dependency) {
                continue;
            }
            let replaced_identity = dependency.clone();
            if consumer_identity == replaced_identity {
                continue;
            }

            let Some(current) = current_states.get(&resource.id) else {
                continue;
            };
            let Current::Present(_) = current.current() else {
                continue;
            };
            let resolved_comparison = comparison_provider.comparison_for(registry, &resource.id)?;
            let owner_schema = resolved_comparison.owner_schema();
            let schema = owner_schema.schema().as_schema();
            let desired = PlanInputDesired::with_resource_schema(resource, Some(schema));
            let masked =
                desired.masked_comparison(current.comparison_attributes(), None, Some(schema));
            let (ref_attrs, create_only_refs) = crate::differ::PlanningComparison::with_references(
                references,
                &resource.id,
                |context| {
                    let views = super::comparison::project_authored_attribute_views(
                        &masked,
                        &PriorAuthoring::from_plan(prev_explicit, &resource.id),
                        Some(schema),
                        context,
                    );
                    let projected_context = context.with_left_origins(&views.current_origins);
                    let ref_attrs = cascade_ref_attrs(resource, dependency, &masked)
                        .into_iter()
                        .filter(|reference| {
                            if reader.prefix_is_unchanged(&reference.attribute) {
                                return false;
                            }
                            match (
                                views.current().get(&reference.attribute),
                                views.desired().get(&reference.attribute),
                            ) {
                                (Some(current), Some(desired)) => !planned_values_equal(
                                    current,
                                    desired,
                                    schema
                                        .attributes()
                                        .get(&reference.attribute)
                                        .map(|attribute| attribute.attr_type()),
                                    schema.defs(),
                                    &projected_context.at_path(&reference.attribute),
                                ),
                                _ => true,
                            }
                        })
                        .collect::<Vec<_>>();
                    let names = ref_attrs
                        .iter()
                        .map(|reference| reference.attribute.clone())
                        .collect::<Vec<_>>();
                    let create_only = find_changed_create_only(
                        &names,
                        desired.authored(),
                        &views,
                        schema,
                        context,
                    );
                    (ref_attrs, create_only)
                },
            )?;
            if ref_attrs.is_empty() {
                continue;
            }
            let ref_attr_names = ref_attrs
                .iter()
                .map(|reference| reference.attribute.clone())
                .collect::<Vec<_>>();

            if let Some(changed_create_only) = ChangedCreateOnly::new(create_only_refs) {
                let ref_hints: Vec<(String, String)> = ref_attrs
                    .into_iter()
                    .filter(|ref_attr| changed_create_only.contains(&ref_attr.attribute))
                    .map(|ref_attr| (ref_attr.attribute, ref_attr.hint))
                    .collect();

                if pending_replaces.contains_key(&consumer_identity) {
                    merge_pending_create_only(
                        pending_replaces.get_mut(&consumer_identity).unwrap(),
                        changed_create_only,
                        ref_hints,
                    );
                } else {
                    let prevent_destroy_source = owner_schema
                        .resolve_directives(&resource.directives)
                        .prevent_destroy_source();
                    if let Some(source) = prevent_destroy_source {
                        plan.add_error(PlanError::prevent_destroy(
                            resource.id.clone(),
                            PreventDestroyAction::CascadeReplace,
                            source,
                        ));
                        continue;
                    }
                    if let Some(pending) = promote_resource_to_pending_replace(
                        plan,
                        resource,
                        changed_create_only,
                        ref_hints,
                        current_states,
                        registry,
                        outcome_unknown_import_replacements,
                    ) {
                        pending_replaces.insert(consumer_identity.clone(), pending);
                        promoted = true;
                        readers = ReplacementReadView::new(
                            managed,
                            unresolved_managed,
                            pending_replaces,
                            current_states,
                        );
                    } else {
                        continue;
                    }
                }

                if let Some(replaced) = pending_replaces.get_mut(&replaced_identity) {
                    replaced.consumer_updates.insert(consumer_identity.clone());
                }
            } else if !pending_replaces.contains_key(&consumer_identity)
                && ensure_consumer_update(
                    plan,
                    &reader,
                    &ref_attr_names,
                    current_states,
                    outcome_unknown_import_replacements,
                )
                && let Some(replaced) = pending_replaces.get_mut(&replaced_identity)
            {
                replaced.consumer_updates.insert(consumer_identity.clone());
            }
        }
    }

    Ok(promoted)
}

fn merge_pending_create_only(
    pending: &mut ReplacementGroup,
    attrs: ChangedCreateOnly,
    ref_hints: Vec<(String, String)>,
) {
    for attr in attrs.iter() {
        if !pending.changed_create_only.contains(attr) {
            pending.changed_create_only.push(attr.to_string());
        }
    }
    for hint in ref_hints {
        if !pending.cascade_ref_hints.contains(&hint) {
            pending.cascade_ref_hints.push(hint);
        }
    }
}

fn promote_resource_to_pending_replace(
    plan: &mut Plan,
    resource: &ResolvedResource,
    changed_create_only: ChangedCreateOnly,
    ref_hints: Vec<(String, String)>,
    current_states: &HashMap<ResourceId, PlanInputCurrent>,
    registry: &SchemaRegistry,
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
) -> Option<ReplacementGroup> {
    let (from, identifier) = if let Some(update) = take_update_from_plan(plan, &resource.id) {
        update
    } else {
        match judge_current(
            plan,
            current_states.get(&resource.id)?.current(),
            outcome_unknown_import_replacements,
        )? {
            JudgedCurrent::Present(present) => (
                Box::new(present.state().clone()),
                present.identifier().clone(),
            ),
            JudgedCurrent::Absent | JudgedCurrent::CreateInFlight(_) => return None,
        }
    };

    match pending_replace_from_parts(
        from,
        identifier,
        resource.clone(),
        resource.directives.clone(),
        changed_create_only,
        ref_hints,
        registry,
    ) {
        Ok(pending) => Some(pending),
        Err(err) => {
            plan.add_error(PlanError::new(resource.id.clone(), err.into()));
            None
        }
    }
}

fn take_update_from_plan(
    plan: &mut Plan,
    resource_id: &ResourceId,
) -> Option<(Box<State>, crate::provider::AppliedIdentifier)> {
    let index = plan
        .effects()
        .iter()
        .position(|effect| matches!(effect, Effect::Update { to, .. } if to.id == *resource_id))?;
    let effect = plan.effects_mut().remove(index);
    let Effect::Update {
        from, identifier, ..
    } = effect
    else {
        unreachable!("index selected by the Update variant")
    };
    Some((from, identifier))
}

fn ensure_consumer_update(
    plan: &mut Plan,
    reader: &PlannedReader,
    changed_attributes: &[String],
    current_states: &HashMap<ResourceId, PlanInputCurrent>,
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
) -> bool {
    let resource = reader.resource();
    if let Some(effect) = plan
        .effects_mut()
        .iter_mut()
        .find(|effect| matches!(effect, Effect::Update { to, .. } if to.id == resource.id))
    {
        if let Effect::Update {
            to,
            changed_attributes: existing,
            ..
        } = effect
        {
            *to = resource.clone();
            for attr in changed_attributes {
                if !existing.contains(attr) {
                    existing.push(attr.clone());
                }
            }
        }
        return true;
    }

    if plan
        .effects()
        .iter()
        .any(|effect| effect.resource_id() == &resource.id)
    {
        return false;
    }

    let Some(current) = current_states.get(&resource.id) else {
        return false;
    };
    let Some(JudgedCurrent::Present(present)) =
        judge_current(plan, current.current(), outcome_unknown_import_replacements)
    else {
        return false;
    };
    let (from, identifier) = (present.state().clone(), present.identifier().clone());

    plan.add(Effect::Update {
        from: Box::new(from),
        identifier,
        to: resource.clone(),
        changed_attributes: changed_attributes.to_vec(),
    });
    true
}

fn add_outcome_unknown_error(
    plan: &mut Plan,
    unknown: &UnknownCreateOutcome,
    outcome_unknown_import_replacements: &HashSet<OutcomeUnknownImportReplacement>,
) {
    if !outcome_unknown_import_replacements
        .iter()
        .any(|replacement| replacement.resource_id() == unknown.id())
    {
        plan.add_error(PlanError::create_outcome_unknown(unknown));
    }
}

#[cfg(test)]
mod typed_current_identifier_tests {
    use super::*;

    fn current_with_authoritative_identifier(
        resource: &Resource,
    ) -> HashMap<ResourceId, PlanInputCurrent> {
        let state = State::existing(resource.id.clone(), HashMap::new());
        let identifier = crate::provider::fixture_applied_identifier("typed-provider-id");
        crate::resource::into_plan_input_current_map(
            HashMap::from([(
                resource.id.clone(),
                crate::resource::fixture_present_current(state, identifier),
            )]),
            &SchemaRegistry::new(),
            std::slice::from_ref(resource),
        )
    }

    #[test]
    fn ensure_consumer_update_uses_identifier_carried_by_present_current() {
        let resource = Resource::with_provider("mock", "test.Resource", "consumer", None);
        let resolved = ResolvedResource::new(resource.clone().with_dependency_phase(()));
        let current = current_with_authoritative_identifier(&resource);
        let mut plan = Plan::new();

        let managed = [resolved.clone()];
        let sources = CascadeSource::from_resolved_provenance(&managed);
        let replacements = HashMap::new();
        let readers = ReplacementReadView::new(&managed, &sources, &replacements, &current);
        let reader = readers.reader(&sources[0]);
        assert!(ensure_consumer_update(
            &mut plan,
            &reader,
            &["input".to_string()],
            &current,
            &HashSet::new(),
        ));
        let [
            Effect::Update {
                from,
                identifier,
                to,
                changed_attributes,
            },
        ] = plan.effects()
        else {
            panic!("expected one Update effect, got: {:?}", plan.effects());
        };
        assert_eq!(from.id, resource.id);
        assert_eq!(identifier.as_str(), "typed-provider-id");
        assert_eq!(to.id, resource.id);
        assert_eq!(changed_attributes, &["input".to_string()]);
    }

    #[test]
    fn pending_replace_promotion_uses_identifier_carried_by_present_current() {
        let resource = Resource::with_provider("mock", "test.Resource", "consumer", None);
        let resolved = ResolvedResource::new(resource.clone().with_dependency_phase(()));
        let current = current_with_authoritative_identifier(&resource);
        let mut plan = Plan::new();

        let pending = promote_resource_to_pending_replace(
            &mut plan,
            &resolved,
            ChangedCreateOnly::new(vec!["input".to_string()]).expect("non-empty change set"),
            Vec::new(),
            &current,
            &SchemaRegistry::new(),
            &HashSet::new(),
        )
        .expect("present current state can be promoted");

        assert_eq!(
            pending.replacement.old_instances()[0].identifier.as_str(),
            "typed-provider-id"
        );
    }
}

#[cfg(test)]
mod review3_tests {
    use super::*;

    #[test]
    fn review3_cascade_reference_hints_render_scope() {
        let reference = Value::root_resource_ref("private_source", "token", vec!["field".into()]);
        let secret = Value::Deferred(crate::resource::DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(reference.clone()),
        ));
        let source = Resource::new("test", "source").with_absolute_binding(
            crate::resource::absolute_binding_address_for_test("private_source"),
        );
        let dependency = ResolvedResourceId::new(source.id.clone());
        let graph =
            crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&[source]).unwrap();
        for (value, expected) in [(reference, "private_source.token"), (secret, "(secret)")] {
            let consumer = Resource::new("test", "consumer").with_attribute("input", value);
            let resource = graph
                .resolve_resource(consumer, &SchemaRegistry::new())
                .unwrap();
            let desired = PlanInputDesired::with_resource_schema(&resource, None);
            let masked = desired.masked_comparison(
                &crate::resource::CanonicalComparisonAttributes::default(),
                None,
                None,
            );
            let attrs = cascade_ref_attrs(&resource, &dependency, &masked);
            assert_eq!(attrs.len(), 1);
            assert_eq!(attrs[0].attribute, "input");
            assert_eq!(attrs[0].hint, expected);
        }
    }
}

#[cfg(test)]
mod review_fix_tests {
    use super::*;

    #[test]
    fn fix1_unrelated_input_rule_error_does_not_suppress_cascade_e1() {
        use super::super::cascade_tests::{
            base_schemas, standard_states, subnet_resources, vpc_resources,
        };
        let schemas = base_schemas(false);
        let (mut managed_vpc, mut unresolved_vpc) = vpc_resources(false);
        managed_vpc.prefixes.clear();
        unresolved_vpc.prefixes.clear();
        let producer_id = managed_vpc.id.clone();
        let (managed_subnet, unresolved_subnet) = subnet_resources(false, false);
        let managed =
            ResolvedResource::collect_resolved(vec![managed_vpc, managed_subnet]).unwrap();
        let unresolved =
            ResolvedResource::collect_resolved(vec![unresolved_vpc, unresolved_subnet]).unwrap();
        let (schemas, provider) = crate::provider::comparison_fixture_for_test(
            &schemas,
            managed.iter().map(|resource| &resource.id),
        );
        let current = crate::resource::into_plan_input_current_map_from_states(
            standard_states(),
            &schemas,
            &[],
        );
        let desired = crate::resource::plan_input_desired_resources(&managed, &schemas);
        let references = crate::references::prepare_empty_for_tests();
        let mut build = create_plan_parts(
            &desired,
            &ResolvedDeferredCreateTargets::default(),
            &[],
            &provider,
            &current,
            &schemas,
            &crate::provider::RawSavedAttrs::default().lift(&schemas),
            &HashMap::new(),
            &super::super::Orphans::new(),
            &HashSet::new(),
            &OtherInstanceMatches::empty(),
            &references,
        )
        .unwrap();
        let unrelated = PlanError::new(
            ResourceId::with_identity("Invalid", "x"),
            PlanErrorKind::InputRule {
                path: "name".into(),
                code: "test.name.length".into(),
                reason: "name is too long".into(),
                context: crate::input_rules::InputWriteContext::Create,
            },
        );
        build.plan.add_error(unrelated.clone());
        cascade_dependent_updates(
            &mut build.plan,
            &mut build.pending_replaces,
            &managed,
            &CascadeDependents::new(
                &crate::differ::CascadeSource::from_resolved_provenance(&unresolved),
                ResolvedDeferredCreateTargets::default(),
                &crate::data_source_value::DataSourceValues::empty(),
            ),
            &current,
            &HashMap::new(),
            &schemas,
            &provider,
            &HashSet::new(),
            &references,
        )
        .unwrap();
        assert_eq!(build.plan.errors().first(), Some(&unrelated));
        assert_eq!(
            build.plan.errors().len(),
            2,
            "the cascade must report E1 alongside X's input error: {:?}",
            build.plan.errors()
        );
        assert!(
            matches!(&build.plan.errors()[1], PlanError { resource_id, kind: PlanErrorKind::CreateBeforeDestroyRequiredByDependent { cause: CreateBeforeDestroyError::UnchangedUniqueName(_), .. } } if resource_id == &producer_id)
        );
    }
}
