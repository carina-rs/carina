//! Destruction policy for a persisted row, including declarations that cannot claim it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::differ::{Orphan, binding_matches_deferred_template};
use crate::effect::{DeferredReplaceDelete, EffectGeneration, ResolvedMovePairs};
use crate::hint::ProjectCommand;
use crate::identifier::OtherInstanceMatches;
use crate::parser::{DeferredForExpression, DeferredForTarget};
use crate::provider::AppliedIdentifier;
use crate::resource::{
    AbsoluteBindingAddress, Directives, LoopDirective, LoopSlot, ModuleSource, NoPlaceholder,
    PersistedDestroyDependencies, PreventDestroy, PreventDestroySource, ProviderDirectiveSchema,
    ResolvedDependencies, ResolvedResourceId, Resource, SnapshotValue, StateDestroyDependencies,
    decompose_binding_address,
};
use crate::schema::{SchemaKind, SchemaRegistry};
use crate::state_row_configuration::{StateRowAddress, StateRowClaim};

pub(crate) fn same_address(a: &ResolvedResourceId, b: &ResolvedResourceId) -> bool {
    a.provider == b.provider
        && a.resource_type == b.resource_type
        && a.identity_str() == b.identity_str()
}

/// Only this exact (one-hop) claim can replace directives recorded in state.
pub(crate) fn declared_to_row(
    id: &ResolvedResourceId,
    moves: &ResolvedMovePairs,
) -> StateRowAddress {
    StateRowAddress::from_resolved(
        moves
            .iter()
            .find(|edge| edge.to() == id)
            .map(|edge| edge.from())
            .unwrap_or(id)
            .clone(),
    )
}

fn connected_addresses(
    id: &ResolvedResourceId,
    moves: &ResolvedMovePairs,
) -> Vec<ResolvedResourceId> {
    if !moves
        .iter()
        .any(|edge| edge.from() == id || edge.to() == id)
    {
        return Vec::new();
    }
    let mut pending = vec![id];
    let mut visited = HashSet::new();
    let mut addresses = Vec::new();
    while let Some(address) = pending.pop() {
        if !visited.insert(address) {
            continue;
        }
        addresses.push(address.clone());
        for edge in moves.iter() {
            if edge.from() == address {
                pending.push(edge.to());
            }
            if edge.to() == address {
                pending.push(edge.from());
            }
        }
    }
    addresses
}

#[derive(Debug, Clone)]
struct Declaration {
    id: ResolvedResourceId,
    source: Option<PreventDestroySource>,
    loop_declaration: Option<ForDeclaration>,
}

/// A retained `for`, including its location and resolved module instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForDeclaration {
    target: DeferredForTarget,
    provider: String,
    resource_type: String,
    provider_instance: Option<String>,
    module: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outer_module: Option<String>,
    file: Option<String>,
    line: usize,
    /// Per-element settings cannot be decided before expanding the list.
    unknown_setting: bool,
}

impl ForDeclaration {
    fn same_kind(&self, row: &ResolvedResourceId) -> bool {
        self.provider == row.provider && self.resource_type == row.resource_type
    }

    fn contains(&self, row: &ResolvedResourceId) -> bool {
        PersistedDestroyDependencies::is_managed_row_address(row)
            && self.same_kind(row)
            && self.target.bound_binding_address().is_some()
            && binding_matches_deferred_template(&row.binding_address(), &self.target)
    }

    fn same_module(
        &self,
        row: &ResolvedResourceId,
        binding: Option<&AbsoluteBindingAddress>,
    ) -> bool {
        let Some(address) = decompose_binding_address(row.identity_str()) else {
            return false;
        };
        // Ancestors end at checked segment boundaries. The last dotted field
        // and all its subscripts belong to the resource, not its owning module.
        let mut parents = address
            .candidate_ancestors()
            .filter(|ancestor| row.identity_str().as_bytes().get(ancestor.len()) == Some(&b'.'));
        if binding.is_some() {
            parents.last() == self.module.as_deref()
        } else {
            // Anonymous identities retain only the outer instance, exactly as
            // identifier::anonymous_identity_stem does. State cannot identify
            // which nested module created a row without a recorded binding.
            parents.next() == self.outer_module.as_deref()
        }
    }

