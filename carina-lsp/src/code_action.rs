//! Code-action support for enum-mismatch diagnostics. See #2309.
//!
//! Diagnostics produced for `TypeError::BindingShadowsEnumMember`,
//! `TypeError::InvalidEnumVariant`, and `TypeError::StringLiteralExpectedEnum` carry a serialized
//! [`EnumDiagnosticData`] payload on `Diagnostic.data`. The LSP's
//! `textDocument/codeAction` handler reads that payload back, dedupes
//! the candidate list, and returns one `CodeAction` per remaining
//! candidate that replaces the offending range with the canonical
//! identifier form.
//!
//! The kind tag distinguishes the two diagnostic shapes:
//!
//! - [`EnumDiagnosticKind::BareInvalid`] — the user typed a bare or
//!   namespaced identifier that didn't match any variant. The
//!   replacement is the new identifier alone (no quotes); the
//!   diagnostic range covers the value text.
//! - [`EnumDiagnosticKind::StringLiteral`] — the user wrote a quoted
//!   string literal on an enum-typed attribute. The diagnostic range
//!   covers the literal *including* both quote characters; the
//!   replacement is the canonical identifier form (no quotes), so
//!   applying the action drops the quotes too.

use carina_core::schema::{ExpectedEnumVariant, TypeError};
use serde::{Deserialize, Serialize};
use tower_lsp::lsp_types::{CodeAction, CodeActionKind, Diagnostic, TextEdit, Url, WorkspaceEdit};

/// Whether the diagnostic was emitted for a bare-identifier mismatch
/// or a quoted string literal in enum position. Determines how the
/// code-action `WorkspaceEdit` overwrites the offending range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnumDiagnosticKind {
    /// The user typed an identifier (bare or namespaced) that didn't
    /// match any variant. Replace with the canonical identifier.
    BareInvalid,
    /// The user wrote a quoted string literal where an enum identifier
    /// was expected. Replace including the surrounding quotes.
    StringLiteral,
}

/// Payload attached to enum-mismatch `Diagnostic.data`. Round-trips
/// through JSON so the LSP client can hand it back unchanged on a
/// `textDocument/codeAction` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnumDiagnosticData {
    /// Marker discriminator so future payloads on `Diagnostic.data`
    /// (e.g. for `UnknownAttribute` quick-fixes) won't be mistaken
    /// for an enum payload after deserialization.
    pub tag: EnumDiagnosticTag,
    pub kind: EnumDiagnosticKind,
    pub expected: Vec<ExpectedEnumVariant>,
    /// At least one equally plausible Union arm was not an Enum. Its enum
    /// candidates remain available as manual quick-fixes, but none may be
    /// preferred for automatic application.
    pub has_non_enum_alternative: bool,
}

/// Unchecked copy of our Diagnostic.data payload, read only for code actions.
/// Deserialization never reconstructs a checked core suggestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumDiagnosticWireData {
    tag: EnumDiagnosticTag,
    kind: EnumDiagnosticKind,
    expected: Vec<EnumVariantWireData>,
    has_non_enum_alternative: bool,
}

impl EnumDiagnosticWireData {
    pub fn kind(&self) -> EnumDiagnosticKind {
        self.kind
    }

    pub fn expected(&self) -> &[EnumVariantWireData] {
        &self.expected
    }
}

/// Plain strings read back from our diagnostic payload, without a writability
/// guarantee or a conversion into the checked core types.
///
/// ```compile_fail,E0277
/// use carina_core::schema::ExpectedEnumVariant;
/// use carina_lsp::code_action::EnumVariantWireData;
/// fn checked(value: EnumVariantWireData) -> ExpectedEnumVariant {
///     value.into()
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumVariantWireData {
    text: String,
    value: String,
    is_alias: bool,
}

impl EnumVariantWireData {
    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn is_alias(&self) -> bool {
        self.is_alias
    }
}

impl std::fmt::Display for EnumVariantWireData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            carina_core::provider_text::DiagnosticText::new(self.text.as_str())
        )
    }
}

