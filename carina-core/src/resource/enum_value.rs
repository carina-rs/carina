use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::provider_text::DiagnosticText;
use crate::schema::{
    BindingKind, Compiled, Draft, DslMap, EnumParts, ExpectedEnumVariant, InvalidEnumValueKind,
    PatternAttributeType, PatternForm, TypeError, TypeIdentity, enum_value_matches,
};
use crate::utils::{NamespacedId, extract_enum_value_with_values, validate_enum_namespace};

/// A closed enum's identity, member spelling, and exact accepted DSL text.
/// Only [`EnumValueResolver::spelling_for`] constructs production values.
///
/// Arbitrary identity parts and text cannot manufacture a checked spelling.
///
/// ```compile_fail,E0451
/// use carina_core::resource::DslSpelling;
/// use carina_core::schema::TypeIdentity;
/// let _ = DslSpelling {
///     identity: TypeIdentity::from_dotted("test.Mode"),
///     value: "fast".to_owned(),
///     text: "test.Mode.fast".to_owned(),
/// };
/// ```
///
/// JSON cannot manufacture checked spellings.
///
/// ```compile_fail,E0277
/// use carina_core::resource::DslSpelling;
/// let _: DslSpelling = serde_json::from_str("\"fast\"").unwrap();
/// ```
///
/// The verified identity cannot be changed while keeping its spelling.
///
/// ```compile_fail,E0616
/// use carina_core::resource::DslSpelling;
/// use carina_core::schema::TypeIdentity;
/// fn rebind(mut spelling: DslSpelling) {
///     spelling.identity = TypeIdentity::from_dotted("other.Mode");
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DslSpelling {
    identity: TypeIdentity,
    value: String,
    text: String,
}

impl DslSpelling {
    /// The exact text checked by the parser and enum resolver.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn identity(&self) -> &TypeIdentity {
        &self.identity
    }

    /// The member tail, for structured diagnostic payloads and map keys.
    pub fn value(&self) -> &str {
        &self.value
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn new_for_test(identity: TypeIdentity, value: &str) -> Self {
        let text = if identity.provider.is_some() {
            format!("{identity}.{value}")
        } else {
            value.to_owned()
        };
        Self {
            identity,
            value: value.to_owned(),
            text,
        }
    }
}

impl Serialize for DslSpelling {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl fmt::Display for DslSpelling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        DiagnosticText::new(self.as_str()).fmt(f)
    }
}

impl PartialEq<str> for DslSpelling {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for DslSpelling {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for DslSpelling {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<DslSpelling> for str {
    fn eq(&self, other: &DslSpelling) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<DslSpelling> for &str {
    fn eq(&self, other: &DslSpelling) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<DslSpelling> for String {
    fn eq(&self, other: &DslSpelling) -> bool {
        self.as_str() == other.as_str()
    }
}

/// The preferred spelling of a closed enum's API value, verified against both
/// the parser grammar and the enum's existing acceptance path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnumSpelling {
    Writable(DslSpelling),
    Unwritable,
}

/// Parser-surface enum identifier text plus schema-free syntax classification.
#[derive(Clone, Eq)]
pub struct RawEnumIdentifier {
    text: String,
    parsed: RawEnumIdentifierParts,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RawEnumIdentifierParts {
    Bare {
        value: String,
    },
    TypeQualified {
        type_name: String,
        value: String,
    },
    ProviderQualified {
        provider: String,
        type_name: String,
        value: String,
    },
    FullyQualified {
        provider: String,
        segments: Vec<String>,
        type_name: String,
        value: String,
    },
    Unclassified,
}

impl RawEnumIdentifier {
    pub fn parse(text: impl Into<String>) -> Self {
        let text = text.into();
        let parsed = match NamespacedId::parse(&text) {
            Some(NamespacedId::TypeQualified { type_name, value }) => {
                RawEnumIdentifierParts::TypeQualified {
                    type_name: type_name.to_string(),
                    value: value.to_string(),
                }
            }
            Some(NamespacedId::ProviderQualified {
                provider,
                type_name,
                value,
            }) => RawEnumIdentifierParts::ProviderQualified {
                provider: provider.to_string(),
                type_name: type_name.to_string(),
                value: value.to_string(),
            },
            Some(NamespacedId::FullyQualified {
                provider,
                segments_str,
                type_name,
                value,
            }) => RawEnumIdentifierParts::FullyQualified {
                provider: provider.to_string(),
                segments: segments_str.split('.').map(String::from).collect(),
                type_name: type_name.to_string(),
                value: value.to_string(),
            },
            None if !text.contains('.') => RawEnumIdentifierParts::Bare {
                value: text.clone(),
            },
            None => RawEnumIdentifierParts::Unclassified,
        };
        Self { text, parsed }
    }

    pub fn parsed(&self) -> &RawEnumIdentifierParts {
        &self.parsed
    }

    /// Parser-surface text for display, formatter, and diagnostics paths.
    ///
    /// Do not use this for durable identity comparison; use schema-resolved
    /// [`CanonicalEnumValue`] instead.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Fold this typed identifier through the schema's API → DSL → API
    /// mapping, including namespace extraction that is valid only for an
    /// [`RawEnumIdentifier`].
    ///
    /// When the folded result case-insensitively matches a declared value,
    /// return the schema's spelling. Plain string values must not call this
    /// helper: their text stays literal and callers apply
    /// [`enum_values_equal`] after variant-specific normalization.
    pub(crate) fn canonical_api_spelling(
        &self,
        valid_values: &[&str],
        dsl_map: &DslMap<'_>,
    ) -> String {
        let extracted = extract_enum_value_with_values(self.as_str(), valid_values);
        let dsl = dsl_map.dsl_for(extracted);
        let folded = dsl_map.api_for(dsl.as_ref());
        valid_values
            .iter()
            .find(|value| enum_values_equal(value, &folded))
            .map_or(folded, |value| (*value).to_string())
    }
}

/// Compare two already-normalized enum spellings using the equality shared by
/// the differ, list-detail renderer, and resource pairing hash.
///
/// This deliberately performs no namespace extraction: a plain string such as
/// `A.json` remains distinct from `json`.
pub(crate) fn enum_values_equal(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// Produce the hash key corresponding to [`enum_values_equal`].
pub(crate) fn enum_value_comparison_key(value: &str) -> String {
    value.to_ascii_lowercase()
}

impl fmt::Display for RawEnumIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for RawEnumIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.text, f)
    }
}

impl PartialEq for RawEnumIdentifier {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Hash for RawEnumIdentifier {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

impl Serialize for RawEnumIdentifier {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for RawEnumIdentifier {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::parse)
    }
}

/// Schema-resolved enum identity plus provider API value.
///
/// This type intentionally has no equality implementation with
/// [`RawEnumIdentifier`]. Raw source spelling and canonical API semantics are
/// different phases; compare canonical values only after resolver construction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CanonicalEnumValue {
    identity: TypeIdentity,
    api_value: String,
}

impl CanonicalEnumValue {
    pub fn identity(&self) -> &TypeIdentity {
        &self.identity
    }

