//! Application state for the TUI plan viewer

use std::collections::{BTreeMap, HashMap, HashSet};

use carina_core::classified_plan::{ClassifiedPlan, PlanAction, PlanActions};
use carina_core::detail_rows::{
    DetailLevel, DetailRow, HistoricalDisplayAttributes, OtherChanges, PlanDisplay,
};
use carina_core::explicit::ExplicitFieldsView;
#[cfg(test)]
use carina_core::plan::Plan;
use carina_core::plan::{PlanSummary, ReplaceDisplayInfo};
use carina_core::plan_tree::{
    build_dependency_graph_from_actions, build_single_parent_tree, deferred_for_detail_rows,
    deferred_for_display_name, deferred_for_verb, extract_compact_hint,
};
use carina_core::provider::{HostResult, ProviderRouter};
use carina_core::resource::ResourceId;
use carina_core::schema::SchemaRegistry;
use ratatui::widgets::ListState;

/// A node in the tree view representing one effect
#[derive(Debug)]
pub struct TreeNode {
    /// Effect type label for display
    pub effect_label: String,
    /// Resource type (e.g., "awscc.ec2.Vpc") for display
    pub resource_type: String,
    /// Name part (binding name or compact hint) for display
    pub name_part: String,
    /// Symbol prefix ("+", "~", "-", "+/-", "-/+", "<=")
    pub symbol: String,
    /// The effect kind for coloring
    pub kind: EffectKind,
    /// Detail rows for the detail panel, computed by the shared core builder.
    pub detail_rows: Vec<DetailRow>,
    /// Indices of child nodes in the tree
    pub children: Vec<usize>,
    /// Nesting depth (0 = root)
    pub depth: usize,
    /// Parent node index, if any
    pub parent: Option<usize>,
}

/// Simplified effect kind for coloring
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectKind {
    Read,
    Create,
    Update,
    Replace,
    Delete,
    Wait,
}

/// Which panel currently has focus
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusedPanel {
    Tree,
    Detail,
}

/// Application state
pub struct App {
    /// Tree nodes (one per effect)
    pub nodes: Vec<TreeNode>,
    /// Currently selected index in the visible node list
    pub selected: usize,
    /// List state for ratatui scrolling
    pub list_state: ListState,
    /// Plan summary for display (plain text)
    pub summary: String,
    /// Plan summary counts for colored display
    pub plan_summary: PlanSummary,
    /// Which panel currently has focus
    pub focused_panel: FocusedPanel,
    /// Vertical scroll offset for the detail panel
    pub detail_scroll: u16,
    /// Scroll offset for the tree panel (index of item at top of visible area)
    pub tree_scroll_offset: usize,
    /// Height of the tree panel's inner area (updated each frame)
    pub tree_area_height: usize,
    /// Whether search mode is active (user is typing a query)
    pub search_active: bool,
    /// Current search query string
    pub search_query: String,
    /// Indices of visible nodes that match the search query
    pub search_matches: Vec<usize>,
    /// Index into `search_matches` for the current match
    pub current_match: usize,
    /// Selected row index in the detail panel (for attribute navigation)
    pub detail_selected: usize,
    /// Navigation history stack (stores absolute node indices for back navigation)
    pub nav_stack: Vec<usize>,
    /// Tab completion candidates (sorted, unique)
    tab_candidates: Vec<String>,
    /// Current index into tab_candidates for cycling
    tab_index: usize,
    /// The query prefix that was used for the current tab completion cycle
    tab_prefix: String,
}

impl App {
    #[cfg(test)]
    pub(crate) fn for_plan(plan: &Plan, schemas: &SchemaRegistry) -> Self {
        let historical_display = HistoricalDisplayAttributes::for_test_plan(plan);
        let (schemas, provider) = carina_core::provider::comparison_fixture_for_test(
            schemas,
            plan.effects()
                .iter()
                .map(carina_core::effect::Effect::resource_id),
        );
        Self::new(
            &carina_core::classified_plan::ClassifiedPlan::for_test_plan(plan),
            &schemas,
            &historical_display,
            None,
            &provider,
            carina_core::detail_rows::DetailComparisons::Planning(
                &carina_core::references::prepare_empty_for_tests(),
            ),
            OtherChanges::Present,
        )
        .expect("test plan display must resolve every comparison")
    }

    pub fn new(
        plan: &ClassifiedPlan,
        schemas: &SchemaRegistry,
        historical_display: &HistoricalDisplayAttributes,
        prev_explicit: Option<&HashMap<ResourceId, ExplicitFieldsView>>,
        provider: &ProviderRouter,
        comparisons: carina_core::detail_rows::DetailComparisons<'_>,
        other_changes: OtherChanges,
    ) -> HostResult<Self> {
        Self::from_display(
            PlanDisplay::unprepared(plan, historical_display, comparisons, other_changes),
            schemas,
            prev_explicit,
            provider,
        )
    }

