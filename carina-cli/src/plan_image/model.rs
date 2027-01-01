use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use carina_core::classified_plan::{ClassifiedSchedule, PlanAction};
use carina_core::detail_rows::OtherChanges;
use carina_core::executor::{PlanSchedulerPhase, UnresolvedResource};
use carina_core::identifier::anonymous_identity_discriminator;
use carina_core::plan::ReplaceDisplayInfo;
use carina_core::plan_tree::build_dependency_graph_from_actions;
use carina_core::resource::{
    EphemeralId, ExpansionTrace, LiveComposition, ModuleSource, PersistentId, ResolvedResource,
    ResolvedResourceId, ResourceId, ResourceIdentity,
};

use crate::plan_summary::{PlanChangeSummary, PlanEffectSummaryPart};

#[derive(Clone, Copy)]
pub struct StateMetadata<'a> {
    pub lineage: &'a str,
    pub serial: u64,
}

/// Images require a classified schedule, which cannot expose raw read effects.
///
/// ```compile_fail,E0308
/// use carina_cli::{plan_image::PlanImageInput, plan_summary::PlanChangeSummary};
/// use carina_core::replacement::ScheduledPlan;
/// fn raw<'a>(scheduled: &'a ScheduledPlan<'a>, summary: &'a PlanChangeSummary) {
///     let _ = PlanImageInput {
///         scheduled,
///         desired_resources: &[],
///         unresolved_resources: &[],
///         compositions: &[],
///         expansion_trace: None,
///         state: None,
///         summary,
///     };
/// }
/// ```
#[derive(Clone, Copy)]
pub struct PlanImageInput<'a> {
    pub scheduled: &'a ClassifiedSchedule<'a>,
    pub desired_resources: &'a [ResolvedResource],
    /// Identity-resolved snapshots from before value/reference resolution.
    /// The executor scheduler uses these to reconstruct apply-order edges.
    pub unresolved_resources: &'a [UnresolvedResource],
    pub compositions: &'a [LiveComposition],
    pub expansion_trace: Option<&'a ExpansionTrace>,
    pub state: Option<StateMetadata<'a>>,
    pub summary: &'a PlanChangeSummary,
}

