//! Shared plan tree-building logic for CLI and TUI.
//!
//! Provides functions to build a dependency graph from a `Plan` and then
//! derive a single-parent tree suitable for hierarchical display.
//!
//! Also provides compact display helpers (`extract_compact_hint`,
//! `shorten_attr_name`, `shorten_service_name`) used by both CLI and TUI.

use crate::resource::ResolvedResourceId;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::classified_plan::{ClassifiedPlan, PlanAction, PlanActions};
use crate::detail_rows::DetailRow;
use crate::effect::Effect;
use crate::plan::{DeferredSummaryAction, DeferredSummaryEntry, Plan, ReplaceDisplayInfo};
use crate::resource::{AbsoluteBindingAddress, ConcreteValue, DeferredValue, Value};
use crate::value::{
    RenderedValue, is_deferred_loop_marker_value, render_value_with_deferred_loop_label,
};

/// A presentation-only expansion of a plan. Child operations become visible
/// rows here without entering the plan's independently executable effects.
#[derive(Debug)]
pub struct DisplayEffects<S, V: crate::resource::PlanValueKind = crate::resource::NoPlaceholder> {
    actions: PlanActions<S, V>,
    index_bound: usize,
}

impl<S: Clone, V: crate::resource::PlanValueKind> DisplayEffects<S, V> {
    pub fn for_plan(plan: &ClassifiedPlan<S, V>) -> Self {
        let deferred_child_ops = plan.deferred_child_display_ops();
        let actions = plan.display_actions(&deferred_child_ops);
        let index_bound = deferred_child_ops.index_bound();
        Self {
            actions,
            index_bound,
        }
    }
}

impl<S, V: crate::resource::PlanValueKind> DisplayEffects<S, V> {
    pub fn actions(&self) -> &PlanActions<S, V> {
        &self.actions
    }

    /// Original effect storage plus payload rows, including completed-read gaps.
    pub fn index_bound(&self) -> usize {
        self.index_bound
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildRenderItem {
    Normal(usize),
}

pub fn child_render_items<S, V: crate::resource::PlanValueKind>(
    effects: &PlanActions<S, V>,
    child_indices: &[usize],
) -> Vec<ChildRenderItem> {
    child_indices
        .iter()
        .copied()
        .filter(|idx| effects.get(*idx).is_some())
        .map(ChildRenderItem::Normal)
        .collect()
}

#[derive(Debug, Default)]
pub struct DeferredSummaryForPlan {
    pub entries: Vec<DeferredSummaryEntry>,
}

pub(crate) fn deferred_summary_for_plan<S, V: crate::resource::PlanValueKind>(
    plan: &Plan<S, V>,
) -> DeferredSummaryForPlan {
    let entries = plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            Effect::DeferredCreate(payload) => Some(DeferredSummaryEntry {
                upstream_binding: payload.template.binding_description(),
                verb: raw_deferred_for_verb(plan, &payload.template).to_string(),
                action: DeferredSummaryAction::Add,
            }),
            Effect::DeferredReplace(payload) => Some(DeferredSummaryEntry {
                upstream_binding: payload.template.binding_description(),
                verb: raw_deferred_for_verb(plan, &payload.template).to_string(),
                action: DeferredSummaryAction::Replace,
            }),
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move { .. }
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. } => None,
        })
        .collect();

    DeferredSummaryForPlan { entries }
}

pub fn deferred_for_source<S, P: crate::resource::ValueKind, T: crate::resource::ValueKind>(
    template: &crate::parser::DeferredForExpression<S, P, T, AbsoluteBindingAddress>,
) -> String {
    crate::value::format_value(&template.iterable)
}

pub(crate) fn raw_deferred_for_verb<S, D, V: crate::resource::PlanValueKind>(
    plan: &Plan<S, V>,
    template: &crate::parser::DeferredForExpression<S, V, V::Template, AbsoluteBindingAddress, D>,
) -> &'static str {
    let roots = template.root_bindings();
    if plan.effects().iter().any(|effect| {
        effect
            .binding_address()
            .is_some_and(|binding| roots.contains(binding.as_ref()))
    }) {
        "applies"
    } else {
        "resolves"
    }
}

pub fn deferred_for_verb<S, D, V: crate::resource::PlanValueKind>(
    plan: &ClassifiedPlan<S, V>,
    template: &crate::parser::DeferredForExpression<S, V, V::Template, AbsoluteBindingAddress, D>,
) -> &'static str {
    let roots = template.root_bindings();
    if plan.actions().iter().any(|action| {
        action
            .binding_address()
            .is_some_and(|binding| roots.contains(binding.as_ref()))
    }) {
        "applies"
    } else {
        "resolves"
    }
}

pub fn deferred_summary_for_classified_plan<S, V: crate::resource::PlanValueKind>(
    plan: &ClassifiedPlan<S, V>,
) -> DeferredSummaryForPlan {
    let mut entries = Vec::new();
    for action in plan.actions().iter() {
        let (template, kind) = match action {
            PlanAction::DeferredCreate(payload) => (&payload.template, DeferredSummaryAction::Add),
            PlanAction::DeferredReplace(payload) => {
                (&payload.template, DeferredSummaryAction::Replace)
            }
            PlanAction::DeferredRead {
                resource: _resource,
            } => continue,
            PlanAction::Create(_resource)
            | PlanAction::ResumeCreate {
                resource: _resource,
                started_at: _,
            } => continue,
            PlanAction::Update {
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
            | PlanAction::Move {
                from: _,
                to: _,
                origin: _,
            }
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
            } => continue,
        };
        entries.push(DeferredSummaryEntry {
            upstream_binding: template.binding_description(),
            verb: deferred_for_verb(plan, template).to_string(),
            action: kind,
        });
    }
    DeferredSummaryForPlan { entries }
}

pub fn deferred_for_display_name<
    S,
    D,
    P: crate::resource::ValueKind,
    T: crate::resource::ValueKind,
>(
    template: &crate::parser::DeferredForExpression<S, P, T, AbsoluteBindingAddress, D>,
    verb: &str,
) -> String {
    let iterable_binding = template.binding_description();
    let note = format!("(N records after {iterable_binding} {verb})");
    match template.target() {
        crate::parser::DeferredForTarget::Bound(target) => {
            format!("{}[*] {note}", target.binding())
        }
        crate::parser::DeferredForTarget::Unbound { .. } => note,
    }
}

pub fn deferred_for_detail_rows<
    S,
    D,
    P: crate::resource::ValueKind,
    T: crate::resource::ValueKind,
>(
    template: &crate::parser::DeferredForExpression<S, P, T, AbsoluteBindingAddress, D>,
    iterable_binding: &str,
    verb: &str,
) -> Vec<DetailRow> {
    let mut rows = vec![DetailRow::Text {
        text: format!("<- {}", template.header),
    }];
    let mut attrs: Vec<_> = template.attributes().iter().collect();
    attrs.sort_by_key(|(name, _)| *name);
    rows.extend(attrs.into_iter().map(|(key, value)| DetailRow::Attribute {
        key: key.clone(),
        value: render_deferred_for_template_value(value, iterable_binding, verb),
        ref_binding: None,
        annotation: None,
    }));
    rows
}

