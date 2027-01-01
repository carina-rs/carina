//! The mandatory boundary between execution plans and human-facing plan output.
//!
//! Execution and persistence retain every read. Display consumers receive only
//! pending actions and a separate collection of protected completed observations.

mod action;
pub use action::{DeferredRead, PlanAction};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Index;
use std::sync::Arc;

use crate::data_source_value::{ExecutableDataSourceValue, ExecutableDataSourceValues};
use crate::detail_rows::{DetailLevel, DetailRow, HistoricalDisplayAttributes};
use crate::effect::DeferredChildOp;
use crate::input_rules::InputCheckedPlan;
use crate::plan::{AdmittedPlan, Plan, PlanSummary, ReplaceDisplayInfo};
use crate::provider::{HostError, HostResult};
use crate::resource::{
    Current, ModuleSource, NoPlaceholder, PlanValueKind, ResolvedDataSource, ResourceId,
};

/// A completed read's final inputs and protected provider results. Neither its
/// raw state nor its input values can be extracted by a frontend.
#[derive(Debug, Clone)]
pub struct PlanRead<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    index: usize,
    source: ResolvedDataSource<S, V>,
    observation: crate::value::ProtectedObservation,
}

impl<S, V: PlanValueKind> PlanRead<S, V> {
    pub fn id(&self) -> &ResourceId {
        &self.source.id
    }
    pub fn index(&self) -> usize {
        self.index
    }
    pub fn detail_rows(&self, detail: DetailLevel) -> Vec<DetailRow> {
        crate::detail_rows::completed_read_rows(&self.source.attributes, &self.observation, detail)
    }
    pub fn rendered_attributes(&self) -> Vec<(String, crate::value::RenderedValue)> {
        self.detail_rows(DetailLevel::Full)
            .into_iter()
            .map(|row| match row {
                DetailRow::Attribute { key, value, .. } => (key, value),
                DetailRow::PrettyAttribute { key, value } => {
                    (key, crate::value::render_value(value.value()))
                }
                DetailRow::MapExpanded { key, entries } => {
                    let value = crate::resource::SnapshotValue::Concrete(
                        crate::resource::ConcreteValue::Map(
                            entries
                                .into_iter()
                                .map(|entry| {
                                    (entry.key.raw().to_owned(), entry.value.value().clone())
                                })
                                .collect(),
                        ),
                    );
                    (key, crate::value::render_value(&value))
                }
                _ => unreachable!("completed reads contain only attribute rows"),
            })
            .collect()
    }
}

/// Indexed action storage. Keys are original execution-effect indices, so
/// replacement metadata and pending-input rows are never renumbered.
#[derive(Debug, Clone)]
pub struct PlanActions<S = ModuleSource, V: PlanValueKind = NoPlaceholder>(
    BTreeMap<usize, PlanAction<S, V>>,
);

impl<S, V: PlanValueKind> PlanActions<S, V> {
    pub fn iter(&self) -> impl Iterator<Item = &PlanAction<S, V>> {
        self.0.values()
    }
    pub fn indexed(&self) -> impl Iterator<Item = (usize, &PlanAction<S, V>)> {
        self.0.iter().map(|(index, action)| (*index, action))
    }
    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.keys().copied()
    }
    pub fn get(&self, index: usize) -> Option<&PlanAction<S, V>> {
        self.0.get(&index)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl<S, V: PlanValueKind> Index<usize> for PlanActions<S, V> {
    type Output = PlanAction<S, V>;
    fn index(&self, index: usize) -> &Self::Output {
        &self.0[&index]
    }
}

/// Shared display indices for payload takeovers, after all execution effects
/// (including completed-read gaps).
pub(crate) struct DeferredChildDisplayOps<'a, V: PlanValueKind> {
    operations: BTreeMap<usize, &'a DeferredChildOp<V>>,
    effect_index_bound: usize,
}

