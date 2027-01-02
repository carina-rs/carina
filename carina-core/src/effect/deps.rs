use std::collections::{BTreeSet, HashMap, HashSet};

#[cfg(test)]
use crate::effect::EffectInstanceKey;
use crate::effect::{Effect, EffectGeneration, MoveProjection, ScheduleAddress, ScheduleEdge};
use crate::non_empty::NonEmptyVec;
#[cfg(test)]
use crate::resource::ResourceId;
use crate::resource::{PlanValueKind, ResolvedDependencies, ResolvedResourceId, Resource};

#[derive(Debug, Clone)]
pub struct UnresolvedResource<S = crate::resource::ModuleSource>(
    Resource<S, crate::resource::NoPlaceholder, crate::resource::AbsoluteBindingAddress, ()>,
);

impl<S> UnresolvedResource<S> {
    /// Pair authored values with their canonical resolved partner for apply-time
    /// re-resolution. Carry the assigned ID, canonical prefixes, and reconciled
    /// values while keeping other authored expressions.
    ///
    /// This value source consumes prefix companions. Dependency edges and reads
    /// must already have been resolved from the uncarried authored snapshot and
    /// attached to the plan's resolved resources, which also persist them in saved
    /// plans. Scheduling uses this source only to identify graph members.
    pub fn paired<C, D>(
        canonical: &Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            C,
        >,
        mut authored: Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >,
    ) -> Self {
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
        crate::identifier::carry_prefix_canonicalization(canonical, &mut authored);
        Self(authored.into_value_snapshot())
    }

    /// Unit-test fixture adapter for intentionally unpaired authored snapshots.
    #[cfg(test)]
    pub(crate) fn from_pre_resolve<D>(
        resource: Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >,
    ) -> Self {
        Self(resource.into_value_snapshot())
    }

    /// Test adapter for display/executor fixtures whose authored dependency
    /// snapshot is intentionally empty.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn from_resolved_for_test(
        resource: Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            (),
        >,
    ) -> Self {
        Self(resource)
    }

    pub fn as_resource(
        &self,
    ) -> &Resource<S, crate::resource::NoPlaceholder, crate::resource::AbsoluteBindingAddress, ()>
    {
        &self.0
    }
}

/// Selects which scheduling contract [`build_effect_dependency_analysis`]
/// applies.
///
/// `Apply` requires the read phase: completed reads retain ordering edges to
/// present targets without requiring absent targets. `Destroy` ignores
/// resource-ref edges and instead lets each effect's [`Effect::destroy_edges`] drive the
/// graph. The typed `aliases` slot carries `wait`-binding bridges that
/// would otherwise be dropped from the destroy plan. `kept_targets` names
/// graph nodes that intentionally have no destroy effect; distinguishing them
/// from an absent address keeps missing targets fallible without inventing
/// no-op effects.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScheduleInputs<'a> {
    Apply(&'a ApplyGraphInputs),
    Destroy {
        aliases: &'a [DestroyWaitAlias],
        kept_targets: &'a KeptDestroyTargets,
    },
}

/// Apply scheduling cannot be constructed without the read phase it describes.
/// Completed observations retain ordering without requiring missing producers
/// or providing a reason to emit a wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyGraphInputs {
    read_timing: crate::data_source_value::DataSourceReadTiming,
}

impl ApplyGraphInputs {
    /// The low-level differ has not performed any pre-reads. Every query is
    /// still pending, even when its input values are already known.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn before_reads() -> Self {
        Self::from_read_timing(crate::data_source_value::DataSourceReadTiming::BeforeReads)
    }

    pub(crate) fn from_read_timing(
        read_timing: crate::data_source_value::DataSourceReadTiming,
    ) -> Self {
        Self { read_timing }
    }

    pub(crate) fn read_runs_at_apply(&self, id: &crate::resource::ResourceId) -> bool {
        self.read_timing.runs_at_apply(id)
    }

    pub(crate) fn apply_edges<S, P: PlanValueKind>(
        &self,
        effect: &Effect<S, P>,
    ) -> DependencyEdges {
        if let Effect::Read { resource } = effect
            && !self.read_runs_at_apply(&resource.id)
        {
            DependencyEdges::ordering_only(effect.apply_edges())
        } else {
            DependencyEdges::required(effect.apply_edges())
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum DependencyRequirement {
    Required(ValueRequirement),
    OrderingOnly,
}

/// Whether a dependency supplies a value during apply or merely orders work
/// whose input values are already known from this plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueRequirement {
    ValueKnownAtPlan,
    ValueAtApply,
}

#[derive(Debug, Clone, Copy)]
enum WaitReaderRole {
    Managed,
    Observation,
}

#[derive(Debug, Clone, Copy)]
struct WaitReaderEdge {
    reader: usize,
    wait: usize,
    requirement: ValueRequirement,
    role: WaitReaderRole,
}

/// Reader-to-wait contracts and their terminal prerequisite addresses, compiled
/// once from the same plan that owns replacement ordering. No saved fields are
/// needed: a saved plan already retains its effects and resolved wait inputs.
#[derive(Debug, Default)]
pub(crate) struct WaitDependencyEdges {
    readers: Vec<WaitReaderEdge>,
    prerequisites: HashMap<usize, ResolvedDependencies>,
}

impl WaitDependencyEdges {
    pub(crate) fn from_effects<S, P: PlanValueKind, E: AsRef<Effect<S, P>>>(effects: &[E]) -> Self {
        let waits: HashMap<_, _> = effects
            .iter()
            .enumerate()
            .filter_map(|(index, effect)| match effect.as_ref() {
                Effect::Wait { id, target_id, .. } => Some((id.clone(), (index, target_id.id()))),
                _ => None,
            })
            .collect();
        let mut result = Self::default();
        for (reader, effect) in effects.iter().enumerate() {
            let effect = effect.as_ref();
            let (role, values) = match effect {
                Effect::Create(resource)
                | Effect::ResumeCreate { resource, .. }
                | Effect::Update { to: resource, .. } => {
                    (WaitReaderRole::Managed, resource.value_dependencies())
                }
                Effect::Read { resource } => {
                    (WaitReaderRole::Observation, resource.value_dependencies())
                }
                Effect::Delete { .. }
                | Effect::Import { .. }
                | Effect::Remove { .. }
                | Effect::Move(_)
                | Effect::ReleaseListKeys { .. }
                | Effect::Wait { .. }
                | Effect::DeferredCreate(_)
                | Effect::DeferredReplace(_) => continue,
            };
            for dependency in effect.blocking_keys() {
                let Some(&(wait, target_id)) = waits.get(&dependency) else {
                    continue;
                };
                let requirement = if values.contains(&dependency)
                    && effects.iter().any(|effect| {
                        effect.as_ref().resource_id() == target_id.as_inner()
                            && effect.as_ref().requires_apply_time_wait_value()
                    }) {
                    ValueRequirement::ValueAtApply
                } else {
                    ValueRequirement::ValueKnownAtPlan
                };
                result.readers.push(WaitReaderEdge {
                    reader,
                    wait,
                    requirement,
                    role,
                });
            }
        }
        for (index, effect) in effects.iter().enumerate() {
            if !matches!(effect.as_ref(), Effect::Wait { .. }) {
                continue;
            }
            let mut pending: Vec<_> = effect.as_ref().blocking_keys().into_iter().collect();
            let mut visited = HashSet::new();
            let mut prerequisites = ResolvedDependencies::default();
            while let Some(dependency) = pending.pop() {
                if !visited.insert(dependency.clone()) {
                    continue;
                }
                match waits.get(&dependency) {
                    Some((wait, _target)) => {
                        pending.extend(effects[*wait].as_ref().blocking_keys())
                    }
                    None => {
                        prerequisites.insert(dependency);
                    }
                }
            }
            result.prerequisites.insert(index, prerequisites);
        }
        result
    }

    fn requirement(&self, reader: usize, dependency: usize) -> ValueRequirement {
        self.readers
            .iter()
            .find(|edge| edge.reader == reader && edge.wait == dependency)
            .map_or(ValueRequirement::ValueAtApply, |edge| edge.requirement)
    }

    /// Managed readers keep an explicitly coexisting parent's lifetime open
    /// through their write. Observations have no generation to keep alive.
    pub(crate) fn managed_consumers<'a>(
        &'a self,
        target: &'a ResolvedResourceId,
    ) -> impl Iterator<Item = usize> + 'a {
        self.readers
            .iter()
            .filter(move |edge| {
                let managed = match edge.role {
                    WaitReaderRole::Managed => true,
                    WaitReaderRole::Observation => false,
                };
                managed
                    && self
                        .prerequisites
                        .get(&edge.wait)
                        .is_some_and(|dependencies| dependencies.contains(target))
            })
            .map(|edge| edge.reader)
    }
}

#[derive(Debug, Clone, Copy)]
enum WaitTeardownOrder {
    WaitBeforeDelete,
    DeleteBeforeWait,
}

/// Value prerequisites compiled from a plan's dependency edges. Preparation
/// nodes accept only this projection, so ordering edges cannot leak into them.
#[derive(Debug)]
pub(crate) struct PreparationPrerequisites(HashMap<usize, BTreeSet<usize>>);

impl PreparationPrerequisites {
    #[cfg(test)]
    pub(crate) fn from_plan<S>(
        effects: &[Effect<S>],
        dependencies: &HashMap<usize, BTreeSet<usize>>,
    ) -> Self {
        Self::from_dependencies(
            effects,
            dependencies,
            &WaitDependencyEdges::from_effects(effects),
        )
    }

    fn from_dependencies<S>(
        effects: &[Effect<S>],
        dependencies: &HashMap<usize, BTreeSet<usize>>,
        waits: &WaitDependencyEdges,
    ) -> Self {
        Self(
            effects
                .iter()
                .enumerate()
                .filter_map(|(write, effect)| {
                    let (Effect::Create(resource) | Effect::ResumeCreate { resource, .. }) = effect
                    else {
                        return None;
                    };
                    let inputs = dependencies
                        .get(&write)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|&parent| {
                            let dependency = &effects[parent];
                            !matches!(dependency, Effect::Delete { .. })
                                && resource
                                    .value_dependencies()
                                    .contains(&dependency.scheduler_id())
                                && waits.requirement(write, parent)
                                    == ValueRequirement::ValueAtApply
                        })
                        .collect();
                    Some((write, inputs))
                })
                .collect(),
        )
    }

    pub(crate) fn of(&self, write: usize) -> BTreeSet<usize> {
        self.0.get(&write).cloned().unwrap_or_default()
    }

    pub(crate) fn remap(self, index: impl Fn(usize) -> usize) -> Self {
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: each remapped prerequisite set is independent
        Self(
            self.0
                .into_iter()
                .map(|(write, parents)| (index(write), parents.into_iter().map(&index).collect()))
                .collect(),
        )
    }
}