    fn description(&self) -> String {
        let binding = self
            .target
            .bound_binding()
            .map(|name| format!(" `let {name} = for`"))
            .unwrap_or_else(|| " `for`".to_owned());
        format!(
            "the{binding} at {}:{} (provider instance `{}`)",
            self.file.as_deref().unwrap_or("<configuration>"),
            self.line,
            instance(self.provider_instance.as_deref()),
        )
    }
}

/// Why a declaration adds protection without claiming the persisted row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeclaredProtectionReason {
    OtherInstance {
        declared: ResolvedResourceId,
    },
    OtherNameAndInstance {
        declared: ResolvedResourceId,
    },
    MoveConnected {
        declared: ResolvedResourceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declaration: Option<ForDeclaration>,
    },
    LoopChild {
        declaration: ForDeclaration,
    },
    PossibleLoopChild {
        declaration: ForDeclaration,
    },
    FormerlyUnboundLoopChild {
        declaration: ForDeclaration,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredProtection {
    pub source: PreventDestroySource,
    pub reason: DeclaredProtectionReason,
    row: ResolvedResourceId,
    recorded_protection: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    alternative_loops: Vec<ForDeclaration>,
}

#[derive(Debug, Clone, Copy)]
pub enum ProtectionContext {
    Destroy,
    Plan,
}

fn instance(value: Option<&str>) -> &str {
    value.unwrap_or("default")
}

impl DeclaredProtection {
    fn setting_is_unknown(&self) -> bool {
        match &self.reason {
            DeclaredProtectionReason::LoopChild { declaration }
            | DeclaredProtectionReason::PossibleLoopChild { declaration }
            | DeclaredProtectionReason::FormerlyUnboundLoopChild { declaration } => {
                declaration.unknown_setting
            }
            DeclaredProtectionReason::MoveConnected { declaration, .. } => declaration
                .as_ref()
                .is_some_and(|declaration| declaration.unknown_setting),
            DeclaredProtectionReason::OtherInstance { .. }
            | DeclaredProtectionReason::OtherNameAndInstance { .. } => false,
        }
    }

    /// Shared command-facing text. Planning never offers destroy's force flag.
    pub fn message(&self, context: ProtectionContext, project_dir: &Path) -> String {
        let apply = ProjectCommand::new("apply", project_dir);
        let opt_out = match self.source {
            PreventDestroySource::ExplicitDirective => "remove prevent_destroy",
            PreventDestroySource::SchemaDefault => "set prevent_destroy = false",
        };
        let restore = match self.source {
            PreventDestroySource::ExplicitDirective => "add prevent_destroy again",
            PreventDestroySource::SchemaDefault => "remove `prevent_destroy = false` again",
        };
        let declared_policy = |declared: &ResolvedResourceId| match self.source {
            PreventDestroySource::ExplicitDirective => format!("{declared} has prevent_destroy"),
            PreventDestroySource::SchemaDefault => {
                format!("{declared}'s resource type is protected from destruction by default")
            }
        };
        let row = format!(
            "{} (provider instance `{}`)",
            self.row,
            instance(self.row.provider_instance.as_deref()),
        );
        let apply_instance_note = |declaration: &ForDeclaration| {
            (declaration.provider_instance != self.row.provider_instance).then(|| {
                format!(
                    "if the `for` itself changed its provider instance, change it back to `{}`",
                    instance(self.row.provider_instance.as_deref()),
                )
            })
        };
        let apply_remedy = |declaration: &ForDeclaration| match apply_instance_note(declaration) {
            Some(note) => format!("{note}; then run `{apply}`"),
            None => format!("run `{apply}` first"),
        };
        let unknown_explanation = "the list and the value of prevent_destroy in its body are not known until apply, so carina cannot tell whether this resource may be deleted";
        let unknown_remedy = |declaration: &ForDeclaration| match context {
            ProtectionContext::Destroy => format!(
                "{}; write `prevent_destroy = false` directly in the for body; or use --force",
                apply_remedy(declaration),
            ),
            ProtectionContext::Plan => {
                let keep = match apply_instance_note(declaration) {
                    Some(note) => format!(
                        "undo the change that makes the list unknown and, {note}; then apply"
                    ),
                    None => {
                        "undo the change that makes the list unknown and apply first".to_owned()
                    }
                };
                format!("{keep}, or write `prevent_destroy = false` directly in the for body")
            }
        };
        let (declaration, explanation, apply_first, suggest_let) = match &self.reason {
            DeclaredProtectionReason::OtherInstance { declared }
            | DeclaredProtectionReason::OtherNameAndInstance { declared } => {
                let old = instance(self.row.provider_instance.as_deref());
                let new = instance(declared.provider_instance.as_deref());
                let remedy = if self.recorded_protection {
                    format!(
                        "change the provider instance back to `{old}`, {opt_out} and apply; then change the provider instance and apply; then {restore}"
                    )
                } else {
                    format!(
                        "{opt_out} and apply (this deletes the existing resource and creates a new one), then {restore}"
                    )
                };
                if matches!(
                    &self.reason,
                    DeclaredProtectionReason::OtherNameAndInstance { .. }
                ) {
                    return format!(
                        "Cannot delete {row}: {} and looks like the same resource under a new name and another provider instance (`{new}`, was `{old}`), so continuing would delete the existing resource. To keep it: change the provider instance back to `{old}`, undo any other change that would replace it, and apply; carina then moves it to the new name. To delete it, because you want to move it or because it is a different resource: {remedy}.",
                        declared_policy(declared),
                    );
                }
                return format!(
                    "Cannot delete {row}: {}, but its provider instance (`{new}`) differs from the one the existing resource was created with (`{old}`), so continuing would delete the existing resource. To move it on purpose: {remedy}.",
                    declared_policy(declared),
                );
            }
            DeclaredProtectionReason::MoveConnected {
                declared,
                declaration,
            } => {
                let connection = if same_address(&self.row, declared) && declaration.is_some() {
                    format!("a `moved` block names the address {declared}")
                } else if same_address(&self.row, declared) {
                    format!(
                        "a `moved` block names this resource; the address is also declared by {declared} (provider instance `{}`)",
                        instance(declared.provider_instance.as_deref()),
                    )
                } else {
                    format!(
                        "a `moved` block connects it to {declared} (provider instance `{}`)",
                        instance(declared.provider_instance.as_deref()),
                    )
                };
                if let Some(declaration) = declaration {
                    if declaration.unknown_setting {
                        return format!(
                            "Cannot delete {row}: {connection}; {} may declare that address: {unknown_explanation}. To continue: {}.",
                            declaration.description(),
                            unknown_remedy(declaration),
                        );
                    }
                    let policy = match self.source {
                        PreventDestroySource::ExplicitDirective => {
                            "has prevent_destroy in its body"
                        }
                        PreventDestroySource::SchemaDefault => {
                            "uses a resource type protected from destruction by default"
                        }
                    };
                    return format!(
                        "Cannot delete {row}: {connection}; {} may declare that address and {policy}. To delete it on purpose: {opt_out} in the for body.",
                        declaration.description(),
                    );
                }
                let policy = match self.source {
                    PreventDestroySource::ExplicitDirective => "which has prevent_destroy",
                    PreventDestroySource::SchemaDefault => {
                        "whose resource type is protected from destruction by default"
                    }
                };
                return format!(
                    "Cannot delete {row}: {connection}, {policy}. To delete it on purpose: {opt_out} on that declaration."
                );
            }
            DeclaredProtectionReason::LoopChild { declaration } => {
                let explanation = match self.source {
                    PreventDestroySource::ExplicitDirective => {
                        "the list is not known until apply; prevent_destroy in its body protects this child"
                    }
                    PreventDestroySource::SchemaDefault => {
                        "the list is not known until apply; its resource type is protected from destruction by default"
                    }
                };
                (declaration, explanation, false, false)
            }
            DeclaredProtectionReason::PossibleLoopChild { declaration } => {
                let explanation = match self.source {
                    PreventDestroySource::ExplicitDirective => {
                        "the list is not known until apply, so carina cannot tell whether the for created this resource; prevent_destroy in its body may protect it"
                    }
                    PreventDestroySource::SchemaDefault => {
                        "the list is not known until apply, so carina cannot tell whether the for created this resource; its resource type is protected from destruction by default"
                    }
                };
                (declaration, explanation, true, true)
            }
            DeclaredProtectionReason::FormerlyUnboundLoopChild { declaration } => {
                let explanation = match self.source {
                    PreventDestroySource::ExplicitDirective => {
                        "the list is not known until apply, so carina cannot tell whether the for created this resource before let was added; prevent_destroy in its body may protect it"
                    }
                    PreventDestroySource::SchemaDefault => {
                        "the list is not known until apply, so carina cannot tell whether the for created this resource before let was added; its resource type is protected from destruction by default"
                    }
                };
                (declaration, explanation, true, false)
            }
        };
        let explanation = if declaration.unknown_setting {
            unknown_explanation
        } else {
            explanation
        };
        let mut remedy = if declaration.unknown_setting {
            unknown_remedy(declaration)
        } else {
            match context {
                ProtectionContext::Plan => {
                    let note = apply_instance_note(declaration)
                        .map(|note| format!(" and, {note}"))
                        .unwrap_or_default();
                    format!(
                        "to keep the resource, undo the change that makes the list unknown{note}; to allow the deletion, {opt_out} in the for body"
                    )
                }
                ProtectionContext::Destroy if apply_first => {
                    let apply = apply_remedy(declaration);
                    let outcome = "a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply";
                    if suggest_let {
                        let or = if declaration.provider_instance != self.row.provider_instance {
                            "or "
                        } else {
                            ""
                        };
                        format!(
                            "{apply}: {outcome}; {or}put `let` on the `for` and apply, with the same effect; or {opt_out} in the for body"
                        )
                    } else {
                        format!("{apply}: {outcome}; or {opt_out} in the for body")
                    }
                }
                ProtectionContext::Destroy => format!("{opt_out} in the for body"),
            }
        };
        if matches!(context, ProtectionContext::Destroy)
            && matches!(
                &self.reason,
                DeclaredProtectionReason::PossibleLoopChild { .. }
                    | DeclaredProtectionReason::FormerlyUnboundLoopChild { .. }
            )
        {
            for alternative in &self.alternative_loops {
                remedy.push_str(&format!(
                    "; if the for at {}:{} created it instead, put `let` on that for and apply",
                    alternative.file.as_deref().unwrap_or("<configuration>"),
                    alternative.line,
                ));
            }
        }
        format!(
            "Cannot delete {row}: {}: {explanation}. To continue: {remedy}.",
            declaration.description()
        )
    }
}

/// The reason the shared judgement refused a deletion permit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowDeletionProtection {
    Existing(PreventDestroySource),
    Declared(Box<DeclaredProtection>),
}