impl<'a, V: PlanValueKind> DeferredChildDisplayOps<'a, V> {
    pub(crate) fn indexed(&self) -> impl Iterator<Item = (usize, &'a DeferredChildOp<V>)> + '_ {
        self.operations
            .iter()
            .map(|(index, operation)| (*index, *operation))
    }

    pub(crate) fn get(&self, index: usize) -> Option<&'a DeferredChildOp<V>> {
        self.operations.get(&index).copied()
    }

    pub(crate) fn takeover_count(&self) -> usize {
        self.operations.len()
    }

    pub(crate) fn index_bound(&self) -> usize {
        self.effect_index_bound + self.takeover_count()
    }
}

#[derive(Default)]
struct ActionCounts {
    deferred_reads: usize,
    resume_creates: usize,
}

/// An immutable display owner. It has no `Deref<Plan>`, raw-effect getter, or
/// serialization implementation. Its classification cannot change after apply
/// merges successful deferred reads back into the execution outcomes.
///
/// A raw plan cannot provide display counts:
///
/// ```compile_fail,E0624
/// use carina_core::plan::Plan;
/// fn counts(plan: &Plan) { let _ = plan.summary(); }
/// ```
///
/// Nor can a display owner be used to recover a raw plan:
///
/// ```compile_fail,E0308
/// use carina_core::{classified_plan::ClassifiedPlan, plan::Plan};
/// fn raw(plan: &ClassifiedPlan) -> &Plan { plan }
/// ```
#[derive(Clone)]
pub struct ClassifiedPlan<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    execution: Arc<AdmittedPlan<S, V>>,
    apply_inputs: crate::effect::deps::ApplyGraphInputs,
    plan: Plan<S, V>,
    actions: PlanActions<S, V>,
    reads: Vec<PlanRead<S, V>>,
    historical: HistoricalDisplayAttributes,
    pending_rows: BTreeMap<usize, Vec<DetailRow>>,
    kept_objects: Vec<crate::live_readers::KeptObject>,
}

impl<S, V: PlanValueKind> std::fmt::Debug for ClassifiedPlan<S, V> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClassifiedPlan")
            .field("actions", &self.actions.len())
            .field("completed_reads", &self.reads.len())
            .finish()
    }
}

impl<S: Clone, V: PlanValueKind> ClassifiedPlan<S, V> {
    pub fn new(
        plan: &AdmittedPlan<S, V>,
        values: &ExecutableDataSourceValues<S>,
        historical: &HistoricalDisplayAttributes,
    ) -> HostResult<Self> {
        let mut outcomes = HashMap::new();
        for (source, value) in values.entries() {
            if outcomes.insert(&source.id, value).is_some() {
                return Err(HostError::invalid_input("duplicate data-source outcome"));
            }
            match value {
                ExecutableDataSourceValue::Read(state) => {
                    if state.id != source.id {
                        return Err(HostError::invalid_input(
                            "data-source outcome identity mismatch",
                        ));
                    }
                }
                ExecutableDataSourceValue::DeferredToApply(_inputs) => {}
            }
        }
        let protected = historical.protected_plan(plan);
        let mut actions = BTreeMap::new();
        let mut reads = Vec::new();
        let mut seen = HashSet::new();
        for (index, effect) in protected.effects().iter().cloned().enumerate() {
            match PlanAction::project(effect) {
                action::Projection::Action(action) => {
                    actions.insert(index, *action);
                }
                action::Projection::Read(source) => {
                    let source = *source;
                    if !seen.insert(source.id.clone()) {
                        return Err(HostError::invalid_input(
                            "duplicate data-source read effect",
                        ));
                    }
                    outcomes.remove(&source.id).ok_or_else(|| {
                        HostError::invalid_input("read effect has no data-source outcome")
                    })?;
                    if values.apply_graph_inputs().read_runs_at_apply(&source.id) {
                        actions.insert(
                            index,
                            PlanAction::DeferredRead {
                                resource: DeferredRead::new(source),
                            },
                        );
                    } else {
                        let observation = historical
                            .read(&source.id)
                            .ok_or_else(|| {
                                HostError::invalid_input(
                                    "completed read has no protected observation",
                                )
                            })?
                            .clone();
                        reads.push(PlanRead {
                            index,
                            source,
                            observation,
                        });
                    }
                }
            }
        }
        if !outcomes.is_empty() {
            return Err(HostError::invalid_input(
                "data-source outcome has no read effect",
            ));
        }
        Ok(Self {
            execution: Arc::new(plan.clone()),
            apply_inputs: values.apply_graph_inputs().clone(),
            plan: protected,
            actions: PlanActions(actions),
            reads,
            historical: historical.clone(),
            pending_rows: BTreeMap::new(),
            kept_objects: Vec::new(),
        })
    }

