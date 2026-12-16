//! Admission of persisted exports to the source's consumer-visible contract.

use crate::value::{PersistedExportValue, PersistedValueDecodeError};
use std::collections::BTreeMap;
#[cfg(any(test, feature = "test-utils"))]
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;

use super::{ResolvedUpstreamSource, SourceSurface, UpstreamExportType};
use crate::resource::{Value, knowledge::KnowledgeContext};
use crate::validation::deferred_types::ProviderTypeCheckContext;
use crate::validation::typecheck::{TypeExprValueError, TypecheckProviderContext};

/// Loaded upstream snapshots. An absent binding remains unknown; an admitted
/// empty snapshot establishes that all its exports are absent.
pub type AdmittedRemoteBindings = BTreeMap<String, AdmittedUpstreamExports>;

/// A policy-classified export snapshot accepted by binding installation.
///
/// Known source types have passed admission. When the source has no known type,
/// values are explicitly installed without source-type admission; consumers still
/// check their actual values against destination types. This also covers explicit
/// named declarations unavailable in the consumer's installed schemas. Only
/// admission constructs this snapshot; it has no mutable view or deserialization
/// path.
///
/// ```compile_fail
/// use carina_core::upstream_exports::AdmittedUpstreamExports;
/// let exports = AdmittedUpstreamExports { values: Default::default() };
/// ```
///
/// ```compile_fail,E0308
/// use std::collections::BTreeMap;
/// use carina_core::{binding_index::IterableBindings, resource::Value};
/// fn install(raw: BTreeMap<String, BTreeMap<String, Value>>) {
///     let _ = IterableBindings::from_upstream_only(raw);
/// }
/// ```
/// Admission requires resolver-produced surface evidence, even when it is unavailable.
///
/// ```compile_fail
/// use carina_core::{resource::Value, upstream_exports::AdmittedUpstreamExports};
/// use carina_core::validation::deferred_types::ProviderTypeCheckContext;
/// fn bypass(session: &dyn ProviderTypeCheckContext) {
///     let _ = AdmittedUpstreamExports::admit_snapshot("orgs", None, Default::default(), session);
/// }
/// ```
///
/// ```compile_fail
/// use carina_core::upstream_exports::AdmittedUpstreamExports;
/// use carina_core::validation::deferred_types::ProviderTypeCheckContext;
/// fn bypass(session: &dyn ProviderTypeCheckContext) {
///     let _ = AdmittedUpstreamExports::decode_and_admit("orgs", None, std::iter::empty(), session);
/// }
/// ```
/// A parsed directory cannot be relabelled as an unrelated upstream binding.
///
/// ```compile_fail
/// use carina_core::{config_loader::LoadedConfig, paths::ResolvedPath};
/// use carina_core::upstream_exports::{resolve_upstream_source_surface, AdmittedUpstreamExports};
/// use carina_core::validation::deferred_types::ProviderTypeCheckContext;
/// fn relabel(loaded_a: &LoadedConfig, source_b: &ResolvedPath, session: &dyn ProviderTypeCheckContext, schemas: &carina_core::schema::SchemaRegistry) {
///     let surface_a = resolve_upstream_source_surface(loaded_a, source_b, session, schemas).unwrap();
///     let _ = AdmittedUpstreamExports::admit_snapshot("binding_b", &surface_a, Default::default(), session);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AdmittedUpstreamExports {
    values: Arc<BTreeMap<String, Value>>,
}

impl crate::resource::DifferEq for AdmittedUpstreamExports {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            values: left_values,
        } = self;
        let Self {
            values: right_values,
        } = other;
        crate::resource::DifferEq::differ_eq(left_values, right_values)
    }
}

#[derive(Debug)]
pub enum UpstreamExportAdmissionError {
    AuthoredPayload(crate::resolver::ResolutionError),
    /// A selected key is absent from the admitted, consumer-visible snapshot.
    MissingReferencedExports {
        binding: String,
    },
    InvalidValue {
        binding: String,
        key: String,
        error: Box<TypeExprValueError>,
    },
    UnresolvedValue {
        binding: String,
        key: String,
        error: crate::resource::knowledge::KnowledgeError,
    },
    Decode {
        binding: String,
        key: String,
        error: PersistedValueDecodeError,
    },
}