impl RowDeletionProtection {
    pub fn source(&self) -> PreventDestroySource {
        match self {
            Self::Existing(source) => *source,
            Self::Declared(protection) => protection.source,
        }
    }

    /// Unknown per-element expressions block deletion without asserting that
    /// their value has already resolved to true.
    pub fn resolved_source(&self) -> Option<PreventDestroySource> {
        if let Self::Declared(protection) = self
            && protection.setting_is_unknown()
        {
            return None;
        }
        Some(self.source())
    }
}

/// Permission to delete this exact persisted row. Ordinary deletion requires
/// the judgement's permission; [`DeclaredProtections::force_delete`] is the
/// explicitly named bypass.
///
/// ```compile_fail,E0423
/// use carina_core::{resource::ResolvedResourceId, row_protection::DeletableRow};
/// fn forge(id: ResolvedResourceId) -> DeletableRow { DeletableRow(id) }
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::row_protection::DeletableRow;
/// let permit = DeletableRow::default();
/// ```
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct DeletableRow(ResolvedResourceId);

impl DeletableRow {
    pub fn as_resolved(&self) -> &ResolvedResourceId {
        &self.0
    }

    pub(crate) fn matches_row(&self, row: &crate::planning_state::PlanningStateRow) -> bool {
        &self.0 == row.resolved_id()
    }