    pub fn from_display<S: Clone, V: carina_core::resource::PlanValueKind>(
        display: PlanDisplay<'_, S, V>,
        schemas: &SchemaRegistry,
        prev_explicit: Option<&HashMap<ResourceId, ExplicitFieldsView>>,
        provider: &ProviderRouter,
    ) -> HostResult<Self> {
        let show_completed_reads = display.has_changes();
        let plan = display.plan();
        let replacement_display: Vec<_> = plan.replace_display_info().collect();
        let replacement_create_info: HashMap<_, _> = replacement_display
            .iter()
            .map(|metadata| (metadata.create_idx, *metadata))
            .collect();
        let effects = display.actions();
        let nodes = effects
            .indexed()
            .map(|(idx, _)| {
                effect_to_node(
                    &display,
                    idx,
                    schemas,
                    replacement_create_info.get(&idx).copied(),
                    prev_explicit,
                    provider,
                )
                .map(|node| (idx, node))
            })
            .collect::<HostResult<BTreeMap<_, _>>>()?;
        Ok(Self::from_nodes(
            plan,
            effects,
            nodes,
            replacement_display,
            show_completed_reads,
        ))
    }

    fn from_nodes<S: Clone, V: carina_core::resource::PlanValueKind>(
        plan: &ClassifiedPlan<S, V>,
        effects: &PlanActions<S, V>,
        mut nodes: BTreeMap<usize, TreeNode>,
        replacement_display: Vec<ReplaceDisplayInfo<'_>>,
        show_completed_reads: bool,
    ) -> Self {
        let replacement_delete_indices: HashSet<_> = replacement_display
            .iter()
            .map(|metadata| metadata.delete_idx)
            .collect();
        let replacement_create_info: HashMap<_, _> = replacement_display
            .iter()
            .map(|metadata| (metadata.create_idx, *metadata))
            .collect();
        let plan_summary = plan.summary();

        // Build tree structure from dependency analysis
        build_tree_structure(plan, effects, &mut nodes);

        // Shorten effect labels: strip provider prefix, use binding or compact hint
        shorten_effect_labels(effects, &mut nodes);

        let mut suppressed = HashSet::new();

        // Suppress Move nodes when an Update exists for the same target,
        // matching CLI behavior (the move info is shown as annotation on Update).
        let update_or_replace_targets: HashSet<ResourceId> = effects
            .indexed()
            .filter_map(|(idx, e)| match e {
                PlanAction::Update {
                    to,
                    from: _,
                    identifier: _,
                    changed_attributes: _,
                } => Some(to.id.clone()),
                PlanAction::Create(r) if replacement_create_info.contains_key(&idx) => {
                    Some(r.id.clone())
                }
                PlanAction::DeferredRead { resource: _ }
                | PlanAction::Create(_)
                | PlanAction::ResumeCreate {
                    resource: _,
                    started_at: _,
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
                | PlanAction::DeferredReplace(_) => None,
            })
            .collect();

        suppressed.extend(replacement_delete_indices.iter().copied());

        suppressed.extend(
            effects
                .indexed()
                .filter_map(|(i, e)| {
                    if let PlanAction::Move(edge) = e
                        && update_or_replace_targets.contains(edge.to())
                    {
                        return Some(i);
                    }
                    None
                })
                .collect::<HashSet<_>>(),
        );

        nodes.retain(|idx, _| !suppressed.contains(idx));
        // Map original effect indices to the final contiguous display indices.
        let index_map: HashMap<_, _> = nodes
            .keys()
            .enumerate()
            .map(|(new_idx, &old_idx)| (old_idx, new_idx))
            .collect();
        let mut nodes: Vec<_> = nodes
            .into_values()
            .map(|mut node| {
                node.parent = node.parent.and_then(|p| index_map.get(&p).copied());
                node.children = node
                    .children
                    .into_iter()
                    .filter_map(|c| index_map.get(&c).copied())
                    .collect();
                node
            })
            .collect();

        for (id, key) in plan.standalone_abandoned_deposed_generations() {
            let name_part = format!(
                "{} {}",
                id.identity_str(),
                carina_core::plan_tree::abandoned_deposed_note(key)
            );
            nodes.push(TreeNode {
                effect_label: format!("{} {name_part}", id.display_type()),
                resource_type: id.display_type(),
                name_part,
                symbol: "~".to_string(),
                kind: EffectKind::Update,
                detail_rows: Vec::new(),
                children: Vec::new(),
                depth: 0,
                parent: None,
            });
        }

        for object in plan.kept_objects() {
            let notice = object.notice();
            nodes.push(TreeNode {
                effect_label: notice.clone(),
                resource_type: String::new(),
                name_part: notice,
                symbol: String::new(),
                kind: EffectKind::Read,
                detail_rows: Vec::new(),
                children: Vec::new(),
                depth: 0,
                parent: None,
            });
        }

        if show_completed_reads && !plan.completed_reads().is_empty() {
            let header = nodes.len();
            let children = (header + 1..header + 1 + plan.completed_reads().len()).collect();
            nodes.push(TreeNode {
                effect_label: "Data sources read during plan:".to_string(),
                resource_type: "Data sources read during plan:".to_string(),
                name_part: String::new(),
                symbol: String::new(),
                kind: EffectKind::Read,
                detail_rows: Vec::new(),
                children,
                depth: 0,
                parent: None,
            });
            for read in plan.completed_reads() {
                nodes.push(TreeNode {
                    effect_label: read.id().human().to_string(),
                    resource_type: read.id().display_type(),
                    name_part: read.id().identity_display().to_string(),
                    symbol: "<=".to_string(),
                    kind: EffectKind::Read,
                    detail_rows: read.detail_rows(DetailLevel::Full),
                    children: Vec::new(),
                    depth: 1,
                    parent: Some(header),
                });
            }
        }
        Self::from_final_nodes(nodes, plan_summary)
    }

    pub fn from_state_inventory(
        inventory: carina_core::detail_rows::StateInventoryDisplay,
    ) -> Self {
        let summary = inventory.summary();
        let nodes = inventory
            .rows
            .into_iter()
            .map(|row| TreeNode {
                effect_label: format!("{} {}", row.resource_type, row.name),
                resource_type: row.resource_type,
                name_part: row.name,
                symbol: "<=".to_string(),
                kind: EffectKind::Read,
                detail_rows: row.details,
                children: row.children,
                depth: row.depth,
                parent: row.parent,
            })
            .collect();
        Self::from_final_nodes(nodes, summary)
    }

    fn from_final_nodes(nodes: Vec<TreeNode>, plan_summary: PlanSummary) -> Self {
        let mut list_state = ListState::default();
        if !nodes.is_empty() {
            list_state.select(Some(0));
        }
        App {
            nodes,
            selected: 0,
            list_state,
            summary: plan_summary.to_string(),
            plan_summary,
            focused_panel: FocusedPanel::Tree,
            detail_scroll: 0,
            tree_scroll_offset: 0,
            tree_area_height: 0,
            detail_selected: 0,
            nav_stack: Vec::new(),
            search_active: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            current_match: 0,
            tab_candidates: Vec::new(),
            tab_index: 0,
            tab_prefix: String::new(),
        }
    }

    /// Returns all node indices in DFS tree order.
    ///
    /// When a search query is active, only matching nodes and their ancestors
    /// are included (filter mode). Otherwise, all nodes are returned.
    pub fn visible_nodes(&self) -> Vec<usize> {
        let all_dfs = self.all_nodes_dfs();
        if self.search_query.is_empty() {
            return all_dfs;
        }
        // Compute the set of matching node indices and their ancestors
        let match_set = self.matching_node_indices();
        if match_set.is_empty() {
            return all_dfs;
        }
        let mut visible_set: HashSet<usize> = HashSet::new();
        #[allow(clippy::iter_over_hash_type)]
        // This only unions membership with ancestors. Output filters all_dfs,
        // whose order is independent of the set's traversal.
        for &idx in &match_set {
            visible_set.insert(idx);
            // Walk up ancestors
            let mut cur = self.nodes[idx].parent;
            while let Some(p) = cur {
                if !visible_set.insert(p) {
                    break; // already added this ancestor chain
                }
                cur = self.nodes[p].parent;
            }
        }
        all_dfs
            .into_iter()
            .filter(|idx| visible_set.contains(idx))
            .collect()
    }

    /// Returns all node indices in DFS order (unfiltered).
    fn all_nodes_dfs(&self) -> Vec<usize> {
        let mut result = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.parent.is_none() {
                Self::collect_dfs(idx, &self.nodes, &mut result);
            }
        }
        result
    }

