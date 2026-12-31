//! Configuration claims and ordering for persisted state rows.
//!
//! Configuration does not describe a row whose address is a source or destination
//! of an effective explicit or automatic move, ignoring provider instances. Such
//! rows use only dependencies recorded in state for delete ordering.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use crate::deps::sort_resources_by_dependencies;
use crate::differ::Orphan;
use crate::effect::deps::{DestroyWaitAlias, KeptDestroyTargets};
use crate::effect::{Effect, EffectGeneration, ResolvedMovePairs};
use crate::parser::ResolvedDeferredForPhase;
use crate::planning_state::{PlanningCurrentKind, PlanningStateRow, PlanningStateRows};
use crate::provider::AppliedIdentifier;
use crate::resolved_graph::{ExpandedGraphResolutionError, ResolvedExpandedGraph};
use crate::resource::{
    AbsoluteBindingAddress, Directives, PreventDestroySource, ResolvedDependencies,
    ResolvedResourceId, StateDependencyKind, StateDestroyDependencies,
};
#[cfg(test)]
use crate::row_protection::declared_to_row;
use crate::row_protection::{
    DeclaredProtections, DeletableRow, RowDeletionProtection, same_address,
};
use crate::schema::SchemaRegistry;

/// An address in the persisted row namespace, never a declared address.
///
/// ```compile_fail,E0308
/// use carina_core::{resource::ResolvedResourceId, state_row_configuration::StateRowAddress};
/// fn compare(row: StateRowAddress, declared: ResolvedResourceId) -> bool {
///     row == declared
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateRowAddress(ResolvedResourceId);

impl StateRowAddress {
    pub(crate) fn from_resolved(id: ResolvedResourceId) -> Self {
        Self(id)
    }

    pub fn from_row(row: &PlanningStateRow) -> Self {
        Self(row.resolved_id().clone())
    }

    pub fn from_refresh_row(row: &crate::differ::Orphan) -> Self {
        Self(
            ResolvedResourceId::try_new(row.current().id().clone())
                .expect("refresh rows have resolved addresses"),
        )
    }

    pub fn as_resolved(&self) -> &ResolvedResourceId {
        &self.0
    }
}

impl fmt::Display for StateRowAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

/// Configuration describes ordering only when the address is neither a source
/// nor a destination of an effective explicit or automatic move, ignoring provider
/// instances. Otherwise delete ordering comes only from dependencies recorded in state.
fn row_described_by_configuration(
    id: &ResolvedResourceId,
    moves: &ResolvedMovePairs,
) -> Option<StateRowAddress> {
    (!moves
        .iter()
        .any(|edge| same_address(edge.from(), id) || same_address(edge.to(), id)))
    .then(|| StateRowAddress(id.clone()))
}

/// A declaration's policy and binding after its row claim has been resolved.
#[derive(Debug, Clone)]
pub struct StateRowClaim {
    pub(crate) directives: Directives,
    pub(crate) binding: Option<AbsoluteBindingAddress>,
    pub(crate) protection: Option<PreventDestroySource>,
}

impl StateRowClaim {
    pub fn preferred(claims: &[Self]) -> Option<&Self> {
        claims
            .iter()
            .filter(|claim| claim.protection.is_some())
            .min_by_key(|claim| match claim.protection {
                Some(PreventDestroySource::ExplicitDirective) => 0,
                Some(PreventDestroySource::SchemaDefault) => 1,
                None => 2,
            })
    }

    pub fn directives(&self) -> &Directives {
        &self.directives
    }

    pub fn binding(&self) -> Option<&AbsoluteBindingAddress> {
        self.binding.as_ref()
    }

    pub fn protection(&self) -> Option<PreventDestroySource> {
        self.protection
    }
}

/// Configuration ordering describes a row only when its address is neither a
/// source nor a destination of an effective explicit or automatic move, ignoring
/// provider instances. Rows named by moves use only dependencies recorded in state.
struct StateRowOrdering {
    directives: Directives,
    binding: Option<AbsoluteBindingAddress>,
    dependencies: Vec<(StateRowAddress, StateDependencyKind)>,
    explicit_dependencies: BTreeSet<StateRowAddress>,
}

/// A wait's target and explicit edges use persisted row addresses.
struct StateRowWait {
    id: ResolvedResourceId,
    target: StateRowAddress,
    explicit_dependencies: BTreeSet<StateRowAddress>,
}