    pub fn api_value(&self) -> &str {
        &self.api_value
    }

    /// Rebuild a canonical enum from Carina's trusted state JSON.
    ///
    /// This is intentionally not a general construction path: normal DSL and
    /// provider-read inputs must go through [`EnumValueResolver`] so schema
    /// membership and spelling rules stay centralized. State JSON already
    /// persisted the resolved identity and API value, so round-trip decoding is
    /// the sole resolver-gating exception.
    pub(crate) fn from_trusted_state(identity: TypeIdentity, api_value: impl Into<String>) -> Self {
        Self {
            identity,
            api_value: api_value.into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(identity: TypeIdentity, api_value: impl Into<String>) -> Self {
        Self {
            identity,
            api_value: api_value.into(),
        }
    }

    fn new_resolved(identity: TypeIdentity, api_value: String) -> Self {
        Self {
            identity,
            api_value,
        }
    }
}

impl fmt::Display for CanonicalEnumValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.identity, self.api_value)
    }
}

/// A lexical binding that shadows a member proven to belong to a closed enum.
/// Only closed-member evidence can construct this diagnostic.
///
/// ```compile_fail,E0451
/// use carina_core::schema::{
///     BindingKind, BindingShadowsEnumMemberError, ExpectedEnumVariant, TypeIdentity,
/// };
///
/// fn forge(name: String, binding_kind: BindingKind, enumeration: TypeIdentity,
///          qualified: ExpectedEnumVariant) {
///     let _ = BindingShadowsEnumMemberError {
///         name, binding_kind, r#enum: enumeration, qualified,
///     };
/// }
/// ```
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error(
        "`{}` was interpreted as the `{binding_kind}` binding; if you meant the enum `{}` value, write `{qualified}`",
        DiagnosticText::new(name), DiagnosticText::new(&r#enum.kind)
    )]
pub struct BindingShadowsEnumMemberError {
    name: String,
    binding_kind: BindingKind,
    r#enum: TypeIdentity,
    qualified: ExpectedEnumVariant,
}

impl BindingShadowsEnumMemberError {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn binding_kind(&self) -> BindingKind {
        self.binding_kind
    }

    pub fn enum_identity(&self) -> &TypeIdentity {
        &self.r#enum
    }

    pub fn qualified(&self) -> &ExpectedEnumVariant {
        &self.qualified
    }
}

/// Evidence that a spelling belongs to a declared closed enum value set.
/// Ordinary open-enum value resolution cannot construct this evidence.
pub(crate) struct ClosedEnumMember {
    name: String,
    canonical: CanonicalEnumValue,
    qualified: ExpectedEnumVariant,
}

impl ClosedEnumMember {
    pub(crate) fn shadow_error(
        self,
        binding_kind: BindingKind,
    ) -> Option<BindingShadowsEnumMemberError> {
        (self.qualified.to_string() != self.name).then_some(BindingShadowsEnumMemberError {
            name: self.name,
            binding_kind,
            r#enum: self.canonical.identity,
            qualified: self.qualified,
        })
    }
}

pub struct EnumValueResolver<'a, R: PatternForm = Draft> {
    attr_type: &'a PatternAttributeType<R>,
    defs: Option<&'a BTreeMap<String, PatternAttributeType<R>>>,
}

impl<'a, R: PatternForm> EnumValueResolver<'a, R> {
    pub fn new(attr_type: &'a PatternAttributeType<R>) -> Self {
        Self {
            attr_type,
            defs: None,
        }
    }

    pub fn with_defs(
        attr_type: &'a PatternAttributeType<R>,
        defs: &'a BTreeMap<String, PatternAttributeType<R>>,
    ) -> Self {
        Self {
            attr_type,
            defs: Some(defs),
        }
    }

    pub fn enum_identity(&self) -> Option<TypeIdentity> {
        self.parts().ok().map(|(identity, ..)| identity.clone())
    }

    fn parts(&self) -> Result<EnumParts<'_>, TypeError> {
        let attr_type = match self.defs {
            Some(defs) => self.attr_type.resolve_refs_with_defs(defs).as_attr(),
            None => self.attr_type,
        };
        attr_type.enum_parts().ok_or_else(|| {
            TypeError::value_type_mismatch("Enum".to_string(), attr_type.type_name())
        })
    }
}