impl UpstreamExportAdmissionError {
    /// Publication gaps can be deferred by refresh; invalid values cannot.
    pub fn is_unpublished_value(&self) -> bool {
        match self {
            Self::MissingReferencedExports { .. } => true,
            Self::AuthoredPayload(_) => false,
            Self::InvalidValue { .. } | Self::UnresolvedValue { .. } | Self::Decode { .. } => false,
        }
    }
}

impl std::fmt::Display for UpstreamExportAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthoredPayload(error) => error.fmt(f),
            Self::MissingReferencedExports { binding } => write!(
                f,
                "upstream_state '{binding}': referenced exports are not in the upstream's saved state; apply the upstream first"
            ),
            Self::InvalidValue { binding, key, .. }
            | Self::UnresolvedValue { binding, key, .. }
            | Self::Decode { binding, key, .. } => write!(f, "upstream export '{binding}.{key}'"),
        }
    }
}

impl std::error::Error for UpstreamExportAdmissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::AuthoredPayload(error) => error,
            Self::MissingReferencedExports { .. } => return None,
            Self::InvalidValue { error, .. } => error.as_ref(),
            Self::UnresolvedValue { error, .. } => error,
            Self::Decode { error, .. } => error,
        })
    }
}

impl ResolvedUpstreamSource {
    /// An unavailable source surface intentionally installs all supplied keys
    /// without source-type checking. Consumers still check the actual values.
    pub fn admit_snapshot(
        &self,
        values: impl IntoIterator<Item = (String, Value)>,
        context: &dyn ProviderTypeCheckContext,
    ) -> Result<AdmittedUpstreamExports, UpstreamExportAdmissionError> {
        AdmittedUpstreamExports::admit_supplied(
            self.binding(),
            &self.surface,
            values,
            |value| Ok(Some(value)),
            context,
            &[],
        )
    }

    /// Select source keys before decoding persisted values. Stale keys are never
    /// decoded; top-level null stays absent; installed nested nulls are errors.
    pub fn decode_and_admit<'a>(
        &self,
        values: impl IntoIterator<Item = (String, &'a PersistedExportValue)>,
        context: &dyn ProviderTypeCheckContext,
    ) -> Result<AdmittedUpstreamExports, UpstreamExportAdmissionError> {
        AdmittedUpstreamExports::admit_supplied(
            self.binding(),
            &self.surface,
            values,
            PersistedExportValue::decode,
            context,
            &[],
        )
    }
}

impl ResolvedUpstreamSource {
    /// Source admission remains mandatory. If its contract fails, first resolve
    /// pending authored payloads against the decoded snapshot so their own
    /// fallible mint can report the authored position. No provisional bindings
    /// can be returned or installed by this path.
    pub fn decode_and_admit_with_authored_payloads<'a>(
        &self,
        values: impl IntoIterator<Item = (String, &'a PersistedExportValue)>,
        context: &dyn ProviderTypeCheckContext,
        authored: &[Value],
    ) -> Result<AdmittedUpstreamExports, UpstreamExportAdmissionError> {
        AdmittedUpstreamExports::admit_supplied(
            self.binding(),
            &self.surface,
            values,
            PersistedExportValue::decode,
            context,
            authored,
        )
    }
}