    /// Expand payload takeovers only for display, preserving execution indices
    /// and leaving completed reads outside the action collection.
    pub(crate) fn display_actions(
        &self,
        deferred_child_ops: &DeferredChildDisplayOps<'_, V>,
    ) -> PlanActions<S, V> {
        let mut actions = self.actions.0.clone();
        for (index, operation) in deferred_child_ops.indexed() {
            let action::Projection::Action(action) =
                PlanAction::project(operation.display_effect())
            else {
                unreachable!("deferred child takeovers are actions");
            };
            actions.insert(index, *action);
        }
        PlanActions(actions)
    }

    /// Protected historical products can be replaced without reclassifying
    /// timing. This is used by saved display and existing fixture history.
    pub(crate) fn with_history(&self, historical: &HistoricalDisplayAttributes) -> Self {
        let mut result = self.clone();
        result.plan = historical.protected_plan(&result.plan);
        result.actions = PlanActions(
            self.actions
                .indices()
                .map(|index| {
                    let action = match PlanAction::project(result.plan.effects()[index].clone()) {
                        action::Projection::Action(action) => *action,
                        action::Projection::Read(resource) => PlanAction::DeferredRead {
                            resource: DeferredRead::new(*resource),
                        },
                    };
                    (index, action)
                })
                .collect(),
        );
        result.historical = historical.clone();
        result
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test_plan(plan: &Plan<S, V>) -> Self {
        let mut schemas = crate::schema::SchemaRegistry::new();
        for effect in plan.effects() {
            let id = effect.resource_id();
            schemas.insert(
                &id.provider,
                crate::schema::ResourceSchema::new(&id.resource_type)
                    .with_coexisting_replacement()
                    .validate()
                    .expect("synthetic display schema"),
            );
        }
        let admitted = plan
            .clone()
            .admit(&schemas)
            .expect("synthetic display fixture admission");
        Self::synthetic(plan, Arc::new(admitted))
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test_admitted(plan: &AdmittedPlan<S, V>) -> Self {
        Self::synthetic(plan, Arc::new(plan.clone()))
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn synthetic(plan: &Plan<S, V>, execution: Arc<AdmittedPlan<S, V>>) -> Self {
        // Hand-built display fixtures explicitly model synthetic reads as
        // pending work. Real fixture planning retains its actual total outcomes.
        let actions = plan
            .effects()
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, effect)| {
                let action = match PlanAction::project(effect) {
                    action::Projection::Action(action) => *action,
                    action::Projection::Read(resource) => PlanAction::DeferredRead {
                        resource: DeferredRead::new(*resource),
                    },
                };
                (index, action)
            })
            .collect();
        Self {
            execution,
            apply_inputs: crate::effect::deps::ApplyGraphInputs::before_reads(),
            plan: plan.clone(),
            actions: PlanActions(actions),
            reads: Vec::new(),
            historical: HistoricalDisplayAttributes::for_test_plan(plan),
            pending_rows: BTreeMap::new(),
            kept_objects: Vec::new(),
        }
    }
}

impl<S: Clone> ClassifiedPlan<S> {
    pub fn from_checked(
        plan: &InputCheckedPlan<S>,
        values: &ExecutableDataSourceValues<S>,
        historical: &HistoricalDisplayAttributes,
    ) -> HostResult<Self> {
        let mut result = Self::new(plan.plan(), values, historical)?;
        result.kept_objects = plan.kept_objects().to_vec();
        for index in result.actions.indices() {
            result.pending_rows.insert(index, plan.pending_rows(index));
        }
        Ok(result)
    }
}

impl<S, V: PlanValueKind> ClassifiedPlan<S, V> {
    pub fn kept_objects(&self) -> &[crate::live_readers::KeptObject] {
        &self.kept_objects
    }

