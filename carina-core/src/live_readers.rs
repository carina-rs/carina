//! Run-local evidence for values retained by live readers. Never persisted.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{
    effect::{
        DeferredReplaceDelete, DeletedInstanceKey, Effect, EffectGeneration,
        deps::UnresolvedResource,
    },
    plan::{CreateBeforeDestroyError, Plan, PlanError, PlanErrorKind},
    planning_state::{PlanningCurrentKind, PlanningStateRows},
    provider::{LiftedSavedAttrs, NestedWriteOnlyRecord},
    resource::{
        AbsoluteBindingAddress, ConcreteValue, DeferredValue, ResolvedIgnoreChanges,
        ResolvedResource, ResolvedResourceId, ResourceId, SnapshotState, SnapshotValue,
        StateDestroyDependencies, Value, ValueKind, decompose_binding_address,
    },
    schema::{
        EffectiveType, LeafPath, LeafPathSegment, SchemaKind, SchemaRegistry, ShapeWalkBudget,
        UniqueNameSpec, ValidatedResourceSchema,
    },
};

/// Run-local evidence of persisted readers and available observations.
/// Values have no public accessor, Debug implementation or serialization path.
///
/// ```compile_fail,E0451
/// use carina_core::live_readers::LiveReaders;
/// let forged = LiveReaders {
///     desired: Default::default(), readers: Vec::new(),
/// };
/// ```
pub struct LiveReaders {
    desired: BTreeSet<ResolvedResourceId>,
    bindings: HashMap<AbsoluteBindingAddress, ResolvedResourceId>,
    readers: Vec<Reader>,
    deposed: Vec<DeferredReplaceDelete>,
}

struct Reader {
    id: ResolvedResourceId,
    recorded_dependencies: StateDestroyDependencies,
    configured_dependencies: BTreeSet<ResolvedResourceId>,
    unfinished: bool,
    ignored: ResolvedIgnoreChanges,
    observation: ReaderObservation,
    authored: Option<ReaderSource>,
}

impl Reader {
    fn may_use(&self, target: &ResolvedResourceId) -> bool {
        // An unfinished create was sent with the values described by its recorded edges.
        self.recorded_dependencies
            .iter()
            .any(|dependency| address(dependency) == *target)
            || (!self.unfinished && self.configured_dependencies.contains(target))
    }
}

struct ReaderSource {
    attributes: Option<indexmap::IndexMap<String, Value>>,
    protected_ignored_paths: BTreeSet<String>,
    explicit_dependencies: BTreeSet<ResolvedResourceId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleasedReaderAdvice {
    pub reader: ResolvedResourceId,
    pub ignored_paths: Vec<String>,
}

enum ReaderObservation {
    Present(RowLeaves),
    Gone,
    NotRead,
}

struct RowLeaf {
    leaf: StringLeaf,
    write_only: bool,
    desired_equal: bool,
    desired_dependencies: BTreeSet<ResolvedResourceId>,
}

/// Readable row leaves plus the last accepted write-only leaves. Never persisted.
#[derive(Default)]
pub struct RowLeaves(Vec<RowLeaf>);

impl RowLeaves {
    pub fn new<S>(
        attributes: &BTreeMap<String, SnapshotValue>,
        nested: &NestedWriteOnlyRecord,
        schema: Option<&ValidatedResourceSchema>,
        desired: &ResolvedResource<S>,
    ) -> Self {
        let mut leaves = attributes
            .iter()
            .flat_map(|(key, value)| {
                string_leaves(
                    key,
                    value,
                    schema
                        .and_then(|schema| schema.effective_attribute(key))
                        .map(|attribute| attribute.value_type()),
                )
            })
            .collect::<Vec<_>>();
        // Read accepted leaves directly: a partial list cannot be grafted when
        // earlier elements are absent, but its saved paths are still known.
        for (attribute, accepted) in nested.iter() {
            for (path, value) in accepted {
                let Some(value) = value.decode() else {
                    continue;
                };
                let mut ty = schema
                    .and_then(|schema| schema.effective_attribute(attribute))
                    .map(|attribute| attribute.value_type());
                for segment in path.segments() {
                    ty = ty.and_then(|ty| match segment {
                        LeafPathSegment::ListIndex(_) => {
                            container_child(&ty, Container::List, &mut ShapeWalkBudget::new(64))
                        }
                        LeafPathSegment::MapKey(_) => {
                            container_child(&ty, Container::Map, &mut ShapeWalkBudget::new(64))
                        }
                        LeafPathSegment::StructField(field) => ty
                            .find_field_with_budget(field, &mut ShapeWalkBudget::new(64))
                            .map(|field| field.value_type()),
                    });
                }
                for mut leaf in string_leaves(attribute, &value, ty) {
                    leaf.path = LeafPath::from_segments(
                        path.segments().iter().chain(leaf.path.segments()).cloned(),
                    );
                    leaves.push(leaf);
                }
            }
        }
        Self(
            leaves
                .into_iter()
                .map(|leaf| RowLeaf {
                    desired_equal: desired
                        .attributes
                        .get(&leaf.attribute)
                        .and_then(|value| plain_string_at(value, leaf.path.segments()))
                        == Some(leaf.value.as_str()),
                    write_only: leaf_is_write_only(schema, &leaf),
                    desired_dependencies: BTreeSet::new(),
                    leaf,
                })
                .collect(),
        )
    }

    fn recorded(
        attributes: &BTreeMap<String, SnapshotValue>,
        schema: Option<&ValidatedResourceSchema>,
    ) -> Self {
        Self(
            attributes
                .iter()
                .flat_map(|(key, value)| {
                    string_leaves(
                        key,
                        value,
                        schema
                            .and_then(|schema| schema.effective_attribute(key))
                            .map(|attribute| attribute.value_type()),
                    )
                })
                .map(|leaf| RowLeaf {
                    write_only: leaf_is_write_only(schema, &leaf),
                    leaf,
                    desired_equal: false,
                    desired_dependencies: BTreeSet::new(),
                })
                .collect(),
        )
    }