pub(crate) struct DependencyEdges {
    edges: Vec<ScheduleEdge>,
    requirement: DependencyRequirement,
}

impl DependencyEdges {
    fn required(edges: Vec<ScheduleEdge>) -> Self {
        Self {
            edges,
            requirement: DependencyRequirement::Required(ValueRequirement::ValueAtApply),
        }
    }

    fn ordering_only(edges: Vec<ScheduleEdge>) -> Self {
        Self {
            edges,
            requirement: DependencyRequirement::OrderingOnly,
        }
    }

    pub(crate) fn wait_gating_edges(&self) -> &[ScheduleEdge] {
        match self.requirement {
            DependencyRequirement::Required(
                ValueRequirement::ValueAtApply | ValueRequirement::ValueKnownAtPlan,
            ) => &self.edges,
            DependencyRequirement::OrderingOnly => &[],
        }
    }
}

/// Structural cycle detection has no read phase and grants no apply schedule.
/// Its projection keeps every present ordering edge and never requires an
/// absent producer. Only the Apply variant can construct an apply analysis.
#[derive(Clone, Copy)]
enum GraphInputs<'a> {
    Apply(&'a ApplyGraphInputs),
    Ordering,
    Destroy {
        aliases: &'a [DestroyWaitAlias],
        kept_targets: &'a KeptDestroyTargets,
    },
}

impl<'a> From<ScheduleInputs<'a>> for GraphInputs<'a> {
    fn from(inputs: ScheduleInputs<'a>) -> Self {
        match inputs {
            ScheduleInputs::Apply(inputs) => Self::Apply(inputs),
            ScheduleInputs::Destroy {
                aliases,
                kept_targets,
            } => Self::Destroy {
                aliases,
                kept_targets,
            },
        }
    }
}

/// Resolved dependency targets that exist in the expanded graph but are not
/// being operated on by this destroy run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeptDestroyTargets(HashSet<ResolvedResourceId>);

impl FromIterator<ResolvedResourceId> for KeptDestroyTargets {
    fn from_iter<T: IntoIterator<Item = ResolvedResourceId>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl KeptDestroyTargets {
    fn iter(&self) -> impl Iterator<Item = &ResolvedResourceId> {
        self.0.iter()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestroyWaitAlias {
    pub id: ResolvedResourceId,
    pub target_id: ResolvedResourceId,
    pub explicit_dependencies: ResolvedDependencies,
    pub consumers: NonEmptyVec<ResolvedResourceId>,
}

impl DestroyWaitAlias {
    /// Construct a destroy-wait alias node.
    ///
    /// Returns `None` when `consumers` is empty: an alias with no
    /// consumers carries no scheduling information, so callers should
    /// drop it rather than treat the `None` as an error.
    pub fn new(
        id: ResolvedResourceId,
        target_id: ResolvedResourceId,
        explicit_dependencies: ResolvedDependencies,
        consumers: Vec<ResolvedResourceId>,
    ) -> Option<Self> {
        Some(Self {
            id,
            target_id,
            explicit_dependencies,
            consumers: NonEmptyVec::from_vec(consumers)?,
        })
    }

    fn destroy_edges(&self) -> Vec<ScheduleEdge> {
        let mut edges = vec![ScheduleEdge::BlockedBy(self.target_id.clone())];
        edges.extend(
            self.explicit_dependencies
                .iter()
                .filter(|dependency| *dependency != &self.target_id)
                .cloned()
                .map(ScheduleEdge::BlockedBy),
        );
        edges.extend(self.consumers.iter().cloned().map(ScheduleEdge::DependsOn));
        edges
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WritesSet {
    attrs: BTreeSet<String>,
}

impl WritesSet {
    pub(crate) fn from_update<S, P: PlanValueKind>(effect: &Effect<S, P>) -> Option<Self> {
        let Effect::Update {
            changed_attributes, ..
        } = effect
        else {
            return None;
        };
        Some(Self {
            attrs: changed_attributes.iter().cloned().collect(),
        })
    }
}

pub(crate) mod reads {
    use std::collections::BTreeSet;

    use super::WritesSet;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct KnownReads {
        attrs: BTreeSet<String>,
    }

    impl KnownReads {
        pub(crate) fn from_attributes(attrs: &BTreeSet<String>) -> Self {
            Self {
                attrs: attrs.clone(),
            }
        }

        #[cfg(test)]
        pub(crate) fn from_attrs(attrs: &[&str]) -> Self {
            Self {
                attrs: attrs.iter().map(|attr| (*attr).to_string()).collect(),
            }
        }

        pub(crate) fn attrs(&self) -> &BTreeSet<String> {
            &self.attrs
        }

        fn union(mut self, other: KnownReads) -> Self {
            self.attrs.extend(other.attrs);
            self
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum ReadsSet {
        Known(KnownReads),
        Unknown,
    }

    impl ReadsSet {
        pub(crate) fn from_walker(walker_result: KnownReads) -> Self {
            Self::Known(walker_result)
        }

        pub(crate) fn unknown() -> Self {
            Self::Unknown
        }

        pub(crate) fn merge(self, other: ReadsSet) -> ReadsSet {
            match (self, other) {
                (ReadsSet::Known(a), ReadsSet::Known(b)) => ReadsSet::Known(a.union(b)),
                _ => ReadsSet::Unknown,
            }
        }

        pub(crate) fn disjoint(&self, writes: &WritesSet) -> bool {
            match self {
                ReadsSet::Known(set) => set.attrs().is_disjoint(&writes.attrs),
                ReadsSet::Unknown => false,
            }
        }

        #[cfg(test)]
        pub(crate) fn is_unknown(&self) -> bool {
            matches!(self, ReadsSet::Unknown)
        }
    }
}

use reads::{KnownReads, ReadsSet};

#[derive(Debug)]
pub struct DependencyAnalysis {
    deps_of: HashMap<usize, BTreeSet<usize>>,
    dependents_of: HashMap<usize, BTreeSet<usize>>,
    reads_by_edge: HashMap<usize, HashMap<usize, ReadsSet>>,
    wait_edges: WaitDependencyEdges,
    unresolved_required: Vec<UnresolvedRequiredDependency>,
    unresolved_delete_ordering: Vec<UnresolvedDeleteOrderingDependency>,
}

impl DependencyAnalysis {
    fn new(effect_count: usize, wait_edges: WaitDependencyEdges) -> Self {
        let deps_of = (0..effect_count)
            .map(|idx| (idx, BTreeSet::new()))
            .collect();
        let dependents_of = (0..effect_count)
            .map(|idx| (idx, BTreeSet::new()))
            .collect();
        Self {
            deps_of,
            dependents_of,
            reads_by_edge: HashMap::new(),
            wait_edges,
            unresolved_required: Vec::new(),
            unresolved_delete_ordering: Vec::new(),
        }
    }

    fn add_edge(&mut self, child: usize, parent: usize, reads: ReadsSet) {
        self.deps_of.entry(child).or_default().insert(parent);
        self.dependents_of.entry(parent).or_default().insert(child);
        self.reads_by_edge
            .entry(child)
            .or_default()
            .entry(parent)
            .and_modify(|existing| {
                let previous = std::mem::replace(existing, ReadsSet::unknown());
                *existing = previous.merge(reads.clone());
            })
            .or_insert(reads);
    }

    fn remove_edge(&mut self, child: usize, parent: usize) {
        if let Some(deps) = self.deps_of.get_mut(&child) {
            deps.remove(&parent);
        }
        if let Some(dependents) = self.dependents_of.get_mut(&parent) {
            dependents.remove(&child);
        }
    }

    pub(crate) fn preparation_prerequisites<S>(
        &self,
        effects: &[Effect<S>],
    ) -> PreparationPrerequisites {
        PreparationPrerequisites::from_dependencies(effects, &self.deps_of, &self.wait_edges)
    }

    fn order_wait_reader_teardowns(&mut self, pairs: &HashSet<(usize, usize)>) {
        let mut pairs: Vec<_> = pairs.iter().copied().collect();
        pairs.sort_unstable();
        for (reader, delete) in pairs {
            if !self
                .deps_of(reader)
                .is_some_and(|dependencies| dependencies.contains(&delete))
            {
                continue;
            }
            let edges: Vec<_> = self
                .wait_edges
                .readers
                .iter()
                .filter(|edge| edge.reader == reader)
                .copied()
                .collect();
            for edge in edges {
                // Apply-time inputs must be prepared before teardown. Known
                // values can cross teardown when an upstream delete-first
                // replacement needs it; the write remains gated by the wait.
                let order = match edge.requirement {
                    ValueRequirement::ValueAtApply => WaitTeardownOrder::WaitBeforeDelete,
                    ValueRequirement::ValueKnownAtPlan => {
                        if crate::replacement::dependency_reaches(&self.deps_of, edge.wait, delete)
                        {
                            WaitTeardownOrder::DeleteBeforeWait
                        } else {
                            WaitTeardownOrder::WaitBeforeDelete
                        }
                    }
                };
                let (child, parent) = match order {
                    WaitTeardownOrder::WaitBeforeDelete => (delete, edge.wait),
                    WaitTeardownOrder::DeleteBeforeWait => (edge.wait, delete),
                };
                self.add_edge(child, parent, ReadsSet::unknown());
            }
        }
    }

    pub fn deps_of(&self, child: usize) -> Option<&BTreeSet<usize>> {
        self.deps_of.get(&child)
    }

    pub fn dependents_of(&self, parent: usize) -> Option<&BTreeSet<usize>> {
        self.dependents_of.get(&parent)
    }

    pub(crate) fn reads_for_edge(&self, child: usize, parent: usize) -> Option<&ReadsSet> {
        self.reads_by_edge
            .get(&child)
            .and_then(|by_parent| by_parent.get(&parent))
    }

    pub fn into_deps_of(self) -> HashMap<usize, BTreeSet<usize>> {
        self.deps_of
    }

    pub fn unresolved_delete_ordering(&self) -> &[UnresolvedDeleteOrderingDependency] {
        &self.unresolved_delete_ordering
    }
}

/// A persisted ordering edge attached to a Delete whose target no longer has
/// either a configured effect or a state row. The Delete remains schedulable
/// using its known edges; callers surface this typed notice to the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedDeleteOrderingDependency {
    delete_id: ResolvedResourceId,
    generation: crate::effect::EffectGeneration,
    dependency: ResolvedResourceId,
}

impl UnresolvedDeleteOrderingDependency {
    pub fn delete_id(&self) -> &ResolvedResourceId {
        &self.delete_id
    }

    pub fn generation(&self) -> &crate::effect::EffectGeneration {
        &self.generation
    }

    pub fn dependency(&self) -> &ResolvedResourceId {
        &self.dependency
    }
}

/// A scheduling edge whose producer is required by construction but absent
/// from the effect set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedRequiredDependency {
    effect_index: usize,
    id: ResolvedResourceId,
}

impl UnresolvedRequiredDependency {
    pub(crate) fn remap_effect_index(&mut self, index: usize) {
        self.effect_index = index;
    }
    pub fn effect_index(&self) -> usize {
        self.effect_index
    }

    pub fn id(&self) -> &ResolvedResourceId {
        &self.id
    }
}

impl std::fmt::Display for UnresolvedRequiredDependency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "effect {} requires missing scheduling target `{}`",
            self.effect_index, self.id
        )
    }
}

/// Dependency analysis failed because one or more required scheduling targets
/// could not be resolved. The partial analysis is retained so the executor can
/// fail only the affected effects without discarding unrelated ordering.
#[derive(Debug)]
pub struct DependencyAnalysisFailure(Box<DependencyAnalysis>);

impl DependencyAnalysisFailure {
    pub fn unresolved(&self) -> &[UnresolvedRequiredDependency] {
        &self.0.unresolved_required
    }

    pub fn into_parts(mut self) -> (DependencyAnalysis, Vec<UnresolvedRequiredDependency>) {
        let unresolved = std::mem::take(&mut self.0.unresolved_required);
        (*self.0, unresolved)
    }
}

impl std::fmt::Display for DependencyAnalysisFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let unresolved = self
            .unresolved()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        write!(f, "invalid effect dependency graph: {unresolved}")
    }
}

