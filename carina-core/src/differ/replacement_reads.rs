//! The reader-facing value view of a replacement's new generation.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::binding_index::{BindingCompleteness, BindingValueSource, ResolvedBindings};
use crate::plan::ReplacementGroup;
use crate::resource::{
    ConcreteValue, Current, PlanInputCurrent, ResolvedResource, ResolvedResourceId, ResourceId,
    SnapshotValue, Value,
};

use super::plan::CascadeSource;

/// Only configured keys can enter the new generation. Evaluated configuration
/// supplies plan-known values unless that attribute reads another replacement;
/// those reads retain authored expressions for projection through the same view.
/// No state map is accepted, and carried generated names are excluded.
struct ReplacedResourceAttributes(BTreeMap<String, SnapshotValue>);

impl ReplacedResourceAttributes {
    fn from_authored(
        source: &CascadeSource,
        desired: &ResolvedResource,
        replacing: &HashSet<ResolvedResourceId>,
    ) -> Self {
        Self(
            source
                .resource
                .attributes
                .iter()
                // A carried generated name belongs to the previous generation.
                .filter(|(attribute, _)| !source.resource.prefixes.contains_key(*attribute))
                .map(|(attribute, authored)| {
                    let reads_replacement =
                        source
                            .resource
                            .value_dependencies()
                            .iter()
                            .any(|dependency| {
                                replacing.contains(dependency)
                                    && source.resource.referencing_attributes(dependency).any(
                                        |(read_attribute, _)| read_attribute == attribute.as_str(),
                                    )
                            });
                    let value = if reads_replacement {
                        authored
                    } else {
                        desired.get_attr(attribute).unwrap_or(authored)
                    };
                    (attribute.clone(), value.to_snapshot())
                })
                .collect(),
        )
    }
}

/// All replacement readers, including Create and Update payloads, are projected
/// through this view before the plan leaves replacement lowering.
pub(super) struct ReplacementReadView<'a> {
    sources: HashMap<ResourceId, &'a CascadeSource>,
    managed: HashMap<ResourceId, &'a ResolvedResource>,
    replacing: HashSet<ResolvedResourceId>,
    bindings: ResolvedBindings,
}

impl<'a> ReplacementReadView<'a> {
    pub(super) fn new(
        managed: &'a [ResolvedResource],
        sources: &'a [CascadeSource],
        replacements: &HashMap<ResolvedResourceId, ReplacementGroup>,
        current: &HashMap<ResourceId, PlanInputCurrent>,
    ) -> Self {
        #[allow(clippy::iter_over_hash_type)]
        // Membership only; all binding construction follows the managed slice.
        let replacing = replacements.keys().cloned().collect::<HashSet<_>>();
        let sources = sources
            .iter()
            .map(|source| (source.resource.id.clone(), source))
            .collect::<HashMap<_, _>>();
        let mut bindings = ResolvedBindings::default();
        for resource in managed {
            let Some(binding) = &resource.binding else {
                continue;
            };
            let source = sources.get(&resource.id).copied();
            let (attributes, completeness) = if replacing.contains(&resource.resolved_id()) {
                let source = source.expect("replacement planning retains its authored source");
                (
                    ReplacedResourceAttributes::from_authored(source, resource, &replacing).0,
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
                    for dependency in source.resource.value_dependencies().iter() {
                        if !replacing.contains(dependency) {
                            continue;
                        }
                        for (attribute, _) in source.resource.referencing_attributes(dependency) {
                            if let Some(value) = source.resource.get_attr(attribute) {
                                attributes.insert(attribute.to_owned(), value.to_snapshot());
                            }
                        }
                    }
                }
                (attributes, completeness)
            };
            bindings.set_historical_with_completeness(
                binding.as_str(),
                attributes,
                BindingValueSource::Managed,
                completeness,
            );
        }
        Self {
            sources,
            managed: managed
                .iter()
                .map(|resource| (resource.id.clone(), resource))
                .collect(),
            replacing,
            bindings,
        }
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
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::new([]));
        for dependency in source.resource.value_dependencies().iter() {
            if !self.replacing.contains(dependency) {
                continue;
            }
            for (attribute, _) in source.resource.referencing_attributes(dependency) {
                let original = source
                    .resource
                    .get_attr(attribute)
                    .or_else(|| source.authored_prefixes.get(attribute));
                let Some(original) = original else { continue };
                // Projection never falls back to an evaluated old value. Normal
                // resolution/admission retains ownership of expression errors.
                let value = match crate::resolver::project_deferred_ref_value_status(
                    original,
                    &self.bindings,
                    &context,
                ) {
                    Ok(
                        crate::resolver::ValueResolution::Present(value)
                        | crate::resolver::ValueResolution::Unknown(value),
                    ) => value,
                    Ok(crate::resolver::ValueResolution::Absent(_)) | Err(_) => original.clone(),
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
}