impl EnumValueResolver<'_, Compiled> {
    /// Produce the sole preferred DSL spelling for a declared API value.
    /// Aliases take precedence over transforms; only values with neither use
    /// the legacy hyphen-to-underscore fallback. A spelling is writable only
    /// when the text to be emitted parses as an enum identifier and resolves
    /// to the exact same API value.
    pub fn spelling_for(&self, api_value: &str) -> EnumSpelling {
        let Ok((identity, Some(values), aliases, _, dsl_map)) = self.parts() else {
            return EnumSpelling::Unwritable;
        };
        if !values.iter().any(|value| value == api_value) {
            return EnumSpelling::Unwritable;
        }
        let candidate = aliases
            .iter()
            .find_map(|(api, dsl)| (api == api_value).then(|| dsl.clone()))
            .unwrap_or_else(|| match dsl_map.transform() {
                Some(transform) => transform.apply(api_value).into_owned(),
                None => api_value.replace('-', "_"),
            });
        let text = if identity.provider.is_some() {
            format!("{identity}.{candidate}")
        } else {
            candidate.clone()
        };
        let Some(raw) = crate::parser::parse_enum_identifier(&text) else {
            return EnumSpelling::Unwritable;
        };
        // Use the same acceptance path as resolve_raw, suppressing diagnostic
        // suggestions so a rejected candidate cannot recursively suggest itself.
        match self.resolve_raw_without_suggestions(&raw) {
            Ok(resolved) if resolved.api_value() == api_value => {
                EnumSpelling::Writable(DslSpelling {
                    identity: identity.clone(),
                    value: candidate,
                    text,
                })
            }
            _ => EnumSpelling::Unwritable,
        }
    }

    pub(crate) fn expected_variants(&self) -> Vec<ExpectedEnumVariant> {
        let Ok((_, Some(values), ..)) = self.parts() else {
            return Vec::new();
        };
        let mut seen = std::collections::HashSet::new();
        values
            .iter()
            .filter_map(|api_value| {
                let EnumSpelling::Writable(spelling) = self.spelling_for(api_value) else {
                    return None;
                };
                seen.insert(spelling.as_str().to_owned())
                    .then(|| ExpectedEnumVariant::new(spelling, false))
            })
            .collect()
    }

    pub(crate) fn closed_member(&self, raw: &RawEnumIdentifier) -> Option<ClosedEnumMember> {
        let (_, values, ..) = self.parts().ok()?;
        values?;
        let (canonical, qualified) = self.resolve_member(raw)?;
        Some(ClosedEnumMember {
            name: raw.as_str().to_string(),
            canonical,
            qualified,
        })
    }

    pub fn resolve_raw(&self, raw: &RawEnumIdentifier) -> Result<CanonicalEnumValue, TypeError> {
        self.resolve_raw_without_suggestions(raw)
            .map_err(|error| self.with_expected_variants(error))
    }

    fn resolve_raw_without_suggestions(
        &self,
        raw: &RawEnumIdentifier,
    ) -> Result<CanonicalEnumValue, TypeError> {
        self.resolve_text(raw.as_str(), EnumInputPhase::RawDsl)
    }

    /// Resolve one authored DSL member and return both its canonical API value
    /// and the fully-qualified spelling accepted by this declaration.
    ///
    /// The qualified form is derived from the declaration's structured
    /// identity and API→DSL map; callers never reconstruct it from display
    /// strings.
    fn resolve_member(
        &self,
        raw: &RawEnumIdentifier,
    ) -> Option<(CanonicalEnumValue, ExpectedEnumVariant)> {
        let canonical = match self.resolve_raw_without_suggestions(raw) {
            Ok(canonical) => canonical,
            Err(_) if matches!(raw.parsed(), RawEnumIdentifierParts::Bare { .. }) => {
                // Binding-shadow detection is intentionally broader than
                // normal DSL value acceptance: a lexical binding can collide
                // with either the preferred DSL alias (`vpc`) or the
                // provider's canonical API spelling (`VPC`). The latter is
                // still rejected as an ordinary authored enum value, but it
                // must be recognized here so the diagnostic can offer the
                // TypeIdentity-derived accepted spelling.
                self.resolve_state_text_without_suggestions(raw.as_str())
                    .ok()?
            }
            Err(_) => return None,
        };
        let EnumSpelling::Writable(spelling) = self.spelling_for(canonical.api_value()) else {
            return None;
        };
        let qualified = ExpectedEnumVariant::new(spelling, false);
        Some((canonical, qualified))
    }

    pub fn resolve_state_text(&self, text: &str) -> Result<CanonicalEnumValue, TypeError> {
        self.resolve_state_text_without_suggestions(text)
            .map_err(|error| self.with_expected_variants(error))
    }

    /// Resolve state text for internal probes whose callers discard errors.
    pub(crate) fn resolve_state_text_without_suggestions(
        &self,
        text: &str,
    ) -> Result<CanonicalEnumValue, TypeError> {
        self.resolve_text(text, EnumInputPhase::StateText)
    }

    fn with_expected_variants(&self, mut error: TypeError) -> TypeError {
        if let TypeError::InvalidEnumVariant { expected, .. } = &mut error {
            *expected = self.expected_variants();
        }
        error
    }

    fn resolve_text(
        &self,
        text: &str,
        phase: EnumInputPhase,
    ) -> Result<CanonicalEnumValue, TypeError> {
        let (identity, values, dsl_aliases, validate, dsl_map) = self.parts()?;
        let valid: Vec<&str> = values.into_iter().flatten().map(String::as_str).collect();
        let prefix_escaped_value = if phase == EnumInputPhase::RawDsl {
            raw_dsl_prefix_escaped_value(text, identity, values)
        } else {
            None
        };
        let state_text_direct_match = if phase == EnumInputPhase::StateText {
            state_text_valid_value_match(text, &valid)
        } else {
            StateTextValidValueMatch::NoMatch
        };
        let direct_match = valid.iter().any(|v| enum_value_matches(text, v));
        let variant = if let Some(value) = prefix_escaped_value {
            value.to_string()
        } else if let StateTextValidValueMatch::Unique(value) = state_text_direct_match {
            value.to_string()
        } else if phase == EnumInputPhase::StateText || direct_match {
            text.to_string()
        } else {
            extract_enum_value_with_values(text, &valid).to_string()
        };

        if phase == EnumInputPhase::RawDsl
            && !direct_match
            && prefix_escaped_value.is_none()
            && let Err(message) = validate_enum_namespace(text, identity)
        {
            return Err(TypeError::ValidationFailed {
                message: format!("Invalid {} '{}': {}", identity.kind, text, message).into(),
            });
        }

        if phase == EnumInputPhase::RawDsl && api_spelling_rejected_in_dsl(&variant, dsl_aliases) {
            return Err(invalid_enum_variant(text, identity, phase));
        }

        let api_value = match phase {
            EnumInputPhase::RawDsl => dsl_map.api_for(&variant),
            EnumInputPhase::StateText => match state_text_direct_match {
                StateTextValidValueMatch::Unique(value) => value.to_string(),
                StateTextValidValueMatch::NoMatch | StateTextValidValueMatch::Ambiguous => {
                    dsl_map.api_for(&variant)
                }
            },
        };

        let enumerated = values.is_some();
        let exact_value = values
            .into_iter()
            .flatten()
            .find(|v| v.as_str() == api_value);
        let matched_value = if phase == EnumInputPhase::StateText
            && state_text_direct_match == StateTextValidValueMatch::Ambiguous
        {
            None
        } else {
            exact_value.or_else(|| {
                values
                    .into_iter()
                    .flatten()
                    .find(|v| enum_value_matches(&api_value, v))
            })
        };
        let valid_value = matched_value.is_some();
        let api_value = matched_value.map_or(api_value, Clone::clone);
        // Provider validators at this boundary receive the canonical API
        // spelling; source-facing namespace checks have already run for
        // RawDsl input above.
        let validation_result = validate.map(|validate| {
            validate(&crate::resource::Value::Concrete(
                crate::resource::ConcreteValue::String(api_value.clone().into()),
            ))
        });
        let validation_ok = !enumerated && validation_result.as_ref().is_none_or(Result::is_ok);

        if valid_value || validation_ok {
            Ok(CanonicalEnumValue::new_resolved(
                identity.clone(),
                api_value,
            ))
        } else {
            Err(invalid_enum_variant(text, identity, phase))
        }
    }
}