impl AdmittedUpstreamExports {
    fn admit_supplied<S>(
        binding: &str,
        surface: &SourceSurface,
        values: impl IntoIterator<Item = (String, S)>,
        decode: impl Fn(S) -> Result<Option<Value>, PersistedValueDecodeError>,
        context: &dyn ProviderTypeCheckContext,
        authored: &[Value],
    ) -> Result<Self, UpstreamExportAdmissionError> {
        let supplied: BTreeMap<_, _> = values.into_iter().collect();
        let mut decoded = BTreeMap::new();
        for (key, supplied) in supplied {
            if surface
                .entries
                .as_ref()
                .is_some_and(|entries| !entries.contains_key(&key))
            {
                continue;
            }
            let Some(value) =
                decode(supplied).map_err(|error| UpstreamExportAdmissionError::Decode {
                    binding: binding.into(),
                    key: key.clone(),
                    error,
                })?
            else {
                continue;
            };
            decoded.insert(key, value);
        }
        let mut admitted = BTreeMap::new();
        for (key, value) in &decoded {
            let declaration = surface
                .entries
                .as_ref()
                .and_then(|entries| entries.get(key));
            let known = value
                .knowledge(&KnowledgeContext::validation())
                .and_then(|proof| proof.into_classification().into_known())
                .map_err(|error| UpstreamExportAdmissionError::UnresolvedValue {
                    binding: binding.into(),
                    key: key.clone(),
                    error,
                })?;
            // None covers unavailable declarations, unchecked declarations,
            // and uncheckable inferred exports: InstalledWithoutSourceType.
            let expected = declaration.and_then(|entry| match &entry.static_type {
                UpstreamExportType::Static(static_type) => static_type.known(),
                UpstreamExportType::Uncheckable(_) | UpstreamExportType::InferenceNotRun => None,
            });
            if let Some(expected) = expected
                && let Err(error) = TypecheckProviderContext::for_session(context)
                    .check_upstream_export_constraints(expected, &known)
                    .require_provider_schemas()
            {
                crate::binding_index::ResolvedBindings::check_authored_payloads_for_snapshot(
                    binding, &decoded, authored, context,
                )
                .map_err(UpstreamExportAdmissionError::AuthoredPayload)?;
                return Err(UpstreamExportAdmissionError::InvalidValue {
                    binding: binding.into(),
                    key: key.clone(),
                    error: Box::new(error.into_upstream_diagnostic()),
                });
            }
            admitted.insert(key.clone(), value.clone());
        }
        Ok(Self {
            values: Arc::new(admitted),
        })
    }
}