    fn collect_dfs(idx: usize, nodes: &[TreeNode], result: &mut Vec<usize>) {
        result.push(idx);
        for &child in &nodes[idx].children {
            Self::collect_dfs(child, nodes, result);
        }
    }

    /// Number of visible nodes
    pub fn visible_count(&self) -> usize {
        self.visible_nodes().len()
    }

    /// Returns the set of node indices whose effect_label matches the search query.
    fn matching_node_indices(&self) -> HashSet<usize> {
        let mut result = HashSet::new();
        if self.search_query.is_empty() {
            return result;
        }
        let query_lower = self.search_query.to_lowercase();
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.effect_label.to_lowercase().contains(&query_lower) {
                result.insert(idx);
            }
        }
        result
    }

    /// Returns whether a node index is an "ancestor-only" node (shown dimmed).
    ///
    /// A node is ancestor-only if it's visible only because it's an ancestor
    /// of a matching node, but doesn't match the query itself.
    pub fn is_ancestor_only(&self, node_idx: usize) -> bool {
        if self.search_query.is_empty() {
            return false;
        }
        let query_lower = self.search_query.to_lowercase();
        !self.nodes[node_idx]
            .effect_label
            .to_lowercase()
            .contains(&query_lower)
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            if self.selected < self.tree_scroll_offset {
                self.tree_scroll_offset = self.selected;
            }
            self.sync_list_state();
            self.detail_scroll = 0;
            self.detail_selected = 0;
        }
    }

    pub fn move_down(&mut self) {
        let count = self.visible_count();
        if count > 0 && self.selected < count - 1 {
            self.selected += 1;
            if self.tree_area_height > 0
                && self.selected >= self.tree_scroll_offset + self.tree_area_height
            {
                self.tree_scroll_offset = self.selected - self.tree_area_height + 1;
            }
            self.sync_list_state();
            self.detail_scroll = 0;
            self.detail_selected = 0;
        }
    }

    /// Sync `list_state` selection and scroll offset to match our manual tracking (public for tests).
    #[cfg(test)]
    pub fn sync_list_state_pub(&mut self) {
        self.sync_list_state();
    }

    /// Sync `list_state` selection and scroll offset to match our manual tracking.
    fn sync_list_state(&mut self) {
        self.list_state.select(Some(self.selected));
        *self.list_state.offset_mut() = self.tree_scroll_offset;
    }

    /// Toggle focus between Tree and Detail panels
    pub fn toggle_focus(&mut self) {
        self.focused_panel = match self.focused_panel {
            FocusedPanel::Tree => FocusedPanel::Detail,
            FocusedPanel::Detail => FocusedPanel::Tree,
        };
    }

    /// Scroll the detail panel up by one line
    pub fn detail_scroll_up(&mut self) {
        self.detail_scroll = self.detail_scroll.saturating_sub(1);
    }

    /// Scroll the detail panel down by one line
    pub fn detail_scroll_down(&mut self) {
        self.detail_scroll = self.detail_scroll.saturating_add(1);
    }

    /// Move detail selection up by one row
    pub fn detail_select_up(&mut self) {
        if self.detail_selected > 0 {
            self.detail_selected -= 1;
        }
    }

    /// Move detail selection down by one row
    pub fn detail_select_down(&mut self) {
        if let Some(node) = self.selected_node() {
            let max = node.detail_rows.len().saturating_sub(1);
            if self.detail_selected < max {
                self.detail_selected += 1;
            }
        }
    }

    /// Get the ref_binding of the currently selected detail row, if any
    pub fn selected_detail_ref_binding(&self) -> Option<String> {
        let node = self.selected_node()?;
        let row = node.detail_rows.get(self.detail_selected)?;
        match row {
            DetailRow::Attribute { ref_binding, .. } => ref_binding.clone(),
            _ => None,
        }
    }

    /// Follow a ResourceRef: find the node with the given binding name,
    /// push current node onto nav_stack, and jump to the referenced node.
    /// Returns true if the jump was successful.
    pub fn follow_ref(&mut self, binding: &str) -> bool {
        // Find the node whose binding matches
        let target_node_idx = self.nodes.iter().enumerate().find_map(|(idx, node)| {
            // Check if this node's name_part matches the binding
            if node.name_part == binding {
                Some(idx)
            } else {
                None
            }
        });

        if let Some(target_idx) = target_node_idx {
            // Push current node onto nav_stack
            if let Some(current_idx) = self.selected_node_idx() {
                self.nav_stack.push(current_idx);
            }
            // Find the target in the visible list and jump to it
            let visible = self.visible_nodes();
            if let Some(vis_pos) = visible.iter().position(|&idx| idx == target_idx) {
                self.select_visible_index(vis_pos);
                self.detail_selected = 0;
                return true;
            }
        }
        false
    }

    /// Navigate back to the previous node in the nav_stack.
    /// Returns true if the jump was successful.
    pub fn nav_back(&mut self) -> bool {
        if let Some(prev_idx) = self.nav_stack.pop() {
            let visible = self.visible_nodes();
            if let Some(vis_pos) = visible.iter().position(|&idx| idx == prev_idx) {
                self.select_visible_index(vis_pos);
                self.detail_selected = 0;
                return true;
            }
        }
        false
    }

    /// Get the node index for the currently selected visible row
    pub fn selected_node_idx(&self) -> Option<usize> {
        let nodes = self.visible_nodes();
        nodes.get(self.selected).copied()
    }

    /// Get the currently selected node, if any
    pub fn selected_node(&self) -> Option<&TreeNode> {
        self.selected_node_idx().map(|idx| &self.nodes[idx])
    }

    /// Restore the selection to a previously saved absolute node index.
    ///
    /// Finds the position of `saved_node` in the current `visible_nodes()` list
    /// and sets `selected` accordingly. Falls back to clamping if the node is
    /// not found.
    pub fn restore_selection(&mut self, saved_node: Option<usize>) {
        let visible = self.visible_nodes();
        if let Some(node_idx) = saved_node {
            if let Some(pos) = visible.iter().position(|&idx| idx == node_idx) {
                self.selected = pos;
            } else {
                // Node not in visible list; clamp to last
                self.selected = visible.len().saturating_sub(1);
            }
        } else {
            self.selected = 0;
        }
        // Adjust scroll so the selected item is visible
        if self.selected < self.tree_scroll_offset {
            self.tree_scroll_offset = self.selected;
        } else if self.tree_area_height > 0
            && self.selected >= self.tree_scroll_offset + self.tree_area_height
        {
            self.tree_scroll_offset = self.selected - self.tree_area_height + 1;
        }
        self.sync_list_state();
        self.detail_scroll = 0;
    }

    /// Update search matches based on the current query.
    ///
    /// Matches against each node's `effect_label` (which contains both
    /// the resource type and the name), case-insensitively.
    /// In filter mode, search_matches contains indices into the filtered
    /// visible_nodes() list, pointing only to actual matches (not ancestors).
    pub fn update_search_matches(&mut self) {
        self.search_matches.clear();
        self.current_match = 0;
        // Reset tab completion state when query changes
        self.tab_candidates.clear();
        self.tab_index = 0;
        self.tab_prefix.clear();
        if self.search_query.is_empty() {
            return;
        }
        let query_lower = self.search_query.to_lowercase();
        let visible = self.visible_nodes();
        for (vis_idx, &node_idx) in visible.iter().enumerate() {
            let node = &self.nodes[node_idx];
            if node.effect_label.to_lowercase().contains(&query_lower) {
                self.search_matches.push(vis_idx);
            }
        }
    }

    /// Jump to the match at `current_match` index, updating selection and scroll.
    pub fn jump_to_current_match(&mut self) {
        if let Some(&vis_idx) = self.search_matches.get(self.current_match) {
            self.select_visible_index(vis_idx);
        }
    }

    /// Jump to the next search match. Wraps around to the first match.
    pub fn next_match(&mut self) {
        if self.search_matches.is_empty() {
            return;
        }
        self.current_match = (self.current_match + 1) % self.search_matches.len();
        self.jump_to_current_match();
    }

    /// Jump to the previous search match. Wraps around to the last match.
    pub fn prev_match(&mut self) {
        if self.search_matches.is_empty() {
            return;
        }
        if self.current_match == 0 {
            self.current_match = self.search_matches.len() - 1;
        } else {
            self.current_match -= 1;
        }
        self.jump_to_current_match();
    }

    /// Select a specific visible index and adjust scroll.
    fn select_visible_index(&mut self, vis_idx: usize) {
        self.selected = vis_idx;
        // Adjust scroll so the selected item is visible
        if self.selected < self.tree_scroll_offset {
            self.tree_scroll_offset = self.selected;
        } else if self.tree_area_height > 0
            && self.selected >= self.tree_scroll_offset + self.tree_area_height
        {
            self.tree_scroll_offset = self.selected - self.tree_area_height + 1;
        }
        self.sync_list_state();
        self.detail_scroll = 0;
        self.detail_selected = 0;
    }

    /// Perform tab completion on the current search query.
    ///
    /// Collects unique resource type names and binding/display names from all
    /// tree nodes, then completes from matching candidates. Subsequent Tab
    /// presses cycle through candidates.
    pub fn tab_complete(&mut self) {
        // Check if we're in an active tab-cycling session.
        // We're cycling if candidates exist and the current query matches
        // the last completed candidate (meaning user hasn't typed anything new).
        let is_cycling = !self.tab_candidates.is_empty()
            && self
                .tab_candidates
                .get(self.tab_index)
                .map(|c| *c == self.search_query)
                .unwrap_or(false);

        if is_cycling {
            // Cycle to next candidate
            self.tab_index = (self.tab_index + 1) % self.tab_candidates.len();
        } else {
            // Build new candidate list from current query
            self.tab_prefix = self.search_query.clone();
            self.tab_index = 0;

            let prefix_lower = self.search_query.to_lowercase();
            if prefix_lower.is_empty() {
                self.tab_candidates.clear();
                return;
            }

            let mut candidates: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for node in &self.nodes {
                // Resource type name (e.g., "ec2.Vpc" or "awscc.ec2.Vpc")
                // Use contains() to match anywhere in the dotted name,
                // consistent with how update_search_matches uses contains()
                let rt_lower = node.resource_type.to_lowercase();
                if rt_lower.contains(&prefix_lower) && seen.insert(rt_lower) {
                    candidates.push(node.resource_type.clone());
                }
                // Binding/display name (e.g., "vpc", "subnet")
                let np_lower = node.name_part.to_lowercase();
                if np_lower.contains(&prefix_lower) && seen.insert(np_lower) {
                    candidates.push(node.name_part.clone());
                }
            }
            candidates.sort_by_key(|a| a.to_lowercase());
            self.tab_candidates = candidates;
        }

        if let Some(candidate) = self.tab_candidates.get(self.tab_index) {
            self.search_query = candidate.clone();
            // Don't reset tab state when updating matches for tab completion
            let saved_candidates = std::mem::take(&mut self.tab_candidates);
            let saved_index = self.tab_index;
            let saved_prefix = std::mem::take(&mut self.tab_prefix);
            self.update_search_matches();
            self.tab_candidates = saved_candidates;
            self.tab_index = saved_index;
            self.tab_prefix = saved_prefix;
            if !self.search_matches.is_empty() {
                self.jump_to_current_match();
            }
        }
    }
}