fn raw_dsl_prefix_escaped_value<'a>(
    text: &str,
    identity: &TypeIdentity,
    values: Option<&'a [String]>,
) -> Option<&'a str> {
    let namespace = identity.dotted_prefix()?;
    let expected_prefix = format!("{}.{}.", namespace, identity.kind);
    let tail = text.strip_prefix(&expected_prefix)?;
    values?
        .iter()
        .map(String::as_str)
        .find(|value| *value == tail)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateTextValidValueMatch<'a> {
    NoMatch,
    Unique(&'a str),
    Ambiguous,
}

fn state_text_valid_value_match<'a>(text: &str, valid: &[&'a str]) -> StateTextValidValueMatch<'a> {
    let exact = unique_state_text_match_tier(valid, |value| text == value);
    if exact != StateTextValidValueMatch::NoMatch {
        return exact;
    }

    let case_only = unique_state_text_match_tier(valid, |value| text.eq_ignore_ascii_case(value));
    if case_only != StateTextValidValueMatch::NoMatch {
        return case_only;
    }

    let separator_fold = unique_state_text_match_tier(valid, |value| {
        state_text_separator_fold_matches(text, value)
    });
    if separator_fold != StateTextValidValueMatch::NoMatch {
        return separator_fold;
    }

    StateTextValidValueMatch::NoMatch
}

fn unique_state_text_match_tier<'a, F>(
    valid: &[&'a str],
    mut matches: F,
) -> StateTextValidValueMatch<'a>
where
    F: FnMut(&str) -> bool,
{
    let mut found = None;
    for value in valid.iter().copied().filter(|value| matches(value)) {
        match found {
            None => found = Some(value),
            Some(existing) if existing == value => {}
            Some(_) => return StateTextValidValueMatch::Ambiguous,
        }
    }
    found.map_or(
        StateTextValidValueMatch::NoMatch,
        StateTextValidValueMatch::Unique,
    )
}

fn state_text_separator_fold_matches(input: &str, expected: &str) -> bool {
    input
        .bytes()
        .map(fold_state_text_enum_match_byte)
        .eq(expected.bytes().map(fold_state_text_enum_match_byte))
}