    pub fn actions(&self) -> &PlanActions<S, V> {
        &self.actions
    }
    pub fn completed_reads(&self) -> &[PlanRead<S, V>] {
        &self.reads
    }
    /// Storage bound for original effect indices, including gaps. It is not an
    /// action count; summaries are available only from this owner.
    pub fn effect_index_bound(&self) -> usize {
        self.plan.effects().len()
    }
    pub(crate) fn deferred_child_display_ops(&self) -> DeferredChildDisplayOps<'_, V> {
        let effect_index_bound = self.effect_index_bound();
        DeferredChildDisplayOps {
            operations: self
                .plan
                .deferred_child_ops()
                .enumerate()
                .map(|(offset, operation)| (effect_index_bound + offset, operation))
                .collect(),
            effect_index_bound,
        }
    }
    pub fn historical(&self) -> &HistoricalDisplayAttributes {
        &self.historical
    }
    pub fn replace_display_info(&self) -> impl Iterator<Item = ReplaceDisplayInfo<'_>> {
        self.plan.replace_display_info()
    }
    pub fn ignored_change_summaries(&self) -> &[crate::plan::IgnoredChangeSummary] {
        self.plan.ignored_change_summaries()
    }
    pub fn destroy_ordering_notices(&self) -> &[crate::plan::DestroyOrderingNotice] {
        self.plan.destroy_ordering_notices()
    }
    pub fn abandoned_deposed_generations(
        &self,
    ) -> impl Iterator<
        Item = (
            &crate::resource::ResolvedResourceId,
            &crate::resource::DeposedKey,
        ),
    > {
        self.plan.abandoned_deposed_generations()
    }
    pub fn has_action_changes(&self) -> bool {
        !self.actions.is_empty()
            || !self.ignored_change_summaries().is_empty()
            || self.plan.abandoned_deposed_generations().next().is_some()
    }

    pub fn standalone_abandoned_deposed_generations(
        &self,
    ) -> impl Iterator<
        Item = (
            &crate::resource::ResolvedResourceId,
            &crate::resource::DeposedKey,
        ),
    > {
        self.plan.standalone_abandoned_deposed_generations()
    }
    pub fn abandoned_deposed_generations_for_row<'a>(
        &'a self,
        id: &'a crate::resource::ResolvedResourceId,
    ) -> impl Iterator<Item = &'a crate::resource::DeposedKey> {
        self.plan.abandoned_deposed_generations_for_row(id)
    }
    pub fn resume_create_count(&self) -> usize {
        self.action_counts().resume_creates
    }
    pub fn summary(&self) -> PlanSummary {
        let mut summary = self.plan.summary();
        summary.read = self.action_counts().deferred_reads;
        summary.deferred = crate::plan_tree::deferred_summary_for_classified_plan(self).entries;
        summary
    }
    fn action_counts(&self) -> ActionCounts {
        let mut counts = ActionCounts::default();
        for action in self.actions.iter() {
            match action {
                PlanAction::DeferredRead { resource: _ } => counts.deferred_reads += 1,
                PlanAction::ResumeCreate {
                    resource: _,
                    started_at: _,
                } => counts.resume_creates += 1,
                PlanAction::Create(_)
                | PlanAction::Update {
                    from: _,
                    identifier: _,
                    to: _,
                    changed_attributes: _,
                }
                | PlanAction::Delete {
                    id: _,
                    identifier: _,
                    generation: _,
                    directives: _,
                    binding: _,
                    dependencies: _,
                    explicit_dependencies: _,
                    blocked_by_updates: _,
                }
                | PlanAction::Import {
                    id: _,
                    identifier: _,
                }
                | PlanAction::Remove { id: _ }
                | PlanAction::Move(_)
                | PlanAction::ReleaseListKeys {
                    id: _,
                    attribute: _,
                    key_field: _,
                    keys: _,
                }
                | PlanAction::Wait {
                    id: _,
                    target_id: _,
                    until: _,
                    until_surface: _,
                    timeout: _,
                    interval: _,
                    explicit_dependencies: _,
                }
                | PlanAction::DeferredCreate(_)
                | PlanAction::DeferredReplace(_) => {}
            }
        }
        counts
    }
    pub(crate) fn execution_plan(&self) -> &Plan<S, V> {
        &self.execution
    }
    pub(crate) fn execution_action_effect(
        &self,
        index: usize,
    ) -> Option<&crate::effect::Effect<S, V>> {
        self.actions
            .get(index)
            .map(|_action| &self.execution.effects()[index])
    }
    pub(crate) fn pending_rows(&self, index: usize) -> &[DetailRow] {
        self.pending_rows
            .get(&index)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

/// A scheduled display still exposes only the classified owner. The original
/// scheduler remains unchanged and is used privately for image ordering edges.
pub struct ClassifiedSchedule<'a> {
    plan: &'a ClassifiedPlan,
    scheduled: crate::replacement::ScheduledPlan<'a>,
}