/// Configuration claims and ordering resolved once for destroy.
pub struct StateRowConfiguration {
    protections: DeclaredProtections,
    ordering: HashMap<StateRowAddress, StateRowOrdering>,
    waits: Vec<StateRowWait>,
    kept_targets: BTreeSet<ResolvedResourceId>,
}

impl StateRowConfiguration {
    pub fn resolve<E>(
        graph: &ResolvedExpandedGraph<E, ResolvedDeferredForPhase>,
        moves: &ResolvedMovePairs,
        other_instance_matches: &crate::identifier::OtherInstanceMatches,
        persisted_rows: &BTreeSet<StateRowAddress>,
        schemas: &SchemaRegistry,
    ) -> Result<Self, ExpandedGraphResolutionError> {
        let sorted_resources = sort_resources_by_dependencies(&graph.configuration().resources)
            .map_err(|cycle| ExpandedGraphResolutionError::ResourceDependencyCycle { cycle })?;
        let mut waits = Vec::new();
        for wait in &graph.configuration().wait_bindings {
            let wait = graph.resolve_wait_binding(wait)?;
            let Some(target) = row_described_by_configuration(wait.target_id.id(), moves) else {
                continue;
            };
            waits.push(StateRowWait {
                id: wait.id.as_resolved().clone(),
                target,
                explicit_dependencies: wait
                    .explicit_dependencies
                    .iter()
                    .filter_map(|id| row_described_by_configuration(id, moves))
                    .collect(),
            });
        }
        let protections = DeclaredProtections::new(
            &sorted_resources,
            graph.configuration().deferred_for_expressions(),
            moves,
            other_instance_matches,
            schemas,
        );
        let mut ordering = HashMap::new();
        let mut described_by_configuration = Vec::new();
        for resource in &sorted_resources {
            let Some(declared) = ResolvedResourceId::try_new(resource.id.clone()) else {
                continue;
            };
            if row_described_by_configuration(&declared, moves).is_some() {
                described_by_configuration.push((declared, resource));
            }
        }
        // Ordering matches addresses without provider instances. Claims retain
        // the mapped row's exact instance, and deletes use the persisted instance.
        for address in persisted_rows {
            let row_id = address.as_resolved();
            let Some((_, resource)) = described_by_configuration
                .iter()
                .find(|(declared, _)| same_address(declared, row_id))
            else {
                continue;
            };
            let mut resource = (*resource).clone();
            resource.id = row_id.as_inner().clone();
            resource.directives.provider_instance = row_id.provider_instance.clone();
            let resource = graph.resolve_resource(resource, schemas)?;
            let dependencies = [
                resource.state_value_destroy_dependencies(),
                resource.state_explicit_destroy_dependencies(),
            ]
            .into_iter()
            .flat_map(|dependencies| {
                dependencies.iter().filter_map(move |id| {
                    row_described_by_configuration(id, moves).map(|dependency| {
                        (
                            dependency,
                            dependencies
                                .kind(id)
                                .expect("projected dependency has a kind"),
                        )
                    })
                })
            })
            .collect();
            let explicit_dependencies = resource
                .explicit_dependencies()
                .iter()
                .filter_map(|id| row_described_by_configuration(id, moves))
                .collect();
            ordering.insert(
                address.clone(),
                StateRowOrdering {
                    directives: resource.directives.clone(),
                    binding: resource.binding.clone(),
                    dependencies,
                    explicit_dependencies,
                },
            );
        }
        let kept_targets = graph
            .configuration()
            .resources
            .iter()
            .map(|resource| &resource.id)
            .chain(
                graph
                    .configuration()
                    .data_sources
                    .iter()
                    .map(|source| &source.id),
            )
            .filter_map(|id| ResolvedResourceId::try_new(id.clone()))
            .collect();
        Ok(Self {
            protections,
            ordering,
            waits,
            kept_targets,
        })
    }

    pub fn claimed_addresses(&self) -> impl Iterator<Item = &StateRowAddress> {
        self.protections.claimed_addresses()
    }

    pub fn claims(&self, address: &StateRowAddress) -> &[StateRowClaim] {
        self.protections.claims(address)
    }

