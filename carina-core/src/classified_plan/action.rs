//! An action projection with no completed-read variant and no raw-effect escape hatch.

use crate::effect::{Effect, EffectGeneration, EffectResourceRef};
use crate::provider::AppliedIdentifier;
use crate::resource::{
    AbsoluteBindingAddress, Directives, LoopElementOrigin, ModuleSource, NoPlaceholder,
    PlanValueKind, ResolvedDataSource, ResolvedDependencies, ResolvedResource, ResolvedResourceId,
    ResourceId, ResourceIdentity, StateDestroyDependencies, Value,
};

/// Evidence that this query remains pending after final planning. A raw read
/// cannot be cast into an action by a new display consumer.
///
/// ```compile_fail,E0308
/// use carina_core::{classified_plan::PlanAction, resource::ResolvedDataSource};
/// fn pending(resource: ResolvedDataSource) -> PlanAction {
///     PlanAction::DeferredRead { resource }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct DeferredRead<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    source: ResolvedDataSource<S, V>,
}

impl<S, V: PlanValueKind> DeferredRead<S, V> {
    pub(super) fn new(source: ResolvedDataSource<S, V>) -> Self {
        Self { source }
    }
}

impl<S, V: PlanValueKind> std::ops::Deref for DeferredRead<S, V> {
    type Target = ResolvedDataSource<S, V>;
    fn deref(&self) -> &Self::Target {
        &self.source
    }
}

/// Actions still pending after planning. Only the owner can admit them to a display.
/// A read in this view always means a read deferred until apply.
#[derive(Debug, Clone)]
pub enum PlanAction<S = ModuleSource, V: PlanValueKind = NoPlaceholder> {
    DeferredRead {
        resource: DeferredRead<S, V>,
    },
    Create(ResolvedResource<S, V>),
    ResumeCreate {
        resource: ResolvedResource<S, V>,
        started_at: crate::provider::Timestamp,
    },
    Update {
        from: Box<crate::resource::SnapshotState>,
        identifier: AppliedIdentifier,
        to: ResolvedResource<S, V>,
        changed_attributes: Vec<String>,
    },
    Delete {
        id: ResolvedResourceId,
        identifier: AppliedIdentifier,
        generation: EffectGeneration,
        directives: Directives,
        binding: Option<AbsoluteBindingAddress>,
        dependencies: StateDestroyDependencies,
        explicit_dependencies: ResolvedDependencies,
        blocked_by_updates: ResolvedDependencies,
    },
    Import {
        id: ResolvedResourceId,
        identifier: Value<V>,
    },
    Remove {
        id: ResolvedResourceId,
    },
    Move {
        from: ResolvedResourceId,
        to: ResolvedResourceId,
        origin: Option<LoopElementOrigin>,
    },
    ReleaseListKeys {
        id: ResolvedResourceId,
        attribute: String,
        key_field: crate::schema::FieldName,
        keys: crate::effect::ReleasedListKeys,
    },
    Wait {
        id: ResolvedResourceId,
        target_id: crate::wait::ManagedWaitTarget,
        until: crate::wait::predicate::WaitPredicate,
        until_surface: String,
        timeout: std::time::Duration,
        interval: std::time::Duration,
        explicit_dependencies: ResolvedDependencies,
    },
    DeferredCreate(crate::effect::DeferredCreatePayload<S, V>),
    DeferredReplace(Box<crate::effect::DeferredReplacePayload<S, V>>),
}

pub(super) enum Projection<S, V: PlanValueKind> {
    Read(Box<ResolvedDataSource<S, V>>),
    Action(Box<PlanAction<S, V>>),
}

