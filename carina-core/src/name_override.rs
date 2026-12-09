//! Admission of compatibility records left by automatic temporary naming.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::resource::ResourceId;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NameOverride {
    pub temp_value: String,
    /// The DSL value at the time the override was recorded. `None`
    /// indicates a state file migrated from v7 or earlier where the
    /// original was not captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_value: Option<String>,
}

/// State-like surface for reading compatibility name records.
///
/// The trait remains in core so state backends can implement it without
/// depending on CLI validation wiring.
pub trait NameOverrideSource {
    /// Persisted row provenance, before address moves are committed.
    fn name_override_origin(&self, resource_id: &ResourceId) -> ResourceId {
        resource_id.clone()
    }

    fn name_overrides_for(
        &self,
        resource_id: &ResourceId,
    ) -> Option<&HashMap<String, NameOverride>>;
}

impl NameOverrideSource for HashMap<ResourceId, HashMap<String, NameOverride>> {
    fn name_overrides_for(
        &self,
        resource_id: &ResourceId,
    ) -> Option<&HashMap<String, NameOverride>> {
        self.get(resource_id)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NameOverrideDeserialize {
    Legacy(String),
    Current {
        temp_value: String,
        #[serde(default)]
        original_value: Option<String>,
    },
}

impl<'de> Deserialize<'de> for NameOverride {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match NameOverrideDeserialize::deserialize(deserializer)? {
            NameOverrideDeserialize::Legacy(temp_value) => Ok(Self {
                temp_value,
                original_value: None,
            }),
            NameOverrideDeserialize::Current {
                temp_value,
                original_value,
            } => Ok(Self {
                temp_value,
                original_value,
            }),
        }
    }
}

/// Configuration inputs admitted against one observed state snapshot.
///
/// Only the fallible configuration-plus-state transition can mint this owner.
/// Planning and saved replay require it rather than accepting raw inputs.
#[derive(Debug)]
pub struct NameOverrideAdmitted<T> {
    inputs: T,
}

/// Approved per-attribute removals, including the historical and final row IDs.
#[derive(Debug, Clone, Default)]
pub struct NameOverrideCleanup {
    removals: HashMap<ResourceId, std::collections::BTreeSet<String>>,
    notes: Vec<String>,
}

impl NameOverrideCleanup {
    pub fn is_empty(&self) -> bool {
        self.removals.is_empty()
    }

    pub fn remove_from(&self, id: &ResourceId, records: &mut HashMap<String, NameOverride>) {
        if let Some(attributes) = self.removals.get(id) {
            records.retain(|attribute, _| !attributes.contains(attribute));
        }
    }
}

impl std::fmt::Display for NameOverrideCleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for note in &self.notes {
            writeln!(f, "{note}")?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "{resource}: the state records that \"{attribute}\" was given the temporary name\n  '{temporary}' by an earlier create-before-destroy replacement{configuration}.\n  Carina no longer renames resources automatically. {instruction}:\n      {attribute} = {keep}\n  {replacement}.{reason}"
)]
pub struct NameOverrideAdmissionError {
    resource: ResourceId,
    attribute: String,
    temporary: String,
    configuration: String,
    keep: String,
    instruction: &'static str,
    replacement: String,
    reason: &'static str,
}

/// An owning configuration input supplies its own authored resource view.
/// Admission cannot be paired with an unrelated resource vector.
pub type AuthoredNameResource<I> = crate::resource::Resource<
    <I as AuthoredNameInputs>::Source,
    <I as AuthoredNameInputs>::Leaf,
    crate::resource::AbsoluteBindingAddress,
    <I as AuthoredNameInputs>::Dependencies,
>;

pub trait AuthoredNameInputs {
    type Source;
    type Leaf: crate::resource::ValueKind;
    type Dependencies;
    fn authored_name_resources(&self) -> Vec<&AuthoredNameResource<Self>>;
}

impl<S, P: crate::resource::ValueKind, D> AuthoredNameInputs
    for &[crate::resource::Resource<S, P, crate::resource::AbsoluteBindingAddress, D>]
{
    type Source = S;
    type Leaf = P;
    type Dependencies = D;
    fn authored_name_resources(
        &self,
    ) -> Vec<&crate::resource::Resource<S, P, crate::resource::AbsoluteBindingAddress, D>> {
        self.iter().collect()
    }
}

impl<S, P: crate::resource::ValueKind, D> AuthoredNameInputs
    for Vec<crate::resource::Resource<S, P, crate::resource::AbsoluteBindingAddress, D>>
{
    type Source = S;
    type Leaf = P;
    type Dependencies = D;
    fn authored_name_resources(
        &self,
    ) -> Vec<&crate::resource::Resource<S, P, crate::resource::AbsoluteBindingAddress, D>> {
        self.iter().collect()
    }
}

impl<S> AuthoredNameInputs for crate::validation::admission::final_input::FinalPlanInputs<S> {
    type Source = S;
    type Leaf = crate::resource::NoPlaceholder;
    type Dependencies = ();
    fn authored_name_resources(
        &self,
    ) -> Vec<
        &crate::resource::Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            (),
        >,
    > {
        self.resources()
            .iter()
            .map(|resource| resource.as_resource())
            .collect()
    }
}

