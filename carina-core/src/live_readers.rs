//! Run-local evidence for values retained by live readers. Never persisted.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{
    effect::{DeletedInstanceKey, Effect, EffectGeneration, deps::UnresolvedResource},
    plan::{Plan, PlanError, PlanErrorKind},
    planning_state::{PlanningCurrentKind, PlanningStateRows},
    provider::{LiftedSavedAttrs, NestedWriteOnlyRecord},
    resource::{
        AbsoluteBindingAddress, ConcreteValue, ResolvedResource, ResolvedResourceId, ResourceId,
        SnapshotState, SnapshotValue, Value, ValueKind,
    },
    schema::{
        EffectiveType, LeafPath, LeafPathSegment, SchemaKind, SchemaRegistry, ShapeWalkBudget,
        UniqueNameSpec, ValidatedResourceSchema,
    },
};

/// Evidence of persisted readers and observations from this invocation.
/// Values have no public accessor, Debug implementation or serialization path.
///
/// ```compile_fail,E0451
/// use carina_core::live_readers::LiveReaders;
/// let forged = LiveReaders {
///     desired: Default::default(), readers: Vec::new(), saved_attributes: Default::default(),
/// };
/// ```
pub struct LiveReaders {
    desired: BTreeSet<ResolvedResourceId>,
    readers: Vec<Reader>,
    saved_attributes: BTreeMap<ResolvedResourceId, BTreeMap<String, SnapshotValue>>,
}

struct Reader {
    id: ResolvedResourceId,
    dependencies: BTreeSet<ResolvedResourceId>,
    unfinished: bool,
    ignored: Vec<IgnoredValue>,
}

struct IgnoredValue {
    path: String,
    write_only: bool,
    leaf: StringLeaf,
    desired_equal: bool,
    desired_dependencies: BTreeSet<ResolvedResourceId>,
}

impl IgnoredValue {
    fn retains(
        &self,
        deleted: &BTreeSet<ResolvedResourceId>,
        producer: &IdentifyingStrings,
    ) -> bool {
        let independent = self.desired_equal && self.desired_dependencies.is_disjoint(deleted);
        retained_use(&self.leaf.value, independent, producer)
    }
}

#[derive(Clone)]
struct StringLeaf {
    attribute: String,
    path: LeafPath,
    value: String,
    populated: bool,
}