impl ClassifiedPlan {
    pub fn schedule<'a>(
        &'a self,
        current: &HashMap<ResourceId, Current>,
    ) -> ClassifiedSchedule<'a> {
        ClassifiedSchedule {
            plan: self,
            scheduled: self.execution.schedule(current),
        }
    }
}
impl ClassifiedSchedule<'_> {
    pub fn plan(&self) -> &ClassifiedPlan {
        self.plan
    }
    pub fn dependency_edges(
        &self,
        unresolved: &HashMap<
            crate::resource::ResolvedResourceId,
            &crate::executor::UnresolvedResource,
        >,
    ) -> std::collections::BTreeSet<(
        crate::executor::PlanSchedulerEndpoint,
        crate::executor::PlanSchedulerEndpoint,
    )> {
        let mut successors = BTreeMap::<_, Vec<_>>::new();
        for (from, to) in crate::executor::build_plan_scheduler_dependency_edges(
            &self.scheduled,
            unresolved,
            &self.plan.apply_inputs,
        ) {
            successors.entry(from).or_default().push(to);
        }
        let mut edges = std::collections::BTreeSet::new();
        for (from, targets) in &successors {
            if self.plan.actions().get(from.effect_index).is_none() {
                continue;
            }
            let mut pending = targets.clone();
            let mut visited = std::collections::BTreeSet::new();
            while let Some(to) = pending.pop() {
                if !visited.insert(to) {
                    continue;
                }
                if self.plan.actions().get(to.effect_index).is_some() {
                    if *from != to {
                        edges.insert((*from, to));
                    }
                } else if let Some(next) = successors.get(&to) {
                    // Completed reads disappear from the image, but their
                    // dependency paths must still order the visible actions.
                    pending.extend(next);
                }
            }
        }
        edges
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_source_value::{DataSourceValue, DataSourceValues};
    use crate::effect::Effect;
    use crate::resource::{DataSource, ResourceIdentity, SnapshotState};

    fn source(name: &str) -> DataSource {
        let mut source = DataSource::with_provider(
            "mock",
            "iam.Roles",
            ResourceIdentity::try_from(name.to_string()).unwrap(),
            None,
        );
        source.binding = Some(crate::resource::absolute_binding_address_for_test(name));
        source
    }

    fn plan(sources: &[DataSource]) -> AdmittedPlan {
        let mut plan = Plan::new();
        for source in
            crate::resource::ResolvedDataSource::collect_resolved(sources.to_vec()).unwrap()
        {
            plan.add(Effect::Read { resource: source });
        }
        plan.admit(&crate::schema::SchemaRegistry::new()).unwrap()
    }

    #[test]
    fn completed_read_partition_preserves_indices_and_freezes_timing() {
        let sources = vec![source("now"), source("later")];
        let plan = plan(&sources);
        let mut values = DataSourceValues::from_data_sources(&sources, |source| {
            if source.id == sources[0].id {
                DataSourceValue::read(SnapshotState::not_found(source.id.clone()))
            } else {
                DataSourceValue::deferred_to_apply(Vec::new())
            }
        });
        let observations = crate::value::ObservationState::empty_for_test()
            .protect(crate::value::ObservationInputs::Plan {
                plan: &plan,
                current: &HashMap::new(),
                deleted: &HashMap::new(),
                reads: values.observed_reads(),
            })
            .unwrap();
        let history = HistoricalDisplayAttributes::from_observations(&plan, &observations).unwrap();
        let classified =
            ClassifiedPlan::new(&plan, &values.clone().into_executable().unwrap(), &history)
                .unwrap();
        assert_eq!(classified.actions().indices().collect::<Vec<_>>(), [1]);
        assert_eq!(classified.completed_reads()[0].index(), 0);
        assert_eq!(classified.summary().read, 1);
        values
            .merge_read_states(&HashMap::from([(
                sources[1].id.clone(),
                SnapshotState::not_found(sources[1].id.clone()),
            )]))
            .unwrap();
        assert_eq!(classified.summary().read, 1);
        assert_eq!(classified.completed_reads().len(), 1);
    }

    #[test]
    fn classified_schedule_contracts_completed_read_dependency_chains() {
        use crate::executor::{PlanSchedulerEndpoint, PlanSchedulerPhase};
        use crate::resource::{ResolvedDependencies, ResolvedResource, Resource};
        use std::collections::BTreeSet;

        for read_count in [1, 2] {
            let x =
                ResolvedResource::new(Resource::new("test.Item", "x").with_dependency_phase(()));
            let mut previous = x.resolved_id();
            let sources = (0..read_count)
                .map(|index| source(&format!("read{index}")))
                .collect::<Vec<_>>();
            let mut plan = Plan::new();
            plan.add(Effect::Create(x));
            for source in &sources {
                let mut dependencies = ResolvedDependencies::default();
                dependencies.insert(previous);
                let read = ResolvedDataSource::from_resolved_parts(
                    source.clone().with_dependency_phase(()),
                    dependencies,
                    ResolvedDependencies::default(),
                );
                previous = crate::resource::ResolvedResourceId::new(read.id.clone());
                plan.add(Effect::Read { resource: read });
            }
            let mut dependencies = ResolvedDependencies::default();
            dependencies.insert(previous);
            plan.add(Effect::Create(ResolvedResource::from_resolved_parts(
                Resource::new("test.Item", "y").with_dependency_phase(()),
                dependencies,
                ResolvedDependencies::default(),
            )));
            let plan = plan.admit(&crate::schema::SchemaRegistry::new()).unwrap();
            let values = DataSourceValues::from_data_sources(&sources, |source| {
                DataSourceValue::read(SnapshotState::not_found(source.id.clone()))
            });
            let observations = crate::value::ObservationState::empty_for_test()
                .protect(crate::value::ObservationInputs::Plan {
                    plan: &plan,
                    current: &HashMap::new(),
                    deleted: &HashMap::new(),
                    reads: values.observed_reads(),
                })
                .unwrap();
            let history =
                HistoricalDisplayAttributes::from_observations(&plan, &observations).unwrap();
            let classified =
                ClassifiedPlan::new(&plan, &values.into_executable().unwrap(), &history).unwrap();
            let endpoint = |effect_index| PlanSchedulerEndpoint {
                effect_index,
                phase: PlanSchedulerPhase::Primary,
            };
            assert_eq!(
                classified
                    .schedule(&HashMap::new())
                    .dependency_edges(&HashMap::new()),
                BTreeSet::from([(endpoint(0), endpoint(read_count + 1))]),
                "completed read chains must preserve action ordering"
            );
        }
    }

    #[test]
    fn completed_read_classification_rejects_missing_duplicate_unexpected_and_mismatched_outcomes()
    {
        let sources = vec![source("q")];
        let plan = plan(&sources);
        let history = HistoricalDisplayAttributes::empty();
        assert!(
            ClassifiedPlan::new(&plan, &ExecutableDataSourceValues::empty(), &history).is_err()
        );
        let duplicated = DataSourceValues::from_data_sources(
            &[sources[0].clone(), sources[0].clone()],
            |_source| DataSourceValue::deferred_to_apply(Vec::new()),
        )
        .into_executable()
        .unwrap();
        assert!(ClassifiedPlan::new(&plan, &duplicated, &history).is_err());
        let unexpected = DataSourceValues::from_data_sources(
            &[sources[0].clone(), source("other")],
            |_source| DataSourceValue::deferred_to_apply(Vec::new()),
        )
        .into_executable()
        .unwrap();
        assert!(ClassifiedPlan::new(&plan, &unexpected, &history).is_err());
        let mismatched = DataSourceValues::from_data_sources(&sources, |_source| {
            DataSourceValue::read(SnapshotState::not_found(source("other").id))
        })
        .into_executable()
        .unwrap();
        assert!(ClassifiedPlan::new(&plan, &mismatched, &history).is_err());
    }

    #[test]
    fn completed_read_outputs_are_protected_without_tainting_public_siblings() {
        use crate::resource::{ConcreteValue, DeferredValue, SecretPayload, Value};
        let mut input = source("q");
        input.attributes.insert(
            "selectors".into(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("x".repeat(100).into()),
            )])),
        );
        input.attributes.insert(
            "labels".into(),
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                ("z".into(), Value::Concrete(ConcreteValue::Int(2))),
                ("a".into(), Value::Concrete(ConcreteValue::Int(1))),
            ]))),
        );
        let sources = vec![input];
        let plan = plan(&sources);
        let values = DataSourceValues::from_data_sources(&sources, |source| {
            DataSourceValue::read(SnapshotState::existing(
                source.id.clone(),
                BTreeMap::from([
                    (
                        "public_result".to_string(),
                        Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
                            "visible-output".into(),
                        ))
                        .to_snapshot(),
                    ),
                    (
                        "token".to_string(),
                        Value::<NoPlaceholder>::Deferred(DeferredValue::Secret(
                            SecretPayload::from_observation(Value::<NoPlaceholder>::Concrete(
                                ConcreteValue::String("read-output-4667-plaintext".into()),
                            )),
                        ))
                        .to_snapshot(),
                    ),
                ]),
            ))
        });
        let observations = crate::value::ObservationState::empty_for_test()
            .protect(crate::value::ObservationInputs::Plan {
                plan: &plan,
                current: &HashMap::new(),
                deleted: &HashMap::new(),
                reads: values.observed_reads(),
            })
            .unwrap();
        let history = HistoricalDisplayAttributes::from_observations(&plan, &observations).unwrap();
        let classified =
            ClassifiedPlan::new(&plan, &values.into_executable().unwrap(), &history).unwrap();
        let attributes = classified.completed_reads()[0].rendered_attributes();
        assert_eq!(
            attributes
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["labels", "selectors", "public_result", "token"]
        );
        assert_eq!(attributes[0].1.plain(), "{a: 1, z: 2}");
        assert_eq!(attributes[1].1.plain(), format!("['{}']", "x".repeat(100)));
        assert!(
            attributes
                .iter()
                .any(|(key, value)| key == "token" && value.plain() == "(secret)")
        );
        assert!(
            attributes
                .iter()
                .any(|(key, value)| key == "public_result" && value.plain() == "'visible-output'")
        );
        assert!(!format!("{classified:?} {attributes:?}").contains("read-output-4667-plaintext"));
    }
}