    /// Decide uses for both removal admission and row retention. `None` checks
    /// every leaf after a resumed create; otherwise only ignored paths matter.
    /// Planning supplies desired provenance and all deleted/replaced addresses.
    /// Retention checks a non-desired edge against known desired values.
    pub fn retained_paths(
        &self,
        ignored: Option<&ResolvedIgnoreChanges>,
        deleted: &BTreeSet<ResolvedResourceId>,
        generations: &[IdentifyingStrings],
    ) -> Vec<LiveReaderPath> {
        let mut paths = BTreeMap::<String, bool>::new();
        for value in &self.0 {
            if value.desired_equal && value.desired_dependencies.is_disjoint(deleted) {
                continue;
            }
            let leaf = &value.leaf;
            if !generations
                .iter()
                .any(|producer| producer.matches(&leaf.value))
            {
                continue;
            }
            if let Some(ignored) = ignored {
                for path in ignored.iter().filter(|path| {
                    leaf.attribute == path.attribute()
                        && leaf.path.segments().starts_with(path.leaf().segments())
                }) {
                    *paths.entry(path.authored().to_string()).or_default() |=
                        path.is_write_only() || value.write_only;
                }
            } else {
                paths.insert(leaf.attribute.clone(), value.write_only);
            }
        }
        paths
            .into_iter()
            .map(|(path, write_only)| LiveReaderPath { path, write_only })
            .collect()
    }
}

struct StringLeaf {
    attribute: String,
    path: LeafPath,
    value: String,
    populated: bool,
}

/// Diagnostic addresses and retained paths.
/// The observed and producer strings used for matching never enter this data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveReader {
    pub resource_id: ResolvedResourceId,
    pub usage: LiveReaderUsage,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemovedResourceUse {
    pub removed: ResolvedResourceId,
    pub old: bool,
    pub deferred_for: bool,
    pub readers: Vec<LiveReader>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveReaderUsage {
    UnfinishedCreate,
    Ignored {
        paths: Vec<LiveReaderPath>,
    },
    KeptObject {
        paths: Vec<LiveReaderPath>,
        because: Box<LiveReader>,
    },
}

/// Run-local notices contain addresses and paths, never observed values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptObject {
    pub resource_id: ResolvedResourceId,
    pub readers: Vec<LiveReader>,
    pub disposition: KeptObjectDisposition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptObjectDisposition {
    Kept,
    Forgotten,
}

#[derive(Clone, Copy)]
pub(crate) enum UsedObjectCheck {
    Build,
    SavedReplay,
}

#[derive(Default)]
pub(crate) struct UsedObjects {
    objects: Vec<(DeletedInstanceKey, KeptObject, StateDestroyDependencies)>,
    advice_excluded: BTreeSet<ResolvedResourceId>,
}

impl UsedObjects {
    #[cfg(test)]
    pub(crate) fn from_test_objects(
        objects: Vec<(DeletedInstanceKey, KeptObject, StateDestroyDependencies)>,
    ) -> Self {
        Self {
            objects,
            ..Self::default()
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&DeletedInstanceKey, &KeptObject)> {
        self.objects.iter().map(|(key, notice, _)| (key, notice))
    }

    /// Notices carry projected IDs; recorded edges keep their instances and kinds.
    pub(crate) fn iter_with_dependencies(
        &self,
    ) -> impl Iterator<Item = (&DeletedInstanceKey, &KeptObject, &StateDestroyDependencies)> {
        self.objects
            .iter()
            .map(|(key, notice, dependencies)| (key, notice, dependencies))
    }

    pub(crate) fn retains<S, P: crate::resource::PlanValueKind>(
        &self,
        effect: &Effect<S, P>,
    ) -> bool {
        !matches!(effect, Effect::Delete { .. } if effect.deleted_resource_attribute_keys().iter()
            .any(|key| self.objects.iter().any(|(used, _, _)| used == key)))
    }

    pub(crate) fn notices(self) -> Vec<KeptObject> {
        self.objects
            .into_iter()
            .map(|(_, notice, _)| notice)
            .collect()
    }
}

impl LiveReader {
    pub fn reason(&self) -> String {
        let id = &self.resource_id;
        match &self.usage {
            LiveReaderUsage::UnfinishedCreate => {
                format!("the create of `{id}` is unfinished and may still use it")
            }
            LiveReaderUsage::Ignored { paths } => format!(
                "`{id}` still uses it through {} (in ignore_changes)",
                display_paths(paths),
            ),
            LiveReaderUsage::KeptObject { paths, because } => format!(
                "the old object of `{id}`, which is kept because {}, still uses it through {}",
                because.reason(),
                display_paths(paths),
            ),
        }
    }
}

fn display_paths(paths: &[LiveReaderPath]) -> String {
    paths
        .iter()
        .map(|path| format!("{:?}", path.path))
        .collect::<Vec<_>>()
        .join(", ")
}

impl KeptObject {
    pub(crate) fn reason(&self) -> String {
        self.readers
            .iter()
            .map(LiveReader::reason)
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn notice(&self) -> String {
        let reason = self.reason();
        match self.disposition {
            KeptObjectDisposition::Kept => format!(
                "# {}: the old object is kept, because {reason}. It is deleted once nothing uses it.",
                self.resource_id,
            ),
            KeptObjectDisposition::Forgotten => format!(
                "# {}: the old object is removed from state without deleting it, because {reason}.",
                self.resource_id,
            ),
        }
    }

    pub(crate) fn conflict(&self, cause: &CreateBeforeDestroyError) -> String {
        let reason = self.reason();
        let mut message = match cause {
            CreateBeforeDestroyError::UnchangedUniqueName(_) => format!(
                "cannot be created with the same name while the old object exists; it is kept because {reason}."
            ),
            CreateBeforeDestroyError::ReplacementCannotCoexist(_) => format!(
                "cannot be created while the old object exists: objects of this type cannot exist at the same time; it is kept because {reason}."
            ),
            CreateBeforeDestroyError::SchemaNotRegistered(error) => {
                format!("cannot be created: {error}; the old object is kept because {reason}.")
            }
        };
        let mut unfinished = false;
        let mut ignored = false;
        let mut kept = BTreeSet::new();
        for reader in &self.readers {
            match &reader.usage {
                LiveReaderUsage::Ignored { .. } => ignored = true,
                LiveReaderUsage::KeptObject { .. } => {
                    kept.insert(&reader.resource_id);
                }
                LiveReaderUsage::UnfinishedCreate => {}
            }
            let mut reader = reader;
            while let LiveReaderUsage::KeptObject { because, .. } = &reader.usage {
                reader = because;
            }
            unfinished |= matches!(reader.usage, LiveReaderUsage::UnfinishedCreate);
        }
        if ignored && matches!(cause, CreateBeforeDestroyError::UnchangedUniqueName(_)) {
            message.push_str(" Give the new definition another name or `name_prefix`.");
        }
        if ignored {
            match cause {
                CreateBeforeDestroyError::UnchangedUniqueName(_) => {
                    message.push_str(" To keep the name, first")
                }
                CreateBeforeDestroyError::ReplacementCannotCoexist(_)
                | CreateBeforeDestroyError::SchemaNotRegistered(_) => message.push_str(" First"),
            }
            message.push_str(&format!(
                " set the path to a value that does not come from `{}`, take it out of `ignore_changes`, and apply; then replace the resource.",
                self.resource_id,
            ));
        }
        for reader in kept {
            let advice = match (cause, ignored) {
                (CreateBeforeDestroyError::UnchangedUniqueName(_), true) => {
                    format!(" The old object of `{reader}` must be deleted first too.")
                }
                (CreateBeforeDestroyError::UnchangedUniqueName(_), false) => format!(
                    " Give the new definition another name or `name_prefix`, or replace it after the old object of `{reader}` is deleted."
                ),
                _ => format!(" Replace it after the old object of `{reader}` is deleted."),
            };
            message.push_str(&advice);
        }
        if unfinished {
            message
                .push_str(" Restore the previous definition and apply to finish the create first.");
        }
        message
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiveReaderPath {
    pub path: String,
    pub write_only: bool,
}

impl LiveReaders {
    /// Explicit evidence for a plan with no persisted resource rows.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn without_persisted_rows() -> Self {
        Self {
            desired: BTreeSet::new(),
            bindings: HashMap::new(),
            readers: Vec::new(),
            deposed: Vec::new(),
        }
    }

    /// Join authoritative rows to desired addresses through this plan's moves.
    /// Present observations are keyed by desired address.
    /// Confirmed missing readers come from completed reads, keyed by source
    /// address; this constructor projects them through the same moves as rows.
    /// An absent snapshot alone is not evidence of a read. Saved
    /// attributes, keyed by persisted address, supply the last accepted
    /// write-only values.
    /// On replay they must come from the state rows read under the lock.
    /// Authored sources retain pre-resolution expressions;
    /// where expansion lost a leaf's provenance, desired dependencies apply.
    #[allow(clippy::too_many_arguments)]
    pub fn new<'a, S>(
        rows: &PlanningStateRows,
        observations: impl IntoIterator<Item = (&'a ResourceId, &'a SnapshotState)>,
        confirmed_missing: impl IntoIterator<Item = &'a ResourceId>,
        desired: &[ResolvedResource<S>],
        authored: &[UnresolvedResource<S>],
        saved: &LiftedSavedAttrs,
        schemas: &SchemaRegistry,
        plan: &Plan<S>,
    ) -> Self {
        let project = |id: &ResolvedResourceId| projected_address(id, plan);
        let observed = observations
            .into_iter()
            .map(|(id, state)| (id.clone(), state))
            .collect::<HashMap<_, _>>();
        let confirmed_missing = confirmed_missing
            .into_iter()
            .map(|id| project(&ResolvedResourceId::new(id.clone())))
            .collect::<BTreeSet<_>>();
        let bindings = desired
            .iter()
            .filter_map(|resource| {
                Some((resource.binding.clone()?, address(&resource.resolved_id())))
            })
            .collect::<HashMap<_, _>>();
        let mut readers = Vec::new();
        for row in rows.iter() {
            let id = project(row.resolved_id());
            let Some(resource) = desired
                .iter()
                .find(|resource| address(&resource.resolved_id()) == id)
            else {
                continue;
            };
            let authored = authored.iter().find(|source| {
                address(&ResolvedResourceId::new(source.as_resource().id.clone())) == id
            });
            let unfinished = match row.current_kind() {
                PlanningCurrentKind::CreateInFlight => true,
                PlanningCurrentKind::Applied => false,
                PlanningCurrentKind::None
                | PlanningCurrentKind::MissingIdentifier
                | PlanningCurrentKind::CreateOutcomeUnknown => continue,
            };
            let schema = schemas
                .get(
                    &resource.id.provider,
                    &resource.id.resource_type,
                    SchemaKind::Resource,
                )
                .map(|schema| schema.schema());
            let saved_id = row.resolved_id().as_inner();
            let mut reader = Reader {
                id: resource.resolved_id(),
                recorded_dependencies: projected_dependencies(row.dependency_bindings(), plan),
                configured_dependencies: resource
                    .value_dependencies()
                    .iter()
                    .chain(resource.state_value_destroy_dependencies().iter())
                    .map(address)
                    .collect(),
                unfinished,
                ignored: resource.ignore_changes().clone(),
                observation: if !unfinished && confirmed_missing.contains(&id) {
                    ReaderObservation::Gone
                } else {
                    ReaderObservation::NotRead
                },
                authored: authored.map(|source| {
                    let source = source.as_resource();
                    ReaderSource {
                        attributes: (source.loop_provenance.is_empty()
                            && source.module_source.is_none()
                            && schema.is_some()
                            && source.binding.as_ref().is_none_or(|binding| {
                                decompose_binding_address(binding.as_str()).is_some_and(|address| {
                                    address.candidate_ancestors().next().is_none()
                                })
                            }))
                        .then(|| source.attributes.clone()),
                        protected_ignored_paths: resource
                            .ignore_changes()
                            .iter()
                            .filter(|path| {
                                let Some(value) = saved
                                    .get(saved_id)
                                    .and_then(|attributes| attributes.get(path.attribute()))
                                else {
                                    return false;
                                };
                                let segments = path.leaf().segments();
                                (0..=segments.len()).any(|len| {
                                    value_at(value, &segments[..len]).is_some_and(|value| {
                                        (len == segments.len()
                                            || matches!(value, Value::Deferred(_)))
                                            && crate::value::contains_redacted_secret(value)
                                    })
                                })
                            })
                            .map(|path| path.authored().to_string())
                            .collect(),
                        explicit_dependencies: resource
                            .explicit_dependencies()
                            .iter()
                            .map(address)
                            .collect(),
                    }
                }),
            };
            if !unfinished
                && let Some(state) = observed.get(&resource.id).filter(|state| state.exists)
            {
                let mut attributes = state
                    .attributes
                    .iter()
                    .filter_map(|(key, value)| {
                        if schema
                            .and_then(|schema| schema.effective_attribute(key))
                            .is_some_and(|attribute| attribute.is_write_only())
                        {
                            None
                        } else {
                            Some((
                                key.clone(),
                                schema.map_or_else(
                                    || value.clone(),
                                    |schema| schema.as_schema().strip_write_only_leaves(key, value),
                                ),
                            ))
                        }
                    })
                    .collect::<BTreeMap<_, _>>();
                // Top-level write-only values live in saved attributes; nested
                // leaves have their own accepted-value record, just as in diff.
                if let (Some(schema), Some(saved_attributes)) = (schema, saved.get(saved_id)) {
                    for attribute in schema
                        .effective_attributes()
                        .filter(|attribute| attribute.is_write_only())
                    {
                        if let Some(value) = saved_attributes.get(attribute.name()) {
                            attributes.insert(attribute.name().into(), value.clone());
                        }
                    }
                }
                let mut leaves = RowLeaves::new(
                    &attributes,
                    saved.nested_write_only(saved_id),
                    schema,
                    resource,
                );
                for value in &mut leaves.0 {
                    value.desired_dependencies =
                        desired_dependencies(resource, authored, &value.leaf, &bindings);
                }
                reader.observation = ReaderObservation::Present(leaves);
            }
            readers.push(reader);
        }
        readers.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            desired: desired
                .iter()
                .map(|resource| address(&resource.resolved_id()))
                .collect(),
            bindings,
            readers,
            deposed: crate::planning_state::classify_deposed_generations(rows, &[]).deletes,
        }
    }

    /// Find only deletes reachable from live readers, including retained objects.
    pub(crate) fn decide<S>(
        &self,
        plan: &Plan<S>,
        schemas: &SchemaRegistry,
        check: UsedObjectCheck,
    ) -> Result<UsedObjects, Vec<PlanError>> {
        let mut deleted = BTreeSet::new();
        let mut kept = UsedObjects::default();
        for effect in plan.effects() {
            if !matches!(
                effect,
                Effect::Update { .. }
                    | Effect::Read { .. }
                    | Effect::Wait { .. }
                    | Effect::Move(_)
                    | Effect::ReleaseListKeys { .. }
            ) {
                kept.advice_excluded.insert(address(&effect.scheduler_id()));
            }
            for edge in effect.move_authorities() {
                let from = address(&ResolvedResourceId::new(edge.from().clone()));
                let to = address(&ResolvedResourceId::new(edge.to().clone()));
                if from != to {
                    kept.advice_excluded.insert(to);
                }
            }
            for operation in effect.deferred_child_ops() {
                if let crate::effect::DeferredChildOp::Import { id, .. } = operation {
                    kept.advice_excluded.insert(address(id));
                }
            }
            match effect {
                Effect::Delete {
                    id,
                    generation: EffectGeneration::Current,
                    ..
                } => {
                    deleted.insert(address(id));
                }
                Effect::DeferredReplace(payload) => {
                    kept.advice_excluded
                        .extend(payload.deletes.iter().map(|old| address(&old.id)));
                    deleted.extend(
                        payload
                            .deletes
                            .iter()
                            .filter(|old| old.generation.is_current())
                            .map(|old| address(&old.id)),
                    );
                }
                _ => {}
            }
        }
        struct Object {
            key: DeletedInstanceKey,
            id: ResolvedResourceId,
            target: ResolvedResourceId,
            strings: IdentifyingStrings,
            leaves: RowLeaves,
            dependencies: StateDestroyDependencies,
            forgotten: bool,
            deferred_for: bool,
        }
        let mut candidates = Vec::new();
        let mut missing = Vec::new();
        for effect in plan.effects() {
            if let Effect::DeferredReplace(payload) = effect {
                candidates.extend(
                    payload
                        .deletes
                        .iter()
                        .cloned()
                        .map(|old| (old, false, true)),
                );
                continue;
            }
            let Effect::Delete {
                id,
                identifier,
                generation,
                ..
            } = effect
            else {
                continue;
            };
            let key = DeletedInstanceKey::new(
                id.as_inner().clone(),
                generation.clone(),
                identifier.as_str(),
            );
            let Some(attributes) = plan.previous_delete_attributes(&key) else {
                missing.push(key);
                continue;
            };
            candidates.push((
                effect
                    .to_delete_payload(|_| attributes)
                    .expect("delete endpoint"),
                false,
                false,
            ));
        }
        // #4996 already separates generations with a current owner. Only
        // ownerless forgets need the later live-use check on saved replay.
        candidates.extend(
            self.deposed
                .iter()
                .filter(|old| {
                    plan.abandoned_deposed_generations().any(|(id, key)| {
                        id == &old.id && old.generation == EffectGeneration::Deposed(key.clone())
                    })
                })
                .cloned()
                .map(|old| (old, true, false)),
        );
        let mut objects = Vec::<Object>::new();
        for (old, forgotten, deferred_for) in candidates {
            let key = old.instance_key();
            if objects.iter().any(|object| object.key == key) {
                continue;
            }
            let schema = schemas
                .get(
                    &old.id.provider,
                    &old.id.resource_type,
                    SchemaKind::Resource,
                )
                .map(|schema| schema.schema());
            // Current deletes already have the desired address. Deposed
            // generations still have the source address of a moved row.
            let id = if old.generation.is_current() {
                old.id.clone()
            } else {
                projected_id(&old.id, plan)
            };
            let target = address(&id);
            let current = if old.generation.is_current() {
                self.readers
                    .iter()
                    .find(|reader| address(&reader.id) == target)
            } else {
                None
            };
            // Recorded value edges exclude scheduling-only depends_on edges.
            let recorded = self
                .deposed
                .iter()
                .find(|recorded| recorded.instance_key() == key);
            let dependencies = current.map_or_else(
                || {
                    let dependencies = recorded.map_or(&old.dependencies, |old| &old.dependencies);
                    let mut recorded_dependencies = dependencies.clone().into_state();
                    recorded_dependencies.retain(|edge| {
                        recorded.is_some()
                            || !old.explicit_dependencies.contains(edge)
                            || dependencies.kind(edge)
                                == Some(crate::resource::StateDependencyKind::Value)
                    });
                    projected_dependencies(&recorded_dependencies, plan)
                },
                |reader| reader.recorded_dependencies.clone(),
            );
            objects.push(Object {
                key,
                id,
                target,
                strings: IdentifyingStrings::from_attributes(
                    old.identifier.as_str(),
                    &old.previous_attributes,
                    schema,
                ),
                leaves: RowLeaves::recorded(&old.previous_attributes, schema),
                dependencies,
                forgotten,
                deferred_for,
            });
        }
        let mut uses = HashMap::<DeletedInstanceKey, Vec<LiveReader>>::new();
        for object in &objects {
            for reader in self.readers.iter().filter(|reader| {
                address(&reader.id) != object.target
                    && !deleted.contains(&address(&reader.id))
                    && reader.may_use(&object.target)
                    && (reader.unfinished || !reader.ignored.is_empty())
            }) {
                let usage = if reader.unfinished {
                    LiveReaderUsage::UnfinishedCreate
                } else {
                    let paths = match &reader.observation {
                        ReaderObservation::Present(leaves) => leaves.retained_paths(
                            Some(&reader.ignored),
                            &deleted,
                            std::slice::from_ref(&object.strings),
                        ),
                        ReaderObservation::Gone => continue,
                        ReaderObservation::NotRead => reader
                            .ignored
                            .iter()
                            .map(|path| LiveReaderPath {
                                path: path.authored().to_string(),
                                write_only: path.is_write_only(),
                            })
                            .collect(),
                    };
                    if paths.is_empty() {
                        continue;
                    }
                    LiveReaderUsage::Ignored { paths }
                };
                uses.entry(object.key.clone())
                    .or_default()
                    .push(LiveReader {
                        resource_id: reader.id.clone(),
                        usage,
                    });
            }
        }
        // The first reason is a finite root proof. Adding other users never
        // changes it, so rooted cycles can be reported without recursive growth.
        loop {
            let mut added = Vec::new();
            for object in &objects {
                for user in &objects {
                    let Some(reasons) = uses.get(&user.key) else {
                        continue;
                    };
                    if user.key == object.key
                        || !user
                            .dependencies
                            .iter()
                            .any(|dependency| address(dependency) == object.target)
                    {
                        continue;
                    }
                    let paths = user.leaves.retained_paths(
                        None,
                        &deleted,
                        std::slice::from_ref(&object.strings),
                    );
                    if paths.is_empty() {
                        continue;
                    }
                    let reader = LiveReader {
                        resource_id: user.id.clone(),
                        usage: LiveReaderUsage::KeptObject {
                            paths,
                            because: Box::new(reasons[0].clone()),
                        },
                    };
                    if !uses
                        .get(&object.key)
                        .is_some_and(|readers| readers.contains(&reader))
                    {
                        added.push((object.key.clone(), reader));
                    }
                }
            }
            if added.is_empty() {
                break;
            }
            for (key, reader) in added {
                let readers = uses.entry(key).or_default();
                if !readers.contains(&reader) {
                    readers.push(reader);
                }
            }
        }
        let mut errors = Vec::new();
        for key in missing {
            let id = ResolvedResourceId::new(key.id().clone());
            let id = if key.generation().is_current() {
                id
            } else {
                projected_id(&id, plan)
            };
            let target = address(&id);
            let live = self.readers.iter().any(|reader| {
                !deleted.contains(&address(&reader.id))
                    && !matches!(reader.observation, ReaderObservation::Gone)
                    && reader.may_use(&target)
                    && (reader.unfinished || !reader.ignored.is_empty())
            });
            if live
                || objects.iter().any(|user| {
                    uses.contains_key(&user.key)
                        && user
                            .dependencies
                            .iter()
                            .any(|dependency| address(dependency) == target)
                })
            {
                errors.push(PlanError::new(
                    id.as_inner().clone(),
                    PlanErrorKind::MissingDeleteSnapshot,
                ));
            }
        }
        for object in objects {
            let removed = plan.effects().iter().any(
                |effect| matches!(effect, Effect::Remove { id } if address(id) == object.target),
            );
            let Some(readers) = uses.remove(&object.key) else {
                if object.forgotten {
                    errors.push(PlanError::new(
                        object.id.as_inner().clone(),
                        PlanErrorKind::ForgottenObjectNoLongerUsed,
                    ));
                }
                continue;
            };
            let notice = KeptObject {
                resource_id: object.id.clone(),
                readers,
                disposition: if removed {
                    KeptObjectDisposition::Forgotten
                } else {
                    KeptObjectDisposition::Kept
                },
            };
            let kind = if object.forgotten && !removed {
                Some(PlanErrorKind::ForgottenObjectNoLongerUsed)
            } else if !removed && (object.deferred_for || !self.desired.contains(&object.target)) {
                Some(PlanErrorKind::RemovedResourceStillUsed(
                    RemovedResourceUse {
                        removed: object.id.clone(),
                        old: !object.key.generation().is_current(),
                        deferred_for: object.deferred_for,
                        readers: notice.readers,
                    },
                ))
            } else if !object.forgotten && matches!(check, UsedObjectCheck::SavedReplay) {
                Some(PlanErrorKind::SavedObjectStillUsed(notice))
            } else {
                kept.objects.push((object.key, notice, object.dependencies));
                None
            };
            if let Some(kind) = kind {
                errors.push(PlanError::new(object.id.as_inner().clone(), kind));
            }
        }
        if errors.is_empty() {
            Ok(kept)
        } else {
            Err(errors)
        }
    }

    pub(crate) fn add_released_reader_advice(&self, error: &mut PlanError, kept: &UsedObjects) {
        let PlanErrorKind::CreateBeforeDestroyRequiredByDependent { dependents, cause } =
            &mut error.kind
        else {
            return;
        };
        if !matches!(
            cause,
            CreateBeforeDestroyError::UnchangedUniqueName(_)
                | CreateBeforeDestroyError::ReplacementCannotCoexist(_)
        ) {
            return;
        }
        let replaced = address(&ResolvedResourceId::new(error.resource_id.clone()));
        let is_replaced =
            |root: &AbsoluteBindingAddress| self.bindings.get(root) == Some(&replaced);
        let advice = dependents
            .iter()
            .map(|dependent| {
                let reader = self
                    .readers
                    .iter()
                    .find(|reader| address(&reader.id) == address(dependent.resource_id()))?;
                let ReaderObservation::Present(leaves) = &reader.observation else {
                    return None;
                };
                let source = reader.authored.as_ref()?;
                let attributes = source.attributes.as_ref()?;
                let mut remaining = attributes.clone();
                if kept.advice_excluded.contains(&address(&reader.id))
                    || source.explicit_dependencies.contains(&replaced)
                {
                    return None;
                }
                let mut paths = BTreeSet::new();
                for path in reader.ignored.iter() {
                    let Some(value) = attributes
                        .get(path.attribute())
                        .and_then(|value| value_at(value, path.leaf().segments()))
                    else {
                        continue;
                    };
                    let roots = value.root_bindings();
                    if !roots.iter().any(is_replaced) {
                        continue;
                    }
                    if path.is_write_only()
                        || crate::value::contains_secret(value)
                        || source
                            .protected_ignored_paths
                            .contains(&path.authored().to_string())
                        || !roots.iter().all(is_replaced)
                    {
                        return None;
                    }
                    for observed in leaves.0.iter().filter(|observed| {
                        observed.leaf.attribute == path.attribute()
                            && observed
                                .leaf
                                .path
                                .segments()
                                .starts_with(path.leaf().segments())
                    }) {
                        let leaf = &observed.leaf;
                        let value =
                            value_at(attributes.get(&leaf.attribute)?, leaf.path.segments())?;
                        if !value.root_bindings().iter().any(is_replaced) {
                            continue;
                        }
                        if observed.write_only
                            || !matches!(value, Value::Deferred(DeferredValue::ResourceRef { .. }))
                        {
                            return None;
                        }
                        paths.insert(path.authored().to_string());
                        crate::resource::set_leaf(
                            remaining.get_mut(&leaf.attribute)?,
                            leaf.path.segments(),
                            Some(Value::Concrete(ConcreteValue::String("".into()))),
                        );
                    }
                }
                // Unreadable or unignored references remain in the authored tree.
                if paths.is_empty()
                    || remaining.values().any(|value| {
                        value
                            .root_bindings()
                            .iter()
                            .any(|root| self.bindings.get(root).is_none_or(|id| id == &replaced))
                    })
                {
                    return None;
                }
                Some(ReleasedReaderAdvice {
                    reader: reader.id.clone(),
                    ignored_paths: paths.into_iter().collect(),
                })
            })
            .collect::<Option<Vec<_>>>();
        dependents.set_released_reader_advice(advice.unwrap_or_default());
    }

    #[cfg(test)]
    fn errors<S>(&self, plan: &Plan<S>, schemas: &SchemaRegistry) -> Vec<PlanError> {
        self.decide(plan, schemas, UsedObjectCheck::Build)
            .err()
            .unwrap_or_default()
    }
}

fn projected_address<S>(id: &ResolvedResourceId, plan: &Plan<S>) -> ResolvedResourceId {
    address(&projected_id(id, plan))
}

fn projected_dependencies<S>(
    dependencies: &StateDestroyDependencies,
    plan: &Plan<S>,
) -> StateDestroyDependencies {
    dependencies
        .clone()
        .try_map_addresses::<crate::resource::NotAManagedRow>(|id| Ok(projected_id(&id, plan)))
        .expect("moves preserve managed-row addresses")
}

fn projected_id<S>(id: &ResolvedResourceId, plan: &Plan<S>) -> ResolvedResourceId {
    // Moves are simultaneous claims, including takeovers of deferred children.
    let moved = plan
        .effects()
        .iter()
        .flat_map(Effect::move_authorities)
        .find(|edge| {
            crate::row_protection::same_address(&ResolvedResourceId::new(edge.from().clone()), id)
        });
    moved.map_or_else(
        || id.clone(),
        |edge| ResolvedResourceId::new(edge.to().clone()),
    )
}

fn address(id: &ResolvedResourceId) -> ResolvedResourceId {
    let mut id = id.as_inner().clone();
    id.provider_instance = None;
    ResolvedResourceId::new(id)
}

fn plain_string<P: ValueKind>(value: &Value<P>) -> Option<&str> {
    match value {
        Value::Concrete(ConcreteValue::String(value)) => {
            value.diagnostic_literal().filter(|value| !value.is_empty())
        }
        _ => None,
    }
}

fn value_at<'a, P: ValueKind>(
    mut value: &'a Value<P>,
    path: &[LeafPathSegment],
) -> Option<&'a Value<P>> {
    for segment in path {
        value = match (segment, value) {
            (LeafPathSegment::StructField(key), Value::Concrete(ConcreteValue::Map(values))) => {
                values.get(key)?
            }
            (LeafPathSegment::MapKey(key), Value::Concrete(ConcreteValue::Map(values))) => {
                values.get(key.expose_plaintext())?
            }
            (LeafPathSegment::ListIndex(index), Value::Concrete(ConcreteValue::List(values))) => {
                values.get(*index)?
            }
            _ => return None,
        };
    }
    Some(value)
}

fn plain_string_at<'a, P: ValueKind>(
    value: &'a Value<P>,
    path: &[LeafPathSegment],
) -> Option<&'a str> {
    // Canonical string-or-list unions store their strings without Value wrappers.
    if let Some((LeafPathSegment::ListIndex(index), parent)) = path.split_last()
        && let Value::Concrete(ConcreteValue::StringList(values)) = value_at(value, parent)?
    {
        return values
            .get(*index)?
            .diagnostic_literal()
            .filter(|value| !value.is_empty());
    }
    value_at(value, path).and_then(plain_string)
}

fn desired_dependencies<S>(
    resource: &ResolvedResource<S>,
    authored: Option<&UnresolvedResource<S>>,
    leaf: &StringLeaf,
    bindings: &HashMap<AbsoluteBindingAddress, ResolvedResourceId>,
) -> BTreeSet<ResolvedResourceId> {
    if let Some(source) = resource
        .authored_slots
        .read_input_before_folding(&leaf.attribute)
        .and_then(|value| value_at(value, leaf.path.segments()))
        && let Some(dependencies) = source_dependencies(source, true, bindings)
    {
        return dependencies;
    }
    if let Some(authored) = authored {
        let authored = authored.as_resource();
        if let Some(source) = authored
            .attributes
            .get(&leaf.attribute)
            .and_then(|value| value_at(value, leaf.path.segments()))
            && let Some(dependencies) =
                source_dependencies(source, authored.module_source.is_none(), bindings)
        {
            return dependencies;
        }
    }
    // A module argument may already be folded, and saved plans omit authored
    // slots. Terminal dependencies preserve those routes through waits/modules.
    resource
        .value_dependencies()
        .iter()
        .chain(resource.state_value_destroy_dependencies().iter())
        .map(address)
        .collect()
}

fn source_dependencies<P: ValueKind>(
    source: &Value<P>,
    literal_is_authored: bool,
    bindings: &HashMap<AbsoluteBindingAddress, ResolvedResourceId>,
) -> Option<BTreeSet<ResolvedResourceId>> {
    let roots = source.root_bindings();
    // A deferred expression without roots may have lost provenance during
    // expansion. A module's folded literal needs the resource-wide fallback too.
    if roots.is_empty() && !(literal_is_authored && plain_string(source).is_some()) {
        return None;
    }
    roots
        .iter()
        .map(|root| bindings.get(root).cloned())
        .collect()
}

