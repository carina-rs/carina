//! Discovery can record unchecked exports; reading a reference cannot.

use std::borrow::Cow;

use super::{UpstreamExportEntries, UpstreamExportType};
use crate::provider_text::DiagnosticText;
use crate::static_type::{
    ConsumerExportStaticType, ConsumerStaticType, NotInferableReason, UnnameableInConsumer,
};

/// A used inferred export has passed consumer resolution. Reference users get
/// only exact kind evidence: the lossy inferred TypeExpr is not exposed here.
/// Explicit declarations retain their existing consumer resolution policy.
///
/// ```compile_fail,E0308
/// use carina_core::static_type::{StaticType, NotInferableReason};
/// use carina_core::upstream_exports::UpstreamReferenceType;
/// let _ = UpstreamReferenceType::Inferred(&StaticType::Unchecked(NotInferableReason::MissingValue));
/// ```
#[derive(Debug, Clone, Copy)]
pub enum UpstreamReferenceType<'a> {
    Declared(&'a ConsumerStaticType),
    Inferred(Option<&'a crate::parser::retained::ExactInferredKind>),
}

impl UpstreamReferenceType<'_> {
    pub fn declared_known(&self) -> Option<&crate::parser::TypeExpr> {
        match self {
            Self::Declared(ty) => ty.known(),
            Self::Inferred(_) => None,
        }
    }
}

/// A binding surface exposes only fallible reference resolution, never the raw
/// unchecked discovery entries. Constructed by the binding index/discovery seam.
///
/// ```compile_fail,E0451
/// use carina_core::upstream_exports::UpstreamReferenceExports;
/// let entries = Default::default();
/// let _ = UpstreamReferenceExports { entries: &entries, providers: todo!() };
/// ```
#[derive(Clone, Copy)]
pub struct UpstreamReferenceExports<'a> {
    entries: &'a UpstreamExportEntries,
    providers: crate::parser::DeclaredProviderKinds<'a>,
}

impl std::fmt::Debug for UpstreamReferenceExports<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamReferenceExports")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

/// Reference checking accepts this view instead of discovery entries. Its
/// binding surfaces expose only checked types or an explicit lookup error.
///
/// ```compile_fail,E0308
/// use carina_core::parser::AnalysisTree;
/// use carina_core::upstream_exports::{UpstreamExports, check_upstream_state_for_iterable_shapes};
/// fn bypass(tree: &AnalysisTree<'_>, raw: &UpstreamExports) {
///     check_upstream_state_for_iterable_shapes(tree, raw);
/// }
/// ```
///
/// Resolver publication ownership can only be minted by the expression report.
///
/// ```compile_fail,E0451
/// use carina_core::{parser::{Located, retained::ReportedExpressionRejection}, static_type::InferenceError};
/// fn fabricate(finding: Box<Located<InferenceError>>) -> ReportedExpressionRejection {
///     ReportedExpressionRejection { finding }
/// }
/// ```
pub struct UpstreamReferenceTypes<
    'a,
    B: crate::resource::BindingAddress = crate::resource::RelativeBindingName,
> {
    entries: &'a super::UpstreamExports<B>,
    providers: crate::parser::DeclaredProviderKinds<'a>,
}

impl<'a, B: crate::resource::BindingAddress> UpstreamReferenceTypes<'a, B> {
    pub fn for_analysis<'tree: 'a, D, E>(
        tree: &super::UpstreamAnalysis<'tree, D, B, E>,
        entries: &'a super::UpstreamExports<B>,
    ) -> Self
    where
        D: crate::parser::DeferredForPhaseTraversal<
                crate::resource::ParserPlaceholder,
                crate::resource::ParserPlaceholder,
                B,
            >,
    {
        Self {
            entries,
            providers: tree
                .file()
                .parser_binding_metadata
                .syntax()
                .provider_kinds(),
        }
    }

    pub fn get(&self, binding: &B) -> Option<UpstreamReferenceExports<'_>> {
        self.entries
            .get(binding)
            .map(|entries| UpstreamReferenceExports::new(entries, self.providers))
    }
}

impl<'a> UpstreamReferenceExports<'a> {
    pub(crate) fn new(
        entries: &'a UpstreamExportEntries,
        providers: crate::parser::DeclaredProviderKinds<'a>,
    ) -> Self {
        Self { entries, providers }
    }

