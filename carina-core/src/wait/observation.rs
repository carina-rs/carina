use std::collections::BTreeMap;

use crate::resource::{
    ConcreteValue, DeferredValue, ResourceId, SnapshotValue as Value, ValueKind,
};
use crate::value::{ProtectedObservation, format_attribute_user_facing};
use crate::wait::predicate::{AttrPath, WaitPredicate};

/// A protected provider read and the paths watched by one wait poll.
/// Progress formatting can read only the protected observation; evaluation and
/// wait bindings retain the separate raw read in the executor.
///
/// `watched_attrs` comes from the predicate, in evaluation order.
///
/// ```compile_fail,E0599
/// use carina_core::wait::WaitObservation;
/// fn raw(observation: &WaitObservation<'_>) {
///     let _ = observation.last_attrs();
/// }
/// ```
#[derive(Debug)]
pub struct WaitObservation<'a> {
    binding: &'a str,
    watched_attrs: Vec<&'a AttrPath>,
    protected_observation: &'a ProtectedObservation,
}

impl<'a> WaitObservation<'a> {
    /// Borrow a protected read and derive watched paths from the predicate.
    pub fn new(
        binding: &'a str,
        predicate: &'a WaitPredicate,
        protected_observation: &'a ProtectedObservation,
    ) -> Self {
        Self {
            binding,
            watched_attrs: predicate.watched_attrs(),
            protected_observation,
        }
    }

    pub fn binding(&self) -> &str {
        self.binding
    }

    pub fn target_id(&self) -> &ResourceId {
        self.protected_observation.id()
    }

    pub fn watched_attrs(&self) -> &[&AttrPath] {
        &self.watched_attrs
    }

    /// Format the first present watched path, falling back to the first
    /// attribute in raw key order. A wholly protected ancestor masks the
    /// watched path even though its children cannot be traversed for display.
    pub fn format_progress_attribute(&self) -> String {
        let protected_attributes = self.protected_observation.display_attributes();
        self.watched_attrs
            .iter()
            .find_map(|path| {
                let (root, rest) = path.segments().split_first()?;
                let value =
                    rest.iter()
                        .try_fold(
                            protected_attributes.get(root)?,
                            |value, segment| match value {
                                Value::Deferred(DeferredValue::Secret(_)) => Some(value),
                                Value::Deferred(DeferredValue::Placeholder(leaf))
                                    if leaf.redacted_secret_hash().is_some() =>
                                {
                                    Some(value)
                                }
                                Value::Concrete(ConcreteValue::Map(map)) => map.get(segment),
                                _ => None,
                            },
                        )?;
                Some(format_attribute_user_facing(
                    &path.segments().join("."),
                    value,
                ))
            })
            .or_else(|| {
                protected_attributes
                    .first_key_value()
                    .map(|(key, value)| format_attribute_user_facing(key, value))
            })
            .unwrap_or_else(|| "no observed attributes".to_string())
    }
}

/// Format every protected attribute in raw key order for a wait timeout.
pub(crate) fn format_wait_protected_attributes(
    protected_observation: &ProtectedObservation,
) -> String {
    let protected_attributes = protected_observation.display_attributes();
    if protected_attributes.is_empty() {
        return "no observed attributes".to_string();
    }
    protected_attributes
        .iter()
        .map(|(key, value)| format_attribute_user_facing(key, value))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Project just the watched historical paths into live evaluation input.
/// Unrelated hash leaves never enter the predicate evaluator.
pub(crate) fn evaluation_inputs(
    predicate: &WaitPredicate,
    attributes: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, crate::resource::Value>, crate::resource::UnavailableSecretError> {
    use crate::resource::{AccessMissPolicy, ConcreteValue, PathSegment, SnapshotSelectionError};
    let mut inputs = BTreeMap::new();
    for path in predicate.watched_attrs() {
        let (root, rest) = path
            .segments()
            .split_first()
            .expect("attribute paths are nonempty");
        let Some(snapshot) = attributes.get(root) else {
            continue;
        };
        let segments = rest
            .iter()
            .map(|name| PathSegment::Field { name: name.clone() })
            .collect::<Vec<_>>();
        let mut value = match snapshot.select_path(&segments, root, AccessMissPolicy::Error) {
            Ok(value) => value,
            Err(SnapshotSelectionError::UnavailableSecret(error)) => return Err(error),
            Err(SnapshotSelectionError::Access(_) | SnapshotSelectionError::DeferredMiss(_)) => {
                continue;
            }
        };
        for key in rest.iter().rev() {
            value = crate::resource::Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from(
                [(key.clone(), value)],
            )));
        }
        inputs.insert(root.clone(), value);
    }
    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use indexmap::IndexMap;

    use super::WaitObservation;
    use crate::resource::{ConcreteValue, ResourceId, SnapshotValue as Value};
    use crate::wait::predicate::{AttrPath, WaitPredicate};

    fn string_value(value: &str) -> Value {
        Value::Concrete(ConcreteValue::String(value.to_string().into()))
    }

    fn equals_predicate(attr: AttrPath, value: &str) -> WaitPredicate {
        WaitPredicate::equals(
            attr,
            serde_json::from_value::<crate::wait::WaitRhs>(
                serde_json::json!({"String": format!("'{value}'")}),
            )
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn progress_uses_first_present_watched_attribute() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let status = AttrPath::single("status");
        let predicate = equals_predicate(status.clone(), "pending");
        let last_attrs = BTreeMap::from([
            ("arn".to_string(), string_value("arn:demo")),
            ("status".to_string(), string_value("pending")),
        ]);

        let protected_observation = crate::value::ProtectedObservation::classified(
            &crate::resource::SnapshotState::existing(target_id, last_attrs),
        );
        let observation = WaitObservation::new("demo_ready", &predicate, &protected_observation);

        assert_eq!(observation.format_progress_attribute(), "status=pending");
    }

    #[test]
    fn progress_walks_multi_segment_path() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let renewal_status =
            AttrPath::try_new(vec!["renewal_summary".into(), "renewal_status".into()]).unwrap();
        let predicate = equals_predicate(renewal_status.clone(), "PENDING");
        let leaf = string_value("PENDING");
        let last_attrs = BTreeMap::from([(
            "renewal_summary".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "renewal_status".to_string(),
                leaf.clone(),
            )]))),
        )]);

        let protected_observation = crate::value::ProtectedObservation::classified(
            &crate::resource::SnapshotState::existing(target_id, last_attrs),
        );
        let observation = WaitObservation::new("demo_ready", &predicate, &protected_observation);

        assert_eq!(
            observation.format_progress_attribute(),
            "renewal_summary.renewal_status=PENDING"
        );
    }

    #[test]
    fn progress_falls_back_when_no_watched_attribute_is_present() {
        let target_id = ResourceId::with_identity("aws.test.Resource", "demo");
        let xyz = AttrPath::single("xyz");
        let predicate = equals_predicate(xyz, "present");
        let last_attrs = BTreeMap::from([("arn".to_string(), string_value("arn:demo"))]);

        let protected_observation = crate::value::ProtectedObservation::classified(
            &crate::resource::SnapshotState::existing(target_id, last_attrs),
        );
        let observation = WaitObservation::new("demo_ready", &predicate, &protected_observation);

        assert_eq!(observation.format_progress_attribute(), "arn=arn:demo");
    }
}