/// Build tree structure by analyzing dependencies between effects.
///
/// This reuses the same dependency-based algorithm from `carina-cli/src/display.rs`:
/// - Builds forward/reverse dependency maps from `ResourceRef` attributes
/// - Assigns each resource a single parent (shallowest dependency)
/// - Sorts siblings by `(resource_type, binding_name, effect_index)`
fn build_tree_structure<S: Clone, V: carina_core::resource::PlanValueKind>(
    plan: &ClassifiedPlan<S, V>,
    effects: &PlanActions<S, V>,
    nodes: &mut BTreeMap<usize, TreeNode>,
) {
    if nodes.is_empty() {
        return;
    }

    // Build dependency graph and single-parent tree using shared logic
    let graph = build_dependency_graph_from_actions(effects.indexed(), plan.replace_display_info());
    let (roots, dependents) = build_single_parent_tree(&graph);

    // Step 3: Compute depth and parent/children relationships via DFS
    fn assign_tree(
        idx: usize,
        depth: usize,
        parent: Option<usize>,
        dependents: &HashMap<usize, Vec<usize>>,
        nodes: &mut BTreeMap<usize, TreeNode>,
    ) {
        let node = nodes.get_mut(&idx).expect("action has a tree node");
        node.depth = depth;
        node.parent = parent;
        let children = dependents.get(&idx).cloned().unwrap_or_default();
        node.children = children.clone();
        for child in children {
            assign_tree(child, depth + 1, Some(idx), dependents, nodes);
        }
    }

    for &root in &roots {
        assign_tree(root, 0, None, &dependents, nodes);
    }

    // Nodes not reached by the tree (e.g., Delete effects with no deps) remain
    // roots with depth 0, parent None, and no children -- the defaults are correct.
}

