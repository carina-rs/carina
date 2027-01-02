//! Effect - Representing side effects as values
//!
//! An Effect describes "what to do" without actually performing the side effect.
//! Side effects only occur when they are executed via a Provider.

/// Dependency analysis over a slice of [`Effect`]s.
///
/// Centralizes the apply/destroy scheduling graph so the parallel scheduler,
/// the phased scheduler, and the destroy CLI driver all see the same edges.
pub mod deps;
mod move_edge;
pub use move_edge::{MoveAuthority, MoveEdge, MoveProjection};
pub(crate) use move_edge::{ScheduleAddress, ScheduleDestroyDependencies};
pub(crate) mod value_stage;

#[cfg(test)]
use crate::resource::Resource;
use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::HashMap;
use std::{
    collections::{BTreeSet, HashSet},
    ops::Deref,
};

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};

use crate::non_empty::NonEmptyVec;
use crate::parser::{
    CompiledDeferredForExpression as DeferredForExpression, DeclarationLocation, MovedAddresses,
    SchemaUnresolvedDeferredForExpression, StateBlock, StateBlockAddress,
};
use crate::provider::AppliedIdentifier;
#[cfg(test)]
use crate::resource::DataSource;
use crate::resource::{
    AbsoluteBindingAddress, DeposedKey, Directives, LoopElementOrigin, ModuleSource, NoPlaceholder,
    PlanValueKind, ResolvedDataSource, ResolvedDependencies, ResolvedResource, ResolvedResourceId,
    ResourceId, ResourceIdentity, SavedModuleSource, SavedPlanDestroyDependencies,
    SchemaUnresolvedResource, SnapshotLeaf, SnapshotValue, State, StateDestroyDependencies, Value,
};
use crate::schema::FieldName;
use crate::wait::ManagedWaitTarget;
use crate::wait::predicate::WaitPredicate;

#[cfg(test)]
pub(crate) use crate::provider::fixture_applied_identifier;

#[cfg(test)]
fn fixture_managed_wait_target(id: ResourceId) -> ManagedWaitTarget {
    ManagedWaitTarget::new(&ResolvedResource::from_id(ResolvedResourceId::new(id)))
}

#[cfg(test)]
fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
    crate::resource::RootScope::new().resolve(crate::resource::RelativeBindingName::new(binding))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScheduleEdge {
    /// This effect must wait for the typed scheduler key to complete.
    DependsOn(SchedulerKey),
    /// This effect must wait for the resource identity to complete, and the
    /// plan is invalid if no current effect owns that identity.
    RequiredDependsOn(ResolvedResourceId),
    /// This effect must complete before the typed scheduler key can proceed.
    BlockedBy(SchedulerKey),
    /// This effect must complete before the bound resource can proceed, but
    /// only when that binding resolves to a delete effect.
    BlockedByIfDelete(ResolvedResourceId),
}

impl ScheduleEdge {
    pub(crate) fn target(&self) -> &ResolvedResourceId {
        match self {
            Self::DependsOn(target)
            | Self::RequiredDependsOn(target)
            | Self::BlockedBy(target)
            | Self::BlockedByIfDelete(target) => target,
        }
    }
}

/// Equality key used by the scheduler's cross-phase failure propagation.
/// Binding addresses, provider resource identities, and unbound loop targets
/// stay distinct even when their display spellings happen to match.
pub(crate) type SchedulerKey = ResolvedResourceId;

/// Generation addressed by an effect.
///
/// Create and Update effects always address [`EffectGeneration::Current`].
/// Delete carries this explicitly so a delete of a deposed generation cannot
/// be mistaken for a delete of the current instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EffectGeneration {
    #[default]
    Current,
    Deposed(DeposedKey),
}

impl EffectGeneration {
    pub fn is_current(&self) -> bool {
        matches!(self, Self::Current)
    }
}

/// Typed evidence that an import effect replaces the same full resource ID's
/// protected create-outcome-unknown current instance.
///
/// The private field prevents callers from turning an arbitrary
/// [`ResourceId`] into differ authorization. The only minting function is
/// [`EffectWithSource::import_replacing_outcome_unknown`], which returns this
/// witness together with the matching [`Effect::Import`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OutcomeUnknownImportReplacement {
    id: ResolvedResourceId,
}

impl OutcomeUnknownImportReplacement {
    pub fn resource_id(&self) -> &ResourceId {
        self.id.as_inner()
    }
}

/// Scheduler key for the exact instance generation an effect addresses.
///
/// This deliberately keys on user identity plus generation only. It is for
/// same-address scheduling relationships, not provider result accounting.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EffectInstanceKey {
    id: ResolvedResourceId,
    generation: EffectGeneration,
}

impl EffectInstanceKey {
    pub fn new(id: ResolvedResourceId, generation: EffectGeneration) -> Self {
        Self { id, generation }
    }

    pub fn current(id: ResolvedResourceId) -> Self {
        Self::new(id, EffectGeneration::Current)
    }

    pub fn id(&self) -> &ResolvedResourceId {
        &self.id
    }

    pub fn generation(&self) -> &EffectGeneration {
        &self.generation
    }
}

/// Delete-result key for the exact resource instance generation that was
/// destroyed.
///
/// Unlike [`EffectInstanceKey`], this carries the full [`ResourceId`] so result
/// accounting cannot conflate resources whose identity strings collide across
/// providers, types, or provider instances.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeletedInstanceKey {
    id: ResourceId,
    generation: EffectGeneration,
    identifier: String,
}

impl DeletedInstanceKey {
    pub fn new(
        id: ResourceId,
        generation: EffectGeneration,
        identifier: impl Into<String>,
    ) -> Self {
        Self {
            id,
            generation,
            identifier: identifier.into(),
        }
    }

    pub fn current(id: ResourceId, identifier: impl Into<String>) -> Self {
        Self::new(id, EffectGeneration::Current, identifier)
    }

    pub fn id(&self) -> &ResourceId {
        &self.id
    }

    pub fn generation(&self) -> &EffectGeneration {
        &self.generation
    }

    pub fn identifier(&self) -> &str {
        &self.identifier
    }
}

/// Delete payload absorbed into [`Effect::DeferredReplace`].
///
/// This carries old-generation delete fields from [`Effect::Delete`].
/// Keeping the delete half in a named struct lets the deletes slot grow new
/// fields later without re-shaping `DeferredReplace` itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeferredReplaceDelete {
    #[serde(default, skip_serializing_if = "EffectGeneration::is_current")]
    pub generation: EffectGeneration,
    /// Prior snapshot retained for replacement naming and recovery.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub previous_attributes: BTreeMap<String, crate::resource::SnapshotValue>,
    pub id: ResolvedResourceId,
    pub identifier: AppliedIdentifier,
    #[serde(default)]
    pub directives: Directives,
    #[serde(default)]
    pub binding: Option<AbsoluteBindingAddress>,
    #[serde(default)]
    pub dependencies: SavedPlanDestroyDependencies,
    #[serde(default)]
    pub explicit_dependencies: ResolvedDependencies,
    /// Consumer effects that must complete before this delete may run.
    ///
    /// Identities come from [`Effect::identity`] on consumer effects
    /// (typically `Update`, possibly `Replace` in future).
    #[serde(default, skip_serializing_if = "ResolvedDependencies::is_empty")]
    pub blocked_by_updates: ResolvedDependencies,
}

impl crate::resource::DifferEq for DeferredReplaceDelete {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            generation: left_generation,
            previous_attributes: left_previous_attributes,
            id: left_id,
            identifier: left_identifier,
            directives: left_directives,
            binding: left_binding,
            dependencies: left_dependencies,
            explicit_dependencies: left_explicit_dependencies,
            blocked_by_updates: left_blocked_by_updates,
        } = self;
        let Self {
            generation: right_generation,
            previous_attributes: right_previous_attributes,
            id: right_id,
            identifier: right_identifier,
            directives: right_directives,
            binding: right_binding,
            dependencies: right_dependencies,
            explicit_dependencies: right_explicit_dependencies,
            blocked_by_updates: right_blocked_by_updates,
        } = other;
        left_generation == right_generation
            && crate::resource::DifferEq::differ_eq(
                left_previous_attributes,
                right_previous_attributes,
            )
            && left_id == right_id
            && left_identifier == right_identifier
            && left_directives == right_directives
            && left_binding == right_binding
            && left_dependencies == right_dependencies
            && left_explicit_dependencies == right_explicit_dependencies
            && left_blocked_by_updates == right_blocked_by_updates
    }
}

/// Destroy-ordering edges known to belong to an old resource generation.
///
/// The private field deliberately prevents a desired replacement resource's
/// dependencies from being substituted for the generation being deposed.
/// Non-empty values can only be recovered from refreshed prior state or a
/// planned Delete, both of which already carry projected state-row edges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PriorInstanceDestroyDependencies(StateDestroyDependencies);

impl PriorInstanceDestroyDependencies {
    pub fn from_refreshed_state<P: crate::resource::StateValueLeaf>(state: &State<P>) -> Self {
        Self(state.dependency_bindings.clone().into_state())
    }
    pub fn into_persisted(self) -> StateDestroyDependencies {
        self.0
    }
}

impl<S, P: PlanValueKind> Effect<S, P> {
    /// Whether this target requires an apply-time wait value before reader preparation.
    pub(crate) fn requires_apply_time_wait_value(&self) -> bool {
        match self {
            Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => true,
            Effect::Read { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. } => false,
        }
    }

    pub(crate) fn can_change_remote_attributes(&self) -> bool {
        match self {
            Effect::Read { .. } => false,            // Observes a data source.
            Effect::Create(_) => true,               // Creates the remote object.
            Effect::ResumeCreate { .. } => true,     // Continues an unfinished provider create.
            Effect::Update { .. } => true,           // Writes remote attributes.
            Effect::Delete { .. } => true,           // Removes the remote object.
            Effect::Import { .. } => false, // Reads and adopts an existing object into state.
            Effect::Remove { .. } => false, // Forgets local state without deleting the object.
            Effect::Move(_) => false,       // Changes only the local address.
            Effect::ReleaseListKeys { .. } => false, // Changes only local ownership metadata.
            Effect::Wait { .. } => false,   // Polls without writing remote attributes.
            Effect::DeferredCreate(_) => true, // Expands into provider creates.
            Effect::DeferredReplace(_) => true, // Expands into provider deletes and creates.
        }
    }
}

impl DeferredReplaceDelete {
    /// Identity of the exact current or deposed instance described by this Delete.
    pub fn instance_key(&self) -> DeletedInstanceKey {
        DeletedInstanceKey::new(
            self.id.as_inner().clone(),
            self.generation.clone(),
            self.identifier.as_str(),
        )
    }

    pub fn prior_instance_destroy_dependencies(&self) -> PriorInstanceDestroyDependencies {
        PriorInstanceDestroyDependencies(self.dependencies.clone().into_state())
    }

    pub fn to_delete_effect<S, P: crate::resource::PlanValueKind>(&self) -> Effect<S, P> {
        Effect::Delete {
            id: self.id.clone(),
            identifier: self.identifier.clone(),
            generation: self.generation.clone(),
            directives: self.directives.clone(),
            binding: self.binding.clone(),
            dependencies: self.dependencies.clone(),
            explicit_dependencies: self.explicit_dependencies.clone(),
            blocked_by_updates: self.blocked_by_updates.clone(),
        }
    }
}

/// Error returned when constructing [`NonEmptyDeletes`] from an empty vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyDeletes;

impl std::fmt::Display for EmptyDeletes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeferredReplace requires at least one absorbed delete")
    }
}

impl std::error::Error for EmptyDeletes {}

/// Non-empty absorbed delete list for [`Effect::DeferredReplace`].
///
/// A DeferredReplace represents a known delete side paired with an apply-time
/// create side. An empty delete list would be a plain DeferredCreate, so this
/// wrapper makes that planner invariant explicit in the Effect model.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    try_from = "Vec<DeferredReplaceDelete>",
    into = "Vec<DeferredReplaceDelete>"
)]
pub struct NonEmptyDeletes(NonEmptyVec<DeferredReplaceDelete>);

impl crate::resource::DifferEq for NonEmptyDeletes {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self(left_0) = self;
        let Self(right_0) = other;
        crate::resource::DifferEq::differ_eq(left_0, right_0)
    }
}

impl NonEmptyDeletes {
    pub(crate) fn iter_mut(&mut self) -> std::slice::IterMut<'_, DeferredReplaceDelete> {
        self.0.as_mut_slice().iter_mut()
    }
    /// Construct a non-empty absorbed delete list.
    pub fn try_new(deletes: Vec<DeferredReplaceDelete>) -> Result<Self, EmptyDeletes> {
        NonEmptyVec::from_vec(deletes).map(Self).ok_or(EmptyDeletes)
    }
}

impl Deref for NonEmptyDeletes {
    type Target = [DeferredReplaceDelete];

    fn deref(&self) -> &Self::Target {
        self.0.as_slice()
    }
}

impl<'a> IntoIterator for &'a NonEmptyDeletes {
    type Item = &'a DeferredReplaceDelete;
    type IntoIter = std::slice::Iter<'a, DeferredReplaceDelete>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl TryFrom<Vec<DeferredReplaceDelete>> for NonEmptyDeletes {
    type Error = EmptyDeletes;

    fn try_from(deletes: Vec<DeferredReplaceDelete>) -> Result<Self, Self::Error> {
        Self::try_new(deletes)
    }
}

impl From<NonEmptyDeletes> for Vec<DeferredReplaceDelete> {
    fn from(deletes: NonEmptyDeletes) -> Self {
        deletes.0.into_vec()
    }
}

/// A state operation owned by one deferred template's expansion.
/// It has no independently schedulable endpoint in the plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(serialize = "V: PlanValueKind", deserialize = "V: PlanValueKind"))]
pub enum DeferredChildOp<V: PlanValueKind = NoPlaceholder> {
    Move(MoveEdge),
    Import {
        id: ResolvedResourceId,
        identifier: Value<V>,
    },
}

impl<V: PlanValueKind> crate::resource::DifferEq for DeferredChildOp<V> {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Move(left), Self::Move(right)) => left == right,
            (
                Self::Import {
                    id: left_id,
                    identifier: left_identifier,
                },
                Self::Import {
                    id: right_id,
                    identifier: right_identifier,
                },
            ) => {
                left_id == right_id
                    && crate::resource::DifferEq::differ_eq(left_identifier, right_identifier)
            }
            (
                Self::Move(_),
                Self::Import {
                    id: _,
                    identifier: _,
                },
            )
            | (
                Self::Import {
                    id: _,
                    identifier: _,
                },
                Self::Move(_),
            ) => false,
        }
    }
}

impl<V: PlanValueKind> DeferredChildOp<V> {
    pub fn resource_ids(&self) -> impl Iterator<Item = &ResolvedResourceId> {
        let source = match self {
            Self::Move(edge) => Some(edge.from()),
            Self::Import { .. } => None,
        };
        std::iter::once(self.target()).chain(source)
    }

    pub fn target(&self) -> &ResolvedResourceId {
        match self {
            Self::Move(edge) => edge.to(),
            Self::Import { id, .. } => id,
        }
    }

    pub fn move_authority(&self) -> Option<MoveAuthority<'_>> {
        self.move_edge().map(MoveEdge::authority)
    }

    fn move_edge(&self) -> Option<&MoveEdge> {
        match self {
            Self::Move(edge) => Some(edge),
            Self::Import { .. } => None,
        }
    }

    pub(crate) fn display_effect<S>(&self) -> Effect<S, V> {
        match self {
            Self::Move(edge) => Effect::Move(edge.clone()),
            Self::Import { id, identifier } => Effect::Import {
                id: id.clone(),
                identifier: identifier.clone(),
            },
        }
    }

    pub(crate) fn try_map_value_stage<Q: PlanValueKind, E>(
        &self,
        import: &mut impl FnMut(&ResourceId, &Value<V>) -> Result<Value<Q>, E>,
    ) -> Result<DeferredChildOp<Q>, E> {
        Ok(match self {
            Self::Move(edge) => DeferredChildOp::Move(edge.clone()),
            Self::Import { id, identifier } => DeferredChildOp::Import {
                id: id.clone(),
                identifier: import(id, identifier)?,
            },
        })
    }
}

/// Payload for [`Effect::DeferredCreate`].
///
/// The scheduler id is projected from `template` and exists only on the wire,
/// where deserialization validates it before discarding the duplicate value.
#[derive(Debug, Clone)]
pub struct DeferredCreatePayload<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    pub dependency_template: crate::resource::DeferredDependencyTemplate,
    /// The for-expression body, replayed against the upstream state.
    pub template: Box<DeferredForExpression<S, V, V::Template>>,
    pub takeovers: Vec<DeferredChildOp<V>>,
}

impl<S: PartialEq, V: PlanValueKind> crate::resource::DifferEq for DeferredCreatePayload<S, V>
where
    Box<DeferredForExpression<S, V, V::Template>>: crate::resource::DifferEq,
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            dependency_template: left_dependency_template,
            template: left_template,
            takeovers: left_takeovers,
        } = self;
        let Self {
            dependency_template: right_dependency_template,
            template: right_template,
            takeovers: right_takeovers,
        } = other;
        left_dependency_template == right_dependency_template
            && crate::resource::DifferEq::differ_eq(left_template, right_template)
            && crate::resource::DifferEq::differ_eq(left_takeovers, right_takeovers)
    }
}

impl<S, V: PlanValueKind> DeferredCreatePayload<S, V> {
    pub fn new(
        template: Box<DeferredForExpression<S, V, V::Template>>,
        dependency_template: crate::resource::DeferredDependencyTemplate,
    ) -> Self {
        Self {
            template,
            dependency_template,
            takeovers: Vec::new(),
        }
    }

    pub fn id(&self) -> &ResolvedResourceId {
        self.template.deferred_effect_id()
    }
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "S: serde::de::DeserializeOwned, V: PlanValueKind"))]
struct DeferredCreatePayloadWire<S, V: PlanValueKind> {
    id: ResolvedResourceId,
    template: Box<SchemaUnresolvedDeferredForExpression<S, V, V::Template>>,
    dependency_template: crate::resource::DeferredDependencyTemplate,
    #[serde(default)]
    takeovers: Vec<DeferredChildOp<V>>,
}

/// Saved deferred creation awaiting provider schemas.
#[derive(Debug, Clone)]
pub struct SchemaUnresolvedDeferredCreatePayload<
    S = SavedModuleSource,
    V: PlanValueKind = SnapshotLeaf,
> {
    template: Box<SchemaUnresolvedDeferredForExpression<S, V, V::Template>>,
    dependency_template: crate::resource::DeferredDependencyTemplate,
    takeovers: Vec<DeferredChildOp<V>>,
}

impl<S, V: PlanValueKind> SchemaUnresolvedDeferredCreatePayload<S, V> {
    pub fn template(&self) -> &SchemaUnresolvedDeferredForExpression<S, V, V::Template> {
        &self.template
    }

    pub fn id(&self) -> &ResolvedResourceId {
        self.template().deferred_effect_id()
    }

    pub fn takeovers(&self) -> &[DeferredChildOp<V>] {
        &self.takeovers
    }

    pub fn resolve_with_schemas(
        self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<DeferredCreatePayload<S, V>, crate::resource::ResolvedResourceError> {
        Ok(DeferredCreatePayload {
            template: Box::new(self.template.resolve_with_schemas(schemas)?),
            dependency_template: self.dependency_template,
            takeovers: self.takeovers,
        })
    }
}

impl<S, V: PlanValueKind> From<DeferredCreatePayload<S, V>>
    for SchemaUnresolvedDeferredCreatePayload<S, V>
{
    fn from(payload: DeferredCreatePayload<S, V>) -> Self {
        let DeferredCreatePayload {
            template,
            dependency_template,
            takeovers,
        } = payload;
        Self {
            template: Box::new((*template).into()),
            dependency_template,
            takeovers,
        }
    }
}

fn serialize_deferred_create_payload<Ser: serde::Serializer, T: Serialize, V: PlanValueKind>(
    serializer: Ser,
    id: &ResourceId,
    template: &T,
    dependency_template: &crate::resource::DeferredDependencyTemplate,
    takeovers: &[DeferredChildOp<V>],
) -> Result<Ser::Ok, Ser::Error> {
    let mut state = serializer.serialize_struct(
        "DeferredCreatePayload",
        3 + usize::from(!takeovers.is_empty()),
    )?;
    state.serialize_field("id", id)?;
    state.serialize_field("template", template)?;
    state.serialize_field("dependency_template", dependency_template)?;
    if !takeovers.is_empty() {
        state.serialize_field("takeovers", takeovers)?;
    }
    state.end()
}

impl<S: Serialize, V: PlanValueKind> Serialize for SchemaUnresolvedDeferredCreatePayload<S, V> {
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        serialize_deferred_create_payload(
            serializer,
            &self.template().deferred_effect_wire_id(),
            &self.template,
            &self.dependency_template,
            &self.takeovers,
        )
    }
}

impl<'de, S: serde::de::DeserializeOwned, V: PlanValueKind> Deserialize<'de>
    for SchemaUnresolvedDeferredCreatePayload<S, V>
{
    fn deserialize<De: serde::Deserializer<'de>>(deserializer: De) -> Result<Self, De::Error> {
        let DeferredCreatePayloadWire {
            id,
            template,
            dependency_template,
            takeovers,
        } = DeferredCreatePayloadWire::<S, V>::deserialize(deserializer)?;
        validate_deferred_payload::<De::Error, S, V, _>(&id, &template, &takeovers)?;
        Ok(Self {
            template,
            dependency_template,
            takeovers,
        })
    }
}

impl<S: Serialize + Clone, V: PlanValueKind> Serialize for DeferredCreatePayload<S, V> {
    fn serialize<Ser>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error>
    where
        Ser: serde::Serializer,
    {
        serialize_deferred_create_payload(
            serializer,
            &self.template.deferred_effect_wire_id(),
            &self.template,
            &self.dependency_template,
            &self.takeovers,
        )
    }
}

impl<'de, S: serde::de::DeserializeOwned, V: PlanValueKind> Deserialize<'de>
    for DeferredCreatePayload<S, V>
{
    fn deserialize<De: serde::Deserializer<'de>>(deserializer: De) -> Result<Self, De::Error> {
        let unresolved = SchemaUnresolvedDeferredCreatePayload::<S, V>::deserialize(deserializer)?;
        unresolved
            .template
            .require_no_authored_ignore_changes::<De::Error>()?;
        unresolved
            .resolve_with_schemas(&crate::schema::SchemaRegistry::new())
            .map_err(serde::de::Error::custom)
    }
}