    /// Consuming the permit fixes both the address and generation of an orphan delete.
    pub(crate) fn orphan_delete(
        self,
        orphan: &Orphan,
        identifier: AppliedIdentifier,
        previous_attributes: BTreeMap<String, SnapshotValue>,
    ) -> DeferredReplaceDelete {
        assert_eq!(self.0.as_inner(), orphan.current().id());
        let persisted = orphan.directives();
        let mut dependencies = orphan.destroy_dependencies().clone();
        dependencies.extend_projected(&StateDestroyDependencies::without_recorded_kinds(
            persisted.depends_on.clone(),
        ));
        DeferredReplaceDelete {
            id: self.0,
            identifier,
            generation: EffectGeneration::Current,
            directives: persisted.into(),
            binding: orphan.binding_address().cloned(),
            dependencies: dependencies.into(),
            explicit_dependencies: persisted.depends_on.to_resolved_dependencies(),
            blocked_by_updates: ResolvedDependencies::default(),
            previous_attributes,
        }
    }
}

/// Configuration claims and all additive declaration protection, resolved once.
/// Additive protection never enters `claims`: only exact claims replace state policy.
pub struct DeclaredProtections {
    claims: IndexMap<StateRowAddress, Vec<StateRowClaim>>,
    declarations: Vec<Declaration>,
    other_instance_matches: OtherInstanceMatches,
    represented_moves: BTreeSet<ResolvedResourceId>,
    // Keep alternatives: a recorded false only opts out of unknown settings.
    connected: BTreeMap<ResolvedResourceId, Vec<Declaration>>,
    loops: Vec<(ForDeclaration, Option<PreventDestroySource>)>,
}

