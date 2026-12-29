//! The reader-facing value view of a replacement's new generation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::binding_index::{BindingCompleteness, BindingValueSource, ResolvedBindings};
use crate::plan::ReplacementGroup;
use crate::resource::{
    AbsoluteBindingAddress, AccessMissPolicy, ConcreteValue, Current, LiveComposition, PathSegment,
    PlanInputCurrent, ResolvedResource, ResolvedResourceId, ResourceId, SnapshotValue, Value,
    ValuePathSegmentResult, apply_value_path_segment,
};
use crate::wait::ResolvedWaitBinding;

use super::plan::CascadeSource;

/// Only configured keys can enter the new generation. Evaluated configuration
/// supplies plan-known values except for recorded replacement reads, which
/// retain authored expressions for projection through the same view.
/// No state map is accepted, and carried generated names are excluded.
struct ReplacedResourceAttributes(BTreeMap<String, SnapshotValue>);

impl ReplacedResourceAttributes {
    fn from_authored(
        source: &CascadeSource,
        desired: &ResolvedResource,
        reads: &BTreeMap<String, UndecidedAttribute>,
    ) -> Self {
        Self(
            source
                .resource
                .attributes
                .iter()
                // A carried generated name belongs to the previous generation.
                .filter(|(attribute, _)| !source.resource.prefixes.contains_key(*attribute))
                .map(|(attribute, authored)| {
                    let value = reads.get(attribute).map_or_else(
                        || desired.get_attr(attribute).unwrap_or(authored),
                        |read| &read.authored,
                    );
                    (attribute.clone(), value.to_snapshot())
                })
                .collect(),
        )
    }
}

/// A non-empty set of reader attributes and the replacements behind them.
#[derive(Clone)]
pub(super) struct ReplacementRead {
    attributes: BTreeSet<String>,
    replacements: BTreeSet<ResolvedResourceId>,
    direct: bool,
}

struct UndecidedAttribute {
    authored: Value,
    replacements: BTreeSet<ResolvedResourceId>,
    direct: bool,
}

#[derive(Default)]
struct ResourceReads {
    attributes: BTreeMap<String, UndecidedAttribute>,
    dependencies: BTreeMap<ResolvedResourceId, ReplacementRead>,
    new_attributes: BTreeSet<String>,
}

impl ReplacementRead {
    pub(super) fn attributes(&self) -> &BTreeSet<String> {
        &self.attributes
    }

    pub(super) fn replacements(&self) -> &BTreeSet<ResolvedResourceId> {
        &self.replacements
    }
}

/// All replacement readers, including Create and Update payloads, are projected
/// through this view before the plan leaves replacement lowering. Bindings keep
/// transitive undecided reads authored and are built after their producers.
/// Composition outputs contribute provenance without entering these bindings.
pub(super) struct ReplacementReadView<'a> {
    sources: HashMap<ResourceId, &'a CascadeSource>,
    managed: HashMap<ResourceId, &'a ResolvedResource>,
    by_binding: HashMap<AbsoluteBindingAddress, &'a ResolvedResource>,
    compositions: HashMap<AbsoluteBindingAddress, &'a LiveComposition>,
    waits: HashMap<AbsoluteBindingAddress, &'a ResolvedWaitBinding>,
    replacing: HashSet<ResolvedResourceId>,
    reads: HashMap<ResourceId, ResourceReads>,
    bindings: ResolvedBindings,
}