    #[cfg(test)]
    pub fn declared_protections(&self) -> &DeclaredProtections {
        &self.protections
    }

    pub fn deletion_permit(
        &self,
        orphan: &Orphan,
        schemas: &SchemaRegistry,
    ) -> Result<DeletableRow, RowDeletionProtection> {
        self.protections.deletion_permit(orphan, schemas)
    }

    pub(crate) fn delete_effect(
        &self,
        permit: &DeletableRow,
        row: &PlanningStateRow,
        identifier: AppliedIdentifier,
    ) -> Effect {
        assert!(permit.matches_row(row));
        let address = StateRowAddress::from_resolved(permit.as_resolved().clone());
        let mut dependencies = row.dependency_bindings().clone();
        dependencies.extend_projected(&StateDestroyDependencies::without_recorded_kinds(
            row.directives().depends_on.clone(),
        ));
        let mut explicit_dependencies: ResolvedDependencies =
            row.directives().depends_on.iter().cloned().collect();
        let (mut directives, binding) = match self.ordering.get(&address) {
            Some(metadata) => {
                for (dependency, kind) in &metadata.dependencies {
                    dependencies.extend_projected(
                        &StateDestroyDependencies::from_graph_projection(
                            std::iter::once(dependency.as_resolved().clone()),
                            *kind,
                        ),
                    );
                }
                explicit_dependencies.extend(
                    metadata
                        .explicit_dependencies
                        .iter()
                        .map(|id| id.as_resolved().clone()),
                );
                (metadata.directives.clone(), metadata.binding.clone())
            }
            None => (row.directives().into(), row.binding().cloned()),
        };
        directives.provider_instance = address.as_resolved().provider_instance.clone();
        Effect::Delete {
            id: address.as_resolved().clone(),
            identifier,
            generation: EffectGeneration::Current,
            directives,
            binding,
            dependencies: dependencies.into(),
            explicit_dependencies,
            blocked_by_updates: ResolvedDependencies::default(),
        }
    }

    pub(crate) fn kept_targets(
        &self,
        destroyed: &HashSet<StateRowAddress>,
        rows: &PlanningStateRows,
    ) -> KeptDestroyTargets {
        let destroyed: HashSet<_> = destroyed.iter().map(StateRowAddress::as_resolved).collect();
        self.kept_targets
            .iter()
            .cloned()
            .chain(
                rows.iter()
                    .filter(|row| row.current_kind() != PlanningCurrentKind::None)
                    .map(|row| row.resolved_id().clone()),
            )
            .filter(|id| !destroyed.contains(id))
            .collect()
    }