fn fold_state_text_enum_match_byte(byte: u8) -> u8 {
    match byte {
        b'_' | b'-' => b'-',
        b'A'..=b'Z' => byte.to_ascii_lowercase(),
        _ => byte,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnumInputPhase {
    RawDsl,
    StateText,
}

fn api_spelling_rejected_in_dsl(variant: &str, dsl_aliases: &[(String, String)]) -> bool {
    dsl_aliases
        .iter()
        .any(|(api, dsl)| api != dsl && variant == api)
}

fn invalid_enum_variant(value: &str, identity: &TypeIdentity, phase: EnumInputPhase) -> TypeError {
    TypeError::InvalidEnumVariant {
        value: value.to_string().into(),
        value_kind: match phase {
            EnumInputPhase::RawDsl => InvalidEnumValueKind::Identifier,
            EnumInputPhase::StateText => InvalidEnumValueKind::String,
        },
        attribute: None,
        type_name: Some(identity.kind.clone()),
        expected: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::ConcreteValue;
    use crate::schema::CompiledAttributeType as AttributeType;
    use crate::schema::{DslTransform, enum_identity, validator};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn enum_with_counted_validation() -> (AttributeType, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let validation_calls = calls.clone();
        let attr = AttributeType::enum_(
            enum_identity("Mode", Some("test")),
            Some(vec!["First".into(), "Second".into()]),
            vec![
                ("First".into(), "first".into()),
                ("Second".into(), "second".into()),
            ],
            Some(validator(move |_| {
                validation_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })),
            None,
        );
        (attr, calls)
    }

    #[test]
    fn closed_member_probes_do_not_build_suggestions() {
        let (attr, calls) = enum_with_counted_validation();
        let resolver = EnumValueResolver::new(&attr);
        for (text, expected, expected_calls) in [
            ("unknown", None, 2),
            ("test.Mode.unknown", None, 1),
            ("First", Some("First"), 2),
        ] {
            calls.store(0, Ordering::Relaxed);
            let member = resolver.closed_member(&RawEnumIdentifier::parse(text));
            assert_eq!(
                member.as_ref().map(|member| member.canonical.api_value()),
                expected,
                "{text}"
            );
            assert_eq!(calls.load(Ordering::Relaxed), expected_calls, "{text}");
        }
    }

    #[test]
    fn lift_map_key_probe_does_not_build_suggestions() {
        let (attr, calls) = enum_with_counted_validation();
        let lifted: crate::resource::ExpandedValue =
            crate::schema::lift_map_key(&attr, "unknown", &BTreeMap::new());
        assert!(matches!(
            lifted,
            crate::resource::Value::Concrete(ConcreteValue::EnumIdentifier(raw))
                if raw.as_str() == "unknown"
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn public_enum_resolution_failures_retain_suggestions() {
        let (attr, _) = enum_with_counted_validation();
        let resolver = EnumValueResolver::new(&attr);
        for error in [
            resolver.resolve_raw(&RawEnumIdentifier::parse("unknown")),
            resolver.resolve_state_text("unknown"),
        ] {
            let TypeError::InvalidEnumVariant { expected, .. } = error.unwrap_err() else {
                panic!("expected an enum variant error");
            };
            assert_eq!(
                expected
                    .iter()
                    .map(ExpectedEnumVariant::dsl_spelling)
                    .collect::<Vec<_>>(),
                ["test.Mode.first", "test.Mode.second"]
            );
        }
    }

    #[test]
    fn raw_parse_classifies_identifier_shapes() {
        assert_eq!(
            RawEnumIdentifier::parse("enabled").parsed(),
            &RawEnumIdentifierParts::Bare {
                value: "enabled".to_string()
            }
        );
        assert_eq!(
            RawEnumIdentifier::parse("Region.ap_northeast_1").parsed(),
            &RawEnumIdentifierParts::TypeQualified {
                type_name: "Region".to_string(),
                value: "ap_northeast_1".to_string()
            }
        );
        assert_eq!(
            RawEnumIdentifier::parse("aws.Region.ap_northeast_1").parsed(),
            &RawEnumIdentifierParts::ProviderQualified {
                provider: "aws".to_string(),
                type_name: "Region".to_string(),
                value: "ap_northeast_1".to_string()
            }
        );
        assert_eq!(
            RawEnumIdentifier::parse("awscc.ec2.vpn_gateway.Type.ipsec.1").parsed(),
            &RawEnumIdentifierParts::FullyQualified {
                provider: "awscc".to_string(),
                segments: vec!["ec2".to_string(), "vpn_gateway".to_string()],
                type_name: "Type".to_string(),
                value: "ipsec.1".to_string()
            }
        );
        assert_eq!(
            RawEnumIdentifier::parse("some.random.string").parsed(),
            &RawEnumIdentifierParts::Unclassified
        );
    }

    #[test]
    fn raw_parse_preserves_pre_existing_namespaced_id_edge_semantics() {
        // These shapes come from NamespacedId's pre-existing parser semantics.
        assert_eq!(
            RawEnumIdentifier::parse("").parsed(),
            &RawEnumIdentifierParts::Bare {
                value: String::new()
            }
        );
        assert_eq!(
            RawEnumIdentifier::parse("...").parsed(),
            &RawEnumIdentifierParts::Unclassified
        );
        assert_eq!(
            RawEnumIdentifier::parse("A.").parsed(),
            &RawEnumIdentifierParts::TypeQualified {
                type_name: "A".to_string(),
                value: String::new()
            }
        );
    }

    #[test]
    fn debug_output_is_transparent_to_text() {
        let v: ConcreteValue = ConcreteValue::enum_identifier("dedicated");
        assert_eq!(format!("{:?}", v), r#"EnumIdentifier("dedicated")"#);
    }

    #[test]
    fn resolve_raw_maps_alias_and_transform_to_same_canonical_value() {
        let region = AttributeType::enum_(
            enum_identity("Region", Some("aws")),
            Some(vec!["ap-northeast-1".to_string()]),
            vec![],
            None,
            Some(DslTransform::HyphenToUnderscore),
        );
        let canonical_from_aws = EnumValueResolver::new(&region)
            .resolve_raw(&RawEnumIdentifier::parse("aws.Region.ap_northeast_1"));
        let awscc_region = AttributeType::enum_(
            enum_identity("Region", Some("awscc")),
            Some(vec!["ap-northeast-1".to_string()]),
            vec![],
            None,
            Some(DslTransform::HyphenToUnderscore),
        );
        let canonical_from_awscc = EnumValueResolver::new(&awscc_region)
            .resolve_raw(&RawEnumIdentifier::parse("awscc.Region.ap_northeast_1"));
        assert_eq!(canonical_from_aws.unwrap().api_value(), "ap-northeast-1");
        assert_eq!(canonical_from_awscc.unwrap().api_value(), "ap-northeast-1");

        let effect = AttributeType::enum_(
            enum_identity("Effect", Some("aws.iam.PolicyDocument")),
            Some(vec!["Allow".to_string()]),
            vec![("Allow".to_string(), "allow".to_string())],
            None,
            None,
        );
        let canonical = EnumValueResolver::new(&effect)
            .resolve_raw(&RawEnumIdentifier::parse(
                "aws.iam.PolicyDocument.Effect.allow",
            ))
            .unwrap();
        assert_eq!(canonical.api_value(), "Allow");
        let bare_alias = EnumValueResolver::new(&effect)
            .resolve_raw(&RawEnumIdentifier::parse("allow"))
            .unwrap();
        assert_eq!(bare_alias.api_value(), "Allow");
    }

    #[test]
    fn resolve_raw_preserves_exact_valid_value_over_case_matched_alias() {
        let attr = AttributeType::enum_(
            enum_identity("Example", Some("aws")),
            Some(vec!["API_A".to_string(), "FOO".to_string()]),
            vec![("API_A".to_string(), "foo".to_string())],
            None,
            None,
        );

        let canonical = EnumValueResolver::new(&attr)
            .resolve_raw(&RawEnumIdentifier::parse("FOO"))
            .unwrap();
        assert_eq!(canonical.api_value(), "FOO");
    }

    #[test]
    fn resolve_raw_rejects_api_spelling_that_separator_folds_to_alias() {
        let attr = AttributeType::enum_(
            enum_identity("Example", Some("aws")),
            Some(vec!["FOO-BAR".to_string()]),
            vec![("FOO-BAR".to_string(), "foo_bar".to_string())],
            None,
            None,
        );

        assert!(matches!(
            EnumValueResolver::new(&attr).resolve_raw(&RawEnumIdentifier::parse("FOO-BAR")),
            Err(TypeError::InvalidEnumVariant { .. })
        ));
    }

    #[test]
    fn resolve_raw_keeps_legacy_fold_variant_accepted_before_alias_rejection() {
        let attr = AttributeType::enum_(
            enum_identity("Example", Some("aws")),
            Some(vec!["-1".to_string()]),
            vec![("-1".to_string(), "all".to_string())],
            None,
            None,
        );

        let canonical = EnumValueResolver::new(&attr)
            .resolve_raw(&RawEnumIdentifier::parse("_1"))
            .unwrap();
        assert_eq!(canonical.api_value(), "-1");
    }

    #[test]
    fn resolve_text_normalizes_fuzzy_matches_to_values_list_entry() {
        let effect = AttributeType::enum_(
            enum_identity("Effect", Some("aws.iam.PolicyDocument")),
            Some(vec!["Allow".to_string()]),
            vec![("Allow".to_string(), "allow".to_string())],
            None,
            None,
        );
        let resolver = EnumValueResolver::new(&effect);
        let state = resolver.resolve_state_text("ALLOW").unwrap();
        let raw = resolver
            .resolve_raw(&RawEnumIdentifier::parse(
                "aws.iam.PolicyDocument.Effect.allow",
            ))
            .unwrap();
        assert_eq!(state, raw);
        assert_eq!(state.api_value(), "Allow");

        let region = AttributeType::enum_(
            enum_identity("Region", Some("aws")),
            Some(vec!["ap-northeast-1".to_string()]),
            vec![],
            None,
            None,
        );
        let canonical = EnumValueResolver::new(&region)
            .resolve_state_text("ap_northeast_1")
            .unwrap();
        assert_eq!(canonical.api_value(), "ap-northeast-1");
    }

    #[test]
    fn state_text_valid_value_match_folds_separators_symmetrically() {
        assert_eq!(
            state_text_valid_value_match("RSA_2048", &["RSA-2048"]),
            StateTextValidValueMatch::Unique("RSA-2048")
        );
        assert_eq!(
            state_text_valid_value_match("RSA-2048", &["RSA_2048"]),
            StateTextValidValueMatch::Unique("RSA_2048")
        );
        assert_eq!(
            state_text_valid_value_match("rsa-2048", &["RSA_2048"]),
            StateTextValidValueMatch::Unique("RSA_2048")
        );
        assert_eq!(
            state_text_valid_value_match("RSA_2048", &["rsa-2048"]),
            StateTextValidValueMatch::Unique("rsa-2048")
        );
        assert_eq!(
            state_text_valid_value_match("RSA-4096", &["RSA_2048"]),
            StateTextValidValueMatch::NoMatch
        );
        assert_eq!(
            state_text_valid_value_match("RSA2048", &["RSA_2048"]),
            StateTextValidValueMatch::NoMatch
        );
    }

    #[test]
    fn resolve_state_text_canonicalizes_separator_folded_match_to_schema_value() {
        let key_algorithm = AttributeType::enum_(
            enum_identity("KeyAlgorithm", Some("aws.acm.Certificate")),
            Some(vec!["RSA_2048".to_string()]),
            vec![],
            None,
            None,
        );

        let canonical = EnumValueResolver::new(&key_algorithm)
            .resolve_state_text("RSA-2048")
            .unwrap();
        assert_eq!(canonical.api_value(), "RSA_2048");
    }

    #[test]
    fn resolve_text_keeps_exact_member_before_fuzzy_sibling() {
        let attr = AttributeType::enum_(
            enum_identity("Example", Some("aws")),
            Some(vec!["foo-bar".to_string(), "foo_bar".to_string()]),
            vec![],
            None,
            None,
        );

        let canonical = EnumValueResolver::new(&attr)
            .resolve_state_text("foo_bar")
            .unwrap();
        assert_eq!(canonical.api_value(), "foo_bar");
    }

    #[test]
    fn resolve_state_text_keeps_exact_separator_member_before_folded_sibling() {
        let attr = AttributeType::enum_(
            enum_identity("Example", Some("aws")),
            Some(vec!["RSA_2048".to_string(), "RSA-2048".to_string()]),
            vec![],
            None,
            None,
        );

        let canonical = EnumValueResolver::new(&attr)
            .resolve_state_text("RSA-2048")
            .unwrap();
        assert_eq!(canonical.api_value(), "RSA-2048");
    }

    #[test]
    fn resolve_text_does_not_allow_validator_to_override_enumerated_values() {
        let attr = AttributeType::enum_(
            enum_identity("Example", Some("aws")),
            Some(vec!["a".to_string()]),
            vec![],
            Some(validator(|_| Ok(()))),
            None,
        );

        assert!(matches!(
            EnumValueResolver::new(&attr).resolve_state_text("zzz"),
            Err(TypeError::InvalidEnumVariant { .. })
        ));
    }

    #[test]
    fn resolve_state_text_open_enum_preserves_dotted_values_literally() {
        let open = AttributeType::enum_(
            enum_identity("Type", Some("awscc.ec2.vpn_gateway")),
            None,
            vec![],
            None,
            None,
        );
        let resolver = EnumValueResolver::new(&open);

        assert_eq!(
            resolver.resolve_state_text("ipsec.1").unwrap().api_value(),
            "ipsec.1"
        );
        assert_eq!(
            resolver
                .resolve_state_text("awscc.ec2.vpn_gateway.Type.ipsec.1")
                .unwrap()
                .api_value(),
            "awscc.ec2.vpn_gateway.Type.ipsec.1"
        );
        assert_eq!(
            resolver
                .resolve_state_text("aws.ec2.vpn_gateway.Type.ipsec.1")
                .unwrap()
                .api_value(),
            "aws.ec2.vpn_gateway.Type.ipsec.1"
        );
    }

    #[test]
    fn resolve_state_text_does_not_strip_a_dotted_prefix() {
        let attr = AttributeType::enum_(
            TypeIdentity::bare("Format"),
            Some(vec!["json".to_string()]),
            vec![],
            None,
            None,
        );

        assert!(matches!(
            EnumValueResolver::new(&attr).resolve_state_text("A.json"),
            Err(TypeError::InvalidEnumVariant { .. })
        ));
    }

    #[test]
    fn resolve_raw_accepts_fully_qualified_dotted_value_member() {
        let attr = AttributeType::enum_(
            enum_identity("Type", Some("awscc.ec2.vpn_gateway")),
            Some(vec!["ipsec.1".to_string()]),
            vec![],
            None,
            None,
        );

        let canonical = EnumValueResolver::new(&attr)
            .resolve_raw(&RawEnumIdentifier::parse(
                "awscc.ec2.vpn_gateway.Type.ipsec.1",
            ))
            .unwrap();
        assert_eq!(canonical.api_value(), "ipsec.1");
    }

    #[test]
    fn resolve_text_open_enum_validator_parity() {
        let open = AttributeType::enum_(
            enum_identity("Dynamic", Some("aws")),
            None,
            vec![],
            None,
            None,
        );
        assert_eq!(
            EnumValueResolver::new(&open)
                .resolve_state_text("whatever")
                .unwrap()
                .api_value(),
            "whatever"
        );

        let rejected = AttributeType::enum_(
            enum_identity("Dynamic", Some("aws")),
            None,
            vec![],
            Some(validator(|_| {
                Err(TypeError::ValidationFailed {
                    message: "no".into(),
                })
            })),
            None,
        );
        assert!(matches!(
            EnumValueResolver::new(&rejected).resolve_state_text("whatever"),
            Err(TypeError::InvalidEnumVariant { .. })
        ));
    }

    #[test]
    fn resolve_raw_rejects_namespace_mismatch_and_invalid_value() {
        let attr = AttributeType::enum_(
            enum_identity("Region", Some("aws")),
            Some(vec!["ap-northeast-1".to_string()]),
            vec![],
            None,
            Some(DslTransform::HyphenToUnderscore),
        );
        assert!(matches!(
            EnumValueResolver::new(&attr)
                .resolve_raw(&RawEnumIdentifier::parse("awscc.Region.ap_northeast_1")),
            Err(TypeError::ValidationFailed { .. })
        ));
        assert!(matches!(
            EnumValueResolver::new(&attr)
                .resolve_raw(&RawEnumIdentifier::parse("aws.Region.eu_west_1")),
            Err(TypeError::InvalidEnumVariant { .. })
        ));
    }

    #[test]
    fn resolve_state_text_accepts_api_and_dsl_alias() {
        let attr = AttributeType::enum_(
            enum_identity("Effect", Some("aws.iam.PolicyDocument")),
            Some(vec!["Allow".to_string()]),
            vec![("Allow".to_string(), "allow".to_string())],
            None,
            None,
        );
        let resolver = EnumValueResolver::new(&attr);
        assert_eq!(
            resolver.resolve_state_text("Allow").unwrap().api_value(),
            "Allow"
        );
        assert_eq!(
            resolver.resolve_state_text("allow").unwrap().api_value(),
            "Allow"
        );
    }

    #[test]
    fn canonical_equality_uses_identity_and_api_value() {
        let aws_region = TypeIdentity::new(Some("aws"), Vec::<String>::new(), "Region");
        let gcp_region = TypeIdentity::new(Some("gcp"), Vec::<String>::new(), "Region");
        assert_eq!(
            CanonicalEnumValue::new_for_test(aws_region.clone(), "us-east-1"),
            CanonicalEnumValue::new_for_test(aws_region, "us-east-1")
        );
        assert_ne!(
            CanonicalEnumValue::new_for_test(gcp_region, "us-east-1"),
            CanonicalEnumValue::new_for_test(
                TypeIdentity::new(Some("aws"), Vec::<String>::new(), "Region"),
                "us-east-1"
            )
        );
    }

    fn assert_spelling(attr: &AttributeType, api: &str, expected: Option<&str>) {
        let resolver = EnumValueResolver::new(attr);
        match (resolver.spelling_for(api), expected) {
            (EnumSpelling::Writable(spelling), Some(expected)) => {
                assert_eq!(spelling.value(), expected);
                assert_eq!(spelling.identity(), &resolver.enum_identity().unwrap());
                let raw = crate::parser::parse_enum_identifier(spelling.as_str())
                    .expect("the emitted text must parse as an enum identifier");
                assert_eq!(resolver.resolve_raw(&raw).unwrap().api_value(), api,);
                let value =
                    crate::resource::ExpandedValue::Concrete(ConcreteValue::EnumIdentifier(raw));
                assert!(attr.validate(&value).is_ok());
            }
            (EnumSpelling::Unwritable, None) => {}
            (actual, expected) => panic!("{api:?}: expected {expected:?}, got {actual:?}"),
        }
    }

    #[test]
    fn closed_enum_spelling_carries_identity_and_exact_emitted_text() {
        for (identity, emitted) in [
            ("Protocol", "tcp"),
            ("test.Protocol", "test.Protocol.tcp"),
            ("test.net.Holder.Protocol", "test.net.Holder.Protocol.tcp"),
        ] {
            let identity = TypeIdentity::from_dotted(identity);
            let attr = AttributeType::enum_(
                identity.clone(),
                Some(vec!["tcp".into()]),
                vec![],
                None,
                None,
            );
            let EnumSpelling::Writable(spelling) =
                EnumValueResolver::new(&attr).spelling_for("tcp")
            else {
                panic!("{identity} must have a writable member");
            };
            assert_eq!(spelling.identity(), &identity);
            assert_eq!(spelling.value(), "tcp");
            assert_eq!(spelling.as_str(), emitted);
            let expected = ExpectedEnumVariant::new(spelling, false);
            assert_eq!(expected.dsl_spelling(), emitted);
            let value = crate::resource::ExpandedValue::Concrete(ConcreteValue::enum_identifier(
                expected.dsl_spelling(),
            ));
            assert!(attr.validate(&value).is_ok());
        }
    }

    #[test]
    fn closed_enum_spelling_bare_members_must_parse_as_enum_identifiers() {
        let attr = AttributeType::enum_(
            TypeIdentity::from_dotted("Protocol"),
            Some(
                ["tcp", "true", "false", "1", "1a"]
                    .map(String::from)
                    .to_vec(),
            ),
            vec![],
            None,
            None,
        );
        assert_spelling(&attr, "tcp", Some("tcp"));
        for api in ["true", "false", "1", "1a"] {
            assert_spelling(&attr, api, None);
        }
    }

    #[test]
    fn closed_enum_spelling_dotted_api_value_without_alias() {
        let attr = AttributeType::enum_(
            TypeIdentity::from_dotted("aws.ec2.VpnGateway.Type"),
            Some(vec!["ipsec.1".into()]),
            vec![],
            None,
            None,
        );
        assert_spelling(&attr, "ipsec.1", Some("ipsec.1"));
    }

    #[test]
    fn closed_enum_spelling_normalizes_unaliased_hyphens() {
        let attr = AttributeType::enum_(
            TypeIdentity::from_dotted("sakura.security_control.EvaluationRule.EvaluationRuleId"),
            Some(vec![
                "server-no-public-ip".into(),
                "disk-encryption-enabled".into(),
            ]),
            vec![],
            None,
            None,
        );
        assert_spelling(&attr, "server-no-public-ip", Some("server_no_public_ip"));
        assert_spelling(
            &attr,
            "disk-encryption-enabled",
            Some("disk_encryption_enabled"),
        );
    }

    #[test]
    fn closed_enum_spelling_prioritizes_alias_then_transform() {
        let attr = |aliases, transform| {
            AttributeType::enum_(
                TypeIdentity::from_dotted("aws.ec2.VpnGateway.Type"),
                Some(vec!["ipsec.1".into(), "server-no-public-ip".into()]),
                aliases,
                None,
                transform,
            )
        };
        let aliased = attr(vec![("ipsec.1".into(), "ipsec_1".into())], None);
        assert_spelling(&aliased, "ipsec.1", Some("ipsec_1"));
        // An unrelated alias must not disable the no-transform fallback.
        assert_spelling(&aliased, "server-no-public-ip", Some("server_no_public_ip"));
        let transformed = attr(
            vec![("ipsec.1".into(), "ipsec_1".into())],
            Some(DslTransform::HyphenToUnderscore),
        );
        assert_spelling(&transformed, "ipsec.1", Some("ipsec_1"));
        assert_spelling(
            &transformed,
            "server-no-public-ip",
            Some("server_no_public_ip"),
        );
        let invalid_alias = attr(
            vec![("server-no-public-ip".into(), "a b".into())],
            Some(DslTransform::HyphenToUnderscore),
        );
        assert_spelling(&invalid_alias, "server-no-public-ip", None);
        let identity_transform = attr(vec![], Some(DslTransform::Identity));
        assert_spelling(&identity_transform, "server-no-public-ip", None);
    }

    #[test]
    fn closed_enum_spelling_checks_the_reference_field_grammar() {
        let attr = AttributeType::enum_(
            TypeIdentity::from_dotted("aws.iam.PolicyDocument.Version"),
            Some(
                [
                    "2012-10-17",
                    "1a",
                    "ipsec.1",
                    "safe",
                    "_hidden",
                    "a b",
                    "text/plain",
                    "a..b",
                    "-1",
                ]
                .map(String::from)
                .to_vec(),
            ),
            vec![],
            None,
            None,
        );
        for (api, spelling) in [
            ("2012-10-17", Some("2012_10_17")),
            ("1a", Some("1a")),
            ("ipsec.1", Some("ipsec.1")),
            ("safe", Some("safe")),
            ("_hidden", None),
            ("a b", None),
            ("text/plain", None),
            ("a..b", None),
            ("-1", None),
        ] {
            assert_spelling(&attr, api, spelling);
        }
        let bad_identity = AttributeType::enum_(
            TypeIdentity::from_dotted("test.bad-name.Mode"),
            Some(vec!["safe".into()]),
            vec![],
            None,
            None,
        );
        assert_spelling(&bad_identity, "safe", None);
        let reference_namespace = AttributeType::enum_(
            TypeIdentity::from_dotted("sakura.security_control.EvaluationRule.EvaluationRuleId"),
            Some(vec!["server-no-public-ip".into()]),
            vec![],
            None,
            None,
        );
        assert_spelling(
            &reference_namespace,
            "server-no-public-ip",
            Some("server_no_public_ip"),
        );
    }

    #[test]
    fn closed_enum_spelling_rejects_alias_and_transform_collisions() {
        let aliases = AttributeType::enum_(
            TypeIdentity::from_dotted("test.Mode"),
            Some(vec!["first".into(), "second".into()]),
            vec![
                ("first".into(), "shared".into()),
                ("second".into(), "shared".into()),
            ],
            None,
            None,
        );
        assert_spelling(&aliases, "first", Some("shared"));
        assert_spelling(&aliases, "second", None);
        let transform = AttributeType::enum_(
            TypeIdentity::from_dotted("test.Mode"),
            Some(vec!["a-b".into(), "a_b".into()]),
            vec![],
            None,
            Some(DslTransform::HyphenToUnderscore),
        );
        assert_spelling(&transform, "a-b", Some("a_b"));
        assert_spelling(&transform, "a_b", None);
        let lossy = AttributeType::enum_(
            TypeIdentity::from_dotted("test.Mode"),
            Some(vec!["workerSuffix".into(), "sibling".into()]),
            vec![],
            None,
            Some(DslTransform::StripSuffix("Suffix".into())),
        );
        assert_spelling(&lossy, "workerSuffix", None);
        assert_spelling(&lossy, "sibling", Some("sibling"));
    }

    #[test]
    fn closed_enum_spelling_requires_the_same_declared_api_value() {
        let attr = AttributeType::enum_(
            TypeIdentity::from_dotted("aws.s3.Bucket.VersioningStatus"),
            Some(vec!["Enabled".into(), "enabled".into()]),
            vec![("Enabled".into(), "enabled".into())],
            None,
            None,
        );
        assert_spelling(&attr, "Enabled", Some("enabled"));
        assert_spelling(&attr, "enabled", None);
        assert_spelling(&attr, "ENABLED", None);
        assert_spelling(&attr, "missing", None);
        let open = AttributeType::enum_(
            TypeIdentity::from_dotted("aws.Region"),
            None,
            vec![],
            None,
            Some(DslTransform::HyphenToUnderscore),
        );
        assert_spelling(&open, "us-east-1", None);
    }

    #[test]
    fn serde_round_trips_raw_as_plain_string_and_canonical_as_object() {
        let raw = RawEnumIdentifier::parse("aws.Region.ap_northeast_1");
        let encoded = serde_json::to_string(&raw).unwrap();
        assert_eq!(encoded, r#""aws.Region.ap_northeast_1""#);
        let decoded: RawEnumIdentifier = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, raw);
        assert_eq!(decoded.parsed(), raw.parsed());

        let canonical = CanonicalEnumValue::new_for_test(
            TypeIdentity::new(Some("aws"), Vec::<String>::new(), "Region"),
            "ap-northeast-1",
        );
        let encoded = serde_json::to_string(&canonical).unwrap();
        assert!(encoded.contains(r#""identity""#));
        assert!(encoded.contains(r#""api_value":"ap-northeast-1""#));
        let decoded: CanonicalEnumValue = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, canonical);
    }
}