/// Payload for [`Effect::DeferredReplace`]. Requests remain unadmitted until
/// individual children have materialized. The preview is display-only evidence.
/// The request cannot be changed while retaining its admitted preview.
///
/// ```compile_fail,E0616
/// use carina_core::effect::DeferredReplacePayload;
/// fn change(payload: &mut DeferredReplacePayload) {
///     payload.request = payload.request.clone();
/// }
/// ```
///
/// The read-only request view cannot be used to replace its target either:
///
/// ```compile_fail,E0594
/// use carina_core::effect::DeferredReplacePayload;
/// fn change(payload: &mut DeferredReplacePayload) {
///     payload.template = payload.template.clone();
/// }
/// ```
#[derive(Debug, Clone)]
pub struct DeferredReplacePayload<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    dependency_template: crate::resource::DeferredDependencyTemplate,
    request: crate::replacement::ReplacementRequest<Box<DeferredForExpression<S, V, V::Template>>>,
    preview: Option<crate::replacement::ReplacementOrder>,
    required_children: Vec<(ResolvedResourceId, crate::replacement::Dependents)>,
    pub takeovers: Vec<DeferredChildOp<V>>,
}

impl<S: PartialEq, V: PlanValueKind> crate::resource::DifferEq for DeferredReplacePayload<S, V>
where
    crate::replacement::ReplacementRequest<Box<DeferredForExpression<S, V, V::Template>>>:
        crate::resource::DifferEq,
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            dependency_template: left_dependency_template,
            request: left_request,
            preview: _left_preview,
            required_children: left_required_children,
            takeovers: left_takeovers,
        } = self;
        let Self {
            dependency_template: right_dependency_template,
            request: right_request,
            preview: _right_preview,
            required_children: right_required_children,
            takeovers: right_takeovers,
        } = other;
        crate::resource::DifferEq::differ_eq(left_request, right_request)
            && left_dependency_template == right_dependency_template
            && left_required_children == right_required_children
            && crate::resource::DifferEq::differ_eq(left_takeovers, right_takeovers)
    }
}

impl<S, V: PlanValueKind> DeferredReplacePayload<S, V> {
    pub fn new(
        deletes: NonEmptyDeletes,
        template: Box<DeferredForExpression<S, V, V::Template>>,
        dependency_template: crate::resource::DeferredDependencyTemplate,
    ) -> Self
    where
        S: Clone,
    {
        let mut payload = Self {
            dependency_template,
            request: crate::replacement::ReplacementRequest::new(template, deletes),
            preview: None,
            required_children: Vec::new(),
            takeovers: Vec::new(),
        };
        // A schema-free default can admit delete-first; a CBD request remains
        // unchosen until the caller supplies its provider registry.
        let _ = payload.preflight(&crate::schema::SchemaRegistry::new());
        payload
    }
    pub fn id(&self) -> &ResolvedResourceId {
        self.template.deferred_effect_id()
    }
    pub fn dependency_template(&self) -> &crate::resource::DeferredDependencyTemplate {
        &self.dependency_template
    }
    pub(crate) fn all_required_by(&self) -> Option<crate::replacement::Dependents> {
        crate::replacement::Dependents::try_from_iter(
            self.request
                .required_by()
                .into_iter()
                .chain(
                    self.required_children
                        .iter()
                        .map(|(_, dependents)| dependents),
                )
                .flat_map(|dependents| dependents.iter().cloned()),
        )
        .ok()
    }
    pub(crate) fn unadmitted_request_mut(
        &mut self,
    ) -> &mut crate::replacement::ReplacementRequest<Box<DeferredForExpression<S, V, V::Template>>>
    {
        self.preview = None;
        &mut self.request
    }
    /// Project only history in a display-only draft, preserving its scheduling preview.
    pub(crate) fn protect_history_for_display(
        &mut self,
        protect: impl Fn(
            &DeletedInstanceKey,
            &BTreeMap<String, crate::resource::SnapshotValue>,
        ) -> BTreeMap<String, crate::resource::SnapshotValue>,
    ) {
        for old in self.request.deletes.iter_mut() {
            old.previous_attributes = protect(&old.instance_key(), &old.previous_attributes);
        }
    }
    pub(crate) fn require_create_first_with_lineage(
        &mut self,
        requirements: &crate::replacement::CreateFirstRequirements,
        lineage: &crate::replacement::ReplacementLineage,
    ) {
        self.preview = None;
        if let Some(dependent) = lineage.required_by(self.id(), requirements) {
            self.request
                .require_create_first_in_place(dependent.to_owned());
        }
        for old in self.request.deletes.iter() {
            let target = self.projected_target_id(&old.id);
            if let Some(dependent) = lineage.required_by(&target, requirements) {
                if let Some((_, previous)) = self
                    .required_children
                    .iter_mut()
                    .find(|(id, _)| crate::replacement::same_state_row(id, &target))
                {
                    previous.extend(dependent.iter().cloned());
                } else {
                    self.required_children.push((target, dependent.to_owned()));
                }
            }
        }
    }
    pub(crate) fn required_by_child(
        &self,
        id: &ResolvedResourceId,
    ) -> Option<crate::replacement::Dependents> {
        crate::replacement::Dependents::try_from_iter(
            self.request
                .required_by()
                .into_iter()
                .chain(
                    self.required_children
                        .iter()
                        .filter(|(child, _)| crate::replacement::same_state_row(child, id))
                        .map(|(_, dependents)| dependents),
                )
                .flat_map(|dependents| dependents.iter().cloned()),
        )
        .ok()
    }

    fn projected_target_id(&self, old: &ResolvedResourceId) -> ResolvedResourceId {
        let template = self.template.template_resource_id();
        ResolvedResourceId::with_provider_identity(
            template.provider.clone(),
            template.resource_type.clone(),
            old.identity().clone(),
            template.provider_instance.clone(),
        )
    }
    pub fn preflight(
        &mut self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<(), crate::plan::CreateBeforeDestroyError>
    where
        S: Clone,
    {
        let per_element = matches!(
            self.template
                .template_resource()
                .directives()
                .create_before_destroy,
            crate::resource::LoopDirective::PerElement(_)
        );
        self.preview = None;
        for request in self.preflight_requests() {
            if per_element && request.required_by().is_none() {
                continue;
            }
            let checked =
                crate::replacement::resolve_replacement(request, registry)?.into_scheduling();
            if self
                .preview
                .as_ref()
                .is_none_or(|preview| !preview.is_create_first())
            {
                self.preview = Some(checked);
            }
        }
        Ok(())
    }

    /// Value-free targets for admission of the known replacement graph.
    /// Their declared dependencies survive even before the iterable expands.
    pub(crate) fn preflight_requests(
        &self,
    ) -> Vec<crate::replacement::ReplacementRequest<crate::resource::ResolvedResource<S, V>>>
    where
        S: Clone,
    {
        let requested = match self
            .template
            .template_resource()
            .directives()
            .create_before_destroy
        {
            crate::resource::LoopDirective::Resolved(requested) => requested,
            crate::resource::LoopDirective::PerElement(_) => false,
        };
        let mut requests: Vec<
            crate::replacement::ReplacementRequest<crate::resource::ResolvedResource<S, V>>,
        > = Vec::new();
        for old in self.request.deletes.iter() {
            let target_id = self.projected_target_id(&old.id);
            let required_by = self.required_by_child(&target_id);
            if let Some(request) = requests
                .iter_mut()
                .find(|request| request.target().resolved_id() == target_id)
            {
                let mut deletes = request.deletes.to_vec();
                deletes.push(old.clone());
                request.deletes = NonEmptyDeletes::try_new(deletes).expect("existing old instance");
                continue;
            }
            let template = self.template.template_resource().as_resource();
            let mut directives = crate::resource::Directives::default();
            directives.create_before_destroy = requested;
            directives.ignore_changes = template.directives.ignore_changes.clone();
            let mut resource = template
                .clone()
                .with_value_stage(Default::default(), directives)
                .with_dependency_phase(());
            resource.id = target_id.into_inner();
            resource.binding = old.binding.clone();
            let target = self.dependency_template.with_resource(resource);
            let mut request = crate::replacement::ReplacementRequest::new(
                target,
                NonEmptyDeletes::try_new(vec![old.clone()]).expect("one old instance"),
            );
            if let Some(dependent) = required_by {
                request = request.require_create_first(dependent);
            }
            requests.push(request);
        }
        requests
    }
    pub fn display_glyph(&self) -> &'static str {
        match &self.preview {
            Some(checked) => {
                Effect::<ModuleSource>::replace_display_glyph(checked.is_create_first())
            }
            None => "~",
        }
    }
}
impl<S, V: PlanValueKind> std::ops::Deref for DeferredReplacePayload<S, V> {
    type Target =
        crate::replacement::ReplacementRequest<Box<DeferredForExpression<S, V, V::Template>>>;
    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "S: serde::de::DeserializeOwned, V: PlanValueKind"))]
struct DeferredReplacePayloadWire<S, V: PlanValueKind> {
    deletes: NonEmptyDeletes,
    #[serde(default)]
    required_by: Option<crate::replacement::Dependents>,
    #[serde(default)]
    required_children: Vec<(ResolvedResourceId, crate::replacement::Dependents)>,
    id: ResolvedResourceId,
    template: Box<SchemaUnresolvedDeferredForExpression<S, V, V::Template>>,
    dependency_template: crate::resource::DeferredDependencyTemplate,
    #[serde(default)]
    takeovers: Vec<DeferredChildOp<V>>,
}

/// Saved deferred replacement awaiting provider schemas and admission.
#[derive(Debug, Clone)]
pub struct SchemaUnresolvedDeferredReplacePayload<
    S = SavedModuleSource,
    V: PlanValueKind = SnapshotLeaf,
> {
    request: crate::replacement::ReplacementRequest<
        Box<SchemaUnresolvedDeferredForExpression<S, V, V::Template>>,
    >,
    dependency_template: crate::resource::DeferredDependencyTemplate,
    required_children: Vec<(ResolvedResourceId, crate::replacement::Dependents)>,
    takeovers: Vec<DeferredChildOp<V>>,
}

impl<S, V: PlanValueKind> SchemaUnresolvedDeferredReplacePayload<S, V> {
    pub fn template(&self) -> &SchemaUnresolvedDeferredForExpression<S, V, V::Template> {
        &self.request.template
    }

    pub fn id(&self) -> &ResolvedResourceId {
        self.template().deferred_effect_id()
    }

    pub fn deletes(&self) -> &NonEmptyDeletes {
        &self.request.deletes
    }

    pub fn required_by(&self) -> Option<&crate::replacement::Dependents> {
        self.request.required_by()
    }

    pub fn takeovers(&self) -> &[DeferredChildOp<V>] {
        &self.takeovers
    }

    pub fn resolve_with_schemas(
        self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<DeferredReplacePayload<S, V>, crate::resource::ResolvedResourceError>
    where
        S: Clone,
    {
        let Self {
            request,
            dependency_template,
            required_children,
            takeovers,
        } = self;
        let mut payload = DeferredReplacePayload {
            request: request
                .try_map_target(|template| template.resolve_with_schemas(schemas).map(Box::new))?,
            dependency_template,
            required_children,
            preview: None,
            takeovers,
        };
        payload
            .preflight(schemas)
            .map_err(crate::resource::ResolvedResourceError::Replacement)?;
        Ok(payload)
    }
}

impl<S, V: PlanValueKind> From<DeferredReplacePayload<S, V>>
    for SchemaUnresolvedDeferredReplacePayload<S, V>
{
    fn from(payload: DeferredReplacePayload<S, V>) -> Self {
        let DeferredReplacePayload {
            request,
            dependency_template,
            required_children,
            preview: _,
            takeovers,
        } = payload;
        Self {
            request: request.map_target(|template| Box::new((*template).into())),
            dependency_template,
            required_children,
            takeovers,
        }
    }
}

fn serialize_deferred_replace_payload<Ser: serde::Serializer, T: Serialize, V: PlanValueKind>(
    serializer: Ser,
    request: &crate::replacement::ReplacementRequest<T>,
    required_children: &[(ResolvedResourceId, crate::replacement::Dependents)],
    id: &ResourceId,
    dependency_template: &crate::resource::DeferredDependencyTemplate,
    takeovers: &[DeferredChildOp<V>],
) -> Result<Ser::Ok, Ser::Error> {
    let mut state = serializer.serialize_struct(
        "DeferredReplacePayload",
        4 + usize::from(request.required_by().is_some())
            + usize::from(!required_children.is_empty())
            + usize::from(!takeovers.is_empty()),
    )?;
    state.serialize_field("deletes", &request.deletes)?;
    if !required_children.is_empty() {
        state.serialize_field("required_children", required_children)?;
    }
    if let Some(dependent) = request.required_by() {
        state.serialize_field("required_by", dependent)?;
    }
    state.serialize_field("id", id)?;
    state.serialize_field("template", &request.template)?;
    state.serialize_field("dependency_template", dependency_template)?;
    if !takeovers.is_empty() {
        state.serialize_field("takeovers", takeovers)?;
    }
    state.end()
}

impl<S: Serialize, V: PlanValueKind> Serialize for SchemaUnresolvedDeferredReplacePayload<S, V> {
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        serialize_deferred_replace_payload(
            serializer,
            &self.request,
            &self.required_children,
            &self.template().deferred_effect_wire_id(),
            &self.dependency_template,
            &self.takeovers,
        )
    }
}

impl<'de, S: serde::de::DeserializeOwned, V: PlanValueKind> Deserialize<'de>
    for SchemaUnresolvedDeferredReplacePayload<S, V>
{
    fn deserialize<De: serde::Deserializer<'de>>(deserializer: De) -> Result<Self, De::Error> {
        let DeferredReplacePayloadWire {
            deletes,
            required_by,
            required_children,
            id,
            template,
            dependency_template,
            takeovers,
        } = DeferredReplacePayloadWire::<S, V>::deserialize(deserializer)?;
        validate_deferred_payload::<De::Error, S, V, _>(&id, &template, &takeovers)?;
        let mut request = crate::replacement::ReplacementRequest::new(template, deletes);
        if let Some(dependent) = required_by {
            request = request.require_create_first(dependent);
        }
        Ok(Self {
            request,
            dependency_template,
            required_children,
            takeovers,
        })
    }
}

impl<S: Serialize + Clone, V: PlanValueKind> Serialize for DeferredReplacePayload<S, V> {
    fn serialize<Ser>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error>
    where
        Ser: serde::Serializer,
    {
        serialize_deferred_replace_payload(
            serializer,
            &self.request,
            &self.required_children,
            &self.template.deferred_effect_wire_id(),
            &self.dependency_template,
            &self.takeovers,
        )
    }
}

impl<'de, S: serde::de::DeserializeOwned, V: PlanValueKind> Deserialize<'de>
    for DeferredReplacePayload<S, V>
{
    fn deserialize<De: serde::Deserializer<'de>>(deserializer: De) -> Result<Self, De::Error> {
        let SchemaUnresolvedDeferredReplacePayload {
            request,
            dependency_template,
            required_children,
            takeovers,
        } = SchemaUnresolvedDeferredReplacePayload::<S, V>::deserialize(deserializer)?;
        request
            .template
            .require_no_authored_ignore_changes::<De::Error>()?;
        Ok(Self {
            request: request
                .try_map_target(|template| {
                    template
                        .resolve_with_schemas(&crate::schema::SchemaRegistry::new())
                        .map(Box::new)
                })
                .map_err(serde::de::Error::custom)?,
            dependency_template,
            required_children,
            preview: None,
            takeovers,
        })
    }
}

fn validate_deferred_payload<E: serde::de::Error, S, V: PlanValueKind, D>(
    id: &ResolvedResourceId,
    template: &crate::parser::DeferredForExpression<S, V, V::Template, AbsoluteBindingAddress, D>,
    takeovers: &[DeferredChildOp<V>],
) -> Result<(), E> {
    let expected = template.deferred_effect_id();
    if id.provider() != expected.provider() {
        return Err(E::custom(
            "Invalid saved plan: deferred effect provider does not match deferred template resource provider",
        ));
    }
    if id.resource_type() != expected.resource_type() {
        return Err(E::custom(
            "Invalid saved plan: deferred effect resource type does not match deferred template resource type",
        ));
    }
    if id.provider_instance() != expected.provider_instance() {
        return Err(E::custom(
            "Invalid saved plan: deferred effect provider instance does not match deferred template resource provider instance",
        ));
    }
    if id.identity_str() != template.target().scheduler_key() {
        return Err(E::custom(format!(
            "Invalid saved plan: deferred effect id does not match deferred target scheduler key `{}`",
            template.target().scheduler_key()
        )));
    }
    if takeovers
        .iter()
        .any(|operation| !template.contains_managed_member(operation.target()))
    {
        return Err(E::custom(
            "Invalid saved plan: deferred takeover target is not a managed member of its template",
        ));
    }
    Ok(())
}

/// One keyed list entry released from Carina's authored-value projection.
///
/// `retained_value` is the provider value that remains after omission. It is
/// carried in the plan so every display frontend can explain the state-only
/// action without re-reading provider state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleasedListKey {
    key: String,
    retained_value: SnapshotValue,
}

impl crate::resource::DifferEq for ReleasedListKey {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            key: left_key,
            retained_value: left_retained_value,
        } = self;
        let Self {
            key: right_key,
            retained_value: right_retained_value,
        } = other;
        left_key == right_key
            && crate::resource::DifferEq::differ_eq(left_retained_value, right_retained_value)
    }
}

impl ReleasedListKey {
    pub fn new(key: impl Into<String>, retained_value: impl Into<SnapshotValue>) -> Self {
        Self {
            key: key.into(),
            retained_value: retained_value.into(),
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn retained_value(&self) -> &SnapshotValue {
        &self.retained_value
    }
}

/// Invalid payload for [`Effect::ReleaseListKeys`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidReleasedListKeys {
    #[error("a keyed partial-update release must contain at least one key")]
    Empty,
    #[error("a keyed partial-update release contains duplicate key '{0}'")]
    Duplicate(String),
}

/// Non-empty, duplicate-free keys released by one state-only effect.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "Vec<ReleasedListKey>", into = "Vec<ReleasedListKey>")]
pub struct ReleasedListKeys(NonEmptyVec<ReleasedListKey>);

impl crate::resource::DifferEq for ReleasedListKeys {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self(left_0) = self;
        let Self(right_0) = other;
        crate::resource::DifferEq::differ_eq(left_0, right_0)
    }
}

impl ReleasedListKeys {
    pub fn try_new(keys: Vec<ReleasedListKey>) -> Result<Self, InvalidReleasedListKeys> {
        let mut seen = HashSet::new();
        for key in &keys {
            if !seen.insert(key.key.clone()) {
                return Err(InvalidReleasedListKeys::Duplicate(key.key.clone()));
            }
        }
        NonEmptyVec::from_vec(keys)
            .map(Self)
            .ok_or(InvalidReleasedListKeys::Empty)
    }
}

impl Deref for ReleasedListKeys {
    type Target = [ReleasedListKey];

    fn deref(&self) -> &Self::Target {
        self.0.as_slice()
    }
}

impl TryFrom<Vec<ReleasedListKey>> for ReleasedListKeys {
    type Error = InvalidReleasedListKeys;

    fn try_from(keys: Vec<ReleasedListKey>) -> Result<Self, Self::Error> {
        Self::try_new(keys)
    }
}

impl From<ReleasedListKeys> for Vec<ReleasedListKey> {
    fn from(keys: ReleasedListKeys) -> Self {
        keys.0.into_vec()
    }
}

fn deferred_replace_delete_dependencies(deletes: &[DeferredReplaceDelete]) -> ResolvedDependencies {
    deletes
        .iter()
        .flat_map(|delete| delete.dependencies.iter().cloned())
        .collect()
}

fn deferred_replace_delete_explicit_dependencies(
    deletes: &[DeferredReplaceDelete],
) -> ResolvedDependencies {
    deletes
        .iter()
        .flat_map(|delete| delete.explicit_dependencies.iter().cloned())
        .collect()
}

/// Non-empty create-only attribute list for replacement display metadata.
///
/// An empty list would render a destroy-and-recreate plan with no visible
/// reason: the unexplained-replacement bug class (carina#3471) this type makes
/// unrepresentable.
///
/// A replace must name at least one create-only attribute that forced it.
/// Constructing this type from a possibly empty `Vec<String>` requires the
/// fallible [`ChangedCreateOnly::new`] constructor:
///
/// ```compile_fail
/// use carina_core::effect::ChangedCreateOnly;
///
/// let attrs: Vec<String> = Vec::new();
/// let _changed = ChangedCreateOnly(attrs);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct ChangedCreateOnly(NonEmptyVec<String>);

impl ChangedCreateOnly {
    pub fn new(attrs: Vec<String>) -> Option<Self> {
        NonEmptyVec::from_vec(attrs).map(Self)
    }

    pub fn push(&mut self, attr: String) {
        self.0.push(attr);
    }

    pub fn contains(&self, attr: &str) -> bool {
        self.0.iter().any(|a| a == attr)
    }
}

impl Deref for ChangedCreateOnly {
    type Target = [String];

    fn deref(&self) -> &Self::Target {
        self.0.as_slice()
    }
}

impl TryFrom<Vec<String>> for ChangedCreateOnly {
    type Error = String;

    fn try_from(attrs: Vec<String>) -> Result<Self, Self::Error> {
        Self::new(attrs).ok_or_else(|| {
            "Replacement requires at least one changed create-only attribute".to_string()
        })
    }
}

impl From<ChangedCreateOnly> for Vec<String> {
    fn from(attrs: ChangedCreateOnly) -> Self {
        attrs.0.into_vec()
    }
}