impl std::error::Error for DependencyAnalysisFailure {}

#[derive(Debug, Clone, Default)]
struct IdentityTargets {
    preferred: Option<usize>,
    alias_preferred: Option<usize>,
    delete: Option<usize>,
}

impl IdentityTargets {
    fn insert_preferred(&mut self, idx: usize) {
        self.preferred.get_or_insert(idx);
    }

    fn insert_alias_preferred(&mut self, idx: usize) {
        self.alias_preferred.get_or_insert(idx);
    }

    fn insert_delete(&mut self, idx: usize) {
        self.delete = Some(idx);
    }

    fn lookup(&self) -> Option<usize> {
        self.preferred.or(self.alias_preferred).or(self.delete)
    }

    fn lookup_delete_blockers(&self) -> Vec<usize> {
        let mut indices = Vec::new();
        if let Some(delete) = self.delete {
            indices.push(delete);
        }
        if let Some(alias) = self.alias_preferred {
            indices.push(alias);
        }
        indices
    }
}

struct DependencyAnalyzer {
    projection: MoveProjection,
    instance_to_idx: HashMap<(ScheduleAddress, EffectGeneration), IdentityTargets>,
    delete_blockers_by_id: HashMap<ScheduleAddress, Vec<usize>>,
    known_graph_ids: HashSet<ScheduleAddress>,
    satisfied_wait_ids: HashSet<ScheduleAddress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyTargetOutcome {
    Scheduled(usize),
    Kept,
    Missing,
}

impl DependencyAnalyzer {
    fn new(projection: MoveProjection) -> Self {
        Self {
            projection,
            instance_to_idx: HashMap::new(),
            delete_blockers_by_id: HashMap::new(),
            known_graph_ids: HashSet::new(),
            satisfied_wait_ids: HashSet::new(),
        }
    }

    fn address(&self, id: &ResolvedResourceId) -> ScheduleAddress {
        self.projection.address(id)
    }

    fn lookup_by_id(&self, id: &ScheduleAddress) -> Option<usize> {
        self.instance_to_idx
            .get(&(id.clone(), EffectGeneration::Current))
            .and_then(IdentityTargets::lookup)
    }

    fn target_outcome(&self, id: &ScheduleAddress) -> DependencyTargetOutcome {
        if let Some(index) = self.lookup_by_id(id) {
            DependencyTargetOutcome::Scheduled(index)
        } else if self.known_graph_ids.contains(id) || self.satisfied_wait_ids.contains(id) {
            DependencyTargetOutcome::Kept
        } else {
            DependencyTargetOutcome::Missing
        }
    }

    fn lookup_deletes_by_id(&self, id: &ScheduleAddress) -> Vec<usize> {
        self.delete_blockers_by_id
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    fn record_missing(
        &self,
        analysis: &mut DependencyAnalysis,
        effect_index: usize,
        id: ResolvedResourceId,
        requirement: DependencyRequirement,
    ) {
        if matches!(requirement, DependencyRequirement::Required(_)) {
            analysis
                .unresolved_required
                .push(UnresolvedRequiredDependency { effect_index, id });
        }
    }

    fn record_unresolved_delete_ordering<S, P: PlanValueKind>(
        &self,
        analysis: &mut DependencyAnalysis,
        effect: &Effect<S, P>,
        dependency: ResolvedResourceId,
    ) {
        let Effect::Delete { id, generation, .. } = effect else {
            unreachable!("only Delete edges can be non-fatal destroy-ordering warnings")
        };
        analysis
            .unresolved_delete_ordering
            .push(UnresolvedDeleteOrderingDependency {
                delete_id: id.clone(),
                generation: generation.clone(),
                dependency,
            });
    }

    fn collect_from_schedule_edges<S, P: PlanValueKind, E: AsRef<Effect<S, P>>>(
        &self,
        effects: &[E],
        edges: DependencyEdges,
        analysis: &mut DependencyAnalysis,
        self_idx: usize,
    ) {
        let DependencyEdges { edges, requirement } = edges;
        for edge in edges {
            let target = self.address(edge.target());
            match edge {
                ScheduleEdge::DependsOn(id) => {
                    let delete_parents = if self_idx >= effects.len() {
                        self.lookup_deletes_by_id(&target)
                    } else {
                        Vec::new()
                    };
                    if !delete_parents.is_empty() {
                        for parent in delete_parents {
                            analysis.add_edge(self_idx, parent, ReadsSet::unknown());
                        }
                    } else {
                        match self.target_outcome(&target) {
                            DependencyTargetOutcome::Scheduled(parent) => {
                                let reads = effects
                                    .get(self_idx)
                                    .and_then(|effect| effect.as_ref().known_dependency_reads(&id))
                                    .map(KnownReads::from_attributes)
                                    .map(ReadsSet::from_walker)
                                    .unwrap_or_else(ReadsSet::unknown);
                                analysis.add_edge(self_idx, parent, reads);
                            }
                            DependencyTargetOutcome::Kept => {}
                            DependencyTargetOutcome::Missing => {
                                self.record_missing(analysis, self_idx, id, requirement);
                            }
                        }
                    }
                }
                ScheduleEdge::RequiredDependsOn(id) => match self.target_outcome(&target) {
                    DependencyTargetOutcome::Scheduled(parent) => {
                        analysis.add_edge(self_idx, parent, ReadsSet::unknown());
                    }
                    DependencyTargetOutcome::Kept => {}
                    DependencyTargetOutcome::Missing => {
                        self.record_missing(analysis, self_idx, id, requirement);
                    }
                },
                ScheduleEdge::BlockedBy(id) => {
                    let is_delete_fanout_source = self_idx >= effects.len()
                        || matches!(effects[self_idx].as_ref(), Effect::Delete { .. });
                    if is_delete_fanout_source {
                        let blocked = self.lookup_deletes_by_id(&target);
                        for blocked_idx in &blocked {
                            if *blocked_idx != self_idx {
                                analysis.add_edge(*blocked_idx, self_idx, ReadsSet::unknown());
                            }
                        }
                        if blocked.is_empty()
                            && matches!(
                                self.target_outcome(&target),
                                DependencyTargetOutcome::Missing
                            )
                        {
                            if self_idx < effects.len()
                                && matches!(effects[self_idx].as_ref(), Effect::Delete { .. })
                            {
                                self.record_unresolved_delete_ordering(
                                    analysis,
                                    effects[self_idx].as_ref(),
                                    id,
                                );
                            } else {
                                self.record_missing(analysis, self_idx, id, requirement);
                            }
                        }
                    } else {
                        match self.target_outcome(&target) {
                            DependencyTargetOutcome::Scheduled(blocked_idx) => {
                                analysis.add_edge(blocked_idx, self_idx, ReadsSet::unknown());
                            }
                            DependencyTargetOutcome::Kept => {}
                            DependencyTargetOutcome::Missing => {
                                self.record_missing(analysis, self_idx, id, requirement);
                            }
                        }
                    }
                }
                ScheduleEdge::BlockedByIfDelete(id) => {
                    let blocked = self.lookup_deletes_by_id(&target);
                    for blocked_idx in &blocked {
                        if *blocked_idx != self_idx
                            && *blocked_idx < effects.len()
                            && matches!(effects[*blocked_idx].as_ref(), Effect::Delete { .. })
                        {
                            analysis.add_edge(*blocked_idx, self_idx, ReadsSet::unknown());
                        }
                    }
                    if blocked.is_empty()
                        && matches!(
                            self.target_outcome(&target),
                            DependencyTargetOutcome::Missing
                        )
                    {
                        self.record_unresolved_delete_ordering(
                            analysis,
                            effects[self_idx].as_ref(),
                            id,
                        );
                    }
                }
            }
        }
    }
}

/// Build the scheduling dependency graph for a slice of effects.
///
/// Raw apply effects cannot schedule an unadmitted replacement pair. Obtain
/// replacement graphs from
/// [`crate::replacement::AdmittedReplacementEffects::dependency_analysis`].
/// `inputs` chooses between apply and destroy rules (see [`ScheduleInputs`]); the
/// resulting [`DependencyAnalysis`] is indexed by effect position, with
/// any destroy `aliases` appearing at indices `effects.len()..` so callers
/// can distinguish real effects from wait-binding bridges.
pub fn build_effect_dependency_analysis<'a, S, P: PlanValueKind, E>(
    effects: &[E],
    unresolved_resource_ids: impl IntoIterator<Item = &'a ResolvedResourceId>,
    inputs: ScheduleInputs<'_>,
) -> Result<DependencyAnalysis, DependencyAnalysisFailure>
where
    E: AsRef<Effect<S, P>>,
{
    build_effect_dependency_analysis_impl(
        effects,
        unresolved_resource_ids,
        inputs.into(),
        WaitDependencyEdges::from_effects(effects),
        HashMap::new(),
        &HashSet::new(),
        &[],
    )
}

pub(crate) fn build_effect_graph_dependency_analysis<'a, S: Clone, P: PlanValueKind>(
    admitted: &crate::replacement::EffectGraph<'_, S, P>,
    unresolved_resource_ids: impl IntoIterator<Item = &'a ResolvedResourceId>,
    apply_inputs: &ApplyGraphInputs,
) -> Result<DependencyAnalysis, DependencyAnalysisFailure> {
    build_effect_graph_analysis(
        admitted,
        unresolved_resource_ids,
        GraphInputs::Apply(apply_inputs),
    )
}