#[derive(Clone, Copy)]
enum Container {
    List,
    Map,
}

fn container_child<'a>(
    ty: &EffectiveType<'a>,
    container: Container,
    budget: &mut ShapeWalkBudget,
) -> Option<EffectiveType<'a>> {
    if !budget.take() {
        return None;
    }
    let child = match container {
        Container::List => ty.list_element(),
        Container::Map => ty.map_value(),
    };
    child.or_else(|| {
        ty.union_members()
            .iter()
            .find_map(|member| container_child(member, container, budget))
    })
}

fn string_leaves<P: ValueKind>(
    attribute: &str,
    value: &Value<P>,
    ty: Option<EffectiveType<'_>>,
) -> Vec<StringLeaf> {
    fn walk<P: ValueKind>(
        attribute: &str,
        value: &Value<P>,
        ty: Option<EffectiveType<'_>>,
        path: &mut Vec<LeafPathSegment>,
        out: &mut Vec<StringLeaf>,
    ) {
        if let Some(value) = plain_string(value) {
            out.push(StringLeaf {
                attribute: attribute.into(),
                path: LeafPath::from_segments(path.clone()),
                value: value.into(),
                populated: ty
                    .as_ref()
                    .is_some_and(EffectiveType::is_provider_populated),
            });
        } else {
            match value {
                Value::Concrete(ConcreteValue::StringList(values)) => {
                    for (index, value) in values.iter().enumerate() {
                        if let Some(value) =
                            value.diagnostic_literal().filter(|value| !value.is_empty())
                        {
                            path.push(LeafPathSegment::ListIndex(index));
                            out.push(StringLeaf {
                                attribute: attribute.into(),
                                path: LeafPath::from_segments(path.clone()),
                                value: value.into(),
                                populated: ty
                                    .as_ref()
                                    .is_some_and(EffectiveType::is_provider_populated),
                            });
                            path.pop();
                        }
                    }
                }
                Value::Concrete(ConcreteValue::List(values)) => {
                    for (index, value) in values.iter().enumerate() {
                        path.push(LeafPathSegment::ListIndex(index));
                        walk(
                            attribute,
                            value,
                            ty.as_ref().and_then(|ty| {
                                container_child(ty, Container::List, &mut ShapeWalkBudget::new(64))
                            }),
                            path,
                            out,
                        );
                        path.pop();
                    }
                }
                Value::Concrete(ConcreteValue::Map(values)) => {
                    for (key, value) in values {
                        let map_value = ty.as_ref().and_then(|ty| {
                            container_child(ty, Container::Map, &mut ShapeWalkBudget::new(64))
                        });
                        let (segment, child_type) = if let Some(map_value) = map_value {
                            (LeafPathSegment::MapKey(key.clone().into()), Some(map_value))
                        } else {
                            let field = ty.as_ref().and_then(|ty| {
                                ty.find_field_with_budget(key, &mut ShapeWalkBudget::new(64))
                            });
                            (
                                LeafPathSegment::StructField(key.clone()),
                                field.map(|field| field.value_type()),
                            )
                        };
                        path.push(segment);
                        walk(attribute, value, child_type, path, out);
                        path.pop();
                    }
                }
                _ => {}
            }
        }
    }
    let mut leaves = Vec::new();
    walk(attribute, value, ty, &mut Vec::new(), &mut leaves);
    leaves
}

fn leaf_is_write_only(
    schema: Option<&crate::schema::ValidatedResourceSchema>,
    leaf: &StringLeaf,
) -> bool {
    let Some(attribute) = schema.and_then(|schema| schema.effective_attribute(&leaf.attribute))
    else {
        return false;
    };
    let mut write_only = attribute.is_write_only();
    let mut ty = attribute.value_type();
    for segment in leaf.path.segments() {
        let next = match segment {
            LeafPathSegment::ListIndex(_) => {
                container_child(&ty, Container::List, &mut ShapeWalkBudget::new(64))
            }
            LeafPathSegment::MapKey(_) => {
                container_child(&ty, Container::Map, &mut ShapeWalkBudget::new(64))
            }
            LeafPathSegment::StructField(key) => ty
                .find_field_with_budget(key, &mut ShapeWalkBudget::new(64))
                .map(|field| {
                    write_only |= field.is_write_only();
                    field.value_type()
                }),
        };
        let Some(next) = next else { break };
        ty = next;
    }
    write_only
}

fn token_contains(text: &str, token: &str) -> bool {
    if !token.chars().any(char::is_alphanumeric) {
        return false;
    }
    let text = text.as_bytes();
    let token = token.as_bytes();
    text.windows(token.len())
        .enumerate()
        .any(|(start, candidate)| {
            if candidate != token {
                return false;
            }
            let end = start + token.len();
            (start == 0 || !text[start - 1].is_ascii_alphanumeric())
                && (end == text.len() || !text[end].is_ascii_alphanumeric())
        })
}

/// Identifying values of one producer generation, shared by planning and state
/// writeback. Values have no diagnostic or serialization interface.
pub struct IdentifyingStrings {
    equality: BTreeSet<String>,
    substring: BTreeSet<String>,
}

impl IdentifyingStrings {
    pub fn from_attributes<P: ValueKind>(
        identifier: &str,
        attributes: &BTreeMap<String, Value<P>>,
        schema: Option<&ValidatedResourceSchema>,
    ) -> Self {
        let leaves = attributes
            .iter()
            .flat_map(|(key, value)| {
                string_leaves(
                    key,
                    value,
                    schema
                        .and_then(|schema| schema.effective_attribute(key))
                        .map(|attribute| attribute.value_type()),
                )
            })
            .collect::<Vec<_>>();
        Self::new(identifier, &leaves, schema)
    }

    pub fn is_empty(&self) -> bool {
        self.equality.is_empty()
    }

    fn matches(&self, value: &str) -> bool {
        self.equality.contains(value)
            || self
                .substring
                .iter()
                .any(|token| token_contains(value, token))
    }

    fn new(
        identifier: &str,
        producer: &[StringLeaf],
        schema: Option<&ValidatedResourceSchema>,
    ) -> Self {
        let unique_name = schema.and_then(|schema| match schema.as_schema().unique_name() {
            UniqueNameSpec::Attribute(attribute) => Some(attribute.as_str()),
            _ => None,
        });
        let unique_name = producer
            .iter()
            .find(|leaf| {
                unique_name == Some(leaf.attribute.as_str()) && leaf.path.segments().is_empty()
            })
            .map(|leaf| leaf.value.as_str());
        let populated = producer
            .iter()
            .filter(|leaf| leaf.populated)
            .map(|leaf| leaf.value.as_str())
            .collect::<BTreeSet<_>>();
        let equality = std::iter::once(identifier)
            .chain(populated.iter().copied())
            .chain(unique_name)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        let substring = std::iter::once(identifier)
            .chain(populated.iter().copied().filter(|value| {
                token_contains(value, identifier)
                    || unique_name.is_some_and(|name| token_contains(value, name))
            }))
            .filter(|value| !value.is_empty() && Some(*value) != unique_name)
            .map(str::to_owned)
            .collect();
        Self {
            equality,
            substring,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        effect::{DeferredReplaceDelete, DeferredReplacePayload, NonEmptyDeletes},
        input_rules::{FinalizedPlan, InputTypeContext},
        planning_state::{PlanningDeposedRow, PlanningStateRow},
        provider::{AppliedIdentifier, NestedWriteOnlyRecord, RawSavedAttrs},
        resource::{
            ParsedIgnorePath, ParsedIgnorePathSegment, PersistedDestroyDependencies, Resource,
            ResourceIdentity, StateDependencyKind, StateDestroyDependencies,
        },
        schema::{AttributeSchema, AttributeType, ResourceSchema, StructField},
    };

    fn text<P: ValueKind>(value: &str) -> Value<P> {
        Value::Concrete(ConcreteValue::String(value.into()))
    }

    fn resource(identity: &str, paths: &[&str]) -> Resource {
        let binding = crate::resource::RootScope::new()
            .resolve(crate::resource::RelativeBindingName::new(identity));
        let identity = ResourceIdentity::new(identity);
        let mut resource =
            Resource::with_provider("mock", "Test", identity, None).with_absolute_binding(binding);
        for path in paths {
            resource.attributes.insert((*path).into(), text("new"));
            resource
                .directives
                .ignore_changes
                .push(ParsedIgnorePath::new(vec![
                    ParsedIgnorePathSegment::Attribute((*path).into()),
                ]));
        }
        resource
    }

    fn schemas() -> SchemaRegistry {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            ResourceSchema::new("Test")
                .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
                .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
                .attribute(AttributeSchema::optional("parent", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::optional("password", AttributeType::string())
                        .write_only()
                        .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "oidc_config",
                        AttributeType::struct_(
                            "OidcConfig",
                            vec![
                                StructField::optional("issuer", AttributeType::string()).build(),
                                StructField::optional("client_secret", AttributeType::string())
                                    .write_only()
                                    .build(),
                            ],
                        ),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "configs",
                        AttributeType::list(AttributeType::struct_(
                            "Config",
                            vec![
                                StructField::optional("issuer", AttributeType::string()).build(),
                                StructField::optional("client_secret", AttributeType::string())
                                    .write_only()
                                    .build(),
                            ],
                        )),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::provider_populated("identifier", AttributeType::string())
                        .build(),
                )
                .with_unique_name_attribute("name")
                .validate()
                .unwrap(),
        );
        schemas
    }

    fn row(
        resource: &Resource,
        dependency: &ResolvedResourceId,
        kind: PlanningCurrentKind,
        edge: StateDependencyKind,
    ) -> PlanningStateRow {
        PlanningStateRow::from_persisted(
            ResolvedResourceId::new(resource.id.clone()),
            Some(AppliedIdentifier::new("reader-id").unwrap()),
            kind,
            resource.binding.clone(),
            Default::default(),
            StateDestroyDependencies::from_graph_projection([dependency.clone()], edge),
            Vec::new(),
        )
    }

    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn readers(
        rows: &PlanningStateRows,
        observations: &HashMap<ResourceId, SnapshotState>,
        desired: &[ResolvedResource],
        schemas: &SchemaRegistry,
        plan: &Plan,
    ) -> LiveReaders {
        LiveReaders::new(
            rows,
            observations.iter(),
            [],
            desired,
            &[],
            &RawSavedAttrs::default().lift(schemas),
            schemas,
            plan,
        )
    }

    fn delete(plan: &mut Plan, id: ResolvedResourceId, generation: EffectGeneration) {
        plan.add_delete(DeferredReplaceDelete {
            generation,
            previous_attributes: BTreeMap::from([("identifier".into(), text("old-id"))]),
            id,
            identifier: AppliedIdentifier::new("old-id").unwrap(),
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
    }

    fn leaf(attribute: &str, value: &str, populated: bool) -> StringLeaf {
        StringLeaf {
            attribute: attribute.into(),
            path: LeafPath::from_segments([]),
            value: value.into(),
            populated,
        }
    }

    #[test]
    fn matching_rules() {
        let schemas = schemas();
        let schema = schemas
            .get("mock", "Test", SchemaKind::Resource)
            .unwrap()
            .schema();
        let producer = vec![
            leaf("name", "unique-name", false),
            leaf("alias", "api", false),
            leaf("suffix", "id", false),
            leaf("partial", "ole", false),
            leaf("arn", "arn:aws:iam::123456789012:role/api", true),
            leaf("named_arn", "arn:service:role/unique-name", true),
            leaf("url", "https://service.example.com/role-id", true),
            leaf("account", "123456789012", true),
            leaf("status", "available", true),
            leaf("domain", "service.example.com", true),
            leaf("image", "shared-image:v2", false),
            leaf("parent", "third-party-id", false),
            leaf("punctuation", "::", false),
        ];
        let identifying = IdentifyingStrings::new("role-id", &producer, Some(schema));
        for (label, value, expected) in [
            ("identifier equality", "role-id", true),
            ("identifier token", "id/role-id", true),
            ("identifier partial token", "role-id2", false),
            (
                "populated URL containing the identifier",
                "uses https://service.example.com/role-id here",
                true,
            ),
            (
                "populated ARN containing the unique name",
                "uses arn:service:role/unique-name here",
                true,
            ),
            (
                "configured value inside a populated ARN",
                "uses arn:aws:iam::123456789012:role/api here",
                false,
            ),
            (
                "populated ARN equality",
                "arn:aws:iam::123456789012:role/api",
                true,
            ),
            ("account equality", "123456789012", true),
            ("account substring", "account/123456789012", false),
            (
                "account inside an image URL",
                "123456789012.dkr.ecr.us-east-1.amazonaws.com/image:v2",
                false,
            ),
            ("populated status equality", "available", true),
            ("populated status substring", "status:available", false),
            ("configured substring", "registry/api:v2", false),
            ("configured token in the identifier", "id", false),
            ("configured partial token", "ole", false),
            ("configured equality", "api", false),
            ("unique name equality", "unique-name", true),
            ("unique name substring", "name/unique-name", false),
            ("populated domain equality", "service.example.com", true),
            (
                "populated domain substring",
                "https://service.example.com/",
                false,
            ),
            ("same image tag on both resources", "shared-image:v2", false),
            ("value of a resource both read", "third-party-id", false),
            ("punctuation is not a token", "::", false),
            ("empty string", "", false),
        ] {
            assert_eq!(identifying.matches(value), expected, "{label}");
        }
        let without_schema = IdentifyingStrings::new("role-id", &producer, None);
        assert!(!without_schema.matches("unique-name"));
        // Only the unique name is excluded from identifier substring matching.
        let identifying = IdentifyingStrings::new("api", &producer, Some(schema));
        assert!(identifying.matches("registry/api:v2"));
        let identifying = IdentifyingStrings::new("unique-name", &producer, Some(schema));
        assert!(identifying.matches("unique-name"));
        assert!(!identifying.matches("name/unique-name"));
        assert!(!token_contains("id/i-12", "i-1"));
        assert!(!token_contains("x::: ", "::"));
        assert!(!token_contains("anything", ""));
    }

    #[test]
    fn admission_collects_every_reader_and_path_for_all_persisted_edge_kinds() {
        let schemas = schemas();
        let producer = ResolvedResourceId::new(resource("a", &[]).id);
        for edge in [
            StateDependencyKind::Value,
            StateDependencyKind::OrderOnlyThroughWait,
            StateDependencyKind::NotRecorded,
        ] {
            let applied = resource("d", &["parent", "comment"]);
            let pending = resource("e", &[]);
            let rows = [
                row(
                    &pending,
                    &producer,
                    PlanningCurrentKind::CreateInFlight,
                    edge,
                ),
                row(&applied, &producer, PlanningCurrentKind::Applied, edge),
            ]
            .into_iter()
            .collect();
            let observations = HashMap::from([(
                applied.id.clone(),
                SnapshotState::existing(
                    applied.id.clone(),
                    [
                        ("comment".into(), text("old-id")),
                        ("parent".into(), text("old-id")),
                    ],
                ),
            )]);
            let desired = [applied, pending]
                .into_iter()
                .map(|resource| ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap())
                .collect::<Vec<_>>();
            let mut plan = Plan::new();
            delete(&mut plan, producer.clone(), EffectGeneration::Current);
            let readers = readers(&rows, &observations, &desired, &schemas, &plan);
            let failure = FinalizedPlan::new(plan)
                .check_inputs_with_types(
                    &schemas,
                    &HashMap::new(),
                    &InputTypeContext::empty(),
                    &readers,
                )
                .unwrap_err();
            assert_eq!(failure.errors().len(), 1);
            let PlanErrorKind::RemovedResourceStillUsed(usage) = &failure.errors()[0].kind else {
                panic!("expected live-reader rejection")
            };
            assert_eq!(
                usage
                    .readers
                    .iter()
                    .map(|reader| reader.resource_id.identity_str())
                    .collect::<Vec<_>>(),
                ["d", "e"],
            );
            assert_eq!(
                usage.readers[0].usage,
                LiveReaderUsage::Ignored {
                    paths: vec![
                        LiveReaderPath {
                            path: "comment".into(),
                            write_only: false,
                        },
                        LiveReaderPath {
                            path: "parent".into(),
                            write_only: false,
                        },
                    ],
                },
            );
            assert_eq!(usage.readers[1].usage, LiveReaderUsage::UnfinishedCreate);
            let rendered = failure.errors()[0]
                .display_with_project_dir(std::path::Path::new("/project"))
                .to_string();
            assert!(rendered.contains("carina apply /project"));
            assert!(!rendered.contains("old-id"));
        }
    }

    #[test]
    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn mixed_readers_render_paths_and_scoped_remedies_once() {
        let schemas = schemas();
        let producer = ResolvedResourceId::new(resource("a", &[]).id);
        let d = resource("d", &["parent", "comment"])
            .with_attribute("name", text("private-reader-name"));
        let e = resource("e", &["password", "comment"]);
        let f = resource("f", &[]);
        let rows = [
            row(
                &f,
                &producer,
                PlanningCurrentKind::CreateInFlight,
                StateDependencyKind::Value,
            ),
            row(
                &e,
                &producer,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
            row(
                &d,
                &producer,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
        ]
        .into_iter()
        .collect();
        let observations = HashMap::from([
            (
                d.id.clone(),
                SnapshotState::existing(
                    d.id.clone(),
                    [
                        ("comment".into(), text("old-id")),
                        ("parent".into(), text("old-id")),
                    ],
                ),
            ),
            (
                e.id.clone(),
                SnapshotState::existing(e.id.clone(), [("comment".into(), text("old-id"))]),
            ),
        ]);
        let saved = RawSavedAttrs::from_decoded_values_for_test(HashMap::from([(
            e.id.clone(),
            BTreeMap::from([("password".into(), text("old-id"))]),
        )]))
        .lift(&schemas);
        let desired = [f, e, d]
            .into_iter()
            .map(|resource| ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        let mut plan = Plan::new();
        delete(&mut plan, producer, EffectGeneration::Current);
        let readers = LiveReaders::new(
            &rows,
            observations.iter(),
            [],
            &desired,
            &[],
            &saved,
            &schemas,
            &plan,
        );
        let failure = FinalizedPlan::new(plan)
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &readers,
            )
            .unwrap_err();
        assert_eq!(failure.errors().len(), 1);
        assert_eq!(
            failure.errors()[0]
                .display_with_project_dir(std::path::Path::new("/project"))
                .to_string(),
            concat!(
                "`mock.Test.a` was removed from the configuration, but other resources still use it, so it cannot be deleted:\n",
                "  - `mock.Test.d` still uses it through `comment`, `parent`, which are in `ignore_changes`, so this apply would not change them.\n",
                "  - `mock.Test.e` still uses it through `comment`, `password`, which are in `ignore_changes`, so this apply would not change them.\n",
                "  - the create of `mock.Test.f` is unfinished and may have used it.\n",
                "To continue, do one of these:\n",
                "  - restore the definition of `mock.Test.a`. Then run `carina apply /project` to resume the unfinished create until it finishes, and make this change again.\n",
                "  - take `comment` of `mock.Test.d`, `parent` of `mock.Test.d`, `comment` of `mock.Test.e` out of `ignore_changes` and run `carina apply /project`. This sets the configured values, or replaces the affected resources, so first check that no other tool manages those values. This resolves only these paths; address the other uses listed above too.\n",
                "  - if the create of `mock.Test.f` cannot finish: keep `mock.Test.a`, replace the definition of `mock.Test.f` with `removed { from = mock.Test \"f\" }`, run `carina apply /project`, then remove `mock.Test.a`. This resolves `mock.Test.f`; address the other readers listed above too.",
            ),
        );
    }

    #[test]
    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn orphan_delete_requires_its_snapshot_after_saved_admission() {
        let schemas = schemas();
        let producer = ResolvedResourceId::new(resource("a", &[]).id);
        let d = resource("d", &["comment"]);
        let rows = [
            PlanningStateRow::from_persisted(
                producer.clone(),
                Some(AppliedIdentifier::new("old-id").unwrap()),
                PlanningCurrentKind::Applied,
                None,
                Default::default(),
                Default::default(),
                Vec::new(),
            ),
            row(
                &d,
                &producer,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
        ]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            d.id.clone(),
            SnapshotState::existing(d.id.clone(), [("comment".into(), text("old-name"))]),
        )]);
        let desired = [ResolvedResource::resolve_raw_fixture(d, &schemas).unwrap()];
        let attributes = BTreeMap::from([("name".into(), text("old-name"))]);
        let saved = RawSavedAttrs::from_decoded_values_for_test(HashMap::from([(
            producer.as_inner().clone(),
            attributes.clone(),
        )]))
        .lift(&schemas);
        let mut plan = Plan::new();
        plan.add_delete(DeferredReplaceDelete {
            id: producer.clone(),
            identifier: AppliedIdentifier::new("old-id").unwrap(),
            generation: EffectGeneration::Current,
            previous_attributes: attributes.clone(),
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        let instance = DeletedInstanceKey::current(producer.as_inner().clone(), "old-id");
        let live_readers = LiveReaders::new(
            &rows,
            observations.iter(),
            [],
            &desired,
            &[],
            &RawSavedAttrs::default().lift(&schemas),
            &schemas,
            &plan,
        );
        let failure = FinalizedPlan::new(plan.clone())
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &live_readers,
            )
            .unwrap_err();
        assert_eq!(failure.errors().len(), 1);
        assert_eq!(
            failure
                .previous_delete_attributes(&instance)
                .unwrap()
                .iter()
                .map(|(key, value)| (key, plain_string(value)))
                .collect::<BTreeMap<_, _>>(),
            attributes
                .iter()
                .map(|(key, value)| (key, plain_string(value)))
                .collect::<BTreeMap<_, _>>(),
        );

        let saved_desired = desired
            .clone()
            .map(crate::resource::SavedResolvedResource::from);
        let templates =
            crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);
        for (include_snapshot, include_row) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut wire = serde_json::to_value(plan.to_snapshot()).unwrap();
            if !include_snapshot {
                wire.as_object_mut().unwrap().remove("replacement_inputs");
            }
            let replay: crate::plan::UnresolvedSavedPlan = serde_json::from_value(wire).unwrap();
            let replay = replay
                .resolve_for_replay(&schemas)
                .unwrap()
                .rehydrate_desired(
                    &HashMap::new(),
                    &HashMap::new(),
                    &HashMap::new(),
                    &templates,
                )
                .unwrap()
                .admit(&schemas)
                .unwrap();
            let locked_rows = rows
                .iter()
                .filter(|row| include_row || row.resolved_id() != &producer)
                .cloned()
                .collect::<PlanningStateRows>();
            let readers = LiveReaders::new(
                &locked_rows,
                observations.iter(),
                [],
                &saved_desired,
                &[],
                &saved,
                &schemas,
                &replay,
            );
            let failure = replay
                .check_inputs_with_types(
                    &schemas,
                    &HashMap::new(),
                    &InputTypeContext::empty(),
                    &readers,
                )
                .unwrap_err();
            assert_eq!(failure.errors().len(), 1, "snapshot: {include_snapshot}");
            if include_snapshot {
                assert!(matches!(
                    &failure.errors()[0].kind,
                    PlanErrorKind::RemovedResourceStillUsed(_),
                ));
            } else {
                assert_eq!(
                    failure.errors()[0].kind,
                    PlanErrorKind::MissingDeleteSnapshot
                );
            }
            assert_eq!(
                failure.previous_delete_attributes(&instance).is_some(),
                include_snapshot,
            );
        }
    }

    #[test]
    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn equal_pre_replacement_value_does_not_prove_independence() {
        let schemas = schemas();
        let r = resource("r", &[]);
        let r_id = ResolvedResourceId::new(r.id.clone());
        let mut d = resource("d", &["comment"]);
        d.attributes.insert("comment".into(), text("old-id"));
        d.attributes.insert("parent".into(), text("old-id"));
        let resolved = ResolvedResource::resolve_raw_fixture(d.clone(), &schemas)
            .unwrap()
            .with_saved_destroy_dependencies(
                PersistedDestroyDependencies::decode_persisted(
                    [r_id.clone()].into_iter().collect(),
                )
                .unwrap(),
                Default::default(),
            );
        let r = ResolvedResource::resolve_raw_fixture(r, &schemas).unwrap();
        let bindings = HashMap::from([(r.binding.clone().unwrap(), r_id.clone())]);
        let rows = [row(
            &d,
            &r_id,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            d.id.clone(),
            SnapshotState::existing(d.id.clone(), [("comment".into(), text("old-id"))]),
        )]);
        let mut plan = Plan::new();
        delete(&mut plan, r_id.clone(), EffectGeneration::Current);
        plan.add(Effect::Create(r.clone()));
        let desired = [resolved.clone(), r];
        let saved = RawSavedAttrs::default().lift(&schemas);
        let mut sources = Vec::new();
        // A direct reference (also the result of inlining a let), a wait, and
        // a module output exercise leaf evidence and terminal-edge fallback.
        for binding in ["r", "waited", "module_output"] {
            let mut authored = d.clone();
            authored.attributes.insert(
                "comment".into(),
                Value::root_resource_ref(binding, "identifier", vec![]),
            );
            sources.push(UnresolvedResource::from_pre_resolve(authored));
        }
        for source in sources.iter().map(Some).chain(std::iter::once(None)) {
            let readers = LiveReaders::new(
                &rows,
                observations.iter(),
                [],
                &desired,
                source.map(std::slice::from_ref).unwrap_or(&[]),
                &saved,
                &schemas,
                &plan,
            );
            let reader = &readers.readers[0];
            let ReaderObservation::Present(leaves) = &reader.observation else {
                panic!("expected an observed reader")
            };
            assert!(leaves.0.iter().all(|value| value.desired_equal));
            let identifying = [IdentifyingStrings::new("old-id", &[], None)];
            assert!(
                leaves
                    .retained_paths(Some(&reader.ignored), &BTreeSet::new(), &identifying)
                    .is_empty()
            );
            assert!(
                !leaves
                    .retained_paths(
                        Some(&reader.ignored),
                        &BTreeSet::from([r_id.clone()]),
                        &identifying,
                    )
                    .is_empty()
            );
            // Replacement deletes stay outside this PR's removal judgement.
            assert!(readers.errors(&plan, &schemas).is_empty());
        }
        // A literal leaf remains independent when a different attribute has
        // a dependency on the replaced resource.
        d.attributes.insert(
            "parent".into(),
            Value::root_resource_ref("r", "identifier", vec![]),
        );
        let literal = UnresolvedResource::from_pre_resolve(d);
        assert!(
            desired_dependencies(
                &resolved,
                Some(&literal),
                &leaf("comment", "old-id", false),
                &bindings,
            )
            .is_empty()
        );
    }

    #[test]
    fn moves_project_both_reader_rows_and_their_edges() {
        let schemas = schemas();
        let old_reader = resource("d", &[]);
        let desired =
            ResolvedResource::resolve_raw_fixture(resource("dd", &["comment"]), &schemas).unwrap();
        let old_producer = ResolvedResourceId::new(resource("p", &[]).id);
        let producer = ResolvedResourceId::new(resource("a", &[]).id);
        let rows = [row(
            &old_reader,
            &old_producer,
            PlanningCurrentKind::Applied,
            StateDependencyKind::NotRecorded,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            desired.id.clone(),
            SnapshotState::existing(desired.id.clone(), [("comment".into(), text("old-id"))]),
        )]);
        let mut plan = Plan::new();
        for (from, to) in [
            (
                ResolvedResourceId::new(old_reader.id),
                desired.resolved_id(),
            ),
            (old_producer, producer.clone()),
        ] {
            plan.add(Effect::Move(
                serde_json::from_value(serde_json::json!({ "from": from, "to": to })).unwrap(),
            ));
        }
        delete(&mut plan, producer, EffectGeneration::Current);
        let readers = readers(
            &rows,
            &observations,
            std::slice::from_ref(&desired),
            &schemas,
            &plan,
        );
        assert_eq!(readers.errors(&plan, &schemas).len(), 1);
        // A delete of the reader's current generation releases it.
        delete(&mut plan, desired.resolved_id(), EffectGeneration::Current);
        assert!(readers.errors(&plan, &schemas).is_empty());
    }