/// A move validated against a moved block or emitted by rename detection.
/// It retains the persisted origin separately from the projected source and
/// mints authority for transferring current state from that projected source.
///
/// Production callers obtain moves through core address resolution or rename
/// detection. Loose IDs cannot construct one:
///
/// ```compile_fail,E0599
/// use carina_core::effect::ResolvedMove;
/// use carina_core::resource::{ResolvedResourceId, ResourceId};
///
/// fn forge(from: ResourceId, to: ResourceId) -> ResolvedMove {
///     ResolvedMove::new(
///         ResolvedResourceId::new(from),
///         ResolvedResourceId::new(to),
///     )
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMove {
    /// Persisted row that originally owned the state being moved.
    origin: ResolvedResourceId,
    /// Projected source and destination on the origin's provider instance.
    edge: MoveEdge,
    cause: move_edge::MoveCause,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolvedMoveMismatch {
    #[error(
        "resolved move route {resolved_from} -> {resolved_to} does not match moved block {declared_from} -> {declared_to}"
    )]
    Address {
        resolved_from: Box<ResolvedResourceId>,
        resolved_to: Box<ResolvedResourceId>,
        declared_from: Box<StateBlockAddress>,
        declared_to: Box<StateBlockAddress>,
    },
    #[error(
        "{location_prefix}moved block {from} (provider instance {from_instance}) -> {to} (provider instance {to_instance}) cannot move a resource between provider instances; use `removed` plus `import` instead; the destination provider instance must be able to read the existing object",
        location_prefix = .location.as_ref().map_or_else(String::new, |location| format!("{location}: ")),
        from_instance = .from.provider_instance().unwrap_or("<default>"),
        to_instance = .to.provider_instance().unwrap_or("<default>")
    )]
    ProviderInstance {
        from: Box<ResolvedResourceId>,
        to: Box<ResolvedResourceId>,
        location: Option<DeclarationLocation>,
    },
}

impl ResolvedMove {
    /// Validate a decoded source row against one parsed `moved` block and
    /// derive its destination from the block with the source's provider instance.
    ///
    /// Only core address resolution may construct this capability:
    ///
    /// ```compile_fail,E0624
    /// use carina_core::{effect::{ResolvedMove, ResolvedMoveMismatch}, parser::MovedAddresses, resource::ResolvedResourceId};
    /// fn forge(addresses: &MovedAddresses, from: ResolvedResourceId)
    ///     -> Result<ResolvedMove, ResolvedMoveMismatch>
    /// {
    ///     ResolvedMove::from_moved_block(addresses, &from)
    /// }
    /// ```
    pub(crate) fn from_moved_block(
        addresses: &MovedAddresses,
        source: &crate::state_document::StateRowId,
    ) -> Result<Self, ResolvedMoveMismatch> {
        let declared_from = addresses.from();
        let declared_to = addresses.to();
        let from = source.id().clone();
        let edge = MoveEdge::new(
            from,
            declared_to.provider.clone(),
            declared_to.resource_type.clone(),
            declared_to.name.clone(),
            None,
        );
        if !Self::matches_address(edge.from(), &declared_from) {
            return Err(ResolvedMoveMismatch::Address {
                resolved_from: Box::new(edge.from().clone()),
                resolved_to: Box::new(edge.to().clone()),
                declared_from: Box::new(declared_from),
                declared_to: Box::new(declared_to),
            });
        }
        Ok(Self {
            origin: edge.from().clone(),
            edge,
            cause: move_edge::MoveCause::MovedBlock,
        })
    }

    /// Build an automatically detected move while retaining its persisted
    /// origin and current in-memory projection as separate addresses.
    pub(crate) fn from_detected_rename(projection: MoveEdge, identity: ResourceIdentity) -> Self {
        Self {
            origin: projection.from().clone(),
            edge: MoveEdge::new(
                projection.to().clone(),
                projection.to().provider(),
                projection.to().resource_type(),
                identity,
                None,
            ),
            cause: move_edge::MoveCause::Other,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test(
        origin: ResolvedResourceId,
        projected_from: ResolvedResourceId,
        to: ResolvedResourceId,
    ) -> Self {
        let projection = MoveEdge::for_test(origin, projected_from.clone(), None);
        let edge = MoveEdge::for_test(projected_from, to, None);
        Self {
            origin: projection.from().clone(),
            edge,
            cause: move_edge::MoveCause::Other,
        }
    }

    fn matches_address(resolved: &ResolvedResourceId, declared: &StateBlockAddress) -> bool {
        declared.matches_resource_id(resolved.as_inner())
    }

    /// Persisted row that owns this move.
    ///
    /// Effects and saved move pairs use this address even when state has
    /// already been projected through an earlier move in the same plan.
    pub fn from(&self) -> &ResolvedResourceId {
        &self.origin
    }

    /// Effective source address from which in-memory state must be transferred.
    ///
    /// This differs from [`Self::from`] when a persisted row has already been
    /// projected through an earlier move in the same plan.
    pub fn projected_from(&self) -> &ResolvedResourceId {
        self.edge.from()
    }

    pub fn to(&self) -> &ResolvedResourceId {
        self.edge.to()
    }

    pub fn authority(&self) -> MoveAuthority<'_> {
        MoveAuthority::from_resolved(self)
    }

    /// Consume the move as the persisted origin-to-final-destination edge.
    pub fn into_edge(self) -> MoveEdge {
        MoveEdge::new(
            self.origin,
            self.edge.to().provider(),
            self.edge.to().resource_type(),
            self.edge.to().identity().clone(),
            None,
        )
    }
}

/// Origin-to-destination pairs produced by resolved address reconciliation.
///
/// The private representation prevents migration callers from substituting a
/// loose tuple slice. Even the no-move case must come from either the
/// addressed move resolver or a complete saved plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMovePairs(Vec<MoveEdge>);

/// Address resolver output; a caller cannot substitute a literal collection.
pub struct AddressedMoves(Vec<ResolvedMove>);

impl AddressedMoves {
    /// Resolve moves from decoded state rows. Core derives the destination
    /// address from each block and retains the source row's provider instance.
    /// A classified destination, when supplied, must select the source row's instance.
    ///
    /// Loose source IDs cannot authorize a move:
    ///
    /// ```compile_fail,E0308
    /// use carina_core::{effect::{AddressedMoves, ResolvedMoveMismatch}, resource::ResolvedResourceId};
    /// fn forge(id: ResolvedResourceId) {
    ///     let _ = AddressedMoves::resolve(&[], |_| None, |_| Ok::<_, ResolvedMoveMismatch>(Some(&id)));
    /// }
    /// ```
    pub fn resolve<'a, E: From<ResolvedMoveMismatch>>(
        blocks: &[StateBlock],
        mut destination: impl FnMut(&StateBlockAddress) -> Option<ResolvedResourceId>,
        mut source_row: impl FnMut(
            &MovedAddresses,
        ) -> Result<Option<&'a crate::state_document::StateRowId>, E>,
    ) -> Result<Self, E> {
        let mut moves = Vec::new();
        for block in blocks {
            let StateBlock::Moved {
                addresses: declared,
            } = block
            else {
                continue;
            };
            if let Some(source) = source_row(declared)? {
                let resolved_move = ResolvedMove::from_moved_block(declared, source)?;
                if let Some(desired) = destination(&declared.to())
                    && desired.provider_instance() != source.id().provider_instance()
                {
                    return Err(ResolvedMoveMismatch::ProviderInstance {
                        from: Box::new(source.id().clone()),
                        to: Box::new(desired),
                        location: declared.to_location().cloned(),
                    }
                    .into());
                }
                moves.push(resolved_move);
            }
        }
        Ok(Self(moves))
    }

    /// State refresh resolves the declarations under an address-preserving
    /// policy: no declared move is applied to the persisted state.
    pub fn preserve_addresses(blocks: &[StateBlock]) -> Self {
        Self::resolve(blocks, |_| None, |_| Ok::<_, ResolvedMoveMismatch>(None))
            .expect("address preservation cannot produce a mismatched move")
    }

    pub fn iter(&self) -> impl Iterator<Item = &ResolvedMove> {
        self.0.iter()
    }
}

/// The complete move-effect scope of a plan. Only the plan can mint it.
pub struct SavedMoveEffects<'a, S, V: PlanValueKind = NoPlaceholder> {
    effects: &'a [Effect<S, V>],
}

impl<'a, S, V: PlanValueKind> SavedMoveEffects<'a, S, V> {
    pub(crate) fn from_effects(effects: &'a [Effect<S, V>]) -> Self {
        Self { effects }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "resolved move {from} -> {to} conflicts with existing move {existing_from} -> {existing_to}"
)]
pub struct ResolvedMovePairConflict {
    from: Box<ResolvedResourceId>,
    to: Box<ResolvedResourceId>,
    existing_from: Box<ResolvedResourceId>,
    existing_to: Box<ResolvedResourceId>,
}

impl ResolvedMovePairConflict {
    pub fn into_parts(
        self,
    ) -> (
        ResolvedResourceId,
        ResolvedResourceId,
        ResolvedResourceId,
        ResolvedResourceId,
    ) {
        (*self.from, *self.to, *self.existing_from, *self.existing_to)
    }
}

impl ResolvedMovePairs {
    /// Consume the resolved moves emitted by address reconciliation.
    ///
    /// An empty literal does not prove that address resolution ran:
    ///
    /// ```compile_fail,E0308
    /// use carina_core::effect::ResolvedMovePairs;
    /// let _ = ResolvedMovePairs::from_addressed_moves(Vec::new());
    /// ```
    ///
    /// Address-preserving refresh obtains its empty scope from the resolver:
    ///
    /// ```
    /// use carina_core::{
    ///     config_loader::parse_directory,
    ///     effect::{AddressedMoves, ResolvedMovePairs},
    ///     module_resolver::resolve_modules_providerless,
    ///     parser::ProviderContext,
    ///     paths::ResolvedPath,
    ///     schema::SchemaRegistry,
    ///     upstream_exports::UpstreamTypeSource,
    /// };
    /// let project = tempfile::tempdir().unwrap();
    /// std::fs::write(project.path().join("main.crn"), "").unwrap();
    /// let project_dir = ResolvedPath::new(project.path()).unwrap();
    /// let config = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    /// let parsed = parse_directory(&project_dir, &config).unwrap();
    /// let checks = carina_core::validation::deferred_types::TypeCheckSession::run(
    ///     &config,
    ///     |session| resolve_modules_providerless(parsed, &project_dir, session, UpstreamTypeSource::Unavailable)
    ///         .unwrap()
    ///         .into_expanded(&SchemaRegistry::new(), session.catalog())
    ///         .unwrap(),
    /// );
    /// let mut diagnostics = Vec::new();
    /// let configuration = checks.publish(&mut diagnostics);
    /// assert!(diagnostics.is_empty());
    /// let addressed = AddressedMoves::preserve_addresses(&configuration.state_blocks);
    /// let pairs = ResolvedMovePairs::from_addressed_moves(addressed);
    /// assert!(pairs.is_empty());
    /// ```
    pub fn from_addressed_moves(moves: AddressedMoves) -> Self {
        Self(moves.0.into_iter().map(ResolvedMove::into_edge).collect())
    }

    /// Recover the move scope recorded by a complete saved plan.
    ///
    /// An unwitnessed plan is not a move-effect scope:
    ///
    /// ```compile_fail,E0308
    /// use carina_core::{effect::ResolvedMovePairs, plan::Plan};
    /// let plan: Plan = Plan::new();
    /// let _ = ResolvedMovePairs::from_saved_plan(&plan);
    /// ```
    ///
    /// The plan supplies the witness for its complete move-effect set:
    ///
    /// ```
    /// use carina_core::{effect::ResolvedMovePairs, plan::Plan};
    /// let plan: Plan = Plan::new();
    /// let pairs = ResolvedMovePairs::from_saved_plan(plan.move_effects());
    /// assert!(pairs.is_empty());
    /// ```
    pub fn from_saved_plan<S>(moves: SavedMoveEffects<'_, S>) -> Self {
        Self(
            moves
                .effects
                .iter()
                .flat_map(EffectWithSource::move_edges)
                .cloned()
                .collect(),
        )
    }

    pub fn as_slice(&self) -> &[MoveEdge] {
        &self.0
    }

    /// Resolve the projection of one decoded origin through this move scope.
    pub fn projected_id<'a>(
        &'a self,
        origin: &'a crate::state_document::StateRowId,
    ) -> &'a ResolvedResourceId {
        self.0
            .iter()
            .rev()
            .find(|edge| edge.from() == origin.id())
            .map_or(origin.id(), |edge| edge.to())
    }

    /// Retain the origin and its same-instance projection as one edge.
    pub(crate) fn projection(&self, origin: &crate::state_document::StateRowId) -> MoveEdge {
        self.0
            .iter()
            .rev()
            .find(|edge| edge.from() == origin.id())
            .cloned()
            .unwrap_or_else(|| {
                MoveEdge::new(
                    origin.id().clone(),
                    origin.id().provider(),
                    origin.id().resource_type(),
                    origin.id().identity().clone(),
                    None,
                )
            })
    }

    pub fn iter(&self) -> impl Iterator<Item = &MoveEdge> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn conflicting_move(
        &self,
        resolved_move: &ResolvedMove,
        compose_forward: bool,
    ) -> Option<&MoveEdge> {
        self.0.iter().find(|edge| {
            let existing_from = edge.from();
            let existing_to = edge.to();
            let continues_forward = existing_to == resolved_move.projected_from()
                && existing_from == resolved_move.from()
                && existing_from != resolved_move.to()
                && resolved_move.projected_from() != resolved_move.to();
            let overlaps = existing_from == resolved_move.from()
                || existing_from == resolved_move.projected_from()
                || existing_from == resolved_move.to()
                || existing_to == resolved_move.from()
                || existing_to == resolved_move.projected_from()
                || existing_to == resolved_move.to();
            overlaps && !(compose_forward && continues_forward)
        })
    }

    fn conflict(
        &self,
        resolved_move: &ResolvedMove,
        compose_forward: bool,
    ) -> Option<ResolvedMovePairConflict> {
        self.conflicting_move(resolved_move, compose_forward)
            .map(|edge| ResolvedMovePairConflict {
                from: Box::new(resolved_move.from().clone()),
                to: Box::new(resolved_move.to().clone()),
                existing_from: Box::new(edge.from().clone()),
                existing_to: Box::new(edge.to().clone()),
            })
    }

    /// Compose a detected continuation onto its persisted origin, or append
    /// an independent resolved move.
    pub fn compose_forward(
        &mut self,
        resolved_move: ResolvedMove,
    ) -> Result<(), ResolvedMovePairConflict> {
        if let Some(conflict) = self.conflict(&resolved_move, true) {
            return Err(conflict);
        }
        if let Some(prior) = self.0.iter_mut().find(|edge| {
            edge.to() == resolved_move.projected_from() && edge.from() == resolved_move.from()
        }) {
            *prior = resolved_move.into_edge();
        } else {
            self.0.push(resolved_move.into_edge());
        }
        Ok(())
    }

    /// Append one independent resolved move, rejecting every address overlap.
    pub fn append_rejecting_overlap(
        &mut self,
        resolved_move: ResolvedMove,
    ) -> Result<(), ResolvedMovePairConflict> {
        if let Some(conflict) = self.conflict(&resolved_move, false) {
            return Err(conflict);
        }
        self.0.push(resolved_move.into_edge());
        Ok(())
    }
}

impl Deref for ResolvedMovePairs {
    type Target = [MoveEdge];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Effect representing an operation on a resource
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S: Serialize + Clone, V: PlanValueKind",
    deserialize = "S: serde::de::DeserializeOwned, V: PlanValueKind"
))]
pub enum EffectWithSource<S, V: PlanValueKind = NoPlaceholder> {
    /// Read the current state of a resource (data source)
    Read { resource: ResolvedDataSource<S, V> },

    /// Create a new resource
    Create(ResolvedResource<S, V>),

    /// Resume a create continuation loaded from locked state. The token is
    /// deliberately absent from the serializable plan and is joined from
    /// `Current::CreateInFlight` immediately before provider dispatch.
    ResumeCreate {
        resource: ResolvedResource<S, V>,
        started_at: crate::provider::Timestamp,
    },

    /// Update an existing resource
    Update {
        from: Box<crate::resource::SnapshotState>,
        /// Non-empty provider identifier validated while constructing the plan.
        identifier: AppliedIdentifier,
        to: ResolvedResource<S, V>,
        /// Attribute names that changed (including removed attributes)
        changed_attributes: Vec<String>,
    },

    /// Delete a resource
    Delete {
        id: ResolvedResourceId,
        identifier: AppliedIdentifier,
        #[serde(default, skip_serializing_if = "EffectGeneration::is_current")]
        generation: EffectGeneration,
        #[serde(default)]
        directives: Directives,
        /// The binding name of the deleted resource (for plan tree display)
        #[serde(default)]
        binding: Option<AbsoluteBindingAddress>,
        /// Exact resource addresses this resource depended on.
        /// Includes both value-reference and explicit `directives.depends_on`
        /// edges — the union the executor needs for ordering.
        #[serde(default)]
        dependencies: SavedPlanDestroyDependencies,
        /// Subset of `dependencies` that came from
        /// `directives { depends_on = [...] }` rather than value
        /// references. Captured at Delete construction time because the
        /// originating resource is gone by the time the executor runs
        /// (#2871). Empty for legacy state files.
        #[serde(default)]
        explicit_dependencies: ResolvedDependencies,
        /// Consumer effects that must complete before this delete may run.
        ///
        /// Addresses come from consumer effects
        /// (typically `Update`, possibly `Replace` in future).
        #[serde(default, skip_serializing_if = "ResolvedDependencies::is_empty")]
        blocked_by_updates: ResolvedDependencies,
    },

    /// Import an existing resource into state (via provider read)
    Import {
        /// Target resource address
        id: ResolvedResourceId,
        /// Cloud provider identifier (e.g., `"vpc-0abc123def456"`).
        ///
        /// Carried as a [`Value`] so an interpolation like
        /// `"${upstream.attr}|literal"` whose `upstream.attr` is still
        /// deferred at plan-time remains a
        /// `Value::Deferred(DeferredValue::Interpolation)` for display
        /// rather than being silently substituted to empty (carina#3329).
        /// The executor calls `assert_known_attribute` before passing the
        /// identifier to the provider, so by apply time this is always
        /// a `Value::Concrete(ConcreteValue::String)`.
        identifier: Value<V>,
    },

    /// Remove a resource from state without destroying it
    Remove {
        /// Resource address to remove from state
        id: ResolvedResourceId,
    },

    /// Move/rename a resource in state without destroy/recreate
    Move(MoveEdge),

    /// Stop treating omitted keys of a keyed partial-update list as authored.
    ///
    /// This effect is applied only to locked local state. It is deliberately
    /// excluded from scheduled basic effects so it cannot enter a provider call path.
    ReleaseListKeys {
        id: ResolvedResourceId,
        attribute: String,
        key_field: FieldName,
        keys: ReleasedListKeys,
    },

    /// Wait for `target` to satisfy `until` by polling `read()`.
    ///
    /// Emitted by the differ for a `let <binding> = wait <target> { ... }`
    /// declaration. The executor (not the provider) drives the polling
    /// loop on top of the existing `Provider::read` trait method, so
    /// providers — including WASM plugins — need no contract change.
    ///
    /// Wait effects do **not** persist to `carina.state.json`; they are
    /// re-evaluated on every plan/apply. See
    /// `notes/specs/2026-05-09-wait-construct-design.md` §State file.
    Wait {
        /// The wait's own identity (e.g. `"cert_issued"`).
        id: ResolvedResourceId,
        /// Managed target selected by the differ (`wait cert { ... }` →
        /// `cert`'s resolved resource id).
        target_id: ManagedWaitTarget,
        /// Typed predicate evaluated against each `read()` snapshot.
        until: WaitPredicate,
        /// Surface form of the `until` expression as the user wrote it
        /// (e.g. `"cert.status == aws.acm.Certificate.Status.Issued"`).
        /// Carried so plan-display never re-stringifies the parsed AST —
        /// same pattern as replacement-display cascade reference hints.
        until_surface: String,
        /// Hard cap on total wait time. Resolved by the differ from the
        /// user-provided override or the target schema's default.
        #[serde(with = "crate::resource::duration_secs")]
        timeout: std::time::Duration,
        /// Poll cadence between `read()` calls. Resolved from the target
        /// schema's default; not user-visible in MVP.
        #[serde(with = "crate::resource::duration_secs")]
        interval: std::time::Duration,
        /// Additional bindings the wait must wait for before polling,
        /// declared via `depends_on = [...]` in the wait block. The
        /// scheduler treats these like `directives.depends_on` on a
        /// resource — extra ordering edges that aren't expressed via
        /// value references.
        #[serde(default)]
        explicit_dependencies: ResolvedDependencies,
    },

    /// Re-expand a `for opt in <upstream>.<collection> { ... }`
    /// expression against the post-apply upstream state, emitting
    /// fresh `Create` effects for the synthesised children.
    ///
    /// Emitted by the planner when the iterable's plan-time value is
    /// unresolved. State-only: does not call the provider.
    DeferredCreate(DeferredCreatePayload<S, V>),

    /// A deferred-for replacement whose delete side is known at plan time
    /// and whose create side is materialized after the upstream binding is
    /// available at apply time.
    DeferredReplace(Box<DeferredReplacePayload<S, V>>),
}