pub fn render_deferred_for_template_value<P: crate::resource::ValueKind>(
    value: &Value<P, AbsoluteBindingAddress>,
    iterable_binding: &str,
    verb: &str,
) -> RenderedValue {
    let value = match value {
        Value::Concrete(ConcreteValue::List(items)) if matches!(items.as_slice(), [item] if is_deferred_loop_marker_value(item)) => {
            &items[0]
        }
        _ => value,
    };
    render_value_with_deferred_loop_label(value, iterable_binding, verb)
}

/// Intermediate data for tree-building: maps from effect indices to their
/// bindings, dependency sets, and resource types.
pub struct DependencyGraph {
    pub binding_to_effect: HashMap<crate::resource::AbsoluteBindingAddress, usize>,
    pub id_to_effect: HashMap<ResolvedResourceId, usize>,
    pub effect_deps: BTreeMap<usize, crate::resource::ResolvedDependencies>,
    pub effect_bindings: HashMap<usize, String>,
    pub effect_types: HashMap<usize, String>,
}

/// Display keeps both dependency representations: complete graph IDs survive
/// value resolution, while still-deferred values carry typed binding addresses.
/// Binding references are resolved against this plan's producers, never by
/// treating their spelling as a resource identity.
struct PlanTreeDependencies {
    resolved: crate::resource::ResolvedDependencies,
    through_wait_only: crate::resource::ResolvedDependencies,
    referenced_bindings: HashSet<AbsoluteBindingAddress>,
}

impl PlanTreeDependencies {
    fn blocking_keys<S, V: crate::resource::PlanValueKind>(
        effect: &Effect<S, V>,
        mut is_through_wait_only: impl FnMut(&ResolvedResourceId) -> bool,
    ) -> (
        crate::resource::ResolvedDependencies,
        crate::resource::ResolvedDependencies,
    ) {
        let mut resolved = crate::resource::ResolvedDependencies::default();
        let mut through_wait_only = crate::resource::ResolvedDependencies::default();
        for id in effect.blocking_keys() {
            if is_through_wait_only(&id) {
                through_wait_only.insert(id);
            } else {
                resolved.insert(id);
            }
        }
        (resolved, through_wait_only)
    }

    fn from_effect<S, V: crate::resource::PlanValueKind>(effect: &Effect<S, V>) -> Self {
        let mut referenced_bindings = HashSet::new();
        let ((resolved, through_wait_only), attributes) = match effect {
            Effect::Read { resource } => (
                Self::blocking_keys(effect, |id| resource.is_through_wait_only(id)),
                Some(&resource.attributes),
            ),
            Effect::Create(resource) | Effect::ResumeCreate { resource, .. } => (
                Self::blocking_keys(effect, |id| resource.is_through_wait_only(id)),
                Some(&resource.attributes),
            ),
            Effect::Update { to, .. } => (
                Self::blocking_keys(effect, |id| to.is_through_wait_only(id)),
                Some(&to.attributes),
            ),
            Effect::Wait { target_id, .. } => (
                (
                    std::iter::once(target_id.id().clone()).collect(),
                    Default::default(),
                ),
                None,
            ),
            Effect::Delete { dependencies, .. } => (
                (dependencies.to_resolved_dependencies(), Default::default()),
                None,
            ),
            Effect::DeferredCreate(payload) => {
                referenced_bindings.extend(payload.template.root_bindings());
                (
                    Self::blocking_keys(effect, |id| {
                        payload.dependency_template.is_through_wait_only(id)
                    }),
                    None,
                )
            }
            Effect::DeferredReplace(payload) => {
                referenced_bindings.extend(payload.template.root_bindings());
                (
                    Self::blocking_keys(effect, |id| {
                        payload.dependency_template().is_through_wait_only(id)
                    }),
                    None,
                )
            }
            Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move { .. }
            | Effect::ReleaseListKeys { .. } => (Default::default(), None),
        };
        if let Some(attributes) = attributes {
            for value in attributes.values() {
                // Display walks references without evaluating historical leaves.
                value.visit_resource_refs(&mut |path, _usage| {
                    path.binding_key()
                        .record_graph_key(&mut referenced_bindings);
                });
                value.visit_binding_refs(&mut |binding| {
                    binding.record_graph_key(&mut referenced_bindings);
                });
            }
        }
        Self {
            resolved,
            through_wait_only,
            referenced_bindings,
        }
    }
}

impl DependencyGraph {
    /// Dependency/dependent effect-index pairs, without exposing scheduler keys
    /// as untyped display strings to graph consumers.
    pub fn dependency_edges(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.effect_deps
            .iter()
            .flat_map(move |(dependent, dependencies)| {
                dependencies.iter().filter_map(move |dependency| {
                    self.id_to_effect
                        .get(dependency)
                        .map(|dependency| (*dependency, *dependent))
                })
            })
    }
}

pub(crate) fn build_raw_dependency_graph<S, V: crate::resource::PlanValueKind>(
    plan: &Plan<S, V>,
) -> DependencyGraph {
    build_dependency_graph_from_effects(plan.effects(), plan.replace_display_info())
}

/// Add metadata-only unchanged connectors without admitting raw read effects.
pub fn build_dependency_graph_from_actions<
    'a,
    S: Clone + 'a,
    V: crate::resource::PlanValueKind + 'a,
>(
    actions: impl IntoIterator<Item = (usize, &'a PlanAction<S, V>)>,
    replacements: impl IntoIterator<Item = ReplaceDisplayInfo<'a>>,
) -> DependencyGraph {
    let effects = actions
        .into_iter()
        .map(|(index, action)| (index, action.to_effect()))
        .collect();
    build_dependency_graph_from_indexed_effects(&effects, replacements)
}

/// Build dependency graph maps from borrowed effect-like values.
///
/// This is the same analysis as [`build_dependency_graph_from_actions`], but permits
/// display-only callers to append lightweight synthetic effects without
/// cloning the plan or the values carried by its real effects.
pub(crate) fn build_dependency_graph_from_effects<'a, E, S, V: crate::resource::PlanValueKind>(
    effects: &[E],
    replacement_display: impl IntoIterator<Item = ReplaceDisplayInfo<'a>>,
) -> DependencyGraph
where
    E: AsRef<Effect<S, V>>,
{
    let indexed = effects.iter().enumerate().collect();
    build_dependency_graph_from_indexed_effects(&indexed, replacement_display)
}