/// Diagnostic addresses and retained paths.
/// The observed and producer strings used for matching never enter this data.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveReader {
    pub resource_id: ResolvedResourceId,
    pub usage: LiveReaderUsage,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemovedResourceUse {
    pub removed: ResolvedResourceId,
    pub readers: Vec<LiveReader>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveReaderUsage {
    UnfinishedCreate,
    Ignored { paths: Vec<LiveReaderPath> },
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
            readers: Vec::new(),
            saved_attributes: BTreeMap::new(),
        }
    }

    /// Join authoritative rows to desired addresses through this plan's moves.
    /// Observations must be from this run, keyed by desired address. Saved
    /// attributes, keyed by persisted address, supply the last accepted
    /// write-only values and orphan-delete snapshots missing from a saved plan.
    /// On replay they must come from the state rows read under the lock.
    /// Authored sources retain pre-resolution expressions;
    /// where expansion lost a leaf's provenance, desired dependencies apply.
    pub fn new<'a, S>(
        rows: &PlanningStateRows,
        observations: impl IntoIterator<Item = (&'a ResourceId, &'a SnapshotState)>,
        desired: &[ResolvedResource<S>],
        authored: &[UnresolvedResource<S>],
        saved: &LiftedSavedAttrs,
        schemas: &SchemaRegistry,
        plan: &Plan<S>,
    ) -> Self {
        let moves = plan
            .effects()
            .iter()
            .filter_map(|effect| match effect {
                Effect::Move(edge) => Some(edge),
                _ => None,
            })
            .collect::<Vec<_>>();
        // Moves are simultaneous address claims, not a transitive rename walk.
        let project = |id: &ResolvedResourceId| {
            address(
                moves
                    .iter()
                    .find(|edge| crate::row_protection::same_address(edge.from(), id))
                    .map_or(id, |edge| edge.to()),
            )
        };
        let observed = observations
            .into_iter()
            .map(|(id, state)| (id.clone(), state))
            .collect::<HashMap<_, _>>();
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
            let mut reader = Reader {
                id: resource.resolved_id(),
                dependencies: row.dependency_bindings().iter().map(project).collect(),
                unfinished,
                ignored: Vec::new(),
            };
            if !unfinished
                && let Some(state) = observed.get(&resource.id).filter(|state| state.exists)
            {
                let schema = schemas
                    .get(
                        &resource.id.provider,
                        &resource.id.resource_type,
                        SchemaKind::Resource,
                    )
                    .map(|schema| schema.schema());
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
                let saved_id = row.resolved_id().as_inner();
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
                saved
                    .nested_write_only(saved_id)
                    .extend_observed_attributes(&mut attributes);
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
                for ignored in resource.ignore_changes().iter() {
                    for leaf in leaves.iter().filter(|leaf| {
                        leaf.attribute == ignored.attribute()
                            && leaf.path.segments().starts_with(ignored.leaf().segments())
                    }) {
                        let desired_equal = resource
                            .attributes
                            .get(&leaf.attribute)
                            .and_then(|value| plain_string_at(value, leaf.path.segments()))
                            == Some(leaf.value.as_str());
                        reader.ignored.push(IgnoredValue {
                            path: ignored.authored().to_string(),
                            write_only: ignored.is_write_only() || leaf_is_write_only(schema, leaf),
                            leaf: leaf.clone(),
                            desired_equal,
                            desired_dependencies: desired_dependencies(
                                resource, authored, leaf, &bindings,
                            ),
                        });
                    }
                }
            }
            readers.push(reader);
        }
        readers.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            desired: desired
                .iter()
                .map(|resource| address(&resource.resolved_id()))
                .collect(),
            readers,
            saved_attributes: rows
                .iter()
                .filter_map(|row| {
                    Some((
                        project(row.resolved_id()),
                        saved.get(row.resolved_id().as_inner())?.clone(),
                    ))
                })
                .collect(),
        }
    }

    /// Judge the admitted effects, including deletes exposed by admission.
    pub(crate) fn errors<S>(&self, plan: &Plan<S>, schemas: &SchemaRegistry) -> Vec<PlanError> {
        if self.readers.is_empty() {
            return Vec::new();
        }
        let mut deleted = BTreeSet::new();
        for effect in plan.effects() {
            match effect {
                Effect::Delete {
                    id,
                    generation: EffectGeneration::Current,
                    ..
                } => {
                    deleted.insert(address(id));
                }
                Effect::DeferredReplace(payload) => {
                    deleted.extend(
                        payload
                            .deletes
                            .iter()
                            .filter(|delete| {
                                matches!(&delete.generation, EffectGeneration::Current)
                            })
                            .map(|delete| address(&delete.id)),
                    );
                }
                _ => {}
            }
        }
        let mut errors = BTreeMap::new();
        for effect in plan.effects() {
            let Effect::Delete {
                id,
                identifier,
                generation: EffectGeneration::Current,
                ..
            } = effect
            else {
                continue;
            };
            let target = address(id);
            if self.desired.contains(&target) {
                continue;
            }
            let mut readers = self
                .readers
                .iter()
                .filter(|reader| {
                    address(&reader.id) != target
                        && !deleted.contains(&address(&reader.id))
                        && reader.dependencies.contains(&target)
                        && (reader.unfinished || !reader.ignored.is_empty())
                })
                .peekable();
            if readers.peek().is_none() {
                continue;
            }
            let attributes = plan
                .previous_delete_attributes(&DeletedInstanceKey::current(
                    id.as_inner().clone(),
                    identifier.as_str(),
                ))
                // Live orphan deletes record their snapshot in Plan::add_delete.
                // Saved plans may omit replacement_inputs; use the locked row.
                .or_else(|| self.saved_attributes.get(&target).cloned())
                .expect(
                    "orphan current-generation deletes retain previous attributes or have attributes from the locked state row",
                );
            let schema = schemas
                .get(&id.provider, &id.resource_type, SchemaKind::Resource)
                .map(|schema| schema.schema());
            let producer =
                IdentifyingStrings::from_attributes(identifier.as_str(), &attributes, None, schema);
            let mut uses = Vec::new();
            for reader in readers {
                let usage = if reader.unfinished {
                    LiveReaderUsage::UnfinishedCreate
                } else {
                    let mut paths = BTreeMap::<String, bool>::new();
                    for ignored in &reader.ignored {
                        if ignored.retains(&deleted, &producer) {
                            *paths.entry(ignored.path.clone()).or_default() |= ignored.write_only;
                        }
                    }
                    let paths = paths
                        .into_iter()
                        .map(|(path, write_only)| LiveReaderPath { path, write_only })
                        .collect::<Vec<_>>();
                    if paths.is_empty() {
                        continue;
                    }
                    LiveReaderUsage::Ignored { paths }
                };
                uses.push(LiveReader {
                    resource_id: reader.id.clone(),
                    usage,
                });
            }
            if !uses.is_empty() {
                errors.insert(
                    id.clone(),
                    PlanError::new(
                        id.as_inner().clone(),
                        PlanErrorKind::RemovedResourceStillUsed(RemovedResourceUse {
                            removed: id.clone(),
                            readers: uses,
                        }),
                    ),
                );
            }
        }
        errors.into_values().collect()
    }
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
        nested: Option<&NestedWriteOnlyRecord>,
        schema: Option<&ValidatedResourceSchema>,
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
        // Walk accepted leaves directly: grafting into a partial read can lose
        // a list leaf when its earlier elements were not returned.
        for (attribute, accepted) in nested.into_iter().flat_map(NestedWriteOnlyRecord::iter) {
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
        Self::new(identifier, &leaves, schema)
    }

    pub fn is_empty(&self) -> bool {
        self.equality.is_empty()
    }

    /// Match readable string leaves under a path. Secret hashes never supply
    /// plain strings. This does not apply the independent-configuration exception.
    pub fn is_held_in<P: ValueKind>(&self, value: &Value<P>, path: &LeafPath) -> bool {
        value_at(value, path.segments()).is_some_and(|value| {
            string_leaves("", value, None)
                .iter()
                .any(|leaf| self.matches(&leaf.value))
        })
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
        let configured = producer
            .iter()
            .filter(|leaf| !leaf.populated)
            .map(|leaf| leaf.value.as_str())
            .collect::<BTreeSet<_>>();
        let populated = producer
            .iter()
            .filter(|leaf| leaf.populated)
            .map(|leaf| leaf.value.as_str())
            .collect::<BTreeSet<_>>();
        let identifying_configured = producer
            .iter()
            .filter(|leaf| !leaf.populated)
            .filter(|leaf| {
                !leaf
                    .path
                    .segments()
                    .iter()
                    .any(|segment| matches!(segment, LeafPathSegment::MapKey(_)))
            })
            .filter(|leaf| {
                (unique_name == Some(leaf.attribute.as_str()) && leaf.path.segments().is_empty())
                    || token_contains(identifier, &leaf.value)
                    || populated
                        .iter()
                        .any(|value| token_contains(value, &leaf.value))
            })
            .map(|leaf| leaf.value.as_str())
            .collect::<BTreeSet<_>>();
        let equality = std::iter::once(identifier)
            .chain(populated.iter().copied())
            .chain(identifying_configured.iter().copied())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        let substring = std::iter::once(identifier)
            .chain(populated.iter().copied().filter(|value| {
                token_contains(value, identifier)
                    || identifying_configured
                        .iter()
                        .any(|configured| token_contains(value, configured))
            }))
            // Configured strings, including provider echoes, are equality-only evidence.
            .filter(|value| !configured.contains(*value))
            .map(str::to_owned)
            .collect();
        Self {
            equality,
            substring,
        }
    }
}