impl<S: PartialEq, V: PlanValueKind> crate::resource::DifferEq for EffectWithSource<S, V>
where
    ResolvedResource<S, V>: crate::resource::DifferEq,
    ResolvedDataSource<S, V>: crate::resource::DifferEq,
    DeferredCreatePayload<S, V>: crate::resource::DifferEq,
    DeferredReplacePayload<S, V>: crate::resource::DifferEq,
{
    fn differ_eq(&self, other: &Self) -> bool {
        let variant = |value: &Self| match value {
            Self::Read {
                resource: _kind_resource,
            } => 0,
            Self::Create(_kind_0) => 1,
            Self::ResumeCreate {
                resource: _kind_resource,
                started_at: _kind_started_at,
            } => 2,
            Self::Update {
                from: _kind_from,
                identifier: _kind_identifier,
                to: _kind_to,
                changed_attributes: _kind_changed_attributes,
            } => 3,
            Self::Delete {
                id: _kind_id,
                identifier: _kind_identifier,
                generation: _kind_generation,
                directives: _kind_directives,
                binding: _kind_binding,
                dependencies: _kind_dependencies,
                explicit_dependencies: _kind_explicit_dependencies,
                blocked_by_updates: _kind_blocked_by_updates,
            } => 4,
            Self::Import {
                id: _kind_id,
                identifier: _kind_identifier,
            } => 5,
            Self::Remove { id: _kind_id } => 6,
            Self::Move(_) => 7,
            Self::ReleaseListKeys {
                id: _kind_id,
                attribute: _kind_attribute,
                key_field: _kind_key_field,
                keys: _kind_keys,
            } => 8,
            Self::Wait {
                id: _kind_id,
                target_id: _kind_target_id,
                until: _kind_until,
                until_surface: _kind_until_surface,
                timeout: _kind_timeout,
                interval: _kind_interval,
                explicit_dependencies: _kind_explicit_dependencies,
            } => 9,
            Self::DeferredCreate(_kind_0) => 10,
            Self::DeferredReplace(_kind_0) => 11,
        };
        if variant(self) != variant(other) {
            return false;
        }
        match self {
            Self::Read {
                resource: left_resource,
            } => {
                let Self::Read {
                    resource: right_resource,
                } = other
                else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_resource, right_resource)
            }
            Self::Create(left_0) => {
                let Self::Create(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            Self::ResumeCreate {
                resource: left_resource,
                started_at: left_started_at,
            } => {
                let Self::ResumeCreate {
                    resource: right_resource,
                    started_at: right_started_at,
                } = other
                else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_resource, right_resource)
                    && left_started_at == right_started_at
            }
            Self::Update {
                from: left_from,
                identifier: left_identifier,
                to: left_to,
                changed_attributes: left_changed_attributes,
            } => {
                let Self::Update {
                    from: right_from,
                    identifier: right_identifier,
                    to: right_to,
                    changed_attributes: right_changed_attributes,
                } = other
                else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_from, right_from)
                    && left_identifier == right_identifier
                    && crate::resource::DifferEq::differ_eq(left_to, right_to)
                    && left_changed_attributes == right_changed_attributes
            }
            Self::Delete {
                id: left_id,
                identifier: left_identifier,
                generation: left_generation,
                directives: left_directives,
                binding: left_binding,
                dependencies: left_dependencies,
                explicit_dependencies: left_explicit_dependencies,
                blocked_by_updates: left_blocked_by_updates,
            } => {
                let Self::Delete {
                    id: right_id,
                    identifier: right_identifier,
                    generation: right_generation,
                    directives: right_directives,
                    binding: right_binding,
                    dependencies: right_dependencies,
                    explicit_dependencies: right_explicit_dependencies,
                    blocked_by_updates: right_blocked_by_updates,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_id == right_id
                    && left_identifier == right_identifier
                    && left_generation == right_generation
                    && left_directives == right_directives
                    && left_binding == right_binding
                    && left_dependencies == right_dependencies
                    && left_explicit_dependencies == right_explicit_dependencies
                    && left_blocked_by_updates == right_blocked_by_updates
            }
            Self::Import {
                id: left_id,
                identifier: left_identifier,
            } => {
                let Self::Import {
                    id: right_id,
                    identifier: right_identifier,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_id == right_id
                    && crate::resource::DifferEq::differ_eq(left_identifier, right_identifier)
            }
            Self::Remove { id: left_id } => {
                let Self::Remove { id: right_id } = other else {
                    unreachable!("matching variants")
                };
                left_id == right_id
            }
            Self::Move(left) => {
                let Self::Move(right) = other else {
                    unreachable!("matching variants")
                };
                left == right
            }
            Self::ReleaseListKeys {
                id: left_id,
                attribute: left_attribute,
                key_field: left_key_field,
                keys: left_keys,
            } => {
                let Self::ReleaseListKeys {
                    id: right_id,
                    attribute: right_attribute,
                    key_field: right_key_field,
                    keys: right_keys,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_id == right_id
                    && left_attribute == right_attribute
                    && left_key_field == right_key_field
                    && crate::resource::DifferEq::differ_eq(left_keys, right_keys)
            }
            Self::Wait {
                id: left_id,
                target_id: left_target_id,
                until: left_until,
                until_surface: left_until_surface,
                timeout: left_timeout,
                interval: left_interval,
                explicit_dependencies: left_explicit_dependencies,
            } => {
                let Self::Wait {
                    id: right_id,
                    target_id: right_target_id,
                    until: right_until,
                    until_surface: right_until_surface,
                    timeout: right_timeout,
                    interval: right_interval,
                    explicit_dependencies: right_explicit_dependencies,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_id == right_id
                    && left_target_id == right_target_id
                    && left_until == right_until
                    && left_until_surface == right_until_surface
                    && left_timeout == right_timeout
                    && left_interval == right_interval
                    && left_explicit_dependencies == right_explicit_dependencies
            }
            Self::DeferredCreate(left_0) => {
                let Self::DeferredCreate(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            Self::DeferredReplace(left_0) => {
                let Self::DeferredReplace(right_0) = other else {
                    unreachable!("matching variants")
                };
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
        }
    }
}

pub type Effect<S = ModuleSource, V = NoPlaceholder> = EffectWithSource<S, V>;
pub type SavedEffect = EffectWithSource<SavedModuleSource, SnapshotLeaf>;

/// Borrowed view of a graph-resolved resource carried by an effect.
pub type EffectResourceRef<'a, S = ModuleSource, V = NoPlaceholder> = crate::parser::ResourceRef<
    'a,
    S,
    V,
    <V as PlanValueKind>::Template,
    crate::parser::ResolvedDeferredForPhase<V, <V as PlanValueKind>::Template>,
    AbsoluteBindingAddress,
    (),
>;

/// Saved-plan effect payload before authored resource directives have been
/// resolved against the fingerprint-checked provider schemas.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UnresolvedSavedEffect {
    Read {
        resource: ResolvedDataSource<SavedModuleSource, SnapshotLeaf>,
    },
    Create(SchemaUnresolvedResource<SavedModuleSource, SnapshotLeaf>),
    ResumeCreate {
        resource: SchemaUnresolvedResource<SavedModuleSource, SnapshotLeaf>,
        started_at: crate::provider::Timestamp,
    },
    Update {
        from: Box<crate::resource::SnapshotState>,
        identifier: AppliedIdentifier,
        to: SchemaUnresolvedResource<SavedModuleSource, SnapshotLeaf>,
        changed_attributes: Vec<String>,
    },
    Delete {
        id: ResolvedResourceId,
        identifier: AppliedIdentifier,
        #[serde(default, skip_serializing_if = "EffectGeneration::is_current")]
        generation: EffectGeneration,
        #[serde(default)]
        directives: Directives,
        #[serde(default)]
        binding: Option<AbsoluteBindingAddress>,
        #[serde(default)]
        dependencies: SavedPlanDestroyDependencies,
        #[serde(default)]
        explicit_dependencies: ResolvedDependencies,
        #[serde(default, skip_serializing_if = "ResolvedDependencies::is_empty")]
        blocked_by_updates: ResolvedDependencies,
    },
    Import {
        id: ResolvedResourceId,
        identifier: SnapshotValue,
    },
    Remove {
        id: ResolvedResourceId,
    },
    Move(MoveEdge),
    ReleaseListKeys {
        id: ResolvedResourceId,
        attribute: String,
        key_field: FieldName,
        keys: ReleasedListKeys,
    },
    Wait {
        id: ResolvedResourceId,
        target_id: ManagedWaitTarget,
        until: WaitPredicate,
        until_surface: String,
        #[serde(with = "crate::resource::duration_secs")]
        timeout: std::time::Duration,
        #[serde(with = "crate::resource::duration_secs")]
        interval: std::time::Duration,
        #[serde(default)]
        explicit_dependencies: ResolvedDependencies,
    },
    DeferredCreate(SchemaUnresolvedDeferredCreatePayload),
    DeferredReplace(Box<SchemaUnresolvedDeferredReplacePayload>),
}

impl From<SavedEffect> for UnresolvedSavedEffect {
    fn from(effect: SavedEffect) -> Self {
        match effect {
            Effect::Read { resource } => Self::Read { resource },
            Effect::Create(resource) => Self::Create(resource.into()),
            Effect::ResumeCreate {
                resource,
                started_at,
            } => Self::ResumeCreate {
                resource: resource.into(),
                started_at,
            },
            Effect::Update {
                from,
                identifier,
                to,
                changed_attributes,
            } => Self::Update {
                from,
                identifier,
                to: to.into(),
                changed_attributes,
            },
            Effect::Delete {
                id,
                identifier,
                generation,
                directives,
                binding,
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
            } => Self::Delete {
                id,
                identifier,
                generation,
                directives,
                binding,
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
            },
            Effect::Import { id, identifier } => Self::Import { id, identifier },
            Effect::Remove { id } => Self::Remove { id },
            Effect::Move(edge) => Self::Move(edge),
            Effect::ReleaseListKeys {
                id,
                attribute,
                key_field,
                keys,
            } => Self::ReleaseListKeys {
                id,
                attribute,
                key_field,
                keys,
            },
            Effect::Wait {
                id,
                target_id,
                until,
                until_surface,
                timeout,
                interval,
                explicit_dependencies,
            } => Self::Wait {
                id,
                target_id,
                until,
                until_surface,
                timeout,
                interval,
                explicit_dependencies,
            },
            Effect::DeferredCreate(payload) => Self::DeferredCreate(payload.into()),
            Effect::DeferredReplace(payload) => Self::DeferredReplace(Box::new((*payload).into())),
        }
    }
}

impl UnresolvedSavedEffect {
    pub fn deferred_child_ops(&self) -> &[DeferredChildOp<SnapshotLeaf>] {
        match self {
            Self::DeferredCreate(payload) => payload.takeovers(),
            Self::DeferredReplace(payload) => payload.takeovers(),
            _ => &[],
        }
    }

    pub fn move_authorities(&self) -> impl Iterator<Item = MoveAuthority<'_>> {
        self.move_authority().into_iter().chain(
            self.deferred_child_ops()
                .iter()
                .filter_map(DeferredChildOp::move_authority),
        )
    }

    pub fn move_authority(&self) -> Option<MoveAuthority<'_>> {
        match self {
            Self::Move(edge) => Some(edge.authority()),
            Self::Read { .. }
            | Self::Create(_)
            | Self::ResumeCreate { .. }
            | Self::Update { .. }
            | Self::Delete { .. }
            | Self::Import { .. }
            | Self::Remove { .. }
            | Self::ReleaseListKeys { .. }
            | Self::Wait { .. }
            | Self::DeferredCreate(_)
            | Self::DeferredReplace(_) => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Read { .. } => "read",
            Self::Create(_) => "create",
            Self::ResumeCreate { .. } => "resume_create",
            Self::Update { .. } => "update",
            Self::Delete { .. } => "delete",
            Self::Import { .. } => "import",
            Self::Remove { .. } => "remove",
            Self::Move(_) => "move",
            Self::ReleaseListKeys { .. } => "release_list_keys",
            Self::Wait { .. } => "wait",
            Self::DeferredCreate(_) => "deferred_create",
            Self::DeferredReplace(_) => "deferred_replace",
        }
    }

    /// Returns the effect's resource ID. For a bound deferred loop this uses
    /// the derived template identity (`children[?]`), not the bare binding
    /// spelling retained only by the legacy v36 JSON projection.
    pub fn resource_id(&self) -> &ResourceId {
        match self {
            Self::Read { resource } => &resource.id,
            Self::Create(resource) | Self::ResumeCreate { resource, .. } => resource.id(),
            Self::Update { to, .. } => to.id(),
            Self::Move(edge) => edge.to(),
            Self::Delete { id, .. }
            | Self::Import { id, .. }
            | Self::Remove { id }
            | Self::ReleaseListKeys { id, .. } => id,
            Self::DeferredCreate(payload) => payload.id(),
            Self::Wait { target_id, .. } => target_id.id(),
            Self::DeferredReplace(payload) => payload.id(),
        }
    }

    pub fn resolve_with_schemas(
        self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<SavedEffect, crate::resource::ResolvedResourceError> {
        Ok(match self {
            Self::Read { resource } => Effect::Read { resource },
            Self::Create(resource) => Effect::Create(resource.resolve_with_schemas(schemas)?),
            Self::ResumeCreate {
                resource,
                started_at,
            } => Effect::ResumeCreate {
                resource: resource.resolve_with_schemas(schemas)?,
                started_at,
            },
            Self::Update {
                from,
                identifier,
                to,
                changed_attributes,
            } => Effect::Update {
                from,
                identifier,
                to: to.resolve_with_schemas(schemas)?,
                changed_attributes,
            },
            Self::Delete {
                id,
                identifier,
                generation,
                directives,
                binding,
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
            } => Effect::Delete {
                id,
                identifier,
                generation,
                directives,
                binding,
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
            },
            Self::Import { id, identifier } => Effect::Import { id, identifier },
            Self::Remove { id } => Effect::Remove { id },
            Self::Move(edge) => Effect::Move(edge),
            Self::ReleaseListKeys {
                id,
                attribute,
                key_field,
                keys,
            } => Effect::ReleaseListKeys {
                id,
                attribute,
                key_field,
                keys,
            },
            Self::Wait {
                id,
                target_id,
                until,
                until_surface,
                timeout,
                interval,
                explicit_dependencies,
            } => Effect::Wait {
                id,
                target_id,
                until,
                until_surface,
                timeout,
                interval,
                explicit_dependencies,
            },
            Self::DeferredCreate(payload) => {
                Effect::DeferredCreate(payload.resolve_with_schemas(schemas)?)
            }
            Self::DeferredReplace(payload) => {
                Effect::DeferredReplace(Box::new(payload.resolve_with_schemas(schemas)?))
            }
        })
    }
}

impl<V: PlanValueKind> From<Effect<ModuleSource, V>> for Effect<SavedModuleSource, V> {
    fn from(effect: Effect<ModuleSource, V>) -> Self {
        match effect {
            Effect::Read { resource } => Self::Read {
                resource: resource.into(),
            },
            Effect::Create(resource) => Self::Create(resource.into()),
            Effect::ResumeCreate {
                resource,
                started_at,
            } => Self::ResumeCreate {
                resource: resource.into(),
                started_at,
            },
            Effect::Update {
                from,
                identifier,
                to,
                changed_attributes,
            } => Self::Update {
                from,
                identifier,
                to: to.into(),
                changed_attributes,
            },
            Effect::Delete {
                id,
                identifier,
                generation,
                directives,
                binding,
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
            } => Self::Delete {
                id,
                identifier,
                generation,
                directives,
                binding,
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
            },
            Effect::Import { id, identifier } => Self::Import { id, identifier },
            Effect::Remove { id } => Self::Remove { id },
            Effect::Move(edge) => Self::Move(edge),
            Effect::ReleaseListKeys {
                id,
                attribute,
                key_field,
                keys,
            } => Self::ReleaseListKeys {
                id,
                attribute,
                key_field,
                keys,
            },
            Effect::Wait {
                id,
                target_id,
                until,
                until_surface,
                timeout,
                interval,
                explicit_dependencies,
            } => Self::Wait {
                id,
                target_id,
                until,
                until_surface,
                timeout,
                interval,
                explicit_dependencies,
            },
            Effect::DeferredCreate(payload) => Self::DeferredCreate(DeferredCreatePayload {
                dependency_template: payload.dependency_template,
                template: Box::new((*payload.template).into()),
                takeovers: payload.takeovers,
            }),
            Effect::DeferredReplace(payload) => {
                let DeferredReplacePayload {
                    request,
                    dependency_template,
                    preview: _,
                    required_children,
                    takeovers,
                } = *payload;
                Self::DeferredReplace(Box::new(DeferredReplacePayload {
                    request: request.map_target(|template| Box::new((*template).into())),
                    dependency_template,
                    preview: None,
                    required_children,
                    takeovers,
                }))
            }
        }
    }
}

impl<S, V: PlanValueKind> AsRef<EffectWithSource<S, V>> for EffectWithSource<S, V> {
    fn as_ref(&self) -> &EffectWithSource<S, V> {
        self
    }
}

/// Type-level capability for applying a keyed-list release to locked state.
///
/// The fields are private and this value can only be minted by
/// [`Effect::as_release_list_keys`]. State writeback accepts this type rather
/// than `&Effect`, while provider executors accept scheduled basic effects; the two
/// paths are disjoint by construction.
#[derive(Debug, Clone, Copy)]
pub struct ReleaseListKeysEffect<'a> {
    id: &'a ResolvedResourceId,
    attribute: &'a str,
    key_field: &'a FieldName,
    keys: &'a ReleasedListKeys,
}

impl<'a> ReleaseListKeysEffect<'a> {
    pub fn id(self) -> &'a ResolvedResourceId {
        self.id
    }

    pub fn attribute(self) -> &'a str {
        self.attribute
    }

    pub fn keys(self) -> &'a ReleasedListKeys {
        self.keys
    }

    pub fn key_field(self) -> &'a FieldName {
        self.key_field
    }
}

impl<S, V: PlanValueKind> EffectWithSource<S, V> {
    /// Recover the projected destroy dependencies carried by a Delete's old
    /// generation. Other effect variants have no prior instance to depose.
    pub fn prior_instance_destroy_dependencies(&self) -> Option<PriorInstanceDestroyDependencies> {
        let Self::Delete { dependencies, .. } = self else {
            return None;
        };
        Some(PriorInstanceDestroyDependencies(
            dependencies.clone().into_state(),
        ))
    }

    /// Loop element shown beside this effect in human-facing plan renderers.
    pub fn loop_origin(&self) -> Option<&LoopElementOrigin> {
        match self {
            Self::Create(resource) | Self::ResumeCreate { resource, .. } => {
                resource.loop_provenance.display_origin()
            }
            Self::Update { to, .. } => to.loop_provenance.display_origin(),
            Self::Move(edge) => edge.origin(),
            Self::Read { .. }
            | Self::Delete { .. }
            | Self::Import { .. }
            | Self::Remove { .. }
            | Self::ReleaseListKeys { .. }
            | Self::Wait { .. }
            | Self::DeferredCreate(_)
            | Self::DeferredReplace(_) => None,
        }
    }

    /// Mint route-rebinding authority only from a resolved move effect.
    pub fn move_authority(&self) -> Option<MoveAuthority<'_>> {
        self.move_edge().map(MoveEdge::authority)
    }

    fn move_edge(&self) -> Option<&MoveEdge> {
        match self {
            Self::Move(edge) => Some(edge),
            Self::Read { .. }
            | Self::Create(_)
            | Self::ResumeCreate { .. }
            | Self::Update { .. }
            | Self::Delete { .. }
            | Self::Import { .. }
            | Self::Remove { .. }
            | Self::ReleaseListKeys { .. }
            | Self::Wait { .. }
            | Self::DeferredCreate(_)
            | Self::DeferredReplace(_) => None,
        }
    }

    /// Narrow this effect to the capability accepted by keyed-list state
    /// writeback. No provider handle is present on that path.
    pub fn as_release_list_keys(&self) -> Option<ReleaseListKeysEffect<'_>> {
        match self {
            Self::ReleaseListKeys {
                id,
                attribute,
                key_field,
                keys,
            } => Some(ReleaseListKeysEffect {
                id,
                attribute,
                key_field,
                keys,
            }),
            Self::Read { .. }
            | Self::Create(_)
            | Self::ResumeCreate { .. }
            | Self::Update { .. }
            | Self::Delete { .. }
            | Self::Import { .. }
            | Self::Remove { .. }
            | Self::Move(_)
            | Self::Wait { .. }
            | Self::DeferredCreate(_)
            | Self::DeferredReplace(_) => None,
        }
    }
}

impl EffectWithSource<ModuleSource> {
    /// Construct an import and the only typed authorization for suppressing
    /// the matching create-outcome-unknown planning error.
    pub fn import_replacing_outcome_unknown(
        id: ResolvedResourceId,
        identifier: Value,
    ) -> (Self, OutcomeUnknownImportReplacement) {
        let replacement = OutcomeUnknownImportReplacement { id: id.clone() };
        (Self::Import { id, identifier }, replacement)
    }

    pub const fn replace_display_glyph(create_before_destroy: bool) -> &'static str {
        if create_before_destroy { "+/-" } else { "-/+" }
    }

    #[cfg(test)]
    pub fn all_display_glyphs() -> Vec<&'static str> {
        Self::display_glyph_effects()
            .iter()
            .map(Self::display_glyph)
            .collect()
    }

    #[cfg(test)]
    fn display_glyph_effects() -> Vec<Self> {
        use crate::resource::{ConcreteValue, Value};
        use crate::wait::predicate::{AttrPath, WaitPredicate};
        use std::time::Duration;

        let id = ResourceId::with_identity("test", "x");
        let deferred_template = || {
            crate::parser::DeferredForExpression::new(
                Some("main.crn".to_string()),
                12,
                "for (_, opt) in cert.domain_validation_options".to_string(),
                crate::parser::DeferredForTarget::bound(absolute_binding("validation_records"))
                    .expect("fixture binding is valid"),
                Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
                crate::parser::ForBinding::Indexed("_".into(), "opt".to_string()),
                Resource::new("route53.Record", "validation_records"),
            )
        };

        macro_rules! effect_cases {
            ($(($effect:expr, $pattern:pat)),+ $(,)?) => {{
                let effects = vec![$($effect),+];

                fn _check_exhaustive(effect: &Effect) {
                    match effect {
                        $($pattern => {})+
                    }
                }

                for effect in &effects {
                    _check_exhaustive(effect);
                }
                assert_eq!(
                    effects.len(),
                    12,
                    "display_glyph_effects must list every Effect variant exactly once"
                );
                effects
            }};
        }

        effect_cases![
            (
                Effect::Read {
                    resource: ResolvedDataSource::new(
                        DataSource::new("test", "x").with_dependency_phase(()),
                    ),
                },
                Effect::Read { .. }
            ),
            (
                Effect::Create(ResolvedResource::new(
                    Resource::new("test", "x").with_dependency_phase(()),
                )),
                Effect::Create(_)
            ),
            (
                Effect::ResumeCreate {
                    resource: ResolvedResource::new(
                        Resource::new("test", "x").with_dependency_phase(()),
                    ),
                    started_at: "2026-10-23T08:00:00Z".parse().expect("valid timestamp"),
                },
                Effect::ResumeCreate { .. }
            ),
            (
                Effect::Update {
                    from: Box::new(
                        State::existing(id.clone(), std::collections::BTreeMap::new())
                            .with_identifier("x-1"),
                    ),
                    identifier: fixture_applied_identifier("x-1"),
                    to: ResolvedResource::new(Resource::new("test", "x").with_dependency_phase(()),),
                    changed_attributes: vec![],
                },
                Effect::Update { .. }
            ),
            (
                Effect::Delete {
                    id: crate::resource::ResolvedResourceId::new(id.clone()),
                    identifier: fixture_applied_identifier("x-1"),
                    generation: EffectGeneration::Current,
                    directives: Directives::default(),
                    binding: None,
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                },
                Effect::Delete { .. }
            ),
            (
                Effect::Import {
                    id: crate::resource::ResolvedResourceId::new(id.clone()),
                    identifier: Value::Concrete(ConcreteValue::String("x-1".into())),
                },
                Effect::Import { .. }
            ),
            (
                Effect::Remove {
                    id: crate::resource::ResolvedResourceId::new(id.clone())
                },
                Effect::Remove { .. }
            ),
            (
                Effect::Move(crate::effect::MoveEdge::for_test(
                    crate::resource::ResolvedResourceId::new(id.clone()),
                    crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "test", "y"
                    )),
                    None
                )),
                Effect::Move(_)
            ),
            (
                Effect::ReleaseListKeys {
                    id: crate::resource::ResolvedResourceId::new(id.clone()),
                    attribute: "settings".to_string(),
                    key_field: FieldName::declared("key"),
                    keys: ReleasedListKeys::try_new(vec![ReleasedListKey::new(
                        "enabled",
                        crate::resource::ExpandedValue::Concrete(ConcreteValue::String(
                            "true".into()
                        )),
                    )])
                    .expect("test release has one key"),
                },
                Effect::ReleaseListKeys { .. }
            ),
            (
                Effect::Wait {
                    id: ResolvedResourceId::with_identity("__wait", "w"),
                    target_id: fixture_managed_wait_target(id.clone()),
                    until: WaitPredicate::equals(
                        AttrPath::single("status"),
                        serde_json::from_value::<crate::wait::WaitRhs>(
                            serde_json::json!({"String": "'ready'"})
                        )
                        .unwrap(),
                    )
                    .unwrap(),
                    until_surface: "status == 'ready'".to_string(),
                    timeout: Duration::from_secs(60),
                    interval: Duration::from_secs(1),
                    explicit_dependencies: Default::default(),
                },
                Effect::Wait { .. }
            ),
            (
                Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(
                    deferred_template(),
                ))),
                Effect::DeferredCreate(_)
            ),
            (
                Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
                    NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                        generation: crate::effect::EffectGeneration::Current,
                        previous_attributes: Default::default(),
                        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                            "route53.Record",
                            "validation_records[0]"
                        )),
                        identifier: fixture_applied_identifier("record-0"),
                        directives: Directives::default(),
                        binding: Some(absolute_binding("validation_records[0]")),
                        dependencies: Default::default(),
                        explicit_dependencies: Default::default(),
                        blocked_by_updates: Default::default(),
                    }])
                    .expect("test fixture has one delete"),
                    Box::new(deferred_template())
                ))),
                Effect::DeferredReplace(_)
            ),
        ]
    }
}