/// Shorten effect labels: strip provider prefix and use binding name or compact hint.
fn shorten_effect_labels<S, V: carina_core::resource::PlanValueKind>(
    effects: &PlanActions<S, V>,
    nodes: &mut BTreeMap<usize, TreeNode>,
) {
    for (idx, effect) in effects.indexed() {
        let node = nodes.get_mut(&idx).expect("action has a tree node");
        // carina#3181 PR D: `Effect` payloads are typestate structs;
        // reach them through the shared `ResourceLike` view.
        let resource = effect.as_resource_ref();

        if let Some(r) = resource {
            let display_type = r.id().display_type();
            let has_binding = r.binding().is_some();

            let name_part = if has_binding {
                // For bound resources, show the binding name
                r.binding()
                    .map(str::to_string)
                    .unwrap_or_else(|| r.id().identity_display().to_string())
            } else {
                // For anonymous resources, try to extract a compact hint
                let parent_binding = node.parent.and_then(|p_idx| {
                    let p_effect = &effects[p_idx];
                    if let PlanAction::Delete {
                        binding,
                        id: _,
                        identifier: _,
                        generation: _,
                        directives: _,
                        dependencies: _,
                        explicit_dependencies: _,
                        blocked_by_updates: _,
                    } = p_effect
                    {
                        return binding.as_ref().map(ToString::to_string);
                    }
                    p_effect
                        .as_resource_ref()
                        .and_then(|pr| pr.binding().map(str::to_string))
                });
                if let Some(hint) = extract_compact_hint(r, parent_binding.as_deref()) {
                    format!("({})", hint)
                } else {
                    r.id().identity_display().to_string()
                }
            };
            let mut name_part = name_part;
            if let Some(origin) = effect.loop_origin() {
                name_part.push_str("  ");
                origin.append_display_suffix(&mut name_part);
            }

            node.resource_type = display_type.clone();
            node.name_part = name_part.clone();
            node.effect_label = format!("{} {}", display_type, name_part);
        } else if let PlanAction::Move(edge) = effect {
            let to = edge.to();
            let display_type = to.display_type();
            let mut name_part = to.identity_str().to_string();
            if let Some(origin) = effect.loop_origin() {
                name_part.push_str("  ");
                origin.append_display_suffix(&mut name_part);
                node.effect_label.push_str("  ");
                origin.append_display_suffix(&mut node.effect_label);
            }
            node.resource_type = display_type.clone();
            node.name_part = name_part;
        } else if let PlanAction::Delete {
            id,
            identifier,
            generation,
            directives: _,
            binding: _,
            dependencies: _,
            explicit_dependencies: _,
            blocked_by_updates: _,
        } = effect
        {
            let display_type = id.display_type();
            let name_part = if matches!(
                generation,
                carina_core::effect::EffectGeneration::Deposed(_)
            ) {
                format!("{} (deposed {identifier})", id.identity_str())
            } else {
                id.identity_str().to_string()
            };
            node.resource_type = display_type.clone();
            node.name_part = name_part.clone();
            node.effect_label = format!("{} {}", display_type, name_part);
        }
    }
}