impl<T> NameOverrideAdmitted<T> {
    /// Compare the evaluated authored values, without changing either resource
    /// view. Prefix provenance takes precedence over its generated destination.
    pub fn admit(
        inputs: T,
        state: &impl NameOverrideSource,
    ) -> Result<(Self, NameOverrideCleanup), Box<NameOverrideAdmissionError>>
    where
        T: AuthoredNameInputs,
    {
        use crate::resource::{ConcreteValue, Value};
        let mut cleanup = NameOverrideCleanup::default();
        let mut resources = inputs.authored_name_resources();
        resources.sort_by_key(|resource| resource.id.to_string());
        for resource in resources {
            let Some(records) = state.name_overrides_for(&resource.id) else {
                continue;
            };
            #[allow(clippy::iter_over_hash_type)]
            // sorted immediately: diagnostic order is independent of map iteration
            let mut records = records.iter().collect::<Vec<_>>();
            records.sort_by_key(|(attribute, _)| *attribute);
            for (attribute, record) in records {
                let prefix_authored = resource.prefixes.contains_key(attribute);
                let written = if prefix_authored {
                    None
                } else {
                    resource
                        .attributes
                        .get(attribute)
                        .and_then(|value| match value {
                            Value::Concrete(ConcreteValue::String(value)) => {
                                Some(value.expose_plaintext())
                            }
                            _ => None,
                        })
                };
                let reason = if record.original_value.is_none() {
                    Some("")
                } else if prefix_authored {
                    None
                } else if resource
                    .attributes
                    .get(attribute)
                    .is_some_and(|value| !matches!(value, Value::Concrete(_)))
                {
                    Some(
                        "\n  The configured value is not known before apply, so it cannot be compared with the recorded names.",
                    )
                } else if written == record.original_value.as_deref() {
                    Some("")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    let quoted =
                        |value: &str| serde_json::to_string(value).expect("string encoding");
                    let suggested_prefix = record
                        .original_value
                        .as_deref()
                        .map(|original| format!("{original}-"))
                        .unwrap_or_else(|| {
                            record.temp_value.rsplit_once('-').map_or_else(
                                || format!("{}-", record.temp_value),
                                |(prefix, _)| format!("{prefix}-"),
                            )
                        });
                    return Err(Box::new(NameOverrideAdmissionError {
                        resource: resource.id.clone(),
                        attribute: attribute.clone(),
                        temporary: record.temp_value.clone(),
                        configuration: written.map_or_else(String::new, |value| {
                            format!(" (the configuration says {})", quoted(value))
                        }),
                        keep: quoted(&record.temp_value),
                        instruction: if record.original_value.is_none() {
                            "The original configuration value was not recorded; configuration changes alone cannot admit this record.\n  The recorded real name is"
                        } else {
                            "Write the real name to keep this resource"
                        },
                        replacement: if record.original_value.is_none() {
                            format!(
                                "After recovering the record's provenance, write {attribute}_prefix = {} or another name to replace it in the next apply",
                                quoted(&suggested_prefix)
                            )
                        } else {
                            format!(
                                "or write {attribute}_prefix = {} or another name to replace it in the next apply",
                                quoted(&suggested_prefix)
                            )
                        },
                        reason,
                    }));
                }
                cleanup.notes.push(format!(
                    "Note: {} no longer records the temporary name '{}' for \"{}\"; this apply removes the record.",
                    resource.id, record.temp_value, attribute,
                ));
                for id in [
                    resource.id.clone(),
                    state.name_override_origin(&resource.id),
                ] {
                    cleanup
                        .removals
                        .entry(id)
                        .or_default()
                        .insert(attribute.clone());
                }
            }
        }
        Ok((Self { inputs }, cleanup))
    }

    pub fn inputs(&self) -> &T {
        &self.inputs
    }
    pub fn into_inputs(self) -> T {
        self.inputs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::{ApplyTimeUnknown, DeferredValue, Resource, Value};

    #[test]
    fn fix1_absent_recorded_attribute_is_admitted_for_cleanup() {
        let resource: Resource = Resource::with_provider("test", "Resource", "r", None);
        let records = HashMap::from([(
            resource.id.clone(),
            HashMap::from([(
                "name".into(),
                NameOverride {
                    temp_value: "a-9774f418".into(),
                    original_value: Some("a".into()),
                },
            )]),
        )]);
        let (_, cleanup) = NameOverrideAdmitted::admit(vec![resource.clone()], &records)
            .expect("absence is an ordinary configuration change");
        let mut remaining = records[&resource.id].clone();
        cleanup.remove_from(&resource.id, &mut remaining);
        assert!(remaining.is_empty());

        let known_non_string = resource.clone().with_attribute(
            "name",
            Value::Concrete(crate::resource::ConcreteValue::Int(42)),
        );
        assert!(NameOverrideAdmitted::admit(vec![known_non_string], &records).is_ok());

        let unknown = resource.with_attribute(
            "name",
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
        );
        let error = NameOverrideAdmitted::admit(vec![unknown], &records).unwrap_err();
        assert!(
            error.to_string().contains("not known before apply"),
            "{error}"
        );
    }
}