impl<S, V: PlanValueKind> EffectWithSource<S, V> {
    pub fn deferred_child_ops(&self) -> &[DeferredChildOp<V>] {
        match self {
            Self::DeferredCreate(payload) => &payload.takeovers,
            Self::DeferredReplace(payload) => &payload.takeovers,
            _ => &[],
        }
    }

    fn move_edges(&self) -> impl Iterator<Item = &MoveEdge> {
        self.move_edge().into_iter().chain(
            self.deferred_child_ops()
                .iter()
                .filter_map(DeferredChildOp::move_edge),
        )
    }

    pub fn move_authorities(&self) -> impl Iterator<Item = MoveAuthority<'_>> {
        self.move_edges().map(MoveEdge::authority)
    }

    /// Plain display glyph for this effect.
    ///
    /// Color and text styling stay in each UI sink; this method owns the
    /// operation-to-glyph mapping so CLI, TUI, and compact plan formatting
    /// cannot drift independently.
    pub fn display_glyph(&self) -> &'static str {
        match self {
            Effect::Create(_) => "+",
            Effect::ResumeCreate { .. } => "↻",
            Effect::Update { .. } => "~",
            Effect::Delete { .. } => "-",
            Effect::Read { .. } => "<=",
            Effect::Import { .. } => "<-",
            Effect::Remove { .. } => "~",
            Effect::Move(_) => "->",
            Effect::ReleaseListKeys { .. } => "!",
            Effect::Wait { .. } => ">",
            Effect::DeferredCreate(_) => "+",
            Effect::DeferredReplace(payload) => payload.display_glyph(),
        }
    }

    /// Returns true iff this effect polls an external state and
    /// could in principle hang forever — meaning that if it is the
    /// only kind left in flight while no other effect can dispatch,
    /// the executor must intervene rather than wait.
    pub fn is_wait(&self) -> bool {
        matches!(self, Effect::Wait { .. })
    }

    /// Returns the kind of Effect as a string (for display)
    pub fn kind(&self) -> &'static str {
        match self {
            Effect::Read { .. } => "read",
            Effect::Create(_) => "create",
            Effect::ResumeCreate { .. } => "resume_create",
            Effect::Update { .. } => "update",
            Effect::Delete { .. } => "delete",
            Effect::Import { .. } => "import",
            Effect::Remove { .. } => "remove",
            Effect::Move(_) => "move",
            Effect::ReleaseListKeys { .. } => "release_list_keys",
            Effect::Wait { .. } => "wait",
            Effect::DeferredCreate(_) => "deferred_create",
            Effect::DeferredReplace(_) => "deferred_replace",
        }
    }

    /// Returns whether this Effect causes a mutation
    pub fn is_mutating(&self) -> bool {
        match self {
            Effect::Read { .. } => false,
            Effect::Create(_) => true,
            Effect::ResumeCreate { .. } => true,
            Effect::Update { .. } => true,
            Effect::Delete { .. } => true,
            Effect::Import { .. } => true,
            Effect::Remove { .. } => true,
            Effect::Move(_) => true,
            Effect::ReleaseListKeys { .. } => true,
            Effect::Wait { .. } => false,
            Effect::DeferredCreate(_) => true,
            Effect::DeferredReplace(_) => true,
        }
    }

    /// Whether the plan can change the live current object's dependency authority.
    pub(crate) fn mutates_current(&self) -> bool {
        match self {
            Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Import { .. }
            | Effect::Delete {
                generation: EffectGeneration::Current,
                ..
            }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => true,
            Effect::Read { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. }
            | Effect::Delete {
                generation: EffectGeneration::Deposed(_),
                ..
            } => false,
        }
    }

    /// Returns whether this is a state-only operation with no provider calls.
    pub fn is_state_operation(&self) -> bool {
        match self {
            Effect::Read { .. } => false,
            Effect::Create(_) => false,
            Effect::ResumeCreate { .. } => false,
            Effect::Update { .. } => false,
            Effect::Delete { .. } => false,
            Effect::Import { .. } => false,
            Effect::Remove { .. } => true,
            Effect::Move(_) => true,
            Effect::ReleaseListKeys { .. } => true,
            Effect::Wait { .. } => false,
            Effect::DeferredCreate(_) => false,
            Effect::DeferredReplace(_) => true,
        }
    }

    /// Effects that do not call the provider and do not directly mutate state,
    /// but produce new effects for the scheduler to dispatch.
    pub fn is_scheduler_meta(&self) -> bool {
        match self {
            Effect::Read { .. } => false,
            Effect::Create(_) => false,
            Effect::ResumeCreate { .. } => false,
            Effect::Update { .. } => false,
            Effect::Delete { .. } => false,
            Effect::Import { .. } => false,
            Effect::Remove { .. } => false,
            Effect::Move(_) => false,
            Effect::ReleaseListKeys { .. } => false,
            Effect::Wait { .. } => false,
            Effect::DeferredCreate(_) => true,
            Effect::DeferredReplace(_) => true,
        }
    }

    /// Returns the resource ID for this effect.
    ///
    /// A bound deferred loop uses its derived template identity (for example,
    /// `children[?]`), not its `children` binding address. An unbound deferred
    /// loop uses its source-derived loop identity. These IDs describe the
    /// deferred effect, not a concrete expanded child resource.
    pub fn resource_id(&self) -> &ResourceId {
        match self {
            Effect::Read { resource } => &resource.id,
            Effect::Create(r) => &r.id,
            Effect::ResumeCreate { resource, .. } => &resource.id,
            Effect::Update { to, .. } => &to.id,
            Effect::Delete { id, .. } => id,
            Effect::Import { id, .. } => id,
            Effect::Remove { id, .. } => id,
            Effect::Move(move_edge) => move_edge.to(),
            Effect::ReleaseListKeys { id, .. } => id,
            Effect::Wait { target_id, .. } => target_id.id(),
            Effect::DeferredCreate(payload) => payload.id(),
            Effect::DeferredReplace(payload) => payload.id(),
        }
    }

    /// Capture a delete endpoint with the history of that exact generation.
    pub(crate) fn to_delete_payload(
        &self,
        previous: impl FnOnce(&DeletedInstanceKey) -> BTreeMap<String, SnapshotValue>,
    ) -> Option<DeferredReplaceDelete> {
        let Self::Delete {
            id,
            identifier,
            generation,
            directives,
            binding,
            dependencies,
            explicit_dependencies,
            blocked_by_updates,
        } = self
        else {
            return None;
        };
        Some(DeferredReplaceDelete {
            id: id.clone(),
            identifier: identifier.clone(),
            generation: generation.clone(),
            directives: directives.clone(),
            binding: binding.clone(),
            dependencies: dependencies.clone(),
            explicit_dependencies: explicit_dependencies.clone(),
            blocked_by_updates: blocked_by_updates.clone(),
            previous_attributes: previous(&DeletedInstanceKey::new(
                id.as_inner().clone(),
                generation.clone(),
                identifier.as_str(),
            )),
        })
    }

    /// Returns the effect's resource identity, not its typed scheduling key.
    ///
    /// `Effect::identity()` is total because all scheduler-bound payloads went
    /// through the `Resolved*` checked constructors after the resolver boundary.
    /// `Wait` returns the wait effect's own identity, not its target's.
    /// Bound deferred loops return the template identity (`children[?]`),
    /// while dependency scheduling uses the distinct `children` binding key.
    /// Unbound deferred loops return their source-derived loop identity.
    pub fn scheduler_id(&self) -> ResolvedResourceId {
        match self {
            Effect::Read { resource } => ResolvedResourceId::new(resource.id.clone()),
            Effect::Create(resource) | Effect::ResumeCreate { resource, .. } => {
                resource.resolved_id()
            }
            Effect::Update { to, .. } => to.resolved_id(),
            Effect::Move(edge) => edge.to().clone(),
            Effect::Delete { id, .. }
            | Effect::Import { id, .. }
            | Effect::Remove { id }
            | Effect::ReleaseListKeys { id, .. }
            | Effect::Wait { id, .. } => id.clone(),
            Effect::DeferredCreate(payload) => payload.id().clone(),
            Effect::DeferredReplace(payload) => payload.id().clone(),
        }
    }

    pub fn identity(&self) -> ResourceIdentity {
        self.scheduler_id().identity().clone()
    }

    pub fn instance_key(&self) -> EffectInstanceKey {
        let generation = match self {
            Effect::Delete { generation, .. } => generation.clone(),
            _ => EffectGeneration::Current,
        };
        EffectInstanceKey::new(self.scheduler_id(), generation)
    }

    /// Returns a read-only [`ResourceRef`](crate::parser::ResourceRef)
    /// view of the resource for this effect, if it has one. Delete,
    /// Import, Remove, Move, and Wait effects have no resource.
    ///
    /// carina#3181 / #3308: the underlying payloads are typestate
    /// structs — `Create`/`Update` carry a [`Resource`], `Read` carries
    /// a [`DataSource`]. Callers that need a concrete
    /// type match the variant directly; this helper covers the
    /// shared id/attributes/binding/dependency_bindings accessors
    /// through the borrowing `ResourceRef` enum.
    pub fn as_resource_ref(&self) -> Option<EffectResourceRef<'_, S, V>> {
        match self {
            Effect::Create(resource) => Some(crate::parser::ResourceRef::Resource(resource)),
            Effect::ResumeCreate { resource, .. } => {
                Some(crate::parser::ResourceRef::Resource(resource))
            }
            Effect::Update { to, .. } => Some(crate::parser::ResourceRef::Resource(to)),
            Effect::Read { resource } => Some(crate::parser::ResourceRef::DataSource(resource)),
            Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => None,
        }
    }

    /// Returns the typed binding address for this effect, if it has one.
    pub fn binding_address(&self) -> Option<std::borrow::Cow<'_, AbsoluteBindingAddress>> {
        use std::borrow::Cow;
        let binding = match self {
            Effect::Read { resource } => resource.binding.as_ref(),
            Effect::Create(resource) => resource.binding.as_ref(),
            Effect::ResumeCreate { resource, .. } => resource.binding.as_ref(),
            Effect::Update { to, .. } => to.binding.as_ref(),
            Effect::Delete { binding, .. } => binding.as_ref(),
            // A wait's synthetic scheduler identity is minted from its typed
            // binding by the graph. This address is for display/provenance;
            // scheduling continues to use the complete resolved ID.
            Effect::Wait { id, .. } => return Some(Cow::Owned(id.binding_address())),
            Effect::DeferredReplace(payload) => payload.template.target().bound_binding_address(),
            Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::DeferredCreate(_) => None,
        };
        binding.map(Cow::Borrowed)
    }

    /// Returns the ResourceIds whose state rows this effect requires be
    /// cleared after a successful apply.
    ///
    /// This exhaustive match is the writeback contract for every effect
    /// variant. Adding a new variant must answer what, if anything, it cleans
    /// up in state instead of relying on downstream `_ => {}` catch-alls.
    pub fn writeback_cleanup_ids(
        &self,
        successfully_deleted: &HashSet<DeletedInstanceKey>,
    ) -> Vec<ResolvedResourceId> {
        match self {
            Effect::Read { .. } => Vec::new(),
            Effect::Create(_) => Vec::new(),
            Effect::ResumeCreate { .. } => Vec::new(),
            Effect::Update { .. } => Vec::new(),
            Effect::Delete {
                id,
                identifier,
                generation: EffectGeneration::Current,
                ..
            } => {
                if successfully_deleted.contains(&DeletedInstanceKey::current(
                    id.clone().into_inner(),
                    identifier.to_string(),
                )) {
                    vec![id.clone()]
                } else {
                    Vec::new()
                }
            }
            Effect::Delete {
                generation: EffectGeneration::Deposed(_),
                ..
            } => Vec::new(),
            Effect::Import { .. } => Vec::new(),
            Effect::Remove { id } => vec![id.clone()],
            Effect::Move(move_edge) => vec![move_edge.from().clone()],
            Effect::ReleaseListKeys { .. } => Vec::new(),
            Effect::Wait { .. } => Vec::new(),
            Effect::DeferredCreate(_) => Vec::new(),
            // Absorbed deletes are replacement outcomes, not ordinary
            // cleanups. Apply writeback classifies them exhaustively in
            // `classify_replacement_outcome`, where the create result is
            // available alongside the delete result.
            Effect::DeferredReplace(_) => Vec::new(),
        }
    }

    /// Returns the exact delete instances whose pre-apply attributes should
    /// render in strike-through deleted form in plan display.
    pub fn deleted_resource_attribute_keys(&self) -> Vec<DeletedInstanceKey> {
        match self {
            Effect::Read { .. } => Vec::new(),
            Effect::Create(_) => Vec::new(),
            Effect::ResumeCreate { .. } => Vec::new(),
            Effect::Update { .. } => Vec::new(),
            Effect::Delete {
                id,
                identifier,
                generation,
                ..
            } => {
                vec![DeletedInstanceKey::new(
                    id.clone().into_inner(),
                    generation.clone(),
                    identifier.to_string(),
                )]
            }
            Effect::Import { .. } => Vec::new(),
            Effect::Remove { .. } => Vec::new(),
            Effect::Move(_) => Vec::new(),
            Effect::ReleaseListKeys { .. } => Vec::new(),
            Effect::Wait { .. } => Vec::new(),
            Effect::DeferredCreate(_) => Vec::new(),
            Effect::DeferredReplace(payload) => payload
                .deletes
                .iter()
                .map(DeferredReplaceDelete::instance_key)
                .collect(),
        }
    }

    /// Returns the exact addresses this effect depends on **via explicit
    /// `directives { depends_on = [...] }` declarations**, as a snapshot
    /// (cloned).
    ///
    /// For variants carrying a `Resource` (Create, Update, Read), the
    /// answer is derived live from
    /// `resource.directives.depends_on`. For Delete the answer comes
    /// from a stored `explicit_dependencies` set captured by the differ
    /// at construction time, because the originating resource is gone
    /// by the time the executor runs (#2871).
    ///
    /// State-only effects (Import, Remove, Move, ReleaseListKeys) return an empty set —
    /// they are scheduling primitives, not resource-state operations.
    pub fn explicit_dependencies(&self) -> ResolvedDependencies {
        match self {
            Effect::Read { resource } => resource.explicit_dependencies().clone(),
            Effect::Create(resource) | Effect::ResumeCreate { resource, .. } => {
                resource.explicit_dependencies().clone()
            }
            Effect::Update { to, .. } => to.explicit_dependencies().clone(),
            Effect::Delete {
                explicit_dependencies,
                ..
            }
            | Effect::Wait {
                explicit_dependencies,
                ..
            } => explicit_dependencies.clone(),
            Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. } => Default::default(),
            Effect::DeferredCreate(_) => Default::default(),
            Effect::DeferredReplace(payload) => {
                deferred_replace_delete_explicit_dependencies(&payload.deletes)
            }
        }
    }

    pub(crate) fn blocking_keys(&self) -> ResolvedDependencies {
        match self {
            Effect::Read { resource } => resource.all_dependencies().cloned().collect(),
            Effect::Create(resource) | Effect::ResumeCreate { resource, .. } => {
                resource.all_dependencies().cloned().collect()
            }
            Effect::Update { to, .. } => to.all_dependencies().cloned().collect(),
            Effect::Wait {
                target_id,
                explicit_dependencies,
                ..
            } => std::iter::once(target_id.id().clone())
                .chain(explicit_dependencies.iter().cloned())
                .collect(),
            Effect::Delete {
                dependencies,
                explicit_dependencies,
                ..
            } => dependencies
                .iter()
                .chain(explicit_dependencies.iter())
                .cloned()
                .collect(),
            Effect::DeferredCreate(payload) => payload.dependency_template.dependencies(),
            Effect::DeferredReplace(payload) => {
                let mut dependencies = deferred_replace_delete_dependencies(&payload.deletes);
                dependencies.extend(payload.dependency_template.dependencies().iter().cloned());
                dependencies
            }
            Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. } => Default::default(),
        }
    }

    pub(crate) fn known_dependency_reads(
        &self,
        dependency: &ResolvedResourceId,
    ) -> Option<&BTreeSet<String>> {
        match self {
            Effect::Create(resource) | Effect::ResumeCreate { resource, .. } => {
                resource.known_dependency_reads(dependency)
            }
            Effect::Update { to, .. } => to.known_dependency_reads(dependency),
            Effect::Read { .. }
            | Effect::Delete { .. }
            | Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. }
            | Effect::Wait { .. }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => None,
        }
    }

    pub(crate) fn scheduling_keys(&self) -> Vec<SchedulerKey> {
        if matches!(self, Effect::ReleaseListKeys { .. }) {
            Vec::new()
        } else {
            vec![self.scheduler_id()]
        }
    }

    /// Scheduling edges this effect contributes when running `apply`.
    ///
    /// Returned edges describe ordering constraints relative to other
    /// bindings; resolving them to concrete effect indices is the
    /// responsibility of [`crate::effect::deps::build_effect_dependency_analysis`].
    pub(crate) fn apply_edges(&self) -> Vec<ScheduleEdge> {
        match self {
            Effect::Delete {
                dependencies,
                explicit_dependencies,
                blocked_by_updates,
                ..
            } => {
                let mut edges: Vec<ScheduleEdge> = dependencies
                    .iter()
                    .chain(explicit_dependencies.iter())
                    .cloned()
                    .map(ScheduleEdge::BlockedByIfDelete)
                    .collect();
                edges.extend(
                    blocked_by_updates
                        .iter()
                        .cloned()
                        .map(ScheduleEdge::RequiredDependsOn),
                );
                edges
            }
            Effect::Read { .. }
            | Effect::Create(_)
            | Effect::ResumeCreate { .. }
            | Effect::Update { .. }
            | Effect::Wait { .. }
            | Effect::DeferredCreate(_)
            | Effect::DeferredReplace(_) => self
                .blocking_keys()
                .into_iter()
                .map(ScheduleEdge::DependsOn)
                .collect(),
            Effect::Import { .. }
            | Effect::Remove { .. }
            | Effect::Move(_)
            | Effect::ReleaseListKeys { .. } => Vec::new(),
        }
    }

    /// Scheduling edges this effect contributes when running `destroy`.
    ///
    /// Differs from [`Self::apply_edges`] in that meta effects (`Wait`,
    /// deferred variants) contribute no edges because they are not present
    /// in destroy plans.
    pub(crate) fn destroy_edges(&self) -> Vec<ScheduleEdge> {
        match self {
            Effect::Delete { dependencies, .. } => dependencies
                .iter()
                .cloned()
                .map(ScheduleEdge::BlockedBy)
                .collect(),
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
            | Effect::DeferredReplace(_) => Vec::new(),
        }
    }
}

/// Render an [`Effect::Import`] identifier for plan display.
///
/// Three shapes matter:
///
/// 1. **Concrete `String` / `EnumIdentifier`**: print the bare
///    identifier text (no DSL string quoting — operators read this as
///    the cloud-API identifier, not as a DSL literal).
/// 2. **`Value::Deferred(Interpolation)`**: walk the parts and emit
///    each one inline — `Literal` segments verbatim, `Expr` segments
///    through [`crate::value::format_value_with_key`]. Concrete `Expr`
///    parts render as bare text; deferred expressions retain their structured
///    display without the surrounding `${…}` syntax.
/// 3. **Other deferred shapes**: fall through to
///    [`crate::value::format_value_with_key`].
///
/// Carina#3329.
pub fn format_import_identifier<P: crate::resource::ValueKind>(
    identifier: &crate::resource::Value<P>,
) -> String {
    use crate::resource::{ConcreteValue, DeferredValue, InterpolationPart, Value};
    match identifier {
        Value::Concrete(ConcreteValue::String(s)) => s.expose_plaintext().to_owned(),
        Value::Concrete(ConcreteValue::EnumIdentifier(s)) => s.to_string(),
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    InterpolationPart::Literal(s) => out.push_str(s.expose_plaintext()),
                    // Recurse so a nested `Value::Deferred(Interpolation)`
                    // produced by canonicalization stays unquoted and
                    // un-`${…}`-wrapped at every level. Falling through
                    // to `format_value_with_key` here would re-introduce
                    // the wrapping the outer level was designed to
                    // strip.
                    InterpolationPart::Expr(v) => out.push_str(&format_import_identifier(v)),
                }
            }
            out
        }
        other => crate::value::format_value_with_key(other, Some("id")),
    }
}

/// An import identifier that remained unresolved at the provider boundary.
#[derive(Debug, thiserror::Error)]
#[error(
    "import identifier did not resolve to a concrete string at apply time (got {got}). A referenced upstream value has not been published yet — apply the upstream stack first, then re-run apply here."
)]
pub struct ImportIdentifierError {
    got: ImportIdentifierCause,
}