    pub fn keys(&self) -> impl Iterator<Item = &'a String> {
        self.entries.keys()
    }

    pub fn resolve(
        &self,
        binding: &str,
        export: &str,
    ) -> Result<Option<UpstreamReferenceType<'a>>, Box<UntypeableExportUse>> {
        let Some(entry) = self.entries.get(export) else {
            return Ok(None);
        };
        let reason = match &entry.static_type {
            UpstreamExportType::Static(ConsumerExportStaticType::Declared(ty)) => {
                return Ok(Some(UpstreamReferenceType::Declared(ty)));
            }
            UpstreamExportType::Static(ConsumerExportStaticType::Inferred(ty)) => {
                return Ok(Some(UpstreamReferenceType::Inferred(ty.exact_kind())));
            }
            UpstreamExportType::Uncheckable(reason) => reason
                .resolve_for_consumer(|provider| self.providers.declares(provider))
                .into_owned(),
            UpstreamExportType::InferenceNotRun => UntypeableExportReason::InferenceNotRun,
        };
        Err(Box::new(UntypeableExportUse {
            binding: binding.into(),
            export: export.into(),
            reason,
        }))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UntypeableExportReason {
    Forwarded {
        reference: String,
        type_hint: Option<String>,
    },
    ProviderNotDeclared {
        provider: String,
    },
    ProviderSchemaUnavailable {
        provider: String,
    },
    NotInferable(NotInferableReason),
    Unnameable(UnnameableInConsumer),
    InferenceNotRun,
}

impl UntypeableExportReason {
    /// Classify missing schema evidence using the consumer's provider declarations.
    pub fn resolve_for_consumer(
        &self,
        declares_provider: impl FnOnce(&str) -> bool,
    ) -> Cow<'_, Self> {
        match self {
            Self::ProviderSchemaUnavailable { provider } if !declares_provider(provider) => {
                Cow::Owned(Self::ProviderNotDeclared {
                    provider: provider.clone(),
                })
            }
            _ => Cow::Borrowed(self),
        }
    }
}

impl std::fmt::Display for UntypeableExportReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Forwarded { reference, .. } => write!(
                f,
                "forwards '{}' from another upstream_state",
                DiagnosticText::new(reference)
            ),
            Self::ProviderNotDeclared { provider } => write!(
                f,
                "comes from provider '{}', which this configuration does not declare",
                DiagnosticText::new(provider)
            ),
            Self::ProviderSchemaUnavailable { provider } => write!(
                f,
                "comes from provider '{}', whose schema is unavailable to this configuration",
                DiagnosticText::new(provider)
            ),
            Self::NotInferable(NotInferableReason::ValueDependent { reason }) => write!(
                f,
                "has a type that depends on its resolved value ({})",
                DiagnosticText::new(reason)
            ),
            Self::NotInferable(NotInferableReason::MissingValue) => {
                f.write_str("has no value from which to infer a type")
            }
            Self::NotInferable(NotInferableReason::NonInferableBinding { binding }) => write!(
                f,
                "depends on binding '{}', whose type cannot be inferred in this context",
                DiagnosticText::new(binding)
            ),
            Self::NotInferable(NotInferableReason::SchemaUnavailable { binding }) => write!(
                f,
                "depends on binding '{}', whose schema is unavailable",
                DiagnosticText::new(binding)
            ),
            Self::NotInferable(NotInferableReason::CustomTypeSchemaUnavailable { identity }) => {
                write!(
                    f,
                    "depends on type '{}', whose provider schema is unavailable",
                    DiagnosticText::new(identity.to_string())
                )
            }
            Self::Unnameable(reason) => write!(
                f,
                "has type '{}', which cannot be resolved in this configuration ({})",
                DiagnosticText::new(reason.original().to_string()),
                reason.resolution_error(),
            ),
            Self::InferenceNotRun => {
                f.write_str("has no type annotation and its type has not been inferred")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UntypeableExportUse {
    binding: String,
    export: String,
    reason: UntypeableExportReason,
}

impl std::fmt::Display for UntypeableExportUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "upstream_state '{}': export '{}' {}, so its type cannot be checked here. ",
            DiagnosticText::new(&self.binding),
            DiagnosticText::new(&self.export),
            self.reason
        )?;
        match &self.reason {
            UntypeableExportReason::Forwarded {
                reference,
                type_hint: Some(ty),
            } => write!(
                f,
                "Declare its type in the upstream, for example '{}: {} = {}'.",
                DiagnosticText::new(&self.export),
                DiagnosticText::new(ty),
                DiagnosticText::new(reference)
            ),
            UntypeableExportReason::Forwarded {
                reference,
                type_hint: None,
            } => write!(
                f,
                "Declare its type in the upstream by adding a type annotation to '{} = {}'.",
                DiagnosticText::new(&self.export),
                DiagnosticText::new(reference)
            ),
            _ => f.write_str("Declare its type in the upstream."),
        }
    }
}