fn build_dependency_graph_from_indexed_effects<'a, E, S, V: crate::resource::PlanValueKind>(
    effects: &BTreeMap<usize, E>,
    replacement_display: impl IntoIterator<Item = ReplaceDisplayInfo<'a>>,
) -> DependencyGraph
where
    E: AsRef<Effect<S, V>>,
{
    let replacement_display = replacement_display.into_iter().collect::<Vec<_>>();
    let suppressed_deletes = replacement_display
        .iter()
        .map(|metadata| metadata.delete_idx)
        .collect::<HashSet<_>>();
    let replacement_creates = replacement_display
        .iter()
        .map(|metadata| (metadata.create_idx, metadata.delete_idx))
        .collect::<HashMap<_, _>>();
    let mut graph = DependencyGraph {
        binding_to_effect: HashMap::new(),
        id_to_effect: HashMap::new(),
        effect_deps: BTreeMap::new(),
        effect_bindings: HashMap::new(),
        effect_types: HashMap::new(),
    };
    let mut value_references = HashMap::new();
    for (&index, effect) in effects {
        if suppressed_deletes.contains(&index) {
            continue;
        }
        let effect = effect.as_ref();
        let id = effect.scheduler_id();
        let PlanTreeDependencies {
            resolved: mut dependencies,
            through_wait_only,
            referenced_bindings,
        } = PlanTreeDependencies::from_effect(effect);
        value_references.insert(index, referenced_bindings);
        let mut visible_binding = effect.binding_address().map(std::borrow::Cow::into_owned);
        if let Some(delete_index) = replacement_creates.get(&index)
            && let Some(Effect::Delete {
                id: old_id,
                binding,
                dependencies: prior,
                ..
            }) = effects.get(delete_index).map(AsRef::as_ref)
        {
            // Persisted destroy-ordering edges have no route metadata. Keep
            // the create's through-wait-only exclusions when merging them.
            dependencies.extend(
                prior
                    .iter()
                    .filter(|id| !through_wait_only.contains(id))
                    .cloned(),
            );
            graph.id_to_effect.insert(old_id.clone(), index);
            if let Some(binding) = binding {
                visible_binding = Some(binding.clone());
                graph.binding_to_effect.insert(binding.clone(), index);
            }
        }
        let owns_current_address = !matches!(
            effect,
            Effect::Delete {
                generation: crate::effect::EffectGeneration::Deposed(_),
                ..
            } | Effect::ReleaseListKeys { .. }
        );
        if owns_current_address {
            if matches!(effect, Effect::Move { .. }) {
                graph.id_to_effect.entry(id.clone()).or_insert(index);
            } else {
                graph.id_to_effect.insert(id.clone(), index);
            }
            graph
                .binding_to_effect
                .entry(id.binding_address())
                .or_insert(index);
            if let Some(binding) = effect.binding_address() {
                graph.binding_to_effect.insert(binding.into_owned(), index);
            }
        }
        match effect {
            Effect::DeferredCreate(payload) => {
                if let Some(binding) = payload.template.target().bound_binding_address() {
                    graph.binding_to_effect.insert(binding.clone(), index);
                }
            }
            Effect::DeferredReplace(payload) => {
                if let Some(binding) = payload.template.target().bound_binding_address() {
                    graph.binding_to_effect.insert(binding.clone(), index);
                }
                for delete in payload.deletes.iter() {
                    graph.id_to_effect.insert(delete.id.clone(), index);
                    if let Some(binding) = &delete.binding {
                        graph.binding_to_effect.insert(binding.clone(), index);
                    }
                }
            }
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move { .. }
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. } => {}
        }
        let (binding, resource_type) = match effect {
            Effect::Wait { .. } => (id.identity_str().to_owned(), "wait".to_owned()),
            Effect::DeferredCreate(_) | Effect::DeferredReplace(_) => {
                (id.to_string(), "deferred_for".to_owned())
            }
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move { .. }
            | Effect::ReleaseListKeys { .. } => (
                visible_binding
                    .map(|binding| binding.to_string())
                    .unwrap_or_else(|| id.to_string()),
                id.resource_type().to_owned(),
            ),
        };
        graph.effect_bindings.insert(index, binding);
        graph.effect_types.insert(index, resource_type);
        graph.effect_deps.insert(index, dependencies);
    }
    // Index all producers before resolving value references so declaration
    // order cannot drop an edge. The result has one complete-ID representation
    // for the CLI, TUI, and plan-image consumers.
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: each effect independently unions its dependency BTreeSet
    for (index, references) in value_references {
        graph
            .effect_deps
            .get_mut(&index)
            .expect("every visible effect has a dependency entry")
            .extend(references.iter().filter_map(|binding| {
                graph
                    .binding_to_effect
                    .get(binding)
                    .map(|producer| effects[producer].as_ref().scheduler_id())
            }));
    }
    graph
}

/// Build a single-parent tree from the dependency graph.
///
/// Each resource is assigned to exactly one parent (or is a root). When a
/// resource depends on multiple resources in the plan, it is placed under the
/// shallowest (most ancestral) dependency. Ties are broken by the total order
/// (resource_type, binding_name, effect_index). The index is the effect's
/// position in the plan, preserved when saving and loading it, and distinguishes
/// effects for different generations of the same binding.
///
/// Returns (roots, dependents) where roots are sorted and each parent's
/// children are sorted by the same total effect order.
pub fn build_single_parent_tree(
    graph: &DependencyGraph,
) -> (Vec<usize>, HashMap<usize, Vec<usize>>) {
    single_parent_tree_from_graph(graph)
}

pub(crate) fn single_parent_tree_from_graph(
    graph: &DependencyGraph,
) -> (Vec<usize>, HashMap<usize, Vec<usize>>) {
    let id_to_effect = &graph.id_to_effect;
    let effect_deps = &graph.effect_deps;
    let effect_bindings = &graph.effect_bindings;
    let effect_types = &graph.effect_types;

    let compare_effects = |a: &usize, b: &usize| {
        let sort_key = |idx: &usize| {
            (
                effect_types
                    .get(idx)
                    .map(String::as_str)
                    .unwrap_or_default(),
                effect_bindings
                    .get(idx)
                    .map(String::as_str)
                    .unwrap_or_default(),
                *idx,
            )
        };
        sort_key(a).cmp(&sort_key(b))
    };

    // Step 1: Build the full reverse dependency map (all parents)
    let mut all_dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in graph.effect_deps.keys() {
        all_dependents.insert(idx, Vec::new());
    }
    for (idx, deps) in effect_deps {
        for dep in deps.iter() {
            if let Some(&dep_idx) = id_to_effect.get(dep) {
                all_dependents.entry(dep_idx).or_default().push(*idx);
            }
        }
    }

    // Step 2: Identify initial roots (no deps in plan)
    let mut initial_roots: Vec<usize> = Vec::new();
    for (idx, deps) in effect_deps {
        let has_dep_in_plan = deps.iter().any(|d| id_to_effect.contains_key(d));
        if !has_dep_in_plan {
            initial_roots.push(*idx);
        }
    }
    initial_roots.sort_by(compare_effects);

    // Step 3: Nest no-dep resources under their first dependent (Issue #928)
    // A no-dep resource can be nested only if every dependent has at least one
    // other dependency in the plan (besides this resource).
    let mut nested_under_dependent: BTreeSet<usize> = BTreeSet::new();
    for &idx in &initial_roots {
        let mut children = all_dependents.get(&idx).cloned().unwrap_or_default();
        children.sort_by(compare_effects);
        if !children.is_empty() {
            let all_dependents_have_other_deps = children.iter().all(|&child_idx| {
                effect_deps.get(&child_idx).is_some_and(|child_deps| {
                    child_deps
                        .iter()
                        .filter_map(|dependency| id_to_effect.get(dependency))
                        .any(|dependency_idx| *dependency_idx != idx)
                })
            });
            if all_dependents_have_other_deps {
                nested_under_dependent.insert(idx);
            }
        }
    }

    // Step 4: Compute final roots
    let roots: Vec<usize> = initial_roots
        .iter()
        .filter(|idx| !nested_under_dependent.contains(idx))
        .cloned()
        .collect();

    // Step 5: Compute depth for each resource via BFS from roots
    let mut depth: HashMap<usize, usize> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    for &root in &roots {
        depth.insert(root, 0);
        queue.push_back(root);
    }
    // Also set depth for nested-under-dependent resources (they will be
    // children of some non-root resource, but we need them reachable)
    while let Some(node) = queue.pop_front() {
        let d = depth[&node];
        if let Some(children) = all_dependents.get(&node) {
            for &child in children {
                if let std::collections::hash_map::Entry::Vacant(e) = depth.entry(child) {
                    e.insert(d + 1);
                    queue.push_back(child);
                }
            }
        }
    }

    // Step 6: For each non-root resource, select a single parent:
    // the dependency with the shallowest depth (most ancestral).
    // For nested-under-dependent resources, their parent is the first
    // dependent (by sort order).
    let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in graph.effect_deps.keys() {
        dependents.insert(idx, Vec::new());
    }

    for (idx, deps) in effect_deps {
        if roots.contains(idx) || nested_under_dependent.contains(idx) {
            continue;
        }
        // Find deps that are in the plan
        let mut parent_candidates: Vec<usize> = deps
            .iter()
            .filter_map(|d| id_to_effect.get(d).cloned())
            .collect();
        if parent_candidates.is_empty() {
            continue;
        }
        // Pick the shallowest parent; break ties by the total effect order.
        parent_candidates.sort_by(|a, b| {
            let da = depth.get(a).copied().unwrap_or(usize::MAX);
            let db = depth.get(b).copied().unwrap_or(usize::MAX);
            da.cmp(&db).then_with(|| compare_effects(a, b))
        });
        let parent = parent_candidates[0];
        dependents.entry(parent).or_default().push(*idx);
    }

    // Add nested-under-dependent resources as children of the shallowest
    // referencing resource. This ensures resources like IGW are nested under
    // igw_attachment (depth 1) rather than route (depth 2+).
    for &idx in &nested_under_dependent {
        let mut children = all_dependents.get(&idx).cloned().unwrap_or_default();
        // Pick the shallowest dependent; break ties by the total effect order.
        children.sort_by(|a, b| {
            let da = depth.get(a).copied().unwrap_or(usize::MAX);
            let db = depth.get(b).copied().unwrap_or(usize::MAX);
            da.cmp(&db).then_with(|| compare_effects(a, b))
        });
        if let Some(&best_dependent) = children.first() {
            dependents.entry(best_dependent).or_default().push(idx);
        }
    }

    // Step 7: Sort each parent's children by the total effect order.
    #[allow(clippy::iter_over_hash_type)] // keyed rebuild: child buckets are independently sorted
    for children in dependents.values_mut() {
        children.sort_by(compare_effects);
    }

    // Also sort roots by the total effect order.
    let mut sorted_roots = roots;
    sorted_roots.sort_by(compare_effects);

    (sorted_roots, dependents)
}