#[derive(Debug)]
enum ImportIdentifierCause {
    Value(String),
    Knowledge(Box<crate::resource::knowledge::KnowledgeDiagnostic>),
}
impl From<String> for ImportIdentifierCause {
    fn from(value: String) -> Self {
        Self::Value(value)
    }
}
impl From<&str> for ImportIdentifierCause {
    fn from(value: &str) -> Self {
        Self::Value(value.to_owned())
    }
}
impl std::fmt::Display for ImportIdentifierCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Value(value) => value.fmt(f),
            Self::Knowledge(error) => error.fmt(f),
        }
    }
}

impl crate::resource::InsideSecret for ImportIdentifierError {
    fn inside_secret(self) -> Self {
        Self {
            got: crate::resource::INSIDE_SECRET_MESSAGE.into(),
        }
    }
}

/// Check the supported import identifier kind without unwrapping Secret.
///
/// ```compile_fail,E0308
/// use carina_core::{effect::resolve_import_identifier, resource::Value};
/// fn bypass(raw:Value) { let _=resolve_import_identifier(&raw); }
/// ```
pub fn resolve_import_identifier<'a>(
    identifier: &crate::resource::knowledge::KnownValue<'a>,
) -> Result<crate::resource::knowledge::KnownValue<'a>, ImportIdentifierError> {
    use crate::resource::knowledge::KnownView;
    identifier.visit(
        |view| match view {
            KnownView::String(_) | KnownView::EnumIdentifier(_) => Ok(identifier.clone()),
            KnownView::CanonicalEnum(_)
            | KnownView::Int(_)
            | KnownView::Float(_)
            | KnownView::Bool(_)
            | KnownView::Duration(_)
            | KnownView::List(_)
            | KnownView::StringList(_)
            | KnownView::Map(_) => Err(ImportIdentifierError {
                got: crate::value::format_value_with_key(&identifier.to_value(), Some("id")).into(),
            }),
        },
        |secret| {
            if secret.permits_import_identifier() {
                Ok(identifier.clone())
            } else {
                Err(ImportIdentifierError {
                    got: crate::resource::INSIDE_SECRET_MESSAGE.into(),
                })
            }
        },
    )
}