fn effect_to_node<S: Clone, V: carina_core::resource::PlanValueKind>(
    display: &PlanDisplay<'_, S, V>,
    index: usize,
    schemas: &SchemaRegistry,
    replacement_info: Option<ReplaceDisplayInfo<'_>>,
    prev_explicit: Option<&HashMap<ResourceId, ExplicitFieldsView>>,
    provider: &ProviderRouter,
) -> HostResult<TreeNode> {
    let mut detail_rows = display
        .detail_rows(
            index,
            DetailLevel::Full,
            Some(schemas),
            prev_explicit,
            provider,
        )?
        .into_owned();
    let plan = display.plan();
    let effect = &display.actions()[index];
    if let PlanAction::Remove { id } = effect {
        detail_rows.extend(plan.abandoned_deposed_generations_for_row(id).map(|key| {
            DetailRow::Text {
                text: format!("abandon deposed generation `{key}`"),
            }
        }));
    }

    Ok(match effect {
        PlanAction::DeferredRead { resource } => TreeNode {
            effect_label: format!("{}", resource.id.human()),
            resource_type: resource.id.display_type(),
            name_part: resource.id.identity_display().to_string(),
            symbol: effect.display_glyph().to_string(),
            kind: EffectKind::Read,
            detail_rows,
            children: Vec::new(),
            depth: 0,
            parent: None,
        },
        PlanAction::Create(resource) => TreeNode {
            effect_label: format!("{}", resource.id.human()),
            resource_type: resource.id.display_type(),
            name_part: resource.id.identity_display().to_string(),
            symbol: replacement_info
                .map(|metadata| {
                    PlanAction::replace_display_glyph(metadata.create_before_destroy).to_string()
                })
                .unwrap_or_else(|| effect.display_glyph().to_string()),
            kind: if replacement_info.is_some() {
                EffectKind::Replace
            } else {
                EffectKind::Create
            },
            detail_rows,
            children: Vec::new(),
            depth: 0,
            parent: None,
        },
        PlanAction::ResumeCreate {
            resource,
            started_at,
        } => TreeNode {
            effect_label: format!(
                "resume create {} (in flight since {started_at})",
                resource.id.human()
            ),
            resource_type: resource.id.display_type(),
            name_part: resource.id.identity_display().to_string(),
            symbol: effect.display_glyph().to_string(),
            kind: EffectKind::Create,
            detail_rows,
            children: Vec::new(),
            depth: 0,
            parent: None,
        },
        PlanAction::Update {
            to,
            from: _,
            identifier: _,
            changed_attributes: _,
        } => {
            let id = &to.id;
            TreeNode {
                effect_label: format!("{}", id.human()),
                resource_type: id.display_type(),
                name_part: id.identity_display().to_string(),
                symbol: effect.display_glyph().to_string(),
                kind: EffectKind::Update,
                detail_rows,
                children: Vec::new(),
                depth: 0,
                parent: None,
            }
        }
        PlanAction::Delete {
            id,
            identifier,
            generation,
            directives: _,
            binding: _,
            dependencies: _,
            explicit_dependencies: _,
            blocked_by_updates: _,
        } => {
            let mut detail_rows = detail_rows;
            if detail_rows.is_empty()
                && let Some(row) =
                    carina_core::detail_rows::action_delete_identifier_fallback_row(effect)
            {
                detail_rows.push(row);
            }
            TreeNode {
                effect_label: format!("{}", id.human()),
                resource_type: id.display_type(),
                name_part: if matches!(
                    generation,
                    carina_core::effect::EffectGeneration::Deposed(_)
                ) {
                    format!("{} (deposed {identifier})", id.identity_str())
                } else {
                    id.identity_str().to_string()
                },
                symbol: effect.display_glyph().to_string(),
                kind: EffectKind::Delete,
                detail_rows,
                children: Vec::new(),
                depth: 0,
                parent: None,
            }
        }
        PlanAction::Import { id, identifier: _ } => TreeNode {
            effect_label: format!("{}", id.human()),
            resource_type: id.display_type(),
            name_part: id.identity_str().to_string(),
            symbol: effect.display_glyph().to_string(),
            kind: EffectKind::Read,
            detail_rows,
            children: Vec::new(),
            depth: 0,
            parent: None,
        },
        PlanAction::Remove { id } => TreeNode {
            effect_label: format!("{}", id.human()),
            resource_type: id.display_type(),
            name_part: id.identity_str().to_string(),
            // carina#3332: avoid the `x` glyph that shape-collides with
            // the `✗` failure indicator. `~` matches the CLI plan
            // tree's Remove symbol; `(remove from state)` annotation
            // disambiguates from Update lines. Mirror Move below in
            // using `EffectKind::Update` so the row renders yellow —
            // `EffectKind::Delete` would color the whole row red and
            // re-introduce the misread the symbol fix was meant to
            // remove.
            symbol: effect.display_glyph().to_string(),
            kind: EffectKind::Update,
            detail_rows,
            children: Vec::new(),
            depth: 0,
            parent: None,
        },
        PlanAction::Move(move_edge) => {
            let from = move_edge.from();
            let to = move_edge.to();
            TreeNode {
                effect_label: format!("{} -> {}", from.human(), to.human()),
                resource_type: to.display_type(),
                name_part: to.identity_str().to_string(),
                symbol: effect.display_glyph().to_string(),
                kind: EffectKind::Update,
                detail_rows,
                children: Vec::new(),
                depth: 0,
                parent: None,
            }
        }
        PlanAction::ReleaseListKeys {
            id,
            attribute: _,
            key_field: _,
            keys: _,
        } => TreeNode {
            effect_label: format!("{} (release keyed list entries)", id.human()),
            resource_type: id.display_type(),
            name_part: id.identity_str().to_string(),
            symbol: effect.display_glyph().to_string(),
            kind: EffectKind::Update,
            detail_rows,
            children: Vec::new(),
            depth: 0,
            parent: None,
        },
        PlanAction::Wait {
            id,
            until_surface,
            target_id: _,
            until: _,
            timeout: _,
            interval: _,
            explicit_dependencies: _,
        } => {
            let binding = id.identity_str().to_string();
            TreeNode {
                effect_label: format!("{} (until {})", binding, until_surface),
                resource_type: "wait".to_string(),
                name_part: binding,
                symbol: effect.display_glyph().to_string(),
                kind: EffectKind::Wait,
                detail_rows,
                children: Vec::new(),
                depth: 0,
                parent: None,
            }
        }
        PlanAction::DeferredCreate(payload) => {
            let template = &payload.template;
            let verb = deferred_for_verb(plan, template);
            let upstream_binding = template.binding_description();
            let mut rows = deferred_for_detail_rows(template, &upstream_binding, verb);
            rows.extend(detail_rows);
            TreeNode {
                effect_label: format!(
                    "{} {}",
                    template.resource_type(),
                    deferred_for_display_name(template, verb)
                ),
                resource_type: template.resource_type().to_string(),
                name_part: deferred_for_display_name(template, verb),
                symbol: effect.display_glyph().to_string(),
                kind: EffectKind::Create,
                detail_rows: rows,
                children: Vec::new(),
                depth: 0,
                parent: None,
            }
        }
        PlanAction::DeferredReplace(payload) => {
            let verb = deferred_for_verb(plan, &payload.template);
            let upstream_binding = payload.template.binding_description();
            let mut rows = deferred_for_detail_rows(&payload.template, &upstream_binding, verb);
            rows.extend(detail_rows);
            TreeNode {
                effect_label: format!(
                    "{} {}",
                    payload.template.resource_type(),
                    deferred_for_display_name(&payload.template, verb)
                ),
                resource_type: payload.template.resource_type().to_string(),
                name_part: deferred_for_display_name(&payload.template, verb),
                symbol: effect.display_glyph().to_string(),
                kind: EffectKind::Replace,
                detail_rows: rows,
                children: Vec::new(),
                depth: 0,
                parent: None,
            }
        }
    })
}

#[cfg(test)]
mod tests;