/// Extract a compact hint for anonymous resources.
///
/// Collects the first distinguishing string attribute (like `service_name`) and ALL
/// non-parent `Value::Deferred(DeferredValue::ResourceRef)` attributes, then combines them into a comma-separated
/// hint. String hints appear first (most identifying), followed by ResourceRef hints.
///
/// `parent_binding` is the binding name of the parent resource in the tree, used to
/// skip ResourceRef attributes that redundantly reference the parent.
pub fn extract_compact_hint<
    S,
    P: crate::resource::ValueKind,
    T: crate::resource::ValueKind,
    D,
    B: crate::resource::BindingAddress,
    R,
>(
    resource: crate::parser::ResourceRef<'_, S, P, T, D, B, R>,
    parent_binding: Option<&str>,
) -> Option<String>
where
    D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
{
    match resource {
        crate::parser::ResourceRef::Resource(resource) => {
            extract_compact_hint_from_attributes(&resource.attributes, parent_binding)
        }
        crate::parser::ResourceRef::DataSource(resource) => {
            extract_compact_hint_from_attributes(&resource.attributes, parent_binding)
        }
        crate::parser::ResourceRef::LiveComposition(composition) => {
            let attributes = composition
                .signature
                .attributes
                .iter()
                .filter_map(|(name, attribute)| {
                    attribute.value().map(|value| (name.clone(), value))
                })
                .collect();
            extract_compact_hint_from_attributes(&attributes, parent_binding)
        }
        crate::parser::ResourceRef::Deferred { resource, .. } => {
            extract_compact_hint_from_attributes(resource.attributes(), parent_binding)
        }
    }
}

fn extract_compact_hint_from_attributes<
    P: crate::resource::ValueKind,
    B: crate::resource::BindingAddress,
>(
    attrs: &indexmap::IndexMap<String, crate::resource::Value<P, B>>,
    parent_binding: Option<&str>,
) -> Option<String> {
    let mut keys: Vec<&String> = attrs.keys().collect();
    keys.sort();

    // Priority 1: First distinguishing string attribute (most identifying)
    for key in &keys {
        if let Some(Value::Concrete(ConcreteValue::String(s))) = attrs.get(*key)
            && !s.expose_plaintext().is_empty()
        {
            let short_key = shorten_attr_name(key);
            let display_value = shorten_service_name(key, s.expose_plaintext());
            return Some(format!("{}: {}", short_key, display_value));
        }
    }

    // Priority 2: First non-parent ResourceRef attribute (direct or inside a List)
    for key in &keys {
        match attrs.get(*key) {
            Some(Value::Deferred(DeferredValue::ResourceRef { path })) => {
                if parent_binding == Some(path.binding()) {
                    continue;
                }
                let short_key = shorten_attr_name(key);
                return Some(format!("{}: {}", short_key, path.binding()));
            }
            Some(Value::Concrete(ConcreteValue::List(items))) => {
                for item in items {
                    if let Value::Deferred(DeferredValue::ResourceRef { path }) = item {
                        if parent_binding == Some(path.binding()) {
                            continue;
                        }
                        let short_key = shorten_attr_name(key);
                        return Some(format!("{}: {}", short_key, path.binding()));
                    }
                }
            }
            _ => {}
        }
    }

    None
}

/// Shorten common attribute name suffixes for compact display.
/// e.g., `subnet_id` -> `subnet`, `route_table_id` -> `route_table`,
///       `service_name` -> `service`, `group_name` -> `group`
pub fn shorten_attr_name(attr: &str) -> &str {
    attr.strip_suffix("_ids")
        .or_else(|| attr.strip_suffix("_id"))
        .or_else(|| attr.strip_suffix("_name"))
        .unwrap_or(attr)
}

/// For `service_name` attributes, extract just the service suffix from AWS endpoint names.
/// e.g., `com.amazonaws.ap-northeast-1.ecr.dkr` -> `ecr.dkr`
///       `com.amazonaws.ap-northeast-1.s3` -> `s3`
pub fn shorten_service_name<'a>(attr_name: &str, value: &'a str) -> Cow<'a, str> {
    if attr_name == "service_name" {
        // Match pattern: com.amazonaws.<region>.<service...>
        if let Some(rest) = value.strip_prefix("com.amazonaws.") {
            // Skip the region part (e.g., "ap-northeast-1") and take the rest
            if let Some(dot_pos) = rest.find('.') {
                let after_region = &rest[dot_pos + 1..];
                if !after_region.is_empty() {
                    return Cow::Borrowed(after_region);
                }
            }
        }
    }
    Cow::Borrowed(value)
}

