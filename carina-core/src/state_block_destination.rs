//! Declaration resolution shared by validation, diagnostics, and plan admission.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::Path;

use crate::effect::{Effect, MoveEdge, ResolvedMoveMismatch, ResolvedMovePairs};
use crate::module_resolver::expander::{parse_synthetic_instance_prefix, split_instance_prefix};
use crate::parser::{
    DeclarationLocation, DeferredForExpression, DeferredForTarget, StateBlock, StateBlockAddress,
};
use crate::plan::Plan;
use crate::resource::{
    AbsoluteBindingAddress, LoopElementOrigin, ModuleSource, NoPlaceholder, PlaceholderKind,
    ResolvedResourceId, Resource, ResourceId, ResourceIdentity, Value, ValueKind,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestinationDeclaration {
    Declared(ResolvedResourceId),
    DeferredChild(ResolvedResourceId),
    Undetermined(UndeterminedReason),
    Undeclared,
}

impl DestinationDeclaration {
    pub fn admissible_id(&self) -> Option<&ResolvedResourceId> {
        match self {
            Self::Declared(id) | Self::DeferredChild(id) => Some(id),
            Self::Undetermined(_) | Self::Undeclared => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndeterminedReason {
    PendingIdentity,
    UnboundDeferredLoop,
    AnonymousModuleInstance {
        destinations: Vec<StateBlockAddress>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct DeferredDestinationTemplate<'a> {
    id: &'a ResourceId,
    module_source: Option<&'a ModuleSource>,
    target: &'a DeferredForTarget<AbsoluteBindingAddress>,
}

impl<'a, P: ValueKind, T: ValueKind, D>
    From<&'a DeferredForExpression<ModuleSource, P, T, AbsoluteBindingAddress, D>>
    for DeferredDestinationTemplate<'a>
{
    fn from(
        template: &'a DeferredForExpression<ModuleSource, P, T, AbsoluteBindingAddress, D>,
    ) -> Self {
        Self {
            id: template.template_resource_id(),
            module_source: template.template_resource().module_source(),
            target: template.target(),
        }
    }
}

/// Match only system-assigned identities; attributes cannot declare an address.
pub fn classify_destination<P: ValueKind, Q: ValueKind, T: ValueKind, D>(
    address: &StateBlockAddress,
    resources: &[impl AsRef<Resource<ModuleSource, P, AbsoluteBindingAddress, D>>],
    deferred_for: &[DeferredForExpression<ModuleSource, Q, T>],
) -> DestinationDeclaration {
    let templates = deferred_for
        .iter()
        .map(DeferredDestinationTemplate::from)
        .collect::<Vec<_>>();
    classify_destination_with_templates(address, resources, &templates)
}

fn classify_destination_with_templates<P: ValueKind, D>(
    address: &StateBlockAddress,
    resources: &[impl AsRef<Resource<ModuleSource, P, AbsoluteBindingAddress, D>>],
    deferred_for: &[DeferredDestinationTemplate<'_>],
) -> DestinationDeclaration {
    let declaration = classify_exact_address(address, resources, deferred_for);
    if !matches!(declaration, DestinationDeclaration::Undeclared) {
        return declaration;
    }
    let Some((prefix, rest)) = split_instance_prefix(address.name_str()) else {
        return DestinationDeclaration::Undeclared;
    };
    let Some((module_name, _)) = parse_synthetic_instance_prefix(prefix) else {
        return DestinationDeclaration::Undeclared;
    };
    let instances = resources
        .iter()
        .map(AsRef::as_ref)
        .filter_map(|resource| resource.module_source.as_ref())
        .chain(
            deferred_for
                .iter()
                .filter_map(|template| template.module_source),
        )
        .filter_map(|source| source.module_call()?.unbound_outer_instance())
        .filter_map(|(module, instance)| (module == module_name).then_some(instance))
        .collect::<BTreeSet<_>>();
    let mut destinations = Vec::new();
    let mut undetermined = None;
    for instance in instances {
        let current = address_under_instance(address, instance, rest);
        let declaration = classify_exact_address(&current, resources, deferred_for);
        if declaration.admissible_id().is_some() {
            destinations.push(current);
        } else if let DestinationDeclaration::Undetermined(reason) = declaration
            && undetermined.is_none()
        {
            undetermined = Some(reason);
        }
    }
    if !destinations.is_empty() {
        destinations.sort_by(|left, right| left.name_str().cmp(right.name_str()));
        destinations.dedup();
        DestinationDeclaration::Undetermined(UndeterminedReason::AnonymousModuleInstance {
            destinations,
        })
    } else {
        undetermined.map_or(
            DestinationDeclaration::Undeclared,
            DestinationDeclaration::Undetermined,
        )
    }
}

fn classify_exact_address<P: ValueKind, D>(
    address: &StateBlockAddress,
    resources: &[impl AsRef<Resource<ModuleSource, P, AbsoluteBindingAddress, D>>],
    deferred_for: &[DeferredDestinationTemplate<'_>],
) -> DestinationDeclaration {
    if let Some((declaration, _)) = matching_declarations(address, resources, deferred_for).next() {
        return declaration;
    }
    if let Some(hash) = crate::identifier::anonymous_identity_discriminator(&address.name) {
        let matches_anonymous = |id: &ResourceId, source: Option<&ModuleSource>| {
            id.provider == address.provider
                && id.resource_type == address.resource_type
                && address.name_str()
                    == format!(
                        "{}_{hash}",
                        crate::identifier::anonymous_identity_stem(id, source)
                    )
        };
        if deferred_for.iter().any(|template| {
            template.target.bound_binding_address().is_none()
                && matches_anonymous(template.id, template.module_source)
        }) {
            return DestinationDeclaration::Undetermined(UndeterminedReason::UnboundDeferredLoop);
        }
        if resources.iter().map(AsRef::as_ref).any(|resource| {
            resource.id.identity().is_none()
                && matches_anonymous(&resource.id, resource.module_source.as_ref())
        }) {
            return DestinationDeclaration::Undetermined(UndeterminedReason::PendingIdentity);
        }
    }
    DestinationDeclaration::Undeclared
}

fn matching_declarations<'a, P: ValueKind + 'a, D: 'a>(
    address: &'a StateBlockAddress,
    resources: &'a [impl AsRef<Resource<ModuleSource, P, AbsoluteBindingAddress, D>> + 'a],
    deferred_for: &'a [DeferredDestinationTemplate<'a>],
) -> impl Iterator<Item = (DestinationDeclaration, Option<&'a ModuleSource>)> + 'a {
    resources
        .iter()
        .map(AsRef::as_ref)
        .filter(move |resource| address.matches_resource_id(&resource.id))
        .map(|resource| {
            (
                DestinationDeclaration::Declared(ResolvedResourceId::new(resource.id.clone())),
                resource.module_source.as_ref(),
            )
        })
        .chain(deferred_for.iter().filter_map(move |template| {
            deferred_child(address, template).map(|child| {
                (
                    DestinationDeclaration::DeferredChild(child),
                    template.module_source,
                )
            })
        }))
}

fn address_under_instance(
    address: &StateBlockAddress,
    instance: &str,
    rest: &str,
) -> StateBlockAddress {
    StateBlockAddress::new(
        address.provider.clone(),
        address.resource_type.clone(),
        ResourceIdentity::new(format!("{instance}.{rest}")),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedMoveDestination(StateBlockAddress);

impl SuggestedMoveDestination {
    pub fn address(&self) -> &StateBlockAddress {
        &self.0
    }
}

/// A move whose destination uses the declaration's configured instance when claimed,
/// or the address in the plan otherwise. This does not prove state-block admission.
///
/// ```compile_fail,E0616
/// use carina_core::state_block_destination::SuggestedMove;
/// fn replace_destination(suggestion: &mut SuggestedMove) {
///     suggestion.to = unimplemented!();
/// }
/// ```
///
/// ```compile_fail,E0451
/// use carina_core::state_block_destination::SuggestedMoveDestination;
/// use carina_core::parser::StateBlockAddress;
/// fn forge(address: StateBlockAddress) {
///     let _ = SuggestedMoveDestination { 0: address };
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedMove {
    from: ResolvedResourceId,
    to: SuggestedMoveDestination,
}

impl SuggestedMove {
    pub fn from(&self) -> &ResolvedResourceId {
        &self.from
    }

    pub fn to(&self) -> &SuggestedMoveDestination {
        &self.to
    }

    pub fn from_saved_pairs(
        pairs: &[(ResolvedResourceId, ResolvedResourceId)],
    ) -> Vec<Option<Self>> {
        let synthetic_sources = pairs
            .iter()
            .filter_map(|(from, _)| {
                let (prefix, _) = split_instance_prefix(from.identity_str())?;
                parse_synthetic_instance_prefix(prefix).map(|_| prefix)
            })
            .collect::<HashSet<_>>();
        pairs
            .iter()
            .map(|(from, created)| {
                let needs_configuration = [from, created]
                    .into_iter()
                    .filter_map(|id| {
                        split_instance_prefix(id.identity_str()).map(|(prefix, _)| prefix)
                    })
                    .any(|prefix| synthetic_sources.contains(prefix));
                (!needs_configuration).then(|| Self {
                    from: from.clone(),
                    to: SuggestedMoveDestination(state_block_address(created)),
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceCompanionMoves {
    recorded_instance: String,
    current_instance: String,
    moves: Vec<SuggestedMove>,
}

impl InstanceCompanionMoves {
    pub fn recorded_instance(&self) -> &str {
        &self.recorded_instance
    }

    pub fn current_instance(&self) -> &str {
        &self.current_instance
    }

    pub fn moves(&self) -> &[SuggestedMove] {
        &self.moves
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedInstanceMoves {
    recorded_instance: String,
    companions: Vec<InstanceCompanionMoves>,
    omitted_replaced: Vec<ResolvedResourceId>,
}

impl RecordedInstanceMoves {
    pub fn recorded_instance(&self) -> &str {
        &self.recorded_instance
    }

    pub fn companions(&self) -> &[InstanceCompanionMoves] {
        &self.companions
    }

    pub fn omitted_replaced(&self) -> &[ResolvedResourceId] {
        &self.omitted_replaced
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedMoves {
    pairs: Vec<Option<SuggestedMove>>,
    instances: Vec<RecordedInstanceMoves>,
}

impl SuggestedMoves {
    pub fn into_parts(self) -> (Vec<Option<SuggestedMove>>, Vec<RecordedInstanceMoves>) {
        (self.pairs, self.instances)
    }
}

/// State rows concretely replaced by this plan, excluding deferred replacements.
#[derive(Debug)]
pub struct ConcreteReplacementRows {
    ids: HashSet<ResolvedResourceId>,
}

impl ConcreteReplacementRows {
    pub fn from_plan<S>(plan: &Plan<S>) -> Self {
        let ids = plan
            .replace_display_info()
            .filter_map(
                |replacement| match &plan.effects()[replacement.delete_idx] {
                    Effect::Delete { id, .. } => Some(id.clone()),
                    Effect::Read { .. }
                    | Effect::Create(_)
                    | Effect::ResumeCreate { .. }
                    | Effect::Update { .. }
                    | Effect::Import { .. }
                    | Effect::Remove { .. }
                    | Effect::Move(_)
                    | Effect::ReleaseListKeys { .. }
                    | Effect::Wait { .. }
                    | Effect::DeferredCreate(_)
                    | Effect::DeferredReplace(_) => None,
                },
            )
            .collect();
        Self { ids }
    }

    fn contains(&self, id: &ResolvedResourceId) -> bool {
        self.ids.contains(id)
    }
}

fn state_block_address(id: &ResolvedResourceId) -> StateBlockAddress {
    StateBlockAddress::new(id.provider(), id.resource_type(), id.identity().clone())
}

enum ConfiguredDestination {
    Unchanged,
    Unique {
        recorded: String,
        current: String,
        address: StateBlockAddress,
    },
    Ambiguous {
        recorded: String,
    },
}

fn configured_destination<P: ValueKind, D>(
    id: &ResolvedResourceId,
    source_instances: &HashSet<&str>,
    resources: &[impl AsRef<Resource<ModuleSource, P, AbsoluteBindingAddress, D>>],
    deferred_for: &[DeferredDestinationTemplate<'_>],
) -> ConfiguredDestination {
    let Some((recorded, rest)) = split_instance_prefix(id.identity_str()) else {
        return ConfiguredDestination::Unchanged;
    };
    if !source_instances.contains(recorded) {
        return ConfiguredDestination::Unchanged;
    }
    let address = state_block_address(id);
    let instances = matching_declarations(&address, resources, deferred_for)
        .filter(|(declaration, _)| {
            declaration
                .admissible_id()
                .is_some_and(|declared| declared.provider_instance() == id.provider_instance())
        })
        .map(|(_, source)| {
            source
                .and_then(ModuleSource::module_call)
                .and_then(|call| call.configured_unbound_outer_instance())
        })
        .collect::<BTreeSet<_>>();
    let changed = instances
        .iter()
        .flatten()
        .any(|current| *current != recorded);
    if !changed {
        return ConfiguredDestination::Unchanged;
    }
    if instances.len() != 1 {
        return ConfiguredDestination::Ambiguous {
            recorded: recorded.to_owned(),
        };
    }
    let current = instances
        .into_iter()
        .flatten()
        .next()
        .expect("one configured instance");
    ConfiguredDestination::Unique {
        recorded: recorded.to_owned(),
        current: current.to_owned(),
        address: address_under_instance(&address, current, rest),
    }
}

/// Resolve all pairs together: claiming one old instance disables its entire rematch.
pub fn suggest_live_moves<P: ValueKind, D>(
    pairs: &[(ResolvedResourceId, ResolvedResourceId)],
    resources: &[impl AsRef<Resource<ModuleSource, P, AbsoluteBindingAddress, D>>],
    deferred_for: &[DeferredDestinationTemplate<'_>],
    state_rows: impl IntoIterator<Item = ResolvedResourceId>,
    replaced: &ConcreteReplacementRows,
) -> SuggestedMoves {
    let sources = pairs.iter().map(|(from, _)| from).collect::<HashSet<_>>();
    let source_instances = pairs
        .iter()
        .filter_map(|(from, _)| {
            split_instance_prefix(from.identity_str()).map(|(prefix, _)| prefix)
        })
        .collect::<HashSet<_>>();
    let pair_moves = pairs
        .iter()
        .map(|(from, created)| {
            let to =
                match configured_destination(created, &source_instances, resources, deferred_for) {
                    ConfiguredDestination::Unique { address, .. } => address,
                    ConfiguredDestination::Unchanged => state_block_address(created),
                    ConfiguredDestination::Ambiguous { .. } => return None,
                };
            Some(SuggestedMove {
                from: from.clone(),
                to: SuggestedMoveDestination(to),
            })
        })
        .collect();
    let mut companions: BTreeMap<(String, String), Vec<SuggestedMove>> = BTreeMap::new();
    let mut omitted: BTreeMap<String, Vec<ResolvedResourceId>> = BTreeMap::new();
    for row in state_rows {
        if sources.contains(&row) {
            continue;
        }
        match configured_destination(&row, &source_instances, resources, deferred_for) {
            ConfiguredDestination::Unique {
                recorded,
                current,
                address,
            } => {
                if replaced.contains(&row) {
                    omitted.entry(recorded).or_default().push(row);
                } else {
                    companions
                        .entry((recorded, current))
                        .or_default()
                        .push(SuggestedMove {
                            from: row,
                            to: SuggestedMoveDestination(address),
                        });
                }
            }
            ConfiguredDestination::Ambiguous { recorded } => {
                omitted.entry(recorded).or_default().push(row);
            }
            ConfiguredDestination::Unchanged => {}
        }
    }
    let key = |id: &ResolvedResourceId| {
        (
            id.display_type(),
            id.identity_str().to_owned(),
            id.provider_instance().map(str::to_owned),
        )
    };
    let mut instances: BTreeMap<String, RecordedInstanceMoves> = BTreeMap::new();
    for ((recorded, current), mut moves) in companions {
        moves.sort_by_key(|movement| key(movement.from()));
        instances
            .entry(recorded.clone())
            .or_insert_with(|| RecordedInstanceMoves {
                recorded_instance: recorded.clone(),
                companions: Vec::new(),
                omitted_replaced: Vec::new(),
            })
            .companions
            .push(InstanceCompanionMoves {
                recorded_instance: recorded,
                current_instance: current,
                moves,
            });
    }
    for (recorded, mut rows) in omitted {
        rows.sort_by_key(key);
        instances
            .entry(recorded.clone())
            .or_insert_with(|| RecordedInstanceMoves {
                recorded_instance: recorded,
                companions: Vec::new(),
                omitted_replaced: Vec::new(),
            })
            .omitted_replaced = rows;
    }
    SuggestedMoves {
        pairs: pair_moves,
        instances: instances.into_values().collect(),
    }
}

fn deferred_child(
    address: &StateBlockAddress,
    template: &DeferredDestinationTemplate<'_>,
) -> Option<ResolvedResourceId> {
    let id = template.id;
    if id.provider != address.provider
        || id.resource_type != address.resource_type
        || template.target.bound_binding_address().is_none()
    {
        return None;
    }
    let child = ResolvedResourceId::with_provider_identity(
        address.provider.clone(),
        address.resource_type.clone(),
        address.name.clone(),
        id.provider_instance.clone(),
    );
    crate::differ::binding_matches_deferred_template(&child.binding_address(), template.target)
        .then_some(child)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationField {
    Moved,
    Import,
}

impl fmt::Display for DestinationField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Moved => "moved.to",
            Self::Import => "import.to",
        })
    }
}

fn display_address(address: &StateBlockAddress) -> String {
    format!(
        "{} {}",
        address.display_type(),
        crate::parser::display_string_literal(address.name_str()),
    )
}

#[derive(Debug, Clone)]
pub enum StateBlockDestinationError {
    Undeclared {
        field: DestinationField,
        address: StateBlockAddress,
        location: Option<DeclarationLocation>,
    },
    Duplicate {
        address: StateBlockAddress,
        first: Option<DeclarationLocation>,
        second: Option<DeclarationLocation>,
    },
}

impl StateBlockDestinationError {
    pub fn locations(&self) -> impl Iterator<Item = &DeclarationLocation> {
        let locations = match self {
            Self::Undeclared { location, .. } => [location.as_ref(), None],
            Self::Duplicate { first, second, .. } => [first.as_ref(), second.as_ref()],
        };
        locations.into_iter().flatten()
    }

    pub fn display_for_diagnostic<'a>(&'a self, root: &'a Path) -> impl fmt::Display + 'a {
        StateBlockDestinationErrorDisplay {
            error: self,
            root: Some(root),
        }
    }
}

impl fmt::Display for StateBlockDestinationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(
            &StateBlockDestinationErrorDisplay {
                error: self,
                root: None,
            },
            f,
        )
    }
}

struct StateBlockDestinationErrorDisplay<'a> {
    error: &'a StateBlockDestinationError,
    root: Option<&'a Path>,
}

impl fmt::Display for StateBlockDestinationErrorDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.error {
            StateBlockDestinationError::Undeclared {
                field,
                address,
                location,
            } => {
                if self.root.is_none()
                    && let Some(location) = location
                {
                    write!(f, "{location}: ")?;
                }
                write!(
                    f,
                    "Undeclared `{field}` destination {}: no resource declares this address. Declare the destination resource, or delete the block.",
                    display_address(address),
                )?;
                if *field == DestinationField::Moved {
                    f.write_str(" To stop managing the old object without destroying it, use a `removed` block for the old address.")?;
                }
                Ok(())
            }
            StateBlockDestinationError::Duplicate {
                address,
                first,
                second,
            } => {
                write!(
                    f,
                    "Duplicate state-block destination {}",
                    display_address(address)
                )?;
                let mut separator = " at ";
                for location in [first, second].into_iter().flatten() {
                    write!(f, "{separator}")?;
                    if let Some(root) = self.root {
                        let path = location.file().path();
                        let span = location.span();
                        write!(
                            f,
                            "{}:{}:{}",
                            path.strip_prefix(root).unwrap_or(path).display(),
                            span.start_line(),
                            span.start_column(),
                        )?;
                    } else {
                        write!(f, "{location}")?;
                    }
                    separator = " and ";
                }
                f.write_str(". Only one moved or import block may name a destination; delete one of the blocks.")
            }
        }
    }
}

impl std::error::Error for StateBlockDestinationError {}

fn destination<P: ValueKind>(
    block: &StateBlock<P>,
) -> Option<(
    DestinationField,
    StateBlockAddress,
    Option<&DeclarationLocation>,
)> {
    match block {
        StateBlock::Moved { addresses } => Some((
            DestinationField::Moved,
            addresses.to(),
            addresses.to_location(),
        )),
        StateBlock::Import {
            to, to_location, ..
        } => Some((DestinationField::Import, to.clone(), to_location.as_ref())),
        StateBlock::Removed { .. } => None,
    }
}

/// Check every authored destination, including blocks that are already no-ops in state.
pub fn check_state_block_destinations<P: PlaceholderKind, Q: PlaceholderKind, T: ValueKind, D>(
    blocks: &[StateBlock<P>],
    resources: &[Resource<ModuleSource, Q, AbsoluteBindingAddress, D>],
    deferred_for: &[DeferredForExpression<ModuleSource, Q, T>],
) -> Vec<StateBlockDestinationError> {
    let legacy = crate::identifier::check_legacy_loop_move_targets(blocks, resources)
        .into_iter()
        .map(|error| error.target().clone())
        .collect::<HashSet<_>>();
    let templates = deferred_for
        .iter()
        .map(DeferredDestinationTemplate::from)
        .collect::<Vec<_>>();
    let mut first_by_address: HashMap<StateBlockAddress, Option<DeclarationLocation>> =
        HashMap::new();
    let mut errors = Vec::new();
    for block in blocks {
        let Some((field, address, location)) = destination(block) else {
            continue;
        };
        if !legacy.contains(&address)
            && classify_destination_with_templates(&address, resources, &templates)
                == DestinationDeclaration::Undeclared
        {
            errors.push(StateBlockDestinationError::Undeclared {
                field,
                address: address.clone(),
                location: location.cloned(),
            });
        }
        match first_by_address.entry(address.clone()) {
            std::collections::hash_map::Entry::Occupied(first) => {
                errors.push(StateBlockDestinationError::Duplicate {
                    address,
                    first: first.get().clone(),
                    second: location.cloned(),
                });
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(location.cloned());
            }
        }
    }
    errors
}

#[derive(Debug, thiserror::Error)]
pub enum StateBlockAdmissionError {
    #[error(transparent)]
    Destination(#[from] Box<StateBlockDestinationError>),
    #[error(
        "{location_prefix}{message}",
        location_prefix = .location.as_ref().map_or_else(String::new, |location| format!("{location}: ")),
        message = undetermined_message(.field, .address, .reason),
    )]
    Undetermined {
        field: DestinationField,
        address: Box<StateBlockAddress>,
        reason: UndeterminedReason,
        location: Option<DeclarationLocation>,
    },
    #[error(transparent)]
    Move(#[from] ResolvedMoveMismatch),
}

fn undetermined_message(
    field: &DestinationField,
    address: &StateBlockAddress,
    reason: &UndeterminedReason,
) -> String {
    let address = display_address(address);
    let guidance = match reason {
        UndeterminedReason::AnonymousModuleInstance { destinations } => {
            let destinations = destinations
                .iter()
                .map(display_address)
                .collect::<Vec<_>>()
                .join(" or ");
            return format!(
                "The `{field}` destination {address} uses a different module instance address. The module instance is now addressed as {destinations}; use {destinations} as the destination."
            );
        }
        UndeterminedReason::UnboundDeferredLoop => {
            "Name the loop with `let` and use `name[index]` as the destination, or do the move/import once the list is known."
        }
        UndeterminedReason::PendingIdentity => {
            "Name the resource with `let` and use its binding as the destination, or do the move/import once its identity is known."
        }
    };
    format!("The `{field}` destination {address} cannot be confirmed before apply. {guidance}")
}

impl From<StateBlockDestinationError> for StateBlockAdmissionError {
    fn from(error: StateBlockDestinationError) -> Self {
        Self::Destination(Box::new(error))
    }
}

#[derive(Debug)]
enum AdmittedDestination {
    Declared(ResolvedResourceId),
    DeferredChild(ResolvedResourceId),
}

impl AdmittedDestination {
    fn id(&self) -> &ResolvedResourceId {
        match self {
            Self::Declared(id) | Self::DeferredChild(id) => id,
        }
    }
}

struct AdmittedMove {
    edge: MoveEdge,
    destination: AdmittedDestination,
}

struct AdmittedImport {
    destination: AdmittedDestination,
    identifier: Value,
}

/// Only declared resources and bound deferred children can authorize plan effects.
///
/// ```compile_fail,E0451
/// use carina_core::state_block_destination::AdmittedStateBlockEffects;
/// let _ = AdmittedStateBlockEffects { moves: Vec::new(), imports: Vec::new() };
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::state_block_destination::AdmittedStateBlockEffects;
/// fn replace_moves(admitted: &mut AdmittedStateBlockEffects) {
///     admitted.moves = Vec::new();
/// }
/// ```
pub struct AdmittedStateBlockEffects {
    moves: Vec<AdmittedMove>,
    imports: Vec<AdmittedImport>,
}

fn admit_destination<D>(
    field: DestinationField,
    address: &StateBlockAddress,
    location: Option<&DeclarationLocation>,
    resources: &[Resource<ModuleSource, NoPlaceholder, AbsoluteBindingAddress, D>],
    deferred_for: &[DeferredDestinationTemplate<'_>],
) -> Result<AdmittedDestination, StateBlockAdmissionError> {
    admit_classification(
        field,
        address,
        location,
        classify_destination_with_templates(address, resources, deferred_for),
    )
}

fn admit_classification(
    field: DestinationField,
    address: &StateBlockAddress,
    location: Option<&DeclarationLocation>,
    declaration: DestinationDeclaration,
) -> Result<AdmittedDestination, StateBlockAdmissionError> {
    match declaration {
        DestinationDeclaration::Declared(id) => Ok(AdmittedDestination::Declared(id)),
        DestinationDeclaration::DeferredChild(id) => Ok(AdmittedDestination::DeferredChild(id)),
        DestinationDeclaration::Undeclared => Err(StateBlockDestinationError::Undeclared {
            field,
            address: address.clone(),
            location: location.cloned(),
        }
        .into()),
        DestinationDeclaration::Undetermined(reason) => {
            Err(StateBlockAdmissionError::Undetermined {
                field,
                address: Box::new(address.clone()),
                reason,
                location: location.cloned(),
            })
        }
    }
}

impl AdmittedStateBlockEffects {
    pub fn admit<D>(
        blocks: &[StateBlock],
        resources: &[Resource<ModuleSource, NoPlaceholder, AbsoluteBindingAddress, D>],
        deferred_for: &[DeferredForExpression],
        moved_pairs: &ResolvedMovePairs,
        mut has_move_source: impl FnMut(&StateBlockAddress) -> bool,
        mut import_takes_effect: impl FnMut(&StateBlockAddress, Option<&ResolvedResourceId>) -> bool,
    ) -> Result<Self, StateBlockAdmissionError> {
        let templates = deferred_for
            .iter()
            .map(DeferredDestinationTemplate::from)
            .collect::<Vec<_>>();
        let mut moves = Vec::new();
        let mut imports = Vec::new();
        let mut authored_moves = HashMap::new();
        for block in blocks {
            let Some((field, address, location)) = destination(block) else {
                continue;
            };
            let declaration = classify_destination_with_templates(&address, resources, &templates);
            let needs_admission = matches!(declaration, DestinationDeclaration::Undeclared)
                || match block {
                    StateBlock::Moved { addresses } => has_move_source(&addresses.from()),
                    StateBlock::Import { .. } => {
                        import_takes_effect(&address, declaration.admissible_id())
                    }
                    StateBlock::Removed { .. } => false,
                };
            if !needs_admission {
                continue;
            }
            let target = admit_classification(field, &address, location, declaration)?;
            match block {
                StateBlock::Moved { .. } => {
                    authored_moves.insert(address, (target, location));
                }
                StateBlock::Import { id, .. } => {
                    imports.push(AdmittedImport {
                        destination: target,
                        identifier: id.clone(),
                    });
                }
                StateBlock::Removed { .. } => unreachable!("a removed block has no destination"),
            }
        }
        for edge in moved_pairs.iter() {
            let address = state_block_address(edge.to());
            let (destination, location) = match authored_moves.remove(&address) {
                Some(target) => target,
                None => (
                    admit_destination(
                        DestinationField::Moved,
                        &address,
                        None,
                        resources,
                        &templates,
                    )?,
                    None,
                ),
            };
            if destination.id().provider_instance() != edge.from().provider_instance() {
                return Err(ResolvedMoveMismatch::ProviderInstance {
                    from: Box::new(edge.from().clone()),
                    to: Box::new(destination.id().clone()),
                    location: location.cloned(),
                }
                .into());
            }
            moves.push(AdmittedMove {
                edge: edge.clone(),
                destination,
            });
        }
        Ok(Self { moves, imports })
    }

    pub fn imports(&self) -> impl Iterator<Item = (&ResolvedResourceId, &Value)> {
        self.imports
            .iter()
            .map(|import| (import.destination.id(), &import.identifier))
    }

    pub fn move_effects_with_origin(
        &self,
        mut origin: impl FnMut(&ResolvedResourceId) -> Option<LoopElementOrigin>,
    ) -> impl Iterator<Item = Effect> {
        self.moves.iter().map(move |movement| {
            Effect::Move(
                movement
                    .edge
                    .clone()
                    .with_origin(origin(movement.destination.id())),
            )
        })
    }
}

#[cfg(test)]
mod tests;