impl DeclaredProtections {
    pub fn new<'r, 't, D: 'r, TD: 't>(
        resources: impl IntoIterator<
            Item = &'r Resource<ModuleSource, NoPlaceholder, AbsoluteBindingAddress, D>,
        >,
        templates: impl IntoIterator<
            Item = &'t DeferredForExpression<
                ModuleSource,
                NoPlaceholder,
                LoopSlot,
                AbsoluteBindingAddress,
                TD,
            >,
        >,
        moves: &ResolvedMovePairs,
        other_instance_matches: &OtherInstanceMatches,
        schemas: &SchemaRegistry,
    ) -> Self {
        let mut claims: IndexMap<StateRowAddress, Vec<StateRowClaim>> = IndexMap::new();
        let mut declarations = Vec::new();
        let mut connected: BTreeMap<ResolvedResourceId, Vec<Declaration>> = BTreeMap::new();
        for resource in resources {
            let Some(id) = ResolvedResourceId::try_new(resource.id.clone()) else {
                continue;
            };
            let source = schemas
                .resolve_directives(id.as_inner(), SchemaKind::Resource, &resource.directives)
                .prevent_destroy_source();
            claims
                .entry(declared_to_row(&id, moves))
                .or_default()
                .push(StateRowClaim {
                    directives: resource.directives.clone(),
                    binding: resource.binding.clone(),
                    protection: source,
                });
            let declaration = Declaration {
                id,
                source,
                loop_declaration: None,
            };
            if source.is_some() {
                // Every declaration at a move address may add protection,
                // including another provider instance at the same address.
                let addresses: BTreeSet<_> = moves
                    .iter()
                    .flat_map(|edge| [edge.from(), edge.to()])
                    .filter(|address| same_address(address, &declaration.id))
                    .flat_map(|address| connected_addresses(address, moves))
                    .collect();
                for address in addresses {
                    connected
                        .entry(address)
                        .or_default()
                        .push(declaration.clone());
                }
            }
            declarations.push(declaration);
        }
        let loops: Vec<_> = templates
            .into_iter()
            .map(|template| {
                let resource = template.template_resource().as_resource();
                let (source, unknown_setting) =
                    match resource.directives.template_prevent_destroy_setting() {
                        LoopDirective::Resolved(setting) => (
                            setting
                                .resolve(ProviderDirectiveSchema::for_id(
                                    schemas,
                                    &resource.id,
                                    SchemaKind::Resource,
                                ))
                                .source(),
                            false,
                        ),
                        // This is an authored per-element expression, not an unspecified
                        // setting. Refuse a matching deletion until its value is known.
                        LoopDirective::PerElement(_) => {
                            (Some(PreventDestroySource::ExplicitDirective), true)
                        }
                    };
                (
                    ForDeclaration {
                        target: template.target().clone(),
                        provider: resource.id.provider.clone(),
                        resource_type: resource.id.resource_type.clone(),
                        provider_instance: resource.id.provider_instance.clone(),
                        module: resource
                            .module_source
                            .as_ref()
                            .and_then(ModuleSource::identity_scope)
                            .map(|scope| scope.key().to_owned()),
                        outer_module: resource
                            .module_source
                            .as_ref()
                            .and_then(ModuleSource::outer_instance_identity)
                            .map(|identity| identity.as_str().to_owned()),
                        file: template.file().map(str::to_owned),
                        line: template.line(),
                        unknown_setting,
                    },
                    source,
                )
            })
            .collect();
        // An unexpanded bound loop can still declare a move destination. It
        // adds group protection without claiming any row before expansion.
        for (declaration, source) in &loops {
            let Some(source) = source else {
                continue;
            };
            for destination in moves
                .iter()
                .map(|edge| edge.to())
                .filter(|destination| declaration.contains(destination))
                .collect::<BTreeSet<_>>()
            {
                let protection = Declaration {
                    id: ResolvedResourceId::with_provider_identity(
                        declaration.provider.clone(),
                        declaration.resource_type.clone(),
                        destination.identity().clone(),
                        declaration.provider_instance.clone(),
                    ),
                    source: Some(*source),
                    loop_declaration: Some(declaration.clone()),
                };
                for address in connected_addresses(destination, moves) {
                    connected
                        .entry(address)
                        .or_default()
                        .push(protection.clone());
                }
            }
        }
        // A move only stands for a row when its connected group reaches a
        // declaration. A misspelled destination must not hide a possible child.
        let mut pending: BTreeSet<_> = moves
            .iter()
            .flat_map(|edge| [edge.from().clone(), edge.to().clone()])
            .collect();
        let mut represented_moves = BTreeSet::new();
        while let Some(address) = pending.pop_first() {
            let group = connected_addresses(&address, moves);
            let represented = group.iter().any(|address| {
                declarations
                    .iter()
                    .any(|declaration| same_address(&declaration.id, address))
                    || loops
                        .iter()
                        .any(|(declaration, _)| declaration.contains(address))
            });
            for address in group {
                pending.remove(&address);
                if represented {
                    represented_moves.insert(address);
                }
            }
        }
        Self {
            claims,
            declarations,
            other_instance_matches: other_instance_matches.clone(),
            represented_moves,
            connected,
            loops,
        }
    }