#[cfg(test)]
mod tests {
    fn build_dependency_graph(plan: &crate::plan::Plan) -> super::DependencyGraph {
        super::build_raw_dependency_graph(plan)
    }
    use super::*;
    use crate::effect::SchedulerKey;
    use crate::effect::{ChangedCreateOnly, DeferredReplaceDelete, NonEmptyDeletes};
    use crate::parser::{ExpandedDeferredForExpression as DeferredForExpression, ForBinding};
    use crate::plan::{Plan, ReplacementGroup};
    use crate::resource::{
        Directives, ExpandedConcreteValue as ConcreteValue, ExpandedDeferredValue as DeferredValue,
        ExpandedValue as Value, LoopSlot, PathSegment, RelativeBindingName, ResolvedResource,
        Resource, ResourceId, RootScope, State, Subscript,
    };
    use crate::wait::predicate::{AttrPath, WaitPredicate};
    use std::time::Duration;

    type LoopValue = crate::resource::Value<LoopSlot>;
    type LoopConcreteValue = crate::resource::ConcreteValue<LoopSlot>;
    type LoopDeferredValue = crate::resource::DeferredValue<LoopSlot>;
    type LoopInterpolationPart = crate::resource::InterpolationPart<LoopSlot>;
    type LoopResource = crate::resource::Resource<crate::resource::ModuleSource, LoopSlot>;

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::new(resource.with_dependency_phase(()))
    }

    fn absolute(binding: &str) -> crate::resource::AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(binding))
    }

    #[test]
    fn binding_spelling_cannot_steal_a_resource_identity_dependency() {
        let actual = Resource::new("test.Resource", "shared").with_root_binding("actual");
        let alias = Resource::new("test.Resource", "unrelated").with_root_binding("shared");
        let consumer = Resource::new("test.Resource", "consumer")
            .with_root_binding("consumer")
            .with_attribute(
                "comment",
                Value::root_resource_ref("shared", "identifier", vec![]),
            );
        let mut resources = ResolvedResource::collect_resolved([actual, alias, consumer])
            .expect("fixture binding addresses resolve independently of identities");
        let actual = resources.remove(0);
        let alias = resources.remove(0);
        let consumer = resources.remove(0);
        let target_id = crate::wait::ManagedWaitTarget::new(&actual);
        let mut plan = Plan::new();
        plan.add(Effect::Create(actual));
        plan.add(Effect::Create(alias));
        plan.add(Effect::Wait {
            id: ResolvedResourceId::with_identity("__wait", "ready"),
            target_id,
            until: WaitPredicate::equals(
                AttrPath::single("identifier"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ready'"}),
                )
                .unwrap(),
            )
            .expect("valid wait predicate"),
            until_surface: "actual.identifier == 'ready'".to_string(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(1),
            explicit_dependencies: Default::default(),
        });
        plan.add(Effect::Create(consumer));

        let graph = build_dependency_graph(&plan);
        let (roots, dependents) = build_single_parent_tree(&graph);
        assert_eq!(roots, vec![0, 1]);
        assert_eq!(
            dependents.get(&0),
            Some(&vec![2]),
            "wait must use the resource identity"
        );
        assert_eq!(
            dependents.get(&1),
            Some(&vec![3]),
            "value reference must use the binding"
        );
    }

    #[test]
    fn display_dependencies_merge_typed_ids_and_value_bindings_in_either_order() {
        for alias_first in [false, true] {
            let actual =
                resolved(Resource::new("test.Resource", "shared").with_root_binding("actual"));
            let alias =
                resolved(Resource::new("test.Resource", "unrelated").with_root_binding("shared"));
            let expected = crate::resource::ResolvedDependencies::from_iter([
                actual.resolved_id(),
                alias.resolved_id(),
            ]);
            let consumer = ResolvedResource::from_resolved_parts(
                Resource::new("test.Resource", "consumer")
                    .with_root_binding("consumer")
                    .with_attribute(
                        "references",
                        Value::Concrete(ConcreteValue::List(vec![Value::root_resource_ref(
                            "shared",
                            "identifier",
                            vec![],
                        )])),
                    )
                    .into_value_snapshot(),
                std::iter::once(actual.resolved_id()).collect(),
                Default::default(),
            );
            let mut plan = Plan::new();
            let (first, second) = if alias_first {
                (alias, actual)
            } else {
                (actual, alias)
            };
            plan.add(Effect::Create(first));
            plan.add(Effect::Create(second));
            plan.add(Effect::Create(consumer));

            let graph = build_dependency_graph(&plan);
            assert_eq!(
                graph.effect_deps.get(&2),
                Some(&expected),
                "surviving value bindings and resolved IDs must both produce display edges",
            );
            assert_eq!(
                graph.binding_to_effect.get(&absolute("shared")),
                Some(&usize::from(!alias_first)),
                "an authored binding takes precedence over an identity's fallback address",
            );
        }
    }

    #[test]
    fn deferred_for_wait_iterable_is_parented_under_wait_unless_target_is_direct() {
        for replace in [false, true] {
            for (direct_value, explicit_target) in [(false, false), (true, false), (false, true)] {
                let cert = Resource::with_provider("mock", "test.Managed", "cert-row", None)
                    .with_absolute_binding(absolute("cert"));
                let wait = crate::parser::WaitBinding {
                    binding: absolute("ready"),
                    target: absolute("cert"),
                    until_raw: "cert.ready == true".into(),
                    until_predicate: crate::parser::UntilPredicateAst {
                        root: absolute("cert"),
                        attribute_segments: vec!["ready".into()],
                        rhs: Value::Concrete(ConcreteValue::Bool(true))
                            .try_into()
                            .unwrap(),
                    },
                    timeout_secs: None,
                    depends_on: Default::default(),
                    line: 1,
                    declaration: Default::default(),
                };
                let mut parsed = crate::parser::ExpandedInferredFile::default()
                    .with_resources_for_test(vec![cert.clone()]);
                parsed.wait_bindings.push(wait.clone());
                let graph = crate::resolved_graph::resolve_expanded_graph(parsed.into()).unwrap();
                let cert = graph
                    .resolve_resource(cert, &crate::schema::SchemaRegistry::new())
                    .unwrap();
                let wait = graph.resolve_wait_binding(&wait).unwrap();
                let cert_id = cert.resolved_id();
                let wait_id = wait.id.as_resolved().clone();
                let mut child = LoopResource::with_provider("mock", "test.Consumer", "ds", None);
                if direct_value {
                    child = child.with_attribute(
                        "input",
                        Value::root_resource_ref("cert", "identifier", vec![])
                            .into_placeholder_type(),
                    );
                }
                if explicit_target {
                    child.dependencies.depends_on = vec![absolute("cert")].into();
                }
                let template = DeferredForExpression::new(
                    None,
                    1,
                    "for item in ready.items".into(),
                    crate::parser::DeferredForTarget::bound(absolute("ds")).unwrap(),
                    Value::root_resource_ref("ready", "items", vec![]),
                    ForBinding::Simple("item".into()),
                    child,
                );
                let (template, dependencies) = graph.compile_deferred_for(template).unwrap();
                let deferred = if replace {
                    Effect::DeferredReplace(Box::new(crate::effect::DeferredReplacePayload::new(
                        NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                            id: ResolvedResourceId::with_provider_identity(
                                "mock",
                                "test.Consumer",
                                "ds[0]",
                                None,
                            ),
                            identifier: crate::effect::fixture_applied_identifier("ds-old"),
                            generation: crate::effect::EffectGeneration::Current,
                            directives: Default::default(),
                            binding: Some(absolute("ds[0]")),
                            dependencies: Default::default(),
                            explicit_dependencies: Default::default(),
                            blocked_by_updates: Default::default(),
                            previous_attributes: Default::default(),
                        }])
                        .unwrap(),
                        Box::new(template),
                        dependencies,
                    )))
                } else {
                    Effect::DeferredCreate(crate::effect::DeferredCreatePayload::new(
                        Box::new(template),
                        dependencies,
                    ))
                };
                assert!(deferred.blocking_keys().contains(&cert_id));
                assert!(deferred.blocking_keys().contains(&wait_id));
                let mut plan = Plan::new();
                plan.add(Effect::Create(cert));
                plan.add(Effect::Wait {
                    id: wait_id.clone(),
                    target_id: wait.target_id,
                    until: WaitPredicate::equals(
                        AttrPath::single("ready"),
                        wait.until_predicate.rhs,
                    )
                    .unwrap(),
                    until_surface: wait.until_raw,
                    timeout: Duration::from_secs(60),
                    interval: Duration::from_secs(1),
                    explicit_dependencies: wait.explicit_dependencies,
                });
                plan.add(deferred);

                let graph = build_dependency_graph(&plan);
                let has_direct_target = direct_value || explicit_target;
                let mut expected_dependencies =
                    crate::resource::ResolvedDependencies::from_iter([wait_id]);
                if has_direct_target {
                    expected_dependencies.insert(cert_id);
                }
                assert_eq!(graph.effect_deps.get(&2), Some(&expected_dependencies));
                assert_eq!(graph.binding_to_effect.get(&absolute("ds")), Some(&2));
                let (roots, children) = build_single_parent_tree(&graph);
                assert_eq!(roots, [0]);
                let expected_parent = if has_direct_target { 0 } else { 1 };
                assert!(
                    children[&expected_parent].contains(&2),
                    "ds[*] parent: replace={replace}, direct_value={direct_value}, explicit_target={explicit_target}: {children:?}"
                );
                assert!(!children[&(1 - expected_parent)].contains(&2));
            }
        }
    }

    #[test]
    fn deferred_for_source_renders_the_complete_coalesce_expression() {
        let template_resource = LoopResource::new("test.Child", "children");
        let deferred = DeferredForExpression::new(
            None,
            1,
            "for (_, x) in (up.items ?? fallback.items)".to_string(),
            crate::parser::DeferredForTarget::bound(
                crate::resource::absolute_binding_address_for_test("children"),
            )
            .expect("fixture binding is valid"),
            Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(Value::root_resource_ref("up", "items", Vec::new())),
                default: Box::new(Value::root_resource_ref("fallback", "items", Vec::new())),
            }),
            ForBinding::Indexed("_".into(), "x".to_string()),
            template_resource,
        );

        assert_eq!(deferred_for_source(&deferred), "up.items ?? fallback.items");
    }

    #[test]
    fn deferred_for_display_hides_direct_placeholder_access_but_keeps_expressions() {
        let placeholder = LoopValue::Deferred(LoopDeferredValue::Placeholder(LoopSlot::Value));
        let direct_access = crate::resource::apply_postfix_access(
            crate::resource::apply_postfix_access(
                placeholder.clone(),
                PathSegment::Field {
                    name: "resource_record".to_string(),
                },
                0,
                crate::resource::AccessMissPolicy::Error,
            )
            .unwrap(),
            PathSegment::Field {
                name: "name".to_string(),
            },
            0,
            crate::resource::AccessMissPolicy::Error,
        )
        .unwrap();
        assert_eq!(
            render_deferred_for_template_value(&direct_access, "cert", "applies").plain(),
            "(known after cert applies)"
        );
        assert_eq!(
            render_deferred_for_template_value(
                &LoopValue::Concrete(LoopConcreteValue::List(vec![direct_access])),
                "cert",
                "applies",
            )
            .plain(),
            "(known after cert applies)"
        );

        let expression = crate::resource::apply_postfix_access(
            LoopValue::Deferred(LoopDeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::split,
                args: vec![
                    LoopValue::Concrete(LoopConcreteValue::String("/".into()))
                        .try_into()
                        .unwrap(),
                    placeholder.try_into().unwrap(),
                ],
                source_line: (0).into(),
            }),
            PathSegment::Subscript {
                index: Subscript::Int { index: 1 },
            },
            0,
            crate::resource::AccessMissPolicy::Error,
        )
        .unwrap();
        assert_eq!(
            render_deferred_for_template_value(&expression, "cert", "applies").plain(),
            "split('/', (known after cert applies))[1]"
        );
    }

    #[test]
    fn deferred_for_display_does_not_rewrite_marker_text_inside_strings() {
        let value = LoopValue::Concrete(LoopConcreteValue::String(
            "(known after upstream apply: user text)".into(),
        ));

        assert_eq!(
            render_deferred_for_template_value(&value, "cert", "applies").plain(),
            "'(known after upstream apply: user text)'"
        );
    }

    #[test]
    fn deferred_for_display_does_not_rewrite_marker_text_inside_map_keys() {
        let value = LoopValue::Concrete(LoopConcreteValue::Map(indexmap::IndexMap::from([(
            "(known after upstream apply: x)".to_string(),
            LoopValue::Deferred(LoopDeferredValue::Placeholder(LoopSlot::Value)),
        )])));

        assert_eq!(
            render_deferred_for_template_value(&value, "cert", "applies").plain(),
            "{'(known after upstream apply: x)': (known after cert applies)}"
        );
    }

    #[test]
    fn deferred_for_display_rewrites_access_inside_interpolation() {
        let access = crate::resource::apply_postfix_access(
            LoopValue::Deferred(LoopDeferredValue::Placeholder(LoopSlot::Value)),
            PathSegment::Field {
                name: "resource_record_name".to_string(),
            },
            0,
            crate::resource::AccessMissPolicy::Error,
        )
        .unwrap();
        let value = LoopValue::Deferred(LoopDeferredValue::Interpolation(vec![
            LoopInterpolationPart::Expr(access),
            LoopInterpolationPart::Literal(".example".into()),
        ]));

        assert_eq!(
            render_deferred_for_template_value(&value, "cert", "applies").plain(),
            "\"${(known after cert applies)}.example\""
        );
    }

    #[test]
    fn compact_hint_preserves_dotted_string_value() {
        let resource: Resource = Resource::new("test.resource", "dotted-name").with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("A.json".into())),
        );

        assert_eq!(
            extract_compact_hint(
                crate::parser::ResourceRef::<
                    _,
                    crate::resource::NoPlaceholder,
                    crate::resource::LoopSlot,
                >::Resource(&resource),
                None,
            ),
            Some("name: A.json".to_string())
        );
    }

    #[test]
    fn explicit_only_depends_on_edge_is_in_dependency_graph() {
        let role = Resource::new("iam.Role", "role").with_root_binding("role".to_string());
        let mut bucket =
            Resource::new("s3.Bucket", "bucket").with_root_binding("bucket".to_string());
        bucket.dependencies.depends_on = vec![absolute("role")].into();

        let mut plan = Plan::new();
        let mut resources =
            ResolvedResource::collect_resolved([role, bucket]).expect("explicit fixture graph");
        plan.add(Effect::Create(resources.remove(0)));
        plan.add(Effect::Create(resources.remove(0)));
        let graph = build_dependency_graph(&plan);

        let bucket_idx = *graph
            .binding_to_effect
            .get(&absolute("bucket"))
            .expect("bucket effect indexed by binding");
        let bucket_deps = graph
            .effect_deps
            .get(&bucket_idx)
            .expect("bucket effect has deps map entry");
        assert!(
            bucket_deps.contains(&SchedulerKey::with_identity("iam.Role", "role")),
            "explicit depends_on edge should be in dependency graph; got {:?}",
            bucket_deps
        );
    }

    #[test]
    fn replacement_delete_dependencies_and_binding_merge_into_create_node() {
        let igw = Resource::new("ec2.InternetGateway", "igw").with_root_binding("internet_gateway");
        let create = Resource::new("ec2.Vpc", "vpc").with_root_binding("vpc_new");
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(igw)));
        plan.add_replacement(ReplacementGroup {
            changed_create_only: ChangedCreateOnly::new(vec!["cidr_block".to_string()]).unwrap(),
            cascade_ref_hints: Vec::new(),
            consumer_updates: Default::default(),
            replacement: {
                let mut old = crate::effect::DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    blocked_by_updates: Default::default(),
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "ec2.Vpc", "vpc-old",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("vpc-123"),
                    directives: Directives::default(),
                    binding: Some(absolute("vpc_old")),
                    dependencies: crate::test_support::persisted([SchedulerKey::with_identity(
                        "ec2.InternetGateway",
                        "igw",
                    )]),
                    explicit_dependencies: std::iter::once(SchedulerKey::with_identity(
                        "ec2.InternetGateway",
                        "igw",
                    ))
                    .collect(),
                };
                old.previous_attributes =
                    crate::test_support::snapshot_attributes(HashMap::from([(
                        "cidr_block".to_string(),
                        Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
                    )]));
                crate::test_support::checked_replacement(resolved(create), old, true)
            },
        });

        let graph = build_dependency_graph(&plan);

        assert!(
            !graph.effect_deps.contains_key(&2),
            "replacement delete should not be a graph entry"
        );
        assert_eq!(graph.binding_to_effect.get(&absolute("vpc_old")), Some(&1));
        assert_eq!(graph.binding_to_effect.get(&absolute("vpc_new")), Some(&1));
        assert_eq!(
            graph.effect_bindings.get(&1).map(String::as_str),
            Some("vpc_old")
        );
        assert!(
            graph
                .effect_deps
                .get(&1)
                .is_some_and(|deps| deps
                    .contains(&SchedulerKey::with_identity("ec2.InternetGateway", "igw"))),
            "delete-side dependencies should be merged into create deps"
        );

        let (roots, dependents) = build_single_parent_tree(&graph);
        assert_eq!(roots, vec![0]);
        assert_eq!(dependents.get(&0), Some(&vec![1]));
    }

    #[test]
    fn replacement_prior_dependencies_preserve_through_wait_only_exclusions() {
        use crate::resource::{DependencyRoute, ResolvedDependencies, ResolvedDependencyReads};

        for (direct_value, explicit_target) in [(false, false), (true, false), (false, true)] {
            let cert = resolved(Resource::new("test.Resource", "cert").with_root_binding("cert"));
            let cert_id = cert.resolved_id();
            let wait_id = ResolvedResourceId::with_identity("__wait", "ready");
            let historical_id = ResolvedResourceId::with_identity("test.Resource", "former");
            let mut reads = ResolvedDependencyReads::default();
            reads.record_reference(
                cert_id.clone(),
                Some("identifier"),
                "replacement_key",
                "ready.identifier",
                DependencyRoute::ThroughWait,
            );
            reads.insert_known(wait_id.clone(), "identifier");
            let mut resource = Resource::new("test.Resource", "dist")
                .with_root_binding("dist")
                .with_attribute(
                    "replacement_key",
                    Value::root_resource_ref("ready", "identifier", vec![]),
                );
            if direct_value {
                resource = resource.with_attribute(
                    "parent",
                    Value::root_resource_ref("cert", "identifier", vec![]),
                );
                reads.insert_known(cert_id.clone(), "identifier");
            }
            let consumer = ResolvedResource::from_resolved_parts_with_reads(
                resource.with_dependency_phase(()),
                [cert_id.clone(), wait_id.clone()].into_iter().collect(),
                explicit_target
                    .then_some(cert_id.clone())
                    .into_iter()
                    .collect(),
                reads,
            );
            let target_id = crate::wait::ManagedWaitTarget::new(&cert);
            let mut plan = Plan::new();
            plan.add(Effect::Create(cert));
            plan.add(Effect::Wait {
                id: wait_id.clone(),
                target_id,
                until: WaitPredicate::equals(
                    AttrPath::single("identifier"),
                    serde_json::from_value::<crate::wait::WaitRhs>(
                        serde_json::json!({"String": "'ready'"}),
                    )
                    .unwrap(),
                )
                .unwrap(),
                until_surface: "cert.identifier == 'ready'".into(),
                timeout: Duration::from_secs(60),
                interval: Duration::from_secs(1),
                explicit_dependencies: Default::default(),
            });
            let old = DeferredReplaceDelete {
                id: consumer.resolved_id(),
                identifier: crate::effect::fixture_applied_identifier("dist-old"),
                generation: crate::effect::EffectGeneration::Current,
                directives: Default::default(),
                binding: Some(absolute("dist")),
                dependencies: crate::test_support::persisted([
                    cert_id.clone(),
                    historical_id.clone(),
                ]),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
                previous_attributes: Default::default(),
            };
            plan.add_replacement(ReplacementGroup {
                changed_create_only: ChangedCreateOnly::new(vec!["replacement_key".into()])
                    .unwrap(),
                cascade_ref_hints: Vec::new(),
                consumer_updates: Default::default(),
                replacement: crate::test_support::checked_replacement(consumer, old, false),
            });

            let graph = build_dependency_graph(&plan);
            let consumer_index = graph.binding_to_effect[&absolute("dist")];
            let mut expected = ResolvedDependencies::from_iter([wait_id, historical_id]);
            let direct_target = direct_value || explicit_target;
            if direct_target {
                expected.insert(cert_id);
            }
            assert_eq!(graph.effect_deps[&consumer_index], expected);
            let (roots, children) = build_single_parent_tree(&graph);
            assert_eq!(roots, [0]);
            let parent = if direct_target { 0 } else { 1 };
            assert!(children[&parent].contains(&consumer_index), "{children:?}");
            assert!(!children[&(1 - parent)].contains(&consumer_index));
        }
    }

    #[test]
    fn tied_deposed_dependents_produce_the_same_tree_across_fresh_graphs() {
        let id = |binding: &'static str| {
            ResolvedResourceId::with_provider_identity("test", "Widget", binding, None)
        };
        let mut plan = Plan::new();
        for (binding, dependencies) in [("a", vec![]), ("b", vec![]), ("c", vec![id("a")])] {
            plan.add(Effect::Create(ResolvedResource::from_resolved_parts(
                Resource::with_provider("test", "Widget", binding, None)
                    .with_root_binding(binding)
                    .with_dependency_phase(()),
                dependencies.into_iter().collect(),
                Default::default(),
            )));
        }
        for generation in ["111111111111", "222222222222"] {
            plan.add(Effect::Delete {
                id: id("x"),
                identifier: crate::effect::fixture_applied_identifier(generation),
                generation: crate::effect::EffectGeneration::Deposed(
                    serde_json::from_value(serde_json::json!(generation)).unwrap(),
                ),
                directives: Directives::default(),
                binding: Some(absolute("x")),
                dependencies: crate::resource::PersistedDestroyDependencies::decode_persisted(
                    [id("b"), id("c")].into_iter().collect(),
                )
                .unwrap(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            });
        }

        // 0[2[3[1],4]]: the first deposed generation must parent b, and the
        // two x deletes must remain in plan order under c.
        let expected = (
            vec![0],
            HashMap::from([
                (0, vec![2]),
                (1, vec![]),
                (2, vec![3, 4]),
                (3, vec![1]),
                (4, vec![]),
            ]),
        );
        for build in 0..64 {
            let graph = build_dependency_graph(&plan);
            assert_eq!(
                build_single_parent_tree(&graph),
                expected,
                "fresh graph build {build} must use the same parent and sibling order",
            );
        }
    }

    #[test]
    fn deposed_delete_does_not_steal_current_binding_parentage() {
        let main = Resource::new("ec2.Vpc", "main")
            .with_root_binding("main")
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
            );
        let subnet = Resource::new("ec2.Subnet", "subnet")
            .with_root_binding("subnet")
            .with_attribute(
                "vpc_id",
                Value::root_resource_ref("main".to_string(), "vpc_id".to_string(), vec![]),
            )
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.1.1.0/24".into())),
            );
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("main"),
            from: Box::new(State::existing(main.id.clone(), HashMap::new())),
            to: resolved(main),
            changed_attributes: vec!["cidr_block".to_string()],
        });
        plan.add(Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("subnet"),
            from: Box::new(State::existing(subnet.id.clone(), HashMap::new())),
            to: ResolvedResource::from_resolved_parts(
                subnet.with_dependency_phase(()),
                std::iter::once(crate::resource::ResolvedResourceId::with_identity(
                    "ec2.Vpc", "main",
                ))
                .collect(),
                Default::default(),
            ),
            changed_attributes: vec!["cidr_block".to_string()],
        });
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "ec2.Vpc", "main",
            )),
            identifier: crate::effect::fixture_applied_identifier("vpc-old"),
            generation: crate::effect::EffectGeneration::Deposed(
                crate::resource::DeposedKey::new_unique(),
            ),
            directives: Directives::default(),
            binding: Some(absolute("main")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });

        let graph = build_dependency_graph(&plan);
        assert_eq!(
            graph.binding_to_effect.get(&absolute("main")),
            Some(&0),
            "current instance must keep the binding used by dependents"
        );
        assert_eq!(
            graph.effect_bindings.get(&2).map(String::as_str),
            Some("main"),
            "the deposed delete still needs its own display label"
        );

        let (_roots, dependents) = build_single_parent_tree(&graph);
        assert!(
            dependents
                .get(&0)
                .is_some_and(|children| children.contains(&1)),
            "dependent update should hang under the current main update, not the deposed delete; dependents: {dependents:?}"
        );
        assert!(
            !dependents
                .get(&2)
                .is_some_and(|children| children.contains(&1)),
            "deposed delete must not parent the dependent update"
        );
    }

    #[test]
    fn child_render_items_renders_deferred_replace_normally() {
        let template_resource = LoopResource::new("aws.route53.Record", "ignored")
            .with_absolute_binding(absolute("validation_records"));
        let deferred = DeferredForExpression::new(
            None,
            1,
            "for (_, opt) in cert.domain_validation_options".to_string(),
            crate::parser::DeferredForTarget::bound(
                crate::resource::absolute_binding_address_for_test("validation_records"),
            )
            .expect("fixture binding is valid"),
            Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
            ForBinding::Indexed("_".into(), "opt".to_string()),
            template_resource,
        );

        let mut plan = Plan::new();
        plan.add(Effect::DeferredReplace(Box::new(
            crate::test_support::compiled_replace(
                NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "route53.Record",
                        "validation_records[0]",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("record-0"),
                    directives: Directives::default(),
                    binding: Some(absolute("validation_records[0]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                }])
                .expect("fixture has one delete"),
                Box::new(deferred),
            ),
        )));
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "route53.Record",
                "old-record-0",
            )),
            identifier: crate::effect::fixture_applied_identifier("record-0"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Directives::default(),
            binding: Some(absolute("validation_records[0]")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "route53.Record",
                "old-record-abc",
            )),
            identifier: crate::effect::fixture_applied_identifier("record-abc"),
            generation: crate::effect::EffectGeneration::Current,
            directives: Directives::default(),
            binding: Some(absolute("validation_records[abc]")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });

        assert_eq!(
            child_render_items(
                crate::classified_plan::ClassifiedPlan::for_test_plan(&plan).actions(),
                &[0, 1, 2]
            ),
            vec![
                ChildRenderItem::Normal(0),
                ChildRenderItem::Normal(1),
                ChildRenderItem::Normal(2),
            ]
        );
    }

    #[test]
    fn dependency_graph_indexes_deferred_replace_delete_bindings() {
        let template_resource = LoopResource::new("aws.route53.Record", "ignored")
            .with_absolute_binding(absolute("validation_records"));
        let deferred = DeferredForExpression::new(
            None,
            1,
            "for (_, opt) in cert.domain_validation_options".to_string(),
            crate::parser::DeferredForTarget::bound(
                crate::resource::absolute_binding_address_for_test("validation_records"),
            )
            .expect("fixture binding is valid"),
            Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
            ForBinding::Indexed("_".into(), "opt".to_string()),
            template_resource,
        );

        let mut plan = Plan::new();
        plan.add(Effect::DeferredReplace(Box::new(
            crate::test_support::compiled_replace(
                NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                    generation: crate::effect::EffectGeneration::Current,
                    previous_attributes: Default::default(),
                    id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "route53.Record",
                        "validation_records[0]",
                    )),
                    identifier: crate::effect::fixture_applied_identifier("record-0"),
                    directives: Directives::default(),
                    binding: Some(absolute("validation_records[0]")),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                }])
                .expect("fixture has one delete"),
                Box::new(deferred),
            ),
        )));
        plan.add(Effect::Wait {
            id: crate::resource::ResolvedResourceId::with_identity(
                "__wait",
                "wait_validation_record_0",
            ),
            target_id: crate::wait::ManagedWaitTarget::new(
                &crate::resource::ResolvedResource::new(
                    Resource::new("route53.Record", "validation_records[0]")
                        .with_dependency_phase(()),
                ),
            ),
            until: WaitPredicate::equals(
                AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ready'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "status == 'ready'".to_string(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(1),
            explicit_dependencies: Default::default(),
        });

        let graph = build_dependency_graph(&plan);
        assert_eq!(
            graph
                .binding_to_effect
                .get(&absolute("validation_records[0]")),
            Some(&0)
        );

        let wait_idx = *graph
            .binding_to_effect
            .get(&absolute("wait_validation_record_0"))
            .expect("wait effect indexed by binding");
        let wait_deps = graph
            .effect_deps
            .get(&wait_idx)
            .expect("wait effect has deps map entry");
        assert!(
            wait_deps.contains(&SchedulerKey::with_identity(
                "route53.Record",
                "validation_records[0]"
            )),
            "wait should depend on the deferred replace's absorbed resource identity; got {wait_deps:?}"
        );

        let (_roots, dependents) = build_single_parent_tree(&graph);
        assert_eq!(dependents.get(&0), Some(&vec![1]));
    }
}