/// Variant order defines the layout ordering.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum GraphNodeId {
    Effect(usize),
    CollapsedModule(EphemeralId),
    Unchanged(ResolvedResourceId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum EffectKind {
    Read,
    Create,
    ResumeCreate,
    Update,
    Replace,
    Delete,
    Import,
    Remove,
    Move,
    Release,
    Wait,
    DeferredCreate,
    DeferredReplace,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum BlastKind {
    Replace,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlastSource {
    pub id: GraphNodeId,
    pub label: String,
    pub kind: BlastKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphNode {
    pub id: GraphNodeId,
    pub label: String,
    pub resource_type: String,
    pub anonymous_discriminator: Option<String>,
    pub kind: EffectKind,
    pub attribute_names: Vec<String>,
    pub note: Option<String>,
    pub module: Option<EphemeralId>,
    pub affected_by: Vec<BlastSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphEdge {
    /// Edge source. For ordering edges this effect runs first; for reference
    /// edges this resource is the referenced dependency.
    pub from: GraphNodeId,
    /// Edge target. For ordering edges this effect runs later; for reference
    /// edges this resource contains the reference.
    pub to: GraphNodeId,
    pub highlight: Option<BlastKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogicalEdge {
    /// Referenced dependency.
    pub dependency: GraphNodeId,
    /// Resource that references `dependency`.
    pub dependent: GraphNodeId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModuleGroup {
    pub id: EphemeralId,
    pub label: String,
    pub source_path: Option<String>,
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StateSummary {
    pub lineage: String,
    pub serial: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphChangeSummary {
    effect_parts: Vec<PlanEffectSummaryPart>,
    export_change_count: usize,
    persisted_directive_change_count: usize,
    residual_deferred_for_count: usize,
    has_changes: bool,
}

impl GraphChangeSummary {
    fn from_plan_summary(summary: &PlanChangeSummary) -> Self {
        Self {
            effect_parts: summary.effect_parts().to_vec(),
            export_change_count: summary.export_change_count(),
            persisted_directive_change_count: summary.persisted_directive_change_count(),
            residual_deferred_for_count: summary.residual_deferred_for_count(),
            has_changes: summary.has_changes(),
        }
    }

    pub(crate) fn has_changes(&self) -> bool {
        self.has_changes
    }

    pub(crate) fn effect_parts(&self) -> &[PlanEffectSummaryPart] {
        &self.effect_parts
    }

    pub(crate) fn export_change_count(&self) -> usize {
        self.export_change_count
    }

    pub(crate) fn persisted_directive_change_count(&self) -> usize {
        self.persisted_directive_change_count
    }

    pub(crate) fn residual_deferred_for_count(&self) -> usize {
        self.residual_deferred_for_count
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompletedReadInfo {
    pub label: String,
    pub attributes: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphModel {
    pub completed_reads: Vec<CompletedReadInfo>,
    pub nodes: Vec<GraphNode>,
    pub ordering_edges: Vec<GraphEdge>,
    pub reference_edges: Vec<GraphEdge>,
    pub logical_edges: Vec<LogicalEdge>,
    pub modules: Vec<ModuleGroup>,
    pub state: Option<StateSummary>,
    pub summary: GraphChangeSummary,
    node_indices: HashMap<GraphNodeId, usize>,
}

impl GraphModel {
    pub(crate) fn node(&self, id: &GraphNodeId) -> Option<&GraphNode> {
        super::layout::work::visit();
        self.node_indices.get(id).map(|index| &self.nodes[*index])
    }
}

#[derive(Clone)]
struct ModuleInfo {
    id: EphemeralId,
    label: String,
    source_path: Option<String>,
}

pub(crate) fn build_model(input: PlanImageInput<'_>) -> GraphModel {
    let plan = input.scheduled.plan();
    let display_effects = carina_core::plan_tree::DisplayEffects::for_plan(plan);
    let effects = display_effects.actions();
    let replacements: HashMap<usize, ReplaceDisplayInfo<'_>> = plan
        .replace_display_info()
        .map(|replacement| (replacement.create_idx, replacement))
        .collect();
    let replacement_deletes: HashMap<usize, usize> = replacements
        .iter()
        .map(|(create_idx, replacement)| (replacement.delete_idx, *create_idx))
        .collect();

    let changed_resource_ids: HashSet<ResourceId> = effects
        .iter()
        .filter_map(effect_owned_resource_id)
        .cloned()
        .collect();

    // Add unchanged resources as value-free synthetic Create effects only for
    // dependency analysis. Real effects stay borrowed from the plan, while
    // the shells retain just identity, binding, dependency metadata, and
    // directives. Attribute values are never cloned into this analysis view.
    let original_effect_count = display_effects.index_bound();
    let mut synthetic_effects = Vec::new();
    let mut synthetic_nodes = BTreeMap::new();
    for (resource_idx, resource) in input.desired_resources.iter().enumerate() {
        if changed_resource_ids.contains(&resource.id) {
            continue;
        }
        let id = resource.resolved_id();
        let effect_idx = original_effect_count + synthetic_effects.len();
        synthetic_effects.push(dependency_only_create(resource));
        synthetic_nodes.insert(effect_idx, (GraphNodeId::Unchanged(id), resource_idx));
    }
    let analysis_effects = effects
        .indexed()
        .chain(
            synthetic_effects
                .iter()
                .enumerate()
                .map(|(index, action)| (original_effect_count + index, action)),
        )
        .collect::<Vec<_>>();
    let mut effect_nodes = vec![None; original_effect_count + synthetic_effects.len()];
    for idx in effects.indices() {
        effect_nodes[idx] = Some(if let Some(create_idx) = replacement_deletes.get(&idx) {
            GraphNodeId::Effect(*create_idx)
        } else {
            GraphNodeId::Effect(idx)
        });
    }
    for (idx, (id, _resource_index)) in &synthetic_nodes {
        effect_nodes[*idx] = Some(id.clone());
    }
    let mut module_catalog = build_module_catalog(input.compositions, input.expansion_trace);
    for resource in input.desired_resources {
        if let Some(info) = module_from_source(resource.module_source.as_ref(), &module_catalog) {
            module_catalog.entry(info.id.clone()).or_insert(info);
        }
    }
    let mut nodes = Vec::new();
    for (idx, effect) in effects.indexed() {
        if replacement_deletes.contains_key(&idx) {
            continue;
        }
        let replacement = replacements.get(&idx).copied();
        let module = outer_module(
            effect.resource_id(),
            effect_module_source(effect),
            input.expansion_trace,
            &module_catalog,
        );
        if let Some(info) = &module {
            module_catalog
                .entry(info.id.clone())
                .or_insert_with(|| info.clone());
        }
        nodes.push(node_from_effect(idx, effect, replacement, module.as_ref()));
    }

    for (id, resource_idx) in synthetic_nodes.values() {
        let resource = &input.desired_resources[*resource_idx];
        let module = outer_module(
            &resource.id,
            resource.module_source.as_ref(),
            input.expansion_trace,
            &module_catalog,
        );
        if let Some(info) = &module {
            module_catalog
                .entry(info.id.clone())
                .or_insert_with(|| info.clone());
        }
        let label = resource_label(
            resource.binding.as_ref().map(|binding| binding.as_str()),
            &resource.id,
            module.as_ref().map(|info| info.label.as_str()),
        );
        let anonymous_discriminator = resource_anonymous_discriminator(
            resource.binding.as_ref().map(|binding| binding.as_str()),
            &resource.id,
        );
        nodes.push(GraphNode {
            id: id.clone(),
            label,
            resource_type: resource.id.display_type(),
            anonymous_discriminator,
            kind: EffectKind::Unchanged,
            attribute_names: Vec::new(),
            note: None,
            module: module.map(|info| info.id),
            affected_by: Vec::new(),
        });
    }

    for (offset, (id, key)) in plan.standalone_abandoned_deposed_generations().enumerate() {
        nodes.push(GraphNode {
            id: GraphNodeId::Effect(effect_nodes.len() + offset),
            label: id.identity_str().to_string(),
            resource_type: id.display_type(),
            anonymous_discriminator: None,
            kind: EffectKind::Remove,
            attribute_names: Vec::new(),
            note: Some(carina_core::plan_tree::abandoned_deposed_note(key)),
            module: None,
            affected_by: Vec::new(),
        });
    }

    let notice_start = effect_nodes.len() + plan.standalone_abandoned_deposed_generations().count();
    for (offset, object) in plan.kept_objects().iter().enumerate() {
        nodes.push(GraphNode {
            id: GraphNodeId::Effect(notice_start + offset),
            label: object.resource_id.identity_str().to_string(),
            resource_type: object.resource_id.display_type(),
            anonymous_discriminator: None,
            kind: EffectKind::Unchanged,
            attribute_names: Vec::new(),
            note: Some(object.notice()),
            module: None,
            affected_by: Vec::new(),
        });
    }

    let dependency_graph = build_dependency_graph_from_actions(
        analysis_effects.iter().copied(),
        plan.replace_display_info(),
    );
    let mut logical_edge_set = HashSet::new();
    for (dependency_idx, dependent_idx) in dependency_graph.dependency_edges() {
        let (Some(dependency), Some(dependent)) = (
            effect_nodes.get(dependency_idx).and_then(Clone::clone),
            effect_nodes.get(dependent_idx).and_then(Clone::clone),
        ) else {
            continue;
        };
        if dependency != dependent {
            logical_edge_set.insert((dependency, dependent));
        }
    }
    let mut logical_edges: Vec<_> = logical_edge_set
        .into_iter()
        .map(|(dependency, dependent)| LogicalEdge {
            dependency,
            dependent,
        })
        .collect();
    sort_logical_edges(&mut logical_edges);

    let unresolved_resources: HashMap<_, _> = input
        .desired_resources
        .iter()
        .zip(input.unresolved_resources)
        .map(|(resolved, unresolved)| (resolved.resolved_id(), unresolved))
        .collect();
    let executor_edges = input.scheduled.dependency_edges(&unresolved_resources);
    let mut ordering_edge_set = HashSet::new();
    for (parent, child) in executor_edges {
        if parent.phase == PlanSchedulerPhase::DeferredReplaceTeardown
            || child.phase == PlanSchedulerPhase::DeferredReplaceTeardown
            || replacement_deletes.contains_key(&parent.effect_index)
            || replacement_deletes.contains_key(&child.effect_index)
        {
            continue;
        }
        let (Some(from), Some(to)) = (
            effect_nodes.get(parent.effect_index).and_then(Clone::clone),
            effect_nodes.get(child.effect_index).and_then(Clone::clone),
        ) else {
            continue;
        };
        if from != to {
            ordering_edge_set.insert((from, to));
        }
    }
    let mut ordering_edges: Vec<_> = ordering_edge_set
        .into_iter()
        .map(|(from, to)| GraphEdge {
            from,
            to,
            highlight: None,
        })
        .collect();
    sort_ordering_edges(&mut ordering_edges);

    let logical_adjacency = adjacency(
        logical_edges
            .iter()
            .map(|edge| (&edge.dependency, &edge.dependent)),
    );
    let reverse_logical_adjacency = adjacency(
        logical_edges
            .iter()
            .map(|edge| (&edge.dependent, &edge.dependency)),
    );
    attach_blast_radius(&mut nodes, &logical_adjacency);

    let changed_ids: HashSet<_> = nodes
        .iter()
        .filter(|node| node.kind != EffectKind::Unchanged)
        .map(|node| node.id.clone())
        .collect();
    let downstream_of_changes = reachable(changed_ids.iter().cloned(), &logical_adjacency);
    let upstream_of_changes = reachable(changed_ids.iter().cloned(), &reverse_logical_adjacency);
    let kept_ids: HashSet<_> = nodes
        .iter()
        .filter(|node| {
            node.kind != EffectKind::Unchanged
                || node.note.is_some()
                || (downstream_of_changes.contains(&node.id)
                    && upstream_of_changes.contains(&node.id))
        })
        .map(|node| node.id.clone())
        .collect();

    let changed_modules: HashSet<_> = nodes
        .iter()
        .filter(|node| node.kind != EffectKind::Unchanged)
        .filter_map(|node| node.module.clone())
        .collect();
    let mut module_counts: HashMap<EphemeralId, usize> = HashMap::new();
    for resource in input.desired_resources {
        if let Some(info) = outer_module(
            &resource.id,
            resource.module_source.as_ref(),
            input.expansion_trace,
            &module_catalog,
        ) {
            module_catalog
                .entry(info.id.clone())
                .or_insert_with(|| info.clone());
            *module_counts.entry(info.id).or_default() += 1;
        }
    }

    let mut module_infos: Vec<_> = module_catalog.values().cloned().collect();
    module_infos.sort_by_key(module_info_sort_key);
    let mut collapse_map: HashMap<GraphNodeId, GraphNodeId> = HashMap::new();
    let mut collapsed_nodes = Vec::new();
    let mut collapsed_module_ids = HashSet::new();
    for module in &module_infos {
        if changed_modules.contains(&module.id) {
            continue;
        }
        let members: Vec<_> = nodes
            .iter()
            .filter(|node| {
                node.kind == EffectKind::Unchanged
                    && node.module.as_ref() == Some(&module.id)
                    && kept_ids.contains(&node.id)
            })
            .collect();
        if members.is_empty() {
            continue;
        }

        let collapsed_id = GraphNodeId::CollapsedModule(module.id.clone());
        let mut affected_by = members
            .iter()
            .flat_map(|node| node.affected_by.iter().cloned())
            .collect::<Vec<_>>();
        sort_and_dedup_blast_sources(&mut affected_by);
        for member in members {
            collapse_map.insert(member.id.clone(), collapsed_id.clone());
        }
        let count = module_counts[&module.id];
        collapsed_nodes.push(GraphNode {
            id: collapsed_id,
            label: format!("{} — {count} unchanged", module.label),
            resource_type: module
                .source_path
                .as_deref()
                .map(|path| format!("module {path}"))
                .unwrap_or_else(|| "module".to_string()),
            anonymous_discriminator: None,
            kind: EffectKind::Unchanged,
            attribute_names: Vec::new(),
            note: None,
            module: Some(module.id.clone()),
            affected_by,
        });
        collapsed_module_ids.insert(module.id.clone());
    }

    nodes.retain(|node| kept_ids.contains(&node.id) && !collapse_map.contains_key(&node.id));
    nodes.extend(collapsed_nodes);

    logical_edges = remap_logical_edges(logical_edges, &kept_ids, &collapse_map);
    ordering_edges = remap_ordering_edges(ordering_edges, &kept_ids, &collapse_map);

    let affected_by_id: HashMap<_, _> = nodes
        .iter()
        .map(|node| (node.id.clone(), node.affected_by.clone()))
        .collect();
    // An ordering edge already explains the visible relationship, even when
    // delete semantics make it run opposite to the logical reference.
    let ordering_pairs: HashSet<_> = ordering_edges
        .iter()
        .flat_map(|edge| {
            [
                (edge.from.clone(), edge.to.clone()),
                (edge.to.clone(), edge.from.clone()),
            ]
        })
        .collect();
    let mut reference_edges: Vec<_> = logical_edges
        .iter()
        .filter(|edge| !ordering_pairs.contains(&(edge.dependency.clone(), edge.dependent.clone())))
        .map(|edge| GraphEdge {
            from: edge.dependency.clone(),
            to: edge.dependent.clone(),
            highlight: None,
        })
        .collect();
    for edge in &mut ordering_edges {
        edge.highlight = edge_highlight(
            affected_by_id.get(&edge.from).map(Vec::as_slice),
            affected_by_id.get(&edge.to).map(Vec::as_slice),
        );
    }
    for edge in &mut reference_edges {
        edge.highlight = edge_highlight(
            affected_by_id.get(&edge.from).map(Vec::as_slice),
            affected_by_id.get(&edge.to).map(Vec::as_slice),
        );
    }

    nodes.sort_by_key(node_sort_key);
    sort_logical_edges(&mut logical_edges);
    sort_ordering_edges(&mut ordering_edges);
    sort_ordering_edges(&mut reference_edges);

    let visible_modules: HashSet<_> = nodes
        .iter()
        .filter_map(|node| node.module.clone())
        .collect();
    let modules: Vec<_> = module_infos
        .into_iter()
        .filter(|module| visible_modules.contains(&module.id))
        .map(|module| ModuleGroup {
            collapsed: collapsed_module_ids.contains(&module.id),
            id: module.id,
            label: module.label,
            source_path: module.source_path,
        })
        .collect();
    let node_indices = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id.clone(), index))
        .collect();

    let completed_reads = if input.summary.other_changes() == OtherChanges::Present {
        plan.completed_reads()
            .iter()
            .map(|read| CompletedReadInfo {
                label: format!(
                    "{} {}",
                    read.id().display_type(),
                    read.id().identity_display()
                ),
                attributes: read
                    .rendered_attributes()
                    .into_iter()
                    .map(|(key, value)| (key, value.plain().to_string()))
                    .collect(),
            })
            .collect()
    } else {
        Vec::new()
    };
    GraphModel {
        completed_reads,
        nodes,
        ordering_edges,
        reference_edges,
        logical_edges,
        modules,
        state: input.state.map(|state| StateSummary {
            lineage: state.lineage.to_string(),
            serial: state.serial,
        }),
        summary: GraphChangeSummary::from_plan_summary(input.summary),
        node_indices,
    }
}

fn effect_owned_resource_id(effect: &PlanAction) -> Option<&ResourceId> {
    match effect {
        PlanAction::DeferredRead { resource } => Some(&resource.id),
        PlanAction::Create(resource) => Some(&resource.id),
        PlanAction::ResumeCreate {
            resource,
            started_at: _,
        } => Some(&resource.id),
        PlanAction::Update {
            to,
            from: _,
            identifier: _,
            changed_attributes: _,
        } => Some(&to.id),
        PlanAction::Delete {
            id,
            identifier: _,
            generation: _,
            directives: _,
            binding: _,
            dependencies: _,
            explicit_dependencies: _,
            blocked_by_updates: _,
        } => Some(id.as_inner()),
        PlanAction::Import { id, identifier: _ } => Some(id.as_inner()),
        PlanAction::Remove { id } => Some(id.as_inner()),
        PlanAction::Move(move_edge) => Some(move_edge.to().as_inner()),
        PlanAction::ReleaseListKeys {
            id,
            attribute: _,
            key_field: _,
            keys: _,
        } => Some(id.as_inner()),
        PlanAction::Wait {
            id: _,
            target_id: _,
            until: _,
            until_surface: _,
            timeout: _,
            interval: _,
            explicit_dependencies: _,
        } => None,
        PlanAction::DeferredCreate(_) => None,
        PlanAction::DeferredReplace(_) => None,
    }
}

fn dependency_only_create(resource: &ResolvedResource) -> PlanAction {
    // Project from the resolved resource so host-owned schema witnesses stay
    // attached even though this graph-only shell deliberately drops values.
    let mut shell = resource.as_inner().clone();
    shell.attributes.clear();
    shell.prefixes.clear();
    shell.module_source = None;
    shell.default_tag_keys = Default::default();
    shell.quoted_string_attrs.clear();
    PlanAction::Create(resource.replace_inner(shell))
}

fn effect_module_source(effect: &PlanAction) -> Option<&ModuleSource> {
    match effect {
        PlanAction::DeferredRead { resource } => resource.module_source.as_ref(),
        PlanAction::Create(resource)
        | PlanAction::ResumeCreate {
            resource,
            started_at: _,
        } => resource.module_source.as_ref(),
        PlanAction::Update {
            to,
            from: _,
            identifier: _,
            changed_attributes: _,
        } => to.module_source.as_ref(),
        PlanAction::DeferredCreate(payload) => payload.template.template_resource().module_source(),
        PlanAction::DeferredReplace(payload) => {
            payload.template.template_resource().module_source()
        }
        PlanAction::Delete {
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
        } => None,
    }
}

fn node_from_effect(
    idx: usize,
    effect: &PlanAction,
    replacement: Option<ReplaceDisplayInfo<'_>>,
    module: Option<&ModuleInfo>,
) -> GraphNode {
    let module_label = module.map(|info| info.label.as_str());
    let anonymous_discriminator = effect_anonymous_discriminator(effect);
    let (mut label, resource_type, kind, mut attribute_names, note) = match effect {
        PlanAction::DeferredRead { resource } => (
            resource_label(
                resource.binding.as_ref().map(|binding| binding.as_str()),
                &resource.id,
                module_label,
            ),
            resource.id.display_type(),
            EffectKind::Read,
            Vec::new(),
            None,
        ),
        PlanAction::Create(resource) => {
            if let Some(replacement) = replacement {
                (
                    resource_label(
                        resource.binding.as_ref().map(|binding| binding.as_str()),
                        &resource.id,
                        module_label,
                    ),
                    resource.id.display_type(),
                    EffectKind::Replace,
                    replacement.changed_create_only.to_vec(),
                    replacement
                        .create_before_destroy
                        .then(|| "create before destroy".to_string()),
                )
            } else {
                (
                    resource_label(
                        resource.binding.as_ref().map(|binding| binding.as_str()),
                        &resource.id,
                        module_label,
                    ),
                    resource.id.display_type(),
                    EffectKind::Create,
                    Vec::new(),
                    None,
                )
            }
        }
        PlanAction::ResumeCreate {
            resource,
            started_at: _,
        } => (
            resource_label(
                resource.binding.as_ref().map(|binding| binding.as_str()),
                &resource.id,
                module_label,
            ),
            resource.id.display_type(),
            EffectKind::ResumeCreate,
            Vec::new(),
            Some("resume create".to_string()),
        ),
        PlanAction::Update {
            from: _,
            identifier: _,
            to,
            changed_attributes,
        } => (
            resource_label(
                to.binding.as_ref().map(|binding| binding.as_str()),
                &to.id,
                module_label,
            ),
            to.id.display_type(),
            EffectKind::Update,
            changed_attributes.clone(),
            None,
        ),
        PlanAction::Delete {
            id,
            identifier: _,
            generation,
            directives: _,
            binding,
            dependencies: _,
            explicit_dependencies: _,
            blocked_by_updates: _,
        } => (
            resource_label(
                binding.as_ref().map(|binding| binding.as_str()),
                id.as_inner(),
                module_label,
            ),
            id.display_type(),
            EffectKind::Delete,
            Vec::new(),
            (!generation.is_current()).then(|| "deposed generation".to_string()),
        ),
        PlanAction::Import { id, identifier: _ } => (
            id.identity_str().to_string(),
            id.display_type(),
            EffectKind::Import,
            Vec::new(),
            None,
        ),
        PlanAction::Remove { id } => (
            id.identity_str().to_string(),
            id.display_type(),
            EffectKind::Remove,
            Vec::new(),
            Some("remove from state".to_string()),
        ),
        PlanAction::Move(move_edge) => {
            let from = move_edge.from();
            let to = move_edge.to();
            (
                to.identity_str().to_string(),
                to.display_type(),
                EffectKind::Move,
                Vec::new(),
                Some(format!("from {from}")),
            )
        }
        PlanAction::ReleaseListKeys {
            id,
            attribute,
            key_field: _,
            keys,
        } => (
            id.identity_str().to_string(),
            id.display_type(),
            EffectKind::Release,
            vec![attribute.clone()],
            Some(format!(
                "release {} key{} from authored state",
                keys.len(),
                if keys.len() == 1 { "" } else { "s" }
            )),
        ),
        PlanAction::Wait {
            id,
            target_id,
            until: _,
            until_surface: _,
            timeout: _,
            interval: _,
            explicit_dependencies: _,
        } => (
            id.identity_str().to_string(),
            format!("wait on {}", target_id.id().display_type()),
            EffectKind::Wait,
            Vec::new(),
            None,
        ),
        PlanAction::DeferredCreate(payload) => (
            deferred_label(&payload.template),
            payload.id().display_type(),
            EffectKind::DeferredCreate,
            Vec::new(),
            deferred_after_note(&payload.template),
        ),
        PlanAction::DeferredReplace(payload) => (
            deferred_label(&payload.template),
            payload.id().display_type(),
            EffectKind::DeferredReplace,
            Vec::new(),
            deferred_after_note(&payload.template),
        ),
    };

    if let Some(origin) = effect.loop_origin() {
        label.push_str("  ");
        origin.append_display_suffix(&mut label);
    }

    attribute_names.sort();
    attribute_names.dedup();
    GraphNode {
        id: GraphNodeId::Effect(idx),
        label,
        resource_type,
        anonymous_discriminator,
        kind,
        attribute_names,
        note,
        module: module.map(|info| info.id.clone()),
        affected_by: Vec::new(),
    }
}

fn deferred_after_note(
    template: &carina_core::parser::CompiledDeferredForExpression,
) -> Option<String> {
    let root_bindings = template.root_bindings();
    (!root_bindings.is_empty()).then(|| {
        format!(
            "after {}",
            root_bindings
                .into_iter()
                .map(|binding| binding.into_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

fn effect_anonymous_discriminator(effect: &PlanAction) -> Option<String> {
    let (binding, id) = match effect {
        PlanAction::DeferredRead { resource } => (
            resource.binding.as_ref().map(|binding| binding.as_str()),
            &resource.id,
        ),
        PlanAction::Create(resource)
        | PlanAction::ResumeCreate {
            resource,
            started_at: _,
        } => (
            resource.binding.as_ref().map(|binding| binding.as_str()),
            &resource.id,
        ),
        PlanAction::Update {
            to,
            from: _,
            identifier: _,
            changed_attributes: _,
        } => (to.binding.as_ref().map(|binding| binding.as_str()), &to.id),
        PlanAction::Delete {
            binding,
            id,
            identifier: _,
            generation: _,
            directives: _,
            dependencies: _,
            explicit_dependencies: _,
            blocked_by_updates: _,
        } => (
            binding.as_ref().map(|binding| binding.as_str()),
            id.as_inner(),
        ),
        PlanAction::ReleaseListKeys {
            id,
            attribute: _,
            key_field: _,
            keys: _,
        } => (None, id.as_inner()),
        PlanAction::Import {
            id: _,
            identifier: _,
        }
        | PlanAction::Remove { id: _ }
        | PlanAction::Move(_)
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
        | PlanAction::DeferredReplace(_) => return None,
    };
    resource_anonymous_discriminator(binding, id)
}

fn resource_anonymous_discriminator(binding: Option<&str>, id: &ResourceId) -> Option<String> {
    if binding.is_some() {
        None
    } else {
        id.identity().and_then(anonymous_identity_discriminator)
    }
}

fn resource_label(binding: Option<&str>, id: &ResourceId, module_label: Option<&str>) -> String {
    if let Some(binding) = binding {
        return binding.to_string();
    }

    let short_type = id
        .resource_type
        .rsplit('.')
        .next()
        .unwrap_or(&id.resource_type);
    module_label
        .map(|module| format!("{module}.{short_type}"))
        .unwrap_or_else(|| short_type.to_string())
}

fn deferred_label<S>(template: &carina_core::parser::CompiledDeferredForExpression<S>) -> String {
    match template.target() {
        carina_core::parser::DeferredForTarget::Bound(target) => target.binding().to_string(),
        carina_core::parser::DeferredForTarget::Unbound { .. } => {
            format!(
                "{}.<pending> (deferred for at {})",
                template.deferred_effect_id().display_type(),
                template.target().display_name(),
            )
        }
    }
}

fn build_module_catalog(
    compositions: &[LiveComposition],
    trace: Option<&ExpansionTrace>,
) -> HashMap<EphemeralId, ModuleInfo> {
    let mut catalog = HashMap::new();
    if let Some(trace) = trace {
        let mut traced: Vec<_> = trace
            .iter()
            .filter_map(|(_, sites)| sites.first())
            .map(|site| ModuleInfo {
                id: site.id.clone(),
                label: site.binding().to_string(),
                source_path: site.source_path.clone(),
            })
            .collect();
        traced.sort_by_key(module_info_sort_key);
        for info in traced {
            catalog.entry(info.id.clone()).or_insert(info);
        }
    }
    for composition in compositions {
        let info = {
            let call = composition.call_path().root();
            let Ok(identity) = ResourceIdentity::try_from(call.instance.clone()) else {
                continue;
            };
            ModuleInfo {
                id: EphemeralId::new(ResolvedResourceId::with_identity("_virtual", identity)),
                label: call.display_label(),
                source_path: call.module_source.clone(),
            }
        };
        catalog.entry(info.id.clone()).or_insert(info);
    }
    catalog
}

fn module_from_source(
    source: Option<&ModuleSource>,
    catalog: &HashMap<EphemeralId, ModuleInfo>,
) -> Option<ModuleInfo> {
    let source = source?;
    let identity = source.outer_instance_identity()?;
    let mut exact: Vec<_> = catalog
        .values()
        .filter(|info| info.id.inner().identity() == &identity)
        .cloned()
        .collect();
    exact.sort_by_key(module_info_sort_key);
    if let Some(info) = exact.into_iter().next() {
        return Some(info);
    }
    let label = identity.to_string();
    Some(ModuleInfo {
        id: EphemeralId::new(ResolvedResourceId::with_identity("_virtual", identity)),
        label,
        source_path: None,
    })
}

fn outer_module(
    id: &ResourceId,
    source: Option<&ModuleSource>,
    trace: Option<&ExpansionTrace>,
    catalog: &HashMap<EphemeralId, ModuleInfo>,
) -> Option<ModuleInfo> {
    if let Some(site) =
        trace.and_then(|trace| trace.call_sites_of(&PersistentId::new(id.clone())).first())
    {
        return Some(ModuleInfo {
            id: site.id.clone(),
            label: site.binding().to_string(),
            source_path: site.source_path.clone(),
        });
    }
    if let Some(info) = module_from_source(source, catalog) {
        return Some(info);
    }

    // State-only effects (notably Delete) no longer carry the desired
    // Resource's ModuleSource. Resolve those against known module-call ids via
    // the typed, delimiter-aware address ancestry relation. No binding label
    // or user-supplied resource attribute participates in identity.
    let identity = id.identity()?;
    let mut candidates: Vec<_> = catalog
        .values()
        .filter(|info| identity.is_address_descendant_of(info.id.inner().identity()))
        .cloned()
        .collect();
    candidates.sort_by_key(outer_module_sort_key);
    candidates.into_iter().next()
}

fn outer_module_sort_key(info: &ModuleInfo) -> (usize, String, EphemeralId) {
    (
        info.id.inner().identity_str().split('.').count(),
        info.id.inner().identity_str().to_string(),
        info.id.clone(),
    )
}

fn module_info_sort_key(module: &ModuleInfo) -> (String, String, EphemeralId) {
    (
        module.label.clone(),
        module.source_path.clone().unwrap_or_default(),
        module.id.clone(),
    )
}

fn node_sort_key(node: &GraphNode) -> (Option<EphemeralId>, String, String, GraphNodeId) {
    (
        node.module.clone(),
        node.resource_type.clone(),
        node.label.clone(),
        node.id.clone(),
    )
}

fn sort_logical_edges(edges: &mut [LogicalEdge]) {
    edges.sort_by_key(|edge| (edge.dependency.clone(), edge.dependent.clone()));
}

fn sort_ordering_edges(edges: &mut [GraphEdge]) {
    edges.sort_by_key(|edge| (edge.from.clone(), edge.to.clone()));
}

fn adjacency<'a>(
    edges: impl IntoIterator<Item = (&'a GraphNodeId, &'a GraphNodeId)>,
) -> HashMap<GraphNodeId, Vec<GraphNodeId>> {
    let mut adjacency: HashMap<GraphNodeId, Vec<GraphNodeId>> = HashMap::new();
    for (from, to) in edges {
        adjacency.entry(from.clone()).or_default().push(to.clone());
    }
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: adjacency lists are independently sorted and deduplicated
    for next in adjacency.values_mut() {
        next.sort();
        next.dedup();
    }
    adjacency
}

fn reachable(
    starts: impl IntoIterator<Item = GraphNodeId>,
    adjacency: &HashMap<GraphNodeId, Vec<GraphNodeId>>,
) -> HashSet<GraphNodeId> {
    let mut reached = HashSet::new();
    let mut queue: VecDeque<_> = starts.into_iter().collect();
    while let Some(id) = queue.pop_front() {
        if !reached.insert(id.clone()) {
            continue;
        }
        if let Some(next) = adjacency.get(&id) {
            queue.extend(next.iter().cloned());
        }
    }
    reached
}

fn attach_blast_radius(
    nodes: &mut [GraphNode],
    logical_adjacency: &HashMap<GraphNodeId, Vec<GraphNodeId>>,
) {
    let sources: Vec<_> = nodes
        .iter()
        .filter_map(|node| {
            let kind = match node.kind {
                EffectKind::Replace | EffectKind::DeferredReplace => BlastKind::Replace,
                EffectKind::Delete => BlastKind::Delete,
                EffectKind::Read
                | EffectKind::Create
                | EffectKind::ResumeCreate
                | EffectKind::Update
                | EffectKind::Import
                | EffectKind::Remove
                | EffectKind::Move
                | EffectKind::Release
                | EffectKind::Wait
                | EffectKind::DeferredCreate
                | EffectKind::Unchanged => return None,
            };
            Some(BlastSource {
                id: node.id.clone(),
                label: node.label.clone(),
                kind,
            })
        })
        .collect();

    let mut affected: HashMap<GraphNodeId, Vec<BlastSource>> = HashMap::new();
    for source in sources {
        let mut descendants = reachable([source.id.clone()], logical_adjacency);
        descendants.remove(&source.id);
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: descendants receive the same source before source lists are sorted and deduplicated
        for descendant in descendants {
            affected.entry(descendant).or_default().push(source.clone());
        }
    }
    for node in nodes {
        node.affected_by = affected.remove(&node.id).unwrap_or_default();
        sort_and_dedup_blast_sources(&mut node.affected_by);
    }
}

fn sort_and_dedup_blast_sources(sources: &mut Vec<BlastSource>) {
    sources.sort_by_key(|source| (source.kind, source.label.clone(), source.id.clone()));
    sources.dedup_by(|left, right| left.id == right.id);
}

fn remap_logical_edges(
    edges: Vec<LogicalEdge>,
    kept: &HashSet<GraphNodeId>,
    collapsed: &HashMap<GraphNodeId, GraphNodeId>,
) -> Vec<LogicalEdge> {
    let mut unique = HashSet::new();
    for edge in edges {
        if !kept.contains(&edge.dependency) || !kept.contains(&edge.dependent) {
            continue;
        }
        let dependency = collapsed
            .get(&edge.dependency)
            .cloned()
            .unwrap_or(edge.dependency);
        let dependent = collapsed
            .get(&edge.dependent)
            .cloned()
            .unwrap_or(edge.dependent);
        if dependency != dependent {
            unique.insert((dependency, dependent));
        }
    }
    unique
        .into_iter()
        .map(|(dependency, dependent)| LogicalEdge {
            dependency,
            dependent,
        })
        .collect()
}

fn remap_ordering_edges(
    edges: Vec<GraphEdge>,
    kept: &HashSet<GraphNodeId>,
    collapsed: &HashMap<GraphNodeId, GraphNodeId>,
) -> Vec<GraphEdge> {
    let mut unique = HashSet::new();
    for edge in edges {
        if !kept.contains(&edge.from) || !kept.contains(&edge.to) {
            continue;
        }
        let from = collapsed.get(&edge.from).cloned().unwrap_or(edge.from);
        let to = collapsed.get(&edge.to).cloned().unwrap_or(edge.to);
        if from != to {
            unique.insert((from, to));
        }
    }
    unique
        .into_iter()
        .map(|(from, to)| GraphEdge {
            from,
            to,
            highlight: None,
        })
        .collect()
}

fn edge_highlight(from: Option<&[BlastSource]>, to: Option<&[BlastSource]>) -> Option<BlastKind> {
    let kinds = from
        .into_iter()
        .flatten()
        .chain(to.into_iter().flatten())
        .map(|source| source.kind);
    if kinds.clone().any(|kind| kind == BlastKind::Delete) {
        Some(BlastKind::Delete)
    } else if kinds.into_iter().any(|kind| kind == BlastKind::Replace) {
        Some(BlastKind::Replace)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use carina_core::effect::{Effect, EffectGeneration};
    use carina_core::parser::{DeferredForExpression, ForBinding};
    use carina_core::plan::Plan;
    use carina_core::provider::AppliedIdentifier;
    use carina_core::resource::{
        CallSite, ConcreteValue, EphemeralId, ExpansionTrace, PersistentId, ResolvedResource,
        ResolvedResourceId, Resource, ResourceId, State, Value,
    };

    use super::*;

    #[test]
    fn graph_node_keys_preserve_provider_instances_and_variant_order() {
        let alpha = ResolvedResourceId::with_provider_identity(
            "test",
            "Widget",
            "test_widget_166e04b3",
            Some("alpha".to_owned()),
        );
        let beta = ResolvedResourceId::with_provider_identity(
            "test",
            "Widget",
            "test_widget_166e04b3",
            Some("beta".to_owned()),
        );
        let alpha_module = GraphNodeId::CollapsedModule(EphemeralId::new(alpha.clone()));
        let beta_module = GraphNodeId::CollapsedModule(EphemeralId::new(beta.clone()));
        let alpha = GraphNodeId::Unchanged(alpha);
        let beta = GraphNodeId::Unchanged(beta);
        assert_ne!(alpha, beta);

        let ids: std::collections::BTreeSet<_> = [
            beta.clone(),
            GraphNodeId::Effect(10),
            beta_module.clone(),
            alpha.clone(),
            GraphNodeId::Effect(2),
            alpha_module.clone(),
        ]
        .into_iter()
        .collect();

        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            vec![
                GraphNodeId::Effect(2),
                GraphNodeId::Effect(10),
                alpha_module,
                beta_module,
                alpha,
                beta,
            ]
        );
    }

    fn module_infos_with_provider_instances() -> [ModuleInfo; 2] {
        ["alpha", "beta"].map(|provider_instance| ModuleInfo {
            id: EphemeralId::new(ResolvedResourceId::with_provider_identity(
                "test",
                "Module",
                "network",
                Some(provider_instance.to_owned()),
            )),
            label: "network".to_owned(),
            source_path: Some("./network".to_owned()),
        })
    }

    #[test]
    fn module_info_sort_keys_preserve_provider_instances() {
        let [alpha, beta] = module_infos_with_provider_instances();

        assert_ne!(module_info_sort_key(&alpha), module_info_sort_key(&beta));
        assert_eq!(
            module_info_sort_key(&alpha).cmp(&module_info_sort_key(&beta)),
            alpha.id.cmp(&beta.id),
        );
    }

    #[test]
    fn node_sort_keys_preserve_module_provider_instances_and_none_first() {
        let [alpha, beta] = module_infos_with_provider_instances();
        let mut node = GraphNode {
            id: GraphNodeId::Effect(0),
            label: "resource".to_owned(),
            resource_type: "test.Widget".to_owned(),
            anonymous_discriminator: None,
            kind: EffectKind::Create,
            attribute_names: Vec::new(),
            note: None,
            module: None,
            affected_by: Vec::new(),
        };
        let ungrouped_key = node_sort_key(&node);
        node.module = Some(alpha.id);
        let alpha_key = node_sort_key(&node);
        node.module = Some(beta.id);
        let beta_key = node_sort_key(&node);

        assert!(ungrouped_key < alpha_key);
        assert!(alpha_key < beta_key);
    }

    #[test]
    fn outer_module_order_preserves_provider_instances() {
        let [alpha, beta] = module_infos_with_provider_instances();
        assert_ne!(outer_module_sort_key(&alpha), outer_module_sort_key(&beta));

        let expected = alpha.id.clone().min(beta.id.clone());
        let resource_id = ResourceId::with_identity("test.Widget", "network.resource");
        for infos in [[alpha.clone(), beta.clone()], [beta, alpha]] {
            let catalog = infos
                .into_iter()
                .map(|info| (info.id.clone(), info))
                .collect();

            assert_eq!(
                outer_module(&resource_id, None, None, &catalog)
                    .expect("matching outer module")
                    .id,
                expected,
            );
        }
    }

    fn absolute_binding(name: impl Into<String>) -> carina_core::resource::AbsoluteBindingAddress {
        carina_core::resource::absolute_binding_address_for_test(name)
    }

    fn root_resource_ref(binding: &str, attribute: &str) -> Value {
        carina_core::resource::Value::<
            carina_core::resource::NoPlaceholder,
            carina_core::resource::RelativeBindingName,
        >::resource_ref(binding, attribute, Vec::new())
        .resolve_root_for_test()
    }

    fn model_from_plan(
        plan: &Plan,
        desired_resources: &[ResolvedResource],
        unresolved_resources: &[UnresolvedResource],
        summary: &PlanChangeSummary,
    ) -> GraphModel {
        let plan = crate::test_support::classify_fixture_plan(plan, None);
        build_model(input(
            &plan.schedule(&Default::default()),
            desired_resources,
            unresolved_resources,
            summary,
        ))
    }

    #[test]
    fn kept_object_notice_is_rendered_without_changes() {
        use carina_core::detail_rows::HistoricalDisplayAttributes;
        use carina_core::input_rules::{InputTypeContext, finalize_plan_for_test};
        use carina_core::live_readers::LiveReaders;
        use carina_core::planning_state::{
            PlanningCurrentKind, PlanningDeposedRow, PlanningStateRow, StatePlanEdits,
        };
        use carina_core::provider::RawSavedAttrs;
        use carina_core::resource::{DeposedKey, StateDestroyDependencies};
        use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry};

        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            ResourceSchema::new("test.resource")
                .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
                .validate()
                .unwrap(),
        );
        let r = resolved_one(Resource::with_provider("mock", "test.resource", "r", None));
        let mut e = Resource::with_provider("mock", "test.resource", "e", None).with_attribute(
            "comment",
            Value::Concrete(ConcreteValue::String("literal".into())),
        );
        e.directives.ignore_changes = vec![
            serde_json::from_value(serde_json::json!({
                "segments": [{ "kind": "attribute", "value": "comment" }]
            }))
            .expect("valid ignore_changes path"),
        ];
        let rows = [
            PlanningStateRow::from_persisted(
                r.resolved_id(),
                Some(AppliedIdentifier::new("r-current").unwrap()),
                PlanningCurrentKind::Applied,
                None,
                Default::default(),
                Default::default(),
                vec![PlanningDeposedRow::from_persisted(
                    DeposedKey::new_unique(),
                    "r-old".into(),
                    None,
                    Default::default(),
                    Default::default(),
                )],
            ),
            PlanningStateRow::from_persisted(
                ResolvedResourceId::new(e.id.clone()),
                Some(AppliedIdentifier::new("e-id").unwrap()),
                PlanningCurrentKind::Applied,
                None,
                Default::default(),
                StateDestroyDependencies::from_test_dependencies([r.resolved_id()]),
                Vec::new(),
            ),
        ]
        .into_iter()
        .collect();
        let desired = [
            r.clone(),
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        ];
        let mut plan = Plan::new();
        plan.add_deposed_rows(&rows, &[]);
        let readers = LiveReaders::new(
            &rows,
            std::iter::empty(),
            [],
            &desired,
            &[],
            &RawSavedAttrs::default().lift(&schemas),
            &schemas,
            &plan,
        );
        let checked = finalize_plan_for_test(plan)
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &readers,
            )
            .unwrap();
        let historical = HistoricalDisplayAttributes::empty();
        let classified = carina_core::classified_plan::ClassifiedPlan::from_checked(
            &checked,
            &carina_core::data_source_value::ExecutableDataSourceValues::empty(),
            &historical,
        )
        .unwrap();
        let notice = concat!(
            "# mock.test.resource.r: the old object is kept, because ",
            "`mock.test.resource.e` still uses it through \"comment\" (in ignore_changes). ",
            "It is deleted once nothing uses it.",
        );
        let summary = PlanChangeSummary::new(
            &classified,
            &[],
            &crate::plan_summary::resolved_deferred_for_for_test([]),
            &[],
        );
        assert!(!summary.has_changes());
        let model = build_model(input(
            &classified.schedule(&HashMap::new()),
            &[],
            &[],
            &summary,
        ));
        let [node] = model.nodes.as_slice() else {
            panic!("expected one kept-object notice")
        };
        assert_eq!(node.kind, EffectKind::Unchanged);
        assert_eq!(node.note.as_deref(), Some(notice));
        let layout = super::super::layout::layout_graph(&model);
        let svg = super::super::svg::render_svg(
            &model,
            &layout,
            super::super::SvgTheme::Fixed(super::super::Theme::Light),
        );
        assert!(
            svg.text
                .contains("# mock.test.resource.r: the old object is…"),
            "{}",
            svg.text,
        );
    }

    #[test]
    fn forgotten_generation_is_a_remove_node_with_the_full_reason() {
        let mut plan = Plan::new();
        let key = carina_core::resource::DeposedKey::new_unique();
        plan.abandon_deposed_generation(
            ResolvedResourceId::with_provider_identity("mock", "test.resource", "a", None),
            key.clone(),
        );
        let summary = PlanChangeSummary::new(
            &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
            &[],
            &crate::plan_summary::resolved_deferred_for_for_test([]),
            &[],
        );
        let model = model_from_plan(&plan, &[], &[], &summary);
        let [node] = model.nodes.as_slice() else {
            panic!("expected one state cleanup node")
        };
        assert_eq!(node.kind, EffectKind::Remove);
        assert_eq!(node.resource_type, "mock.test.resource");
        assert_eq!(node.label, "a");
        let note = carina_core::plan_tree::abandoned_deposed_note(&key);
        assert_eq!(node.note.as_deref(), Some(note.as_str()));
        let lines = super::super::layout::graph_node_note_lines(node);
        assert_eq!(lines.join(" "), note);
        assert!(
            lines
                .iter()
                .all(|line| line.chars().count() <= super::super::layout::MAX_TYPE_CHARS)
        );
    }

    fn input<'a>(
        scheduled: &'a carina_core::classified_plan::ClassifiedSchedule<'a>,
        desired_resources: &'a [ResolvedResource],
        unresolved_resources: &'a [UnresolvedResource],
        summary: &'a PlanChangeSummary,
    ) -> PlanImageInput<'a> {
        PlanImageInput {
            scheduled,
            desired_resources,
            unresolved_resources,
            summary,
            compositions: &[],
            expansion_trace: None,
            state: None,
        }
    }

    fn unresolved(resources: &[ResolvedResource]) -> Vec<UnresolvedResource> {
        resources
            .iter()
            .map(|resource| UnresolvedResource::from_resolved_for_test(resource.as_inner().clone()))
            .collect()
    }

    fn resolved(resources: impl IntoIterator<Item = Resource>) -> Vec<ResolvedResource> {
        ResolvedResource::collect_resolved(resources).expect("test resources have resolved ids")
    }

    fn resolved_one(resource: Resource) -> ResolvedResource {
        resolved([resource]).remove(0)
    }

    fn resolved_with_graph(resources: impl IntoIterator<Item = Resource>) -> Vec<ResolvedResource> {
        let resources = resources.into_iter().collect::<Vec<_>>();
        let parsed = carina_core::parser::ExpandedParsedFile::default();
        let graph = carina_core::resolved_graph::resolve_expanded_graph({
            let mut configuration = parsed;
            configuration.resources = resources.clone();
            configuration.data_sources = Vec::new();
            configuration.into()
        })
        .expect("test graph targets resolve");
        resources
            .into_iter()
            .map(|resource| {
                graph.resolve_resource(resource, &carina_core::schema::SchemaRegistry::new())
            })
            .collect::<Result<Vec<_>, _>>()
            .expect("test graph dependencies resolve")
    }

    #[test]
    fn dependency_only_create_preserves_resolved_ignore_changes() {
        use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry};

        let mut resource = Resource::new("test.Widget", "example").with_attribute(
            "comment",
            Value::Concrete(ConcreteValue::String("configured".into())),
        );
        resource.directives.ignore_changes = vec![
            serde_json::from_value(serde_json::json!({
                "segments": [{ "kind": "attribute", "value": "comment" }]
            }))
            .expect("valid ignore_changes path"),
        ];
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "",
            ResourceSchema::new("test.Widget")
                .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
                .validate()
                .expect("valid graph-model schema"),
        );
        let resource =
            ResolvedResource::resolve_with_schemas(resource.into_value_snapshot(), &schemas)
                .expect("ignore_changes path resolves");

        let effect = dependency_only_create(&resource);
        let PlanAction::Create(shell) = effect else {
            panic!("dependency shell must be a create effect");
        };

        assert_eq!(shell.ignore_changes(), resource.ignore_changes());
        assert!(shell.attributes.is_empty());
    }

    fn named_resource(binding: &str, dependencies: &[&str]) -> Resource {
        let identity = carina_core::resource::ResourceIdentity::try_from(binding.to_string())
            .expect("test binding is a valid identity");
        let mut resource = Resource::new("test.Widget", identity);
        resource.binding = Some(absolute_binding(binding));
        for dependency in dependencies {
            resource.set_attr(
                format!("ref_{dependency}"),
                root_resource_ref(dependency, "id"),
            );
        }
        resource
    }

    fn delete(binding: &str, dependencies: &[&str]) -> Effect {
        let identity = carina_core::resource::ResourceIdentity::try_from(binding.to_string())
            .expect("test binding is a valid identity");
        Effect::Delete {
            id: ResolvedResourceId::new(ResourceId::with_identity("test.Widget", identity)),
            identifier: AppliedIdentifier::new(format!("{binding}-provider-id")).unwrap(),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: Some(absolute_binding(binding)),
            dependencies: crate::test_support::persisted(dependencies.iter().map(|value| {
                ResolvedResourceId::with_identity(
                    "test.Widget",
                    carina_core::resource::ResourceIdentity::try_from((*value).to_owned()).unwrap(),
                )
            }))
            .into(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        }
    }

    #[test]
    fn continuation_order_uses_the_supplied_schedule() {
        use carina_core::provider::Sent;
        use carina_core::resource::{Current, DeposedKey};
        use carina_core::schema::{PatternResourceSchema, SchemaRegistry};

        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "",
            PatternResourceSchema::new("test.Widget")
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        for identified in [true, false] {
            let resource = resolved_one(named_resource("pending", &[]));
            let id = resource.id.clone();
            let pending = crate::fixture_in_flight_create(
                &id,
                if identified { "poll" } else { "resend" },
                if identified { Some("new-id") } else { None },
                Sent::AllRequestAttributes,
            );
            let mut plan = Plan::new();
            plan.add_resume_create(resource, pending.started_at().clone());
            let mut cleanup = delete("pending", &[]);
            if let Effect::Delete { generation, .. } = &mut cleanup {
                *generation = EffectGeneration::Deposed(DeposedKey::new_unique());
            }
            plan.add(cleanup);
            let summary = PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            );
            let admitted = plan.admit(&schemas).unwrap();
            let classified =
                carina_core::classified_plan::ClassifiedPlan::for_test_admitted(&admitted);
            let scheduled =
                classified.schedule(&HashMap::from([(id, Current::CreateInFlight(pending))]));
            let model = build_model(input(&scheduled, &[], &[], &summary));
            let (from, to) = if identified { (0, 1) } else { (1, 0) };
            assert_eq!(model.ordering_edges.len(), 1);
            assert_eq!(model.ordering_edges[0].from, GraphNodeId::Effect(from));
            assert_eq!(model.ordering_edges[0].to, GraphNodeId::Effect(to));
        }
    }

    #[test]
    fn anonymous_same_type_resources_with_unresolved_names_remain_distinct() {
        let mut first = Resource::new("test.Widget", "anonymous-system-id-1");
        first.set_attr("name", root_resource_ref("future", "name"));
        let mut second = Resource::new("test.Widget", "anonymous-system-id-2");
        second.set_attr("name", root_resource_ref("future", "name"));

        let mut plan = Plan::new();
        plan.add(Effect::Create(ResolvedResource::new(
            (first.clone()).into_value_snapshot(),
        )));
        plan.add(Effect::Create(ResolvedResource::new(
            (second.clone()).into_value_snapshot(),
        )));
        let mut configuration = carina_core::parser::ExpandedParsedFile::default();
        configuration.resources = vec![first.clone(), second.clone()];
        configuration.upstream_states = vec![carina_core::parser::UpstreamState {
            binding: absolute_binding("future"),
            source: "upstream".into(),
        }];
        let graph = carina_core::resolved_graph::resolve_expanded_graph(configuration.into())
            .expect("declared future source");
        let desired = [first, second]
            .into_iter()
            .map(|resource| {
                graph
                    .resolve_resource(resource, &carina_core::schema::SchemaRegistry::new())
                    .expect("resolved anonymous row")
            })
            .collect::<Vec<_>>();
        let unresolved = unresolved(&desired);

        let model = model_from_plan(
            &plan,
            &desired,
            &unresolved,
            &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            ),
        );

        assert_eq!(model.nodes.len(), 2);
        assert!(model.node(&GraphNodeId::Effect(0)).is_some());
        assert!(model.node(&GraphNodeId::Effect(1)).is_some());
    }

    #[test]
    fn anonymous_resource_label_uses_short_type_instead_of_system_identity() {
        let resource = Resource::with_provider(
            "awscc",
            "ec2.SecurityGroup",
            "awscc_ec2_security_group_166e04b3",
            None,
        );
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved_one(resource.clone())));

        let desired = resolved([resource]);
        let unresolved = unresolved(&desired);
        let model = model_from_plan(
            &plan,
            &desired,
            &unresolved,
            &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            ),
        );
        let node = model.node(&GraphNodeId::Effect(0)).unwrap();

        assert_eq!(node.label, "SecurityGroup");
        assert_eq!(node.resource_type, "awscc.ec2.SecurityGroup");
        assert_eq!(node.anonymous_discriminator.as_deref(), Some("166e04b3"));
    }

    #[test]
    fn hash_suffixed_named_resource_stays_named() {
        let mut resource = Resource::with_provider(
            "awscc",
            "ec2.SecurityGroup",
            "named_but_hash_suffixed_166e04b3",
            None,
        );
        resource.binding = Some(absolute_binding("production_security_group"));
        let mut plan = Plan::new();
        plan.add(Effect::Create(ResolvedResource::new(
            (resource.clone()).into_value_snapshot(),
        )));

        let desired = resolved([resource]);
        let unresolved = unresolved(&desired);
        let model = model_from_plan(
            &plan,
            &desired,
            &unresolved,
            &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            ),
        );
        let node = model.node(&GraphNodeId::Effect(0)).unwrap();

        assert_eq!(node.label, "production_security_group");
        assert_eq!(node.anonymous_discriminator, None);
    }

    #[test]
    fn deferred_effect_with_literal_iterable_has_no_value_detail() {
        const ITERABLE_VALUE: &str = "value-that-must-not-appear";
        let template = DeferredForExpression::new(
            None,
            1,
            "for item in literal".to_string(),
            carina_core::parser::DeferredForTarget::bound(
                carina_core::resource::absolute_binding_address_for_test("widgets"),
            )
            .expect("fixture binding is valid"),
            Value::Concrete(ConcreteValue::String(ITERABLE_VALUE.into())),
            ForBinding::Simple("item".to_string()),
            Resource::new("test.Widget", "widgets"),
        );
        let effect =
            PlanAction::DeferredCreate(crate::test_support::compiled_loop(Box::new(template)));

        let node = node_from_effect(0, &effect, None, None);

        assert_eq!(node.note, None);
        assert!(!format!("{node:?}").contains(ITERABLE_VALUE));
    }

    #[test]
    fn deferred_unbound_label_survives_saved_plan_serde_round_trip() {
        let fixture = tempfile::tempdir().expect("deferred label fixture");
        std::fs::write(
            fixture.path().join("main.crn"),
            "let upstream = upstream_state { source = '../upstream' }\n\
             for value in upstream.accounts {\n\
               mock.test.Child { identity_input = value }\n\
             }\n",
        )
        .expect("write deferred loop fixture");
        let parsed = carina_core::config_loader::parse_directory(
            &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("parse deferred loop fixture");
        let mut parsed = carina_core::validation::deferred_types::with_session_for_test(
            &carina_core::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                carina_core::module_resolver::resolve_modules_providerless(
                    parsed,
                    &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
                    session,
                    carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .expect("cross the deferred-body resolution seam")
            },
        )
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("deferred loop fixture must contain no parser placeholders");
        let template = parsed
            .deferred_for_expressions_mut()
            .pop()
            .expect("fixture contains one deferred loop");
        assert_eq!(template.target().display_name(), "main.crn:2");
        assert_eq!(template.file(), Some("main.crn"));
        assert!(
            template
                .location()
                .source_file()
                .is_some_and(|source| source.starts_with(fixture.path())),
            "the original source should remain machine-local for parser diagnostics"
        );

        let saved = carina_core::parser::SavedDeferredForExpression::from(
            *crate::test_support::compiled_loop(Box::new(template)).template,
        );
        let json = serde_json::to_string(&saved).expect("serialize saved deferred template");
        let round_tripped: carina_core::parser::SavedDeferredForExpression =
            serde_json::from_str(&json).expect("deserialize saved deferred template for display");
        let label = deferred_label(&round_tripped);

        assert!(
            label.contains("deferred for at main.crn:2"),
            "saved-plan label lost its display-relative origin: {}",
            label,
        );
    }

    #[test]
    fn update_contains_only_changed_attribute_names() {
        let mut resource = named_resource("service", &[]);
        resource.set_attr(
            "password",
            Value::Concrete(ConcreteValue::String("TOP-SECRET".into())),
        );
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            from: Box::new(
                (State::<carina_core::resource::NoPlaceholder>::existing(
                    resource.id.clone(),
                    HashMap::new(),
                ))
                .to_snapshot(),
            ),
            identifier: AppliedIdentifier::new("service-id").unwrap(),
            to: resolved_one(resource.clone()),
            changed_attributes: vec!["password".to_string(), "description".to_string()],
        });

        let desired = resolved([resource]);
        let unresolved = unresolved(&desired);
        let model = model_from_plan(
            &plan,
            &desired,
            &unresolved,
            &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            ),
        );
        let node = model.node(&GraphNodeId::Effect(0)).unwrap();

        assert_eq!(node.kind, EffectKind::Update);
        assert_eq!(node.attribute_names, ["description", "password"]);
        assert!(!format!("{node:?}").contains("TOP-SECRET"));
    }

    #[test]
    fn delete_blast_radius_contains_all_transitive_dependents() {
        let mut plan = Plan::new();
        plan.add(delete("base", &[]));
        plan.add(delete("middle", &["base"]));
        plan.add(delete("leaf", &["middle"]));

        let model = model_from_plan(
            &plan,
            &[],
            &[],
            &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            ),
        );
        let leaf = model.node(&GraphNodeId::Effect(2)).unwrap();
        let affected_by: HashSet<_> = leaf
            .affected_by
            .iter()
            .map(|source| source.id.clone())
            .collect();

        assert!(affected_by.contains(&GraphNodeId::Effect(0)));
        assert!(affected_by.contains(&GraphNodeId::Effect(1)));
    }

    #[test]
    fn unchanged_nodes_are_kept_only_between_changed_nodes() {
        let source = named_resource("source", &[]);
        let connector = named_resource("connector", &["source"]);
        let sink = named_resource("sink", &["connector"]);
        let unrelated = named_resource("unrelated", &[]);

        let desired = resolved_with_graph([source, connector.clone(), sink, unrelated.clone()]);

        let mut plan = Plan::new();
        plan.add(Effect::Create(desired[0].clone()));
        plan.add(Effect::Create(desired[2].clone()));
        let unresolved = unresolved(&desired);

        let model = model_from_plan(
            &plan,
            &desired,
            &unresolved,
            &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            ),
        );
        let connector_id = GraphNodeId::Unchanged(ResolvedResourceId::new(connector.id));
        let unrelated_id = GraphNodeId::Unchanged(ResolvedResourceId::new(unrelated.id));

        assert!(model.node(&connector_id).is_some());
        assert!(model.node(&unrelated_id).is_none());
    }

    #[test]
    fn replace_pair_is_one_node_with_forcing_attributes() {
        let runtime = crate::test_support::TestCommandRuntime::new();

        let fixture =
            crate::fixture_plan::build_plan_from_fixture_name(&runtime, "replace_create_only")
                .expect("fixture mock inputs must be valid");
        let model = build_model(PlanImageInput {
            scheduled: &crate::test_support::classify_fixture_plan(
                &fixture.plan,
                Some(&fixture.schemas),
            )
            .schedule(&Default::default()),
            desired_resources: &[],
            unresolved_resources: &[],
            compositions: &[],
            expansion_trace: None,
            state: None,
            summary: &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&fixture.plan),
                &[],
                &fixture.deferred_for_expressions,
                &[],
            ),
        });

        let replacements: Vec<_> = model
            .nodes
            .iter()
            .filter(|node| node.kind == EffectKind::Replace)
            .collect();
        assert_eq!(replacements.len(), 2);
        assert!(
            replacements
                .iter()
                .any(|node| node.attribute_names == ["external_name"])
        );
        assert_eq!(model.nodes.len(), 2, "delete halves must not become nodes");
    }

    #[test]
    fn replacement_blast_radius_reaches_transitive_dependents() {
        let runtime = crate::test_support::TestCommandRuntime::new();

        let fixture =
            crate::fixture_plan::build_plan_from_fixture_name(&runtime, "replace_create_only")
                .expect("fixture mock inputs must be valid");
        let mut plan = fixture.plan;
        let consumer = named_resource("consumer", &["alpha"]);
        let alpha = ResolvedResourceId::new(ResourceId::with_provider_identity(
            "test",
            "test.Widget",
            carina_core::resource::ResourceIdentity::try_from("alpha".to_string())
                .expect("fixture dependency identity"),
            None,
        ));
        plan.add(Effect::Create(
            carina_core::test_utils::resolved_resource_from_parts(
                consumer.into_value_snapshot(),
                std::iter::once(alpha).collect(),
                Default::default(),
            ),
        ));

        let model = model_from_plan(
            &plan,
            &[],
            &[],
            &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                &[],
                &crate::plan_summary::resolved_deferred_for_for_test([]),
                &[],
            ),
        );
        let source = model
            .nodes
            .iter()
            .find(|node| node.kind == EffectKind::Replace && node.label == "alpha")
            .expect("alpha replacement node");
        let consumer = model
            .nodes
            .iter()
            .find(|node| node.label == "consumer")
            .expect("consumer node");

        assert!(
            consumer
                .affected_by
                .iter()
                .any(|blast| blast.id == source.id && blast.kind == BlastKind::Replace)
        );
    }

    #[test]
    fn unchanged_module_on_changed_path_collapses_to_one_node() {
        let source = named_resource("source", &[]);
        let connector = named_resource("module/connector", &["source"]);
        let sink = named_resource("sink", &["module/connector"]);
        let desired = resolved_with_graph([source, connector.clone(), sink]);
        let mut plan = Plan::new();
        plan.add(Effect::Create(desired[0].clone()));
        plan.add(Effect::Create(desired[2].clone()));

        let site = CallSite::new(
            EphemeralId::new(ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual.module",
                "network",
            ))),
            "./modules/network",
        );
        let mut trace = ExpansionTrace::new();
        trace.record(PersistentId::new(connector.id.clone()), vec![site.clone()]);
        let unresolved = unresolved(&desired);
        let model = build_model(PlanImageInput {
            expansion_trace: Some(&trace),
            ..input(
                &crate::test_support::classify_fixture_plan(&plan, None)
                    .schedule(&Default::default()),
                &desired,
                &unresolved,
                &PlanChangeSummary::new(
                    &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                    &[],
                    &crate::plan_summary::resolved_deferred_for_for_test([]),
                    &[],
                ),
            )
        });

        assert!(
            model
                .node(&GraphNodeId::Unchanged(ResolvedResourceId::new(
                    connector.id
                )))
                .is_none()
        );
        let collapsed = model
            .node(&GraphNodeId::CollapsedModule(site.id))
            .expect("collapsed module node");
        assert_eq!(collapsed.label, "network — 1 unchanged");
        assert!(model.modules.iter().any(|module| module.collapsed));
    }

    #[test]
    fn deleted_resource_uses_exact_module_address_ancestry() {
        let net_leaf = named_resource("net.remaining", &[]);
        let network_leaf = named_resource("network.remaining", &[]);
        let desired = resolved([net_leaf.clone(), network_leaf.clone()]);
        let mut plan = Plan::new();
        plan.add(delete("network.removed", &[]));

        let net_site = CallSite::new(
            EphemeralId::new(ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", "net",
            ))),
            "./modules/net",
        );
        let network_site = CallSite::new(
            EphemeralId::new(ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", "network",
            ))),
            "./modules/network",
        );
        let mut trace = ExpansionTrace::new();
        trace.record(PersistentId::new(net_leaf.id), vec![net_site.clone()]);
        trace.record(
            PersistentId::new(network_leaf.id),
            vec![network_site.clone()],
        );
        let unresolved = unresolved(&desired);

        let model = build_model(PlanImageInput {
            expansion_trace: Some(&trace),
            ..input(
                &crate::test_support::classify_fixture_plan(&plan, None)
                    .schedule(&Default::default()),
                &desired,
                &unresolved,
                &PlanChangeSummary::new(
                    &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
                    &[],
                    &crate::plan_summary::resolved_deferred_for_for_test([]),
                    &[],
                ),
            )
        });
        let deleted = model.node(&GraphNodeId::Effect(0)).expect("delete node");

        assert_eq!(deleted.module.as_ref(), Some(&network_site.id));
        assert_ne!(deleted.module.as_ref(), Some(&net_site.id));
        let module = model
            .modules
            .iter()
            .find(|module| module.id == network_site.id)
            .expect("deleted resource keeps its module band");
        assert!(!module.collapsed, "a module containing a delete is changed");
    }

    #[test]
    fn complex_fixture_preserves_cascade_connector_delete_blast_and_module() {
        let runtime = crate::test_support::TestCommandRuntime::new();

        let fixture = crate::fixture_plan::build_plan_from_fixture_name(
            &runtime,
            "plan_image_module_cascade",
        )
        .expect("fixture mock inputs must be valid");
        let model = build_model(PlanImageInput {
            scheduled: &crate::test_support::classify_fixture_plan(
                &fixture.plan,
                Some(&fixture.schemas),
            )
            .schedule(&Default::default()),
            desired_resources: &fixture.desired_resources,
            unresolved_resources: &fixture.unresolved_resources,
            compositions: &fixture.compositions,
            expansion_trace: Some(&fixture.expansion_trace),
            state: None,
            summary: &PlanChangeSummary::new(
                &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&fixture.plan),
                &[],
                &fixture.deferred_for_expressions,
                &[],
            ),
        });

        let replacements: Vec<_> = model
            .nodes
            .iter()
            .filter(|node| node.kind == EffectKind::Replace)
            .collect();
        assert_eq!(replacements.len(), 2);
        assert!(replacements.iter().all(|node| {
            node.attribute_names
                .iter()
                .any(|attribute| attribute == "external_name")
        }));
        assert!(
            model
                .nodes
                .iter()
                .any(|node| { node.kind == EffectKind::Unchanged && node.label == "connector" })
        );

        let obsolete = model
            .nodes
            .iter()
            .find(|node| node.label == "obsolete")
            .expect("obsolete delete");
        let child = model
            .nodes
            .iter()
            .find(|node| node.label == "obsolete_child")
            .expect("obsolete child delete");
        assert!(
            child
                .affected_by
                .iter()
                .any(|source| { source.id == obsolete.id && source.kind == BlastKind::Delete })
        );
        assert!(
            model
                .nodes
                .iter()
                .any(|node| { node.label == "review.module_node" && node.module.is_some() })
        );
    }
}