    #[test]
    fn reader_on_another_provider_instance_still_retains_the_producer() {
        let schemas = schemas();
        let mut a = resource("a", &[]);
        a.id.provider_instance = Some("producer-provider".into());
        let producer = ResolvedResourceId::new(a.id);
        let mut d = resource("d", &["comment"]);
        d.id.provider_instance = Some("reader-provider".into());
        let rows = [row(
            &d,
            &producer,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            d.id.clone(),
            SnapshotState::existing(d.id.clone(), [("comment".into(), text("old-id"))]),
        )]);
        let desired = [ResolvedResource::resolve_raw_fixture(d, &schemas).unwrap()];
        let mut plan = Plan::new();
        delete(&mut plan, producer.clone(), EffectGeneration::Current);
        let readers = readers(&rows, &observations, &desired, &schemas, &plan);
        let errors = readers.errors(&plan, &schemas);
        assert_eq!(errors.len(), 1);
        let PlanErrorKind::RemovedResourceStillUsed(usage) = &errors[0].kind else {
            panic!("expected live-reader rejection")
        };
        assert_eq!(usage.removed, producer);
        assert_eq!(usage.readers[0].resource_id, desired[0].resolved_id());
    }

    #[test]
    fn deferred_replacement_current_delete_releases_the_reader() {
        use crate::resource::{DeferredValue, LoopSlot};

        let schemas = schemas();
        let producer = ResolvedResourceId::new(resource("a", &[]).id);
        let d = resource("d", &["comment"]);
        let rows = [row(
            &d,
            &producer,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            d.id.clone(),
            SnapshotState::existing(d.id.clone(), [("comment".into(), text("old-id"))]),
        )]);
        let desired = [ResolvedResource::resolve_raw_fixture(d.clone(), &schemas).unwrap()];
        let mut plan = Plan::new();
        delete(&mut plan, producer, EffectGeneration::Current);
        let readers = readers(&rows, &observations, &desired, &schemas, &plan);
        assert_eq!(readers.errors(&plan, &schemas).len(), 1);
        let template = crate::parser::DeferredForExpression::new(
            None,
            0,
            "for item in parent.items".into(),
            crate::parser::DeferredForTarget::bound(d.binding.clone().unwrap()).unwrap(),
            Value::root_resource_ref("parent", "items", vec![]),
            crate::parser::ForBinding::Simple("item".into()),
            Resource::with_provider("mock", "Test", "d", None)
                .with_absolute_binding(d.binding.clone().unwrap())
                .with_attribute(
                    "comment",
                    Value::Deferred(DeferredValue::Placeholder(LoopSlot::Value)),
                ),
        );
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedParsedFile {
                resources: vec![resource("parent", &[])],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let (template, dependencies) = graph.compile_deferred_for(template, &schemas).unwrap();
        for (generation, expected_errors) in [
            (
                EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
                1,
            ),
            (EffectGeneration::Current, 0),
        ] {
            let replacement = DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(vec![DeferredReplaceDelete {
                    id: desired[0].resolved_id(),
                    identifier: AppliedIdentifier::new("reader-id").unwrap(),
                    generation,
                    previous_attributes: BTreeMap::from([("comment".into(), text("old-id"))]),
                    directives: Default::default(),
                    binding: d.binding.clone(),
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                }])
                .unwrap(),
                Box::new(template.clone()),
                dependencies.clone(),
            );
            let mut plan = plan.clone();
            plan.add(Effect::DeferredReplace(Box::new(replacement)));
            assert_eq!(readers.errors(&plan, &schemas).len(), expected_errors);
        }
    }

    #[test]
    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn write_only_uses_last_sent_value_and_omits_unignore_advice() {
        let schemas = schemas();
        let producer = ResolvedResourceId::new(resource("a", &[]).id);
        let d = resource("d", &["password"]);
        let rows = [row(
            &d,
            &producer,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            d.id.clone(),
            SnapshotState::existing(
                d.id.clone(),
                [("password".into(), text("provider-cannot-return-this"))],
            ),
        )]);
        let saved = crate::test_support::raw_saved_attrs(HashMap::from([(
            d.id.clone(),
            HashMap::from([(
                "password".into(),
                text::<crate::resource::NoPlaceholder>("old-id"),
            )]),
        )]))
        .lift(&schemas);
        let desired = [ResolvedResource::resolve_raw_fixture(d, &schemas).unwrap()];
        let mut plan = Plan::new();
        delete(&mut plan, producer, EffectGeneration::Current);
        let readers = LiveReaders::new(
            &rows,
            observations.iter(),
            [],
            &desired,
            &[],
            &saved,
            &schemas,
            &plan,
        );
        let errors = readers.errors(&plan, &schemas);
        let PlanErrorKind::RemovedResourceStillUsed(usage) = &errors[0].kind else {
            panic!("expected live-reader rejection")
        };
        assert_eq!(
            usage.readers[0].usage,
            LiveReaderUsage::Ignored {
                paths: vec![LiveReaderPath {
                    path: "password".into(),
                    write_only: true,
                }],
            },
        );
        let rendered = errors[0]
            .display_with_project_dir(std::path::Path::new("/project"))
            .to_string();
        assert!(!rendered.contains("out of `ignore_changes`"));
        assert!(!rendered.contains("old-id"));
        assert!(rendered.contains(concat!(
            "add `removed { from = mock.Test \"a\" }` to stop managing `mock.Test.a` without deleting it. ",
            "If it uses other resources whose definitions you also removed, put those definitions back or add `removed` blocks for them too.",
        )));
    }

    #[test]
    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn nested_write_only_ignored_leaves_include_unreturned_list_elements() {
        for list in [false, true] {
            let schemas = schemas();
            let producer = ResolvedResourceId::new(resource("a", &[]).id);
            let config = |secret| {
                Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                    ("issuer".into(), text("https://issuer.example.com")),
                    ("client_secret".into(), text(secret)),
                ])))
            };
            let attribute = if list { "configs" } else { "oidc_config" };
            let config = |secret| {
                let value = config(secret);
                if list {
                    Value::Concrete(ConcreteValue::List(vec![
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::new())),
                        value,
                    ]))
                } else {
                    value
                }
            };
            let mut d = resource("d", &[]).with_attribute(attribute, config("new"));
            let mut path = vec![ParsedIgnorePathSegment::Attribute(attribute.into())];
            if !list {
                path.push(ParsedIgnorePathSegment::Attribute("client_secret".into()));
            }
            d.directives
                .ignore_changes
                .push(ParsedIgnorePath::new(path));
            let rows = [row(
                &d,
                &producer,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            )]
            .into_iter()
            .collect();
            let observations = HashMap::from([(
                d.id.clone(),
                SnapshotState::existing(
                    d.id.clone(),
                    [(
                        attribute.into(),
                        if list {
                            // Neither earlier list elements nor the write-only leaf were returned.
                            Value::Concrete(ConcreteValue::List(Vec::new()))
                        } else {
                            crate::resource::state_value_snapshot(&config(
                                "provider-cannot-return-this",
                            ))
                        },
                    )],
                ),
            )]);
            let schema = schemas
                .get("mock", "Test", SchemaKind::Resource)
                .unwrap()
                .schema();
            let mut accepted = NestedWriteOnlyRecord::new();
            accepted
                .record_sent(
                    schema.as_schema(),
                    [attribute],
                    &indexmap::IndexMap::from([(attribute.into(), config("old-id"))]),
                    None,
                )
                .unwrap();
            let saved = RawSavedAttrs::from_persisted(
                HashMap::new(),
                HashMap::from([(d.id.clone(), accepted)]),
            )
            .lift(&schemas);
            let desired = [ResolvedResource::resolve_raw_fixture(d, &schemas).unwrap()];
            let mut plan = Plan::new();
            delete(&mut plan, producer, EffectGeneration::Current);
            let readers = LiveReaders::new(
                &rows,
                observations.iter(),
                [],
                &desired,
                &[],
                &saved,
                &schemas,
                &plan,
            );
            let errors = readers.errors(&plan, &schemas);
            assert_eq!(errors.len(), 1);
            let PlanErrorKind::RemovedResourceStillUsed(usage) = &errors[0].kind else {
                panic!("expected live-reader rejection")
            };
            assert_eq!(
                usage.readers[0].usage,
                LiveReaderUsage::Ignored {
                    paths: vec![LiveReaderPath {
                        path: if list {
                            "configs".into()
                        } else {
                            "oidc_config.client_secret".into()
                        },
                        write_only: true,
                    }],
                },
            );
            let rendered = errors[0]
                .display_with_project_dir(std::path::Path::new("/project"))
                .to_string();
            assert!(!rendered.contains("out of `ignore_changes`"));
            assert!(!rendered.contains("old-id"));
            assert!(!rendered.contains("provider-cannot-return-this"));
        }
    }

    #[test]
    fn used_deposed_delete_requires_definition_but_replacement_and_remove_are_allowed() {
        let schemas = schemas();
        let a = resource("a", &[]);
        let producer = ResolvedResourceId::new(a.id.clone());
        let d = resource("d", &["comment"]);
        let rows = [row(
            &d,
            &producer,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            d.id.clone(),
            SnapshotState::existing(d.id.clone(), [("comment".into(), text("old-id"))]),
        )]);
        let d = ResolvedResource::resolve_raw_fixture(d, &schemas).unwrap();
        let mut deposed = Plan::new();
        delete(
            &mut deposed,
            producer.clone(),
            EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
        );
        let errors = readers(
            &rows,
            &observations,
            std::slice::from_ref(&d),
            &schemas,
            &deposed,
        )
        .errors(&deposed, &schemas);
        assert_eq!(errors.len(), 1);
        let PlanErrorKind::RemovedResourceStillUsed(usage) = &errors[0].kind else {
            panic!("expected live-reader rejection for an undefined old object")
        };
        assert_eq!(usage.removed, producer);
        assert!(usage.old);
        assert!(!usage.deferred_for);
        assert!(
            errors[0]
                .display_with_project_dir(std::path::Path::new("/project"))
                .to_string()
                .contains("the old object")
        );

        let mut replacement = Plan::new();
        delete(
            &mut replacement,
            producer.clone(),
            EffectGeneration::Current,
        );
        let desired = [
            d.clone(),
            ResolvedResource::resolve_raw_fixture(a, &schemas).unwrap(),
        ];
        assert!(
            readers(&rows, &observations, &desired, &schemas, &replacement)
                .errors(&replacement, &schemas)
                .is_empty()
        );

        let mut removed = Plan::new();
        removed.add(Effect::Remove { id: producer });
        assert!(
            readers(&rows, &observations, &[d], &schemas, &removed)
                .errors(&removed, &schemas)
                .is_empty()
        );
    }

    #[test]
    fn wrapped_secrets_and_hashes_are_not_collected() {
        let secret: Value = text("private").into_secret();
        let hash: SnapshotValue =
            SnapshotValue::redacted(crate::resource::RedactedSecretHash::generate(b"private"));
        assert!(string_leaves("comment", &secret, None).is_empty());
        assert!(string_leaves("comment", &hash, None).is_empty());
        // A secret read back from the provider is an ordinary string here.
        let read_back: SnapshotValue = text("private");
        let leaves = string_leaves("comment", &read_back, None);
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].value, "private");
        for value in [
            Value::<crate::resource::NoPlaceholder>::Concrete(ConcreteValue::Int(1)),
            Value::Concrete(ConcreteValue::Bool(true)),
            text(""),
        ] {
            assert!(string_leaves("comment", &value, None).is_empty());
        }
        let canonical: Value = Value::Concrete(ConcreteValue::StringList(vec!["old-id".into()]));
        let leaves = string_leaves("comment", &canonical, None);
        assert_eq!(leaves.len(), 1);
        assert_eq!(
            plain_string_at(&canonical, leaves[0].path.segments()),
            Some("old-id"),
        );
    }
    fn old_object(
        identity: &str,
        identifier: &str,
        generation: EffectGeneration,
        name: &str,
        dependency: Option<(&str, &str)>,
    ) -> DeferredReplaceDelete {
        let mut attributes = BTreeMap::from([("name".into(), text(name))]);
        if let Some((_, value)) = dependency {
            attributes.insert("comment".into(), text(value));
        }
        DeferredReplaceDelete {
            id: ResolvedResourceId::new(resource(identity, &[]).id),
            identifier: AppliedIdentifier::new(identifier).unwrap(),
            generation,
            previous_attributes: attributes,
            dependencies: StateDestroyDependencies::from_graph_projection(
                dependency.map(|(identity, _)| ResolvedResourceId::new(resource(identity, &[]).id)),
                StateDependencyKind::Value,
            )
            .into(),
            directives: Default::default(),
            binding: None,
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        }
    }

    #[test]
    fn absorbed_deletes_share_the_rooted_live_use_closure() {
        let schemas = schemas();
        let c = resource("c", &[]);
        let template = crate::parser::DeferredForExpression::new(
            None,
            0,
            "for item in parent.items".into(),
            crate::parser::DeferredForTarget::bound(c.binding.clone().unwrap()).unwrap(),
            Value::root_resource_ref("parent", "items", vec![]),
            crate::parser::ForBinding::Simple("item".into()),
            Resource::with_provider("mock", "Test", "c", None)
                .with_absolute_binding(c.binding.clone().unwrap())
                .with_attribute(
                    "comment",
                    Value::Deferred(crate::resource::DeferredValue::Placeholder(
                        crate::resource::LoopSlot::Value,
                    )),
                ),
        );
        let payload = crate::test_support::compiled_loop(Box::new(template));
        let r = resource("r", &[]);
        let e = resource("e", &["comment"]);
        let r_id = ResolvedResourceId::new(r.id.clone());
        let c_id = ResolvedResourceId::new(c.id.clone());
        let rows = [
            row(
                &e,
                &r_id,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
            row(
                &r,
                &c_id,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
        ]
        .into_iter()
        .collect();
        let desired = [r, c, e.clone()]
            .into_iter()
            .map(|resource| ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        for current in [false, true] {
            for reverse in [false, true] {
                let old = old_object(
                    "c",
                    "c-old",
                    if current {
                        EffectGeneration::Current
                    } else {
                        EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique())
                    },
                    "old-c",
                    Some(("r", "r-old")),
                );
                let mut plan = Plan::new();
                plan.add_delete(old_object(
                    "r",
                    "r-old",
                    EffectGeneration::Current,
                    "old-r",
                    Some(("c", "c-old")),
                ));
                plan.add(Effect::DeferredReplace(Box::new(
                    DeferredReplacePayload::new(
                        NonEmptyDeletes::try_new(vec![old]).unwrap(),
                        payload.template.clone(),
                        payload.dependency_template.clone(),
                    ),
                )));
                if reverse {
                    plan.effects_mut().reverse();
                }
                for observed in ["r-old", "external"] {
                    let observations = HashMap::from([(
                        e.id.clone(),
                        SnapshotState::existing(e.id.clone(), [("comment".into(), text(observed))]),
                    )]);
                    let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
                    for check in [UsedObjectCheck::Build, UsedObjectCheck::SavedReplay] {
                        let result = evidence.decide(&plan, &schemas, check);
                        if observed == "external" {
                            assert!(result.unwrap().is_empty());
                            continue;
                        }
                        let errors = result.err().unwrap();
                        assert_eq!(
                            errors.len(),
                            if matches!(check, UsedObjectCheck::SavedReplay) {
                                2
                            } else {
                                1
                            },
                        );
                        let error = errors
                            .iter()
                            .find(|error| error.resource_id == *c_id.as_inner())
                            .unwrap();
                        let PlanErrorKind::RemovedResourceStillUsed(usage) = &error.kind else {
                            panic!("expected removal diagnostic for an absorbed delete")
                        };
                        assert_eq!(usage.old, !current);
                        assert!(usage.deferred_for);
                        assert!(matches!(
                            &usage.readers[0].usage,
                            LiveReaderUsage::KeptObject { .. }
                        ));
                        let message = error
                            .display_with_project_dir(std::path::Path::new("/project"))
                            .to_string();
                        assert!(message.contains("known only during apply"), "{message}");
                        assert!(message.contains("restore the previous list"), "{message}");
                        assert!(!message.contains("removed {"), "{message}");
                        assert!(message.contains("mock.Test.e"), "{message}");
                        assert!(
                            message.contains("the old object of `mock.Test.r`"),
                            "{message}"
                        );
                        assert!(!message.contains("definition was removed"), "{message}");
                    }
                }
            }
        }
    }

    #[test]
    fn used_object_closure_is_rooted_and_independent_of_delete_order() {
        let schemas = schemas();
        let mut expected = Vec::new();
        for current in [false, true] {
            for reverse in [false, true] {
                let r = resource("r", &[]);
                let v = resource("v", &[]);
                let e = resource("e", &["comment"]);
                let r_id = ResolvedResourceId::new(r.id.clone());
                let v_id = ResolvedResourceId::new(v.id.clone());
                let rows = [
                    row(
                        &e,
                        &r_id,
                        PlanningCurrentKind::Applied,
                        StateDependencyKind::Value,
                    ),
                    row(
                        &r,
                        &v_id,
                        PlanningCurrentKind::Applied,
                        StateDependencyKind::Value,
                    ),
                ]
                .into_iter()
                .collect();
                let desired = [r, v, e.clone()]
                    .into_iter()
                    .map(|resource| {
                        ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap()
                    })
                    .collect::<Vec<_>>();
                let mut objects = [
                    old_object(
                        "r",
                        "r-old",
                        if current {
                            EffectGeneration::Current
                        } else {
                            EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique())
                        },
                        "old-r",
                        Some(("v", "v-old")),
                    ),
                    old_object(
                        "v",
                        "v-old",
                        EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
                        "old-v",
                        Some(("r", "r-old")),
                    ),
                ];
                if reverse {
                    objects.reverse();
                }
                let mut plan = Plan::new();
                for object in objects {
                    plan.add_delete(object);
                }
                for (observed, count) in [("r-old", 2), ("external", 0)] {
                    let observations = HashMap::from([(
                        e.id.clone(),
                        SnapshotState::existing(e.id.clone(), [("comment".into(), text(observed))]),
                    )]);
                    let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
                    let used = evidence
                        .decide(&plan, &schemas, UsedObjectCheck::Build)
                        .unwrap();
                    assert_eq!(used.iter().count(), count);
                    if count == 2 {
                        let mut notices = used
                            .iter()
                            .map(|(_, notice)| notice.clone())
                            .collect::<Vec<_>>();
                        notices.sort_by(|left, right| left.resource_id.cmp(&right.resource_id));
                        if expected.is_empty() {
                            expected = notices;
                        } else {
                            assert_eq!(notices, expected);
                        }
                        let (_, v) = used
                            .iter()
                            .find(|(_, object)| object.resource_id == v_id)
                            .unwrap();
                        assert!(matches!(
                            &v.readers[0].usage,
                            LiveReaderUsage::KeptObject { .. }
                        ));
                        let reason = v.readers[0].reason();
                        assert!(
                            reason.contains("the old object of `mock.Test.r`"),
                            "{reason}"
                        );
                        assert!(reason.contains("mock.Test.e"), "{reason}");
                    }
                }
            }
        }
    }

    #[test]
    fn kept_current_object_uses_its_recorded_value_edges_only() {
        let schemas = schemas();
        let r = resource("r", &[]);
        let v = resource("v", &[]);
        let e = resource("e", &["comment"]);
        let r_id = ResolvedResourceId::new(r.id.clone());
        let v_id = ResolvedResourceId::new(v.id.clone());
        let rows = [
            row(
                &e,
                &r_id,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
            PlanningStateRow::from_persisted(
                r_id.clone(),
                Some(AppliedIdentifier::new("r-old").unwrap()),
                PlanningCurrentKind::Applied,
                r.binding.clone(),
                Default::default(),
                Default::default(),
                Vec::new(),
            ),
        ]
        .into_iter()
        .collect();
        let desired = [r, v, e.clone()]
            .into_iter()
            .map(|resource| ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let mut plan = Plan::new();
        let mut old = old_object("r", "r-old", EffectGeneration::Current, "r", None);
        old.previous_attributes
            .insert("comment".into(), text("v-old"));
        old.explicit_dependencies.insert(v_id.clone());
        old.dependencies
            .extend_projected(&StateDestroyDependencies::from_graph_projection(
                [v_id],
                StateDependencyKind::NotRecorded,
            ));
        plan.add_delete(old);
        plan.add_delete(old_object(
            "v",
            "v-old",
            EffectGeneration::Current,
            "v",
            None,
        ));
        let used = readers(&rows, &observations, &desired, &schemas, &plan)
            .decide(&plan, &schemas, UsedObjectCheck::Build)
            .unwrap();
        assert_eq!(used.iter().count(), 1);
        assert_eq!(used.iter().next().unwrap().1.resource_id, r_id);
    }

    #[test]
    fn kept_cycle_projects_swapped_moves_once_and_connects_the_old_source() {
        let schemas = schemas();
        let mut a = resource("a", &[]);
        let mut b = resource("b", &[]);
        for resource in [&mut a, &mut b] {
            resource.id.provider_instance = Some("primary".into());
        }
        let a_id = ResolvedResourceId::new(a.id.clone());
        let b_id = ResolvedResourceId::new(b.id.clone());
        let e = resource("e", &["comment"]);
        let key = crate::resource::DeposedKey::new_unique();
        let mut old = old_object(
            "a",
            "old-a",
            EffectGeneration::Deposed(key.clone()),
            "a",
            Some(("b", "old-b")),
        );
        old.id = a_id.clone();
        old.dependencies = StateDestroyDependencies::from_graph_projection(
            [b_id.clone()],
            StateDependencyKind::Value,
        )
        .into();
        let rows = [
            PlanningStateRow::from_persisted(
                a_id.clone(),
                None,
                PlanningCurrentKind::None,
                a.binding.clone(),
                Default::default(),
                Default::default(),
                vec![PlanningDeposedRow::from_persisted(
                    key,
                    "old-a".into(),
                    Some("primary".into()),
                    old.dependencies.clone().into_state(),
                    old.previous_attributes.clone(),
                )],
            ),
            row(
                &b,
                &a_id,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
            row(
                &e,
                &a_id,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
        ]
        .into_iter()
        .collect();
        let desired = [a, b, e]
            .into_iter()
            .map(|resource| ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        let mut plan = Plan::new();
        for (from, to) in [(&a_id, &b_id), (&b_id, &a_id)] {
            plan.add(Effect::Move(crate::effect::MoveEdge::for_test(
                from.clone(),
                to.clone(),
                None,
            )));
        }
        plan.add_delete(old);
        // Old a still says a; the current delete of moved b already says a.
        let mut current = old_object(
            "a",
            "old-b",
            EffectGeneration::Current,
            "b",
            Some(("a", "old-a")),
        );
        current.id = a_id.clone();
        plan.add_delete(current);
        let evidence = readers(&rows, &HashMap::new(), &desired, &schemas, &plan);
        let used = evidence
            .decide(&plan, &schemas, UsedObjectCheck::Build)
            .unwrap();
        assert_eq!(used.iter().count(), 2);
        for (id, dependency) in [(&a_id, &b_id), (&b_id, &a_id)] {
            let (_, _, dependencies) = used
                .iter_with_dependencies()
                .find(|(_, object, _)| &object.resource_id == id)
                .unwrap();
            assert_eq!(
                dependencies,
                &StateDestroyDependencies::from_graph_projection(
                    [dependency.clone()],
                    StateDependencyKind::Value,
                )
            );
        }
        let crate::plan::PlanAdmissionError::KeptDeleteCycles(cycles) = plan
            .admit_with_kept(&schemas, &used, crate::delete_cycle::AdmissionPolicy::Apply)
            .unwrap_err()
        else {
            panic!("expected kept cycle")
        };
        let text = cycles.to_string();
        assert!(
            text.contains(concat!(
                "the current object of `mock.Test.a` -> the old object of `mock.Test.b` -> ",
                "the current object of `mock.Test.a`.\n",
                "The old object of `mock.Test.b` would be kept, because `mock.Test.e`",
            )),
            "{text}"
        );
        assert_eq!(text.matches("would be kept").count(), 1, "{text}");
        assert_eq!(cycles.into_plan_errors().len(), 1);
    }

    #[test]
    fn unrecorded_desired_value_edge_uses_only_matching_ignored_leaves() {
        let schemas = schemas();
        let r = resource("r", &[]).with_attribute("name", text("r2"));
        let e = resource("e", &["comment"]).with_attribute(
            "comment",
            Value::root_resource_ref("r", "identifier", vec![]),
        );
        let index = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&[
            r.clone(),
            e.clone(),
        ])
        .unwrap();
        let desired = [r, e.clone()]
            .into_iter()
            .map(|resource| index.resolve_resource(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        let r_id = desired[0].resolved_id();
        assert!(desired[1].value_dependencies().contains(&r_id));
        let rows = [PlanningStateRow::from_persisted(
            desired[1].resolved_id(),
            Some(AppliedIdentifier::new("e-id").unwrap()),
            PlanningCurrentKind::Applied,
            e.binding.clone(),
            Default::default(),
            Default::default(),
            Vec::new(),
        )]
        .into_iter()
        .collect::<PlanningStateRows>();
        assert!(rows[0].dependency_bindings().is_empty());
        let mut plan = Plan::new();
        delete(&mut plan, r_id.clone(), EffectGeneration::Current);
        plan.add(Effect::Create(desired[0].clone()));
        let authored = [UnresolvedResource::from_pre_resolve(e.clone())];
        for (observed, expected) in [(Some("old-id"), 1), (Some("other"), 0), (None, 1)] {
            let observations = observed.map(|value| {
                (
                    e.id.clone(),
                    SnapshotState::existing(e.id.clone(), [("comment".into(), text(value))]),
                )
            });
            let evidence = LiveReaders::new(
                &rows,
                observations.as_ref().map(|(id, state)| (id, state)),
                [],
                &desired,
                &authored,
                &RawSavedAttrs::default().lift(&schemas),
                &schemas,
                &plan,
            );
            let used = evidence
                .decide(&plan, &schemas, UsedObjectCheck::Build)
                .unwrap();
            assert_eq!(used.iter().count(), expected, "observed={observed:?}");
            if expected == 1 {
                let (_, notice) = used.iter().next().unwrap();
                assert_eq!(notice.resource_id, r_id);
                assert_eq!(
                    notice.readers,
                    [LiveReader {
                        resource_id: desired[1].resolved_id(),
                        usage: LiveReaderUsage::Ignored {
                            paths: vec![LiveReaderPath {
                                path: "comment".into(),
                                write_only: false,
                            }],
                        },
                    }]
                );
            }
        }
    }

    #[test]
    fn unfinished_create_uses_recorded_edges_instead_of_current_configuration() {
        let schemas = schemas();
        let r = resource("r", &[]).with_attribute("name", text("r2"));
        let e = resource("e", &["comment"]).with_attribute(
            "comment",
            Value::root_resource_ref("r", "identifier", vec![]),
        );
        let index = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&[
            r.clone(),
            e.clone(),
        ])
        .unwrap();
        let desired = [r, e.clone()]
            .into_iter()
            .map(|resource| index.resolve_resource(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        let r_id = desired[0].resolved_id();
        assert!(desired[1].value_dependencies().contains(&r_id));
        for recorded in [false, true] {
            let rows = [PlanningStateRow::from_persisted(
                desired[1].resolved_id(),
                Some(AppliedIdentifier::new("e-id").unwrap()),
                PlanningCurrentKind::CreateInFlight,
                e.binding.clone(),
                Default::default(),
                if recorded {
                    StateDestroyDependencies::from_graph_projection(
                        [r_id.clone()],
                        StateDependencyKind::Value,
                    )
                } else {
                    Default::default()
                },
                Vec::new(),
            )]
            .into_iter()
            .collect();
            for snapshot in [false, true] {
                let old = old_object("r", "old-id", EffectGeneration::Current, "r", None);
                let mut plan = Plan::new();
                if snapshot {
                    plan.add_delete(old);
                } else {
                    plan.add(old.to_delete_effect());
                }
                plan.add(Effect::Create(desired[0].clone()));
                let evidence = readers(&rows, &HashMap::new(), &desired, &schemas, &plan);
                let result = evidence.decide(&plan, &schemas, UsedObjectCheck::Build);
                if recorded && !snapshot {
                    let errors = result.err().unwrap();
                    assert_eq!(errors.len(), 1);
                    assert!(matches!(
                        errors[0].kind,
                        PlanErrorKind::MissingDeleteSnapshot
                    ));
                } else {
                    let used = result.unwrap();
                    assert_eq!(used.iter().count(), usize::from(recorded));
                    if recorded {
                        assert!(matches!(
                            used.iter().next().unwrap().1.readers[0].usage,
                            LiveReaderUsage::UnfinishedCreate,
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn configuration_only_value_edge_does_not_extend_kept_object_closure() {
        let schemas = schemas();
        let r = resource("r", &[]).with_attribute(
            "comment",
            Value::root_resource_ref("v", "identifier", vec![]),
        );
        let v = resource("v", &[]);
        let e = resource("e", &["comment"]);
        let index = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&[
            r.clone(),
            v.clone(),
            e.clone(),
        ])
        .unwrap();
        let desired = [r.clone(), v, e.clone()]
            .into_iter()
            .map(|resource| index.resolve_resource(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        let (r_id, v_id) = (desired[0].resolved_id(), desired[1].resolved_id());
        assert!(desired[0].value_dependencies().contains(&v_id));
        let rows = [
            row(
                &e,
                &r_id,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
            PlanningStateRow::from_persisted(
                r_id.clone(),
                Some(AppliedIdentifier::new("r-old").unwrap()),
                PlanningCurrentKind::Applied,
                r.binding.clone(),
                Default::default(),
                Default::default(),
                Vec::new(),
            ),
        ]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let mut old = old_object("r", "r-old", EffectGeneration::Current, "r", None);
        old.previous_attributes
            .insert("comment".into(), text("v-old"));
        let mut plan = Plan::new();
        plan.add_delete(old);
        plan.add_delete(old_object(
            "v",
            "v-old",
            EffectGeneration::Current,
            "v",
            None,
        ));
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        let used = evidence
            .decide(&plan, &schemas, UsedObjectCheck::Build)
            .unwrap();
        assert_eq!(used.iter().count(), 1);
        assert_eq!(used.iter().next().unwrap().1.resource_id, r_id);
    }

    #[test]
    fn depends_on_only_edge_never_counts_as_live_value_use() {
        let schemas = schemas();
        let r = resource("r", &[]);
        let mut e = resource("e", &["comment"]);
        e.dependencies.depends_on = crate::parser::UnexpandedDependencies::new_for_test(vec![
            crate::parser::UnexpandedDependencyOperand::BareBinding(r.binding.clone().unwrap()),
        ]);
        let index = crate::resolved_graph::ExpandedBindingIndex::for_test_resources(&[
            r.clone(),
            e.clone(),
        ])
        .unwrap();
        let desired = [r, e.clone()]
            .into_iter()
            .map(|resource| index.resolve_resource(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        assert!(desired[1].value_dependencies().is_empty());
        assert!(
            desired[1]
                .explicit_dependencies()
                .contains(&desired[0].resolved_id())
        );
        let rows = [PlanningStateRow::from_persisted(
            desired[1].resolved_id(),
            Some(AppliedIdentifier::new("e-id").unwrap()),
            PlanningCurrentKind::Applied,
            e.binding.clone(),
            Default::default(),
            Default::default(),
            Vec::new(),
        )]
        .into_iter()
        .collect();
        let mut plan = Plan::new();
        delete(
            &mut plan,
            desired[0].resolved_id(),
            EffectGeneration::Current,
        );
        for observed in [true, false] {
            let observations = if observed {
                HashMap::from([(
                    e.id.clone(),
                    SnapshotState::existing(e.id.clone(), [("comment".into(), text("old-id"))]),
                )])
            } else {
                HashMap::new()
            };
            let used = readers(&rows, &observations, &desired, &schemas, &plan)
                .decide(&plan, &schemas, UsedObjectCheck::Build)
                .unwrap();
            assert!(used.is_empty(), "observed={observed}");
        }
    }

    #[test]
    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn released_reader_advice_requires_every_reader_to_be_safe() {
        use crate::{
            differ::{
                CascadeDependents, CascadeSource, ResolvedDeferredCreateTargets,
                create_plan_with_cascades,
            },
            parser::{
                UnexpandedDependencies, UnexpandedDependencyOperand, UntilPredicateAst, WaitBinding,
            },
            resource::{Current, DataSource, InterpolationPart, SecretPayload},
        };

        #[derive(Clone, Copy, Debug)]
        enum Case {
            UnignoredPath,
            OtherAttribute,
            RestOfMap,
            ExplicitDependency,
            UnignoredSecondReader,
            NewReader,
            GoneReader,
            UnfinishedCreate,
            ReplacedReader,
            KeptObject,
            UnreadKeptObject,
            WriteOnly,
            ProtectedSecret,
            Upper,
            Interpolation,
            MixedInterpolation,
            SecretReference,
            Coalesce,
            IgnoredMapOtherRoot,
            IgnoredMapSecret,
            ForChild,
            ForMember,
            UnboundForChild,
            ModuleChild,
            ThroughDataSource,
            OtherDataSourceAttribute,
            ThroughWait,
            AuthoredCreateBeforeDestroy,
            Eligible,
            Anonymous,
            EligibleUpdate,
            TwoIgnoredPaths,
            EmptyIgnoredString,
            MissingIgnoredString,
            NonStringIgnoredValue,
            TwoEligibleReaders,
        }

        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            ResourceSchema::new("Test")
                .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::optional("replacement_key", AttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
                .attribute(AttributeSchema::optional("parent", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::optional("password", AttributeType::string())
                        .write_only()
                        .build(),
                )
                .attribute(
                    AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                        .build(),
                )
                .attribute(
                    AttributeSchema::provider_populated("identifier", AttributeType::string())
                        .build(),
                )
                .with_unique_name_attribute("name")
                .validate()
                .unwrap(),
        );
        schemas.insert(
            "mock",
            ResourceSchema::new("Lookup")
                .as_data_source()
                .attribute(AttributeSchema::optional("input", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::provider_populated("identifier", AttributeType::string())
                        .build(),
                )
                .validate()
                .unwrap(),
        );

        for case in [
            Case::UnignoredPath,
            Case::OtherAttribute,
            Case::RestOfMap,
            Case::ExplicitDependency,
            Case::UnignoredSecondReader,
            Case::NewReader,
            Case::GoneReader,
            Case::UnfinishedCreate,
            Case::ReplacedReader,
            Case::KeptObject,
            Case::UnreadKeptObject,
            Case::WriteOnly,
            Case::ProtectedSecret,
            Case::Upper,
            Case::Interpolation,
            Case::MixedInterpolation,
            Case::SecretReference,
            Case::Coalesce,
            Case::IgnoredMapOtherRoot,
            Case::IgnoredMapSecret,
            Case::ForChild,
            Case::ForMember,
            Case::UnboundForChild,
            Case::ModuleChild,
            Case::ThroughDataSource,
            Case::OtherDataSourceAttribute,
            Case::ThroughWait,
            Case::AuthoredCreateBeforeDestroy,
            Case::Eligible,
            Case::Anonymous,
            Case::EligibleUpdate,
            Case::TwoIgnoredPaths,
            Case::EmptyIgnoredString,
            Case::MissingIgnoredString,
            Case::NonStringIgnoredValue,
            Case::TwoEligibleReaders,
        ] {
            let reference = || Value::root_resource_ref("r", "identifier", vec![]);
            let mut r = resource("r", &[])
                .with_attribute("name", text("r"))
                .with_attribute("replacement_key", text("k2"))
                .with_attribute("comment", text("ready"));
            let identity = match case {
                Case::ForChild => "es[0]",
                Case::ForMember => "es.a",
                Case::UnboundForChild => "anonymous-e",
                Case::ModuleChild => "m.e",
                _ => "e",
            };
            let mut e = resource(identity, &["comment"])
                .with_attribute("name", text("e"))
                .with_attribute("replacement_key", text("k1"))
                .with_attribute("comment", reference());
            let mut extra = Vec::new();
            let mut data_sources = Vec::new();
            let mut waits = Vec::new();
            let mut observed = BTreeMap::from([
                ("name".into(), text::<crate::resource::SnapshotLeaf>("e")),
                ("replacement_key".into(), text("k1")),
                ("comment".into(), text("private-observed")),
                ("identifier".into(), text("e-id")),
            ]);
            if matches!(case, Case::MixedInterpolation | Case::IgnoredMapOtherRoot) {
                extra.push(
                    resource("u", &[])
                        .with_attribute("name", text("u2"))
                        .with_attribute("replacement_key", text("k2")),
                );
            }
            match case {
                Case::UnignoredPath => e.directives.ignore_changes.clear(),
                Case::OtherAttribute => {
                    e.attributes.insert("parent".into(), reference());
                    observed.insert("parent".into(), text("private-observed"));
                }
                Case::TwoIgnoredPaths => {
                    e.attributes.insert("parent".into(), reference());
                    e.directives
                        .ignore_changes
                        .extend(resource("e", &["parent"]).directives.ignore_changes);
                    observed.insert("parent".into(), text("private-observed"));
                }
                Case::EligibleUpdate => {
                    e.attributes.insert(
                        "tags".into(),
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                            "label".into(),
                            text("after"),
                        )]))),
                    );
                    observed.insert(
                        "tags".into(),
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                            "label".into(),
                            text("before"),
                        )]))),
                    );
                }
                Case::RestOfMap => {
                    e.attributes.insert(
                        "tags".into(),
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                            ("ignored".into(), reference()),
                            ("active".into(), reference()),
                        ]))),
                    );
                    e.directives.ignore_changes.push(ParsedIgnorePath::new(vec![
                        ParsedIgnorePathSegment::Attribute("tags".into()),
                        ParsedIgnorePathSegment::MapKey("ignored".into()),
                    ]));
                    observed.insert(
                        "tags".into(),
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                            ("ignored".into(), text("private-observed")),
                            ("active".into(), text("private-observed")),
                        ]))),
                    );
                }
                Case::ExplicitDependency => {
                    e.dependencies.depends_on = UnexpandedDependencies::new_for_test(vec![
                        UnexpandedDependencyOperand::BareBinding(r.binding.clone().unwrap()),
                    ]);
                }
                Case::UnignoredSecondReader | Case::TwoEligibleReaders => {
                    extra.push(
                        resource(
                            "f",
                            if matches!(case, Case::TwoEligibleReaders) {
                                &["comment"]
                            } else {
                                &[]
                            },
                        )
                        .with_attribute("name", text("f"))
                        .with_attribute("comment", reference()),
                    );
                }
                Case::ReplacedReader => {
                    e.attributes.insert("replacement_key".into(), text("k2"));
                    e.attributes.insert("name".into(), text("e2"));
                }
                Case::KeptObject | Case::UnreadKeptObject => {
                    observed.insert("comment".into(), text("r-old"));
                }
                Case::WriteOnly => {
                    e.attributes.shift_remove("comment");
                    e.attributes.insert("password".into(), reference());
                    e.directives.ignore_changes =
                        resource("e", &["password"]).directives.ignore_changes;
                    observed.remove("comment");
                }
                Case::ProtectedSecret => {
                    let secret: Value = Value::Deferred(crate::resource::DeferredValue::Secret(
                        SecretPayload::from_observation(text("private-observed")),
                    ));
                    observed.insert(
                        "comment".into(),
                        crate::value::redact_secrets_in_value(&secret).unwrap(),
                    );
                }
                Case::Upper => {
                    e.attributes.insert(
                        "comment".into(),
                        Value::Deferred(DeferredValue::FunctionCall {
                            name: crate::builtins::BuiltinFunction::upper,
                            args: vec![reference().try_into().unwrap()],
                            source_line: Default::default(),
                        }),
                    );
                }
                Case::Interpolation | Case::MixedInterpolation => {
                    let mut parts = vec![
                        InterpolationPart::Literal("prefix/".into()),
                        InterpolationPart::Expr(reference()),
                    ];
                    if matches!(case, Case::MixedInterpolation) {
                        parts.push(InterpolationPart::Expr(Value::root_resource_ref(
                            "u",
                            "identifier",
                            vec![],
                        )));
                    }
                    e.attributes.insert(
                        "comment".into(),
                        Value::Deferred(DeferredValue::Interpolation(parts)),
                    );
                }
                Case::SecretReference => {
                    e.attributes.insert(
                        "comment".into(),
                        Value::Deferred(DeferredValue::Secret(SecretPayload::from_observation(
                            reference(),
                        ))),
                    );
                }
                Case::Coalesce => {
                    e.attributes.insert(
                        "comment".into(),
                        Value::Deferred(DeferredValue::Coalesce {
                            value: Box::new(reference()),
                            default: Box::new(text("fallback")),
                        }),
                    );
                }
                Case::IgnoredMapOtherRoot | Case::IgnoredMapSecret => {
                    e.attributes.shift_remove("comment");
                    observed.remove("comment");
                    e.directives.ignore_changes =
                        resource("e", &["tags"]).directives.ignore_changes;
                    let q = if matches!(case, Case::IgnoredMapSecret) {
                        Value::Deferred(DeferredValue::Secret(SecretPayload::from_observation(
                            text("private-secret"),
                        )))
                    } else {
                        Value::root_resource_ref("u", "identifier", vec![])
                    };
                    e.attributes.insert(
                        "tags".into(),
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                            ("p".into(), reference()),
                            ("q".into(), q),
                        ]))),
                    );
                    observed.insert(
                        "tags".into(),
                        Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                            ("p".into(), text("private-observed")),
                            (
                                "q".into(),
                                text(if matches!(case, Case::IgnoredMapSecret) {
                                    "public-observed"
                                } else {
                                    "u-old"
                                }),
                            ),
                        ]))),
                    );
                }
                Case::UnboundForChild => {
                    use crate::resource::{
                        ForLoopElement, LegacyLoopAddress, LoopElementOrigin, LoopKind,
                        LoopOriginKind, LoopProvenance, LoopSource,
                    };
                    e.binding = None;
                    e.loop_provenance = LoopProvenance::direct(LoopElementOrigin::new(
                        LoopOriginKind::For {
                            element: ForLoopElement::Index(0),
                        },
                        LoopSource::authored(
                            std::path::Path::new("main.crn"),
                            crate::parser::SourceSpan::dummy(),
                            "for item in ['e']",
                            LoopKind::For,
                        ),
                        LegacyLoopAddress::new("_for0[0]"),
                    ));
                }
                Case::ModuleChild => {
                    use crate::resource::{
                        CompositionCall, CompositionCallPath, ModuleInstanceScope, ModuleSource,
                    };
                    e.module_source = Some(ModuleSource::expanded_module(
                        "shared",
                        "m",
                        ModuleInstanceScope::for_call("shared", Some("m"), "m"),
                        CompositionCallPath::direct(CompositionCall {
                            id: crate::parser::ModuleCallId::test_dummy_in("main.crn"),
                            module_name: "shared".into(),
                            binding: Some(crate::resource::absolute_binding_address_for_test("m")),
                            instance: "m".into(),
                            module_source: Some("./shared".into()),
                            module_directory: None,
                            loop_origin: None,
                        }),
                    ));
                }
                Case::ThroughDataSource | Case::OtherDataSourceAttribute => {
                    let mut source = DataSource::with_provider("mock", "Lookup", "lookup", None)
                        .with_attribute(
                            "input",
                            if matches!(case, Case::ThroughDataSource) {
                                reference()
                            } else {
                                text("independent")
                            },
                        );
                    source.binding =
                        Some(crate::resource::absolute_binding_address_for_test("lookup"));
                    data_sources.push(source);
                    e.attributes.insert(
                        if matches!(case, Case::ThroughDataSource) {
                            "comment".into()
                        } else {
                            observed.insert("parent".into(), text("r-old"));
                            "parent".into()
                        },
                        Value::root_resource_ref("lookup", "identifier", vec![]),
                    );
                }
                Case::ThroughWait => {
                    waits.push(WaitBinding {
                        binding: crate::resource::absolute_binding_address_for_test("ready"),
                        target: r.binding.clone().unwrap(),
                        until_raw: "r.comment == 'ready'".into(),
                        until_predicate: UntilPredicateAst {
                            root: r.binding.clone().unwrap(),
                            attribute_segments: vec!["comment".into()],
                            rhs: crate::wait::WaitRhs::literal(
                                serde_json::from_value(serde_json::json!("'ready'")).unwrap(),
                            ),
                        },
                        timeout_secs: Some(1),
                        depends_on: Default::default(),
                        line: 1,
                        declaration: Default::default(),
                    });
                    e.attributes.insert(
                        "comment".into(),
                        Value::root_resource_ref("ready", "identifier", vec![]),
                    );
                }
                Case::AuthoredCreateBeforeDestroy => r.directives.create_before_destroy = true,
                Case::EmptyIgnoredString => {
                    observed.insert("comment".into(), text(""));
                }
                Case::MissingIgnoredString => {
                    observed.remove("comment");
                }
                Case::NonStringIgnoredValue => {
                    observed.insert(
                        "comment".into(),
                        Value::Concrete(ConcreteValue::Bool(false)),
                    );
                }
                Case::Anonymous => e.binding = None,
                Case::ForChild | Case::ForMember => {
                    assert!(e.loop_provenance.is_empty());
                    e.binding = Some(crate::resource::absolute_binding_address_for_test(identity));
                }
                Case::NewReader | Case::GoneReader | Case::UnfinishedCreate | Case::Eligible => {}
            }
            let r_id = ResolvedResourceId::new(r.id.clone());
            let mut raw = vec![r.clone(), e.clone()];
            raw.extend(extra.iter().cloned());
            let graph = crate::resolved_graph::resolve_expanded_graph(
                crate::parser::ExpandedParsedFile {
                    resources: raw.clone(),
                    data_sources: data_sources.clone(),
                    wait_bindings: waits.clone(),
                    ..Default::default()
                }
                .into(),
            )
            .unwrap();
            let canonical = raw
                .iter()
                .cloned()
                .map(|mut resource| {
                    for attribute in ["comment", "parent", "password"] {
                        if resource
                            .get_attr(attribute)
                            .is_some_and(|value| matches!(value, Value::Deferred(_)))
                        {
                            resource.attributes.insert(attribute.into(), text("r-old"));
                        }
                    }
                    if let Some(Value::Concrete(ConcreteValue::Map(tags))) =
                        resource.attributes.get_mut("tags")
                    {
                        for value in tags.values_mut() {
                            if matches!(value, Value::Deferred(_)) {
                                *value = text(if value.ref_binding() == Some("u") {
                                    "u-old"
                                } else {
                                    "r-old"
                                });
                            }
                        }
                    }
                    resource
                })
                .collect::<Vec<_>>();
            let desired = canonical
                .iter()
                .cloned()
                .zip(raw.iter().cloned())
                .map(|(canonical, authored)| {
                    graph
                        .resolve_resource_with_dependency_source(canonical, authored, &schemas)
                        .unwrap()
                })
                .collect::<Vec<_>>();
            let data_values = crate::data_source_value::DataSourceValues::from_data_sources(
                &data_sources,
                |_| crate::data_source_value::DataSourceValue::deferred_to_apply(Vec::new()),
            );
            let sources = data_sources
                .into_iter()
                .map(|source| graph.resolve_data_source(source).unwrap())
                .collect::<Vec<_>>();
            let waits = waits
                .iter()
                .map(|wait| graph.resolve_wait_binding(wait).unwrap())
                .collect::<Vec<_>>();
            let r_state = SnapshotState::existing(
                r.id.clone(),
                [
                    ("name".into(), text("r")),
                    ("replacement_key".into(), text("k1")),
                    ("comment".into(), text("ready")),
                    ("identifier".into(), text("r-old")),
                ],
            )
            .with_identifier("r-old");
            let mut snapshots = HashMap::from([(r.id.clone(), r_state)]);
            let mut rows = vec![PlanningStateRow::from_persisted(
                r_id.clone(),
                Some(AppliedIdentifier::new("r-old").unwrap()),
                PlanningCurrentKind::Applied,
                r.binding.clone(),
                Default::default(),
                Default::default(),
                Vec::new(),
            )];
            if !matches!(case, Case::NewReader) {
                rows.push(row(
                    &e,
                    &r_id,
                    if matches!(case, Case::UnfinishedCreate) {
                        PlanningCurrentKind::CreateInFlight
                    } else {
                        PlanningCurrentKind::Applied
                    },
                    StateDependencyKind::Value,
                ));
                let state = if matches!(case, Case::GoneReader) {
                    SnapshotState::not_found(e.id.clone())
                } else {
                    SnapshotState::existing(e.id.clone(), observed.clone())
                        .with_identifier("e-id")
                        .with_dependency_bindings(StateDestroyDependencies::from_graph_projection(
                            [r_id.clone()],
                            StateDependencyKind::Value,
                        ))
                };
                snapshots.insert(e.id.clone(), state);
            }
            for other in &extra {
                if matches!(case, Case::MixedInterpolation | Case::IgnoredMapOtherRoot) {
                    rows.push(PlanningStateRow::from_persisted(
                        ResolvedResourceId::new(other.id.clone()),
                        Some(AppliedIdentifier::new("u-old").unwrap()),
                        PlanningCurrentKind::Applied,
                        other.binding.clone(),
                        Default::default(),
                        Default::default(),
                        Vec::new(),
                    ));
                    snapshots.insert(
                        other.id.clone(),
                        SnapshotState::existing(
                            other.id.clone(),
                            [
                                ("name".into(), text("u")),
                                ("replacement_key".into(), text("k1")),
                            ],
                        )
                        .with_identifier("u-old"),
                    );
                    continue;
                }
                rows.push(row(
                    other,
                    &r_id,
                    PlanningCurrentKind::Applied,
                    StateDependencyKind::Value,
                ));
                snapshots.insert(
                    other.id.clone(),
                    SnapshotState::existing(
                        other.id.clone(),
                        [
                            ("name".into(), text("f")),
                            ("comment".into(), text("private-observed")),
                        ],
                    )
                    .with_identifier("f-id")
                    .with_dependency_bindings(
                        StateDestroyDependencies::from_graph_projection(
                            [r_id.clone()],
                            StateDependencyKind::Value,
                        ),
                    ),
                );
            }
            let saved = RawSavedAttrs::from_decoded_values_for_test(HashMap::from([(
                e.id.clone(),
                if matches!(case, Case::WriteOnly) {
                    let mut attributes = observed;
                    attributes.insert("password".into(), text("private-observed"));
                    attributes
                } else {
                    observed
                },
            )]))
            .lift(&schemas);
            let mut current = snapshots
                .iter()
                .map(|(id, state)| (id.clone(), Current::from_snapshot(state.clone())))
                .collect::<HashMap<_, _>>();
            if matches!(case, Case::UnfinishedCreate) {
                let pending = crate::provider::CreateAttempt::new(e.id.clone())
                    .0
                    .pending(
                        crate::provider::PendingToken::new("private-token"),
                        crate::provider::Sent::AllRequestAttributes,
                        1,
                    )
                    .persist(Default::default(), Default::default());
                current.insert(e.id.clone(), Current::create_in_flight(pending));
                snapshots.remove(&e.id);
            }
            let (planning_schemas, provider) = crate::provider::comparison_fixture_for_test(
                &schemas,
                desired.iter().map(|resource| &resource.id),
            );
            let inputs = crate::resource::into_plan_input_current_map(
                current.clone(),
                &planning_schemas,
                &raw,
            );
            let plan_desired =
                crate::resource::plan_input_desired_resources(&desired, &planning_schemas);
            let cascade_sources = canonical
                .iter()
                .zip(raw.iter().cloned())
                .map(|(canonical, authored)| {
                    CascadeSource::new(canonical, authored, &graph, &planning_schemas).unwrap()
                })
                .collect::<Vec<_>>();
            let desired_ids = desired
                .iter()
                .map(ResolvedResource::resolved_id)
                .collect::<Vec<_>>();
            let plan = create_plan_with_cascades(
                &plan_desired,
                CascadeDependents::new(
                    &cascade_sources,
                    ResolvedDeferredCreateTargets::default(),
                    &data_values,
                ),
                &sources,
                &provider,
                crate::differ::PlanPriorStates::new(&inputs, &crate::differ::Orphans::new()),
                &HashMap::new(),
                &planning_schemas,
                &saved,
                &HashMap::new(),
                &waits,
                &std::collections::HashSet::new(),
                &crate::identifier::OtherInstanceMatches::empty(),
                &crate::references::prepare_empty_for_tests(),
            )
            .unwrap()
            .finish(&desired_ids, |_| {});
            if matches!(case, Case::IgnoredMapOtherRoot) {
                assert!(plan.effects().iter().any(|effect| {
                    matches!(effect, Effect::Create(resource) if resource.id == extra[0].id)
                }));
                assert!(plan.effects().iter().any(|effect| {
                    matches!(effect, Effect::Delete { id, .. } if id.as_inner() == &extra[0].id)
                }));
            }
            if matches!(case, Case::EligibleUpdate) {
                assert!(
                    plan.effects()
                        .iter()
                        .any(|effect| matches!(effect, Effect::Update { to, .. } if to.id == e.id)),
                    "{case:?}: the reader must have an in-place update",
                );
            }
            if matches!(case, Case::UnreadKeptObject) {
                snapshots.remove(&e.id);
            }
            let missing = if matches!(case, Case::GoneReader) {
                vec![e.id.clone()]
            } else {
                Vec::new()
            };
            let authored = raw
                .into_iter()
                .map(UnresolvedResource::from_pre_resolve)
                .collect::<Vec<_>>();
            let evidence = LiveReaders::new(
                &rows.into_iter().collect(),
                snapshots.iter(),
                &missing,
                &desired,
                &authored,
                &saved,
                &schemas,
                &plan,
            );
            let failure = plan
                .check_inputs_with_types(&schemas, &current, &InputTypeContext::empty(), &evidence)
                .err()
                .unwrap_or_else(|| panic!("{case:?}: same-name replacement must stop"));
            assert_eq!(
                failure.errors().len(),
                1,
                "{case:?}: {:?}",
                failure.errors()
            );
            assert!(
                failure.errors().iter().any(|error| {
                    error.resource_id == r.id
                        && match case {
                            Case::KeptObject | Case::UnreadKeptObject | Case::UnfinishedCreate => {
                                matches!(
                                    &error.kind,
                                    PlanErrorKind::KeptObjectNameConflict(
                                        _,
                                        CreateBeforeDestroyError::UnchangedUniqueName(_),
                                    )
                                )
                            }
                            Case::AuthoredCreateBeforeDestroy => {
                                matches!(&error.kind, PlanErrorKind::UnchangedUniqueName(_))
                            }
                            _ => matches!(
                                &error.kind,
                                PlanErrorKind::CreateBeforeDestroyRequiredByDependent {
                                    cause: CreateBeforeDestroyError::UnchangedUniqueName(_),
                                    ..
                                }
                            ),
                        }
                }),
                "{case:?}: {:?}",
                failure.errors(),
            );
            let rendered = failure
                .errors()
                .iter()
                .map(|error| {
                    error
                        .display_with_project_dir(std::path::Path::new("."))
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !rendered.contains("private-observed"),
                "{case:?}: {rendered}"
            );
            assert!(!rendered.contains("private-token"), "{case:?}: {rendered}");
            assert!(!rendered.contains("private-secret"), "{case:?}: {rendered}");
            if matches!(
                case,
                Case::Eligible
                    | Case::Anonymous
                    | Case::EligibleUpdate
                    | Case::TwoIgnoredPaths
                    | Case::TwoEligibleReaders
            ) {
                let expected = if matches!(case, Case::TwoEligibleReaders) {
                    &["e", "f"][..]
                } else {
                    &["e"][..]
                };
                for reader in expected {
                    let (paths, value, reference, verb, check, ignored) =
                        if matches!(case, Case::TwoIgnoredPaths) {
                            (
                                "`comment`, `parent`",
                                "values",
                                "references",
                                "are",
                                "Check those values first: if one",
                                "they",
                            )
                        } else {
                            (
                                "`comment`",
                                "value",
                                "reference",
                                "is",
                                "Check that value first: if it",
                                "`comment`",
                            )
                        };
                    let advice = format!(
                        "If `mock.Test.{reader}` no longer uses `mock.Test.r`, write the {value} that the real resource has at {paths} \
                         instead of the {reference}, and apply. {check} is still a value of `mock.Test.r`, such as its identifier, \
                         even in another spelling, do not write it, because the apply would then delete a resource that is in use. The {value} {verb} not sent, because {ignored} {verb} in `ignore_changes`. \
                         You can write the {reference} again after the apply."
                    );
                    assert_eq!(rendered.matches(&advice).count(), 1, "{case:?}: {rendered}");
                }
                assert_eq!(
                    rendered
                        .matches("no longer uses `mock.Test.r`, write the")
                        .count(),
                    expected.len(),
                    "{case:?}: {rendered}"
                );
            } else {
                for phrase in [
                    "no longer uses",
                    "write the value that the real resource has",
                    "The value is not sent",
                    "You can write the reference again",
                ] {
                    assert!(!rendered.contains(phrase), "{case:?}: {rendered}");
                }
            }
        }
    }

    #[test]
    fn ignored_reader_observed_present_uses_only_matching_values() {
        let schemas = schemas();
        let r = ResolvedResource::resolve_raw_fixture(resource("r", &[]), &schemas).unwrap();
        let e = resource("e", &["comment"]);
        let rows = [row(
            &e,
            &r.resolved_id(),
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let desired = [
            r,
            ResolvedResource::resolve_raw_fixture(e.clone(), &schemas).unwrap(),
        ];
        let mut plan = Plan::new();
        plan.add_delete(old_object(
            "r",
            "r-old",
            EffectGeneration::Current,
            "r",
            None,
        ));
        for (value, expected) in [("r-old", 1), ("external", 0)] {
            let observations = HashMap::from([(
                e.id.clone(),
                SnapshotState::existing(e.id.clone(), [("comment".into(), text(value))]),
            )]);
            for check in [UsedObjectCheck::Build, UsedObjectCheck::SavedReplay] {
                let result = readers(&rows, &observations, &desired, &schemas, &plan)
                    .decide(&plan, &schemas, check);
                if expected == 1 && matches!(check, UsedObjectCheck::SavedReplay) {
                    assert!(matches!(
                        result.err().unwrap()[0].kind,
                        PlanErrorKind::SavedObjectStillUsed(_)
                    ));
                } else {
                    assert_eq!(result.unwrap().iter().count(), expected);
                }
            }
        }
    }

    #[test]
    fn ignored_reader_observed_gone_does_not_use_objects_or_require_delete_snapshots() {
        let schemas = schemas();
        let r = ResolvedResource::resolve_raw_fixture(resource("r", &[]), &schemas).unwrap();
        let e = resource("e", &["comment"]);
        let rows = [row(
            &e,
            &r.resolved_id(),
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(e.id.clone(), SnapshotState::not_found(e.id.clone()))]);
        let confirmed_missing = [e.id.clone()];
        let desired = [
            r,
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        ];
        for snapshot in [false, true] {
            for current in [false, true] {
                let old = old_object(
                    "r",
                    "r-old",
                    if current {
                        EffectGeneration::Current
                    } else {
                        EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique())
                    },
                    "r",
                    None,
                );
                let mut plan = Plan::new();
                if snapshot {
                    plan.add_delete(old);
                } else {
                    plan.add(old.to_delete_effect());
                }
                for desired in [desired.as_slice(), &desired[1..]] {
                    let evidence = LiveReaders::new(
                        &rows,
                        observations.iter(),
                        &confirmed_missing,
                        desired,
                        &[],
                        &RawSavedAttrs::default().lift(&schemas),
                        &schemas,
                        &plan,
                    );
                    assert!(matches!(
                        evidence.readers[0].observation,
                        ReaderObservation::Gone
                    ));
                    for check in [UsedObjectCheck::Build, UsedObjectCheck::SavedReplay] {
                        assert!(evidence.decide(&plan, &schemas, check).unwrap().is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn ignored_reader_absent_snapshot_without_read_proof_fails_closed() {
        let schemas = schemas();
        let r = ResolvedResource::resolve_raw_fixture(resource("r", &[]), &schemas).unwrap();
        let e = resource("e", &["comment"]);
        let rows = [row(
            &e,
            &r.resolved_id(),
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(e.id.clone(), SnapshotState::not_found(e.id.clone()))]);
        let desired = [
            r,
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        ];
        let mut plan = Plan::new();
        plan.add_delete(old_object(
            "r",
            "r-old",
            EffectGeneration::Current,
            "r",
            None,
        ));
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        assert!(matches!(
            evidence.readers[0].observation,
            ReaderObservation::NotRead
        ));
        let used = evidence
            .decide(&plan, &schemas, UsedObjectCheck::Build)
            .unwrap();
        assert_eq!(used.iter().count(), 1);
        assert_eq!(
            used.iter().next().unwrap().1.resource_id,
            desired[0].resolved_id()
        );
        let errors = evidence
            .decide(&plan, &schemas, UsedObjectCheck::SavedReplay)
            .err()
            .unwrap();
        assert!(matches!(
            errors[0].kind,
            PlanErrorKind::SavedObjectStillUsed(_)
        ));
    }

    #[test]
    fn ignored_reader_without_observation_fails_closed() {
        let schemas = schemas();
        let r = ResolvedResource::resolve_raw_fixture(resource("r", &[]), &schemas).unwrap();
        let e = resource("e", &["comment"]);
        let rows = [row(
            &e,
            &r.resolved_id(),
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let desired = [
            r,
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        ];
        let mut plan = Plan::new();
        plan.add_delete(old_object(
            "r",
            "r-old",
            EffectGeneration::Current,
            "r",
            None,
        ));
        let used = readers(&rows, &HashMap::new(), &desired, &schemas, &plan)
            .decide(&plan, &schemas, UsedObjectCheck::Build)
            .unwrap();
        assert_eq!(used.iter().count(), 1);
        assert_eq!(
            used.iter().next().unwrap().1.readers[0].resource_id,
            desired[1].resolved_id()
        );
    }

    #[test]
    fn moved_deposed_object_uses_every_move_authority() {
        use crate::effect::{DeferredChildOp, DeferredCreatePayload, MoveEdge};
        use crate::parser::{DeferredForExpression, DeferredForTarget, ForBinding};
        use crate::resource::LoopSlot;
        let schemas = schemas();
        let old = ResolvedResourceId::new(resource("r", &[]).id);
        let r = ResolvedResource::resolve_raw_fixture(resource("rr", &[]), &schemas).unwrap();
        let e = resource("e", &["comment"]);
        let rows = [row(
            &e,
            &old,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let desired = [
            r.clone(),
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        ];
        for absorbed in [false, true] {
            let mut plan = Plan::new();
            let movement = MoveEdge::for_test(old.clone(), r.resolved_id(), None);
            if absorbed {
                let template = DeferredForExpression::new(
                    None,
                    1,
                    "for item in upstream.items".into(),
                    DeferredForTarget::bound(crate::resource::absolute_binding_address_for_test(
                        "items",
                    ))
                    .unwrap(),
                    Value::root_resource_ref("upstream", "items", vec![]),
                    ForBinding::Simple("item".into()),
                    Resource::<crate::resource::ModuleSource, LoopSlot>::with_provider(
                        "mock", "Test", "items", None,
                    ),
                );
                let mut payload: DeferredCreatePayload =
                    crate::test_support::compiled_loop(Box::new(template));
                payload.takeovers.push(DeferredChildOp::Move(movement));
                plan.add(Effect::DeferredCreate(payload));
            } else {
                plan.add(Effect::Move(movement));
            }
            plan.add_delete(old_object(
                "r",
                "r-old",
                EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
                "r",
                None,
            ));
            let used = readers(&rows, &observations, &desired, &schemas, &plan)
                .decide(&plan, &schemas, UsedObjectCheck::Build)
                .unwrap();
            let (key, notice) = used.iter().next().unwrap();
            assert_eq!(key.id(), old.as_inner());
            assert_eq!(notice.resource_id, r.resolved_id());
        }
    }

    #[test]
    fn replacement_checks_kept_generation_name_in_both_orders() {
        let schemas = schemas();
        for create_first in [false, true] {
            let mut target = resource("r", &[]).with_attribute("name", text("taken"));
            target.directives.create_before_destroy = create_first;
            let target = ResolvedResource::resolve_raw_fixture(target, &schemas).unwrap();
            let e = resource("e", &["comment"]);
            let rows = [row(
                &e,
                &target.resolved_id(),
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            )]
            .into_iter()
            .collect();
            let observations = HashMap::from([(
                e.id.clone(),
                SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
            )]);
            let desired = [
                target.clone(),
                ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
            ];
            let mut plan = Plan::new();
            plan.add_delete(old_object(
                "r",
                "r-current",
                EffectGeneration::Current,
                "current",
                None,
            ));
            plan.add_delete(old_object(
                "r",
                "r-old",
                EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
                "taken",
                None,
            ));
            plan.add(Effect::Create(target));
            let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
            let failure = FinalizedPlan::new(plan)
                .check_inputs_with_types(
                    &schemas,
                    &HashMap::new(),
                    &InputTypeContext::empty(),
                    &evidence,
                )
                .unwrap_err();
            assert_eq!(failure.errors().len(), 1);
            assert!(matches!(
                &failure.errors()[0].kind,
                PlanErrorKind::KeptObjectNameConflict(..)
            ));
            let message = failure.errors()[0]
                .display_with_project_dir(std::path::Path::new("."))
                .to_string();
            assert!(message.contains("mock.Test.e"), "{message}");
            assert!(
                message.contains(concat!(
                    " Give the new definition another name or `name_prefix`.",
                    " To keep the name, first set the path to a value that does not come from `mock.Test.r`,",
                    " take it out of `ignore_changes`, and apply; then replace the resource.",
                )),
                "{message}"
            );
            assert!(!message.contains("create_before_destroy"), "{message}");
        }
    }

    #[test]
    fn kept_object_conflict_advice_uses_the_direct_reader() {
        let paths = vec![LiveReaderPath {
            path: "comment".into(),
            write_only: false,
        }];
        for cannot_coexist in [false, true] {
            let cause = if cannot_coexist {
                CreateBeforeDestroyError::ReplacementCannotCoexist(
                    crate::plan::ReplacementCannotCoexistError {
                        resource_type: "Test".into(),
                        resource_identity: "v".into(),
                    },
                )
            } else {
                CreateBeforeDestroyError::UnchangedUniqueName(
                    crate::plan::UnchangedUniqueNameError {
                        attribute: "name".into(),
                        value: "v".into(),
                    },
                )
            };
            for usage in [
                LiveReaderUsage::Ignored {
                    paths: paths.clone(),
                },
                LiveReaderUsage::UnfinishedCreate,
            ] {
                let direct = KeptObject {
                    resource_id: ResolvedResourceId::new(resource("v", &[]).id),
                    readers: vec![LiveReader {
                        resource_id: ResolvedResourceId::new(resource("e", &[]).id),
                        usage,
                    }],
                    disposition: KeptObjectDisposition::Kept,
                };
                let message = direct.conflict(&cause);
                let ignored_advice = if cannot_coexist {
                    " First"
                } else {
                    " Give the new definition another name or `name_prefix`. To keep the name, first"
                };
                if matches!(direct.readers[0].usage, LiveReaderUsage::Ignored { .. }) {
                    assert!(
                        message.ends_with(&format!(
                            "{ignored_advice} set the path to a value that does not come from `mock.Test.v`, take it out of `ignore_changes`, and apply; then replace the resource."
                        )),
                        "{message}"
                    );
                } else {
                    assert!(
                        message.ends_with(
                            " Restore the previous definition and apply to finish the create first."
                        ),
                        "{message}"
                    );
                }
                let unfinished =
                    matches!(direct.readers[0].usage, LiveReaderUsage::UnfinishedCreate);
                let chained = KeptObject {
                    readers: vec![LiveReader {
                        resource_id: ResolvedResourceId::new(resource("r", &[]).id),
                        usage: LiveReaderUsage::KeptObject {
                            paths: paths.clone(),
                            because: Box::new(direct.readers[0].clone()),
                        },
                    }],
                    ..direct
                };
                let message = chained.conflict(&cause);
                let advice = if cannot_coexist {
                    " Replace it after the old object of `mock.Test.r` is deleted."
                } else {
                    " Give the new definition another name or `name_prefix`, or replace it after the old object of `mock.Test.r` is deleted."
                };
                assert!(message.contains(advice), "{message}");
                if unfinished {
                    assert!(
                        message.ends_with(
                            " Restore the previous definition and apply to finish the create first."
                        ),
                        "{message}"
                    );
                }
                assert!(!message.contains("set the path"), "{message}");
                assert!(
                    !message.contains("take it out of `ignore_changes`"),
                    "{message}"
                );
                let mut mixed = chained;
                mixed.readers.push(LiveReader {
                    resource_id: ResolvedResourceId::new(resource("f", &[]).id),
                    usage: LiveReaderUsage::Ignored {
                        paths: paths.clone(),
                    },
                });
                let message = mixed.conflict(&cause);
                let advice = if cannot_coexist {
                    " Replace it after the old object of `mock.Test.r` is deleted."
                } else {
                    " The old object of `mock.Test.r` must be deleted first too."
                };
                assert!(
                    message.contains(&format!(
                        "{ignored_advice} set the path to a value that does not come from `mock.Test.v`, take it out of `ignore_changes`, and apply; then replace the resource.{advice}"
                    )),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn conflicting_type_kept_object_advice_does_not_suggest_renaming() {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            ResourceSchema::new("Test")
                .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
                .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        let r = ResolvedResource::resolve_raw_fixture(
            resource("r", &[]).with_attribute("name", text("new-name")),
            &schemas,
        )
        .unwrap();
        let e = resource("e", &["comment"]);
        let pending = resource("pending", &[]);
        let rows = [
            row(
                &e,
                &r.resolved_id(),
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
            row(
                &pending,
                &r.resolved_id(),
                PlanningCurrentKind::CreateInFlight,
                StateDependencyKind::Value,
            ),
        ]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let desired = [
            r.clone(),
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
            ResolvedResource::resolve_raw_fixture(pending, &schemas).unwrap(),
        ];
        let mut plan = Plan::new();
        plan.add_delete(old_object(
            "r",
            "r-old",
            EffectGeneration::Current,
            "old-name",
            None,
        ));
        plan.add(Effect::Create(r));
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        let failure = FinalizedPlan::new(plan)
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &evidence,
            )
            .unwrap_err();
        assert_eq!(failure.errors().len(), 1);
        let message = failure.errors()[0]
            .display_with_project_dir(std::path::Path::new("."))
            .to_string();
        for expected in [
            "objects of this type cannot exist at the same time",
            "mock.Test.e",
            "mock.Test.pending",
            "comment",
            concat!(
                " First set the path to a value that does not come from `mock.Test.r`,",
                " take it out of `ignore_changes`, and apply; then replace the resource.",
            ),
            "Restore the previous definition",
        ] {
            assert!(message.contains(expected), "{message}");
        }
        for misleading in [
            "same name",
            "another name",
            "name_prefix",
            "create_before_destroy",
        ] {
            assert!(!message.contains(misleading), "{message}");
        }
    }

    #[test]
    fn saved_replay_rejects_used_delete_even_when_the_row_is_removed() {
        let schemas = schemas();
        let e = resource("e", &["comment"]);
        let old = old_object(
            "r",
            "r-old",
            EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
            "r",
            None,
        );
        let rows = [row(
            &e,
            &old.id,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let desired = [ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap()];
        let mut plan = Plan::new();
        plan.add(Effect::Remove { id: old.id.clone() });
        plan.add_delete(old);
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        let built = evidence
            .decide(&plan, &schemas, UsedObjectCheck::Build)
            .unwrap();
        assert_eq!(built.iter().count(), 1);
        assert_eq!(
            built.iter().next().unwrap().1.disposition,
            KeptObjectDisposition::Forgotten,
        );
        let errors = evidence
            .decide(&plan, &schemas, UsedObjectCheck::SavedReplay)
            .err()
            .unwrap();
        assert_eq!(errors.len(), 1);
        assert!(matches!(
            errors[0].kind,
            PlanErrorKind::SavedObjectStillUsed(_)
        ));
    }

    #[test]
    fn saved_replay_rejects_used_current_and_deposed_deletes_with_or_without_definition() {
        let schemas = schemas();
        for defined in [false, true] {
            for current in [false, true] {
                let r =
                    ResolvedResource::resolve_raw_fixture(resource("r", &[]), &schemas).unwrap();
                let e = resource("e", &["comment"]);
                let rows = [row(
                    &e,
                    &r.resolved_id(),
                    PlanningCurrentKind::Applied,
                    StateDependencyKind::Value,
                )]
                .into_iter()
                .collect();
                let observations = HashMap::from([(
                    e.id.clone(),
                    SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
                )]);
                let mut desired = vec![ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap()];
                if defined {
                    desired.push(r);
                }
                let mut plan = Plan::new();
                plan.add_delete(old_object(
                    "r",
                    "r-old",
                    if current {
                        EffectGeneration::Current
                    } else {
                        EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique())
                    },
                    "r",
                    None,
                ));
                let wire: crate::plan::UnresolvedSavedPlan =
                    serde_json::from_value(serde_json::to_value(plan.to_snapshot()).unwrap())
                        .unwrap();
                let replay = wire
                    .resolve_for_replay(&schemas)
                    .unwrap()
                    .rehydrate_desired(
                        &HashMap::new(),
                        &HashMap::new(),
                        &HashMap::new(),
                        &crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test(
                            [],
                        ),
                    )
                    .unwrap()
                    .admit(&schemas)
                    .unwrap();
                let desired = desired
                    .into_iter()
                    .map(crate::resource::SavedResolvedResource::from)
                    .collect::<Vec<_>>();
                let evidence = readers_for_saved(&rows, &observations, &desired, &schemas, &replay);
                let failure = replay
                    .check_inputs_with_types(
                        &schemas,
                        &HashMap::new(),
                        &InputTypeContext::empty(),
                        &evidence,
                    )
                    .unwrap_err();
                assert_eq!(failure.errors().len(), 1);
                if defined {
                    assert!(matches!(
                        &failure.errors()[0].kind,
                        PlanErrorKind::SavedObjectStillUsed(_)
                    ));
                } else {
                    let PlanErrorKind::RemovedResourceStillUsed(usage) = &failure.errors()[0].kind
                    else {
                        panic!("expected removal diagnostic for an undefined object")
                    };
                    assert_eq!(usage.old, !current);
                    assert!(!usage.deferred_for);
                }
            }
        }
    }

    #[allow(clippy::iter_over_hash_type)] // Observations are reindexed by resource ID.
    fn readers_for_saved(
        rows: &PlanningStateRows,
        observations: &HashMap<ResourceId, SnapshotState>,
        desired: &[crate::resource::SavedResolvedResource],
        schemas: &SchemaRegistry,
        plan: &Plan<crate::resource::SavedModuleSource>,
    ) -> LiveReaders {
        LiveReaders::new(
            rows,
            observations.iter(),
            [],
            desired,
            &[],
            &RawSavedAttrs::default().lift(schemas),
            schemas,
            plan,
        )
    }

    #[test]
    fn admission_without_kept_objects_preserves_the_plan_and_order() {
        let schemas = schemas();
        for create_first in [false, true] {
            let mut r = resource("r", &[]).with_attribute("name", text("new-name"));
            r.directives.create_before_destroy = create_first;
            let mut plan = Plan::new();
            plan.add_delete(old_object(
                "r",
                "r-old",
                EffectGeneration::Current,
                "old-name",
                None,
            ));
            plan.add(Effect::Create(
                ResolvedResource::resolve_raw_fixture(r, &schemas).unwrap(),
            ));
            let expected = plan.clone().admit(&schemas).unwrap();
            let checked = FinalizedPlan::new(plan)
                .check_inputs(&schemas, &HashMap::new())
                .unwrap();
            assert_eq!(
                serde_json::to_value(&expected).unwrap(),
                serde_json::to_value(checked.plan()).unwrap()
            );
            assert_eq!(
                expected.admitted_effects().input_replacement_sites(),
                checked.admitted_effects().input_replacement_sites()
            );
            assert!(checked.kept_objects().is_empty());
        }
    }

    #[test]
    fn saved_removed_row_may_forget_used_generation_after_other_owner_disappears() {
        use crate::planning_state::{
            PlanningDeposedRow, StatePlanEdits, validate_saved_plan_objects,
        };
        let schemas = schemas();
        let old = old_object(
            "r",
            "r-old",
            EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
            "r",
            None,
        );
        let EffectGeneration::Deposed(key) = &old.generation else {
            unreachable!()
        };
        let e = resource("e", &["comment"]);
        let r = PlanningStateRow::from_persisted(
            old.id.clone(),
            None,
            PlanningCurrentKind::None,
            old.binding.clone(),
            Default::default(),
            Default::default(),
            vec![PlanningDeposedRow::from_persisted(
                key.clone(),
                old.identifier.as_str().into(),
                None,
                Default::default(),
                old.previous_attributes.clone(),
            )],
        );
        let owner = PlanningStateRow::from_persisted(
            ResolvedResourceId::new(resource("n", &[]).id),
            Some(old.identifier.clone()),
            PlanningCurrentKind::Applied,
            None,
            Default::default(),
            Default::default(),
            Vec::new(),
        );
        let reader = row(
            &e,
            &old.id,
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        );
        let rows = [r.clone(), owner, reader.clone()].into_iter().collect();
        let mut plan = Plan::new();
        plan.add(Effect::Remove { id: old.id.clone() });
        plan.add_deposed_rows(&rows, &[]);
        assert_eq!(plan.abandoned_deposed_generations().count(), 1);
        assert!(
            plan.effects()
                .iter()
                .all(|effect| matches!(effect, Effect::Remove { .. }))
        );
        let wire: crate::plan::UnresolvedSavedPlan =
            serde_json::from_value(serde_json::to_value(plan.to_snapshot()).unwrap()).unwrap();
        validate_saved_plan_objects(&wire, &rows).unwrap();

        let rows = [r, reader].into_iter().collect();
        validate_saved_plan_objects(&wire, &rows).unwrap();
        let replay = wire
            .resolve_for_replay(&schemas)
            .unwrap()
            .rehydrate_desired(
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                &crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]),
            )
            .unwrap()
            .admit(&schemas)
            .unwrap();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let desired = [crate::resource::SavedResolvedResource::from(
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        )];
        let evidence = readers_for_saved(&rows, &observations, &desired, &schemas, &replay);
        let checked = replay
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &evidence,
            )
            .unwrap();
        assert_eq!(checked.abandoned_deposed_generations().count(), 1);
        assert!(
            checked
                .effects()
                .iter()
                .all(|effect| matches!(effect, Effect::Remove { .. }))
        );
        assert_eq!(checked.kept_objects().len(), 1);
        assert!(
            checked.kept_objects()[0]
                .notice()
                .contains("removed from state without deleting")
        );
    }

    #[test]
    fn forgotten_used_generation_is_a_reader_and_must_remain_used_on_replay() {
        use crate::planning_state::PlanningDeposedRow;
        let schemas = schemas();
        let old = old_object(
            "r",
            "r-old",
            EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
            "r",
            Some(("v", "v-old")),
        );
        let EffectGeneration::Deposed(key) = &old.generation else {
            unreachable!()
        };
        let e = resource("e", &["comment"]);
        let rows = [
            row(
                &e,
                &old.id,
                PlanningCurrentKind::Applied,
                StateDependencyKind::Value,
            ),
            PlanningStateRow::from_persisted(
                old.id.clone(),
                Some(AppliedIdentifier::new("r-current").unwrap()),
                PlanningCurrentKind::Applied,
                None,
                Default::default(),
                Default::default(),
                vec![PlanningDeposedRow::from_persisted(
                    key.clone(),
                    old.identifier.as_str().into(),
                    None,
                    old.dependencies.clone().into_state(),
                    old.previous_attributes.clone(),
                )],
            ),
        ]
        .into_iter()
        .collect();
        let desired = [e.clone(), resource("v", &[])]
            .into_iter()
            .map(|resource| ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap())
            .collect::<Vec<_>>();
        let mut plan = Plan::new();
        plan.add(Effect::Remove { id: old.id.clone() });
        plan.abandon_deposed_generation(old.id.clone(), key.clone());
        plan.add_delete(old_object(
            "v",
            "v-old",
            EffectGeneration::Current,
            "v",
            None,
        ));
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        let used = evidence
            .decide(&plan, &schemas, UsedObjectCheck::Build)
            .unwrap();
        assert_eq!(used.iter().count(), 2);
        assert!(
            used.iter()
                .any(|(_, object)| object.disposition == KeptObjectDisposition::Forgotten)
        );
        let checked = FinalizedPlan::new(plan.clone())
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &evidence,
            )
            .unwrap();
        assert!(
            checked
                .effects()
                .iter()
                .all(|effect| !matches!(effect, Effect::Delete { .. }))
        );
        assert_eq!(checked.abandoned_deposed_generations().count(), 1);

        plan.retain(|effect| !matches!(effect, Effect::Delete { .. }));
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("external"))]),
        )]);
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        let errors = evidence
            .decide(&plan, &schemas, UsedObjectCheck::SavedReplay)
            .err()
            .unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind, PlanErrorKind::ForgottenObjectNoLongerUsed);
    }

    #[test]
    fn kept_current_object_rotates_prefix_and_drops_delete_metadata_and_notices() {
        let schemas = schemas();
        let mut target = resource("r", &[]).with_attribute("name", text("old-name"));
        target.prefixes.insert("name".into(), "new-".into());
        let target = ResolvedResource::resolve_raw_fixture(target, &schemas).unwrap();
        let e = resource("e", &["comment"]);
        let rows = [row(
            &e,
            &target.resolved_id(),
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let desired = [
            target.clone(),
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        ];
        let mut plan = Plan::new();
        let old = old_object("r", "r-old", EffectGeneration::Current, "old-name", None);
        plan.add_replacement(crate::plan::ReplacementGroup {
            replacement: crate::replacement::resolve_replacement(
                crate::replacement::ReplacementRequest::new(
                    target.clone(),
                    crate::effect::NonEmptyDeletes::try_new(vec![old]).unwrap(),
                ),
                &schemas,
            )
            .unwrap(),
            changed_create_only: crate::effect::ChangedCreateOnly::new(vec!["name".into()])
                .unwrap(),
            cascade_ref_hints: Vec::new(),
            consumer_updates: Default::default(),
        });
        plan.record_unresolvable_destroy_dependencies(
            target.resolved_id(),
            EffectGeneration::Current,
            [ResolvedResourceId::new(resource("missing", &[]).id)]
                .into_iter()
                .collect(),
        );
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        let checked = FinalizedPlan::new(plan)
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &evidence,
            )
            .unwrap();
        let [Effect::Create(created)] = checked.effects() else {
            panic!("expected only the create")
        };
        assert!(!created.directives.create_before_destroy);
        assert!(matches!(created.get_attr("name"), Some(Value::Deferred(_))));
        assert!(checked.replace_display_info().next().is_none());
        assert!(checked.destroy_ordering_notices().is_empty());
        assert!(
            checked
                .admitted_effects()
                .input_replacement_sites()
                .is_empty()
        );
        assert_eq!(checked.kept_objects().len(), 1);
        let classified = crate::classified_plan::ClassifiedPlan::from_checked(
            &checked,
            &crate::data_source_value::ExecutableDataSourceValues::empty(),
            &crate::detail_rows::HistoricalDisplayAttributes::for_test_plan(&checked),
        )
        .unwrap();
        assert_eq!(classified.summary().create, 1);
        assert_eq!(classified.summary().replace, 0);
        assert_eq!(classified.summary().delete, 0);
    }

    #[test]
    fn kept_objects_preserve_ignored_drift_summary_without_mutations() {
        let schemas = schemas();
        let r = ResolvedResource::resolve_raw_fixture(resource("r", &[]), &schemas).unwrap();
        let e = resource("e", &["comment"]);
        let rows = [row(
            &e,
            &r.resolved_id(),
            PlanningCurrentKind::Applied,
            StateDependencyKind::Value,
        )]
        .into_iter()
        .collect();
        let observations = HashMap::from([(
            e.id.clone(),
            SnapshotState::existing(e.id.clone(), [("comment".into(), text("r-old"))]),
        )]);
        let mut plan = Plan::new();
        plan.add_delete(old_object(
            "r",
            "r-old",
            EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
            "r",
            None,
        ));
        plan.record_ignored_readable_differences(e.id.clone(), 1);
        let desired = [
            r,
            ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
        ];
        let evidence = readers(&rows, &observations, &desired, &schemas, &plan);
        let checked = FinalizedPlan::new(plan)
            .check_inputs_with_types(
                &schemas,
                &HashMap::new(),
                &InputTypeContext::empty(),
                &evidence,
            )
            .unwrap();
        assert!(!checked.has_mutations());
        assert!(checked.effects().is_empty());
        let classified = crate::classified_plan::ClassifiedPlan::from_checked(
            &checked,
            &crate::data_source_value::ExecutableDataSourceValues::empty(),
            &crate::detail_rows::HistoricalDisplayAttributes::for_test_plan(&checked),
        )
        .unwrap();
        assert!(classified.has_action_changes());
        assert_eq!(classified.summary().create, 0);
        assert_eq!(classified.summary().update, 0);
        assert_eq!(classified.summary().replace, 0);
        assert_eq!(classified.summary().delete, 0);
        assert_eq!(classified.kept_objects().len(), 1);
    }
}