impl Deref for AdmittedUpstreamExports {
    type Target = BTreeMap<String, Value>;

    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

/// Install hand-built resolver fixtures without source-type checking.
/// This adapter does not read source directories or provider metadata.
#[cfg(any(test, feature = "test-utils"))]
pub fn remote_bindings_for_test(
    bindings: HashMap<String, HashMap<String, Value>>,
) -> AdmittedRemoteBindings {
    use crate::parser::ProviderContext;

    let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
    bindings
        .into_iter()
        .map(|(name, values)| {
            let admitted =
                crate::validation::deferred_types::with_session_for_test(&context, |session| {
                    ResolvedUpstreamSource::for_test(&name, None).admit_snapshot(values, session)
                })
                .expect("remote fixture values are fully resolved");
            (name, admitted)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{ProviderContext, ResourceTypePath, TypeExpr};
    use crate::resource::ConcreteValue;

    #[test]
    fn issue_4491_admitted_upstream_keys_are_alphabetical_at_both_levels() {
        let expected = ["alpha", "beta", "theta", "zeta"];
        for _ in 0..8 {
            let bindings = remote_bindings_for_test(
                expected
                    .iter()
                    .rev()
                    .map(|binding| {
                        (
                            (*binding).to_owned(),
                            expected
                                .iter()
                                .rev()
                                .map(|key| {
                                    ((*key).to_owned(), Value::Concrete(ConcreteValue::Int(1)))
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            );
            assert_eq!(
                bindings.keys().map(String::as_str).collect::<Vec<_>>(),
                expected
            );
            for values in bindings.values() {
                assert_eq!(
                    values.keys().map(String::as_str).collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }

    #[test]
    fn round1_2_admission_never_displays_upstream_scalar_contents() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let declarations = HashMap::from([(
            "tokens".into(),
            super::super::UpstreamExportEntry {
                static_type: UpstreamExportType::Static(ConsumerExportStaticType::Declared(
                    StaticType::Known(ConsumerResolvedType::new(TypeExpr::List(Box::new(
                        TypeExpr::Int,
                    )))),
                )),
                value: None,
            },
        )]);
        let token = "tok_live_do_not_disclose_4a_987654";
        let error = crate::validation::deferred_types::with_session_for_test(&context, |session| {
            ResolvedUpstreamSource::for_test("orgs", Some(&declarations)).admit_snapshot(
                HashMap::from([(
                    "tokens".into(),
                    Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String(token.into()),
                    )])),
                )]),
                session,
            )
        })
        .unwrap_err();
        let mut messages = vec![error.to_string()];
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            messages.push(cause.to_string());
            source = cause.source();
        }
        let message = messages.join("\n");
        assert!(
            !message.contains(token),
            "upstream contents leaked: {message}"
        );
        for fragment in [
            "upstream export 'orgs.tokens'",
            "list element 0",
            "expected Int",
            "got string",
        ] {
            assert!(message.contains(fragment), "{message}");
        }
    }

    #[test]
    fn round1_2_struct_errors_name_leaf_expected_type_and_actual_kind() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let declarations = HashMap::from([(
            "object".into(),
            super::super::UpstreamExportEntry {
                static_type: UpstreamExportType::Static(ConsumerExportStaticType::Declared(
                    StaticType::Known(ConsumerResolvedType::new(TypeExpr::Struct {
                        fields: vec![("count".into(), TypeExpr::Int)],
                    })),
                )),
                value: None,
            },
        )]);
        for (fields, leaf, kind) in [
            (indexmap::IndexMap::new(), "count", "missing"),
            (
                indexmap::IndexMap::from([
                    ("count".into(), Value::Concrete(ConcreteValue::Int(7))),
                    (
                        "extra".into(),
                        Value::Concrete(ConcreteValue::String("tok_private_extra".into())),
                    ),
                ]),
                "extra",
                "string",
            ),
        ] {
            let error =
                crate::validation::deferred_types::with_session_for_test(&context, |session| {
                    ResolvedUpstreamSource::for_test("orgs", Some(&declarations)).admit_snapshot(
                        HashMap::from([(
                            "object".into(),
                            Value::Concrete(ConcreteValue::Map(fields)),
                        )]),
                        session,
                    )
                })
                .unwrap_err();
            let detail = std::error::Error::source(&error).unwrap().to_string();
            assert!(
                detail.contains(leaf)
                    && detail.contains("expected ")
                    && detail.contains(&format!("got {kind}")),
                "{detail}"
            );
            assert!(!detail.contains("tok_private_extra"), "{detail}");
        }
    }

    #[test]
    fn review_5_unresolved_export_preserves_knowledge_error_source() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let declarations = HashMap::from([(
            "broken".into(),
            super::super::UpstreamExportEntry {
                static_type: UpstreamExportType::Static(
                    crate::static_type::ConsumerExportStaticType::Declared(
                        crate::static_type::StaticType::Known(
                            crate::static_type::ConsumerResolvedType::new(TypeExpr::Int),
                        ),
                    ),
                ),
                value: None,
            },
        )]);
        let error = crate::validation::deferred_types::with_session_for_test(&context, |session| {
            ResolvedUpstreamSource::for_test("up", Some(&declarations)).admit_snapshot(
                HashMap::from([(
                    "broken".into(),
                    Value::root_resource_ref("waiting", "id", vec![]),
                )]),
                session,
            )
        })
        .unwrap_err();
        let cause = std::error::Error::source(&error)
            .expect("admission must retain the knowledge classification failure");
        assert!(
            cause
                .downcast_ref::<crate::resource::knowledge::KnowledgeError>()
                .is_some(),
            "{cause:?}"
        );
    }
    use crate::static_type::{
        ConsumerExportStaticType, ConsumerResolvedType, NotInferableReason, StaticType,
    };

    struct NoWarnings;

    impl crate::validation::deferred_types::ProviderTypeCheckSink for NoWarnings {
        fn record(
            &mut self,
            diagnostic: crate::validation::deferred_types::ProviderTypeCheckDiagnostic,
        ) {
            panic!("source admission emitted a diagnostic: {diagnostic:?}");
        }
    }

    fn install_number(static_type: UpstreamExportType) -> AdmittedUpstreamExports {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let declarations = HashMap::from([(
            "number".into(),
            super::super::UpstreamExportEntry {
                static_type,
                value: None,
            },
        )]);
        let checks =
            crate::validation::deferred_types::TypeCheckSession::run(&context, |session| {
                ResolvedUpstreamSource::for_test("orgs", Some(&declarations)).admit_snapshot(
                    HashMap::from([("number".into(), Value::Concrete(ConcreteValue::Int(73)))]),
                    session,
                )
            });
        assert!(checks.diagnostics().is_empty());
        checks.publish(&mut NoWarnings).unwrap()
    }

    #[test]
    fn inference_not_run_installs_without_source_admission() {
        let installed = install_number(UpstreamExportType::InferenceNotRun);
        crate::assert_differ_eq!(installed["number"], Value::Concrete(ConcreteValue::Int(73)));
    }

    #[test]
    fn valid_inferred_unchecked_exports_reach_consumers_unchanged_without_warning() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let expected = TypeExpr::DottedUnresolved(ResourceTypePath::new("unavailable", "Thing.Id"));
        let StaticType::Unchecked(unnameable) =
            crate::validation::resolve_consumer_static_type(&expected, &context)
        else {
            panic!("fixture named type must be unresolved");
        };
        let reasons = vec![
            crate::upstream_exports::UntypeableExportReason::NotInferable(
                NotInferableReason::ValueDependent {
                    reason: "type unavailable for a conversion-carrying metadata query".into(),
                },
            ),
            crate::upstream_exports::UntypeableExportReason::NotInferable(
                NotInferableReason::MissingValue,
            ),
            crate::upstream_exports::UntypeableExportReason::NotInferable(
                NotInferableReason::NonInferableBinding {
                    binding: "producer".into(),
                },
            ),
            crate::upstream_exports::UntypeableExportReason::NotInferable(
                NotInferableReason::SchemaUnavailable {
                    binding: "producer".into(),
                },
            ),
            crate::upstream_exports::UntypeableExportReason::NotInferable(
                NotInferableReason::CustomTypeSchemaUnavailable {
                    identity: crate::schema::TypeIdentity::from_schema_type(
                        "unavailable",
                        "Thing",
                        "Id",
                    ),
                },
            ),
            crate::upstream_exports::UntypeableExportReason::Unnameable(unnameable),
        ];
        for reason in reasons {
            let installed = install_number(UpstreamExportType::Uncheckable(reason));
            crate::assert_differ_eq!(installed["number"], Value::Concrete(ConcreteValue::Int(73)));

            let known = installed["number"]
                .knowledge(&KnowledgeContext::validation())
                .unwrap()
                .into_classification()
                .into_known()
                .unwrap();
            assert!(
                crate::validation::deferred_types::with_session_for_test(&context, |session| {
                    TypecheckProviderContext::for_session(session)
                        .check_resolved_constraints(&TypeExpr::String, &known)
                        .require_provider_schemas()
                })
                .is_err(),
                "destination admission must still check the actual Int value"
            );
        }
    }

    #[test]
    fn declared_and_inferred_known_exports_are_checked() {
        for static_type in [
            ConsumerExportStaticType::Declared(StaticType::Known(ConsumerResolvedType::new(
                TypeExpr::Int,
            ))),
            ConsumerExportStaticType::Inferred(ConsumerResolvedType::new(TypeExpr::Int).into()),
        ] {
            let installed = install_number(UpstreamExportType::Static(static_type));
            crate::assert_differ_eq!(installed["number"], Value::Concrete(ConcreteValue::Int(73)));
        }
    }

    #[test]
    fn named_export_without_provider_metadata_installs_without_source_admission() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let expected = TypeExpr::DottedUnresolved(ResourceTypePath::new("unavailable", "Thing.Id"));
        let declarations = HashMap::from([(
            "id".into(),
            super::super::UpstreamExportEntry {
                static_type: UpstreamExportType::Static(ConsumerExportStaticType::Declared(
                    crate::validation::resolve_consumer_static_type(&expected, &context),
                )),
                value: None,
            },
        )]);
        let checks =
            crate::validation::deferred_types::TypeCheckSession::run(&context, |session| {
                ResolvedUpstreamSource::for_test("orgs", Some(&declarations)).admit_snapshot(
                    HashMap::from([(
                        "id".into(),
                        Value::Concrete(ConcreteValue::String("id-123".into())),
                    )]),
                    session,
                )
            });
        assert!(checks.diagnostics().is_empty());
        let installed = checks.publish(&mut NoWarnings).unwrap();
        crate::assert_differ_eq!(
            installed["id"],
            Value::Concrete(ConcreteValue::String("id-123".into()))
        );
    }
}