    pub fn claimed_addresses(&self) -> impl Iterator<Item = &StateRowAddress> {
        self.claims.keys()
    }

    pub fn claims(&self, address: &StateRowAddress) -> &[StateRowClaim] {
        self.claims
            .get(address)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Additive protection only. A bound row is still eligible for an unbound
    /// loop's conservative protection; only formerly-unbound detection uses its
    /// recorded binding, never the spelling of its identity.
    /// This describes declarations without state; `deletion_permit` also
    /// consults recorded per-element settings.
    #[cfg(test)]
    pub(crate) fn for_row(
        &self,
        row: &ResolvedResourceId,
        binding: Option<&AbsoluteBindingAddress>,
    ) -> Option<DeclaredProtection> {
        self.for_row_with_recorded_setting(row, binding, PreventDestroy::Unspecified)
    }

    fn for_row_with_recorded_setting(
        &self,
        row: &ResolvedResourceId,
        binding: Option<&AbsoluteBindingAddress>,
        recorded: PreventDestroy,
    ) -> Option<DeclaredProtection> {
        let protect = |source, reason| DeclaredProtection {
            source,
            reason,
            row: row.clone(),
            recorded_protection: false,
            alternative_loops: Vec::new(),
        };
        let exact = self
            .declarations
            .iter()
            .any(|declaration| &declaration.id == row);
        if let Some(declaration) = self
            .connected
            .iter()
            .filter(|(address, _)| *address == row || (!exact && same_address(address, row)))
            .flat_map(|(_, declarations)| declarations)
            .find(|declaration| {
                recorded != PreventDestroy::Explicit(false)
                    || !declaration
                        .loop_declaration
                        .as_ref()
                        .is_some_and(|declaration| declaration.unknown_setting)
            })
        {
            return Some(protect(
                declaration.source.unwrap(),
                DeclaredProtectionReason::MoveConnected {
                    declared: declaration.id.clone(),
                    declaration: declaration.loop_declaration.clone(),
                },
            ));
        }
        if !exact
            && let Some(declaration) = self.declarations.iter().find(|declaration| {
                same_address(&declaration.id, row) && declaration.source.is_some()
            })
        {
            return Some(protect(
                declaration.source.unwrap(),
                DeclaredProtectionReason::OtherInstance {
                    declared: declaration.id.clone(),
                },
            ));
        }
        if !exact
            && let Some(matched) = self.other_instance_matches.get(row)
            && let Some(declaration) = self
                .declarations
                .iter()
                .filter(|declaration| {
                    matched.contains(&declaration.id) && declaration.source.is_some()
                })
                .min_by_key(|declaration| {
                    declaration.source != Some(PreventDestroySource::ExplicitDirective)
                })
        {
            return Some(protect(
                declaration.source.unwrap(),
                DeclaredProtectionReason::OtherNameAndInstance {
                    declared: declaration.id.clone(),
                },
            ));
        }
        // Apply records per-element results even when destroy cannot expand the
        // list. An explicit false only opts out of an unknown setting; another
        // protecting declaration or a loop with known true must still win.
        let protective_loops = || {
            self.loops.iter().filter(|(declaration, _)| {
                !declaration.unknown_setting || recorded != PreventDestroy::Explicit(false)
            })
        };
        for (declaration, source) in protective_loops() {
            if let Some(source) = source
                && declaration.contains(row)
            {
                return Some(protect(
                    *source,
                    DeclaredProtectionReason::LoopChild {
                        declaration: declaration.clone(),
                    },
                ));
            }
        }
        let represented = self
            .declarations
            .iter()
            .any(|declaration| same_address(&declaration.id, row))
            || self
                .represented_moves
                .iter()
                .any(|address| same_address(address, row))
            || self
                .loops
                .iter()
                .any(|(declaration, _)| declaration.contains(row));
        if represented {
            return None;
        }
        for (declaration, source) in protective_loops() {
            let Some(source) = source else {
                continue;
            };
            if !declaration.same_kind(row) || !declaration.same_module(row, binding) {
                continue;
            }
            let reason = match &declaration.target {
                DeferredForTarget::Unbound { .. } => DeclaredProtectionReason::PossibleLoopChild {
                    declaration: declaration.clone(),
                },
                DeferredForTarget::Bound(_) if binding.is_none() => {
                    DeclaredProtectionReason::FormerlyUnboundLoopChild {
                        declaration: declaration.clone(),
                    }
                }
                DeferredForTarget::Bound(_) => continue,
            };
            let mut protection = protect(*source, reason);
            protection.alternative_loops = self
                .loops
                .iter()
                .filter(|(candidate, source)| {
                    source.is_none()
                        && matches!(&candidate.target, DeferredForTarget::Unbound { .. })
                        && candidate.same_kind(row)
                        && candidate.same_module(row, binding)
                })
                .map(|(candidate, _)| candidate.clone())
                .collect();
            return Some(protection);
        }
        None
    }

    pub fn deletion_permit(
        &self,
        orphan: &Orphan,
        schemas: &SchemaRegistry,
    ) -> Result<DeletableRow, RowDeletionProtection> {
        let address = StateRowAddress::from_refresh_row(orphan);
        let row = address.as_resolved();
        let recorded = orphan.directives();
        let claims = self.claims(&address);
        if let Some(source) = StateRowClaim::preferred(claims).and_then(StateRowClaim::protection) {
            return Err(RowDeletionProtection::Existing(source));
        }
        let recorded_source = schemas
            .resolve_directives(
                row.as_inner(),
                SchemaKind::Resource,
                &Directives::from(recorded),
            )
            .prevent_destroy_source();
        if let Some(mut protection) = self.for_row_with_recorded_setting(
            row,
            orphan.binding_address(),
            recorded.prevent_destroy_setting(),
        ) {
            if let Some(source) = recorded_source
                && !matches!(
                    &protection.reason,
                    DeclaredProtectionReason::OtherInstance { .. }
                        | DeclaredProtectionReason::OtherNameAndInstance { .. }
                )
            {
                return Err(RowDeletionProtection::Existing(source));
            }
            protection.recorded_protection = recorded_source.is_some();
            return Err(RowDeletionProtection::Declared(Box::new(protection)));
        }
        if claims.is_empty()
            && let Some(source) = recorded_source
        {
            return Err(RowDeletionProtection::Existing(source));
        }
        Ok(DeletableRow(row.clone()))
    }

    /// The destroy command's explicit `--force` override.
    pub fn force_delete(row: &ResolvedResourceId) -> DeletableRow {
        DeletableRow(row.clone())
    }
}

#[cfg(test)]
mod tests;