fn retained_use(value: &str, independent_desired: bool, producer: &IdentifyingStrings) -> bool {
    !independent_desired && producer.matches(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        effect::{DeferredReplaceDelete, DeferredReplacePayload, NonEmptyDeletes},
        input_rules::{FinalizedPlan, InputTypeContext},
        planning_state::PlanningStateRow,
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
    fn configured_map_values_do_not_identify_a_producer_even_inside_its_identifier() {
        let schema = ResourceSchema::new("Test")
            .attribute(AttributeSchema::optional("alias", AttributeType::string()).build())
            .attribute(
                AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                    .build(),
            )
            .attribute(AttributeSchema::provider_populated("arn", AttributeType::string()).build())
            .validate()
            .unwrap();
        let attributes = BTreeMap::<String, SnapshotValue>::from([
            ("alias".into(), text("app")),
            (
                "tags".into(),
                Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                    "owner".into(),
                    text("prod"),
                )]))),
            ),
            ("arn".into(), text("arn:service:role/app-prod")),
        ]);
        let producer =
            IdentifyingStrings::from_attributes("role-app-prod", &attributes, None, Some(&schema));
        for (value, held) in [("prod", false), ("app", true), ("role-app-prod", true)] {
            assert_eq!(
                producer.is_held_in(
                    &text::<crate::resource::NoPlaceholder>(value),
                    &LeafPath::from_segments([]),
                ),
                held,
                "{value}",
            );
        }
    }

    #[test]
    fn matching_rules() {
        let schemas = schemas();
        let schema = schemas
            .get("mock", "Test", SchemaKind::Resource)
            .unwrap()
            .schema();
        let mut action = leaf("actions", "iam:GetRole", false);
        action.path = LeafPath::from_segments([LeafPathSegment::ListIndex(0)]);
        let mut tag = leaf("tags", "prod", false);
        tag.path = LeafPath::from_segments([LeafPathSegment::MapKey("owner".into())]);
        let producer = vec![
            leaf("name", "unique-name", false),
            leaf("alias", "api", false),
            leaf("suffix", "id", false),
            leaf("partial", "ole", false),
            leaf("arn", "arn:aws:iam::123456789012:role/api", true),
            leaf("url", "https://service.example.com/role-id", true),
            leaf("account", "123456789012", true),
            leaf("status", "available", true),
            leaf("domain", "service.example.com", true),
            action,
            tag,
            leaf("image", "shared-image:v2", false),
            leaf("parent", "third-party-id", false),
            leaf("punctuation", "::", false),
        ];
        let identifying = IdentifyingStrings::new("role-id", &producer, Some(schema));
        for (label, value, desired_equal, expected) in [
            ("identifier equality", "role-id", false, true),
            ("identifier token", "id/role-id", false, true),
            (
                "populated URL containing the identifier",
                "uses https://service.example.com/role-id here",
                false,
                true,
            ),
            (
                "populated ARN containing an identifying configured string",
                "uses arn:aws:iam::123456789012:role/api here",
                false,
                true,
            ),
            ("account substring", "account/123456789012", false, false),
            (
                "account inside an image URL",
                "123456789012.dkr.ecr.us-east-1.amazonaws.com/image:v2",
                false,
                false,
            ),
            (
                "populated status substring",
                "status:available",
                false,
                false,
            ),
            ("configured substring", "registry/api:v2", false, false),
            ("configured token in the identifier", "id", false, true),
            ("configured partial token", "ole", false, false),
            ("identifying configured equality", "api", false, true),
            ("independent desired value", "api", true, false),
            (
                "unique name absent from populated strings",
                "unique-name",
                false,
                true,
            ),
            ("unique name substring", "name/unique-name", false, false),
            (
                "populated domain equality",
                "service.example.com",
                false,
                true,
            ),
            (
                "populated domain substring",
                "https://service.example.com/",
                false,
                false,
            ),
            (
                "same action in another list position",
                "iam:GetRole",
                false,
                false,
            ),
            ("same tag value under another key", "prod", false, false),
            (
                "same image tag on both resources",
                "shared-image:v2",
                false,
                false,
            ),
            (
                "value of a resource both read",
                "third-party-id",
                false,
                false,
            ),
            ("punctuation is not a token", "::", false, false),
            ("empty string", "", false, false),
        ] {
            assert_eq!(
                retained_use(value, desired_equal, &identifying),
                expected,
                "{label}",
            );
        }
        let without_schema = IdentifyingStrings::new("role-id", &producer, None);
        assert!(!retained_use("unique-name", false, &without_schema));
        // An identifier or provider echo that is also configured stays equality-only.
        let identifying = IdentifyingStrings::new("api", &producer, Some(schema));
        assert!(retained_use("api", false, &identifying));
        assert!(!retained_use("registry/api:v2", false, &identifying));
        let echoes = [leaf("parent", "echo", false), leaf("output", "echo", true)];
        let identifying = IdentifyingStrings::new("id-a", &echoes, None);
        assert!(retained_use("echo", false, &identifying));
        assert!(!retained_use("path/echo", false, &identifying));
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
    fn orphan_delete_uses_its_snapshot_or_the_locked_row_after_saved_admission() {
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
        for include_snapshot in [true, false] {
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
            let readers = LiveReaders::new(
                &rows,
                observations.iter(),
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
            assert!(matches!(
                &failure.errors()[0].kind,
                PlanErrorKind::RemovedResourceStillUsed(_),
            ));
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
                &desired,
                source.map(std::slice::from_ref).unwrap_or(&[]),
                &saved,
                &schemas,
                &plan,
            );
            let ignored = &readers.readers[0].ignored[0];
            assert!(ignored.desired_equal);
            let identifying = IdentifyingStrings::new("old-id", &[], None);
            assert!(!ignored.retains(&BTreeSet::new(), &identifying));
            assert!(ignored.retains(&[r_id.clone()].into_iter().collect(), &identifying));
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
    fn nested_write_only_ignored_leaf_uses_last_sent_value() {
        let schemas = schemas();
        let producer = ResolvedResourceId::new(resource("a", &[]).id);
        let config = |secret| {
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                ("issuer".into(), text("https://issuer.example.com")),
                ("client_secret".into(), text(secret)),
            ])))
        };
        let mut d = resource("d", &[]).with_attribute("oidc_config", config("new"));
        d.directives.ignore_changes.push(ParsedIgnorePath::new(vec![
            ParsedIgnorePathSegment::Attribute("oidc_config".into()),
            ParsedIgnorePathSegment::Attribute("client_secret".into()),
        ]));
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
                    "oidc_config".into(),
                    crate::resource::state_value_snapshot(&config("provider-cannot-return-this")),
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
                ["oidc_config"],
                &indexmap::IndexMap::from([("oidc_config".into(), config("old-id"))]),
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
                    path: "oidc_config.client_secret".into(),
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

    #[test]
    fn deposed_replacement_and_removed_deletes_keep_their_existing_behavior() {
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
        assert!(
            readers(
                &rows,
                &observations,
                std::slice::from_ref(&d),
                &schemas,
                &deposed,
            )
            .errors(&deposed, &schemas)
            .is_empty()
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
}