pub(crate) fn build_effect_graph_ordering_dependencies<S: Clone, P: PlanValueKind>(
    admitted: &crate::replacement::EffectGraph<'_, S, P>,
) -> HashMap<usize, BTreeSet<usize>> {
    let analysis =
        match build_effect_graph_analysis(admitted, std::iter::empty(), GraphInputs::Ordering) {
            Ok(analysis) => analysis,
            Err(failure) => failure.into_parts().0,
        };
    analysis.into_deps_of()
}

fn build_effect_graph_analysis<'a, S: Clone, P: PlanValueKind>(
    admitted: &crate::replacement::EffectGraph<'_, S, P>,
    unresolved_resource_ids: impl IntoIterator<Item = &'a ResolvedResourceId>,
    inputs: GraphInputs<'_>,
) -> Result<DependencyAnalysis, DependencyAnalysisFailure> {
    let mut edges = HashMap::new();
    let wait_edges = WaitDependencyEdges::from_effects(admitted.effects());
    let pairs = admitted.order_edges(&mut edges, &wait_edges);
    let mut result = build_effect_dependency_analysis_impl(
        admitted.effects(),
        unresolved_resource_ids,
        inputs,
        wait_edges,
        edges,
        &pairs,
        admitted.satisfied_waits(),
    );
    let analysis = match &mut result {
        Ok(analysis) => analysis,
        Err(failure) => failure.0.as_mut(),
    };
    relax_update_update_edges(admitted.effects(), analysis);
    analysis.order_wait_reader_teardowns(&pairs);
    result
}

fn build_effect_dependency_analysis_impl<'a, S, P: PlanValueKind, E>(
    effects: &[E],
    unresolved_resource_ids: impl IntoIterator<Item = &'a ResolvedResourceId>,
    inputs: GraphInputs<'_>,
    wait_edges: WaitDependencyEdges,
    replacement_edges: HashMap<usize, BTreeSet<usize>>,
    admitted_pairs: &HashSet<(usize, usize)>,
    satisfied_waits: &[crate::plan::SatisfiedWait],
) -> Result<DependencyAnalysis, DependencyAnalysisFailure>
where
    E: AsRef<Effect<S, P>>,
{
    let projection = effects
        .iter()
        .flat_map(|effect| effect.as_ref().move_authorities())
        .collect();
    let mut analyzer = DependencyAnalyzer::new(projection);
    analyzer.known_graph_ids = unresolved_resource_ids
        .into_iter()
        .map(|id| analyzer.address(id))
        .collect();
    analyzer.satisfied_wait_ids = satisfied_waits
        .iter()
        .map(|wait| analyzer.address(wait.scheduler_id()))
        .collect();
    let aliases = match inputs {
        GraphInputs::Apply(_) | GraphInputs::Ordering => &[][..],
        GraphInputs::Destroy {
            aliases,
            kept_targets,
        } => {
            for id in kept_targets.iter() {
                let id = analyzer.address(id);
                analyzer.known_graph_ids.insert(id);
            }
            aliases
        }
    };
    for (idx, effect) in effects.iter().enumerate() {
        let effect = effect.as_ref();
        let key = effect.instance_key();
        let key = (analyzer.address(key.id()), key.generation().clone());
        match effect {
            Effect::Delete { .. } => analyzer
                .instance_to_idx
                .entry(key)
                .or_default()
                .insert_delete(idx),
            // A release changes only the authoring record in locked state. It
            // neither produces provider-visible values nor represents a
            // provider operation that consumers should wait for. When the
            // same resource also updates, that Update remains the scheduling
            // target regardless of effect order.
            Effect::ReleaseListKeys { .. } => {}
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::Wait { .. }
            | Effect::DeferredCreate { .. }
            | Effect::DeferredReplace(_) => analyzer
                .instance_to_idx
                .entry(key)
                .or_default()
                .insert_preferred(idx),
        }
    }
    let alias_offset = effects.len();
    for (alias_idx, alias) in aliases.iter().enumerate() {
        let key = (analyzer.address(&alias.id), EffectGeneration::Current);
        analyzer
            .instance_to_idx
            .entry(key)
            .or_default()
            .insert_alias_preferred(alias_offset + alias_idx);
    }

    let mut delete_blockers_by_id: HashMap<ScheduleAddress, Vec<usize>> = HashMap::new();
    #[allow(clippy::iter_over_hash_type)]
    // sorted immediately after: blocker vectors are sorted and deduplicated before use
    for (key, targets) in &analyzer.instance_to_idx {
        let blockers = targets.lookup_delete_blockers();
        if !blockers.is_empty() {
            delete_blockers_by_id
                .entry(key.0.clone())
                .or_default()
                .extend(blockers);
        }
    }
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: each blocker vector is independently sorted and deduplicated
    for blockers in delete_blockers_by_id.values_mut() {
        blockers.sort_unstable();
        blockers.dedup();
    }

    analyzer.delete_blockers_by_id = delete_blockers_by_id;
    let mut analysis = DependencyAnalysis::new(effects.len() + aliases.len(), wait_edges);
    if matches!(inputs, GraphInputs::Apply(_) | GraphInputs::Ordering) {
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: replacement edges union independent prerequisite sets
        for (dependent, dependencies) in replacement_edges {
            for dependency in dependencies {
                analysis.add_edge(dependent, dependency, ReadsSet::unknown());
            }
        }
        let delete_addresses: Vec<_> = effects
            .iter()
            .enumerate()
            .filter_map(|(index, effect)| match effect.as_ref() {
                Effect::Delete { id, .. } => Some((index, analyzer.address(id))),
                _ => None,
            })
            .collect();
        for (create_idx, effect) in effects.iter().enumerate() {
            let target = match effect.as_ref() {
                Effect::Create(target)
                | Effect::ResumeCreate {
                    resource: target, ..
                } => target,
                _ => continue,
            };
            let target_address = analyzer.address(&target.resolved_id());
            for (delete_idx, delete_address) in &delete_addresses {
                if &target_address == delete_address
                    && !admitted_pairs.contains(&(create_idx, *delete_idx))
                {
                    // An empty capability cannot admit raw replacement endpoints.
                    analysis
                        .unresolved_required
                        .push(UnresolvedRequiredDependency {
                            effect_index: create_idx,
                            id: target.resolved_id(),
                        });
                    analysis
                        .unresolved_required
                        .push(UnresolvedRequiredDependency {
                            effect_index: *delete_idx,
                            id: target.resolved_id(),
                        });
                }
            }
        }
    }

    for (idx, effect) in effects.iter().enumerate() {
        let effect = effect.as_ref();
        let mut edges = match inputs {
            GraphInputs::Apply(apply_inputs) => apply_inputs.apply_edges(effect),
            GraphInputs::Ordering => DependencyEdges::ordering_only(effect.apply_edges()),
            GraphInputs::Destroy { .. } => DependencyEdges::required(effect.destroy_edges()),
        };
        if matches!(inputs, GraphInputs::Apply(_) | GraphInputs::Ordering) {
            // A replacement's own cleanup barrier is selected by its
            // admitted order, including the resend/poll distinction.
            edges.edges.retain(|edge| {
                !matches!(edge, crate::effect::ScheduleEdge::RequiredDependsOn(target)
                    if admitted_pairs.iter().any(|(create, delete)|
                        *delete == idx && analyzer.address(&effects[*create].as_ref().scheduler_id()) == analyzer.address(target)))
            });
        }
        analyzer.collect_from_schedule_edges(effects, edges, &mut analysis, idx);
    }
    if let GraphInputs::Destroy { .. } = inputs {
        for (alias_idx, alias) in aliases.iter().enumerate() {
            analyzer.collect_from_schedule_edges(
                effects,
                DependencyEdges::required(alias.destroy_edges()),
                &mut analysis,
                alias_offset + alias_idx,
            );
        }
    }

    if analysis.unresolved_required.is_empty() {
        Ok(analysis)
    } else {
        Err(DependencyAnalysisFailure(Box::new(analysis)))
    }
}