/// Imports require a known identifier at dispatch. An unknown reference cannot
/// be mistaken for absence or shipped to read().
pub fn require_import_value(
    knowledge: crate::resource::knowledge::Classification<'_>,
) -> Result<crate::resource::knowledge::KnownValue<'_>, ImportIdentifierError> {
    let got = crate::value::format_value_with_key(&knowledge.to_value(), Some("id"));
    knowledge
        .into_known()
        .map_err(|_| ImportIdentifierError { got: got.into() })
}
impl ImportIdentifierError {
    pub fn knowledge_failure(error: crate::resource::knowledge::KnowledgeError) -> Self {
        Self {
            got: ImportIdentifierCause::Knowledge(Box::new(error.into())),
        }
    }
}
#[derive(Debug, thiserror::Error)]
pub enum ImportDispatchError {
    #[error(transparent)]
    Value(#[from] ImportIdentifierError),
    #[error(transparent)]
    Empty(#[from] crate::provider::EmptyAppliedIdentifier),
}
/// Project only at the named provider-import transport boundary.
pub fn applied_import_identifier(
    identifier: &crate::resource::knowledge::KnownValue<'_>,
) -> Result<crate::provider::AppliedIdentifier, ImportDispatchError> {
    let identifier = resolve_import_identifier(identifier)?;
    identifier.project_applied_import().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use crate::schema::PatternResourceSchema;

    use super::*;
    use crate::resource::ConcreteValue;

    type Value = crate::resource::ExpandedValue;
    type DeferredValue = crate::resource::ExpandedDeferredValue;

    const MOVE_JSON: [&str; 2] = [
        r#"{"Move":{"from":{"provider":"test","resource_type":"Resource","identity":"old","provider_instance":"route"},"to":{"provider":"test","resource_type":"Resource","identity":"new","provider_instance":"route"}}}"#,
        r#"{"Move":{"from":{"provider":"test","resource_type":"Resource","identity":"old","provider_instance":"route"},"to":{"provider":"test","resource_type":"Resource","identity":"new","provider_instance":"route"},"origin":{"kind":{"kind":"for","element":{"kind":"index","value":2}},"source":{"display_file":"main.crn","line":3,"column":1,"kind":"for","system_identity":"_loop_fixture"},"legacy":"_for_0[2]"}}}"#,
    ];

    fn move_json_parts(
        with_origin: bool,
    ) -> (
        ResolvedResourceId,
        ResolvedResourceId,
        Option<LoopElementOrigin>,
    ) {
        let id = |name| {
            ResolvedResourceId::with_provider_identity(
                "test",
                "Resource",
                ResourceIdentity::new(name),
                Some("route".into()),
            )
        };
        let origin = with_origin.then(|| serde_json::from_str(
            r#"{"kind":{"kind":"for","element":{"kind":"index","value":2}},"source":{"display_file":"main.crn","line":3,"column":1,"kind":"for","system_identity":"_loop_fixture"},"legacy":"_for_0[2]"}"#,
        ).unwrap());
        (id("old"), id("new"), origin)
    }

    fn assert_move_json<T: Serialize + serde::de::DeserializeOwned>(effect: T, literal: &str) {
        assert_eq!(serde_json::to_string(&effect).unwrap(), literal);
        let decoded: T = serde_json::from_str(literal).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), literal);
        let with_unknown = literal.replacen("{\"Move\":{", "{\"Move\":{\"future_field\":true,", 1);
        let decoded: T = serde_json::from_str(&with_unknown).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), literal);
    }

    #[test]
    fn move_json_rejects_cross_instance_edges_at_every_decode_boundary() {
        fn rejects<T: serde::de::DeserializeOwned>(json: &str, message: &str) {
            let error = match serde_json::from_str::<T>(json) {
                Ok(_) => panic!("cross-instance move decoded: {json}"),
                Err(error) => error,
            };
            assert!(error.to_string().contains(message), "{error}");
        }

        for (from_instance, to_instance) in [
            (Some("east"), Some("west")),
            (None, Some("west")),
            (Some("east"), None),
        ] {
            let id = |identity, instance: Option<&str>| {
                ResolvedResourceId::with_provider_identity(
                    "mock",
                    "test.resource",
                    identity,
                    instance.map(str::to_owned),
                )
            };
            let from = id("old", from_instance);
            let to = id("new", to_instance);
            let message = format!(
                "move {from} (provider instance {}) -> {to} (provider instance {}) crosses provider instances",
                from_instance.unwrap_or("<default>"),
                to_instance.unwrap_or("<default>"),
            );
            let edge = serde_json::json!({"from": from, "to": to});
            rejects::<MoveEdge>(&edge.to_string(), &message);
            let effect = serde_json::json!({"Move": edge}).to_string();
            rejects::<SavedEffect>(&effect, &message);
            rejects::<UnresolvedSavedEffect>(&effect, &message);
            rejects::<DeferredChildOp>(&effect, &message);
        }
    }

    #[test]
    fn same_instance_move_json_round_trips_at_every_decode_boundary() {
        fn round_trip<T: Serialize + serde::de::DeserializeOwned>(json: &str) {
            let decoded: T = serde_json::from_str(json).unwrap();
            assert_eq!(serde_json::to_string(&decoded).unwrap(), json);
        }

        for effect in MOVE_JSON {
            for effect in [
                effect.to_string(),
                effect.replace(",\"provider_instance\":\"route\"", ""),
            ] {
                let edge = effect
                    .strip_prefix("{\"Move\":")
                    .unwrap()
                    .strip_suffix('}')
                    .unwrap();
                round_trip::<MoveEdge>(edge);
                round_trip::<SavedEffect>(&effect);
                round_trip::<UnresolvedSavedEffect>(&effect);
                round_trip::<DeferredChildOp>(&effect);
            }
        }
    }

    #[test]
    fn effect_move_literal_json() {
        for (index, literal) in MOVE_JSON.iter().enumerate() {
            let (from, to, origin) = move_json_parts(index == 1);
            let effect: Effect<SavedModuleSource> =
                Effect::Move(crate::effect::MoveEdge::for_test(from, to, origin));
            assert_move_json(effect, literal);
        }
    }

    #[test]
    fn unresolved_saved_effect_move_literal_json() {
        for (index, literal) in MOVE_JSON.iter().enumerate() {
            let (from, to, origin) = move_json_parts(index == 1);
            assert_move_json(
                UnresolvedSavedEffect::Move(crate::effect::MoveEdge::for_test(from, to, origin)),
                literal,
            );
        }
    }

    #[test]
    fn deferred_child_op_move_literal_json() {
        for (index, literal) in MOVE_JSON.iter().enumerate() {
            let (from, to, origin) = move_json_parts(index == 1);
            let effect: DeferredChildOp =
                DeferredChildOp::Move(crate::effect::MoveEdge::for_test(from, to, origin));
            assert_move_json(effect, literal);
        }
    }

    #[test]
    fn import_knowledge_diagnostic_retains_a_terminal_typed_cause() {
        let error = ImportIdentifierError::knowledge_failure(
            crate::resource::knowledge::KnowledgeError::InvalidStage {
                operation: "known-value projection",
            },
        );
        assert_eq!(
            error.to_string(),
            "import identifier did not resolve to a concrete string at apply time (got known-value projection is not valid at this resolution boundary). A referenced upstream value has not been published yet — apply the upstream stack first, then re-run apply here."
        );
        assert!(std::error::Error::source(&error).is_none());
        assert!(matches!(error.got, ImportIdentifierCause::Knowledge(error)
            if matches!(*error, crate::resource::knowledge::KnowledgeDiagnostic::Absolute(crate::resource::knowledge::KnowledgeError::InvalidStage { .. }))));
    }

    #[test]
    fn secret_origin_4275_round2_import_identifier_masks_invalid_secret() {
        let value = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(ConcreteValue::Int(
                424_242,
            ))),
        ));
        let error = value
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .map_err(ImportIdentifierError::knowledge_failure)
            .and_then(require_import_value)
            .and_then(|known| resolve_import_identifier(&known))
            .and_then(|known| {
                applied_import_identifier(&known).map_err(|error| match error {
                    ImportDispatchError::Value(error) => error,
                    ImportDispatchError::Empty(error) => ImportIdentifierError {
                        got: error.to_string().into(),
                    },
                })
            })
            .map(|id| id.into_inner())
            .unwrap_err();
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(!rendered.contains("424242"), "{rendered}");
            assert!(
                rendered.contains(crate::resource::INSIDE_SECRET_MESSAGE),
                "{rendered}"
            );
        }
    }

    const EFFECT_VARIANT_COUNT: usize = 12;

    fn test_id(identity: &str) -> ResolvedResourceId {
        ResolvedResourceId::with_identity(
            "test",
            ResourceIdentity::try_from(identity.to_string())
                .expect("test identity must be non-empty"),
        )
    }

    fn test_dependencies(names: &[&str]) -> ResolvedDependencies {
        names.iter().map(|name| test_id(name)).collect()
    }

    fn deserialize_effect(json: &str) -> SavedEffect {
        serde_json::from_str::<SavedEffect>(json).expect("deserialize saved effect")
    }

    fn deserialize_effect_value(value: serde_json::Value) -> SavedEffect {
        serde_json::from_value::<SavedEffect>(value).expect("deserialize saved effect")
    }

    #[test]
    fn outcome_unknown_import_replacement_witness_is_tied_to_the_import_effect() {
        let id = ResolvedResourceId::with_provider_identity(
            "mock",
            "test.Resource",
            "shared",
            Some("west".to_string()),
        );
        let (effect, replacement) = Effect::import_replacing_outcome_unknown(
            id.clone(),
            Value::Concrete(ConcreteValue::String("provider-id".into())),
        );

        assert!(matches!(
            effect,
            Effect::Import { id: effect_id, .. } if effect_id == id
        ));
        assert_eq!(replacement.resource_id(), id.as_inner());
    }

    #[test]
    fn unmoved_projection_preserves_identity_verbatim() {
        for instance in [None, Some("second")] {
            let id = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                ResourceIdentity::new("rs['a[b]']"),
                instance.map(str::to_owned),
            );
            let origin = crate::state_document::StateRowId::for_test(id.clone());
            let moves =
                ResolvedMovePairs::from_addressed_moves(AddressedMoves::preserve_addresses(&[]));
            let projection = moves.projection(&origin);
            assert_eq!(projection.from(), &id);
            assert_eq!(projection.to(), &id);
        }
    }

    #[test]
    fn resolved_move_requires_routes_matching_the_moved_block() {
        let addresses = MovedAddresses::new("awscc", "s3.Bucket", "old", "new");
        let blocks = [StateBlock::Moved { addresses }];
        let from = crate::state_document::StateRowId::for_test(
            ResolvedResourceId::with_provider_identity(
                "awscc",
                "s3.Bucket",
                "old",
                Some("source".into()),
            ),
        );
        let desired = ResolvedResourceId::with_provider_identity(
            "awscc",
            "s3.Bucket",
            "new",
            Some("destination".into()),
        );
        let Err(mismatch) = AddressedMoves::resolve(
            &blocks,
            |_| Some(desired.clone()),
            |_| Ok::<_, ResolvedMoveMismatch>(Some(&from)),
        ) else {
            panic!("an explicit move cannot change provider instance");
        };
        assert!(mismatch.to_string().starts_with("moved block "));
        assert!(matches!(
            mismatch,
            ResolvedMoveMismatch::ProviderInstance { location: None, .. }
        ));

        let desired = ResolvedResourceId::with_provider_identity(
            "awscc",
            "s3.Bucket",
            "new",
            Some("source".into()),
        );
        let validated = AddressedMoves::resolve(
            &blocks,
            |_| Some(desired.clone()),
            |_| Ok::<_, ResolvedMoveMismatch>(Some(&from)),
        )
        .unwrap();
        let movement = validated.iter().next().unwrap();
        assert_eq!(movement.from().provider_instance(), Some("source"));
        assert_eq!(movement.to().provider_instance(), Some("source"));

        let wrong_from = crate::state_document::StateRowId::for_test(
            ResolvedResourceId::with_provider_identity("awscc", "s3.Bucket", "another", None),
        );
        assert!(matches!(
            AddressedMoves::resolve(
                &blocks,
                |_| None,
                |_| { Ok::<_, ResolvedMoveMismatch>(Some(&wrong_from)) }
            ),
            Err(ResolvedMoveMismatch::Address { .. })
        ));
        assert!(matches!(
            AddressedMoves::resolve(
                &blocks,
                |_| Some(movement.to().clone()),
                |_| { Ok::<_, ResolvedMoveMismatch>(Some(&wrong_from)) }
            ),
            Err(ResolvedMoveMismatch::Address { .. })
        ));
    }

    #[test]
    fn resolved_move_provider_instance_mismatch_keeps_moved_destination_location() {
        let path = std::path::Path::new("moved.crn");
        let parsed = crate::parser::parse_file(
            concat!(
                "\n",
                "moved {\n",
                "    from = awscc.s3.Bucket 'old'\n",
                "    to = awscc.s3.Bucket 'new'\n",
                "}\n",
            ),
            path,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("parse the moved block with its source file");
        let [StateBlock::Moved { addresses }] = parsed.state_blocks.as_slice() else {
            panic!("expected one moved block");
        };
        let blocks = [StateBlock::Moved {
            addresses: addresses.clone(),
        }];
        let from = crate::state_document::StateRowId::for_test(
            ResolvedResourceId::with_provider_identity(
                "awscc",
                "s3.Bucket",
                "old",
                Some("source".into()),
            ),
        );
        let desired = ResolvedResourceId::with_provider_identity(
            "awscc",
            "s3.Bucket",
            "new",
            Some("destination".into()),
        );
        let Err(mismatch) = AddressedMoves::resolve(
            &blocks,
            |_| Some(desired.clone()),
            |_| Ok::<_, ResolvedMoveMismatch>(Some(&from)),
        ) else {
            panic!("an explicit move cannot change provider instance");
        };
        let ResolvedMoveMismatch::ProviderInstance {
            location: Some(location),
            ..
        } = &mismatch
        else {
            panic!("expected a provider-instance mismatch with the moved block's location");
        };
        assert_eq!(Some(location), addresses.to_location());
        assert_eq!(location.file().path(), path);
        assert_eq!(location.span().start_line(), 4);
        assert_eq!(location.span().start_column(), 10);
        assert_eq!(addresses.to_span(), Some(location.span()));
        let message = mismatch.to_string();
        assert!(
            message.starts_with("moved.crn:4:10: moved block "),
            "{message}"
        );
        assert!(
            message.contains(
                "use `removed` plus `import` instead; the destination provider instance must be able to read the existing object"
            ),
            "{message}"
        );
    }

    fn deferred_for_template() -> crate::parser::DeferredForExpression {
        deferred_for_template_at(Some("main.crn".to_string()), 12)
    }

    fn deferred_for_template_at(
        file: Option<String>,
        line: usize,
    ) -> crate::parser::DeferredForExpression {
        crate::parser::DeferredForExpression::new(
            file,
            line,
            "for (_, opt) in cert.domain_validation_options".to_string(),
            crate::parser::DeferredForTarget::bound(absolute_binding("validation_records"))
                .expect("fixture binding is valid"),
            Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
            crate::parser::ForBinding::Indexed("_".into(), "opt".to_string()),
            Resource::new("route53.Record", "validation_records"),
        )
    }

    fn deferred_for_template_ignoring_comment() -> (
        crate::parser::DeferredForExpression,
        crate::schema::SchemaRegistry,
    ) {
        let mut template = deferred_for_template();
        template.template_attributes_mut().insert(
            "comment".into(),
            Value::Concrete(ConcreteValue::String("managed comment".into()))
                .into_placeholder_type(),
        );
        template.template_directives_mut().ignore_changes =
            vec![crate::resource::ParsedIgnorePath::new(vec![
                crate::resource::ParsedIgnorePathSegment::Attribute("comment".into()),
            ])];
        let mut schemas = crate::schema::SchemaRegistry::new();
        schemas.insert(
            "",
            PatternResourceSchema::new("route53.Record")
                .attribute(
                    crate::schema::PatternAttributeSchema::optional(
                        "comment",
                        crate::schema::PatternAttributeType::string(),
                    )
                    .build(),
                )
                .validate()
                .unwrap(),
        );
        (template, schemas)
    }

    fn deferred_for_producer() -> Resource {
        Resource::with_provider("mock", "test", "cert", None)
            .with_absolute_binding(absolute_binding("cert"))
    }

    fn compiled_deferred_for_template(
        template: crate::parser::DeferredForExpression,
    ) -> DeferredCreatePayload {
        crate::test_support::compiled_loop_with_producers(
            Box::new(template),
            vec![deferred_for_producer()],
        )
    }

    fn deferred_create_effect() -> Effect {
        Effect::DeferredCreate(compiled_deferred_for_template(deferred_for_template()))
    }

    fn deferred_replace_effect() -> Effect {
        let payload = compiled_deferred_for_template(deferred_for_template_at(None, 0));
        Effect::DeferredReplace(Box::new(DeferredReplacePayload::new(
            NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                generation: crate::effect::EffectGeneration::Current,
                previous_attributes: Default::default(),
                id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "route53.Record",
                    "validation_records[0]",
                )),
                identifier: fixture_applied_identifier("old-record-id"),
                directives: Directives::default(),
                binding: Some(absolute_binding("validation_records[0]")),
                dependencies: crate::test_support::persisted([ResolvedResourceId::new(
                    deferred_for_producer().id,
                )])
                .into(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            }])
            .expect("test fixture has one delete"),
            payload.template,
            payload.dependency_template,
        )))
    }

    #[test]
    fn deferred_effect_wire_matches_stored_id_shape_byte_for_byte() {
        #[derive(Serialize)]
        enum StoredEffect {
            DeferredCreate {
                id: ResolvedResourceId,
                template: Box<crate::parser::CompiledDeferredForExpression>,
                dependency_template: Box<crate::resource::DeferredDependencyTemplate>,
            },
            DeferredReplace(Box<StoredDeferredReplacePayload>),
        }

        #[derive(Serialize)]
        struct StoredDeferredReplacePayload {
            deletes: NonEmptyDeletes,
            id: ResolvedResourceId,
            template: Box<crate::parser::CompiledDeferredForExpression>,
            dependency_template: crate::resource::DeferredDependencyTemplate,
        }

        let create_payload = compiled_deferred_for_template(deferred_for_template());
        let create_template = create_payload.template.clone();
        let create_id = ResolvedResourceId::with_provider_identity(
            "",
            "route53.Record",
            "validation_records",
            None,
        );
        let current_create = Effect::DeferredCreate(create_payload.clone());
        let stored_create = StoredEffect::DeferredCreate {
            id: create_id,
            template: create_template,
            dependency_template: Box::new(create_payload.dependency_template),
        };
        assert_eq!(
            serde_json::to_vec(&current_create).expect("serialize current deferred create"),
            serde_json::to_vec(&stored_create).expect("serialize stored deferred create"),
        );

        let Effect::DeferredReplace(current_replace) = deferred_replace_effect() else {
            unreachable!("fixture constructs DeferredReplace")
        };
        let stored_replace =
            StoredEffect::DeferredReplace(Box::new(StoredDeferredReplacePayload {
                deletes: current_replace.deletes.clone(),
                id: ResolvedResourceId::with_provider_identity(
                    "",
                    "route53.Record",
                    "validation_records",
                    None,
                ),
                template: current_replace.template.clone(),
                dependency_template: current_replace.dependency_template.clone(),
            }));
        let current_replace = Effect::DeferredReplace(current_replace);
        assert_eq!(
            serde_json::to_vec(&current_replace).expect("serialize current deferred replace"),
            serde_json::to_vec(&stored_replace).expect("serialize stored deferred replace"),
        );
    }

    fn every_effect_variant() -> Vec<(&'static str, Effect)> {
        use crate::resource::{ConcreteValue, State, Value};
        use crate::wait::predicate::{AttrPath, WaitPredicate};
        use std::time::Duration;

        let rid = ResourceId::with_identity("test", "x");
        vec![
            (
                "Read",
                Effect::Read {
                    resource: ResolvedDataSource::new(
                        DataSource::new("test", "x").with_dependency_phase(()),
                    ),
                },
            ),
            (
                "Create",
                Effect::Create(ResolvedResource::new(
                    Resource::new("test", "x").with_dependency_phase(()),
                )),
            ),
            (
                "ResumeCreate",
                Effect::ResumeCreate {
                    resource: ResolvedResource::new(
                        Resource::new("test", "x").with_dependency_phase(()),
                    ),
                    started_at: "2026-10-30T00:00:00Z".parse().expect("valid timestamp"),
                },
            ),
            (
                "Update",
                Effect::Update {
                    from: Box::new(
                        State::existing(rid.clone(), std::collections::BTreeMap::new())
                            .with_identifier("x-1"),
                    ),
                    identifier: fixture_applied_identifier("x-1"),
                    to: ResolvedResource::new(Resource::new("test", "x").with_dependency_phase(())),
                    changed_attributes: vec![],
                },
            ),
            (
                "Delete",
                Effect::Delete {
                    id: crate::resource::ResolvedResourceId::new(rid.clone()),
                    identifier: fixture_applied_identifier("x-1"),
                    generation: EffectGeneration::Current,
                    directives: Directives::default(),
                    binding: None,
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                },
            ),
            (
                "Import",
                Effect::Import {
                    id: crate::resource::ResolvedResourceId::new(rid.clone()),
                    identifier: Value::Concrete(ConcreteValue::String("x-1".into())),
                },
            ),
            (
                "Remove",
                Effect::Remove {
                    id: crate::resource::ResolvedResourceId::new(rid.clone()),
                },
            ),
            (
                "Move",
                Effect::Move(crate::effect::MoveEdge::for_test(
                    crate::resource::ResolvedResourceId::new(rid.clone()),
                    crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                        "test", "y",
                    )),
                    None,
                )),
            ),
            (
                "ReleaseListKeys",
                Effect::ReleaseListKeys {
                    id: ResolvedResourceId::new(rid.clone()),
                    attribute: "settings".to_string(),
                    key_field: FieldName::declared("key"),
                    keys: ReleasedListKeys::try_new(vec![ReleasedListKey::new(
                        "enabled",
                        crate::resource::ExpandedValue::Concrete(ConcreteValue::String(
                            "true".into(),
                        )),
                    )])
                    .expect("fixture has one release key"),
                },
            ),
            (
                "Wait",
                Effect::Wait {
                    id: ResolvedResourceId::with_identity("__wait", "w"),
                    target_id: fixture_managed_wait_target(rid.clone()),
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
                },
            ),
            ("DeferredCreate", deferred_create_effect()),
            ("DeferredReplace", deferred_replace_effect()),
        ]
    }

    #[test]
    fn every_effect_variant_covers_all_effect_variants() {
        assert_eq!(every_effect_variant().len(), EFFECT_VARIANT_COUNT);
    }

    #[test]
    fn format_import_identifier_recurses_into_nested_interpolation() {
        // Carina#3329 (round-2): if canonicalization or a future
        // resolver pass produces a `Value::Deferred(Interpolation)`
        // *inside* an `Expr` part of the outer interpolation, the
        // helper must stay in its inline-string mode at every level
        // rather than falling back to `format_value_with_key` (which
        // would wrap the nested value as a DSL string literal with
        // surrounding `"…"` quotes and `${…}` syntax).
        use crate::resource::{
            ApplyTimeUnknown, ConcreteValue, DeferredValue, InterpolationPart, Value,
        };
        let inner: crate::resource::ExpandedValue =
            Value::Deferred(DeferredValue::Interpolation(vec![
                InterpolationPart::Expr(Value::Deferred(DeferredValue::Unknown(
                    ApplyTimeUnknown::PendingReRead(crate::resource::PendingReRead::not_found()),
                ))),
                InterpolationPart::Literal("-suffix".into()),
            ]));
        let outer = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("prefix-".into()),
            InterpolationPart::Expr(inner),
            InterpolationPart::Literal("-tail".into()),
        ]));
        let rendered = format_import_identifier(&outer);
        assert_eq!(
            rendered,
            "prefix-(unknown until next refresh: resource was not found during read after apply)-suffix-tail",
            "nested interpolation must render inline with no `${{…}}` wrapping or quoting"
        );
        // Sanity: a bare concrete still renders bare.
        assert_eq!(
            format_import_identifier(&crate::resource::ExpandedValue::Concrete(
                ConcreteValue::String("plain".into())
            )),
            "plain"
        );
    }

    #[test]
    fn resolve_import_identifier_accepts_concrete_string() {
        use crate::resource::{ConcreteValue, DeferredValue, Value};
        let v = Value::Concrete(ConcreteValue::String("vpc-0abc".into()));
        assert_eq!(
            v.knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .map_err(ImportIdentifierError::knowledge_failure)
                .and_then(require_import_value)
                .and_then(|known| resolve_import_identifier(&known))
                .and_then(
                    |known| applied_import_identifier(&known).map_err(|error| match error {
                        ImportDispatchError::Value(error) => error,
                        ImportDispatchError::Empty(error) => ImportIdentifierError {
                            got: error.to_string().into()
                        },
                    })
                )
                .map(|id| id.into_inner())
                .unwrap(),
            "vpc-0abc"
        );
        let secret = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(v),
        ));
        assert_eq!(
            secret
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .map_err(ImportIdentifierError::knowledge_failure)
                .and_then(require_import_value)
                .and_then(|known| resolve_import_identifier(&known))
                .and_then(
                    |known| applied_import_identifier(&known).map_err(|error| match error {
                        ImportDispatchError::Value(error) => error,
                        ImportDispatchError::Empty(error) => ImportIdentifierError {
                            got: error.to_string().into()
                        },
                    })
                )
                .map(|id| id.into_inner())
                .unwrap(),
            "vpc-0abc"
        );
    }

    #[test]
    fn resolve_import_identifier_rejects_deferred_interpolation() {
        // carina#3329: an apply-time `Effect::Import.identifier` carrying
        // an unresolved interpolation must surface a structured error,
        // not be silently shipped to the provider as the
        // partially-substituted literal. Pre-#3329 the field was a
        // `String` so the same shape would land at the provider as
        // `|literal|literal` with no way to detect the dropped
        // interpolation; the helper now gates that path through the
        // `Value` type.
        use crate::resource::{
            ApplyTimeUnknown, ConcreteValue, DeferredValue, InterpolationPart, Value,
        };
        let v = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Expr(Value::Deferred(DeferredValue::Unknown(
                ApplyTimeUnknown::PendingReRead(crate::resource::PendingReRead::not_found()),
            ))),
            InterpolationPart::Literal("|tail".into()),
        ]));
        let err = v
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .map_err(ImportIdentifierError::knowledge_failure)
            .and_then(require_import_value)
            .and_then(|known| resolve_import_identifier(&known))
            .and_then(|known| {
                applied_import_identifier(&known).map_err(|error| match error {
                    ImportDispatchError::Value(error) => error,
                    ImportDispatchError::Empty(error) => ImportIdentifierError {
                        got: error.to_string().into(),
                    },
                })
            })
            .map(|id| id.into_inner())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("did not resolve to a concrete string"),
            "unexpected error message: {err}"
        );
        // Sanity: still passes for a concrete String/EnumIdentifier.
        let s = Value::Concrete(ConcreteValue::enum_identifier("ENUM_X"));
        assert_eq!(
            s.knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .map_err(ImportIdentifierError::knowledge_failure)
                .and_then(require_import_value)
                .and_then(|known| resolve_import_identifier(&known))
                .and_then(
                    |known| applied_import_identifier(&known).map_err(|error| match error {
                        ImportDispatchError::Value(error) => error,
                        ImportDispatchError::Empty(error) => ImportIdentifierError {
                            got: error.to_string().into()
                        },
                    })
                )
                .map(|id| id.into_inner())
                .unwrap(),
            "ENUM_X"
        );
    }

    #[test]
    fn deferred_create_blocking_dependencies_is_upstream_only() {
        let effect = deferred_create_effect();
        assert_eq!(
            effect.blocking_keys(),
            ResolvedDependencies::from_iter([ResolvedResourceId::new(deferred_for_producer().id)]),
        );
    }

    #[test]
    fn deferred_create_blocking_dependencies_include_both_coalesce_operands() {
        let mut template = deferred_for_template();
        template.iterable = Value::Deferred(DeferredValue::Coalesce {
            value: Box::new(Value::root_resource_ref("primary", "items", Vec::new())),
            default: Box::new(Value::root_resource_ref("fallback", "items", Vec::new())),
        });
        let effect = Effect::DeferredCreate(crate::test_support::compiled_loop(Box::new(template)));

        assert_eq!(
            effect.blocking_keys(),
            test_dependencies(&["fallback", "primary"]),
        );
    }

    #[test]
    fn deferred_replace_blocking_dependencies_includes_upstream_and_delete_deps() {
        let template = deferred_for_template_at(None, 0);
        let effect = Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                generation: crate::effect::EffectGeneration::Current,
                previous_attributes: Default::default(),
                id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "route53.Record",
                    "validation_records[0]",
                )),
                identifier: fixture_applied_identifier("old-record-id"),
                directives: Directives::default(),
                binding: Some(absolute_binding("validation_records[0]")),
                dependencies: crate::test_support::persisted([ResolvedResourceId::with_identity(
                    "test", "foo",
                )])
                .into(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            }])
            .expect("fixture has one delete"),
            Box::new(template),
        )));

        assert_eq!(effect.blocking_keys(), test_dependencies(&["cert", "foo"]));
    }

    #[test]
    fn deferred_replace_preflight_preserves_compiled_ignore_changes() {
        let (template, schemas) = deferred_for_template_ignoring_comment();
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedParsedFile {
                resources: vec![deferred_for_producer()],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let (compiled, dependencies) = graph.compile_deferred_for(template, &schemas).unwrap();
        let Effect::DeferredReplace(original) = deferred_replace_effect() else {
            unreachable!()
        };
        let payload =
            DeferredReplacePayload::new(original.deletes.clone(), Box::new(compiled), dependencies);
        let requests = payload.preflight_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target().ignore_changes().iter().len(), 1);
    }

    #[test]
    fn deferred_ignore_changes_require_schemas_and_preserve_wire_bytes() {
        let (template, schemas) = deferred_for_template_ignoring_comment();
        let compiled = template.into_compiled(&schemas).unwrap();
        let template_json = serde_json::to_string(&compiled).unwrap();
        let error =
            serde_json::from_str::<crate::parser::SavedDeferredForExpression>(&template_json)
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("ignore_changes requires schema resolution")
        );
        let unresolved: SchemaUnresolvedDeferredForExpression =
            serde_json::from_str(&template_json).unwrap();
        assert_eq!(serde_json::to_string(&unresolved).unwrap(), template_json);
        let restored = unresolved.resolve_with_schemas(&schemas).unwrap();
        assert_eq!(serde_json::to_string(&restored).unwrap(), template_json);

        let Effect::DeferredReplace(original) = deferred_replace_effect() else {
            unreachable!()
        };
        let dependencies = original.dependency_template().clone();
        for effect in [
            Effect::DeferredCreate(DeferredCreatePayload::new(
                Box::new(compiled.clone()),
                dependencies.clone(),
            )),
            Effect::DeferredReplace(Box::new(DeferredReplacePayload::new(
                original.deletes.clone(),
                Box::new(compiled),
                dependencies,
            ))),
        ] {
            let saved = SavedEffect::from(crate::test_support::snapshot_effect(&effect));
            let json = serde_json::to_string(&saved).unwrap();
            let error = serde_json::from_str::<SavedEffect>(&json).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("ignore_changes requires schema resolution")
            );
            let unresolved: UnresolvedSavedEffect = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&unresolved).unwrap(), json);
            let restored = unresolved.resolve_with_schemas(&schemas).unwrap();
            assert_eq!(serde_json::to_string(&restored).unwrap(), json);
            match restored {
                Effect::DeferredCreate(payload) => assert_eq!(
                    payload
                        .template
                        .template_resource()
                        .as_resource()
                        .resolved_ignore_changes
                        .iter()
                        .len(),
                    1,
                ),
                Effect::DeferredReplace(payload) => assert_eq!(
                    payload.preflight_requests()[0]
                        .target()
                        .ignore_changes()
                        .iter()
                        .len(),
                    1,
                ),
                other => panic!("expected a deferred effect, got {other:?}"),
            }
        }
    }

    #[test]
    fn compile_deferred_for_rejects_unknown_ignore_changes_attribute() {
        let mut template = deferred_for_template();
        template.template_directives_mut().ignore_changes =
            vec![crate::resource::ParsedIgnorePath::new(vec![
                crate::resource::ParsedIgnorePathSegment::Attribute("missing".into()),
            ])];
        let mut schemas = crate::schema::SchemaRegistry::new();
        schemas.insert(
            "",
            PatternResourceSchema::new("route53.Record")
                .validate()
                .unwrap(),
        );
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedParsedFile {
                resources: vec![deferred_for_producer()],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let error = graph.compile_deferred_for(template, &schemas).unwrap_err();
        assert!(matches!(
            error,
            crate::resolved_graph::ExpandedGraphResolutionError::Resource(
                crate::resource::ResolvedResourceError::InvalidIgnoreChanges { .. }
            )
        ));
    }

    #[test]
    fn deferred_replace_preflight_preserves_dependencies_and_references() {
        let mut template = deferred_for_template();
        template.template_attributes_mut().insert(
            "records".to_string(),
            Value::root_resource_ref("cert", "identifier", Vec::new()).into_placeholder_type(),
        );
        let compiled = compiled_deferred_for_template(template);
        let Effect::DeferredReplace(original) = deferred_replace_effect() else {
            panic!("expected a deferred replacement");
        };
        let payload = DeferredReplacePayload::new(
            original.deletes.clone(),
            compiled.template,
            compiled.dependency_template,
        );
        let requests = payload.preflight_requests();
        assert_eq!(requests.len(), 1);
        let target = requests[0].target();
        let producer = ResolvedResourceId::new(deferred_for_producer().id);
        assert_eq!(
            target.referencing_attributes(&producer).collect::<Vec<_>>(),
            [("records", "cert.identifier")]
        );
        assert_eq!(
            target.known_dependency_reads(&producer),
            Some(&BTreeSet::from(["identifier".to_string()]))
        );
        assert_eq!(
            target.state_value_destroy_dependencies(),
            &crate::test_support::persisted_with_kind(
                [producer],
                crate::resource::StateDependencyKind::Value,
            )
        );
    }

    #[test]
    fn deferred_replace_explicit_dependencies_unions_delete_explicit_deps() {
        let template = deferred_for_template_at(None, 0);
        let effect = Effect::DeferredReplace(Box::new(crate::test_support::compiled_replace(
            NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                generation: crate::effect::EffectGeneration::Current,
                previous_attributes: Default::default(),
                id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "route53.Record",
                    "validation_records[0]",
                )),
                identifier: fixture_applied_identifier("old-record-id"),
                directives: Directives::default(),
                binding: Some(absolute_binding("validation_records[0]")),
                dependencies: Default::default(),
                explicit_dependencies: test_dependencies(&["foo"]),
                blocked_by_updates: Default::default(),
            }])
            .expect("fixture has one delete"),
            Box::new(template),
        )));

        assert_eq!(effect.explicit_dependencies(), test_dependencies(&["foo"]));
    }

    #[test]
    fn deferred_create_as_basic_returns_none() {
        let effect = deferred_create_effect();
        let mut plan = crate::plan::Plan::new();
        plan.add(effect);
        let plan = plan.admit(&crate::schema::SchemaRegistry::new()).unwrap();
        let scheduled = plan.schedule(&Default::default());
        assert!(
            crate::executor::scheduler::release_basic_for_test(&scheduled, 0, &Default::default())
                .is_none()
        );
    }

    #[test]
    fn deferred_create_resource_id_returns_synthetic_id() {
        let effect = deferred_create_effect();
        assert_eq!(
            effect.resource_id(),
            &ResourceId::with_identity("route53.Record", "validation_records[?]")
        );
    }

    #[test]
    fn deferred_create_serde_roundtrip() {
        let original = deferred_create_effect();
        let json = serde_json::to_string(&original).expect("serialize");
        let decoded = deserialize_effect(&json);
        match decoded {
            Effect::DeferredCreate(payload) => {
                let template = payload.template;
                assert_eq!(template.file(), Some("main.crn"));
                assert_eq!(template.line(), 12);
                assert_eq!(
                    template.header,
                    "for (_, opt) in cert.domain_validation_options"
                );
                assert_eq!(template.resource_type(), "route53.Record");
                assert_eq!(
                    template.target().bound_binding(),
                    Some("validation_records")
                );
                assert_eq!(
                    template.reference_candidates(),
                    BTreeSet::from(["cert.domain_validation_options".to_string()])
                );
            }
            other => panic!("expected DeferredCreate, got {other:?}"),
        }
    }

    #[test]
    fn review3_4283_changed_deferred_request_cannot_retain_create_first_preview() {
        let Effect::DeferredReplace(mut payload) = deferred_replace_effect() else {
            unreachable!();
        };
        let mut template = deferred_for_template_at(None, 0);
        template.template_directives_mut().create_before_destroy =
            crate::resource::LoopDirective::Resolved(true);
        payload.unadmitted_request_mut().template =
            compiled_deferred_for_template(template).template;
        let mut schemas = crate::schema::SchemaRegistry::new();
        schemas.insert(
            "",
            PatternResourceSchema::new("route53.Record")
                .with_coexisting_replacement()
                .validate()
                .unwrap(),
        );
        schemas.insert(
            "",
            PatternResourceSchema::new("test.Conflicting")
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        payload.preflight(&schemas).unwrap();
        assert_eq!(payload.display_glyph(), "+/-");
        let mut decoded: DeferredReplacePayload<SavedModuleSource> =
            serde_json::from_value(serde_json::to_value(&payload).unwrap()).unwrap();
        assert_eq!(decoded.display_glyph(), "~");
        decoded.preflight(&schemas).unwrap();
        assert_eq!(decoded.display_glyph(), "+/-");

        let mut changed = crate::parser::DeferredForExpression::new(
            None,
            0,
            "for (_, opt) in cert.domain_validation_options".to_owned(),
            crate::parser::DeferredForTarget::bound(absolute_binding("validation_records"))
                .unwrap(),
            Value::root_resource_ref("cert", "domain_validation_options", Vec::new()),
            crate::parser::ForBinding::Indexed("_".into(), "opt".to_owned()),
            Resource::new("test.Conflicting", "validation_records"),
        );
        changed.template_directives_mut().create_before_destroy =
            crate::resource::LoopDirective::Resolved(true);
        let changed = compiled_deferred_for_template(changed);
        // Public requests are read-only; internal edits discard their preview.
        payload.unadmitted_request_mut().template = changed.template;
        assert_eq!(
            payload.display_glyph(),
            "~",
            "a changed request requires fresh admission"
        );
        assert!(payload.preflight(&schemas).is_err());
    }

    #[test]
    fn issue_4418_deferred_child_and_template_reasons_union_across_routes_and_updates() {
        use crate::replacement::{Dependent, Dependents, ReplacementLineage};
        let Effect::DeferredReplace(mut payload) = deferred_replace_effect() else {
            unreachable!()
        };
        let child = payload.deletes[0].id.clone();
        let dependent =
            |identity| Dependent::new(ResolvedResourceId::with_identity("test.Consumer", identity));
        let a = dependent("a");
        let b = dependent("b");
        let c = dependent("c");
        for (id, reason) in [
            (child.clone(), b.clone()),
            (child.clone(), a.clone()),
            (payload.id().clone(), c.clone()),
        ] {
            payload.require_create_first_with_lineage(
                &HashMap::from([(id, std::collections::BTreeSet::from([reason]))]),
                &ReplacementLineage::default(),
            );
        }
        assert_eq!(payload.required_children.len(), 1);
        let mut alias = child.as_inner().clone();
        alias.provider_instance = Some("other-route".into());
        payload
            .required_children
            .push((ResolvedResourceId::new(alias), a.clone().into()));
        let expected = Dependents::try_from_iter([a, b, c]).unwrap();
        assert_eq!(payload.required_by_child(&child), Some(expected.clone()));
        assert_eq!(payload.all_required_by(), Some(expected));
    }

    #[test]
    fn issue_4418_deferred_preflight_is_presence_only_and_wire_rejects_empty_sets() {
        use crate::replacement::{Dependent, ReplacementLineage};
        let Effect::DeferredReplace(mut base) = deferred_replace_effect() else {
            unreachable!()
        };
        let mut authored: crate::resource::AuthoredDirectives<
            crate::resource::AbsoluteBindingAddress,
        > = Default::default();
        authored.create_before_destroy = Some(crate::resource::DirectiveExpr::new(
            crate::resource::Value::<crate::resource::ParserPlaceholder>::Deferred(
                crate::resource::DeferredValue::Placeholder(
                    crate::resource::ParserPlaceholder::Loop(crate::resource::LoopSlot::Value),
                ),
            ),
            crate::resource::DiagnosticSourceSpan::authored("main.crn".into(), 1, 1, 1, 5),
        ));
        let per_element = authored
            .into_loop_template(
                base.template.template_resource_id(),
                crate::resource::ProviderDirectiveSchema::Unavailable,
                None,
            )
            .unwrap()
            .create_before_destroy;
        assert!(matches!(
            per_element,
            crate::resource::LoopDirective::PerElement(_)
        ));
        let mut template = deferred_for_template_at(None, 0);
        template.template_directives_mut().create_before_destroy = per_element;
        base.unadmitted_request_mut().template = compiled_deferred_for_template(template).template;
        let mut unrequired = base.clone();
        assert!(
            unrequired
                .preflight(&crate::schema::SchemaRegistry::new())
                .is_ok(),
            "an unrequired per-element directive waits for materialization"
        );
        let mut one = base.clone();
        let mut many = base;
        let child = one.deletes[0].id.clone();
        let a = Dependent::new(ResolvedResourceId::with_identity("test.Consumer", "a"));
        let b = Dependent::new(ResolvedResourceId::with_identity("test.Consumer", "b"));
        one.require_create_first_with_lineage(
            &HashMap::from([(child.clone(), std::collections::BTreeSet::from([a.clone()]))]),
            &ReplacementLineage::default(),
        );
        many.require_create_first_with_lineage(
            &HashMap::from([(child, std::collections::BTreeSet::from([b, a]))]),
            &ReplacementLineage::default(),
        );
        for coexisting in [true, false] {
            let schema = PatternResourceSchema::new("route53.Record");
            let mut registry = crate::schema::SchemaRegistry::new();
            registry.insert(
                "",
                if coexisting {
                    schema.with_coexisting_replacement()
                } else {
                    schema.with_conflicting_replacement()
                }
                .validate()
                .unwrap(),
            );
            let one_result = one.preflight(&registry);
            let many_result = many.preflight(&registry);
            assert_eq!(one_result.is_ok(), coexisting);
            assert_eq!(one_result, many_result);
            assert_eq!(one.preview, many.preview);
            assert_eq!(one.display_glyph(), many.display_glyph());
        }
        let mut one_wire = serde_json::to_value(&one).unwrap();
        let mut many_wire = serde_json::to_value(&many).unwrap();
        assert_ne!(one_wire, many_wire);
        one_wire
            .as_object_mut()
            .unwrap()
            .remove("required_children");
        many_wire
            .as_object_mut()
            .unwrap()
            .remove("required_children");
        assert_eq!(one_wire, many_wire);
        for field in ["required_by", "required_children"] {
            let mut wire = serde_json::to_value(&many).unwrap();
            if field == "required_by" {
                wire["required_by"] = serde_json::json!([]);
            } else {
                wire["required_children"][0][1] = serde_json::json!([]);
            }
            let error = serde_json::from_value::<DeferredReplacePayload<SavedModuleSource>>(wire)
                .unwrap_err();
            assert!(
                error.to_string().contains("empty ordered set"),
                "{field}: {error}"
            );
        }
    }

    #[test]
    fn review3_4283_deferred_requirements_invalidate_preview() {
        let Effect::DeferredReplace(mut payload) = deferred_replace_effect() else {
            unreachable!();
        };
        assert_eq!(payload.display_glyph(), "-/+");
        payload.require_create_first_with_lineage(
            &HashMap::from([(
                payload.deletes[0].id.clone(),
                std::collections::BTreeSet::from([crate::replacement::Dependent::new(
                    ResolvedResourceId::with_identity("test.Consumer", "dependent"),
                )]),
            )]),
            &crate::replacement::ReplacementLineage::default(),
        );
        assert_eq!(payload.display_glyph(), "~");
        let mut schemas = crate::schema::SchemaRegistry::new();
        schemas.insert(
            "",
            PatternResourceSchema::new("route53.Record")
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        assert!(payload.preflight(&schemas).is_err());
        assert_eq!(payload.display_glyph(), "~");
    }

    #[test]
    fn deferred_replace_serde_roundtrip() {
        let original = deferred_replace_effect();
        let json = serde_json::to_string(&original).expect("serialize");
        let decoded = deserialize_effect(&json);
        let mut expected = SavedEffect::from(crate::test_support::snapshot_effect(&original));
        let Effect::DeferredReplace(payload) = &mut expected else {
            panic!("expected a deferred replacement");
        };
        let producer = ResolvedResourceId::new(deferred_for_producer().id);
        let dependencies = ResolvedDependencies::from_iter([producer.clone()]);
        // Saved plans store addresses only; issue #4820 tracks carrying kinds.
        payload.dependency_template = crate::resource::DeferredDependencyTemplate::from_graph(
            dependencies.clone(),
            Default::default(),
            crate::test_support::persisted_with_kind(
                [producer],
                crate::resource::StateDependencyKind::NotRecorded,
            ),
            Default::default(),
            crate::resource::ResolvedDependencyReads::unknown_for(&dependencies),
        );
        crate::assert_differ_eq!(decoded, expected);
    }

    #[test]
    fn deferred_ignore_changes_error_reports_materialized_template_address() {
        use crate::resource::{ParsedIgnorePath, ParsedIgnorePathSegment};

        let mut wire = serde_json::to_value(deferred_create_effect()).expect("serialize");
        wire["DeferredCreate"]["template"]["template_resource"]["directives"]["ignore_changes"] =
            serde_json::to_value(vec![ParsedIgnorePath::new(vec![
                ParsedIgnorePathSegment::Attribute("missing".to_string()),
            ])])
            .unwrap();

        let json = serde_json::to_string(&wire).expect("serialize");
        let saved = serde_json::from_str::<UnresolvedSavedEffect>(&json)
            .expect("deserialize unresolved saved effect");
        let mut schemas = crate::schema::SchemaRegistry::new();
        schemas.insert(
            "route53",
            PatternResourceSchema::new("Record")
                .validate()
                .expect("valid test schema"),
        );

        let error = saved
            .resolve_with_schemas(&schemas)
            .expect_err("ignore_changes path is absent from the schema");
        assert!(
            error
                .to_string()
                .contains("route53.Record.validation_records[?]"),
            "unexpected error: {error}",
        );
    }

    #[test]
    fn delete_generation_serde_roundtrip_preserves_deposed_generation() {
        let original = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "s3.Bucket",
                "old-bucket",
            )),
            identifier: fixture_applied_identifier("old-bucket"),
            generation: EffectGeneration::Deposed(DeposedKey::new_unique()),
            directives: Directives::default(),
            binding: Some(absolute_binding("bucket")),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };

        let json = serde_json::to_string(&original).expect("serialize");
        assert!(json.contains("\"generation\""), "got: {json}");
        let decoded = deserialize_effect(&json);

        crate::assert_differ_eq!(decoded, original);
    }

    #[test]
    fn delete_generation_defaults_to_current_for_pre_field_saved_plans() {
        let legacy = serde_json::json!({
            "Delete": {
                "id": {"provider": "aws", "resource_type": "s3.Bucket", "name": "b"},
                "identifier": "x",
                "directives": {},
                "binding": null,
                "dependencies": [],
                "explicit_dependencies": [],
                "blocked_by_updates": [],
            }
        });

        let effect = deserialize_effect_value(legacy);
        match effect {
            Effect::Delete { generation, .. } => {
                assert_eq!(generation, EffectGeneration::Current);
            }
            other => panic!("expected Delete, got {other:?}"),
        }
    }

    #[test]
    fn is_scheduler_meta_only_true_for_deferred_variants() {
        for (label, effect) in every_effect_variant() {
            assert_eq!(
                effect.is_scheduler_meta(),
                matches!(label, "DeferredCreate" | "DeferredReplace"),
                "{label} scheduler-meta classification mismatch",
            );
        }
    }

    #[test]
    fn is_state_operation_includes_state_only_variants() {
        for (label, effect) in every_effect_variant() {
            assert_eq!(
                effect.is_state_operation(),
                matches!(
                    label,
                    "Remove" | "Move" | "ReleaseListKeys" | "DeferredReplace"
                ),
                "{label} state-operation classification mismatch",
            );
        }
    }

    #[test]
    fn requires_apply_time_wait_value_includes_import_without_remote_mutation() {
        for (label, effect) in every_effect_variant() {
            assert_eq!(
                effect.requires_apply_time_wait_value(),
                matches!(
                    label,
                    "Create"
                        | "ResumeCreate"
                        | "Update"
                        | "Delete"
                        | "Import"
                        | "DeferredCreate"
                        | "DeferredReplace"
                ),
                "{label} wait-target classification mismatch",
            );
            assert_eq!(
                effect.can_change_remote_attributes(),
                effect.requires_apply_time_wait_value() && label != "Import",
                "{label} remote-mutation classification mismatch",
            );
        }
    }

    #[test]
    fn read_is_not_mutating() {
        let resource: DataSource = DataSource::new("test", "example");
        let effect = Effect::Read {
            resource: ResolvedDataSource::new(resource.with_dependency_phase(())),
        };
        assert!(!effect.is_mutating());
    }

    #[test]
    fn release_list_keys_saved_effect_round_trips() {
        let effect = every_effect_variant()
            .into_iter()
            .find_map(|(label, effect)| (label == "ReleaseListKeys").then_some(effect))
            .expect("release fixture");
        let json = serde_json::to_string(&SavedEffect::from(crate::test_support::snapshot_effect(
            &effect,
        )))
        .expect("serialize release effect");
        let decoded = deserialize_effect(&json);
        crate::assert_differ_eq!(
            decoded,
            SavedEffect::from(crate::test_support::snapshot_effect(&effect))
        );
        let Effect::ReleaseListKeys {
            attribute,
            key_field,
            keys,
            ..
        } = decoded
        else {
            panic!("expected release effect")
        };
        assert_eq!(attribute, "settings");
        assert_eq!(key_field.as_str(), "key");
        assert_eq!(keys[0].key(), "enabled");
    }

    #[test]
    fn create_is_mutating() {
        let resource: Resource = Resource::new("s3.Bucket", "my-bucket");
        let effect = Effect::Create(ResolvedResource::new(resource.into_value_snapshot()));
        assert!(effect.is_mutating());
    }

    #[test]
    fn resource_id_returns_correct_id() {
        let resource: DataSource = DataSource::new("s3.Bucket", "my-bucket");
        let effect = Effect::Read {
            resource: ResolvedDataSource::new(resource.clone().with_dependency_phase(())),
        };
        assert_eq!(effect.resource_id(), &resource.id);
    }

    #[test]
    fn resource_returns_some_for_create() {
        let resource: Resource = Resource::new("s3.Bucket", "my-bucket");
        let effect = Effect::Create(ResolvedResource::new(
            resource.clone().with_dependency_phase(()),
        ));
        assert_eq!(effect.as_resource_ref().unwrap().id(), &resource.id);
    }

    #[test]
    fn resource_returns_none_for_delete() {
        let effect: Effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity("test", "a")),
            identifier: fixture_applied_identifier("id-123"),
            generation: EffectGeneration::Current,
            directives: Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        assert!(effect.as_resource_ref().is_none());
    }

    #[test]
    fn binding_address_returns_binding() {
        let resource: Resource =
            Resource::new("test", "my_binding").with_root_binding("my_binding");
        let effect = Effect::Create(ResolvedResource::new(resource.into_value_snapshot()));
        assert_eq!(
            effect.binding_address().as_deref(),
            Some(&absolute_binding("my_binding"))
        );
    }

    #[test]
    fn binding_address_returns_none_without_binding() {
        use crate::resource::{ConcreteValue, Value};
        let resource: Resource = Resource::new("test", "no_binding").with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("test".into())),
        );
        let effect = Effect::Create(ResolvedResource::new(resource.into_value_snapshot()));
        assert_eq!(effect.binding_address(), None);
    }

    #[test]
    fn effect_serde_round_trip() {
        use crate::resource::{ConcreteValue, Value};
        use std::collections::HashMap;

        let effects: Vec<Effect> = vec![
            Effect::Create(ResolvedResource::new(
                Resource::new("s3.Bucket", "my-bucket").with_dependency_phase(()),
            )),
            Effect::Read {
                resource: ResolvedDataSource::new(
                    DataSource::new("s3.Bucket", "existing").with_dependency_phase(()),
                ),
            },
            Effect::Update {
                from: Box::new(
                    State::existing(
                        ResourceId::with_identity("s3.Bucket", "my-bucket"),
                        HashMap::from([(
                            "versioning".to_string(),
                            Value::Concrete(ConcreteValue::String("Disabled".into())),
                        )]),
                    )
                    .with_identifier("my-bucket"),
                ),
                identifier: fixture_applied_identifier("my-bucket"),
                to: ResolvedResource::new(
                    Resource::new("s3.Bucket", "my-bucket")
                        .with_attribute(
                            "versioning",
                            Value::Concrete(ConcreteValue::String("Enabled".into())),
                        )
                        .with_dependency_phase(()),
                ),
                changed_attributes: vec!["versioning".to_string()],
            },
            Effect::Delete {
                id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "s3.Bucket",
                    "old-bucket",
                )),
                identifier: fixture_applied_identifier("old-bucket"),
                generation: EffectGeneration::Current,
                directives: Directives::default(),
                binding: None,
                dependencies: Default::default(),
                explicit_dependencies: Default::default(),
                blocked_by_updates: Default::default(),
            },
        ];

        for effect in effects {
            let json = serde_json::to_string(&effect).unwrap();
            let deserialized = deserialize_effect(&json);
            crate::assert_differ_eq!(
                SavedEffect::from(crate::test_support::snapshot_effect(&effect)),
                deserialized,
                "Round-trip failed for {:?}",
                effect
            );
        }
    }

    #[test]
    fn changed_create_only_constructor_rejects_empty() {
        assert!(ChangedCreateOnly::new(Vec::new()).is_none());
        assert_eq!(
            &ChangedCreateOnly::new(vec!["cidr_block".to_string()]).unwrap()[..],
            ["cidr_block".to_string()]
        );
    }

    #[test]
    fn changed_create_only_push_preserves_non_empty() {
        let mut changed = ChangedCreateOnly::new(vec!["cidr_block".to_string()]).unwrap();
        changed.push("vpc_id".to_string());
        assert_eq!(
            &changed[..],
            ["cidr_block".to_string(), "vpc_id".to_string()]
        );
    }

    #[test]
    fn explicit_dependencies_are_carried_by_resolved_resource() {
        let bucket: Resource = Resource::new("s3.Bucket", "b");
        let create = Effect::Create(ResolvedResource::from_resolved_parts(
            bucket.into_value_snapshot(),
            Default::default(),
            test_dependencies(&["role", "kms"]),
        ));
        let got = create.explicit_dependencies();
        assert!(
            got.contains(&test_id("role")) && got.contains(&test_id("kms")),
            "got {got:?}"
        );
    }

    #[test]
    fn explicit_dependencies_for_delete_uses_stored_set() {
        let effect: Effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "s3.Bucket",
                "b",
            )),
            identifier: fixture_applied_identifier("x"),
            generation: EffectGeneration::Current,
            directives: Directives::default(),
            binding: Some(absolute_binding("bucket")),
            dependencies: crate::test_support::persisted([test_id("role"), test_id("kms")]).into(),
            explicit_dependencies: test_dependencies(&["role"]),
            blocked_by_updates: Default::default(),
        };
        let got = effect.explicit_dependencies();
        assert!(got.contains(&test_id("role")));
        assert!(
            !got.contains(&test_id("kms")),
            "kms is value-ref-only; got {:?}",
            got
        );
    }

    #[test]
    fn explicit_dependencies_empty_for_state_only_effects() {
        let imp: Effect = Effect::Import {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "s3.Bucket",
                "b",
            )),
            identifier: crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
                "x".into(),
            )),
        };
        let rem = Effect::Remove {
            id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "s3.Bucket",
                "b",
            )),
        };
        let mov = Effect::Move(crate::effect::MoveEdge::for_test(
            crate::resource::ResolvedResourceId::new(ResourceId::with_identity("s3.Bucket", "old")),
            crate::resource::ResolvedResourceId::new(ResourceId::with_identity("s3.Bucket", "new")),
            None,
        ));
        for e in [imp, rem, mov] {
            assert!(
                e.explicit_dependencies().is_empty(),
                "expected empty for state-only, got {:?}",
                e.explicit_dependencies()
            );
        }
    }

    #[test]
    fn delete_without_optional_typed_dependency_metadata_deserialises_to_empty() {
        // Saved plans may omit `explicit_dependencies` and
        // `blocked_by_updates`. `#[serde(default)]` must populate both while
        // the dependency values that are present remain complete addresses.
        let legacy = serde_json::json!({
            "Delete": {
                "id": {"provider": "aws", "resource_type": "s3.Bucket", "name": "b"},
                "identifier": "x",
                "directives": {},
                "binding": null,
                "dependencies": [
                    {"provider": "aws", "resource_type": "iam.Role", "name": "role"}
                ],
            }
        });
        let effect = deserialize_effect_value(legacy);
        if let Effect::Delete {
            explicit_dependencies,
            blocked_by_updates,
            ..
        } = &effect
        {
            assert!(explicit_dependencies.is_empty());
            assert!(blocked_by_updates.is_empty());
        } else {
            panic!("expected Delete, got {:?}", effect);
        }
    }

    #[test]
    fn wait_variant_constructs() {
        use crate::wait::predicate::{AttrPath, WaitPredicate};
        use std::time::Duration;

        let _: Effect = Effect::Wait {
            id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: fixture_managed_wait_target(ResourceId::with_identity(
                "acm.Certificate",
                "cert",
            )),
            until: WaitPredicate::equals(
                AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ISSUED'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "cert.status == aws.acm.Certificate.Status.Issued".to_string(),
            timeout: Duration::from_secs(75 * 60),
            interval: Duration::from_secs(5),
            explicit_dependencies: Default::default(),
        };
    }

    #[test]
    fn wait_binding_name_returns_wait_binding() {
        use crate::wait::predicate::{AttrPath, WaitPredicate};
        use std::time::Duration;

        let e: Effect = Effect::Wait {
            id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: fixture_managed_wait_target(ResourceId::with_identity(
                "acm.Certificate",
                "cert",
            )),
            until: WaitPredicate::equals(
                AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ISSUED'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "cert.status == aws.acm.Certificate.Status.Issued".to_string(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(5),
            explicit_dependencies: Default::default(),
        };
        assert_eq!(
            e.binding_address().as_deref(),
            Some(&absolute_binding("cert_issued"))
        );
    }

    #[test]
    fn wait_is_not_mutating() {
        use crate::wait::predicate::{AttrPath, WaitPredicate};
        use std::time::Duration;

        let e: Effect = Effect::Wait {
            id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: fixture_managed_wait_target(ResourceId::with_identity(
                "acm.Certificate",
                "cert",
            )),
            until: WaitPredicate::equals(
                AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ISSUED'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "cert.status == ISSUED".to_string(),
            timeout: Duration::from_secs(60),
            interval: Duration::from_secs(5),
            explicit_dependencies: Default::default(),
        };
        assert!(!e.is_mutating());
        assert_eq!(e.kind(), "wait");
    }

    #[test]
    fn wait_serde_round_trip() {
        use crate::resource::{ResolvedResource, Resource};
        use crate::wait::ManagedWaitTarget;
        use crate::wait::predicate::{AttrPath, WaitPredicate};
        use std::time::Duration;

        let target = ResolvedResource::new(
            Resource::new("acm.Certificate", "cert").with_dependency_phase(()),
        );
        let original = Effect::Wait {
            id: ResolvedResourceId::with_identity("__wait", "cert_issued"),
            target_id: ManagedWaitTarget::new(&target),
            until: WaitPredicate::equals(
                AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ISSUED'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "cert.status == aws.acm.Certificate.Status.Issued".to_string(),
            timeout: Duration::from_secs(4500),
            interval: Duration::from_secs(5),
            explicit_dependencies: Default::default(),
        };
        let json = serde_json::to_string(&original).expect("serialize");
        // Duration must round-trip as plain integer seconds (matches the
        // project's "no { secs, nanos }" rule from #2824).
        assert!(
            json.contains("\"timeout\":4500"),
            "expected `\"timeout\":4500` in JSON, got: {}",
            json
        );
        assert!(json.contains("\"identity\":\"cert_issued\""), "got: {json}");
        assert!(!json.contains("target_schema_kind"), "got: {json}");
        assert!(json.contains("\"target_id\":"), "got: {json}");
        let wire: serde_json::Value = serde_json::from_str(&json).expect("decode JSON value");
        assert_eq!(
            wire["Wait"]["target_id"],
            serde_json::to_value(target.resolved_id()).expect("serialize resolved target id"),
            "ManagedWaitTarget must be transparent on the wire"
        );
        let decoded = deserialize_effect(&json);
        crate::assert_differ_eq!(decoded, original);
    }

    /// Scheduled `as_basic()` must return `Some` for the three variants the
    /// basic executor handles, and `None` for every other variant.
    /// This is the carina#3164 type-level contract: filters used to
    /// be caller-side, and a missed filter (Move slipping into the
    /// basic executor) panicked apply.
    #[test]
    fn as_basic_narrows_to_create_update_and_delete_only() {
        use crate::resource::State as ResState;

        use crate::replacement::ScheduledBasicEffect;
        let schedule = |effect| {
            let mut plan = crate::plan::Plan::new();
            plan.add(effect);
            let plan = plan.admit(&crate::schema::SchemaRegistry::new()).unwrap();
            crate::executor::scheduler::release_basic_for_test(
                &plan.schedule(&Default::default()),
                0,
                &Default::default(),
            )
        };
        let rid = ResourceId::with_identity("test", "x");

        // Basic variants must narrow.
        let create: Effect = Effect::Create(ResolvedResource::new(
            Resource::new("test", "x").into_value_snapshot(),
        ));
        assert!(matches!(
            schedule(create),
            Some(ScheduledBasicEffect::Create { .. })
        ));

        let update: Effect = Effect::Update {
            from: Box::new(ResState::existing(rid.clone(), BTreeMap::new()).with_identifier("x-1")),
            identifier: fixture_applied_identifier("x-1"),
            to: ResolvedResource::new(Resource::new("test", "x").with_dependency_phase(())),
            changed_attributes: vec![],
        };
        assert!(matches!(
            schedule(update),
            Some(ScheduledBasicEffect::Update { .. })
        ));

        let delete: Effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(rid.clone()),
            identifier: fixture_applied_identifier("x-1"),
            generation: EffectGeneration::Current,
            directives: Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        assert!(matches!(
            schedule(delete),
            Some(ScheduledBasicEffect::Delete { .. })
        ));

        // Non-basic variants must not. If a new variant is added and
        // someone forgets to extend `as_basic`, the exhaustive match
        // inside `as_basic` is what catches it at compile time; this
        // test catches misclassification of an existing variant.
        let read: Effect = Effect::Read {
            resource: ResolvedDataSource::new(
                DataSource::new("test", "x").with_dependency_phase(()),
            ),
        };
        let import = Effect::Import {
            id: crate::resource::ResolvedResourceId::new(rid.clone()),
            identifier: crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
                "x-1".into(),
            )),
        };
        let remove = Effect::Remove {
            id: crate::resource::ResolvedResourceId::new(rid.clone()),
        };
        let mov = Effect::Move(crate::effect::MoveEdge::for_test(
            crate::resource::ResolvedResourceId::new(rid.clone()),
            crate::resource::ResolvedResourceId::new(ResourceId::with_identity("test", "y")),
            None,
        ));
        let wait = Effect::Wait {
            id: ResolvedResourceId::with_identity("__wait", "w"),
            target_id: fixture_managed_wait_target(rid.clone()),
            until: WaitPredicate::equals(
                crate::wait::predicate::AttrPath::single("status"),
                serde_json::from_value::<crate::wait::WaitRhs>(
                    serde_json::json!({"String": "'ready'"}),
                )
                .unwrap(),
            )
            .unwrap(),
            until_surface: "status == 'ready'".to_string(),
            timeout: std::time::Duration::from_secs(60),
            interval: std::time::Duration::from_secs(1),
            explicit_dependencies: Default::default(),
        };
        for (label, e) in [
            ("Read", read),
            ("Import", import),
            ("Remove", remove),
            ("Move", mov),
            ("Wait", wait),
        ] {
            assert!(
                schedule(e).is_none(),
                "{label} must not narrow to ScheduledBasicEffect"
            );
        }
    }
}