/// Static tag value used as a structural marker. `serde` rejects
/// anything else when deserializing, so a stray `Diagnostic.data`
/// from another source can't masquerade as an enum payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnumDiagnosticTag {
    #[serde(rename = "carina_enum_mismatch")]
    EnumMismatch,
}

impl EnumDiagnosticData {
    pub fn new(kind: EnumDiagnosticKind, expected: Vec<ExpectedEnumVariant>) -> Self {
        Self {
            tag: EnumDiagnosticTag::EnumMismatch,
            kind,
            expected,
            has_non_enum_alternative: false,
        }
    }

    /// Try to read an enum-mismatch payload off a `Diagnostic`.
    /// Returns `None` when `data` is missing, was emitted by a
    /// different feature, or fails to deserialize.
    pub fn from_diagnostic(diag: &Diagnostic) -> Option<EnumDiagnosticWireData> {
        let data = diag.data.as_ref()?;
        serde_json::from_value(data.clone()).ok()
    }
}

/// Extract enum quick-fix candidates from a validation error, merging direct
/// tied Union-arm failures in declaration order.
///
/// Path wrappers deliberately stop the search: the diagnostic range covers
/// the whole attribute value, so a fix for an enum nested inside a collection
/// would replace the entire collection with one identifier.
pub(crate) fn enum_diagnostic_data_for_error(error: &TypeError) -> Option<EnumDiagnosticData> {
    match error {
        TypeError::AttributePrefix(_error) => None,
        TypeError::BindingShadowsEnumMember(error) => Some(EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![error.qualified().clone()],
        )),
        TypeError::InvalidEnumVariant { expected, .. } => Some(EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            expected.clone(),
        )),
        TypeError::StringLiteralExpectedEnum { expected, .. } => Some(EnumDiagnosticData::new(
            EnumDiagnosticKind::StringLiteral,
            expected.clone(),
        )),
        TypeError::UnionAlternativesMismatch { failures } => {
            let mut merged: Option<EnumDiagnosticData> = None;
            // Alias metadata can differ while rendering the same edit text.
            let mut replacements = Vec::new();
            let mut has_non_enum_alternative = false;

            for failure in failures.iter() {
                let Some(payload) = enum_diagnostic_data_for_error(failure) else {
                    has_non_enum_alternative = true;
                    continue;
                };
                has_non_enum_alternative |= payload.has_non_enum_alternative;

                if let Some(merged) = &mut merged {
                    // A single authored value produces one kind in practice. If
                    // malformed input disagrees, declaration order wins.
                    for candidate in payload.expected {
                        let replacement = candidate.dsl_spelling();
                        if !replacements.contains(&replacement) {
                            replacements.push(replacement);
                            merged.expected.push(candidate);
                        }
                    }
                } else {
                    replacements.extend(
                        payload
                            .expected
                            .iter()
                            .map(ExpectedEnumVariant::dsl_spelling),
                    );
                    merged = Some(payload);
                }
            }

            let mut merged = merged?;
            merged.has_non_enum_alternative = has_non_enum_alternative;
            Some(merged)
        }
        TypeError::TypeMismatch { .. }
        | TypeError::PatternMismatch { .. }
        | TypeError::LengthOutOfRange { .. }
        | TypeError::ValueOutOfRange { .. }
        | TypeError::DuplicateListElement {
            value: _,
            index: _,
            first_index: _,
            attribute: _,
        }
        | TypeError::ValidationFailed { .. }
        | TypeError::Reference {
            error: _,
            attribute: _,
        }
        | TypeError::Knowledge { .. }
        | TypeError::CustomTypeValidation { .. }
        | TypeError::ResourceValidationFailed { .. }
        | TypeError::MissingRequired { .. }
        | TypeError::FieldGroupViolation { .. }
        | TypeError::ReadOnlyAttribute { .. }
        | TypeError::UnknownAttribute { .. }
        | TypeError::UnknownStructField { .. }
        | TypeError::UnionStructMismatch { .. }
        | TypeError::ListItemError { .. }
        | TypeError::MapKeyError { .. }
        | TypeError::MapValueError { .. }
        | TypeError::StructFieldError { .. }
        | TypeError::BlockSyntaxNotAllowed { .. } => None,
    }
}