impl<S, V: PlanValueKind> PlanAction<S, V> {
    pub(super) fn project(effect: Effect<S, V>) -> Projection<S, V> {
        let action = match effect {
            Effect::Read { resource } => return Projection::Read(Box::new(resource)),
            Effect::Create(payload) => Self::Create(payload),
            Effect::ResumeCreate {
                resource,
                started_at,
            } => Self::ResumeCreate {
                resource,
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
                to,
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
                dependencies: dependencies.into_state(),
                explicit_dependencies,
                blocked_by_updates,
            },
            Effect::Import { id, identifier } => Self::Import { id, identifier },
            Effect::Remove { id } => Self::Remove { id },
            Effect::Move { from, to, origin } => Self::Move { from, to, origin },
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
            Effect::DeferredCreate(payload) => Self::DeferredCreate(payload),
            Effect::DeferredReplace(payload) => Self::DeferredReplace(payload),
        };
        Projection::Action(Box::new(action))
    }
    pub fn resource_id(&self) -> &ResourceId {
        match self {
            Self::DeferredRead { resource } => &resource.id,
            Self::Create(payload) => &payload.id,
            Self::ResumeCreate {
                resource,
                started_at: _started_at,
            } => &resource.id,
            Self::Update {
                from: _from,
                identifier: _identifier,
                to,
                changed_attributes: _changed_attributes,
            } => &to.id,
            Self::Delete {
                id,
                identifier: _identifier,
                generation: _generation,
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            } => id,
            Self::Import {
                id,
                identifier: _identifier,
            } => id,
            Self::Remove { id } => id,
            Self::Move {
                from: _from,
                to,
                origin: _origin,
            } => to,
            Self::ReleaseListKeys {
                id,
                attribute: _attribute,
                key_field: _key_field,
                keys: _keys,
            } => id,
            Self::Wait {
                id: _id,
                target_id,
                until: _until,
                until_surface: _until_surface,
                timeout: _timeout,
                interval: _interval,
                explicit_dependencies: _explicit_dependencies,
            } => target_id.id(),
            Self::DeferredCreate(payload) => payload.id(),
            Self::DeferredReplace(payload) => payload.id(),
        }
    }
    pub fn scheduler_id(&self) -> ResolvedResourceId {
        match self {
            Self::DeferredRead { resource } => ResolvedResourceId::new(resource.id.clone()),
            Self::Create(payload) => payload.resolved_id(),
            Self::ResumeCreate {
                resource,
                started_at: _started_at,
            } => resource.resolved_id(),
            Self::Update {
                from: _from,
                identifier: _identifier,
                to,
                changed_attributes: _changed_attributes,
            } => to.resolved_id(),
            Self::Delete {
                id,
                identifier: _identifier,
                generation: _generation,
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            } => id.clone(),
            Self::Import {
                id,
                identifier: _identifier,
            } => id.clone(),
            Self::Remove { id } => id.clone(),
            Self::Move {
                from: _from,
                to,
                origin: _origin,
            } => to.clone(),
            Self::ReleaseListKeys {
                id,
                attribute: _attribute,
                key_field: _key_field,
                keys: _keys,
            } => id.clone(),
            Self::Wait {
                id,
                target_id: _target_id,
                until: _until,
                until_surface: _until_surface,
                timeout: _timeout,
                interval: _interval,
                explicit_dependencies: _explicit_dependencies,
            } => id.clone(),
            Self::DeferredCreate(payload) => payload.id().clone(),
            Self::DeferredReplace(payload) => payload.id().clone(),
        }
    }
    pub fn as_resource_ref(&self) -> Option<EffectResourceRef<'_, S, V>> {
        match self {
            Self::DeferredRead { resource } => {
                Some(crate::parser::ResourceRef::DataSource(resource))
            }
            Self::Create(payload) => Some(crate::parser::ResourceRef::Resource(payload)),
            Self::ResumeCreate {
                resource,
                started_at: _started_at,
            } => Some(crate::parser::ResourceRef::Resource(resource)),
            Self::Update {
                from: _from,
                identifier: _identifier,
                to,
                changed_attributes: _changed_attributes,
            } => Some(crate::parser::ResourceRef::Resource(to)),
            Self::Delete {
                id: _id,
                identifier: _identifier,
                generation: _generation,
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            } => None,
            Self::Import {
                id: _id,
                identifier: _identifier,
            } => None,
            Self::Remove { id: _id } => None,
            Self::Move {
                from: _from,
                to: _to,
                origin: _origin,
            } => None,
            Self::ReleaseListKeys {
                id: _id,
                attribute: _attribute,
                key_field: _key_field,
                keys: _keys,
            } => None,
            Self::Wait {
                id: _id,
                target_id: _target_id,
                until: _until,
                until_surface: _until_surface,
                timeout: _timeout,
                interval: _interval,
                explicit_dependencies: _explicit_dependencies,
            } => None,
            Self::DeferredCreate(_payload) => None,
            Self::DeferredReplace(_payload) => None,
        }
    }
    pub fn loop_origin(&self) -> Option<&LoopElementOrigin> {
        match self {
            Self::DeferredRead {
                resource: _resource,
            } => None,
            Self::Create(payload) => payload.loop_provenance.display_origin(),
            Self::ResumeCreate {
                resource,
                started_at: _started_at,
            } => resource.loop_provenance.display_origin(),
            Self::Update {
                from: _from,
                identifier: _identifier,
                to,
                changed_attributes: _changed_attributes,
            } => to.loop_provenance.display_origin(),
            Self::Delete {
                id: _id,
                identifier: _identifier,
                generation: _generation,
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            } => None,
            Self::Import {
                id: _id,
                identifier: _identifier,
            } => None,
            Self::Remove { id: _id } => None,
            Self::Move {
                from: _from,
                to: _to,
                origin,
            } => origin.as_ref(),
            Self::ReleaseListKeys {
                id: _id,
                attribute: _attribute,
                key_field: _key_field,
                keys: _keys,
            } => None,
            Self::Wait {
                id: _id,
                target_id: _target_id,
                until: _until,
                until_surface: _until_surface,
                timeout: _timeout,
                interval: _interval,
                explicit_dependencies: _explicit_dependencies,
            } => None,
            Self::DeferredCreate(_payload) => None,
            Self::DeferredReplace(_payload) => None,
        }
    }
    pub fn binding_address(&self) -> Option<std::borrow::Cow<'_, AbsoluteBindingAddress>> {
        match self {
            Self::DeferredRead { resource } => {
                resource.binding.as_ref().map(std::borrow::Cow::Borrowed)
            }
            Self::Create(payload) => payload.binding.as_ref().map(std::borrow::Cow::Borrowed),
            Self::ResumeCreate {
                resource,
                started_at: _started_at,
            } => resource.binding.as_ref().map(std::borrow::Cow::Borrowed),
            Self::Update {
                from: _from,
                identifier: _identifier,
                to,
                changed_attributes: _changed_attributes,
            } => to.binding.as_ref().map(std::borrow::Cow::Borrowed),
            Self::Delete {
                id: _id,
                identifier: _identifier,
                generation: _generation,
                directives: _directives,
                binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            } => binding.as_ref().map(std::borrow::Cow::Borrowed),
            Self::Import {
                id: _id,
                identifier: _identifier,
            } => None,
            Self::Remove { id: _id } => None,
            Self::Move {
                from: _from,
                to: _to,
                origin: _origin,
            } => None,
            Self::ReleaseListKeys {
                id: _id,
                attribute: _attribute,
                key_field: _key_field,
                keys: _keys,
            } => None,
            Self::Wait {
                id,
                target_id: _target_id,
                until: _until,
                until_surface: _until_surface,
                timeout: _timeout,
                interval: _interval,
                explicit_dependencies: _explicit_dependencies,
            } => Some(std::borrow::Cow::Owned(id.binding_address())),
            Self::DeferredCreate(_payload) => None,
            Self::DeferredReplace(payload) => payload
                .template
                .target()
                .bound_binding_address()
                .map(std::borrow::Cow::Borrowed),
        }
    }
    pub fn display_glyph(&self) -> &'static str {
        match self {
            Self::DeferredRead {
                resource: _resource,
            } => "<=",
            Self::Create(_payload) => "+",
            Self::ResumeCreate {
                resource: _resource,
                started_at: _started_at,
            } => "↻",
            Self::Update {
                from: _from,
                identifier: _identifier,
                to: _to,
                changed_attributes: _changed_attributes,
            } => "~",
            Self::Delete {
                id: _id,
                identifier: _identifier,
                generation: _generation,
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            } => "-",
            Self::Import {
                id: _id,
                identifier: _identifier,
            } => "<-",
            Self::Remove { id: _id } => "~",
            Self::Move {
                from: _from,
                to: _to,
                origin: _origin,
            } => "->",
            Self::ReleaseListKeys {
                id: _id,
                attribute: _attribute,
                key_field: _key_field,
                keys: _keys,
            } => "!",
            Self::Wait {
                id: _id,
                target_id: _target_id,
                until: _until,
                until_surface: _until_surface,
                timeout: _timeout,
                interval: _interval,
                explicit_dependencies: _explicit_dependencies,
            } => ">",
            Self::DeferredCreate(_payload) => "+",
            Self::DeferredReplace(payload) => payload.display_glyph(),
        }
    }
    pub fn kind(&self) -> &'static str {
        match self {
            Self::DeferredRead {
                resource: _resource,
            } => "read",
            Self::Create(_payload) => "create",
            Self::ResumeCreate {
                resource: _resource,
                started_at: _started_at,
            } => "resume_create",
            Self::Update {
                from: _from,
                identifier: _identifier,
                to: _to,
                changed_attributes: _changed_attributes,
            } => "update",
            Self::Delete {
                id: _id,
                identifier: _identifier,
                generation: _generation,
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            } => "delete",
            Self::Import {
                id: _id,
                identifier: _identifier,
            } => "import",
            Self::Remove { id: _id } => "remove",
            Self::Move {
                from: _from,
                to: _to,
                origin: _origin,
            } => "move",
            Self::ReleaseListKeys {
                id: _id,
                attribute: _attribute,
                key_field: _key_field,
                keys: _keys,
            } => "release_list_keys",
            Self::Wait {
                id: _id,
                target_id: _target_id,
                until: _until,
                until_surface: _until_surface,
                timeout: _timeout,
                interval: _interval,
                explicit_dependencies: _explicit_dependencies,
            } => "wait",
            Self::DeferredCreate(_payload) => "deferred_create",
            Self::DeferredReplace(_payload) => "deferred_replace",
        }
    }
    pub fn identity(&self) -> ResourceIdentity {
        self.scheduler_id().identity().clone()
    }
}

impl PlanAction {
    pub fn replace_display_glyph(create_before_destroy: bool) -> &'static str {
        Effect::<ModuleSource>::replace_display_glyph(create_before_destroy)
    }
}

impl<S: Clone, V: PlanValueKind> PlanAction<S, V> {
    /// Private adapter for existing core detail/dependency algorithms. It is
    /// never available to a display consumer outside this crate.
    pub(crate) fn to_effect(&self) -> Effect<S, V> {
        match self.clone() {
            Self::DeferredRead { resource } => Effect::Read {
                resource: resource.source,
            },
            Self::Create(payload) => Effect::Create(payload),
            Self::ResumeCreate {
                resource,
                started_at,
            } => Effect::ResumeCreate {
                resource,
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
                to,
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
                dependencies: dependencies.into(),
                explicit_dependencies,
                blocked_by_updates,
            },
            Self::Import { id, identifier } => Effect::Import { id, identifier },
            Self::Remove { id } => Effect::Remove { id },
            Self::Move { from, to, origin } => Effect::Move { from, to, origin },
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
            Self::DeferredCreate(payload) => Effect::DeferredCreate(payload),
            Self::DeferredReplace(payload) => Effect::DeferredReplace(payload),
        }
    }
}