pub fn relax_update_update_edges<S, P: PlanValueKind, E: AsRef<Effect<S, P>>>(
    effects: &[E],
    analysis: &mut DependencyAnalysis,
) {
    for child in 0..effects.len() {
        if !matches!(effects[child].as_ref(), Effect::Update { .. }) {
            continue;
        }
        let Some(parents) = analysis.deps_of(child).cloned() else {
            continue;
        };
        for parent in parents {
            let Some(writes) = WritesSet::from_update(effects[parent].as_ref()) else {
                continue;
            };
            let Some(reads) = analysis.reads_for_edge(child, parent) else {
                continue;
            };
            if reads.disjoint(&writes) {
                analysis.remove_edge(child, parent);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::{
        AbsoluteBindingAddress, AuthoredValue, ExpandedResource as Resource,
        ExpandedValue as Value, RelativeBindingName, ResolvedDependencyReads, ResolvedResource,
        ResolvedResourceId, ResourceIdentity, RootScope, State,
    };

    fn absolute_binding(name: &str) -> AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(name))
    }

    fn root_resource_ref(binding: &str, attribute: &str) -> Value {
        AuthoredValue::resource_ref(binding, attribute, Vec::new())
            .resolve_root(&RootScope::new())
            .into_expanded()
            .expect("dependency fixture contains no parser placeholder")
    }

    #[test]
    fn paired_unresolved_resource_carries_canonical_identity_and_prefix() {
        let string =
            |value: &str| Value::Concrete(crate::resource::ConcreteValue::String(value.into()));
        let expression = root_resource_ref("cert", "identifier");
        let authored = Resource::with_provider("mock", "test.resource", "authored", None)
            .with_attribute("name_prefix", string("dist-"))
            .with_attribute("comment", expression.clone());
        let mut canonical = Resource::with_provider("mock", "test.resource", "canonical", None)
            .with_attribute("name", string("dist-reconciled"))
            .with_attribute("comment", string("resolved-identifier"));
        canonical.prefixes.insert("name".into(), "dist-".into());

        let paired = UnresolvedResource::paired(&canonical, authored);
        let source = paired.as_resource();
        assert_eq!(source.id, canonical.id);
        assert_eq!(source.prefixes, canonical.prefixes);
        crate::assert_differ_eq!(source.attributes["name"], canonical.attributes["name"]);
        assert!(!source.attributes.contains_key("name_prefix"));
        crate::assert_differ_eq!(source.attributes["comment"], expression);
    }

    #[test]
    #[should_panic(expected = "paired resolved resource resources must keep provider order stable")]
    fn paired_unresolved_resource_rejects_mismatched_provider() {
        let canonical = Resource::with_provider("mock", "test.resource", "canonical", None);
        let authored = Resource::with_provider("other", "test.resource", "authored", None);
        let _ = UnresolvedResource::paired(&canonical, authored);
    }

    #[test]
    #[should_panic(expected = "paired resolved resource resources must keep type order stable")]
    fn paired_unresolved_resource_rejects_mismatched_resource_type() {
        let canonical = Resource::with_provider("mock", "test.resource", "canonical", None);
        let authored = Resource::with_provider("mock", "test.other", "authored", None);
        let _ = UnresolvedResource::paired(&canonical, authored);
    }

    #[test]
    #[should_panic(
        expected = "paired resolved resource resources must keep provider instance order stable"
    )]
    fn paired_unresolved_resource_rejects_mismatched_provider_instance() {
        let canonical =
            Resource::with_provider("mock", "test.resource", "canonical", Some("west".into()));
        let authored =
            Resource::with_provider("mock", "test.resource", "authored", Some("east".into()));
        let _ = UnresolvedResource::paired(&canonical, authored);
    }

    fn state_for(id: &ResourceId) -> State {
        State::existing(id.clone(), std::collections::BTreeMap::new())
            .with_identifier(id.identity_display().to_string())
    }

    fn update_effect(binding: &'static str, refs: &[(&str, &str)], changed: &[&str]) -> Effect {
        let mut resource = Resource::new("test", binding);
        resource.binding = Some(absolute_binding(binding));
        let mut dependencies = ResolvedDependencies::default();
        let mut reads = ResolvedDependencyReads::default();
        for (dep, attr) in refs {
            resource.set_attr(format!("{}_{}", dep, attr), root_resource_ref(dep, attr));
            let id = test_id(dep);
            dependencies.insert(id.clone());
            reads.insert_known(id, *attr);
        }
        Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                resource.id.identity_display().to_string(),
            ),
            from: Box::new((state_for(&resource.id)).to_snapshot()),
            to: ResolvedResource::from_resolved_parts_with_reads(
                resource.with_dependency_phase(()),
                dependencies,
                ResolvedDependencies::default(),
                reads,
            ),
            changed_attributes: changed.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn create_effect(binding: &'static str) -> Effect {
        let mut resource = Resource::new("test", binding);
        resource.binding = Some(absolute_binding(binding));
        Effect::Create(ResolvedResource::new(resource.with_dependency_phase(())))
    }

    fn delete_effect(
        identity: &'static str,
        dependencies: &[&str],
        blocked_by_updates: &[&str],
    ) -> Effect {
        Effect::Delete {
            id: test_id(identity),
            identifier: crate::effect::fixture_applied_identifier(format!("{identity}-id")),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding(identity)),
            dependencies: crate::test_support::persisted(resolved_dependencies(dependencies))
                .into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: resolved_dependencies(blocked_by_updates),
        }
    }

    fn deposed_delete_effect(identity: &'static str, dependencies: &[&str]) -> Effect {
        let mut effect = delete_effect(identity, dependencies, &[]);
        if let Effect::Delete { generation, .. } = &mut effect {
            *generation =
                crate::effect::EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique());
        }
        effect
    }

    #[test]
    fn recorded_delete_edges_follow_moves_to_current_and_deposed_deletes() {
        for deposed in [false, true] {
            let target = if deposed {
                deposed_delete_effect("m", &[])
            } else {
                delete_effect("z", &[], &[])
            };
            let effects = [
                delete_effect("d", &["m"], &[]),
                Effect::Move(crate::effect::MoveEdge::for_test(
                    test_id("m"),
                    test_id("z"),
                    None,
                )),
                target,
            ];
            let analysis = build_effect_dependency_analysis(
                &effects,
                std::iter::empty(),
                ScheduleInputs::Apply(&ApplyGraphInputs::before_reads()),
            )
            .expect("a recorded pre-move edge must resolve");
            assert!(analysis.unresolved_delete_ordering().is_empty());
            assert_eq!(analysis.deps_of(2), Some(&BTreeSet::from([0])));
            assert_eq!(analysis.deps_of(0), Some(&BTreeSet::new()));
            let plain = [
                delete_effect("d", &["z"], &[]),
                if deposed {
                    deposed_delete_effect("z", &[])
                } else {
                    delete_effect("z", &[], &[])
                },
            ];
            let plain = build_effect_dependency_analysis(
                &plain,
                std::iter::empty(),
                ScheduleInputs::Apply(&ApplyGraphInputs::before_reads()),
            )
            .unwrap();
            assert_eq!(plain.deps_of(1), analysis.deps_of(2));
        }
    }

    #[test]
    fn rename_only_move_satisfies_recorded_delete_ordering() {
        let effects = [
            delete_effect("d", &["m"], &[]),
            Effect::Move(crate::effect::MoveEdge::for_test(
                test_id("m"),
                test_id("z"),
                None,
            )),
        ];
        let analysis = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&ApplyGraphInputs::before_reads()),
        )
        .unwrap();
        assert!(analysis.unresolved_delete_ordering().is_empty());
        assert_eq!(total_edges(&analysis.into_deps_of()), 0);
    }

    #[test]
    fn moved_dependency_reads_keep_the_original_lookup_id() {
        let effects = [
            update_effect("z", &[], &["tags"]),
            Effect::Move(crate::effect::MoveEdge::for_test(
                test_id("m"),
                test_id("z"),
                None,
            )),
            update_effect("d", &[("m", "identifier")], &["name"]),
        ];
        let analysis = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&ApplyGraphInputs::before_reads()),
        )
        .unwrap();
        assert_eq!(analysis.deps_of(2), Some(&BTreeSet::from([0])));
        assert_eq!(
            analysis.reads_for_edge(2, 0),
            Some(&ReadsSet::from_walker(KnownReads::from_attrs(&[
                "identifier"
            ])))
        );
    }

    #[test]
    fn moved_delete_edges_preserve_instances_known_ids_and_raw_diagnostics() {
        let routed = |name, instance: &str| {
            let mut id = test_id(name).into_inner();
            id.provider_instance = Some(instance.to_owned());
            ResolvedResourceId::new(id)
        };
        let raw_dependency = routed("m", "west");
        let mut reader = delete_effect("d", &[], &[]);
        if let Effect::Delete { dependencies, .. } = &mut reader {
            *dependencies = crate::test_support::persisted([raw_dependency.clone()]).into();
        }
        let mut effects = vec![
            reader,
            Effect::Move(crate::effect::MoveEdge::for_test(
                routed("m", "east"),
                routed("z", "east"),
                None,
            )),
        ];
        let inputs = ApplyGraphInputs::before_reads();
        let analysis = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&inputs),
        )
        .unwrap();
        assert_eq!(analysis.unresolved_delete_ordering().len(), 1);
        assert_eq!(
            analysis.unresolved_delete_ordering()[0].dependency(),
            &raw_dependency
        );
        for kept in [raw_dependency.clone(), routed("z", "west")] {
            let analysis =
                build_effect_dependency_analysis(&effects, [&kept], ScheduleInputs::Apply(&inputs))
                    .unwrap();
            assert!(analysis.unresolved_delete_ordering().is_empty());
        }
        let mut old = deposed_delete_effect("m", &[]);
        if let Effect::Delete { id, .. } = &mut old {
            *id = raw_dependency;
        }
        effects.push(old);
        let analysis = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&inputs),
        )
        .unwrap();
        assert!(analysis.unresolved_delete_ordering().is_empty());
        assert_eq!(analysis.deps_of(2), Some(&BTreeSet::from([0])));
    }

    fn analyzer_from_targets(
        targets: HashMap<ResolvedResourceId, IdentityTargets>,
    ) -> DependencyAnalyzer {
        analyzer_from_instance_to_idx(
            targets
                .into_iter()
                .map(|(id, targets)| (EffectInstanceKey::current(id), targets))
                .collect(),
        )
    }

    fn total_edges(deps: &HashMap<usize, BTreeSet<usize>>) -> usize {
        deps.values().map(BTreeSet::len).sum()
    }

    #[test]
    fn effect_identity_returns_let_binding_for_named_effect() {
        let mut resource = Resource::new("test", "named");
        resource.binding = Some(absolute_binding("named"));
        let effect = Effect::Create(ResolvedResource::new(resource.with_dependency_phase(())));

        assert_eq!(effect.identity(), ResourceIdentity::new("named"));
    }

    #[test]
    fn effect_identity_returns_system_hash_for_anonymous_effect() {
        let anonymous: Effect = Effect::Delete {
            id: ResolvedResourceId::new(ResourceId::with_identity("test", "anon_1234")),
            identifier: crate::effect::fixture_applied_identifier("anonymous-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut named_resource = Resource::new("test", "named");
        named_resource.binding = Some(absolute_binding("named"));
        let named = Effect::Create(ResolvedResource::new(
            named_resource.with_dependency_phase(()),
        ));

        assert_eq!(anonymous.identity(), ResourceIdentity::new("anon_1234"));
        assert_ne!(anonymous.identity(), named.identity());
    }

    #[test]
    fn scheduler_index_keeps_equal_spelling_binding_and_identity_distinct() {
        let managed = test_id("same");
        let wait = ResolvedResourceId::with_identity("__wait", "same");
        let mut managed_targets = IdentityTargets::default();
        managed_targets.insert_preferred(0);
        let mut wait_targets = IdentityTargets::default();
        wait_targets.insert_preferred(1);
        let analyzer = analyzer_from_targets(HashMap::from([
            (managed.clone(), managed_targets),
            (wait.clone(), wait_targets),
        ]));
        assert_eq!(analyzer.lookup_by_id(&analyzer.address(&managed)), Some(0));
        assert_eq!(analyzer.lookup_by_id(&analyzer.address(&wait)), Some(1));
    }

    #[test]
    fn imported_wait_target_gates_reader_preparation_on_the_wait() {
        let wait_id = crate::resolved_graph::wait_scheduler_id(&absolute_binding("ready"));
        let target = ResolvedResource::from_id(test_id("n"));
        let mut resource = Resource::new("test", "reader").with_root_binding("reader");
        resource.set_attr("id", root_resource_ref("ready", "id"));
        let reader = ResolvedResource::from_resolved_parts(
            resource.with_dependency_phase(()),
            [wait_id.as_resolved().clone()].into_iter().collect(),
            Default::default(),
        );
        let wait = Effect::Wait {
            id: wait_id.as_resolved().clone(),
            target_id: crate::wait::ManagedWaitTarget::new(&target),
            until: crate::wait::predicate::WaitPredicate::equals(
                crate::wait::predicate::AttrPath::single("ready"),
                serde_json::from_value::<crate::wait::WaitRhs>(serde_json::json!({"Bool": true}))
                    .unwrap(),
            )
            .unwrap(),
            until_surface: "n.ready == true".into(),
            timeout: std::time::Duration::from_secs(1),
            interval: std::time::Duration::from_millis(1),
            explicit_dependencies: Default::default(),
        };
        let mut effects = vec![wait, Effect::Create(reader)];
        let dependencies = HashMap::from([(1, BTreeSet::from([0]))]);
        assert_eq!(
            WaitDependencyEdges::from_effects(&effects).requirement(1, 0),
            ValueRequirement::ValueKnownAtPlan
        );
        assert!(
            PreparationPrerequisites::from_plan(&effects, &dependencies)
                .of(1)
                .is_empty()
        );

        effects.push(Effect::Import {
            id: target.resolved_id(),
            identifier: Value::Concrete(crate::resource::ExpandedConcreteValue::String(
                "existing-id".into(),
            )),
        });
        assert_eq!(
            WaitDependencyEdges::from_effects(&effects).requirement(1, 0),
            ValueRequirement::ValueAtApply
        );
        assert_eq!(
            PreparationPrerequisites::from_plan(&effects, &dependencies).of(1),
            BTreeSet::from([0])
        );
    }

    #[test]
    fn apply_create_and_update_require_unproven_wait_scheduler_target() {
        let wait_id = crate::resolved_graph::wait_scheduler_id(&absolute_binding("ready"));
        let mut resource = Resource::new("test", "consumer").with_root_binding("consumer");
        resource.set_attr("comment", root_resource_ref("ready", "identifier"));
        let previous = state_for(&resource.id).to_snapshot();
        let mut reads = ResolvedDependencyReads::default();
        reads.insert_known(wait_id.as_resolved().clone(), "identifier");
        let consumer = ResolvedResource::from_resolved_parts_with_reads(
            resource.with_dependency_phase(()),
            [wait_id.as_resolved().clone()].into_iter().collect(),
            ResolvedDependencies::default(),
            reads,
        );

        for (operation, effect) in [
            ("create", Effect::Create(consumer.clone())),
            (
                "update",
                Effect::Update {
                    identifier: crate::effect::fixture_applied_identifier("consumer-id"),
                    from: Box::new(previous),
                    to: consumer,
                    changed_attributes: vec!["tags".to_string()],
                },
            ),
        ] {
            // A target effect does not prove that its absent wait was satisfied.
            let effects = [create_effect("r"), effect];
            let failure = build_effect_dependency_analysis(
                &effects,
                std::iter::empty(),
                ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
            )
            .expect_err("an absent wait without satisfaction evidence must remain missing");

            assert_eq!(failure.unresolved().len(), 1, "{operation}");
            assert_eq!(failure.unresolved()[0].effect_index(), 1, "{operation}");
            assert_eq!(
                failure.unresolved()[0].id(),
                wait_id.as_resolved(),
                "{operation}"
            );
        }
    }

    #[test]
    fn plan_satisfies_only_recorded_wait_dependencies_for_create_and_update() {
        let ready = crate::resolved_graph::wait_scheduler_id(&absolute_binding("ready"));
        let unproven = crate::resolved_graph::wait_scheduler_id(&absolute_binding("unproven"));
        for update in [false, true] {
            let mut plan = crate::plan::Plan::new();
            crate::differ::record_satisfied_wait_for_test(&mut plan, ready.clone());
            for (name, wait) in [("consumer", &ready), ("other_consumer", &unproven)] {
                let resource = Resource::new("test", name).with_root_binding(name);
                let previous = state_for(&resource.id).to_snapshot();
                let consumer = ResolvedResource::from_resolved_parts_with_reads(
                    resource.with_dependency_phase(()),
                    [wait.as_resolved().clone()].into_iter().collect(),
                    ResolvedDependencies::default(),
                    ResolvedDependencyReads::default(),
                );
                plan.add(if update {
                    Effect::Update {
                        identifier: crate::effect::fixture_applied_identifier(format!("{name}-id")),
                        from: Box::new(previous),
                        to: consumer,
                        changed_attributes: vec!["comment".into()],
                    }
                } else {
                    Effect::Create(consumer)
                });
            }

            let failure = plan
                .dependency_analysis_for_test(std::iter::empty())
                .unwrap_err();
            assert_eq!(failure.unresolved().len(), 1, "update={update}");
            assert_eq!(failure.unresolved()[0].effect_index(), 1);
            assert_eq!(failure.unresolved()[0].id(), unproven.as_resolved());
            assert_eq!(total_edges(&failure.into_parts().0.into_deps_of()), 0);

            let raw = build_effect_dependency_analysis(
                plan.effects(),
                std::iter::empty(),
                ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
            )
            .unwrap_err();
            assert_eq!(raw.unresolved().len(), 2);

            let saved: crate::plan::SavedPlan = plan.to_snapshot().into();
            let wire = serde_json::to_string(&saved).unwrap();
            let mut schemas = crate::schema::SchemaRegistry::new();
            schemas.insert(
                "",
                crate::schema::PatternResourceSchema::new("test")
                    .validate()
                    .unwrap(),
            );
            let reloaded = serde_json::from_str::<crate::plan::UnresolvedSavedPlan>(&wire)
                .unwrap()
                .resolve_with_schemas(&schemas)
                .unwrap();
            assert_eq!(reloaded.satisfied_waits(), plan.satisfied_waits());
            let (saved_effects, _, _) = reloaded
                .admit(&schemas)
                .unwrap()
                .admitted_effects()
                .expand_deferred_replacements();
            let failure = saved_effects
                .dependency_analysis_for_test(std::iter::empty())
                .unwrap_err();
            assert_eq!(failure.unresolved().len(), 1, "saved update={update}");
            assert_eq!(failure.unresolved()[0].effect_index(), 1);
            assert_eq!(failure.unresolved()[0].id(), unproven.as_resolved());
            assert_eq!(total_edges(&failure.into_parts().0.into_deps_of()), 0);

            let admitted = plan.admit(&crate::schema::SchemaRegistry::new()).unwrap();
            let (scheduled, _, _) = admitted
                .schedule(&HashMap::new())
                .expand_deferred_replacements();
            let failure = scheduled
                .dependency_analysis_for_test(std::iter::empty())
                .unwrap_err();
            assert_eq!(failure.unresolved().len(), 1, "update={update}");
            assert_eq!(failure.unresolved()[0].id(), unproven.as_resolved());
            assert_eq!(total_edges(&failure.into_parts().0.into_deps_of()), 0);
        }
    }

    #[test]
    fn delete_apply_edge_for_dependency_uses_blocked_by_if_delete() {
        let delete_target = delete_effect("foo", &[], &[]);
        let dependent_delete = delete_effect("dependent", &["foo"], &[]);
        let deps = build_effect_dependency_analysis(
            &[delete_target, dependent_delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert_eq!(total_edges(&deps), 1);
        assert!(
            deps[&0].contains(&1),
            "dependency delete must wait for the dependent delete"
        );

        let create_target = create_effect("foo");
        let dependent_delete = delete_effect("dependent", &["foo"], &[]);
        let deps = build_effect_dependency_analysis(
            &[create_target, dependent_delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();
        assert_eq!(
            total_edges(&deps),
            0,
            "create targets must not be blocked by delete dependencies on apply"
        );

        let update_target = update_effect("foo", &[], &["tags"]);
        let dependent_delete = delete_effect("dependent", &["foo"], &[]);
        let deps = build_effect_dependency_analysis(
            &[update_target, dependent_delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();
        assert_eq!(
            total_edges(&deps),
            0,
            "update targets must not be blocked by delete dependencies on apply"
        );
    }

    #[test]
    fn apply_orphan_delete_with_missing_persisted_dependency_is_a_typed_warning() {
        let delete = delete_effect("orphan", &["vanished"], &[]);

        let analysis = build_effect_dependency_analysis(
            &[delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("a vanished persisted destroy dependency must not abort apply");

        assert!(analysis.deps_of(0).expect("delete analysis").is_empty());
        let [warning] = analysis.unresolved_delete_ordering() else {
            panic!("expected one typed destroy-ordering warning");
        };
        assert_eq!(warning.delete_id(), &test_id("orphan"));
        assert_eq!(
            warning.generation(),
            &crate::effect::EffectGeneration::Current
        );
        assert_eq!(warning.dependency(), &test_id("vanished"));
    }

    #[test]
    fn dependency_analysis_api_does_not_require_compositions() {
        let effects = [create_effect("standalone")];
        let analysis = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("composition-independent dependency analysis must resolve");

        assert_eq!(analysis.deps_of(0), Some(&BTreeSet::new()));
    }

    #[test]
    fn dependency_analysis_origin_keys_are_resolved_resource_ids() {
        let effect = create_effect("resolved");
        let Effect::Create(resource) = &effect else {
            unreachable!("fixture is a create effect")
        };
        let origins = HashMap::from([(
            resource.resolved_id(),
            UnresolvedResource::from_pre_resolve(Resource::from_id(resource.id.clone())),
        )]);

        build_effect_dependency_analysis(
            &[effect],
            origins.keys(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("resolved origin keys must be accepted without a runtime conversion");
    }

    #[test]
    fn deposed_delete_dependency_edges_resolve_target_deposed_generation() {
        let parent_delete = deposed_delete_effect("parent", &[]);
        let child_delete = deposed_delete_effect("child", &["parent"]);

        let deps = build_effect_dependency_analysis(
            &[parent_delete, child_delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(
            deps[&0].contains(&1),
            "deposed parent delete must wait for deposed child delete"
        );
    }

    #[test]
    fn delete_apply_edge_for_blocked_by_updates_uses_depends_on() {
        let consumer = update_effect("consumer", &[], &["acl_id"]);
        let delete = delete_effect("old_web_acl", &[], &["consumer"]);

        let deps = build_effect_dependency_analysis(
            &[consumer, delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert_eq!(total_edges(&deps), 1);
        assert!(
            deps[&1].contains(&0),
            "delete must wait for the consumer update"
        );
    }

    #[test]
    fn delete_apply_edge_for_blocked_by_updates_rejects_missing_target() {
        let delete = delete_effect("old_web_acl", &[], &["missing_consumer"]);

        let failure = build_effect_dependency_analysis(
            &[delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect_err("a required delete gate must not be silently dropped");

        assert_eq!(failure.unresolved().len(), 1);
        assert_eq!(failure.unresolved()[0].effect_index(), 0);
        assert_eq!(failure.unresolved()[0].id(), &test_id("missing_consumer"));
    }

    #[test]
    fn delete_destroy_edge_ignores_blocked_by_updates() {
        let parent = delete_effect("parent", &[], &[]);
        let consumer = update_effect("consumer", &[], &["acl_id"]);
        let child = delete_effect("child", &["parent"], &["consumer"]);

        let deps = build_effect_dependency_analysis(
            &[parent, consumer, child],
            std::iter::empty(),
            ScheduleInputs::Destroy {
                aliases: &[],
                kept_targets: &KeptDestroyTargets::default(),
            },
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert_eq!(total_edges(&deps), 1);
        assert!(
            deps[&0].contains(&2),
            "destroy dependencies must remain unconditional"
        );
        assert!(
            deps[&2].is_empty(),
            "blocked_by_updates must not contribute destroy edges"
        );
    }

    #[test]
    fn cbd_ordering_unit_test_via_scheduler_edges() {
        let create = create_effect("new_web_acl");
        let consumer = update_effect("consumer", &[], &["web_acl_id"]);
        let delete = delete_effect("old_web_acl", &[], &["consumer"]);

        let deps = build_effect_dependency_analysis(
            &[create, consumer, delete],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(
            deps[&1].is_empty(),
            "consumer update should have no create/delete dependency in this fixture"
        );
        assert!(
            deps[&2].contains(&1),
            "old web ACL delete must wait for the consumer update"
        );
        assert_eq!(total_edges(&deps), 1);
    }

    #[test]
    fn blocked_by_if_delete_resolves_bound_delete_through_binding_index() {
        let delete: Effect = Effect::Delete {
            id: ResolvedResourceId::new(ResourceId::with_identity("test", "foo")),
            identifier: crate::effect::fixture_applied_identifier("foo-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("foo")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut blocker_resource = Resource::new("test", "blocker");
        blocker_resource.binding = Some(absolute_binding("blocker"));
        let blocker = Effect::Create(ResolvedResource::new(
            blocker_resource.with_dependency_phase(()),
        ));
        let effects = vec![delete, blocker];
        let mut foo_targets = IdentityTargets::default();
        foo_targets.insert_delete(0);
        let analyzer = analyzer_from_targets(HashMap::from([(test_id("foo"), foo_targets)]));
        let mut analysis =
            DependencyAnalysis::new(effects.len(), WaitDependencyEdges::from_effects(&effects));

        analyzer.collect_from_schedule_edges(
            &effects,
            DependencyEdges::required(vec![ScheduleEdge::BlockedByIfDelete(test_id("foo"))]),
            &mut analysis,
            1,
        );

        assert!(
            analysis.into_deps_of()[&0].contains(&1),
            "bound delete must wait for the effect that blocks its binding"
        );
    }

    #[test]
    fn binding_ref_does_not_resolve_to_anonymous_delete_via_identity_match() {
        let anonymous = Resource::new("test", "foo");
        let mut consumer = Resource::new("test", "consumer").with_root_binding("consumer");
        consumer
            .dependencies
            .value_bindings
            .insert(absolute_binding("foo"));
        let configuration = crate::parser::ExpandedParsedFile {
            resources: vec![anonymous, consumer.clone()],
            ..Default::default()
        };
        let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into());
        assert!(
            matches!(graph, Err(crate::resolved_graph::ExpandedGraphResolutionError::MissingDependency { reference, .. }) if reference == "foo")
        );
    }

    #[test]
    fn destroy_delete_edges_block_dependencies_by_consumers() {
        let parent: Effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "test", "parent",
            )),
            identifier: crate::effect::fixture_applied_identifier("parent-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("parent")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let child = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "test", "child",
            )),
            identifier: crate::effect::fixture_applied_identifier("child-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("child")),
            dependencies: crate::test_support::persisted(resolved_dependencies(&["parent"])).into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let effects = vec![parent, child];

        let deps = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Destroy {
                aliases: &[],
                kept_targets: &KeptDestroyTargets::default(),
            },
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(deps[&0].contains(&1), "parent delete must wait for child");
    }

    #[test]
    fn destroy_wait_alias_bridges_target_to_consumers() {
        let cert: Effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity("test", "cert")),
            identifier: crate::effect::fixture_applied_identifier("cert-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("cert")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let listener = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "test", "listener",
            )),
            identifier: crate::effect::fixture_applied_identifier("listener-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("listener")),
            dependencies: crate::test_support::persisted(resolved_dependencies(&["cert_issued"]))
                .into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let wait = DestroyWaitAlias::new(
            test_id("cert_issued"),
            test_id("cert"),
            ResolvedDependencies::default(),
            vec![test_id("listener")],
        )
        .expect("test alias has a consumer");
        let effects = vec![cert, listener];

        let deps = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Destroy {
                aliases: &[wait],
                kept_targets: &KeptDestroyTargets::default(),
            },
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(deps[&2].contains(&1), "wait must wait for listener");
        assert!(deps[&0].contains(&2), "cert must wait for wait alias");
    }

    #[test]
    fn destroy_wait_alias_orders_deposed_delete_before_wait_target_delete() {
        let cert = delete_effect("cert", &[], &[]);
        let listener = deposed_delete_effect("listener", &["cert_issued"]);
        let wait = DestroyWaitAlias::new(
            test_id("cert_issued"),
            test_id("cert"),
            ResolvedDependencies::default(),
            vec![test_id("listener")],
        )
        .expect("test alias has a deposed consumer");
        let effects = vec![cert, listener];

        let deps = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Destroy {
                aliases: &[wait],
                kept_targets: &KeptDestroyTargets::default(),
            },
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(
            deps[&2].contains(&1),
            "wait alias must wait for the deposed listener delete"
        );
        assert!(
            deps[&0].contains(&2),
            "wait target delete must wait for the alias after the deposed listener"
        );
    }

    #[test]
    fn destroy_wait_alias_orders_deposed_wait_target_after_consumers() {
        let cert = deposed_delete_effect("cert", &[]);
        let listener = delete_effect("listener", &["cert_issued"], &[]);
        let wait = DestroyWaitAlias::new(
            test_id("cert_issued"),
            test_id("cert"),
            ResolvedDependencies::default(),
            vec![test_id("listener")],
        )
        .expect("test alias has a consumer");
        let effects = vec![cert, listener];

        let deps = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Destroy {
                aliases: &[wait],
                kept_targets: &KeptDestroyTargets::default(),
            },
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(deps[&2].contains(&1), "wait must wait for listener");
        assert!(
            deps[&0].contains(&2),
            "deposed wait target delete must wait for the alias after its consumers"
        );
    }

    #[test]
    fn destroy_wait_alias_rejects_empty_consumers() {
        assert!(
            DestroyWaitAlias::new(
                test_id("w"),
                test_id("t"),
                ResolvedDependencies::default(),
                vec![],
            )
            .is_none()
        );
    }

    #[test]
    fn unknown_destroy_dependency_address_is_a_typed_warning() {
        let orphan: Effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "test", "listener",
            )),
            identifier: crate::effect::fixture_applied_identifier("listener-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("listener")),
            dependencies: crate::test_support::persisted(resolved_dependencies(&["missing_wait"]))
                .into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let analysis = build_effect_dependency_analysis(
            &[orphan],
            std::iter::empty(),
            ScheduleInputs::Destroy {
                aliases: &[],
                kept_targets: &KeptDestroyTargets::default(),
            },
        )
        .expect("an orphan Delete remains schedulable with its known edges");

        assert_eq!(analysis.unresolved_delete_ordering().len(), 1);
        let warning = &analysis.unresolved_delete_ordering()[0];
        assert_eq!(warning.delete_id(), &test_id("listener"));
        assert_eq!(
            warning.generation(),
            &crate::effect::EffectGeneration::Current
        );
        assert_eq!(warning.dependency(), &test_id("missing_wait"));
    }

    #[test]
    fn destroy_accepts_resolved_non_effect_dependency_target() {
        let query = test_id("query");
        let consumer: Effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "test", "consumer",
            )),
            identifier: crate::effect::fixture_applied_identifier("consumer-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding("consumer")),
            dependencies: crate::test_support::persisted([query.clone()]).into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let kept_targets = std::iter::once(query).collect();

        let analysis = build_effect_dependency_analysis(
            &[consumer],
            std::iter::empty(),
            ScheduleInputs::Destroy {
                aliases: &[],
                kept_targets: &kept_targets,
            },
        )
        .expect("a known data-source-like graph node is not a missing delete target");

        assert!(analysis.into_deps_of()[&0].is_empty());
    }

    #[test]
    fn deposed_delete_and_current_create_require_replacement_admission() {
        let delete = Effect::Delete {
            id: ResolvedResourceId::new(ResourceId::with_identity("test", "thing")),
            identifier: crate::effect::fixture_applied_identifier("thing-old"),
            generation: crate::effect::EffectGeneration::Deposed(
                crate::resource::DeposedKey::new_unique(),
            ),
            directives: Default::default(),
            binding: Some(absolute_binding("thing")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let create = create_effect("thing");
        let effects = [delete, create];
        // Recovery generations need the same admission as current instances.
        let error = build_effect_dependency_analysis(
            &effects,
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect_err("raw replacement endpoints must not choose their own order");
        assert_eq!(error.unresolved().len(), 2);
        let mut renamed = effects.to_vec();
        if let Effect::Delete { id, .. } = &mut renamed[0] {
            *id = test_id("old");
        }
        renamed.push(Effect::Move(crate::effect::MoveEdge::for_test(
            test_id("old"),
            test_id("thing"),
            None,
        )));
        let error = build_effect_dependency_analysis(
            &renamed,
            std::iter::empty(),
            ScheduleInputs::Apply(&ApplyGraphInputs::before_reads()),
        )
        .expect_err("a move must not bypass replacement admission");
        assert_eq!(error.unresolved().len(), 2);
        let admitted = crate::replacement::AdmittedReplacementEffects::resolve(
            &effects,
            &crate::schema::SchemaRegistry::new(),
            |_| std::collections::BTreeMap::new(),
        )
        .unwrap();
        let deps = admitted
            .dependency_analysis_for_test(std::iter::empty())
            .expect("admitted dependency analysis must resolve")
            .into_deps_of();
        assert!(deps[&1].contains(&0), "default replacement is delete-first");
        assert!(!deps[&0].contains(&1));
    }

    #[test]
    fn release_is_never_the_dependency_target_for_a_same_resource_update() {
        let release = Effect::ReleaseListKeys {
            id: ResolvedResourceId::new(ResourceId::with_identity("test", "parent")),
            attribute: "settings".to_string(),
            key_field: crate::schema::FieldName::declared("key"),
            keys: crate::effect::ReleasedListKeys::try_new(vec![
                crate::effect::ReleasedListKey::new(
                    "b",
                    Value::Concrete(crate::resource::ConcreteValue::String(
                        "2".to_string().into(),
                    )),
                ),
            ])
            .expect("test release contains one key"),
        };
        let effects = vec![
            release,
            update_effect("parent", &[], &["settings"]),
            update_effect("child", &[("parent", "id")], &["name"]),
        ];
        let unresolved: HashMap<ResolvedResourceId, UnresolvedResource> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Update { to, .. } => Some((
                    to.resolved_id(),
                    UnresolvedResource::from_pre_resolve(Resource::from_id(to.id.clone())),
                )),
                Effect::Read { .. }
                | Effect::Create(_)
                | Effect::ResumeCreate { .. }
                | Effect::Delete { .. }
                | Effect::Import { .. }
                | Effect::Remove { .. }
                | Effect::Move(_)
                | Effect::ReleaseListKeys { .. }
                | Effect::Wait { .. }
                | Effect::DeferredCreate { .. }
                | Effect::DeferredReplace(_) => None,
            })
            .collect();

        let deps = build_effect_dependency_analysis(
            &effects,
            unresolved.keys(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(
            deps[&2].contains(&1),
            "consumer must wait for the provider Update"
        );
        assert!(
            !deps[&2].contains(&0),
            "consumer must never wait for the state-only release"
        );
    }

    #[test]
    fn relax_update_update_edge_when_child_reads_disjoint_attribute() {
        let effects = vec![
            update_effect("parent", &[], &["tags"]),
            update_effect("child", &[("parent", "id")], &["tags"]),
        ];
        let unresolved: HashMap<ResolvedResourceId, UnresolvedResource> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Update { to, .. } => Some((
                    to.resolved_id(),
                    UnresolvedResource::from_pre_resolve(Resource::from_id(to.id.clone())),
                )),
                _ => None,
            })
            .collect();
        let mut analysis = build_effect_dependency_analysis(
            &effects,
            unresolved.keys(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve");
        relax_update_update_edges(&effects, &mut analysis);

        assert!(!analysis.into_deps_of()[&1].contains(&0));
    }
    fn test_id(identity: &str) -> ResolvedResourceId {
        ResolvedResourceId::with_identity(
            "test",
            ResourceIdentity::try_from(identity.to_string())
                .expect("test identity must be non-empty"),
        )
    }

    fn resolved_dependencies(names: &[&str]) -> ResolvedDependencies {
        names.iter().map(|name| test_id(name)).collect()
    }

    fn analyzer_from_instance_to_idx(
        instance_to_idx: HashMap<EffectInstanceKey, IdentityTargets>,
    ) -> DependencyAnalyzer {
        let mut analyzer = DependencyAnalyzer::new(std::iter::empty().collect());
        analyzer.instance_to_idx = instance_to_idx
            .into_iter()
            .map(|(key, targets)| {
                (
                    (analyzer.address(key.id()), key.generation().clone()),
                    targets,
                )
            })
            .collect();
        let mut delete_blockers_by_id: HashMap<ScheduleAddress, Vec<usize>> = HashMap::new();
        #[allow(clippy::iter_over_hash_type)]
        // sorted immediately after: test blocker vectors are sorted and deduplicated before use
        for (key, targets) in &analyzer.instance_to_idx {
            let blockers = targets.lookup_delete_blockers();
            if !blockers.is_empty() {
                delete_blockers_by_id
                    .entry(key.0.clone())
                    .or_default()
                    .extend(blockers);
            }
        }
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: test blocker vectors are independently sorted and deduplicated
        for blockers in delete_blockers_by_id.values_mut() {
            blockers.sort_unstable();
            blockers.dedup();
        }
        analyzer.delete_blockers_by_id = delete_blockers_by_id;
        analyzer
    }

    #[test]
    fn scheduler_index_keys_on_full_resolved_id() {
        let first = test_id("first");
        let second = test_id("second");
        let mut first_targets = IdentityTargets::default();
        first_targets.insert_preferred(0);
        let mut second_targets = IdentityTargets::default();
        second_targets.insert_preferred(1);
        let analyzer = analyzer_from_instance_to_idx(HashMap::from([
            (
                crate::effect::EffectInstanceKey::current(first.clone()),
                first_targets,
            ),
            (
                crate::effect::EffectInstanceKey::current(second.clone()),
                second_targets,
            ),
        ]));

        assert_eq!(analyzer.lookup_by_id(&analyzer.address(&first)), Some(0));
        assert_eq!(analyzer.lookup_by_id(&analyzer.address(&second)), Some(1));
    }

    #[test]
    fn blocked_by_if_delete_resolves_anonymous_delete_through_identity_index() {
        let delete = Effect::Delete {
            id: ResolvedResourceId::new(ResourceId::with_identity("test", "foo")),
            identifier: crate::effect::fixture_applied_identifier("foo-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut blocker_resource = Resource::new("test", "blocker");
        blocker_resource.binding = Some(absolute_binding("blocker"));
        let blocker = Effect::Create(ResolvedResource::new(
            blocker_resource.with_dependency_phase(()),
        ));
        let effects = vec![delete, blocker];
        let mut foo_targets = IdentityTargets::default();
        foo_targets.insert_delete(0);
        let analyzer = analyzer_from_instance_to_idx(HashMap::from([(
            crate::effect::EffectInstanceKey::current(test_id("foo")),
            foo_targets,
        )]));
        let mut analysis =
            DependencyAnalysis::new(effects.len(), WaitDependencyEdges::from_effects(&effects));

        analyzer.collect_from_schedule_edges(
            &effects,
            DependencyEdges::required(vec![ScheduleEdge::BlockedByIfDelete(test_id("foo"))]),
            &mut analysis,
            1,
        );

        assert!(
            analysis.into_deps_of()[&0].contains(&1),
            "anonymous delete must wait for the effect that blocks its identity"
        );
    }

    #[test]
    fn typed_dependency_resolves_to_anonymous_delete_by_full_address() {
        let delete = Effect::Delete {
            id: ResolvedResourceId::new(ResourceId::with_identity("test", "foo")),
            identifier: crate::effect::fixture_applied_identifier("foo-id"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut consumer_resource = Resource::new("test", "consumer");
        consumer_resource.binding = Some(absolute_binding("consumer"));
        let consumer = Effect::Create(ResolvedResource::from_resolved_parts(
            consumer_resource.with_dependency_phase(()),
            resolved_dependencies(&["foo"]),
            ResolvedDependencies::default(),
        ));

        let deps = build_effect_dependency_analysis(
            &[delete, consumer],
            std::iter::empty(),
            ScheduleInputs::Apply(&crate::effect::deps::ApplyGraphInputs::before_reads()),
        )
        .expect("dependency analysis must resolve")
        .into_deps_of();

        assert!(
            deps[&1].contains(&0),
            "typed dependencies resolve by exact ResolvedResourceId match"
        );
    }
}