    pub(crate) fn wait_aliases(&self, delete_effects: &[Effect]) -> Vec<DestroyWaitAlias> {
        let delete_dependencies: Vec<_> = delete_effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Delete {
                    id, dependencies, ..
                } => Some((id.clone(), dependencies.to_resolved_dependencies())),
                _ => None,
            })
            .collect();
        let destroyed: HashSet<_> = delete_dependencies.iter().map(|(id, _)| id).collect();
        self.waits
            .iter()
            .filter(|wait| destroyed.contains(wait.target.as_resolved()))
            .filter_map(|wait| {
                let consumers: BTreeSet<_> = delete_dependencies
                    .iter()
                    .filter(|(id, dependencies)| {
                        id != wait.target.as_resolved() && dependencies.contains(&wait.id)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                DestroyWaitAlias::new(
                    wait.id.clone(),
                    wait.target.as_resolved().clone(),
                    wait.explicit_dependencies
                        .iter()
                        .map(|id| id.as_resolved().clone())
                        .collect(),
                    consumers.into_iter().collect(),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::MoveEdge;
    use crate::plan::Plan;
    use crate::resource::{PersistedDirectives, Resource, absolute_binding_address_for_test};

    fn id(name: &str) -> ResolvedResourceId {
        ResolvedResourceId::with_provider_identity(
            "mock",
            "test.Resource",
            crate::resource::ResourceIdentity::try_from(name.to_owned()).unwrap(),
            None,
        )
    }

    fn moves(pairs: &[(&str, &str)]) -> ResolvedMovePairs {
        let mut plan: Plan = Plan::new();
        for &(from, to) in pairs {
            plan.add(Effect::Move(MoveEdge::for_test(id(from), id(to), None)));
        }
        ResolvedMovePairs::from_saved_plan(plan.move_effects())
    }

    fn applied_row(name: &str, dependencies: StateDestroyDependencies) -> PlanningStateRow {
        PlanningStateRow::from_persisted(
            id(name),
            Some(AppliedIdentifier::new("stored-id").unwrap()),
            PlanningCurrentKind::Applied,
            Some(absolute_binding_address_for_test(name)),
            PersistedDirectives::default(),
            dependencies,
            Vec::new(),
        )
    }

    #[test]
    fn a_chain_is_projected_one_hop() {
        let moves = moves(&[("old", "o2"), ("o2", "new")]);
        assert_eq!(declared_to_row(&id("new"), &moves).as_resolved(), &id("o2"));
        assert_eq!(declared_to_row(&id("o2"), &moves).as_resolved(), &id("old"));
        assert_eq!(
            declared_to_row(&id("old"), &moves).as_resolved(),
            &id("old")
        );
    }

    #[test]
    fn configuration_describes_only_addresses_outside_moves_ignoring_provider_instance() {
        let moves = moves(&[("old", "o2"), ("o2", "new")]);
        for instance in [None, Some("second".to_owned())] {
            // Source only, destination only, both, and neither.
            for (name, described) in [("old", false), ("new", false), ("o2", false), ("u", true)] {
                let declared = ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.Resource",
                    name,
                    instance.clone(),
                );
                assert_eq!(
                    row_described_by_configuration(&declared, &moves),
                    described.then(|| StateRowAddress(declared.clone())),
                    "{declared:?}",
                );
            }
        }
    }

    #[test]
    fn moved_claim_retains_the_persisted_provider_instance() {
        for instance in [None, Some("second")] {
            let source = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Resource",
                "old",
                instance.map(str::to_owned),
            );
            let destination = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Resource",
                "new",
                instance.map(str::to_owned),
            );
            let mut plan: Plan = Plan::new();
            plan.add(Effect::Move(MoveEdge::for_test(
                source.clone(),
                destination.clone(),
                None,
            )));
            let moves = ResolvedMovePairs::from_saved_plan(plan.move_effects());
            assert_eq!(declared_to_row(&destination, &moves).as_resolved(), &source);
            let other_instance = if instance.is_some() {
                None
            } else {
                Some("second")
            };
            let other_destination = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Resource",
                "new",
                other_instance.map(str::to_owned),
            );
            assert_eq!(
                declared_to_row(&other_destination, &moves).as_resolved(),
                &other_destination,
            );
            let declared_source = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Resource",
                "old",
                other_instance.map(str::to_owned),
            );
            assert_eq!(
                declared_to_row(&declared_source, &moves).as_resolved(),
                &declared_source,
            );
            let unmoved = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.Resource",
                "unmoved",
                instance.map(str::to_owned),
            );
            assert_eq!(declared_to_row(&unmoved, &moves).as_resolved(), &unmoved);
        }
    }

    #[test]
    fn move_protection_only_adds_protection_to_every_address_in_the_connected_group() {
        for (pairs, connected) in [
            (
                &[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e")][..],
                &["a", "b", "c", "d", "e"][..],
            ),
            (&[("a", "b"), ("b", "a")][..], &["a", "b"][..]),
            (
                &[("a", "b"), ("b", "c"), ("c", "a")][..],
                &["a", "b", "c"][..],
            ),
            (&[("a", "c"), ("b", "c")][..], &["a", "b", "c"][..]),
            (&[("a", "b"), ("a", "c")][..], &["a", "b", "c"][..]),
        ] {
            let pairs: Vec<_> = pairs
                .iter()
                .copied()
                .chain([("other", "other_new")])
                .collect();
            let moves = moves(&pairs);
            let names = ["a", "b", "c", "d", "e", "other", "other_new", "unmoved"];
            for &name in connected {
                for protected in [false, true] {
                    for instance in [None, Some("second".to_owned())] {
                        let declared = ResolvedResourceId::with_provider_identity(
                            "mock",
                            "test.Resource",
                            name,
                            instance.clone(),
                        );
                        let mut resource = Resource::from_id(declared.as_inner().clone());
                        resource.directives = resource.directives.with_prevent_destroy(protected);
                        resource.directives.provider_instance = instance.clone();
                        let graph = crate::resolved_graph::resolve_expanded_graph(
                            crate::parser::ExpandedInferredFile {
                                resources: vec![resource],
                                ..Default::default()
                            }
                            .into(),
                        )
                        .unwrap();
                        let configuration = StateRowConfiguration::resolve(
                            &graph,
                            &moves,
                            &crate::identifier::OtherInstanceMatches::empty(),
                            &names
                                .map(|name| StateRowAddress(id(name)))
                                .into_iter()
                                .collect(),
                            &SchemaRegistry::new(),
                        )
                        .unwrap();
                        // #4936: group protection ignores provider instances; claims stay exact.
                        let protects_group = protected;
                        let move_protection = |row| {
                            configuration.declared_protections().for_row(&id(row), None)
                                .filter(|protection| matches!(protection.reason, crate::row_protection::DeclaredProtectionReason::MoveConnected { .. }))
                                .map(|protection| protection.source)
                        };
                        for row in names {
                            assert_eq!(
                                move_protection(row),
                                (protects_group && connected.contains(&row))
                                    .then_some(PreventDestroySource::ExplicitDirective),
                                "{pairs:?}, {declared:?}, protected={protected}, {row}",
                            );
                        }
                        assert_eq!(
                            names
                                .iter()
                                .filter(|row| move_protection(row).is_some())
                                .count(),
                            if protects_group { connected.len() } else { 0 },
                            "{pairs:?}, {declared:?}, protected={protected}",
                        );
                        assert_eq!(
                            configuration.claimed_addresses().collect::<Vec<_>>(),
                            [&declared_to_row(&declared, &moves)],
                            "added protection must not add claims",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn claims_use_rows_while_kept_targets_keep_declared_addresses() {
        let query_id =
            ResolvedResourceId::with_provider_identity("mock", "test.Data", "query", None);
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile {
                resources: vec![
                    Resource::from_id(id("new").as_inner().clone()).with_root_binding("new"),
                    Resource::from_id(id("o2").as_inner().clone()).with_root_binding("o2"),
                ],
                data_sources: vec![crate::resource::DataSource::with_provider(
                    "mock",
                    "test.Data",
                    "query",
                    None,
                )],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let configuration = StateRowConfiguration::resolve(
            &graph,
            &moves(&[("old", "o2"), ("o2", "new")]),
            &crate::identifier::OtherInstanceMatches::empty(),
            &["old", "o2"]
                .map(|name| StateRowAddress(id(name)))
                .into_iter()
                .collect(),
            &SchemaRegistry::new(),
        )
        .unwrap();
        assert_eq!(
            configuration
                .claimed_addresses()
                .map(StateRowAddress::as_resolved)
                .collect::<Vec<_>>(),
            [&id("o2"), &id("old")],
        );
        assert!(configuration.ordering.is_empty());
        assert_eq!(
            configuration.kept_targets(&HashSet::new(), &PlanningStateRows::default()),
            [id("new"), id("o2"), query_id.clone()]
                .into_iter()
                .collect(),
        );
        let mut directives = PersistedDirectives::default();
        directives.force_delete = true;
        directives.depends_on =
            crate::resource::PersistedDestroyDependencies::from_test_dependencies([id("old")]);
        let row = PlanningStateRow::from_persisted(
            id("o2"),
            Some(AppliedIdentifier::new("stored-id").unwrap()),
            PlanningCurrentKind::Applied,
            Some(absolute_binding_address_for_test("stored")),
            directives,
            StateDestroyDependencies::from_test_dependencies([id("new")]),
            Vec::new(),
        );
        let rows = [
            row.clone(),
            applied_row("old", StateDestroyDependencies::default()),
            applied_row("orphan", StateDestroyDependencies::default()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            configuration.kept_targets(
                &[StateRowAddress(id("old")), StateRowAddress(id("o2"))]
                    .into_iter()
                    .collect(),
                &rows,
            ),
            [id("new"), id("orphan"), query_id].into_iter().collect(),
        );
        let effect = configuration.delete_effect(
            &DeclaredProtections::force_delete(row.resolved_id()),
            &row,
            AppliedIdentifier::new("stored-id").unwrap(),
        );
        assert!(matches!(effect, Effect::Delete {
            directives, binding, dependencies, explicit_dependencies, ..
        } if directives.force_delete
            && binding == Some(absolute_binding_address_for_test("stored"))
            && dependencies.contains(&id("new"))
            && dependencies.contains(&id("old"))
            && dependencies.len() == 2
            && explicit_dependencies == [id("old")].into_iter().collect()));

        let current =
            crate::resource::SnapshotState::existing(id("o2").into_inner(), HashMap::new())
                .with_identifier("stored-id");
        let plan = crate::planning_state::DestroyPlan::from_state(
            [DeclaredProtections::force_delete(&id("o2"))]
                .into_iter()
                .collect(),
            &HashMap::from([(
                id("o2").into_inner(),
                crate::resource::Current::from_snapshot(current),
            )]),
            &rows,
            &configuration,
            &SchemaRegistry::new(),
        )
        .unwrap();
        let scheduler = crate::executor::DeleteScheduler::for_destroy(&plan).unwrap();
        assert!(
            scheduler.analysis().unresolved_delete_ordering().is_empty(),
            "recorded dependencies on moved declaration IDs must remain known targets",
        );
    }

    #[test]
    fn configuration_ordering_drops_moved_value_and_explicit_dependencies() {
        let mut consumer = Resource::from_id(id("x").as_inner().clone()).with_root_binding("x");
        for target in ["old", "new", "o2", "steady"] {
            consumer
                .dependencies
                .value_bindings
                .insert(absolute_binding_address_for_test(target));
        }
        consumer.dependencies.depends_on = ["old", "new", "o2", "steady"]
            .map(absolute_binding_address_for_test)
            .into_iter()
            .collect();
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile {
                resources: vec![
                    Resource::from_id(id("old").as_inner().clone()).with_root_binding("old"),
                    Resource::from_id(id("new").as_inner().clone()).with_root_binding("new"),
                    Resource::from_id(id("o2").as_inner().clone()).with_root_binding("o2"),
                    Resource::from_id(id("steady").as_inner().clone()).with_root_binding("steady"),
                    consumer,
                ],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let moves = moves(&[("old", "o2"), ("o2", "new")]);
        let configuration = StateRowConfiguration::resolve(
            &graph,
            &moves,
            &crate::identifier::OtherInstanceMatches::empty(),
            &[StateRowAddress(id("x"))].into_iter().collect(),
            &SchemaRegistry::new(),
        )
        .unwrap();
        let metadata = &configuration.ordering[&StateRowAddress(id("x"))];
        assert_eq!(metadata.dependencies.len(), 2);
        assert!(
            metadata
                .dependencies
                .iter()
                .all(|(dependency, _)| dependency.as_resolved() == &id("steady"))
        );
        assert_eq!(
            metadata
                .explicit_dependencies
                .iter()
                .map(StateRowAddress::as_resolved)
                .collect::<Vec<_>>(),
            [&id("steady")],
        );
        let row = applied_row(
            "x",
            StateDestroyDependencies::from_test_dependencies([id("o2")]),
        );
        let Effect::Delete {
            dependencies,
            explicit_dependencies,
            ..
        } = configuration.delete_effect(
            &DeclaredProtections::force_delete(row.resolved_id()),
            &row,
            AppliedIdentifier::new("stored-id").unwrap(),
        )
        else {
            panic!("expected one delete");
        };
        assert_eq!(
            dependencies.to_resolved_dependencies(),
            [id("o2"), id("steady")].into_iter().collect(),
            "recorded dependencies survive even when their declaration moved",
        );
        assert_eq!(explicit_dependencies, [id("steady")].into_iter().collect());
    }

    #[test]
    fn waits_only_use_targets_and_explicit_dependencies_described_by_configuration() {
        for (target, pairs, row) in [
            ("old", &[("old", "new")][..], "old"),
            ("new", &[("old", "new")][..], "old"),
            ("new", &[("old", "o2"), ("o2", "new")][..], "o2"),
            ("o2", &[("old", "o2"), ("o2", "new")][..], "old"),
            ("steady", &[("old", "o2"), ("o2", "new")][..], "steady"),
        ] {
            let binding = absolute_binding_address_for_test;
            let consumer = Resource::from_id(id("x").as_inner().clone())
                .with_root_binding("x")
                .with_attribute(
                    "comment",
                    crate::resource::Value::root_resource_ref("ready", "identifier", vec![]),
                );
            let graph = crate::resolved_graph::resolve_expanded_graph(
                crate::parser::ExpandedInferredFile {
                    resources: vec![
                        Resource::from_id(id("old").as_inner().clone()).with_root_binding("old"),
                        Resource::from_id(id("new").as_inner().clone()).with_root_binding("new"),
                        Resource::from_id(id("o2").as_inner().clone()).with_root_binding("o2"),
                        Resource::from_id(id("steady").as_inner().clone())
                            .with_root_binding("steady"),
                        Resource::from_id(id("explicit").as_inner().clone())
                            .with_root_binding("explicit"),
                        consumer,
                    ],
                    wait_bindings: vec![crate::parser::WaitBinding {
                        binding: binding("ready"),
                        target: binding(target),
                        until_raw: format!("{target}.ready == true"),
                        until_predicate: crate::parser::UntilPredicateAst {
                            root: binding(target),
                            attribute_segments: vec!["ready".into()],
                            rhs: crate::resource::Value::Concrete(
                                crate::resource::ConcreteValue::Bool(true),
                            )
                            .try_into()
                            .unwrap(),
                        },
                        timeout_secs: None,
                        depends_on: [
                            binding("old"),
                            binding("new"),
                            binding("o2"),
                            binding("explicit"),
                        ]
                        .into_iter()
                        .collect(),
                        line: 1,
                        declaration: Default::default(),
                    }],
                    ..Default::default()
                }
                .into(),
            )
            .unwrap();
            let moves = moves(pairs);
            let configuration = StateRowConfiguration::resolve(
                &graph,
                &moves,
                &crate::identifier::OtherInstanceMatches::empty(),
                &["x", row, "orphan"]
                    .map(|name| StateRowAddress(id(name)))
                    .into_iter()
                    .collect(),
                &SchemaRegistry::new(),
            )
            .unwrap();
            let wait_id = graph
                .resolve_wait_binding(&graph.configuration().wait_bindings[0])
                .unwrap()
                .id;
            let recorded_dependencies =
                StateDestroyDependencies::from_test_dependencies([wait_id.as_resolved().clone()]);
            let delete = |row: &PlanningStateRow| {
                configuration.delete_effect(
                    &DeclaredProtections::force_delete(row.resolved_id()),
                    row,
                    AppliedIdentifier::new("stored-id").unwrap(),
                )
            };
            let target_row = applied_row(row, recorded_dependencies.clone());
            assert!(
                configuration
                    .wait_aliases(&[
                        delete(&applied_row("x", StateDestroyDependencies::default())),
                        delete(&target_row),
                    ])
                    .is_empty(),
                "raw wait references and the wait's own target must not add consumers"
            );
            let aliases = configuration.wait_aliases(&[
                delete(&applied_row("x", recorded_dependencies.clone())),
                delete(&applied_row("orphan", recorded_dependencies)),
                delete(&target_row),
            ]);
            if target != "steady" {
                assert!(
                    aliases.is_empty(),
                    "moved wait target {target} must not have an alias"
                );
                continue;
            }
            let [alias] = aliases.as_slice() else {
                panic!("expected one wait alias")
            };
            assert_eq!(alias.target_id, id("steady"));
            assert_eq!(
                alias.explicit_dependencies,
                [id("explicit")].into_iter().collect()
            );
            assert_eq!(
                alias.consumers.iter().collect::<Vec<_>>(),
                [&id("orphan"), &id("x")]
            );
        }
    }

    #[test]
    fn declarations_without_rows_are_not_resolved() {
        use crate::resource::{ParsedIgnorePath, ParsedIgnorePathSegment};

        let mut unresolvable = Resource::from_id(id("unapplied").into_inner());
        unresolvable.directives.ignore_changes = vec![ParsedIgnorePath::new(vec![
            ParsedIgnorePathSegment::Attribute("missing".into()),
        ])];
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile {
                resources: vec![
                    Resource::from_id(id("stored").into_inner()),
                    unresolvable.clone(),
                ],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let schemas = SchemaRegistry::new();
        assert!(graph.resolve_resource(unresolvable, &schemas).is_err());
        let row = applied_row("stored", StateDestroyDependencies::default());
        let configuration = StateRowConfiguration::resolve(
            &graph,
            &moves(&[]),
            &crate::identifier::OtherInstanceMatches::empty(),
            &[StateRowAddress::from_row(&row)].into_iter().collect(),
            &schemas,
        )
        .unwrap();
        assert_eq!(configuration.ordering.len(), 1);
        assert!(
            configuration
                .ordering
                .contains_key(&StateRowAddress::from_row(&row))
        );
        assert_eq!(
            configuration
                .claims(&StateRowAddress(id("unapplied")))
                .len(),
            1
        );
    }

    #[test]
    fn ordering_ignores_provider_instance_while_claims_match_it_exactly() {
        let stored_id = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.Resource",
            "stored",
            Some("old".into()),
        );
        let declared_id = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.Resource",
            "stored",
            Some("new".into()),
        );
        let mut declared =
            Resource::from_id(declared_id.as_inner().clone()).with_root_binding("configured");
        declared.directives.force_delete = true;
        declared.directives = declared.directives.with_prevent_destroy(true);
        declared.directives.provider_instance = Some("new".into());
        declared
            .dependencies
            .value_bindings
            .insert(absolute_binding_address_for_test("value"));
        declared.dependencies.depends_on = [absolute_binding_address_for_test("explicit")]
            .into_iter()
            .collect();
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile {
                resources: vec![
                    declared,
                    Resource::from_id(id("value").into_inner()).with_root_binding("value"),
                    Resource::from_id(id("explicit").into_inner()).with_root_binding("explicit"),
                ],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let row = PlanningStateRow::from_persisted(
            stored_id.clone(),
            Some(AppliedIdentifier::new("stored-id").unwrap()),
            PlanningCurrentKind::Applied,
            Some(absolute_binding_address_for_test("persisted")),
            PersistedDirectives::default(),
            StateDestroyDependencies::from_test_dependencies([id("persisted-dependency")]),
            Vec::new(),
        );
        let configuration = StateRowConfiguration::resolve(
            &graph,
            &moves(&[]),
            &crate::identifier::OtherInstanceMatches::empty(),
            &[StateRowAddress::from_row(&row)].into_iter().collect(),
            &SchemaRegistry::new(),
        )
        .unwrap();
        assert!(
            configuration
                .claims(&StateRowAddress::from_row(&row))
                .is_empty()
        );
        assert_eq!(
            configuration.claims(&StateRowAddress(declared_id))[0].protection(),
            Some(PreventDestroySource::ExplicitDirective)
        );
        let Effect::Delete {
            id: effect_id,
            directives,
            binding,
            dependencies,
            explicit_dependencies,
            ..
        } = configuration.delete_effect(
            &DeclaredProtections::force_delete(row.resolved_id()),
            &row,
            AppliedIdentifier::new("stored-id").unwrap(),
        )
        else {
            panic!("expected one delete");
        };
        assert_eq!(effect_id, stored_id);
        assert!(directives.force_delete);
        assert_eq!(directives.provider_instance.as_deref(), Some("old"));
        assert_eq!(
            binding,
            Some(absolute_binding_address_for_test("configured"))
        );
        assert_eq!(
            dependencies.to_resolved_dependencies(),
            [id("value"), id("explicit"), id("persisted-dependency")]
                .into_iter()
                .collect()
        );
        assert_eq!(
            explicit_dependencies,
            [id("explicit")].into_iter().collect()
        );
    }

    #[test]
    fn configuration_self_dependencies_still_fail_dependency_sorting() {
        let mut resource = Resource::from_id(id("x").into_inner()).with_root_binding("x");
        resource
            .dependencies
            .value_bindings
            .insert(absolute_binding_address_for_test("x"));
        resource.dependencies.depends_on = [absolute_binding_address_for_test("x")]
            .into_iter()
            .collect();
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedInferredFile {
                resources: vec![resource],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let row = applied_row("x", StateDestroyDependencies::default());
        let result = StateRowConfiguration::resolve(
            &graph,
            &moves(&[]),
            &crate::identifier::OtherInstanceMatches::empty(),
            &[StateRowAddress::from_row(&row)].into_iter().collect(),
            &SchemaRegistry::new(),
        );
        assert!(matches!(result,
            Err(ExpandedGraphResolutionError::ResourceDependencyCycle { cycle })
            if cycle == "Circular dependency detected: x -> x"
        ));
    }
}