/// Build the `CodeAction` list for one diagnostic. Returns an empty
/// vec when the payload is absent or no candidates apply.
pub fn code_actions_for_diagnostic(uri: &Url, diag: &Diagnostic) -> Vec<CodeAction> {
    let Some(payload) = EnumDiagnosticData::from_diagnostic(diag) else {
        return Vec::new();
    };
    let has_non_enum_alternative = payload.has_non_enum_alternative;

    // Drop alias entries when at least one canonical entry is present.
    // The issue's spec: "skipping `is_alias = true` unless no canonical
    // entry exists". Aliases (e.g. `enabled` for `Enabled`) are valid
    // forms but the canonical name is the preferred fix.
    let has_canonical = payload.expected.iter().any(|e| !e.is_alias);
    let candidates: Vec<&EnumVariantWireData> = if has_canonical {
        payload.expected.iter().filter(|e| !e.is_alias).collect()
    } else {
        payload.expected.iter().collect()
    };

    candidates
        .into_iter()
        .map(|variant| {
            let title = format!("Replace with `{variant}`");
            let edit = TextEdit {
                range: diag.range,
                new_text: variant.text.clone(),
            };
            let mut changes = std::collections::HashMap::new();
            changes.insert(uri.clone(), vec![edit]);
            CodeAction {
                title,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                }),
                is_preferred: Some(!has_non_enum_alternative && !variant.is_alias),
                ..Default::default()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use carina_core::resource::{ConcreteValue, NoPlaceholder, Value};
    use carina_core::schema::{
        AttributeSchema, AttributeType, ResourceSchema, RootlessType, SchemaKind, SchemaRegistry,
        TypeError, ValidatedConfigSchema, enum_identity,
    };
    use std::collections::{BTreeMap, HashMap};
    use tower_lsp::lsp_types::{Position, Range};

    fn pathless_test_type(attr_type: AttributeType) -> RootlessType {
        ValidatedConfigSchema::validate(BTreeMap::from([("value".to_string(), attr_type)]))
            .expect("test config type must be valid")
            .rootless_type("value")
            .expect("test config type must exist")
    }

    /// Build a versioning-bucket fixture variant — keep the `aws.s3.Bucket
    /// .VersioningStatus` shape stable across these tests so `Display`
    /// renders `aws.s3.Bucket.VersioningStatus.<value>` and the
    /// snapshot assertions stay readable.
    fn s3_versioning_variant(
        provider: Option<&str>,
        value: &str,
        is_alias: bool,
    ) -> ExpectedEnumVariant {
        let namespace = provider.map(|provider| format!("{provider}.s3.Bucket"));
        ExpectedEnumVariant::from_namespaced_for_test(
            namespace.as_deref(),
            "VersioningStatus",
            value,
            is_alias,
        )
    }

    fn diag_with_payload(payload: EnumDiagnosticData) -> Diagnostic {
        Diagnostic {
            range: Range {
                start: Position {
                    line: 0,
                    character: 5,
                },
                end: Position {
                    line: 0,
                    character: 12,
                },
            },
            data: Some(serde_json::to_value(payload).unwrap()),
            ..Default::default()
        }
    }

    fn dummy_uri() -> Url {
        Url::parse("file:///tmp/main.crn").unwrap()
    }

    #[test]
    fn provider_text_enum_quick_fix_preserves_raw_edit_and_sanitizes_title() {
        for raw in ["value\x1b[2J".to_string(), "a".repeat(9000)] {
            let variant = ExpectedEnumVariant::from_namespaced_for_test(None, "Mode", &raw, false);
            let diagnostic = diag_with_payload(EnumDiagnosticData::new(
                EnumDiagnosticKind::BareInvalid,
                vec![variant],
            ));
            let uri = dummy_uri();
            let actions = code_actions_for_diagnostic(&uri, &diagnostic);
            assert_eq!(actions.len(), 1);
            assert!(!actions[0].title.contains('\x1b'));
            let edit = &actions[0].edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
            assert_eq!(edit.new_text, raw);
        }
    }

    #[test]
    fn payload_round_trips_via_diagnostic_data() {
        let original = EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![s3_versioning_variant(Some("aws"), "Enabled", false)],
        );
        let diag = diag_with_payload(original.clone());
        let read = EnumDiagnosticData::from_diagnostic(&diag).expect("payload present");
        assert_eq!(
            serde_json::to_value(read).unwrap(),
            serde_json::to_value(original).unwrap(),
        );
    }

    #[test]
    fn enum_payload_preserves_checked_variant_json_shape() {
        let original = EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![s3_versioning_variant(Some("aws"), "Enabled", false)],
        );
        let json = serde_json::to_value(&original).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "tag": "carina_enum_mismatch",
                "kind": "bare_invalid",
                "expected": [{
                    "text": "aws.s3.Bucket.VersioningStatus.Enabled",
                    "value": "Enabled",
                    "is_alias": false,
                }],
                "has_non_enum_alternative": false,
            }),
        );
        let diagnostic = diag_with_payload(original);
        let read = EnumDiagnosticData::from_diagnostic(&diagnostic).unwrap();
        assert_eq!(serde_json::to_value(read).unwrap(), json);
    }

    #[test]
    fn code_action_inserts_payload_text_verbatim() {
        let mut diagnostic = diag_with_payload(EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![s3_versioning_variant(Some("aws"), "Enabled", false)],
        ));
        let text = "sakura.security_control.EvaluationRule.EvaluationRuleId.server_no_public_ip";
        diagnostic.data.as_mut().unwrap()["expected"][0]["text"] = text.into();
        let uri = dummy_uri();
        let actions = code_actions_for_diagnostic(&uri, &diagnostic);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].title, format!("Replace with `{text}`"));
        let edit = &actions[0].edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0];
        assert_eq!(edit.new_text, text);
    }

    #[test]
    fn payload_without_union_ambiguity_flag_is_rejected() {
        let diag = Diagnostic {
            range: Range {
                start: Position {
                    line: 0,
                    character: 5,
                },
                end: Position {
                    line: 0,
                    character: 12,
                },
            },
            data: Some(serde_json::json!({
                "tag": "carina_enum_mismatch",
                "kind": "bare_invalid",
                "expected": [s3_versioning_variant(Some("aws"), "Enabled", false)],
            })),
            ..Default::default()
        };

        assert_eq!(EnumDiagnosticData::from_diagnostic(&diag), None);
        assert!(code_actions_for_diagnostic(&dummy_uri(), &diag).is_empty());
    }

    #[test]
    fn from_diagnostic_returns_none_when_data_is_absent() {
        let diag = Diagnostic::default();
        assert!(EnumDiagnosticData::from_diagnostic(&diag).is_none());
    }

    #[test]
    fn from_diagnostic_returns_none_for_unrelated_payload() {
        // A diagnostic from another feature (or a future tag) must not
        // be mistakenly routed to the enum code-action handler.
        let diag = Diagnostic {
            data: Some(serde_json::json!({ "tag": "something_else" })),
            ..Default::default()
        };
        assert!(EnumDiagnosticData::from_diagnostic(&diag).is_none());
    }

    #[test]
    fn aliases_are_skipped_when_canonical_entry_exists() {
        let payload = EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![
                s3_versioning_variant(Some("aws"), "Enabled", false),
                s3_versioning_variant(Some("aws"), "enabled", true),
                s3_versioning_variant(Some("aws"), "Suspended", false),
                s3_versioning_variant(Some("aws"), "suspended", true),
            ],
        );
        let diag = diag_with_payload(payload);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diag);
        let titles: Vec<String> = actions.iter().map(|a| a.title.clone()).collect();
        assert_eq!(
            titles,
            vec![
                "Replace with `aws.s3.Bucket.VersioningStatus.Enabled`",
                "Replace with `aws.s3.Bucket.VersioningStatus.Suspended`",
            ],
            "alias entries should be filtered out when canonicals are present"
        );
    }

    #[test]
    fn aliases_are_kept_when_no_canonical_entry_exists() {
        // Defensive: if a malformed payload contains only aliases, the
        // user should still get *something* actionable.
        let payload = EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![s3_versioning_variant(Some("aws"), "enabled", true)],
        );
        let diag = diag_with_payload(payload);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diag);
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0].title,
            "Replace with `aws.s3.Bucket.VersioningStatus.enabled`"
        );
    }

    #[test]
    fn workspace_edit_replaces_diagnostic_range_with_new_text() {
        // The applied edit's `new_text` is the checked payload text.
        // For `StringLiteral` kind the diagnostic range
        // already covers the surrounding quotes, so writing the bare
        // identifier in that range drops the quotes too.
        let payload = EnumDiagnosticData::new(
            EnumDiagnosticKind::StringLiteral,
            vec![s3_versioning_variant(Some("aws"), "Enabled", false)],
        );
        let diag = diag_with_payload(payload);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diag);
        let action = &actions[0];
        let edit = action.edit.as_ref().unwrap();
        let changes = edit.changes.as_ref().unwrap();
        let edits = changes.get(&dummy_uri()).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].range, diag.range);
        assert_eq!(edits[0].new_text, "aws.s3.Bucket.VersioningStatus.Enabled");
    }

    #[test]
    fn non_namespaced_variant_renders_bare_value() {
        let payload = EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![ExpectedEnumVariant::from_namespaced_for_test(
                None, "Mode", "fast", false,
            )],
        );
        let diag = diag_with_payload(payload);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diag);
        assert_eq!(actions[0].title, "Replace with `fast`");
    }

    #[test]
    fn canonical_action_is_marked_preferred() {
        let payload = EnumDiagnosticData::new(
            EnumDiagnosticKind::BareInvalid,
            vec![s3_versioning_variant(Some("aws"), "Enabled", false)],
        );
        let diag = diag_with_payload(payload);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diag);
        assert_eq!(actions[0].is_preferred, Some(true));
    }

    #[test]
    fn enum_failure_nested_in_union_keeps_its_quickfix() {
        let union = AttributeType::union(vec![
            AttributeType::enum_(
                enum_identity(
                    "CloudFrontHostedZoneId",
                    Some("test.route53.Record.AliasTarget"),
                ),
                Some(vec!["global".to_string()]),
                vec![],
                None,
                None,
            ),
            AttributeType::refined_string(
                Some(carina_core::schema::TypeIdentity::new(
                    Some("test"),
                    ["route53", "Record", "AliasTarget"],
                    "Route53HostedZoneId",
                )),
                Some(carina_core::schema::PatternSpec::new(
                    "^Z[A-Z0-9]+$".to_string(),
                    carina_core::schema::PatternMatch::Full,
                )),
                None,
                None,
            ),
        ]);
        let error = pathless_test_type(union)
            .validate(&Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
                "z14grhdcwa56qt".into(),
            )))
            .expect_err("both union alternatives must reject the value")
            .with_attribute("hosted_zone_id");
        let payload = enum_diagnostic_data_for_error(&error)
            .expect("the nested enum failure must retain structured candidates");
        let diagnostic = diag_with_payload(payload);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diagnostic);

        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0].title,
            "Replace with `test.route53.Record.AliasTarget.CloudFrontHostedZoneId.global`"
        );
        assert_eq!(actions[0].is_preferred, Some(false));
    }

    #[test]
    fn enum_failure_below_a_list_wrapper_has_no_attribute_wide_quickfix() {
        let union = AttributeType::union(vec![
            AttributeType::list(AttributeType::enum_(
                enum_identity("ItemKind", Some("test.items")),
                Some(vec!["valid".to_string()]),
                vec![],
                None,
                None,
            )),
            AttributeType::string(),
        ]);
        let error = pathless_test_type(union)
            .validate(&Value::<NoPlaceholder>::Concrete(ConcreteValue::List(
                vec![Value::Concrete(ConcreteValue::String("bogus".into()))],
            )))
            .expect_err("the List<Enum> arm must reject its item");

        assert_eq!(enum_diagnostic_data_for_error(&error), None);
    }

    #[test]
    fn tied_enum_arms_merge_quickfix_candidates_in_declaration_order() {
        let union = AttributeType::union(vec![
            AttributeType::enum_(
                enum_identity("EnumA", None),
                Some(vec!["x".to_string(), "y".to_string()]),
                vec![],
                None,
                None,
            ),
            AttributeType::enum_(
                enum_identity("EnumB", None),
                Some(vec!["z".to_string()]),
                vec![],
                None,
                None,
            ),
        ]);
        let error = pathless_test_type(union)
            .validate(&Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
                "q".into(),
            )))
            .expect_err("both Enum arms must reject the string");
        let payload = enum_diagnostic_data_for_error(&error)
            .expect("both Enum arms must contribute structured candidates");
        assert_eq!(payload.kind, EnumDiagnosticKind::StringLiteral);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diag_with_payload(payload));

        assert_eq!(
            actions
                .iter()
                .map(|action| action.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Replace with `x`", "Replace with `y`", "Replace with `z`",]
        );
        assert!(
            actions
                .iter()
                .all(|action| action.is_preferred == Some(true)),
            "an all-Enum Union keeps canonical quick-fixes preferred: {actions:#?}"
        );
    }

    #[test]
    fn version_quickfix_uses_dsl_spelling_from_core_candidates() {
        let schema = ResourceSchema::new("aws.iam.PolicyDocument").attribute(
            AttributeSchema::required(
                "Version",
                AttributeType::enum_(
                    enum_identity("Version", Some("aws.iam.PolicyDocument")),
                    Some(vec!["2012-10-17".to_string(), "2008-10-17".to_string()]),
                    vec![
                        ("2012-10-17".to_string(), "2012_10_17".to_string()),
                        ("2008-10-17".to_string(), "2008_10_17".to_string()),
                    ],
                    None,
                    None,
                ),
            )
            .build(),
        );
        let mut attrs = HashMap::new();
        attrs.insert(
            "Version".to_string(),
            Value::<NoPlaceholder>::Concrete(ConcreteValue::enum_identifier("bad_version")),
        );
        let schema = schema
            .validate()
            .expect("quick-fix test schema must be valid");
        let mut registry = SchemaRegistry::new();
        registry.insert("aws", schema);
        let resolver = carina_core::parser::ProviderCustomTypes::default();
        let mut errs = carina_core::test_utils::admit_resource_attributes(
            registry
                .get("aws", "aws.iam.PolicyDocument", SchemaKind::Resource)
                .expect("quick-fix schema must be owner-bound"),
            &attrs
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
            &|_| false,
            &resolver,
        )
        .unwrap_err();
        let err = errs.remove(0);
        let TypeError::InvalidEnumVariant { expected, .. } = err else {
            panic!("expected InvalidEnumVariant, got {err:?}");
        };
        let payload = EnumDiagnosticData::new(EnumDiagnosticKind::BareInvalid, expected);
        let diag = diag_with_payload(payload);
        let actions = code_actions_for_diagnostic(&dummy_uri(), &diag);
        let replacements: Vec<String> = actions
            .iter()
            .flat_map(|action| {
                action
                    .edit
                    .as_ref()
                    .and_then(|edit| edit.changes.as_ref())
                    .and_then(|changes| changes.get(&dummy_uri()))
                    .into_iter()
                    .flatten()
                    .map(|edit| edit.new_text.clone())
            })
            .collect();

        assert!(
            replacements.contains(&"aws.iam.PolicyDocument.Version.2012_10_17".to_string()),
            "quickfixes must include DSL spelling, got: {replacements:?}"
        );
        assert!(
            replacements
                .iter()
                .all(|replacement| !replacement.contains('-')),
            "quickfixes must not offer API hyphen spelling, got: {replacements:?}"
        );
        let preferred = actions
            .iter()
            .find(|action| action.title.contains("2012_10_17"))
            .expect("2012_10_17 quickfix");
        assert_eq!(preferred.is_preferred, Some(true));
    }
}