impl<'a> ReplacementReadView<'a> {
    pub(super) fn new(
        managed: &'a [ResolvedResource],
        sources: &'a [CascadeSource],
        replacements: &HashMap<ResolvedResourceId, ReplacementGroup>,
        current: &HashMap<ResourceId, PlanInputCurrent>,
        compositions: &'a [LiveComposition],
        waits: &'a [ResolvedWaitBinding],
    ) -> Self {
        #[allow(clippy::iter_over_hash_type)]
        // Membership only; bindings are constructed in dependency order.
        let replacing = replacements.keys().cloned().collect::<HashSet<_>>();
        let mut view = Self {
            sources: sources
                .iter()
                .map(|source| (source.resource.id.clone(), source))
                .collect(),
            managed: managed
                .iter()
                .map(|resource| (resource.id.clone(), resource))
                .collect(),
            by_binding: managed
                .iter()
                .filter_map(|resource| Some((resource.binding.clone()?, resource)))
                .collect(),
            compositions: compositions
                .iter()
                .map(|composition| (composition.binding_address(), composition))
                .collect(),
            waits: waits
                .iter()
                .map(|wait| (wait.binding.clone(), wait))
                .collect(),
            replacing,
            reads: HashMap::new(),
            bindings: ResolvedBindings::default(),
        };
        let bindings = managed
            .iter()
            .map(|resource| resource.binding.as_ref())
            .collect::<Vec<_>>();
        let order = crate::deps::dependency_order(&bindings, |index| {
            let resource = &managed[index];
            let source = view
                .sources
                .get(&resource.id)
                .map_or(resource, |source| &source.resource);
            source
                .value_dependencies()
                .iter()
                .filter_map(|dependency| view.managed.get(dependency.as_inner())?.binding.clone())
                .collect()
        })
        // Configurations with reference cycles stop before planning.
        .expect("replacement readers have acyclic value dependencies");
        for index in order {
            let resource = &managed[index];
            let source = view.sources.get(&resource.id).copied();
            let mut reads = ResourceReads::default();
            if let Some(source) = source {
                for dependency in source.resource.value_dependencies().iter() {
                    let Some(read) = view.replacement_read(source, dependency) else {
                        continue;
                    };
                    for attribute in &read.attributes {
                        let Some(authored) = source
                            .resource
                            .get_attr(attribute)
                            .or_else(|| source.authored_prefixes.get(attribute))
                        else {
                            continue;
                        };
                        let attribute_read = reads
                            .attributes
                            .entry(attribute.clone())
                            .or_insert_with(|| UndecidedAttribute {
                                authored: authored.clone(),
                                replacements: BTreeSet::new(),
                                direct: false,
                            });
                        attribute_read
                            .replacements
                            .extend(read.replacements.iter().cloned());
                        attribute_read.direct |= read.direct;
                    }
                    reads.dependencies.insert(dependency.clone(), read);
                }
            }
            let (attributes, completeness) = if view.replacing.contains(&resource.resolved_id()) {
                let source = source.expect("replacement planning retains its authored source");
                (
                    ReplacedResourceAttributes::from_authored(source, resource, &reads.attributes)
                        .0,
                    BindingCompleteness::Incomplete,
                )
            } else {
                let mut attributes = BTreeMap::new();
                let mut completeness = BindingCompleteness::Incomplete;
                if let Some(current) = current.get(&resource.id)
                    && let Current::Present(present) = current.current()
                {
                    attributes.clone_from(&present.state().attributes);
                    completeness = BindingCompleteness::Complete;
                }
                attributes.extend(
                    resource
                        .attributes
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_snapshot())),
                );
                if let Some(source) = source {
                    for (attribute, read) in &reads.attributes {
                        if source.resource.get_attr(attribute).is_some() {
                            attributes.insert(attribute.clone(), read.authored.to_snapshot());
                        }
                    }
                }
                (attributes, completeness)
            };
            reads.new_attributes = attributes.keys().cloned().collect();
            view.reads.insert(resource.id.clone(), reads);
            if let Some(binding) = &resource.binding {
                view.bindings.set_historical_with_completeness(
                    binding.as_str(),
                    attributes,
                    BindingValueSource::Managed,
                    completeness,
                );
            }
        }
        view
    }

    /// The recorded judgement is shared by binding construction and consumers.
    pub(super) fn replacement_read(
        &self,
        source: &CascadeSource,
        dependency: &ResolvedResourceId,
    ) -> Option<ReplacementRead> {
        if let Some(reads) = self.reads.get(&source.resource.id) {
            return reads.dependencies.get(dependency).cloned();
        }
        let direct = self.replacing.contains(dependency);
        let mut attributes = BTreeSet::new();
        let mut replacements = BTreeSet::new();
        if direct {
            attributes.extend(
                source
                    .resource
                    .referencing_attributes(dependency)
                    .map(|(attribute, _)| attribute.to_owned()),
            );
            replacements.insert(dependency.clone());
        } else if !source.resource.is_through_wait_only(dependency) {
            for (attribute, _) in source.resource.referencing_attributes(dependency) {
                let Some(authored) = source
                    .resource
                    .get_attr(attribute)
                    .or_else(|| source.authored_prefixes.get(attribute))
                else {
                    continue;
                };
                let behind = self.replacements_behind(authored, true);
                if !behind.is_empty() {
                    attributes.insert(attribute.to_owned());
                    replacements.extend(behind);
                }
            }
        }
        if attributes.is_empty() {
            return None;
        }
        Some(ReplacementRead {
            attributes,
            replacements,
            direct,
        })
    }

    fn replacements_behind(
        &self,
        value: &Value,
        indirect_only: bool,
    ) -> BTreeSet<ResolvedResourceId> {
        let mut replacements = BTreeSet::new();
        value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
            let _: Result<(), std::convert::Infallible> = reference.check(|path| {
                replacements.extend(self.reference_replacements(
                    path.binding_address(),
                    Some(path.attribute()),
                    path.segments(),
                    indirect_only,
                ));
                Ok(())
            });
        });
        value.visit_binding_refs_for_diagnostics(&mut |reference| {
            let _: Result<(), std::convert::Infallible> = reference.check(|binding| {
                replacements.extend(self.reference_replacements(binding, None, &[], indirect_only));
                Ok(())
            });
        });
        replacements
    }

    fn reference_replacements(
        &self,
        binding: &AbsoluteBindingAddress,
        attribute: Option<&str>,
        segments: &[PathSegment],
        indirect_only: bool,
    ) -> BTreeSet<ResolvedResourceId> {
        if let Some(resource) = self.by_binding.get(binding) {
            return if indirect_only && self.replacing.contains(&resource.resolved_id()) {
                BTreeSet::new()
            } else {
                self.managed_replacements(resource, attribute, segments)
            };
        }
        if let Some(composition) = self.compositions.get(binding) {
            return composition
                .signature
                .attributes
                .iter()
                .filter(|(name, _)| attribute.is_none_or(|attribute| name.as_str() == attribute))
                .filter_map(|(_, output)| output.value())
                .flat_map(|value| {
                    let selected = Self::select_authored(&value, segments).unwrap_or(value);
                    self.replacements_behind(&selected, false)
                })
                .collect();
        }
        if let Some(wait) = self.waits.get(binding)
            && self.replacing.contains(wait.target_id.id())
            && let Some(resource) = self.managed.get(wait.target_id.id().as_inner())
        {
            return self.managed_replacements(resource, attribute, segments);
        }
        BTreeSet::new()
    }

    fn managed_replacements(
        &self,
        resource: &ResolvedResource,
        attribute: Option<&str>,
        segments: &[PathSegment],
    ) -> BTreeSet<ResolvedResourceId> {
        let reads = self.reads.get(&resource.id);
        let replacing = self.replacing.contains(&resource.resolved_id());
        let Some(attribute) = attribute else {
            let mut replacements = reads
                .into_iter()
                .flat_map(|reads| reads.attributes.values())
                .flat_map(|read| read.replacements.iter().cloned())
                .collect::<BTreeSet<_>>();
            if replacing {
                replacements.insert(resource.resolved_id());
            }
            return replacements;
        };
        if let Some(read) = reads.and_then(|reads| reads.attributes.get(attribute)) {
            return if segments.is_empty() {
                read.replacements.clone()
            } else {
                Self::select_authored(&read.authored, segments)
                    .map(|selected| self.replacements_behind(&selected, false))
                    .unwrap_or_else(|| read.replacements.clone())
            };
        }
        if replacing && !reads.is_some_and(|reads| reads.new_attributes.contains(attribute)) {
            return BTreeSet::from([resource.resolved_id()]);
        }
        BTreeSet::new()
    }

    fn select_authored(value: &Value, segments: &[PathSegment]) -> Option<Value> {
        segments.iter().try_fold(
            value.clone(),
            |value, segment| match apply_value_path_segment(
                value,
                segment.clone(),
                0,
                AccessMissPolicy::Error,
            ) {
                Ok(
                    ValuePathSegmentResult::Resolved(selected)
                    | ValuePathSegmentResult::Deferred(selected),
                ) => Some(selected),
                Ok(ValuePathSegmentResult::DeferredMiss(_)) | Err(_) => None,
            },
        )
    }

    pub(super) fn reader(&self, source: &CascadeSource) -> PlannedReader {
        let evaluated = self
            .managed
            .get(&source.resource.id)
            .expect("cascade readers have a canonical resource");
        // Lifecycle policy and graph provenance remain authored; only values
        // come from the evaluated configuration.
        let mut payload = source.resource.as_inner().clone();
        payload.attributes.clone_from(&evaluated.attributes);
        let evaluated = source.resource.replace_inner(payload);
        self.project(source, &evaluated)
    }

    fn project(&self, source: &CascadeSource, evaluated: &ResolvedResource) -> PlannedReader {
        let mut resource = evaluated.clone();
        let mut unchanged_prefixes = HashSet::new();
        let mut indirect_attributes = HashSet::new();
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::new([]));
        if let Some(reads) = self.reads.get(&source.resource.id) {
            for (attribute, read) in &reads.attributes {
                let attribute = attribute.as_str();
                let original = &read.authored;
                // Projection never falls back to an evaluated old value. Normal
                // resolution/admission retains ownership of expression errors.
                let value = if read.direct {
                    match crate::resolver::project_deferred_ref_value_status(
                        original,
                        &self.bindings,
                        &context,
                    ) {
                        Ok(
                            crate::resolver::ValueResolution::Present(value)
                            | crate::resolver::ValueResolution::Unknown(value),
                        ) => value,
                        Ok(crate::resolver::ValueResolution::Absent(_)) | Err(_) => {
                            original.clone()
                        }
                    }
                } else {
                    indirect_attributes.insert(attribute.to_owned());
                    crate::resolver::project_deferred_ref_value(original, &self.bindings, &context)
                        .unwrap_or_else(|_| original.clone())
                };
                if source.authored_prefixes.contains_key(attribute) {
                    if let Some(prefix) = attribute
                        .strip_suffix("_prefix")
                        .and_then(|base| resource.prefixes.get(base))
                        && value.semantically_equal(&Value::Concrete(ConcreteValue::String(
                            prefix.clone().into(),
                        )))
                    {
                        unchanged_prefixes.insert(attribute.to_owned());
                    }
                } else {
                    let mut payload = resource.as_inner().clone();
                    payload.attributes.insert(attribute.to_owned(), value);
                    resource = resource.replace_inner(payload);
                }
            }
        }
        PlannedReader {
            resource,
            unchanged_prefixes,
            indirect_attributes,
        }
    }

    pub(super) fn apply_to_effects(&self, plan: &mut crate::plan::Plan) {
        if self.replacing.is_empty() {
            return;
        }
        for effect in plan.effects_mut() {
            let resource = match effect {
                crate::effect::Effect::Create(resource)
                | crate::effect::Effect::ResumeCreate { resource, .. }
                | crate::effect::Effect::Update { to: resource, .. } => resource,
                _ => continue,
            };
            if let Some(source) = self.sources.get(&resource.id) {
                *resource = self.project(source, resource).into_resource();
            }
        }
    }
}

/// A consumer payload whose replacement references have passed the generation
/// rule. Cascade Update creation cannot accept an unprojected resource.
pub(super) struct PlannedReader {
    resource: ResolvedResource,
    unchanged_prefixes: HashSet<String>,
    indirect_attributes: HashSet<String>,
}

impl PlannedReader {
    pub(super) fn resource(&self) -> &ResolvedResource {
        &self.resource
    }
    pub(super) fn into_resource(self) -> ResolvedResource {
        self.resource
    }
    pub(super) fn prefix_is_unchanged(&self, attribute: &str) -> bool {
        self.unchanged_prefixes.contains(attribute)
    }

    pub(super) fn reference_hint(&self, attribute: &str, authored_hint: &str) -> String {
        if self.indirect_attributes.contains(attribute)
            && let Some(value) = self.resource.get_attr(attribute)
        {
            return crate::value::format_value(value);
        }
        authored_hint.to_owned()
    }
}