impl std::error::Error for UntypeableExportUse {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{ProviderContext, ResourceTypePath, TypeExpr};
    use crate::static_type::{StaticType, StaticTypeResolutionError};

    fn reject(static_type: UpstreamExportType) -> Box<UntypeableExportUse> {
        let entries = std::collections::HashMap::from([(
            "x".into(),
            super::super::UpstreamExportEntry {
                static_type,
                value: None,
            },
        )]);
        let parsed = crate::parser::parse(
            "provider mock {}",
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        UpstreamReferenceExports::new(
            &entries,
            parsed.parser_binding_metadata.syntax().provider_kinds(),
        )
        .resolve("up", "x")
        .unwrap_err()
    }

    #[test]
    fn upstream_export_display_embeds_cause_without_duplicating_error_chain() {
        for reason in [
            UntypeableExportReason::NotInferable(NotInferableReason::ValueDependent {
                reason: "runtime metadata".into(),
            }),
            UntypeableExportReason::Unnameable(UnnameableInConsumer::new(
                TypeExpr::DottedUnresolved(ResourceTypePath::new("missing", "Thing.Id")),
                StaticTypeResolutionError::UnknownCustomType {
                    name: "missing.Thing.Id".into(),
                },
            )),
        ] {
            let error = crate::static_type::InferenceError::UntypeableUpstreamExport {
                error: reject(UpstreamExportType::Uncheckable(reason)),
            };
            assert!(
                std::error::Error::source(&error).is_none(),
                "Display already includes the cause: {error}"
            );
        }
    }

    #[test]
    fn upstream_reference_resolver_rejects_every_unchecked_reason() {
        let reasons = [
            (
                NotInferableReason::ValueDependent {
                    reason: "runtime metadata".into(),
                },
                "has a type that depends on its resolved value (runtime metadata)",
            ),
            (
                NotInferableReason::MissingValue,
                "has no value from which to infer a type",
            ),
            (
                NotInferableReason::NonInferableBinding {
                    binding: "producer".into(),
                },
                "depends on binding 'producer', whose type cannot be inferred in this context",
            ),
            (
                NotInferableReason::SchemaUnavailable {
                    binding: "producer".into(),
                },
                "depends on binding 'producer', whose schema is unavailable",
            ),
            (
                NotInferableReason::CustomTypeSchemaUnavailable {
                    identity: crate::schema::TypeIdentity::from_schema_type(
                        "missing", "Thing", "Id",
                    ),
                },
                "depends on type 'missing.Thing.Id', whose provider schema is unavailable",
            ),
        ];
        for (reason, text) in reasons {
            let error = reject(UpstreamExportType::Uncheckable(
                UntypeableExportReason::NotInferable(reason),
            ));
            assert_eq!(
                error.to_string(),
                format!(
                    "upstream_state 'up': export 'x' {text}, so its type cannot be checked here. Declare its type in the upstream."
                )
            );
            assert!(std::error::Error::source(&error).is_none());
        }
        for (reason, text, advice) in [
            (
                UntypeableExportReason::Forwarded {
                    reference: "base.x".into(),
                    type_hint: Some("Int".into()),
                },
                "forwards 'base.x' from another upstream_state",
                "Declare its type in the upstream, for example 'x: Int = base.x'.",
            ),
            (
                UntypeableExportReason::Forwarded {
                    reference: "base.x".into(),
                    type_hint: None,
                },
                "forwards 'base.x' from another upstream_state",
                "Declare its type in the upstream by adding a type annotation to 'x = base.x'.",
            ),
            (
                UntypeableExportReason::ProviderNotDeclared {
                    provider: "mock".into(),
                },
                "comes from provider 'mock', which this configuration does not declare",
                "Declare its type in the upstream.",
            ),
            (
                UntypeableExportReason::ProviderSchemaUnavailable {
                    provider: "mock".into(),
                },
                "comes from provider 'mock', whose schema is unavailable to this configuration",
                "Declare its type in the upstream.",
            ),
            (
                UntypeableExportReason::InferenceNotRun,
                "has no type annotation and its type has not been inferred",
                "Declare its type in the upstream.",
            ),
        ] {
            assert_eq!(
                reject(UpstreamExportType::Uncheckable(reason)).to_string(),
                format!(
                    "upstream_state 'up': export 'x' {text}, so its type cannot be checked here. {advice}"
                )
            );
        }
        assert!(
            reject(UpstreamExportType::InferenceNotRun)
                .to_string()
                .contains("has not been inferred")
        );
    }

    #[test]
    fn upstream_reference_unnameable_type_retains_each_resolution_cause() {
        for error in [
            StaticTypeResolutionError::UnknownCustomType {
                name: "missing.Thing.Id".into(),
            },
            StaticTypeResolutionError::UnknownCustomTypeWithSuggestion {
                name: "missing.Thing.Id".into(),
                suggestion: "mock.Thing.Id".into(),
            },
            StaticTypeResolutionError::ConflictingScalarKinds {
                name: "missing.Thing.Id".into(),
                first_kind: crate::schema::RefinedScalarKind::String,
                second_kind: crate::schema::RefinedScalarKind::Int,
            },
            StaticTypeResolutionError::MissingDeclaration {
                name: "missing.Thing.Id".into(),
                reason: "no metadata".into(),
            },
        ] {
            let cause = error.to_string();
            let reason = UnnameableInConsumer::new(
                TypeExpr::DottedUnresolved(ResourceTypePath::new("missing", "Thing.Id")),
                error.clone(),
            );
            let rejected = reject(UpstreamExportType::Uncheckable(
                UntypeableExportReason::Unnameable(reason),
            ));
            assert_eq!(
                rejected.to_string(),
                format!(
                    "upstream_state 'up': export 'x' has type 'missing.Thing.Id', which cannot be resolved in this configuration ({cause}), so its type cannot be checked here. Declare its type in the upstream."
                )
            );
            assert!(std::error::Error::source(&rejected).is_none());
        }
    }

    #[test]
    fn upstream_reference_resolution_preserves_declared_and_typable_inferred_exports() {
        fn shared<T: Send + Sync>() {}
        shared::<UpstreamReferenceExports<'static>>();
        shared::<crate::binding_index::BindingIndex<'static>>();
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let known = crate::validation::resolve_consumer_static_type(&TypeExpr::Int, &context);
        let StaticType::Known(ty) = &known else {
            panic!("primitive type must resolve");
        };
        let entries = std::collections::HashMap::from([
            (
                "declared".into(),
                super::super::UpstreamExportEntry {
                    static_type: UpstreamExportType::Static(ConsumerExportStaticType::Declared(
                        known.clone(),
                    )),
                    value: None,
                },
            ),
            (
                "inferred".into(),
                super::super::UpstreamExportEntry {
                    static_type: UpstreamExportType::Static(ConsumerExportStaticType::Inferred(
                        ty.clone().into(),
                    )),
                    value: None,
                },
            ),
            (
                "unnameable_declaration".into(),
                super::super::UpstreamExportEntry {
                    static_type: UpstreamExportType::Static(ConsumerExportStaticType::Declared(
                        crate::validation::resolve_consumer_static_type(
                            &TypeExpr::DottedUnresolved(ResourceTypePath::new(
                                "missing", "Thing.Id",
                            )),
                            &context,
                        ),
                    )),
                    value: None,
                },
            ),
        ]);
        let providers =
            crate::parser::SyntaxInventory::<crate::resource::RelativeBindingName>::default();
        let references = UpstreamReferenceExports::new(&entries, providers.provider_kinds());
        assert!(matches!(
            references.resolve("up", "declared"),
            Ok(Some(UpstreamReferenceType::Declared(StaticType::Known(_))))
        ));
        assert!(matches!(
            references.resolve("up", "inferred"),
            Ok(Some(UpstreamReferenceType::Inferred(_)))
        ));
        assert!(matches!(
            references.resolve("up", "unnameable_declaration"),
            Ok(Some(UpstreamReferenceType::Declared(
                StaticType::Unchecked(_)
            )))
        ));
        assert!(matches!(references.resolve("up", "absent"), Ok(None)));
    }
}
