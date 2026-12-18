//! Schema - Define type schemas for resources
//!
//! Providers define schemas for each resource type,
//! enabling type validation at parse time.
//!
//! Input mode is selected once, when a schema component builder is created.
//! Transition methods and modifiers that do not make sense for that mode are
//! intentionally absent:
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::new("value", AttributeType::string());
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::optional("value", AttributeType::string()).required();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::optional("value", AttributeType::string()).read_only();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::required("value", AttributeType::string())
//!     .with_default(Default::default());
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::required("value", AttributeType::string()).removable();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::required("value", AttributeType::string()).non_removable();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string())
//!     .with_default(Default::default());
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string()).write_only();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string()).create_only();
//! ```
//!
//! ```compile_fail,E0599
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::optional("value", AttributeType::string()).identity();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string()).identity();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string()).removable();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string()).non_removable();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string())
//!     .with_block_name("values");
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::provider_populated("value", AttributeType::string())
//!     .with_completions(vec![]);
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::optional("value", AttributeType::string()).deferred_populate();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeSchema, AttributeType};
//! let _ = AttributeSchema::required("value", AttributeType::string()).deferred_populate();
//! ```
//!
//! Struct-field builders expose only nested-field modifiers:
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::new("value", AttributeType::string());
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::optional("value", AttributeType::string()).required();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::optional("value", AttributeType::string()).read_only();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::optional("value", AttributeType::string())
//!     .with_default(Default::default());
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::optional("value", AttributeType::string()).identity();
//! ```
//!
//! ```compile_fail,E0599
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::provider_populated("value", AttributeType::string()).create_only();
//! ```
//!
//! ```compile_fail,E0599
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::provider_populated("value", AttributeType::string()).identity();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::optional("value", AttributeType::string()).with_completions(vec![]);
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::optional("value", AttributeType::string()).removable();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::optional("value", AttributeType::string()).non_removable();
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, StructField};
//! let _ = StructField::provider_populated("value", AttributeType::string()).write_only();
//! ```
//!
//! Callback-bearing refinements require an identity, and lists have only
//! declarative constraints:
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, legacy_validator};
//! let _ = AttributeType::refined_string_with_validator(
//!     None, None, None, legacy_validator(|_| Ok(())), None,
//! );
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, legacy_validator};
//! let _ = AttributeType::refined_int_with_validator(
//!     None, None, legacy_validator(|_| Ok(())),
//! );
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, legacy_validator};
//! let _ = AttributeType::refined_float_with_validator(
//!     None, None, legacy_validator(|_| Ok(())),
//! );
//! ```
//!
//! ```compile_fail
//! use carina_core::schema::{AttributeType, legacy_validator};
//! let _ = AttributeType::refined_list(
//!     AttributeType::string(), true, None, legacy_validator(|_| Ok(())),
//! );
//! ```
//!
//! Resource-level callbacks are not portable and cannot be attached:
//!
//! ```compile_fail
//! use carina_core::schema::ResourceSchema;
//! let _ = ResourceSchema::new("test.Widget").with_validator(|_| Ok(()));
//! ```

mod indexed_struct_fields;
pub use crate::resource::BindingShadowsEnumMemberError;
pub use indexed_struct_fields::IndexedStructFields;

mod compile_schema;
mod compiled_pattern;
mod pattern_display;
mod refinement_layers;
pub use carina_provider_protocol::types::{
    EmptyPatternReason, PatternMatch, PatternReason, PatternSpec, PatternSpecParts,
};
pub use pattern_display::{DiagnosticPatternSpec, PatternSpecDisplay};
pub use refinement_layers::intersect_bounds;
pub(crate) use refinement_layers::{IdentifiedDeclaration, ScalarIdentityParts, bounds_are_empty};
use refinement_layers::{IdentityDefinition, visit_identified_declarations};
pub use refinement_layers::{
    IntIdentityLayer, IntIdentityParts, IntMemberConstraints, IntMemberParts, StringIdentityLayer,
    StringIdentityParts, StringMemberConstraints, StringMemberParts,
};
mod refinement_walk;
pub use refinement_walk::{RefinedScalarPosition, RefinementPathSegment, RefinementPositions};
pub(crate) mod length_interval;
use crate::resource::knowledge::{
    Classification, ClassifiedRef, KnownValue, PendingFit, StructuralPending,
};
use length_interval::length_contains;
mod input_rule_display;
mod input_rules;
pub use compiled_pattern::{
    Compiled, CompiledPattern, Draft, PatternCompileError, PatternCompileErrorSource, PatternForm,
};
pub use input_rule_display::InputRuleDisplay;
pub(crate) use input_rules::MAX_INPUT_CONDITION_DEPTH;
pub use input_rules::{
    CharSet, InputCondition, InputDiagnosticPath, InputLiteral, InputPath, InputPredicate,
    InputRule, InputRuleCode, InputRuleError, InputRuleParts, InputRuleScope, InputRuleTarget,
    InputViolation, InputViolationMessage, InputViolationReason, NonEmptyString,
};
pub(crate) use input_rules::{InputDiagnosticKey, InputDiagnosticSegment};

use crate::provider_text::{DiagnosticText, DiagnosticTextBuilder, ProviderKey};
use crate::resource::InsideSecret;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, OnceLock};

use indexmap::{IndexMap, IndexSet};

use crate::config_loader::UnresolvedConfigSnapshot;
use crate::numeric::compare_int_float;
use crate::parser::{SchemaTypeOwner, display_string_literal};
use crate::resource::{
    AbsoluteBindingAddress, BindingAddress, CanonicalEnumValue, ConcreteValue, ConcreteValueRef,
    DeferredValue, EnumValueResolver, ModuleSource, ParserPlaceholder, PlaceholderKind,
    RawEnumIdentifier, RelativeBindingName, Resource, ResourceId, Value, ValueString,
};
use crate::utils::{extract_enum_value_with_values, validate_enum_namespace};
use crate::value::{
    CanonicalState, CanonicalizationPurpose, DesiredValueSource, RenderedValue, render_value,
};

pub(crate) mod assignability;
mod assignability_edges;
pub(crate) mod diagnostic;
mod fingerprint;
mod resolved_attr_type;
mod resolved_union_members;
mod type_identity;
pub(crate) mod value_validation;
pub use diagnostic::{KeyedSchemaFinding, OtherSchemaFinding, SchemaDiagnostic};
pub use value_validation::{
    LocallyValidatedCustomType, ResourceValueValidation, ValidatedCustomTypeLookup, ValueStructure,
    ValueValidationFindings,
};
pub(crate) use value_validation::{
    validate_custom_type_annotation_leaf, validate_custom_type_leaf,
};

pub use assignability::{AssignmentSink, SinkAuthority, TypeAssignability, TypeAssignmentDeferral};
pub(crate) use assignability_edges::AssignabilityClosure;
pub use assignability_edges::AssignabilityEdge;
pub use carina_provider_protocol::types::{
    DslTransform, ListElements, ReferenceForm, ReferenceTemplate, ReferenceTemplateError,
};

/// Count and element policies enforced together when walking a list.
///
/// Elements containing Secret wrappers or diagnostic-sensitive strings are
/// skipped for uniqueness to avoid revealing equality. This includes flagged
/// strings after dispatch removes their wrappers, and a secret enclosing the list.
/// Unresolved elements are skipped as well.
/// `Desired(ProviderOutput)` and `State` purposes skip uniqueness; length
/// constraints always apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListConstraints {
    length: Option<(Option<u64>, Option<u64>)>,
    elements: ListElements,
}

impl ListConstraints {
    pub(crate) const fn new(
        length: Option<(Option<u64>, Option<u64>)>,
        elements: ListElements,
    ) -> Self {
        Self { length, elements }
    }

    pub const fn length(self) -> Option<(Option<u64>, Option<u64>)> {
        self.length
    }

    pub const fn elements(self) -> ListElements {
        self.elements
    }
}

/// Entry-count policy enforced when walking a map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapConstraints {
    length: Option<(Option<u64>, Option<u64>)>,
}

impl MapConstraints {
    pub(crate) const fn new(length: Option<(Option<u64>, Option<u64>)>) -> Self {
        Self { length }
    }

    pub const fn length(self) -> Option<(Option<u64>, Option<u64>)> {
        self.length
    }
}

/// Per-resource operational configuration for provider timeouts and retries.
pub use carina_provider_protocol::{OperationConfig, ReadBackBudget, ValidatorType};
pub use resolved_attr_type::ResolvedAttrType;
use resolved_union_members::UnionMemberTypes;
pub use resolved_union_members::{ResolvedUnionMember, UnionMembers};
pub use type_identity::TypeIdentity;

/// The cardinality rule applied to a group of sibling fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldGroupKind {
    ExactlyOne,
    AtLeastOne,
    AtMostOne,
}

impl FieldGroupKind {
    fn description(self) -> &'static str {
        match self {
            Self::ExactlyOne => "exactly one",
            Self::AtLeastOne => "at least one",
            Self::AtMostOne => "at most one",
        }
    }
}

/// Construction error for a declarative sibling-field group.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FieldGroupError {
    #[error("field groups require at least two fields, got {actual}")]
    TooFewFields { actual: usize },
    #[error("field group contains duplicate field `{}`", DiagnosticText::new(name))]
    DuplicateField { name: String },
}

/// A validated group of sibling field names and its cardinality rule.
///
/// The fields are private and construction is fallible, so a public
/// `FieldGroup` always contains at least two distinct names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldGroup {
    kind: FieldGroupKind,
    fields: Box<[String]>,
}

impl FieldGroup {
    pub fn new<I, S>(kind: FieldGroupKind, fields: I) -> Result<Self, FieldGroupError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let fields = fields.into_iter().map(Into::into).collect::<Vec<_>>();
        if fields.len() < 2 {
            return Err(FieldGroupError::TooFewFields {
                actual: fields.len(),
            });
        }
        let mut seen = HashSet::with_capacity(fields.len());
        if let Some(name) = fields.iter().find(|name| !seen.insert(name.as_str())) {
            return Err(FieldGroupError::DuplicateField { name: name.clone() });
        }
        Ok(Self {
            kind,
            fields: fields.into_boxed_slice(),
        })
    }

    pub fn exactly_one<I, S>(fields: I) -> Result<Self, FieldGroupError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::new(FieldGroupKind::ExactlyOne, fields)
    }

    pub fn at_least_one<I, S>(fields: I) -> Result<Self, FieldGroupError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::new(FieldGroupKind::AtLeastOne, fields)
    }

    pub fn at_most_one<I, S>(fields: I) -> Result<Self, FieldGroupError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::new(FieldGroupKind::AtMostOne, fields)
    }

    pub fn kind(&self) -> FieldGroupKind {
        self.kind
    }

    pub fn fields(&self) -> &[String] {
        &self.fields
    }

    fn is_satisfied_by_count(&self, present: usize) -> bool {
        match self.kind {
            FieldGroupKind::ExactlyOne => present == 1,
            FieldGroupKind::AtLeastOne => present >= 1,
            FieldGroupKind::AtMostOne => present <= 1,
        }
    }
}

/// Error returned when a bare projection reaches a schema-bound
/// [`AttrTypeKind::Ref`] without a defs map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEncountered {
    pub name: String,
}

impl fmt::Display for RefEncountered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unresolved AttributeType::Ref(\"{}\") has no defs in scope",
            DiagnosticText::new(&self.name)
        )
    }
}

type ResourceValidator = fn(&HashMap<String, Value>) -> Result<(), Vec<TypeError>>;

/// Validator stored on refined primitive/list shapes. Boxed as `Arc<dyn Fn>` so it
/// can capture provider-side state (region, account ID, schema handles) and
/// return a structured `TypeError` directly — both of which a bare `fn`
/// pointer cannot do. See #2217.
pub type CustomValidator = Arc<dyn Fn(&Value) -> Result<(), TypeError> + Send + Sync>;

/// Build a [`CustomValidator`] from any closure that returns a structured
/// [`TypeError`]. This is the preferred constructor: validators that emit
/// `TypeError::InvalidEnumVariant` (or other structured variants) flow
/// straight into the LSP's quick-fix path.
pub fn validator<F>(f: F) -> CustomValidator
where
    F: Fn(&Value) -> Result<(), TypeError> + Send + Sync + 'static,
{
    Arc::new(f)
}

#[derive(Clone)]
pub(crate) enum RefinementBinding {
    MetadataOnly(Option<TypeIdentity>),
    Annotation(crate::parser::ResolvedSchemaType),
    Validator {
        identity: TypeIdentity,
        callback: CustomValidator,
    },
}

impl RefinementBinding {
    fn annotation(&self) -> Option<&crate::parser::ResolvedSchemaType> {
        match self {
            Self::Annotation(owned) => Some(owned),
            Self::MetadataOnly(_) | Self::Validator { .. } => None,
        }
    }

    pub(crate) fn identity(&self) -> Option<&TypeIdentity> {
        match self {
            Self::MetadataOnly(identity) => identity.as_ref(),
            Self::Annotation(owned) => Some(owned.identity()),
            Self::Validator {
                identity,
                callback: _,
            } => Some(identity),
        }
    }

    pub(crate) fn callback(&self) -> Option<&CustomValidator> {
        match self {
            Self::MetadataOnly(_) | Self::Annotation(_) => None,
            Self::Validator {
                identity: _,
                callback,
            } => Some(callback),
        }
    }

    fn validator_parts(&self) -> Option<(&TypeIdentity, &CustomValidator)> {
        match self {
            Self::MetadataOnly(_) | Self::Annotation(_) => None,
            Self::Validator { identity, callback } => Some((identity, callback)),
        }
    }
}

/// Validation text or a complete opaque cause. Typed validation failures remain
/// opaque until the provider validation boundary binds their diagnostic.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderValidation(Box<ValidationBody>);

#[derive(Clone, Debug, PartialEq)]
enum ValidationBody {
    Message(DiagnosticText),
    Diagnostic(crate::provider_text::ProviderDiagnostic),
    Structured(Box<TypeError>),
}
impl From<String> for ProviderValidation {
    fn from(message: String) -> Self {
        Self(Box::new(ValidationBody::Message(message.into())))
    }
}
impl From<&str> for ProviderValidation {
    fn from(message: &str) -> Self {
        Self(Box::new(ValidationBody::Message(message.into())))
    }
}
impl From<DiagnosticText> for ProviderValidation {
    fn from(message: DiagnosticText) -> Self {
        Self(Box::new(ValidationBody::Message(message)))
    }
}
impl From<crate::provider_text::ProviderDiagnostic> for ProviderValidation {
    fn from(diagnostic: crate::provider_text::ProviderDiagnostic) -> Self {
        Self(Box::new(ValidationBody::Diagnostic(diagnostic)))
    }
}
impl From<TypeError> for ProviderValidation {
    fn from(error: TypeError) -> Self {
        Self(Box::new(ValidationBody::Structured(Box::new(error))))
    }
}
impl ProviderValidation {
    fn inside_secret(self) -> Self {
        match *self.0 {
            ValidationBody::Message(_) => format!("{SECRET_VALUE_MASK} failed validation").into(),
            ValidationBody::Diagnostic(diagnostic) => diagnostic.into(),
            ValidationBody::Structured(error) => {
                crate::resource::InsideSecret::inside_secret(*error).into()
            }
        }
    }
    pub(crate) fn diagnostic(&self) -> Option<&crate::provider_text::ProviderDiagnostic> {
        match self.0.as_ref() {
            ValidationBody::Diagnostic(diagnostic) => Some(diagnostic),
            ValidationBody::Message(_) | ValidationBody::Structured(_) => None,
        }
    }
    pub(crate) fn category(&self) -> Option<&TypeError> {
        match self.0.as_ref() {
            ValidationBody::Structured(error) => Some(error),
            ValidationBody::Message(_) | ValidationBody::Diagnostic(_) => None,
        }
    }
    pub(crate) fn capture_text<S: crate::provider_text::TextState>(
        &self,
    ) -> crate::provider_text::ErrorText<S> {
        use crate::provider_text::{Diagnostic, ErrorText};
        match self.0.as_ref() {
            ValidationBody::Message(message) => ErrorText::new(message.as_str()),
            ValidationBody::Diagnostic(diagnostic) => {
                ErrorText::from_opaque_for_state(diagnostic.opaque())
            }
            ValidationBody::Structured(error) => Diagnostic::<S>::capture(error.as_ref()),
        }
    }
    pub(crate) fn retryability(&self) -> crate::provider_text::Retryability {
        match self.0.as_ref() {
            ValidationBody::Diagnostic(diagnostic) => diagnostic.retryability(),
            ValidationBody::Structured(error) => {
                crate::provider_text::ProviderDiagnostic::new(error.as_ref().clone()).retryability()
            }
            ValidationBody::Message(_) => crate::provider_text::Retryability::Unclassified,
        }
    }
}

impl std::fmt::Display for ProviderValidation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.as_ref() {
            ValidationBody::Message(message) => message.fmt(f),
            ValidationBody::Diagnostic(_) => f.write_str("<provider diagnostic>"),
            ValidationBody::Structured(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for ProviderValidation {}

/// Build a [`CustomValidator`] from a closure that still uses the legacy
/// message/diagnostic shape. The returned reason is wrapped in
/// `TypeError::ValidationFailed`. Use this for builtins that haven't yet
/// been migrated to structured errors.
pub fn legacy_validator<F>(f: F) -> CustomValidator
where
    F: Fn(&Value) -> Result<(), ProviderValidation> + Send + Sync + 'static,
{
    Arc::new(move |v| f(v).map_err(|message| TypeError::ValidationFailed { message }))
}

/// Provider dispatch consumes the sealed proof made by the combined value walk.
pub type CustomTypeLookup<'a> = &'a dyn ValidatedCustomTypeLookup;

#[cfg(test)]
pub(crate) fn no_lookup() -> CustomTypeLookup<'static> {
    &|_declared_type: &CompiledAttributeType, _value: &Value| Ok(())
}

fn attributes_without_placeholders<P: PlaceholderKind, B: BindingAddress>(
    attributes: &HashMap<String, Value<P, B>>,
) -> Option<HashMap<String, Value>> {
    attributes
        .iter()
        .map(|(name, value)| {
            Some((
                name.clone(),
                value.to_expanded()?.try_into_address_free_absolute()?,
            ))
        })
        .collect()
}

pub type EnumParts<'a> = (
    &'a TypeIdentity,
    Option<&'a [String]>,
    &'a [(String, String)],
    Option<&'a CustomValidator>,
    DslMap<'a>,
);

/// API-canonical ↔ DSL-spelling mapping carried by an `Enum`.
///
/// Alias data and transform callbacks are consulted by the same object
/// so enum consumers do not rebuild separate closed-vs-dynamic code
/// paths. Alias entries take precedence; the transform is the fallback
/// for open value spaces such as regions and availability zones.
#[derive(Clone, Copy)]
pub struct DslMap<'a> {
    aliases: &'a [(String, String)],
    to_dsl: Option<&'a DslTransform>,
}

impl<'a> DslMap<'a> {
    pub fn new(aliases: &'a [(String, String)], to_dsl: Option<&'a DslTransform>) -> Self {
        Self { aliases, to_dsl }
    }

    /// Translate an API spelling to its DSL spelling. Returns the
    /// input unchanged when no mapping applies.
    pub fn dsl_for<'b>(&self, api: &'b str) -> Cow<'b, str> {
        self.aliases
            .iter()
            .find_map(|(a, d)| (a == api).then(|| Cow::Owned(d.clone())))
            .unwrap_or_else(|| {
                self.to_dsl
                    .map_or_else(|| Cow::Borrowed(api), |transform| transform.apply(api))
            })
    }

    /// Translate a DSL spelling back to its API-canonical spelling.
    /// Returns the input unchanged when no mapping applies.
    ///
    /// Mirror of [`dsl_for`]. Used by providers that have a DSL-spelled
    /// enum value in hand and need the API-canonical form to feed into
    /// an SDK builder. Without this, hand-written provider code that
    /// extracts the trailing segment of a namespaced identifier passes
    /// the DSL alias (e.g. `"enabled"`) straight to the SDK and the API
    /// rejects it (e.g. S3 `MalformedXML`).
    ///
    /// When two `(api, dsl)` entries share the same `dsl` spelling, the
    /// first match wins. Codegen is expected to ensure DSL spellings are
    /// unique within a single enum's alias table.
    pub fn api_for(&self, dsl: &str) -> String {
        self.aliases
            .iter()
            .find_map(|(a, d)| (d == dsl).then(|| a.clone()))
            .unwrap_or_else(|| match self.to_dsl {
                Some(DslTransform::HyphenToUnderscore) => dsl.replace('_', "-"),
                Some(DslTransform::ReplaceTable(table)) => table
                    .iter()
                    .find_map(|(api, mapped_dsl)| (mapped_dsl == dsl).then(|| api.clone()))
                    .unwrap_or_else(|| dsl.to_string()),
                Some(
                    DslTransform::Identity
                    | DslTransform::StripSuffix(_)
                    | DslTransform::Unknown(_),
                )
                | None => dsl.to_string(),
            })
    }

    /// True only when the mapping carries no DSL-side rewrite
    /// machinery: no alias-table entries and no transform callback.
    ///
    /// Dynamic enums normally have an empty alias table plus a
    /// transform callback, so this returns `false` for them even
    /// though `aliases` itself is empty.
    pub fn is_empty(&self) -> bool {
        self.aliases.is_empty() && self.to_dsl.is_none()
    }
}

/// Whether a schema value may or must be supplied by the user.
///
/// These states are mutually exclusive by construction: provider-populated
/// values cannot also be required user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    /// The user may omit this field.
    #[default]
    Optional,
    /// The user must provide this field.
    Required,
    /// The provider supplies this field; user assignments are rejected.
    ProviderPopulated,
}

impl InputMode {
    pub const fn is_required(self) -> bool {
        matches!(self, Self::Required)
    }

    pub const fn is_provider_populated(self) -> bool {
        matches!(self, Self::ProviderPopulated)
    }
}

/// How a create-only schema value contributes to anonymous resource identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityMode {
    /// The value does not participate in anonymous identity.
    None,
    /// The value must have a stable plan-time value or authored expression.
    /// This mode remains available on optional input for compatibility; an
    /// omitted optional value makes declared identity incomplete.
    Required,
    /// An omitted optional value contributes a dedicated absent marker. A
    /// written value must still have a stable plan-time representation.
    WhenPresent,
}

impl IdentityMode {
    pub const fn is_identity(self) -> bool {
        !matches!(self, Self::None)
    }

    pub const fn allows_absence(self) -> bool {
        matches!(self, Self::WhenPresent)
    }
}

/// A field within a Struct type.
///
/// Construction and mutation go through builders so conflicting input modes
/// cannot be assembled by assigning fields directly.
///
/// ```compile_fail
/// use carina_core::schema::{AttributeType, StructField};
///
/// let _ = StructField {
///     write_only: true,
///     ..StructField::optional("client_secret", AttributeType::string()).build()
/// };
/// ```
///
/// ```compile_fail
/// use carina_core::schema::{AttributeType, StructField};
///
/// let mut field = StructField::optional("client_secret", AttributeType::string()).build();
/// field.write_only = true;
/// ```
///
/// A nested field's declared mode is not a public read API. Its effective
/// mode is available only from a path-carrying view produced by a validated
/// schema witness:
///
/// ```compile_fail
/// use carina_core::schema::{AttributeType, StructField};
/// let field = StructField::required("value", AttributeType::string()).build();
/// let _ = field.input_mode();
/// ```
///
/// ```compile_fail
/// use carina_core::schema::{AttributeType, StructField};
/// let field = StructField::required("value", AttributeType::string()).build();
/// let _ = field.is_required();
/// ```
///
/// ```compile_fail
/// use carina_core::schema::{AttributeType, StructField};
/// let field = StructField::provider_populated("value", AttributeType::string()).build();
/// let _ = field.is_read_only();
/// ```
///
/// ```compile_fail
/// use carina_core::schema::{AttributeType, StructField};
/// let field = StructField::optional("value", AttributeType::string()).write_only().build();
/// let _ = field.is_write_only();
/// ```
///
/// Only an optional create-only field exposes when-present identity:
///
/// ```compile_fail,E0599
/// use carina_core::schema::{AttributeType, StructField};
/// let _ = StructField::required("value", AttributeType::string())
///     .create_only()
///     .identity_when_present();
/// ```
///
/// The read-only view remains exhaustively destructurable for conversion
/// seams:
///
/// ```
/// use carina_core::schema::{AttributeType, StructField, StructFieldParts};
///
/// let field = StructField::optional("client_secret", AttributeType::string()).build();
/// let StructFieldParts {
///     name,
///     field_type,
///     declared_input_mode,
///     description,
///     provider_name,
///     block_name,
///     deferred_populate,
///     write_only,
///     create_only,
///     identity_mode,
/// } = field.parts();
/// let _ = (
///     name,
///     field_type,
///     declared_input_mode,
///     description,
///     provider_name,
///     block_name,
///     deferred_populate,
///     write_only,
///     create_only,
///     identity_mode,
/// );
/// ```
#[derive(Debug, Clone)]
pub struct PatternStructField<R: PatternForm = Draft> {
    /// Field name (snake_case, e.g., "ip_protocol")
    pub(crate) name: String,
    /// Field type
    pub(crate) field_type: PatternAttributeType<R>,
    /// Whether user input for this field is optional, required, or forbidden.
    declared_input_mode: InputMode,
    /// Description of this field
    pub(crate) description: Option<DiagnosticText>,
    /// Provider-side property name (e.g., "IpProtocol")
    pub(crate) provider_name: Option<String>,
    /// Alternative block name for repeated block syntax (e.g., "transition" for "transitions")
    pub(crate) block_name: Option<String>,
    /// Whether the value of this nested field is populated by the
    /// provider asynchronously *after* the Create call returns.
    /// Reached when a chained access traverses a `Struct` (e.g.
    /// `cert.domain_validation_options[0].resource_record_value` —
    /// the inner struct field is the deferred-populate one, not the
    /// outer list attribute). See `AttributeSchema::deferred_populate`
    /// (carina#3034).
    pub(crate) deferred_populate: bool,
    /// Whether this nested field is accepted on write but omitted from reads.
    /// This describes provider observability, not secrecy.
    pub(crate) write_only: bool,
    /// Whether changing this user-input field requires replacement.
    pub(crate) create_only: bool,
    /// How this immutable user-input field contributes to anonymous identity.
    pub(crate) identity_mode: IdentityMode,
}

/// Exhaustive read-only declaration view for draft and compiled struct fields.
///
/// This deliberately has no `#[non_exhaustive]`: conversion seams should
/// destructure every field so additions become compile errors.
#[derive(Debug, Clone, Copy)]
pub struct StructFieldParts<'a, R: PatternForm = Draft> {
    pub name: &'a str,
    pub field_type: &'a PatternAttributeType<R>,
    /// The mode written on this field declaration, before reference-path
    /// ancestry is applied. Ordinary consumers must use an [`EffectiveField`]
    /// obtained from a validated schema witness instead.
    pub declared_input_mode: InputMode,
    pub description: Option<&'a str>,
    pub provider_name: Option<&'a str>,
    pub block_name: Option<&'a str>,
    pub deferred_populate: bool,
    pub write_only: bool,
    pub create_only: bool,
    pub identity_mode: IdentityMode,
}

/// Builder for an optional user-input struct field.
pub struct OptionalStructFieldBuilder<R: PatternForm = Draft> {
    field: PatternStructField<R>,
}

/// Builder for a required user-input struct field.
pub struct RequiredStructFieldBuilder<R: PatternForm = Draft> {
    field: PatternStructField<R>,
}

/// Builder for an optional create-only user-input struct field.
pub struct CreateOnlyOptionalStructFieldBuilder<R: PatternForm = Draft> {
    field: PatternStructField<R>,
}

/// Builder for a required create-only user-input struct field.
pub struct CreateOnlyRequiredStructFieldBuilder<R: PatternForm = Draft> {
    field: PatternStructField<R>,
}

/// Builder for a provider-populated struct field.
pub struct ProviderPopulatedStructFieldBuilder<R: PatternForm = Draft> {
    field: PatternStructField<R>,
}

impl<R: PatternForm> PatternStructField<R> {
    fn with_input_mode(
        name: impl Into<String>,
        field_type: PatternAttributeType<R>,
        input_mode: InputMode,
    ) -> Self {
        Self {
            name: name.into(),
            field_type,
            declared_input_mode: input_mode,
            description: None,
            provider_name: None,
            block_name: None,
            deferred_populate: false,
            write_only: false,
            create_only: false,
            identity_mode: IdentityMode::None,
        }
    }

    pub fn optional(
        name: impl Into<String>,
        field_type: PatternAttributeType<R>,
    ) -> OptionalStructFieldBuilder<R> {
        OptionalStructFieldBuilder {
            field: Self::with_input_mode(name, field_type, InputMode::Optional),
        }
    }

    pub fn required(
        name: impl Into<String>,
        field_type: PatternAttributeType<R>,
    ) -> RequiredStructFieldBuilder<R> {
        RequiredStructFieldBuilder {
            field: Self::with_input_mode(name, field_type, InputMode::Required),
        }
    }

    pub fn provider_populated(
        name: impl Into<String>,
        field_type: PatternAttributeType<R>,
    ) -> ProviderPopulatedStructFieldBuilder<R> {
        ProviderPopulatedStructFieldBuilder {
            field: Self::with_input_mode(name, field_type, InputMode::ProviderPopulated),
        }
    }

    pub fn parts(&self) -> StructFieldParts<'_, R> {
        StructFieldParts {
            name: &self.name,
            field_type: &self.field_type,
            declared_input_mode: self.declared_input_mode,
            description: self.description.as_deref(),
            provider_name: self.provider_name.as_deref(),
            block_name: self.block_name.as_deref(),
            deferred_populate: self.deferred_populate,
            write_only: self.write_only,
            create_only: self.create_only,
            identity_mode: self.identity_mode,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn field_type(&self) -> &PatternAttributeType<R> {
        &self.field_type
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn provider_name(&self) -> Option<&str> {
        self.provider_name.as_deref()
    }
}

/// An internal cursor describing inherited field mode and secret sensitivity.
/// Keeping ancestry in a type forces every schema/value walker to choose a
/// concrete reference path before consulting field mode or block aliases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FieldAncestry {
    provider_populated: bool,
    in_secret: bool,
}

impl FieldAncestry {
    pub(crate) const WRITABLE: Self = Self {
        provider_populated: false,
        in_secret: false,
    };
    pub(crate) const PROVIDER_POPULATED: Self = Self {
        provider_populated: true,
        in_secret: false,
    };

    pub(crate) fn from_input_mode(mode: InputMode) -> Self {
        if mode.is_provider_populated() {
            Self::PROVIDER_POPULATED
        } else {
            Self::WRITABLE
        }
    }

    pub(crate) fn effective_input_mode(self, field: &CompiledStructField) -> InputMode {
        if self.provider_populated {
            InputMode::ProviderPopulated
        } else {
            field.declared_input_mode
        }
    }

    pub(crate) fn block_name(self, field: &CompiledStructField) -> Option<&str> {
        (!self.effective_input_mode(field).is_provider_populated())
            .then_some(field.block_name.as_deref())
            .flatten()
    }

    pub(crate) fn descend(self, field: &CompiledStructField) -> Self {
        Self {
            in_secret: self.in_secret,
            ..Self::from_input_mode(self.effective_input_mode(field))
        }
    }

    fn inside_secret(self) -> Self {
        Self {
            in_secret: true,
            ..self
        }
    }
}

macro_rules! impl_user_input_struct_field_builder {
    ($builder:ident) => {
        impl<R: PatternForm> $builder<R> {
            pub fn write_only(mut self) -> Self {
                self.field.write_only = true;
                self
            }

            pub fn with_description(mut self, description: impl Into<String>) -> Self {
                self.field.description = Some(DiagnosticText::new(description));
                self
            }

            pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
                self.field.provider_name = Some(name.into());
                self
            }

            pub fn with_block_name(mut self, name: impl Into<String>) -> Self {
                self.field.block_name = Some(name.into());
                self
            }

            /// Mark this field as populated asynchronously on output paths.
            /// Final schema validation rejects the field if any reachable path
            /// leaves it as effective user input.
            pub fn deferred_populate(mut self) -> Self {
                self.field.deferred_populate = true;
                self
            }

            pub fn build(self) -> PatternStructField<R> {
                self.field
            }
        }
    };
}

impl_user_input_struct_field_builder!(OptionalStructFieldBuilder);
impl_user_input_struct_field_builder!(RequiredStructFieldBuilder);
impl_user_input_struct_field_builder!(CreateOnlyOptionalStructFieldBuilder);
impl_user_input_struct_field_builder!(CreateOnlyRequiredStructFieldBuilder);

impl<R: PatternForm> OptionalStructFieldBuilder<R> {
    pub fn create_only(mut self) -> CreateOnlyOptionalStructFieldBuilder<R> {
        self.field.create_only = true;
        CreateOnlyOptionalStructFieldBuilder { field: self.field }
    }
}

impl<R: PatternForm> RequiredStructFieldBuilder<R> {
    pub fn create_only(mut self) -> CreateOnlyRequiredStructFieldBuilder<R> {
        self.field.create_only = true;
        CreateOnlyRequiredStructFieldBuilder { field: self.field }
    }
}

macro_rules! impl_identity_struct_field_builder {
    ($builder:ident) => {
        impl<R: PatternForm> $builder<R> {
            pub fn identity(mut self) -> Self {
                self.field.identity_mode = IdentityMode::Required;
                self
            }
        }
    };
}

impl_identity_struct_field_builder!(CreateOnlyOptionalStructFieldBuilder);
impl_identity_struct_field_builder!(CreateOnlyRequiredStructFieldBuilder);

impl<R: PatternForm> CreateOnlyOptionalStructFieldBuilder<R> {
    pub fn identity_when_present(mut self) -> Self {
        self.field.identity_mode = IdentityMode::WhenPresent;
        self
    }
}

impl<R: PatternForm> ProviderPopulatedStructFieldBuilder<R> {
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.field.description = Some(DiagnosticText::new(description));
        self
    }

    pub fn deferred_populate(mut self) -> Self {
        self.field.deferred_populate = true;
        self
    }

    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.field.provider_name = Some(name.into());
        self
    }

    /// Preserve a declared authoring block name. It is inert below a
    /// provider-populated ancestor and rejected by final validation when this
    /// field itself is the first provider-populated node on a path.
    pub fn with_block_name(mut self, name: impl Into<String>) -> Self {
        self.field.block_name = Some(name.into());
        self
    }

    pub fn build(self) -> PatternStructField<R> {
        self.field
    }
}

/// One typed step from a top-level attribute to a nested write-only field.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum LeafPathSegment {
    StructField(String),
    ListIndex(usize),
    // Keep string metadata alongside the key's runtime and serde spelling.
    // Diagnostic callers choose the visibility of the path.
    MapKey(crate::resource::ValueString),
}

/// Location of one write-only field inside a top-level attribute value.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct LeafPath(Vec<LeafPathSegment>, #[serde(skip)] LeafPathRendering);

#[derive(Debug, Clone, Copy, Default)]
enum LeafPathRendering {
    #[default]
    Literal,
    Redacted,
}

impl fmt::Debug for LeafPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("LeafPath").field(&self.0).finish()
    }
}

// Diagnostic protection never changes the canonical identity or wire shape.
impl PartialEq for LeafPath {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for LeafPath {}
impl PartialOrd for LeafPath {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for LeafPath {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}
impl std::hash::Hash for LeafPath {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl LeafPath {
    pub fn from_segments(segments: impl IntoIterator<Item = LeafPathSegment>) -> Self {
        Self(segments.into_iter().collect(), LeafPathRendering::Literal)
    }

    /// Borrow the typed steps from the containing attribute to this leaf.
    pub fn segments(&self) -> &[LeafPathSegment] {
        &self.0
    }
}

impl fmt::Display for LeafPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, segment) in self.0.iter().enumerate() {
            match segment {
                LeafPathSegment::StructField(name) => match self.1 {
                    LeafPathRendering::Literal => write_path_field(f, name, index > 0)?,
                    LeafPathRendering::Redacted => {
                        if index > 0 {
                            f.write_str(".")?;
                        }
                        f.write_str(SECRET_VALUE_MASK)?;
                    }
                },
                LeafPathSegment::ListIndex(index) => write!(f, "[{index}]")?,
                LeafPathSegment::MapKey(key) => write!(f, "[{key:?}]")?,
            }
        }
        Ok(())
    }
}

/// One schema-level step in a resource identity path.
///
/// The top-level attribute is distinct from nested struct fields so callers
/// never have to parse a dotted string to read an identity value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdentityPathSegment {
    Attribute(String),
    StructField(String),
}

/// A validated, singular path to one schema-declared identity value.
///
/// Paths can cross only top-level attributes and structs. Lists, maps, and
/// unions do not identify one value, so schema admission rejects identity
/// declarations below those shapes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdentityPath(Vec<IdentityPathSegment>);

impl IdentityPath {
    pub(crate) fn attribute(name: impl Into<String>) -> Self {
        Self(vec![IdentityPathSegment::Attribute(name.into())])
    }

    fn with_struct_field(&self, name: impl Into<String>) -> Self {
        let mut path = self.clone();
        path.0.push(IdentityPathSegment::StructField(name.into()));
        path
    }

    pub fn segments(&self) -> &[IdentityPathSegment] {
        &self.0
    }

    pub fn attribute_name(&self) -> &str {
        match self.0.first() {
            Some(IdentityPathSegment::Attribute(name)) => name,
            Some(IdentityPathSegment::StructField(_)) | None => {
                unreachable!("validated identity paths start with an attribute")
            }
        }
    }

    pub fn struct_fields(&self) -> impl Iterator<Item = &str> {
        self.0.iter().skip(1).map(|segment| match segment {
            IdentityPathSegment::StructField(name) => name.as_str(),
            IdentityPathSegment::Attribute(_) => {
                unreachable!("validated identity paths contain one leading attribute")
            }
        })
    }
}

impl fmt::Display for IdentityPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, segment) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(".")?;
            }
            match segment {
                IdentityPathSegment::Attribute(name) | IdentityPathSegment::StructField(name) => {
                    formatter.write_str(name)?
                }
            }
        }
        Ok(())
    }
}

/// Attribute type — opaque public type wrapping an internal
/// [`AttrTypeKind`] enum. External code constructs values via the
/// `pub` constructors (`AttrTypeKind::string()`, `::list(...)`,
/// `::ref_(...)`, etc.) and inspects via [`AttrTypeKind::shape`] (or,
/// in-crate, [`AttrTypeKind::kind`]).
///
/// The inner enum is `pub(crate)`, so callers outside `carina-core`
/// cannot pattern-match a raw `&AttributeType` against the
/// [`AttrTypeKind::Ref`] variant — the carina#3349 bug class
/// (silent `Ref` drop in a wildcard arm of an external `match`) is
/// structurally impossible at the type level.
#[derive(Clone)]
pub struct PatternAttributeType<R: PatternForm = Draft> {
    pub(crate) kind: AttrTypeKind<R>,
}

/// Provider-facing draft type. Schema admission compiles all of its patterns.
///
/// The `kind` field is private; use constructors and shape views instead.
///
/// ```compile_fail,E0616
/// fn peek(_: &carina_core::schema::AttributeType) {
///     // Check field visibility independently of the private enum type.
///     let _ = std::mem::offset_of!(carina_core::schema::AttributeType, kind);
/// }
/// ```
///
/// Drafts cannot enter a value-validation API:
///
/// ```compile_fail,E0308
/// use carina_core::resource::EnumValueResolver;
/// use carina_core::schema::{AttributeType, ResourceSchema, TypeIdentity};
/// let draft = AttributeType::enum_(
///     TypeIdentity::bare("Mode"), Some(vec!["x".into()]), vec![], None, None,
/// );
/// let schema = ResourceSchema::new("test.Draft");
/// let resolved = schema.resolve_of(&draft).as_attr();
/// let _ = EnumValueResolver::new(resolved).resolve_state_text("x");
/// ```
///
/// Admit the declaration before resolving enum values:
///
/// ```
/// use carina_core::resource::EnumValueResolver;
/// use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, TypeIdentity};
/// let draft = AttributeType::enum_(
///     TypeIdentity::bare("Mode"), Some(vec!["x".into()]), vec![], None, None,
/// );
/// let admitted = ResourceSchema::new("test.Admitted")
///     .attribute(AttributeSchema::optional("mode", draft).build())
///     .validate()
///     .unwrap();
/// let schema = admitted.as_schema();
/// let resolved = schema.resolve_of(schema.attributes()["mode"].attr_type()).as_attr();
/// let value = EnumValueResolver::new(resolved).resolve_state_text("x").unwrap();
/// assert_eq!(value.api_value(), "x");
/// ```
pub type AttributeType = PatternAttributeType<Draft>;
// Keeps the compile_fail doctest above honest: stable rustdoc does not check its error code, so renaming this field must break here and force the doctest to be updated.
const _: usize = std::mem::offset_of!(PatternAttributeType<Draft>, kind);

/// Provider-facing draft struct field.
///
/// Fields are private; build through the builders and read through `parts()`.
///
/// ```compile_fail,E0616
/// fn peek(x: &carina_core::schema::StructField) {
///     let _ = &x.name;
/// }
/// ```
pub type StructField = PatternStructField<Draft>;
// Keeps the compile_fail doctest above honest: stable rustdoc does not check its error code, so renaming this field must break here and force the doctest to be updated.
const _: usize = std::mem::offset_of!(PatternStructField<Draft>, name);

/// Provider-facing draft attribute schema.
///
/// Fields are private; build through the builders and read through `parts()`.
///
/// ```compile_fail,E0616
/// fn peek(x: &carina_core::schema::AttributeSchema) {
///     let _ = &x.name;
/// }
/// ```
pub type AttributeSchema = PatternAttributeSchema<Draft>;
// Keeps the compile_fail doctest above honest: stable rustdoc does not check its error code, so renaming this field must break here and force the doctest to be updated.
const _: usize = std::mem::offset_of!(PatternAttributeSchema<Draft>, name);

/// Provider-facing draft resource schema.
///
/// Fields are private; build through the builders and read through `parts()`.
///
/// ```compile_fail,E0616
/// fn peek(x: &carina_core::schema::ResourceSchema) {
///     let _ = &x.resource_type;
/// }
/// ```
pub type ResourceSchema = PatternResourceSchema<Draft>;
// Keeps the compile_fail doctest above honest: stable rustdoc does not check its error code, so renaming this field must break here and force the doctest to be updated.
const _: usize = std::mem::offset_of!(PatternResourceSchema<Draft>, resource_type);

/// An attribute type whose string patterns are compiled regexes.
pub type CompiledAttributeType = PatternAttributeType<Compiled>;
pub type CompiledStructField = PatternStructField<Compiled>;
pub type CompiledAttributeSchema = PatternAttributeSchema<Compiled>;
pub type CompiledResourceSchema = PatternResourceSchema<Compiled>;

/// An [`AttributeType`] paired with the named definitions that give its
/// [`AttrTypeKind::Ref`] nodes meaning.
///
/// Assignability compares types from two independently-owned resource schemas.
/// Carrying each definition map inside this wrapper prevents the source and
/// sink maps from being exchanged as indistinguishable positional arguments.
///
/// Assignment requires a catalog and a sink authority bound into the sink:
///
/// ```compile_fail,E0308
/// use carina_core::schema::{AttributeType, TypeInSchema};
/// let source = AttributeType::string();
/// let sink = AttributeType::string();
/// let _ = TypeInSchema::schemaless(&source)
///     .assignment_to(TypeInSchema::schemaless(&sink));
/// ```
#[derive(Clone, Copy)]
pub struct TypeInSchema<'a, R: PatternForm = Draft> {
    attr: &'a PatternAttributeType<R>,
    defs: &'a BTreeMap<String, PatternAttributeType<R>>,
}

/// Internal variant enum carried by [`AttributeType`]. `pub(crate)` so
/// it is visible to every file inside `carina-core` (validation, value
/// canonicalization, differ, detail rows, etc.) but hidden from
/// downstream crates. External code uses [`AttrTypeKind::shape`] (the
/// `Ref`-peeled view) or the constructor methods on [`AttributeType`].
#[derive(Clone)]
pub(crate) enum AttrTypeKind<R: PatternForm = Draft> {
    /// Boundary-only nominal evidence; its private payload is constructed only
    /// by provider type resolution when the schema catalog is not loaded.
    /// Directional identity checks remain decidable; scalar-dependent checks
    /// explicitly defer with `ProvidersNotLoaded`.
    UnloadedSchemaType(crate::parser::UnloadedSchemaType),
    /// A string-valued reference resolved only for comparison by its schema owner.
    Reference {
        identity: TypeIdentity,
        pattern: Option<R::Pattern>,
        length: Option<(Option<u64>, Option<u64>)>,
    },
    /// String
    String {
        identity_layer: StringIdentityLayer<R>,
        member_layer: StringMemberConstraints<R>,
    },
    /// A resource handle used only by the schema-level boundary relation.
    ///
    /// This is a structural capability, not a provider value. It is
    /// assignable only to the same resource-handle type and cannot validate a
    /// concrete scalar.
    ResourceHandle {
        provider: String,
        resource_type: String,
    },
    /// A closed set of string literals lifted from a module-boundary type.
    /// Kept distinct from plain String so a ResourceHandle cannot satisfy a
    /// closed literal sink merely because handles are currently string-backed.
    StringLiteralSet { values: Vec<String> },
    /// Integer
    Int {
        identity_layer: IntIdentityLayer,
        member_layer: IntMemberConstraints,
    },
    /// Floating-point number
    Float {
        binding: RefinementBinding,
        range: Option<(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
    },
    /// Boolean
    Bool,
    /// Time duration. Values use the `<integer><unit>` literal
    /// (`75min`, `1h`, `30s`); internally a `std::time::Duration`.
    /// Serialised as integer seconds at every value-tree boundary.
    Duration,
    /// Namespaced enum with DSL shorthand support.
    Enum {
        /// Structured identity. Mandatory so every enum has a stable
        /// namespace/type name for validation, lifting, and diagnostics.
        identity: TypeIdentity,
        /// Underlying value shape carried by provider protocol enum
        /// declarations. Most enum values are strings, but preserving
        /// the base keeps the WASM wire form's type evidence available
        /// after conversion into the unified core enum.
        base: Box<PatternAttributeType<R>>,
        /// Closed API values when the provider can enumerate them.
        /// `None` keeps host-side validator semantics for dynamic enum
        /// spaces such as regions and availability zones.
        values: Option<Vec<String>>,
        /// API → DSL spelling aliases for closed enums.
        dsl_aliases: Vec<(String, String)>,
        validate: Option<CustomValidator>,
        /// Optional API → DSL transform for dynamic enum spaces.
        to_dsl: Option<DslTransform>,
    },
    /// List
    /// `ordered`: if true, element order matters (sequential comparison);
    /// if false, order is ignored (multiset comparison).
    /// Defaults to true (matching CloudFormation's insertionOrder default).
    List {
        element_type: Box<PatternAttributeType<R>>,
        ordered: bool,
        constraints: ListConstraints,
    },
    /// Map with typed keys and values.
    /// `key`: type constraint for map keys (e.g., `String` for unconstrained,
    /// `Enum` for condition operators).
    /// `value`: type of map values.
    Map {
        key: Box<PatternAttributeType<R>>,
        value: Box<PatternAttributeType<R>>,
        constraints: MapConstraints,
    },
    /// Struct (named object with typed fields)
    Struct {
        name: String,
        fields: IndexedStructFields<R>,
        field_groups: Vec<FieldGroup>,
        input_rules: Vec<InputRule<R>>,
    },
    /// Union of multiple types (value is valid if it matches any member)
    Union(UnionMemberTypes<R>),
    /// Named reference into the enclosing resource or rootless definition map.
    ///
    /// Used to express cyclic struct definitions
    /// (e.g. `Statement -> AndStatement -> List<Statement>` in
    /// `AWS::WAFv2::WebACL`) without recursing at codegen time.
    /// Resolved lazily by [`EffectiveType::validate`] or
    /// [`RootlessType::validate`] at the point of use.
    ///
    /// Callers validating a resource path must use an [`EffectiveType`];
    /// genuinely rootless callers obtain this view from a pathless owner such
    /// as [`ValidatedConfigSchema::rootless_type`].
    Ref(String),
}

/// A view over an [`AttributeType`] with **every top-level `Ref` peeled**.
///
/// Returned by [`AttrTypeKind::shape`]. The enum intentionally omits a
/// `Ref` variant, so a `match shape { ... }` with a wildcard arm is
/// type-system-safe — there is no path that lets a `Ref` reach the
/// match. This is the carina#3349 invariant lifted into the type system:
/// every walk-site that previously matched on a raw `&AttributeType` and
/// could silently drop `Ref` in a wildcard arm now matches on a
/// `Shape<'a>` instead, and the bug class is structurally impossible.
///
/// All variants carry borrowed data, so constructing a `Shape` is a
/// cheap reborrow plus a `Ref` chain walk; the lifetime is tied to the
/// `AttributeType` plus the `defs` map passed to `shape`.
///
/// Mirrors [`AttributeType`] variant-for-variant except for `Ref`. New
/// `AttributeType` variants must be added here as well; the
/// `AttrTypeKind::shape` match is non-exhaustive against the source
/// enum and the compiler will surface the omission.
#[derive(Clone, Copy)]
pub enum Shape<'a, R: PatternForm = Draft> {
    /// Nominal evidence whose scalar kind requires provider schemas.
    UnloadedSchemaType(&'a crate::parser::UnloadedSchemaType),
    /// String-valued reference with mandatory resolver identity.
    Reference {
        identity: &'a TypeIdentity,
        pattern: Option<&'a PatternSpec>,
        length: Option<(Option<u64>, Option<u64>)>,
    },
    /// String — see [`AttrTypeKind::String { .. }`].
    String {
        identity_layer: StringIdentityParts<'a>,
        member_layer: StringMemberParts<'a>,
    },
    /// Integer — see [`AttrTypeKind::Int { .. }`].
    Int {
        identity_layer: IntIdentityParts<'a>,
        member_layer: IntMemberParts,
    },
    /// Floating-point — see [`AttrTypeKind::Float { .. }`].
    Float {
        identity: Option<&'a TypeIdentity>,
        range: Option<(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
        validate: Option<&'a CustomValidator>,
    },
    /// Boolean — see [`AttrTypeKind::Bool`].
    Bool,
    /// Time duration — see [`AttrTypeKind::Duration`].
    Duration,
    /// Namespaced enum — see [`AttrTypeKind::Enum`].
    Enum {
        identity: &'a TypeIdentity,
        base: &'a PatternAttributeType<R>,
        values: Option<&'a [String]>,
        dsl_aliases: &'a [(String, String)],
        validate: Option<&'a CustomValidator>,
        to_dsl: Option<&'a DslTransform>,
    },
    /// List with element type and ordering — see [`AttrTypeKind::List`].
    List {
        element_type: &'a PatternAttributeType<R>,
        ordered: bool,
        constraints: ListConstraints,
    },
    /// Map with typed key/value — see [`AttrTypeKind::Map`].
    Map {
        key: &'a PatternAttributeType<R>,
        value: &'a PatternAttributeType<R>,
        constraints: MapConstraints,
    },
    /// Named struct — see [`AttrTypeKind::Struct`].
    Struct { name: &'a str },
    /// Union of types — see [`AttrTypeKind::Union`].
    Union,
    // Intentionally NO Ref variant — see type-level docs.
}

/// Explicit traversal budget for public schema accessors that expose
/// nested struct fields or union members.
///
/// The public [`Shape`] view classifies `Struct` and `Union` without
/// handing out iterable branch lists. Callers outside `carina-core` that
/// genuinely need to walk those branches must carry this budget, making
/// an unbounded schema graph DFS unrepresentable by the accessor
/// signatures.
#[derive(Debug, Clone)]
pub struct ShapeWalkBudget {
    remaining: usize,
}

impl ShapeWalkBudget {
    pub fn new(max_steps: usize) -> Self {
        Self {
            remaining: max_steps,
        }
    }

    pub(crate) fn take(&mut self) -> bool {
        if self.is_exhausted() {
            return false;
        }
        self.remaining -= 1;
        true
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        self.remaining == 0
    }
}

impl<R: PatternForm> fmt::Debug for Shape<'_, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Shape::UnloadedSchemaType(unloaded) => f
                .debug_tuple("Shape::UnloadedSchemaType")
                .field(unloaded)
                .finish(),
            Shape::Reference {
                identity,
                pattern,
                length,
            } => f
                .debug_struct("Shape::Reference")
                .field("identity", identity)
                .field("pattern", pattern)
                .field("length", length)
                .finish(),
            Shape::String {
                identity_layer:
                    StringIdentityParts {
                        identity,
                        pattern,
                        length,
                        ..
                    },
                member_layer,
            } => f
                .debug_struct("Shape::String { .. }")
                .field("identity", identity)
                .field("pattern", pattern)
                .field("length", length)
                .field("member_layer", &member_layer)
                .finish_non_exhaustive(),
            Shape::Int {
                identity_layer:
                    IntIdentityParts {
                        identity, range, ..
                    },
                member_layer,
            } => f
                .debug_struct("Shape::Int { .. }")
                .field("identity", identity)
                .field("range", range)
                .field("member_layer", &member_layer)
                .finish_non_exhaustive(),
            Shape::Float {
                identity,
                range,
                validate: _,
            } => f
                .debug_struct("Shape::Float { .. }")
                .field("identity", identity)
                .field("range", range)
                .finish_non_exhaustive(),
            Shape::Bool => f.write_str("Shape::Bool"),
            Shape::Duration => f.write_str("Shape::Duration"),
            Shape::Enum {
                identity,
                base,
                values,
                dsl_aliases,
                validate: _,
                to_dsl: _,
            } => f
                .debug_struct("Shape::Enum")
                .field("identity", identity)
                .field("base", base)
                .field("values", values)
                .field("dsl_aliases", dsl_aliases)
                .finish_non_exhaustive(),
            Shape::List {
                element_type,
                ordered,
                constraints,
            } => f
                .debug_struct("Shape::List")
                .field("element_type", element_type)
                .field("ordered", ordered)
                .field("constraints", constraints)
                .finish_non_exhaustive(),
            Shape::Map {
                key,
                value,
                constraints,
            } => f
                .debug_struct("Shape::Map")
                .field("key", key)
                .field("value", value)
                .field("constraints", constraints)
                .finish(),
            Shape::Struct { name } => f.debug_struct("Shape::Struct").field("name", name).finish(),
            Shape::Union => f.debug_tuple("Shape::Union").finish(),
        }
    }
}

/// A `Ref`-preserving projection of [`AttributeType`] for callers that
/// must round-trip the type *across a boundary* without resolving
/// `Ref` against `defs` (typically: WIT/JSON serializers in WASM
/// plugin guests that emit a [`crate::schema`] schema to the host
/// alongside a `defs` map of its own).
///
/// [`Shape`] is the right view for **walk-sites** (differ, detail_rows,
/// LSP, validation): it resolves `Ref` against the enclosing
/// the enclosing definition map and is structurally guaranteed not to carry
/// `Ref`. [`RawShape`] is the right view for **transport-sites**: the
/// caller is not consuming the schema's meaning, only relaying its
/// structural form, and resolving `Ref` would either (a) infinite-loop
/// on cyclic schemas like WAFv2 `WebACL.Statement`, or (b) flatten the
/// `defs` map into the root and lose the cyclic structure the receiver
/// needs to re-build.
///
/// Mirrors [`Shape`] variant-for-variant **plus** a [`RawShape::Ref`]
/// variant. New `AttributeType` variants must be added to both
/// projections; the `AttrTypeKind::raw_shape` match is non-exhaustive
/// against the source enum and the compiler will surface the omission.
#[derive(Clone, Copy)]
pub enum RawShape<'a, R: PatternForm = Draft> {
    /// Boundary-only nominal evidence without a loaded scalar declaration.
    UnloadedSchemaType(&'a crate::parser::UnloadedSchemaType),
    /// String-valued reference with mandatory resolver identity.
    Reference {
        identity: &'a TypeIdentity,
        pattern: Option<&'a PatternSpec>,
        length: Option<(Option<u64>, Option<u64>)>,
    },
    /// String — see [`AttrTypeKind::String { .. }`].
    String {
        identity_layer: StringIdentityParts<'a>,
        member_layer: StringMemberParts<'a>,
    },
    /// Integer — see [`AttrTypeKind::Int { .. }`].
    Int {
        identity_layer: IntIdentityParts<'a>,
        member_layer: IntMemberParts,
    },
    /// Floating-point — see [`AttrTypeKind::Float { .. }`].
    Float {
        identity: Option<&'a TypeIdentity>,
        range: Option<(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
        validate: Option<&'a CustomValidator>,
    },
    /// Boolean — see [`AttrTypeKind::Bool`].
    Bool,
    /// Time duration — see [`AttrTypeKind::Duration`].
    Duration,
    /// Namespaced enum — see [`AttrTypeKind::Enum`].
    Enum {
        identity: &'a TypeIdentity,
        base: &'a PatternAttributeType<R>,
        values: Option<&'a [String]>,
        dsl_aliases: &'a [(String, String)],
        validate: Option<&'a CustomValidator>,
        to_dsl: Option<&'a DslTransform>,
    },
    /// List with element type and ordering — see [`AttrTypeKind::List`].
    List {
        element_type: &'a PatternAttributeType<R>,
        ordered: bool,
        constraints: ListConstraints,
    },
    /// Map with typed key/value — see [`AttrTypeKind::Map`].
    Map {
        key: &'a PatternAttributeType<R>,
        value: &'a PatternAttributeType<R>,
        constraints: MapConstraints,
    },
    /// Named struct — see [`AttrTypeKind::Struct`].
    Struct {
        name: &'a str,
        fields: &'a IndexedStructFields<R>,
        field_groups: &'a [FieldGroup],
        input_rules: &'a [InputRule<R>],
    },
    /// Union of types — see [`AttrTypeKind::Union`].
    Union(&'a [PatternAttributeType<R>]),
    /// Named reference into the enclosing schema's definition map.
    /// Carries the name; the receiver re-emits an `AttributeType::ref_(name)`
    /// and looks up the definition in its own copy of `defs`.
    Ref(&'a str),
}

impl<R: PatternForm> fmt::Debug for RawShape<'_, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RawShape::UnloadedSchemaType(unloaded) => f
                .debug_tuple("RawShape::UnloadedSchemaType")
                .field(unloaded)
                .finish(),
            RawShape::Reference {
                identity,
                pattern,
                length,
            } => f
                .debug_struct("RawShape::Reference")
                .field("identity", identity)
                .field("pattern", pattern)
                .field("length", length)
                .finish(),
            RawShape::String {
                identity_layer:
                    StringIdentityParts {
                        identity,
                        pattern,
                        length,
                        ..
                    },
                member_layer,
            } => f
                .debug_struct("RawShape::String { .. }")
                .field("identity", identity)
                .field("pattern", pattern)
                .field("length", length)
                .field("member_layer", &member_layer)
                .finish_non_exhaustive(),
            RawShape::Int {
                identity_layer:
                    IntIdentityParts {
                        identity, range, ..
                    },
                member_layer,
            } => f
                .debug_struct("RawShape::Int { .. }")
                .field("identity", identity)
                .field("range", range)
                .field("member_layer", &member_layer)
                .finish_non_exhaustive(),
            RawShape::Float {
                identity,
                range,
                validate: _,
            } => f
                .debug_struct("RawShape::Float { .. }")
                .field("identity", identity)
                .field("range", range)
                .finish_non_exhaustive(),
            RawShape::Bool => f.write_str("RawShape::Bool"),
            RawShape::Duration => f.write_str("RawShape::Duration"),
            RawShape::Enum {
                identity,
                base,
                values,
                dsl_aliases,
                validate: _,
                to_dsl: _,
            } => f
                .debug_struct("RawShape::Enum")
                .field("identity", identity)
                .field("base", base)
                .field("values", values)
                .field("dsl_aliases", dsl_aliases)
                .finish_non_exhaustive(),
            RawShape::List {
                element_type,
                ordered,
                constraints,
            } => f
                .debug_struct("RawShape::List")
                .field("element_type", element_type)
                .field("ordered", ordered)
                .field("constraints", constraints)
                .finish_non_exhaustive(),
            RawShape::Map {
                key,
                value,
                constraints,
            } => f
                .debug_struct("RawShape::Map")
                .field("key", key)
                .field("value", value)
                .field("constraints", constraints)
                .finish(),
            RawShape::Struct {
                name,
                fields,
                field_groups,
                input_rules,
            } => f
                .debug_struct("RawShape::Struct")
                .field("name", name)
                .field("fields", fields)
                .field("field_groups", field_groups)
                .field("input_rules", input_rules)
                .finish(),
            RawShape::Union(members) => f.debug_tuple("RawShape::Union").field(members).finish(),
            RawShape::Ref(name) => f.debug_tuple("RawShape::Ref").field(name).finish(),
        }
    }
}

/// Internal rootless-schema walker. Path-derived resource types enter value
/// walkers through [`EffectiveType`] instead.
#[derive(Debug, Clone)]
pub(crate) struct Schema {
    /// The root attribute type. May be a `Ref` into `defs`, or any
    /// other shape (`Struct`, `List`, primitive, ...).
    pub(crate) root: PatternAttributeType<Compiled>,
    /// Named definitions reachable via [`AttrTypeKind::Ref`].
    pub(crate) defs: std::collections::BTreeMap<String, PatternAttributeType<Compiled>>,
}

/// A genuinely rootless type owned by a validated pathless schema source.
///
/// This is the public entry point for values that do not originate at a
/// resource-schema path, such as backend configuration and standalone type
/// diagnostics. Resource attributes and nested fields must instead be
/// validated through [`EffectiveAttribute`] or [`EffectiveType`], which carry
/// provider-populated ancestry.
///
/// A path-derived cursor cannot be passed back through this API:
///
/// ```compile_fail
/// use carina_core::schema::{
///     AttributeSchema, AttributeType, ResourceSchema, RootlessType,
/// };
///
/// let schema = ResourceSchema::new("test.Widget")
///     .attribute(
///         AttributeSchema::provider_populated("output", AttributeType::string()).build(),
///     )
///     .validate()
///     .unwrap();
/// let path_type = schema.effective_attribute("output").unwrap().value_type();
/// let raw_type = path_type.as_type().clone();
/// let _ = RootlessType::new(raw_type);
/// ```
///
/// Supplying the resource definitions explicitly cannot reopen the same hole:
///
/// ```compile_fail
/// use carina_core::schema::{
///     AttributeSchema, AttributeType, ResourceSchema, RootlessType,
/// };
///
/// let schema = ResourceSchema::new("test.Widget")
///     .attribute(
///         AttributeSchema::provider_populated("output", AttributeType::string()).build(),
///     )
///     .validate()
///     .unwrap();
/// let path_type = schema.effective_attribute("output").unwrap().value_type();
/// let raw_type = path_type.as_type().clone();
/// let defs = schema.as_schema().defs().clone();
/// let _ = RootlessType::with_defs(raw_type, defs);
/// ```
#[derive(Debug, Clone)]
pub struct RootlessType {
    schema: Schema,
}

impl RootlessType {
    pub(crate) fn effective_type(&self) -> EffectiveType<'_> {
        EffectiveType::for_value_walk(&self.schema.root, &self.schema.defs)
    }

    #[cfg(test)]
    pub(crate) fn new(root: CompiledAttributeType) -> Self {
        Self::with_defs(root, BTreeMap::new())
    }

    #[cfg(test)]
    pub(crate) fn with_defs(
        root: CompiledAttributeType,
        defs: BTreeMap<String, CompiledAttributeType>,
    ) -> Self {
        Self {
            schema: Schema { root, defs },
        }
    }

    fn from_validated_config_type(root: PatternAttributeType<Compiled>) -> Self {
        Self {
            schema: Schema {
                root,
                defs: BTreeMap::new(),
            },
        }
    }

    pub fn validate<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Result<(), TypeError> {
        self.schema.validate(value)
    }

    /// Validate a rootless value with the same recursive local/provider walk
    /// used by resource values. Rootless configuration retains only its primary
    /// local error; resource validation also reports sibling provider findings.
    #[cfg(test)]
    pub(crate) fn validate_with_lookup<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
        lookup: CustomTypeLookup<'_>,
    ) -> Result<(), Vec<TypeError>> {
        let knowledge = value
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
            .map_err(|error| vec![knowledge_type_error(error)])?;
        let findings = value_validation::validate_value_with_lookup(
            &self.schema.root,
            &knowledge,
            &self.schema.defs,
            FieldAncestry::WRITABLE,
            lookup,
        );
        let errors = match findings.local_error() {
            Some(error) => vec![error.clone()],
            None => findings.into_errors(),
        };
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors
                .into_iter()
                .map(|error| match error {
                    TypeError::ResourceValidationFailed {
                        message,
                        attribute: _attribute,
                    } => TypeError::ValidationFailed { message },
                    error => error,
                })
                .collect())
        }
    }

    pub fn validate_collect<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Vec<(FieldPath, TypeError)> {
        self.schema.validate_collect(value)
    }

    /// Canonicalize provider or persisted state for this rootless type.
    pub fn canonicalize_state(&self, value: Value) -> CanonicalState {
        self.schema.canonicalize_state(value)
    }

    /// Canonicalize one provider-configuration value without accepting a
    /// resource-path cursor that carries different ancestry.
    pub fn canonicalize_provider_config<P: PlaceholderKind, B: BindingAddress>(
        &self,
        provider_name: &str,
        value: Value<P, B>,
    ) -> Result<Value<P, B>, TypeError> {
        crate::value::canonicalize_provider_config_with_type_and_ancestry(
            provider_name,
            value,
            &self.schema.root,
            &self.schema.defs,
            FieldAncestry::WRITABLE,
        )
    }
}

/// Maximum number of non-consuming `Ref` hops retained on one traversal path.
const MAX_REF_PATH_HOPS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefResolutionFailureKind {
    Missing,
    Cycle,
    HopLimit,
}

#[derive(Debug, Clone, Copy)]
struct RefResolutionFailure<'a> {
    kind: RefResolutionFailureKind,
    name: &'a str,
}

impl RefResolutionFailure<'_> {
    fn into_validation_error(self) -> TypeError {
        let message = match self.kind {
            RefResolutionFailureKind::Missing => format!(
                "schema reference `{}` is not defined in the enclosing schema",
                self.name
            ),
            RefResolutionFailureKind::Cycle => {
                format!("cyclic schema reference `{}`", self.name)
            }
            RefResolutionFailureKind::HopLimit => format!(
                "schema reference chain exceeded {MAX_REF_PATH_HOPS} hops at `{}`",
                self.name
            ),
        };
        TypeError::ValidationFailed {
            message: message.into(),
        }
    }
}

struct RefPathResolution<'a, R: PatternForm = Draft> {
    attr: &'a PatternAttributeType<R>,
    restore_len: usize,
}

/// Resolve a top-level `Ref` chain while retaining the names reached on the
/// current non-consuming path.
///
/// All Ref walkers share this primitive. Callers deliberately map its three
/// failures differently: schema validation returns a typed error, invariant
/// walkers panic, and Union-member judgement treats them as no-match.
fn resolve_refs_on_path<'a, R: PatternForm>(
    attr: &'a PatternAttributeType<R>,
    defs: &'a BTreeMap<String, PatternAttributeType<R>>,
    visited_refs: &mut Vec<&'a str>,
) -> Result<RefPathResolution<'a, R>, RefResolutionFailure<'a>> {
    let restore_len = visited_refs.len();
    let mut current = attr;
    let mut chain_hops = 0;

    loop {
        let AttrTypeKind::Ref(name) = &current.kind else {
            return Ok(RefPathResolution {
                attr: current,
                restore_len,
            });
        };
        let name = name.as_str();
        let failure_kind = if visited_refs.contains(&name) {
            Some(RefResolutionFailureKind::Cycle)
        } else if chain_hops >= MAX_REF_PATH_HOPS {
            Some(RefResolutionFailureKind::HopLimit)
        } else {
            None
        };
        if let Some(kind) = failure_kind {
            visited_refs.truncate(restore_len);
            return Err(RefResolutionFailure { kind, name });
        }
        let Some(next) = defs.get(name) else {
            visited_refs.truncate(restore_len);
            return Err(RefResolutionFailure {
                kind: RefResolutionFailureKind::Missing,
                name,
            });
        };
        visited_refs.push(name);
        chain_hops += 1;
        current = next;
    }
}

fn panic_for_ref_resolution_failure(failure: RefResolutionFailure<'_>) -> ! {
    match failure.kind {
        RefResolutionFailureKind::Missing => panic!(
            "AttributeType::Ref(\"{}\") not found in schema defs; \
             schema invariant violated (producer must populate \
             ResourceSchema.defs for every Ref it emits)",
            failure.name
        ),
        RefResolutionFailureKind::Cycle => panic!(
            "cyclic AttributeType::Ref(\"{}\") in schema defs; \
             schema invariant violated",
            failure.name
        ),
        RefResolutionFailureKind::HopLimit => panic!(
            "AttributeType::Ref chain exceeded {MAX_REF_PATH_HOPS} hops; \
             pathological self-cycle in defs"
        ),
    }
}

impl Schema {
    /// Construct a `Schema` from `root` with an empty `defs` map. A
    /// `Ref` reached during walking surfaces as a clean
    /// `ValidationFailed` (`schema reference '<name>' is not defined
    /// in the enclosing schema`); callers expecting `Ref` to resolve
    /// must populate `defs`. Typical uses: unit-test fixtures, leaf
    /// validation, provider-config schemas that are known flat.
    #[cfg(test)]
    pub(crate) fn flat(root: PatternAttributeType<Compiled>) -> Self {
        Self {
            root,
            defs: std::collections::BTreeMap::new(),
        }
    }

    /// Look up a named definition. Returns `None` if `name` is not in
    /// `defs`; callers should treat that as a type error.
    #[cfg(test)]
    pub(crate) fn resolve(&self, name: &str) -> Option<&PatternAttributeType<Compiled>> {
        self.defs.get(name)
    }

    /// Resolve `ty` against this schema's definition map.
    #[cfg(test)]
    pub(crate) fn resolve_of<'a>(
        &'a self,
        ty: &'a PatternAttributeType<Compiled>,
    ) -> ResolvedAttrType<'a, Compiled> {
        ty.resolve_refs_with_defs(&self.defs)
    }

    /// Project `ty` onto a [`Shape`] using this schema's definition map.
    #[cfg(test)]
    pub(crate) fn shape_of<'a>(
        &'a self,
        ty: &'a PatternAttributeType<Compiled>,
    ) -> Shape<'a, Compiled> {
        ty.shape_with_defs(&self.defs)
    }

    /// Validate a `Value` against this schema's `root`, resolving
    /// any `Ref` it encounters by looking it up in `defs`.
    pub(crate) fn validate<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Result<(), TypeError> {
        self.validate_attr(&self.root, value)
    }

    /// Canonicalize provider or persisted state against this schema's root.
    pub(crate) fn canonicalize_state(&self, value: Value) -> CanonicalState {
        crate::value::canonicalize_state_with_type_and_ancestry(
            value,
            &self.root,
            &self.defs,
            FieldAncestry::WRITABLE,
        )
    }

    /// Schema-aware path-collecting validator. Equivalent to
    /// [`AttrTypeKind::validate_collect`] but resolves
    /// `AttrTypeKind::Ref` against `defs` at every walk-site, so the
    /// LSP per-keystroke diagnostic pass surfaces real per-field
    /// errors against cyclic CFN-style schemas instead of the
    /// standalone-validator sentinel (carina#3345).
    ///
    /// Returns `(FieldPath, TypeError)` pairs anchored at each
    /// offending location, mirroring the non-Schema-aware variant for
    /// downstream consumers like the LSP range mapper.
    pub(crate) fn validate_collect<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Vec<(FieldPath, TypeError)> {
        let knowledge = match value
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
        {
            Ok(value) => value,
            Err(error) => return vec![(FieldPath::new(), knowledge_type_error(error))],
        };
        value_validation::validate_value_locally(
            &self.root,
            &knowledge,
            &self.defs,
            FieldAncestry::WRITABLE,
            None,
        )
        .local
        .into_iter()
        .map(|finding| (finding.path.clone(), finding.into_error()))
        .collect()
    }

    /// Validate one recursive child against this rootless schema's definitions.
    pub(crate) fn validate_attr<P: PlaceholderKind, B: BindingAddress>(
        &self,
        attr: &PatternAttributeType<Compiled>,
        value: &Value<P, B>,
    ) -> Result<(), TypeError> {
        validate_attr_with_defs(attr, value, &self.defs, FieldAncestry::WRITABLE)
    }
}

fn knowledge_type_error<B: BindingAddress>(
    error: crate::resource::knowledge::KnowledgeError<B>,
) -> TypeError {
    TypeError::from(error)
}
#[cfg(test)]
pub(crate) fn classified_attributes<'v, P: PlaceholderKind, B: BindingAddress>(
    attributes: &'v HashMap<String, Value<P, B>>,
) -> Result<indexmap::IndexMap<String, Classification<'v, P, B>>, Vec<TypeError>> {
    attributes
        .iter()
        .map(|(name, value)| {
            value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .map(|value| (name.clone(), value))
                .map_err(|error| vec![knowledge_type_error(error).with_attribute(name)])
        })
        .collect()
}
pub(crate) fn validate_attr_with_defs<P: PlaceholderKind, B: BindingAddress>(
    attr: &PatternAttributeType<Compiled>,
    value: &Value<P, B>,
    defs: &BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
) -> Result<(), TypeError> {
    let knowledge = value
        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
        .map(|proof| proof.into_classification())
        .map_err(knowledge_type_error)?;
    value_validation::validate_value_locally(attr, &knowledge, defs, ancestry, None)
        .into_local_result()
}

impl<R: PatternForm> fmt::Debug for AttrTypeKind<R> {
    // Forward to AttributeType's Debug to keep one source of truth for
    // formatting. The wrapper is a transparent newtype-style struct,
    // so the rendered output is identical to the historical Debug.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Wrap in a transient AttributeType and dispatch through its
        // Debug impl.
        let wrapped = PatternAttributeType { kind: self.clone() };
        fmt::Debug::fmt(&wrapped, f)
    }
}

impl<R: PatternForm> fmt::Debug for PatternAttributeType<R> {
    // Hand-written so that `Custom.validate` (an `Arc<dyn Fn>`, which does
    // not implement `Debug`) can be rendered as a placeholder. Every other
    // variant matches what `#[derive(Debug)]` would produce.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            AttrTypeKind::UnloadedSchemaType(unloaded) => {
                f.debug_tuple("UnloadedSchemaType").field(unloaded).finish()
            }
            AttrTypeKind::Reference {
                identity,
                pattern,
                length,
            } => f
                .debug_struct("Reference")
                .field("identity", identity)
                .field("pattern", pattern)
                .field("length", length)
                .finish(),
            AttrTypeKind::String {
                identity_layer:
                    StringIdentityLayer {
                        binding,
                        pattern,
                        length,
                        to_dsl,
                    },
                member_layer,
            } => f
                .debug_struct("String")
                .field("identity", &binding.identity())
                .field("pattern", pattern)
                .field("length", length)
                .field("member_layer", &member_layer)
                .field("to_dsl", to_dsl)
                .field("validate", &binding.callback().map(|_| "<closure>"))
                .finish(),
            AttrTypeKind::ResourceHandle {
                provider,
                resource_type,
            } => f
                .debug_struct("ResourceHandle")
                .field("provider", provider)
                .field("resource_type", resource_type)
                .finish(),
            AttrTypeKind::StringLiteralSet { values } => {
                f.debug_tuple("StringLiteralSet").field(values).finish()
            }
            AttrTypeKind::Int {
                identity_layer: IntIdentityLayer { binding, range },
                member_layer,
            } => f
                .debug_struct("Int")
                .field("identity", &binding.identity())
                .field("range", range)
                .field("member_layer", &member_layer)
                .field("validate", &binding.callback().map(|_| "<closure>"))
                .finish(),
            AttrTypeKind::Float { binding, range } => f
                .debug_struct("Float")
                .field("identity", &binding.identity())
                .field("range", range)
                .field("validate", &binding.callback().map(|_| "<closure>"))
                .finish(),
            AttrTypeKind::Bool => f.write_str("Bool"),
            AttrTypeKind::Duration => f.write_str("Duration"),
            AttrTypeKind::Enum {
                identity,
                base,
                values,
                dsl_aliases,
                to_dsl,
                validate: _,
            } => f
                .debug_struct("Enum")
                .field("values", values)
                .field("identity", identity)
                .field("base", base)
                .field("dsl_aliases", dsl_aliases)
                .field("to_dsl", to_dsl)
                .field("validate", &"<closure>")
                .finish(),
            AttrTypeKind::List {
                element_type,
                ordered,
                constraints,
            } => f
                .debug_struct("List")
                .field("element_type", element_type)
                .field("ordered", ordered)
                .field("constraints", constraints)
                .finish(),
            AttrTypeKind::Map {
                key,
                value,
                constraints,
            } => f
                .debug_struct("Map")
                .field("key", key)
                .field("value", value)
                .field("constraints", constraints)
                .finish(),
            AttrTypeKind::Struct {
                name,
                fields,
                field_groups,
                input_rules,
            } => f
                .debug_struct("Struct")
                .field("name", name)
                .field("fields", fields)
                .field("field_groups", field_groups)
                .field("input_rules", input_rules)
                .finish(),
            AttrTypeKind::Union(types) => f.debug_tuple("Union").field(types).finish(),
            AttrTypeKind::Ref(name) => f.debug_tuple("Ref").field(name).finish(),
        }
    }
}

/// One step in a [`FieldPath`]. Either a struct field name or a list
/// index — what the path needs to express to point a downstream tool
/// (e.g. the LSP) at the offending location in the source DSL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldPathStep {
    Field(String),
    Index(usize),
    Redacted(RedactedPathField),
}

/// A diagnostic marker is not an authored field with the marker's spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactedPathField {
    SecretValue,
    MapKey,
}

impl fmt::Display for RedactedPathField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SecretValue => f.write_str(SECRET_VALUE_MASK),
            Self::MapKey => f.write_str("<secret>"),
        }
    }
}

pub(crate) fn is_path_identifier(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Render a literal field, never interpreting its bytes as path separators.
fn write_path_field(out: &mut impl fmt::Write, name: &str, has_parent: bool) -> fmt::Result {
    if is_path_identifier(name) {
        if has_parent {
            out.write_char('.')?;
        }
        out.write_str(name)
    } else {
        write!(out, "[{name:?}]")
    }
}

impl fmt::Display for FieldPathStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FieldPathStep::Field(name) => write_path_field(f, name, false),
            FieldPathStep::Index(i) => write!(f, "[{}]", i),
            FieldPathStep::Redacted(marker) => marker.fmt(f),
        }
    }
}

/// Path from the validated value's root to the location that produced
/// a particular [`TypeError`]. Used by [`AttrTypeKind::validate_collect`]
/// so the LSP can map errors back to source positions without
/// re-running validation itself (#2214).
#[derive(Clone, Default)]
pub struct FieldPath {
    tail: Option<Arc<FieldPathNode>>,
}

struct FieldPathNode {
    parent: Option<Arc<FieldPathNode>>,
    step: FieldPathStep,
    canonical: LeafPathSegment,
    direction: FieldPathDirection,
    len: usize,
    materialized: OnceLock<FieldPathSegments>,
}

#[derive(Clone, Copy)]
enum FieldPathDirection {
    Before,
    After,
}

struct FieldPathSegments {
    steps: Vec<FieldPathStep>,
    canonical: Vec<LeafPathSegment>,
}

/// Published diagnostic metadata has immutable storage, independent of the
/// traversal prefix's lazy rendering cache.
#[derive(Clone)]
pub(crate) struct ConcreteFieldPath {
    steps: Vec<FieldPathStep>,
    canonical: Vec<LeafPathSegment>,
}

impl ConcreteFieldPath {
    pub(crate) fn canonical(&self) -> &[LeafPathSegment] {
        &self.canonical
    }
    pub(crate) fn as_field_path(&self) -> FieldPath {
        self.steps
            .iter()
            .zip(&self.canonical)
            .fold(FieldPath::new(), |path, (step, canonical)| {
                path.pushed(step.clone(), canonical.clone(), FieldPathDirection::After)
            })
    }
}

impl PartialEq for ConcreteFieldPath {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}
impl Eq for ConcreteFieldPath {}

impl fmt::Debug for ConcreteFieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FieldPath")
            .field("steps", &self.steps)
            .field("canonical", &self.canonical)
            .finish()
    }
}

impl Drop for FieldPath {
    fn drop(&mut self) {
        // Release a uniquely owned prefix iteratively, including very deep
        // paths whose other owners have already gone away.
        let mut tail = self.tail.take();
        while let Some(node) = tail {
            let Ok(mut node) = Arc::try_unwrap(node) else {
                break;
            };
            tail = node.parent.take();
        }
    }
}

impl fmt::Debug for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let materialized = self.materialized();
        f.debug_struct("FieldPath")
            .field("steps", &materialized.steps)
            .field("canonical", &materialized.canonical)
            .finish()
    }
}

#[cfg(test)]
thread_local! { static FIELD_PATH_WORK: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) }; }

#[cfg(test)]
fn record_field_path_work(segments: usize) {
    FIELD_PATH_WORK.with(|work| {
        if let Some(count) = work.get() {
            work.set(Some(count + segments));
        }
    });
}

#[cfg(test)]
pub(crate) fn with_field_path_work<R>(operation: impl FnOnce() -> R) -> (R, usize) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FIELD_PATH_WORK.set(None);
        }
    }
    FIELD_PATH_WORK.set(Some(0));
    let _reset = Reset;
    let result = operation();
    (result, FIELD_PATH_WORK.get().unwrap())
}
impl PartialEq for FieldPath {
    fn eq(&self, other: &Self) -> bool {
        self.steps() == other.steps()
    }
}
impl Eq for FieldPath {}

impl FieldPath {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn into_concrete(self) -> ConcreteFieldPath {
        let parts = self.materialized();
        #[cfg(test)]
        record_field_path_work(parts.steps.len() + parts.canonical.len());
        ConcreteFieldPath {
            steps: parts.steps.clone(),
            canonical: parts.canonical.clone(),
        }
    }

    fn pushed(
        &self,
        step: FieldPathStep,
        canonical: LeafPathSegment,
        direction: FieldPathDirection,
    ) -> Self {
        #[cfg(test)]
        record_field_path_work(2);
        Self {
            tail: Some(Arc::new(FieldPathNode {
                parent: self.tail.clone(),
                step,
                canonical,
                direction,
                len: self.tail.as_ref().map_or(1, |node| node.len + 1),
                materialized: OnceLock::new(),
            })),
        }
    }

    fn materialized(&self) -> &FieldPathSegments {
        static EMPTY: FieldPathSegments = FieldPathSegments {
            steps: Vec::new(),
            canonical: Vec::new(),
        };
        let Some(tail) = &self.tail else {
            return &EMPTY;
        };
        tail.materialized.get_or_init(|| {
            let mut before = Vec::new();
            let mut after = Vec::new();
            let mut node = Some(tail.as_ref());
            while let Some(current) = node {
                match current.direction {
                    FieldPathDirection::Before => before.push(current),
                    FieldPathDirection::After => after.push(current),
                }
                node = current.parent.as_deref();
            }
            let mut steps = Vec::with_capacity(tail.len);
            let mut canonical = Vec::with_capacity(tail.len);
            for node in before.into_iter().chain(after.into_iter().rev()) {
                steps.push(node.step.clone());
                canonical.push(node.canonical.clone());
            }
            #[cfg(test)]
            record_field_path_work(tail.len * 2);
            FieldPathSegments { steps, canonical }
        })
    }

    /// Build a path without copying any accumulated prefix.
    pub(crate) fn from_canonical_segments(
        segments: impl IntoIterator<Item = LeafPathSegment>,
    ) -> Self {
        let mut path = Self::new();
        for canonical in segments {
            let step = match &canonical {
                LeafPathSegment::StructField(name) => FieldPathStep::Field(name.clone()),
                LeafPathSegment::ListIndex(index) => FieldPathStep::Index(*index),
                LeafPathSegment::MapKey(key) => {
                    FieldPathStep::Field(key.expose_plaintext().to_owned())
                }
            };
            path = path.pushed(step, canonical, FieldPathDirection::After);
        }
        path
    }

    pub fn steps(&self) -> &[FieldPathStep] {
        &self.materialized().steps
    }

    pub fn is_empty(&self) -> bool {
        self.tail.is_none()
    }

    /// Append a literal struct field while sharing the existing prefix.
    pub fn push_field(&self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.pushed(
            FieldPathStep::Field(name.clone()),
            LeafPathSegment::StructField(name),
            FieldPathDirection::After,
        )
    }

    pub fn push_index(&self, index: usize) -> Self {
        self.pushed(
            FieldPathStep::Index(index),
            LeafPathSegment::ListIndex(index),
            FieldPathDirection::After,
        )
    }

    pub fn canonical(&self) -> LeafPath {
        let canonical = &self.materialized().canonical;
        #[cfg(test)]
        record_field_path_work(canonical.len());
        LeafPath::from_segments(canonical.iter().cloned())
    }

    pub(crate) fn push_map_key(&self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.pushed(
            FieldPathStep::Field(key.clone()),
            LeafPathSegment::MapKey(key.into()),
            FieldPathDirection::After,
        )
    }

    pub(crate) fn push_protected_map_key(&self) -> Self {
        self.pushed(
            FieldPathStep::Redacted(RedactedPathField::MapKey),
            LeafPathSegment::MapKey("<secret>".into()),
            FieldPathDirection::After,
        )
    }

    fn prepend_field(&self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.pushed(
            FieldPathStep::Field(name.clone()),
            LeafPathSegment::StructField(name),
            FieldPathDirection::Before,
        )
    }

    fn prepend_index(&self, index: usize) -> Self {
        self.pushed(
            FieldPathStep::Index(index),
            LeafPathSegment::ListIndex(index),
            FieldPathDirection::Before,
        )
    }
}

impl fmt::Display for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for step in self.steps() {
            match step {
                FieldPathStep::Field(name) => {
                    write_path_field(f, name, !first)?;
                }
                FieldPathStep::Index(i) => write!(f, "[{}]", i)?,
                FieldPathStep::Redacted(marker) => {
                    if !first {
                        f.write_str(".")?;
                    }
                    marker.fmt(f)?;
                }
            }
            first = false;
        }
        Ok(())
    }
}

/// Lift a `Map` key string into the `Value` shape its `key_type`
/// expects. Enum map keys are lifted to `EnumIdentifier` so
/// the strict carina#2986 validator accepts the bare-identifier form
/// users write in source; every other key type lowers to `String`
/// (carina#2996). Top-level key-type Refs are peeled through `defs`;
/// an unresolved Ref stays on the ordinary validation-error path rather
/// than panicking here. Shared by the ancestry-aware fit and diagnostic
/// walkers so map-key validation cannot drift (carina#3347).
pub(crate) fn lift_map_key<P: crate::resource::ValueKind, B: BindingAddress>(
    key_type: &PatternAttributeType<Compiled>,
    key: &str,
    defs: &BTreeMap<String, PatternAttributeType<Compiled>>,
) -> Value<P, B> {
    let mut visited_refs = Vec::new();
    let is_enum = resolve_refs_on_path(key_type, defs, &mut visited_refs)
        .is_ok_and(|resolution| matches!(&resolution.attr.kind, AttrTypeKind::Enum { .. }));
    if is_enum {
        EnumValueResolver::with_defs(key_type, defs)
            .resolve_state_text(key)
            .map(|c| Value::Concrete(ConcreteValue::CanonicalEnum(c)))
            .unwrap_or_else(|_| Value::Concrete(ConcreteValue::enum_identifier(key.to_string())))
    } else {
        Value::Concrete(ConcreteValue::String(key.to_string().into()))
    }
}

/// Empty definition map for walk-sites whose resource schema carries
/// no cyclic struct definitions (the common case before carina#3340's
/// chain reaches awscc's WAFv2 WebACL).
///
/// Returned by reference so a single `&BTreeMap` reference can be
/// threaded through every walk-site without per-call allocation.
/// Walk-sites that hold a [`ResourceSchema`] should prefer `&rs.defs`
/// to capture cyclic definitions; this constant is for sites that
/// genuinely have no resource schema in scope (synthetic fixtures,
/// validation helpers operating on a bare `AttributeType`).
pub(crate) fn empty_defs_for_schema_walks<R: PatternForm>()
-> &'static BTreeMap<String, PatternAttributeType<R>> {
    const { &BTreeMap::new() }
}

/// Whether this provider or persisted-state value represents absence.
///
/// The decision is made only from the value and its fully Ref-resolved type: an
/// empty map means absence for a struct that declares at least one field.
/// Zero-field structs remain real marker values.
pub(crate) fn reads_as_absent<H: crate::resource::ValueKind, B: BindingAddress>(
    value: &Value<H, B>,
    resolved_type: ResolvedAttrType<'_, Compiled>,
) -> bool {
    matches!(value, Value::Concrete(ConcreteValue::Map(map)) if map.is_empty())
        && matches!(
            &resolved_type.as_attr().kind,
            AttrTypeKind::Struct { fields, .. } if !fields.is_empty()
        )
}

impl<R: PatternForm> PatternAttributeType<R> {
    /// Pair this type with the named definitions from its owning schema.
    ///
    /// Use the resulting [`TypeInSchema`] for cross-schema assignability so
    /// source and sink references are resolved against their respective maps.
    /// Prefer [`PatternResourceSchema::type_in_schema`] when the owning resource
    /// schema is available; this lower-level constructor is for separately
    /// derived contexts that carry a defs map explicitly. For schema-less,
    /// structurally Ref-free types, use [`TypeInSchema::schemaless`].
    pub fn in_schema<'a>(
        &'a self,
        defs: &'a BTreeMap<String, PatternAttributeType<R>>,
    ) -> TypeInSchema<'a, R> {
        TypeInSchema { attr: self, defs }
    }

    /// Walk through any [`AttrTypeKind::Ref`] chain at the top of this
    /// type, returning the first non-`Ref` target wrapped in
    /// [`ResolvedAttrType`].
    ///
    /// The wrapped return type is the type-level encoding of the
    /// carina#3340 invariant: every walk-site (differ, detail_rows,
    /// LSP, block-name resolution, ...) must peel `Ref` *before*
    /// matching on the type, so the wildcard arm cannot silently
    /// accept a `Ref` and discard its schema information. The
    /// `defs` map is normally `&ResourceSchema::defs`; pass
    /// [`empty_defs_for_schema_walks`] when no resource is in scope.
    ///
    /// # Panics
    ///
    /// Panics if a `Ref` points to a name not present in `defs`. This
    /// is a schema invariant (a producer that emits `Ref` must also
    /// populate the matching def); a violation indicates a codegen
    /// or wire-format bug, not user input.
    pub(crate) fn resolve_refs_with_defs<'a>(
        &'a self,
        defs: &'a std::collections::BTreeMap<String, PatternAttributeType<R>>,
    ) -> ResolvedAttrType<'a, R> {
        let mut visited_refs = Vec::new();
        self.resolve_refs_with_defs_on_path(defs, &mut visited_refs)
    }

    /// Resolve a top-level Ref chain under invariant-panic semantics while
    /// retaining its names for a subsequent non-consuming Union selection.
    pub(crate) fn resolve_refs_with_defs_on_path<'a>(
        &'a self,
        defs: &'a std::collections::BTreeMap<String, PatternAttributeType<R>>,
        visited_refs: &mut Vec<&'a str>,
    ) -> ResolvedAttrType<'a, R> {
        match resolve_refs_on_path(self, defs, visited_refs) {
            Ok(resolution) => ResolvedAttrType::new_after_peel(resolution.attr),
            Err(failure) => panic_for_ref_resolution_failure(failure),
        }
    }

    /// Peel a Ref chain for a non-consuming Union walk. Revisiting a Ref on the
    /// current path returns `None` so the walker can stop at the cyclic branch;
    /// missing definitions and overlong chains retain invariant-panic semantics.
    pub(crate) fn resolve_refs_for_union_walk_on_path<'a>(
        &'a self,
        defs: &'a std::collections::BTreeMap<String, PatternAttributeType<R>>,
        visited_refs: &mut Vec<&'a str>,
    ) -> Option<ResolvedAttrType<'a, R>> {
        match resolve_refs_on_path(self, defs, visited_refs) {
            Ok(resolution) => Some(ResolvedAttrType::new_after_peel(resolution.attr)),
            Err(RefResolutionFailure {
                kind: RefResolutionFailureKind::Cycle,
                ..
            }) => None,
            Err(failure) => panic_for_ref_resolution_failure(failure),
        }
    }

    /// Project this type onto a [`Shape`] view with every top-level
    /// `Ref` already peeled against `defs`.
    ///
    /// Callers that need to branch on the type's shape should `match`
    /// the returned [`Shape`] instead of `&AttributeType`. The
    /// `Shape` enum has no `Ref` variant, so a wildcard arm in
    /// `match attr.shape_with_defs(defs) { ... }` cannot silently swallow a
    /// `Ref` — the carina#3349 bug class is unreachable at the type
    /// level.
    ///
    /// `defs` is normally `&ResourceSchema::defs` or `&Schema::defs`;
    /// pass [`empty_defs_for_schema_walks`] when no resource is in scope.
    ///
    /// # Panics
    ///
    /// Panics if a `Ref` points to a name not present in `defs` (same
    /// schema invariant as [`Self::resolve_refs_with_defs`]).
    pub(crate) fn shape_with_defs<'a>(
        &'a self,
        defs: &'a std::collections::BTreeMap<String, PatternAttributeType<R>>,
    ) -> Shape<'a, R> {
        let resolved = self.resolve_refs_with_defs(defs).as_attr();
        Self::shape_from_resolved(resolved)
    }

    /// Project this type without a defs map. Returns an error instead
    /// of panicking if the top-level type is a schema-bound `Ref`.
    pub fn shape_ref_free(&self) -> Result<Shape<'_, R>, RefEncountered> {
        if let AttrTypeKind::Ref(name) = &self.kind {
            return Err(RefEncountered { name: name.clone() });
        }
        Ok(Self::shape_from_resolved(self))
    }

    pub fn struct_fields_ref_free_with_budget(
        &self,
        budget: &mut ShapeWalkBudget,
    ) -> Result<Option<&[PatternStructField<R>]>, RefEncountered> {
        if !budget.take() {
            return Ok(None);
        }
        if let AttrTypeKind::Ref(name) = &self.kind {
            return Err(RefEncountered { name: name.clone() });
        }
        Ok(match &self.kind {
            AttrTypeKind::Struct { fields, .. } => Some(fields.as_slice()),
            _ => None,
        })
    }

    pub fn union_members_ref_free_with_budget(
        &self,
        budget: &mut ShapeWalkBudget,
    ) -> Result<Option<UnionMembers<'_, R>>, RefEncountered> {
        if !budget.take() {
            return Ok(None);
        }
        if let AttrTypeKind::Ref(name) = &self.kind {
            return Err(RefEncountered { name: name.clone() });
        }
        let AttrTypeKind::Union(members) = &self.kind else {
            return Ok(None);
        };
        Ok(Some(UnionMembers::new_after_union(
            members.as_raw_slice(),
            empty_defs_for_schema_walks(),
        )))
    }

    fn shape_from_resolved(resolved: &PatternAttributeType<R>) -> Shape<'_, R> {
        match &resolved.kind {
            AttrTypeKind::UnloadedSchemaType(unloaded) => Shape::UnloadedSchemaType(unloaded),
            AttrTypeKind::Reference {
                identity,
                pattern,
                length,
            } => Shape::Reference {
                identity,
                pattern: pattern.as_ref().map(AsRef::as_ref),
                length: *length,
            },
            AttrTypeKind::String {
                identity_layer,
                member_layer,
            } => Shape::String {
                identity_layer: identity_layer.parts(),
                member_layer: member_layer.parts(),
            },
            AttrTypeKind::ResourceHandle { .. } | AttrTypeKind::StringLiteralSet { .. } => {
                Shape::String {
                    identity_layer: StringIdentityParts {
                        identity: None,
                        pattern: None,
                        length: None,
                        validate: None,
                        to_dsl: None,
                    },
                    member_layer: StringMemberParts {
                        pattern: None,
                        length: None,
                    },
                }
            }
            AttrTypeKind::Int {
                identity_layer,
                member_layer,
            } => Shape::Int {
                identity_layer: identity_layer.parts(),
                member_layer: member_layer.parts(),
            },
            AttrTypeKind::Float { binding, range } => Shape::Float {
                identity: binding.identity(),
                range: *range,
                validate: binding.callback(),
            },
            AttrTypeKind::Bool => Shape::Bool,
            AttrTypeKind::Duration => Shape::Duration,
            AttrTypeKind::Enum {
                identity,
                base,
                values,
                dsl_aliases,
                validate,
                to_dsl,
            } => Shape::Enum {
                identity,
                base: base.as_ref(),
                values: values.as_deref(),
                dsl_aliases: dsl_aliases.as_slice(),
                validate: validate.as_ref(),
                to_dsl: to_dsl.as_ref(),
            },
            AttrTypeKind::List {
                element_type,
                ordered,
                constraints,
            } => Shape::List {
                element_type: element_type.as_ref(),
                ordered: *ordered,
                constraints: *constraints,
            },
            AttrTypeKind::Map {
                key,
                value,
                constraints,
            } => Shape::Map {
                key: key.as_ref(),
                value: value.as_ref(),
                constraints: *constraints,
            },
            AttrTypeKind::Struct { name, .. } => Shape::Struct {
                name: name.as_str(),
            },
            AttrTypeKind::Union(_members) => Shape::Union,
            AttrTypeKind::Ref(_) => unreachable!(
                "resolve_refs guarantees the returned attr is not Ref; \
                 reaching this arm violates ResolvedAttrType's invariant"
            ),
        }
    }

    /// Project this type onto a [`RawShape`] view that **preserves
    /// `Ref`** instead of resolving it against any `defs` map.
    ///
    /// Intended for callers that round-trip the type across a
    /// transport boundary (the WASM plugin↔host WIT/JSON serializers
    /// in `carina-provider-{aws,awscc}/src/convert.rs`,
    /// `carina-plugin-host/src/wasm_convert.rs`). At a transport
    /// site, resolving `Ref` is wrong on two counts: cyclic schemas
    /// like WAFv2 `WebACL.Statement` recurse forever, and even on
    /// acyclic schemas, flattening `Ref` discards the `defs` shape
    /// the receiver needs to reconstruct.
    ///
    /// Definition validation also uses this view before draft compilation.
    /// Semantic walkers (differ, detail rows, LSP, value validation) use the
    /// compiled [`EffectiveType::shape`] — `RawShape::Ref` is reachable here
    /// by design and a wildcard arm would silently re-introduce the
    /// carina#3349 bug class at the walk-site.
    pub fn raw_shape<'a>(&'a self) -> RawShape<'a, R> {
        match &self.kind {
            AttrTypeKind::UnloadedSchemaType(unloaded) => RawShape::UnloadedSchemaType(unloaded),
            AttrTypeKind::Reference {
                identity,
                pattern,
                length,
            } => RawShape::Reference {
                identity,
                pattern: pattern.as_ref().map(AsRef::as_ref),
                length: *length,
            },
            AttrTypeKind::String {
                identity_layer,
                member_layer,
            } => RawShape::String {
                identity_layer: identity_layer.parts(),
                member_layer: member_layer.parts(),
            },
            AttrTypeKind::ResourceHandle { .. } | AttrTypeKind::StringLiteralSet { .. } => {
                RawShape::String {
                    identity_layer: StringIdentityParts {
                        identity: None,
                        pattern: None,
                        length: None,
                        validate: None,
                        to_dsl: None,
                    },
                    member_layer: StringMemberParts {
                        pattern: None,
                        length: None,
                    },
                }
            }
            AttrTypeKind::Int {
                identity_layer,
                member_layer,
            } => RawShape::Int {
                identity_layer: identity_layer.parts(),
                member_layer: member_layer.parts(),
            },
            AttrTypeKind::Float { binding, range } => RawShape::Float {
                identity: binding.identity(),
                range: *range,
                validate: binding.callback(),
            },
            AttrTypeKind::Bool => RawShape::Bool,
            AttrTypeKind::Duration => RawShape::Duration,
            AttrTypeKind::Enum {
                identity,
                base,
                values,
                dsl_aliases,
                validate,
                to_dsl,
            } => RawShape::Enum {
                identity,
                base: base.as_ref(),
                values: values.as_deref(),
                dsl_aliases: dsl_aliases.as_slice(),
                validate: validate.as_ref(),
                to_dsl: to_dsl.as_ref(),
            },
            AttrTypeKind::List {
                element_type,
                ordered,
                constraints,
            } => RawShape::List {
                element_type: element_type.as_ref(),
                ordered: *ordered,
                constraints: *constraints,
            },
            AttrTypeKind::Map {
                key,
                value,
                constraints,
            } => RawShape::Map {
                key: key.as_ref(),
                value: value.as_ref(),
                constraints: *constraints,
            },
            AttrTypeKind::Struct {
                name,
                fields,
                field_groups,
                input_rules,
            } => RawShape::Struct {
                name: name.as_str(),
                fields,
                field_groups: field_groups.as_slice(),
                input_rules: input_rules.as_slice(),
            },
            AttrTypeKind::Union(members) => RawShape::Union(members.as_raw_slice()),
            AttrTypeKind::Ref(name) => RawShape::Ref(name.as_str()),
        }
    }

    /// In-crate inspector for the wrapped variant enum. The
    /// `pub(crate)` visibility keeps external code on
    /// [`Self::shape`] (the `Ref`-peeled view); internal code that
    /// needs to dispatch on a `Ref`-bearing raw view uses this.
    #[inline]
    pub(crate) fn kind(&self) -> &AttrTypeKind<R> {
        &self.kind
    }

    /// Create the primitive `String` type.
    pub fn string() -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::String {
                identity_layer: StringIdentityLayer {
                    binding: RefinementBinding::MetadataOnly(None),
                    pattern: None,
                    length: None,
                    to_dsl: None,
                },
                member_layer: Default::default(),
            },
        }
    }

    /// Lift a module `Ref(provider.resource)` declaration into the one schema
    /// relation used by BindingIndex. This is intentionally crate-private:
    /// resource handles are not part of the provider schema transport yet.
    pub(crate) fn resource_handle(
        provider: impl Into<String>,
        resource_type: impl Into<String>,
    ) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::ResourceHandle {
                provider: provider.into(),
                resource_type: resource_type.into(),
            },
        }
    }

    /// Lift a closed module string-literal type without widening away the
    /// distinction needed for resource-handle assignability.
    pub(crate) fn string_literal_set(values: Vec<String>) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::StringLiteralSet { values },
        }
    }

    /// Create a reference leaf. Resolution changes comparison keys only; its
    /// authored and persisted values remain strings. Validation is offline.
    pub fn reference(
        identity: TypeIdentity,
        pattern: Option<R::Pattern>,
        length: Option<(Option<u64>, Option<u64>)>,
    ) -> Self {
        Self {
            kind: AttrTypeKind::Reference {
                identity,
                pattern,
                length,
            },
        }
    }

    /// Create a String type with protocol-carried refinement metadata.
    pub fn refined_string(
        identity: Option<TypeIdentity>,
        pattern: Option<R::Pattern>,
        length: Option<(Option<u64>, Option<u64>)>,
        to_dsl: Option<DslTransform>,
    ) -> Self {
        Self::string_member(
            StringIdentityLayer::new(identity, pattern, length, to_dsl),
            Default::default(),
        )
    }

    /// Create a String type with refinement metadata and a custom validator.
    pub fn refined_string_with_validator(
        identity: TypeIdentity,
        pattern: Option<R::Pattern>,
        length: Option<(Option<u64>, Option<u64>)>,
        validate: CustomValidator,
        to_dsl: Option<DslTransform>,
    ) -> Self {
        Self::string_member(
            StringIdentityLayer::with_validator(identity, pattern, length, validate, to_dsl),
            Default::default(),
        )
    }

    /// Create the primitive `Int` type.
    pub fn int() -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Int {
                identity_layer: IntIdentityLayer {
                    binding: RefinementBinding::MetadataOnly(None),
                    range: None,
                },
                member_layer: Default::default(),
            },
        }
    }

    /// Create an Int type with protocol-carried refinement metadata.
    pub fn refined_int(
        identity: Option<TypeIdentity>,
        range: Option<(Option<i64>, Option<i64>)>,
    ) -> Self {
        Self::int_member(IntIdentityLayer::new(identity, range), Default::default())
    }

    /// Create an Int type with refinement metadata and a custom validator.
    pub fn refined_int_with_validator(
        identity: TypeIdentity,
        range: Option<(Option<i64>, Option<i64>)>,
        validate: CustomValidator,
    ) -> Self {
        Self::int_member(
            IntIdentityLayer::with_validator(identity, range, validate),
            Default::default(),
        )
    }

    /// Create the primitive `Float` type.
    pub fn float() -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Float {
                binding: RefinementBinding::MetadataOnly(None),
                range: None,
            },
        }
    }

    /// Create a Float type with protocol-carried refinement metadata.
    ///
    /// Range endpoints must be admitted finite numbers:
    ///
    /// ```compile_fail,E0308
    /// use carina_core::schema::AttributeType;
    ///
    /// let _ = AttributeType::refined_float(None, Some((Some(f64::NAN), None)));
    /// ```
    pub fn refined_float(
        identity: Option<TypeIdentity>,
        range: Option<(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
    ) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Float {
                binding: RefinementBinding::MetadataOnly(identity),
                range,
            },
        }
    }

    /// Create a Float type with refinement metadata and a custom validator.
    pub fn refined_float_with_validator(
        identity: TypeIdentity,
        range: Option<(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
        validate: CustomValidator,
    ) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Float {
                binding: RefinementBinding::Validator {
                    identity,
                    callback: validate,
                },
                range,
            },
        }
    }

    /// Create the primitive `Bool` type.
    pub fn bool() -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Bool,
        }
    }

    /// Create the `Duration` primitive type.
    pub fn duration() -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Duration,
        }
    }

    /// Create an enum type whose underlying value shape is `String`.
    ///
    /// `identity` is mandatory. Former bare enum construction sites
    /// that passed no identity should use `TypeIdentity::bare(name)`;
    /// this keeps diagnostics and enum lifting keyed on the same
    /// structured identity even when there is no provider namespace.
    ///
    /// The `values`, `dsl_aliases`, `validate`, and `to_dsl`
    /// parameters describe the enum's value source and API-to-DSL
    /// spelling strategy:
    ///
    /// - `values: Some(...)`, non-empty `dsl_aliases`,
    ///   `validate: None`, `to_dsl: None`: a closed enum whose API
    ///   values and DSL spellings differ per variant, such as IAM
    ///   `Effect` / `Version`. The alias table carries the per-value
    ///   rewrite in both directions.
    /// - `values: Some(...)`, empty `dsl_aliases`, `validate: None`,
    ///   `to_dsl: None`: a closed enum whose API and DSL spellings are
    ///   identical.
    /// - `values: None`, empty `dsl_aliases`, `validate: Some(...)`,
    ///   `to_dsl: Some(...)`: an open or dynamic enum, such as
    ///   provider regions or availability zones, with a host-side
    ///   validator and transform.
    /// - `values: None`, empty `dsl_aliases`, `validate: None`,
    ///   `to_dsl: Some(...)`: a WASM-bridged dynamic enum. Schema-local
    ///   validation is absent because validation is dispatched through
    ///   the schema-owning factory; the protocol payload carries the
    ///   transform as data and the host applies it directly.
    ///
    /// At least one of `values: Some(...)`, `validate: Some(...)`, or a
    /// separately registered provider validator should exist for real
    /// provider schemas. With no values and no validator, the enum has
    /// no schema-local membership check and may accept arbitrary strings
    /// at validation sites that do not have provider lookup context.
    ///
    /// The WASM path cannot carry function pointers, so providers send
    /// the protocol's `dsl_transform` enum and the host stores that
    /// data in `to_dsl`.
    ///
    /// See `notes/specs/2026-06-07-enum-state-coherence-design.md`
    /// for the enum state-coherence design and the reason these former
    /// enum origins now share one `Enum` representation.
    pub fn enum_(
        identity: TypeIdentity,
        values: Option<Vec<String>>,
        dsl_aliases: Vec<(String, String)>,
        validate: Option<CustomValidator>,
        to_dsl: Option<DslTransform>,
    ) -> Self {
        Self::enum_with_base(
            identity,
            Self::string(),
            values,
            dsl_aliases,
            validate,
            to_dsl,
        )
    }

    /// Create an enum type with an explicit underlying value shape.
    ///
    /// The `values`, `dsl_aliases`, `validate`, and `to_dsl`
    /// combinations have the same meaning as [`AttributeType::enum_`].
    /// `base` carries the underlying provider-declared value shape for
    /// cases where a structural fallback is meaningful, for example a
    /// process-boundary dynamic enum that historically wrapped a
    /// `Custom { pattern, length }` base. Most direct callers should
    /// use [`AttributeType::enum_`], which defaults the base to
    /// [`AttributeType::string`].
    ///
    /// When this constructor is used from WASM proto conversion, the
    /// protocol carries a data-driven transform enum that the host
    /// applies directly; no host-process registry lookup is needed.
    pub fn enum_with_base(
        identity: TypeIdentity,
        base: PatternAttributeType<R>,
        values: Option<Vec<String>>,
        dsl_aliases: Vec<(String, String)>,
        validate: Option<CustomValidator>,
        to_dsl: Option<DslTransform>,
    ) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Enum {
                identity,
                base: Box::new(base),
                values,
                dsl_aliases,
                validate,
                to_dsl,
            },
        }
    }

    /// Create a `Struct` type.
    pub fn struct_(name: impl Into<String>, fields: Vec<PatternStructField<R>>) -> Self {
        Self::struct_with_field_groups(name, fields, Vec::new())
    }

    /// Create a `Struct` type with declarative sibling-field constraints.
    pub fn struct_with_field_groups(
        name: impl Into<String>,
        fields: Vec<PatternStructField<R>>,
        field_groups: Vec<FieldGroup>,
    ) -> Self {
        Self::struct_with_rules(name, fields, field_groups, Vec::new())
    }

    /// Construct a Struct with sibling rules relative to each object instance.
    pub fn struct_with_rules(
        name: impl Into<String>,
        fields: Vec<PatternStructField<R>>,
        field_groups: Vec<FieldGroup>,
        input_rules: Vec<InputRule<R>>,
    ) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Struct {
                name: name.into(),
                fields: fields.into(),
                field_groups,
                input_rules,
            },
        }
    }

    /// Create a `Union` type from member types.
    pub fn union(members: Vec<PatternAttributeType<R>>) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Union(UnionMemberTypes::new(members)),
        }
    }

    /// Create a `Ref` type referencing a named definition in the
    /// enclosing resource or rootless definition map.
    pub fn ref_(name: impl Into<String>) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Ref(name.into()),
        }
    }

    /// Create a List type with default ordering (ordered=true, matching CloudFormation default).
    pub fn list(inner: PatternAttributeType<R>) -> Self {
        Self::refined_list(inner, true, None, ListElements::AllowDuplicates)
    }

    /// Create a List type with protocol-carried refinement metadata.
    pub fn refined_list(
        element_type: PatternAttributeType<R>,
        ordered: bool,
        length: Option<(Option<u64>, Option<u64>)>,
        elements: ListElements,
    ) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::List {
                element_type: Box::new(element_type),
                ordered,
                constraints: ListConstraints::new(length, elements),
            },
        }
    }

    /// Create an unordered List type (insertionOrder=false).
    pub fn unordered_list(inner: PatternAttributeType<R>) -> Self {
        Self::refined_list(inner, false, None, ListElements::AllowDuplicates)
    }

    /// Create a Map type with unconstrained string keys.
    pub fn map(value: PatternAttributeType<R>) -> Self {
        Self::map_with_key(Self::string(), value)
    }

    /// Create a Map type with a typed key constraint.
    pub fn map_with_key(key: PatternAttributeType<R>, value: PatternAttributeType<R>) -> Self {
        Self::refined_map(key, value, None)
    }

    /// Create a Map type with protocol-carried refinement metadata.
    pub fn refined_map(
        key: PatternAttributeType<R>,
        value: PatternAttributeType<R>,
        length: Option<(Option<u64>, Option<u64>)>,
    ) -> Self {
        PatternAttributeType {
            kind: AttrTypeKind::Map {
                key: Box::new(key),
                value: Box::new(value),
                constraints: MapConstraints::new(length),
            },
        }
    }

    /// Lift a [`ConcreteValueRef`] into an owned [`Value`] and run
    /// `expand_enum_shorthand` on it. Returns `Value` because
    /// `expand_enum_shorthand` is the existing backbone for namespaced
    /// enum normalization and operates on owned `Value`.
    ///
    /// Phase 2 of RFC #2972: the pre-Phase-2 `ResourceRef` short-circuit
    /// is gone — deferred values are filtered by the dispatcher in
    /// [`Self::validate`] and cannot reach this path.
    fn resolve_enum_input<P: PlaceholderKind, B: BindingAddress>(
        identity: &TypeIdentity,
        value: ConcreteValueRef<'_, P, B>,
    ) -> Value {
        let owned = value.to_owned_value();
        crate::utils::expand_enum_shorthand(&owned, identity)
    }

    pub fn enum_parts(&self) -> Option<EnumParts<'_>> {
        match &self.kind {
            AttrTypeKind::UnloadedSchemaType(_) => None,
            AttrTypeKind::Enum {
                identity,
                values,
                dsl_aliases,
                validate,
                to_dsl,
                ..
            } => Some((
                identity,
                values.as_deref(),
                dsl_aliases.as_slice(),
                validate.as_ref(),
                DslMap::new(dsl_aliases, to_dsl.as_ref()),
            )),
            _ => None,
        }
    }

    /// Return the display name of this type.
    pub fn type_name(&self) -> String {
        match &self.kind {
            AttrTypeKind::UnloadedSchemaType(unloaded) => unloaded.identity().to_string(),
            AttrTypeKind::Reference { identity, .. } => identity.to_string(),
            AttrTypeKind::Bool => "Bool".to_string(),
            AttrTypeKind::Duration => "Duration".to_string(),
            AttrTypeKind::Enum { identity, .. } => identity.to_string(),
            AttrTypeKind::String {
                identity_layer,
                member_layer,
            } => custom_display_name(
                identity_layer.binding.identity(),
                identity_layer.pattern.is_some() || member_layer.pattern.is_some(),
                intersect_bounds(identity_layer.length, member_layer.length),
            ),
            AttrTypeKind::ResourceHandle {
                provider,
                resource_type,
                ..
            } => format!("{provider}.{resource_type}"),
            AttrTypeKind::StringLiteralSet { values, .. } => values
                .iter()
                .map(|value| display_string_literal(value))
                .collect::<Vec<_>>()
                .join(" | "),
            AttrTypeKind::Int {
                identity_layer: IntIdentityLayer { binding, .. },
                ..
            } => binding
                .identity()
                .map(ToString::to_string)
                .unwrap_or_else(|| "Int".to_string()),
            AttrTypeKind::Float { binding, .. } => binding
                .identity()
                .map(ToString::to_string)
                .unwrap_or_else(|| "Float".to_string()),
            AttrTypeKind::List {
                element_type: inner,
                ..
            } => format!("List<{}>", inner.type_name()),
            AttrTypeKind::Map { value: inner, .. } => format!("Map<{}>", inner.type_name()),
            AttrTypeKind::Struct { name, .. } => format!("Struct({})", name),
            AttrTypeKind::Union(types) => {
                let names: Vec<String> =
                    types.as_raw_slice().iter().map(|t| t.type_name()).collect();
                names.join(" | ")
            }
            AttrTypeKind::Ref(name) => format!("Ref({name})"),
        }
    }

    /// Check if this type is a String-based Custom type.
    /// Used for cross-schema type compatibility: all String-based Custom types
    /// are considered compatible with each other.
    pub fn is_string_based_custom(&self) -> bool {
        match &self.kind {
            AttrTypeKind::UnloadedSchemaType(_) => false,
            AttrTypeKind::Reference { .. } => true,
            AttrTypeKind::String {
                identity_layer,
                member_layer,
            } => {
                identity_layer.binding.identity().is_some()
                    || identity_layer.pattern.is_some()
                    || identity_layer.length.is_some()
                    || member_layer.pattern.is_some()
                    || member_layer.length.is_some()
            }
            _ => false,
        }
    }
}

impl PatternAttributeType<Compiled> {
    /// Check if a value conforms to this type.
    ///
    /// Top-level dispatcher (Phase 2 of RFC #2972):
    /// 1. Project `value` through `Value::as_concrete()`. Deferred-axis
    ///    values (`ResourceRef`, `BindingRef`, `Interpolation`,
    ///    `FunctionCall`, `Unknown`) return `None` and are accepted
    ///    unconditionally — type fitness for those is the unified
    ///    deferred-reference validation's job (`BindingIndex::ref_type`,
    ///    `validate_resource_ref_types`). `Secret` is peeled first: it is a
    ///    sensitivity wrapper whose known inner value is validated here, with
    ///    any resulting diagnostic masked.
    /// 2. Dispatch the projected `ConcreteValueRef<'_>` to the
    ///    per-variant helper. Helpers cannot receive deferred values by
    ///    construction — the projection is the single place that filter
    ///    decision lives.
    ///
    /// Recursive descent into `List`/`Map`/`Struct` element types uses
    /// the same definition map again, so each nested element is
    /// independently re-projected. Lists may legitimately mix concrete
    /// and deferred elements (e.g. `[vpc.id, "literal"]`).
    #[cfg(test)]
    pub(crate) fn validate<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Result<(), TypeError> {
        validate_attr_with_defs(
            self,
            value,
            empty_defs_for_schema_walks(),
            FieldAncestry::WRITABLE,
        )
    }

    /// Validate a non-container value after the ancestry-aware structural
    /// walker has selected the leaf type. Keeping Struct/Union/List/Map out of
    /// this dispatcher prevents a second walker from silently re-rooting at
    /// writable ancestry.
    fn validate_leaf_value<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Result<(), TypeError> {
        debug_assert!(!matches!(
            self.kind,
            AttrTypeKind::Ref(_)
                | AttrTypeKind::List { .. }
                | AttrTypeKind::Map { .. }
                | AttrTypeKind::Struct { .. }
                | AttrTypeKind::Union(_)
        ));
        let Some(concrete) = value.as_concrete() else {
            return Ok(());
        };
        match &self.kind {
            AttrTypeKind::UnloadedSchemaType(_) => {
                Err(crate::parser::CustomTypeValidationError::ProvidersNotLoaded.into())
            }
            AttrTypeKind::Enum {
                identity,
                values,
                dsl_aliases,
                validate,
                to_dsl,
                ..
            } => Self::validate_enum(
                identity,
                values.as_deref(),
                dsl_aliases,
                DslMap::new(dsl_aliases, to_dsl.as_ref()),
                validate.as_ref(),
                to_dsl.as_ref(),
                concrete,
            ),
            AttrTypeKind::Reference { .. }
            | AttrTypeKind::String { .. }
            | AttrTypeKind::ResourceHandle { .. }
            | AttrTypeKind::StringLiteralSet { .. }
            | AttrTypeKind::Int { .. }
            | AttrTypeKind::Float { .. }
            | AttrTypeKind::Bool
            | AttrTypeKind::Duration => self.validate_primitive(concrete),
            AttrTypeKind::Ref(_)
            | AttrTypeKind::List { .. }
            | AttrTypeKind::Map { .. }
            | AttrTypeKind::Struct { .. }
            | AttrTypeKind::Union(_) => {
                unreachable!("validate_leaf_value must only be called after structural dispatch")
            }
        }
    }

    /// Validate one already-identified scalar declaration without opening a
    /// public rootless constructor for arbitrary resource-path types.
    pub(crate) fn validate_identified_scalar_value<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &KnownValue<'_, P, B>,
    ) -> Result<(), TypeError> {
        debug_assert!(matches!(
            self.kind,
            AttrTypeKind::Reference { .. }
                | AttrTypeKind::String { .. }
                | AttrTypeKind::Int { .. }
                | AttrTypeKind::Float { .. }
                | AttrTypeKind::Enum { .. }
        ));
        let knowledge: Classification<'_, P, B> = Classification::Known(value.clone());
        value_validation::validate_value_locally(
            self,
            &knowledge,
            empty_defs_for_schema_walks(),
            FieldAncestry::WRITABLE,
            None,
        )
        .into_local_result()
    }

    /// Validate a primitive (`String`/`Int`/`Float`/`Bool`/`Duration`) value.
    /// `Float` accepts integers as valid numbers; its float payloads already
    /// prove finiteness.
    ///
    /// Phase 2 of RFC #2972: takes [`ConcreteValueRef`], so deferred
    /// values (`ResourceRef`, `Interpolation`, ...) cannot reach this
    /// path — they were filtered at the dispatcher in [`Self::validate`].
    /// The pre-Phase-2 `Value::Concrete(ConcreteValue::String(_)) | Value::Deferred(DeferredValue::ResourceRef{ .. }) |
    /// Value::Deferred(DeferredValue::Interpolation(_))` arm is now structurally unrepresentable.
    fn validate_primitive<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: ConcreteValueRef<'_, P, B>,
    ) -> Result<(), TypeError> {
        self.inspect_primitive(value)
    }

    /// Inspect an available scalar; opaque state leaves never reach this path.
    fn inspect_primitive<P: crate::resource::ValueKind, B: BindingAddress>(
        &self,
        value: ConcreteValueRef<'_, P, B>,
    ) -> Result<(), TypeError> {
        let constraints = || {
            match value_validation::scalar_value_kind_fit(self, value) {
                Some(value_validation::ScalarKindFit::Rejected) => {
                    return Err(TypeError::value_type_mismatch(
                        self.type_name(),
                        value.type_name().to_string(),
                    ));
                }
                Some(value_validation::ScalarKindFit::IntToFloat) => {
                    let (AttrTypeKind::Float { range, .. }, ConcreteValueRef::Int(integer)) =
                        (&self.kind, value)
                    else {
                        return Err(TypeError::value_type_mismatch(
                            self.type_name(),
                            value.type_name().to_string(),
                        ));
                    };
                    return validate_int_in_float_range(*range, integer);
                }
                Some(value_validation::ScalarKindFit::Exact) | None => {}
            }
            match (&self.kind, value) {
                (AttrTypeKind::UnloadedSchemaType(_), _) => {
                    Err(crate::parser::CustomTypeValidationError::ProvidersNotLoaded.into())
                }
                (
                    AttrTypeKind::String {
                        identity_layer,
                        member_layer,
                    },
                    ConcreteValueRef::String(s),
                ) => {
                    let StringIdentityLayer {
                        binding,
                        pattern,
                        length,
                        to_dsl: _to_dsl,
                    } = identity_layer;
                    validate_string_layers(
                        binding,
                        pattern.as_ref(),
                        *length,
                        member_layer.pattern.as_ref(),
                        member_layer.length,
                        s,
                    )
                }
                (
                    AttrTypeKind::Reference {
                        identity,
                        pattern,
                        length,
                    },
                    ConcreteValueRef::String(s),
                ) => validate_string_refinement(Some(identity), pattern.as_ref(), *length, s),
                (AttrTypeKind::StringLiteralSet { values }, ConcreteValueRef::String(value))
                    if values.iter().any(|candidate| candidate == value) =>
                {
                    Ok(())
                }
                (
                    AttrTypeKind::Int {
                        identity_layer,
                        member_layer,
                    },
                    ConcreteValueRef::Int(i),
                ) => {
                    validate_int_range(identity_layer.range, i)?;
                    validate_int_range(member_layer.parts().range, i)
                }
                (AttrTypeKind::Float { range, .. }, ConcreteValueRef::Float(f)) => {
                    validate_float_range(*range, f)
                }
                (AttrTypeKind::Bool, ConcreteValueRef::Bool(_)) => Ok(()),
                (AttrTypeKind::Duration, ConcreteValueRef::Duration(_)) => Ok(()),
                _ => Err(TypeError::value_type_mismatch(
                    self.type_name(),
                    value.type_name().to_string(),
                )),
            }
        };
        match &self.kind {
            AttrTypeKind::String {
                identity_layer: StringIdentityLayer { binding, .. },
                member_layer: _,
            }
            | AttrTypeKind::Int {
                identity_layer: IntIdentityLayer { binding, .. },
                member_layer: _,
            }
            | AttrTypeKind::Float { binding, .. } => {
                validate_scalar_refinement(binding, value, constraints)
            }
            _ => constraints(),
        }
    }

    /// Validate against an `Enum` variant.
    ///
    /// Phase 2 of RFC #2972: takes [`ConcreteValueRef`]. Pre-Phase-2
    /// `Value::Deferred(DeferredValue::Interpolation)` and `Value::Deferred(DeferredValue::ResourceRef)` short-circuits
    /// are gone — the dispatcher filters deferred values.
    fn validate_enum<P: PlaceholderKind, B: BindingAddress>(
        identity: &TypeIdentity,
        values: Option<&[String]>,
        dsl_aliases: &[(String, String)],
        dsl_map: DslMap<'_>,
        validate: Option<&CustomValidator>,
        to_dsl: Option<&DslTransform>,
        value: ConcreteValueRef<'_, P, B>,
    ) -> Result<(), TypeError> {
        let prefix = identity.dotted_prefix();
        let prefix_ref = prefix.as_deref();
        let name = identity.kind.as_str();
        let expected = values
            .map(|values| enum_expected_variants(prefix_ref, name, values, dsl_aliases))
            .unwrap_or_default();
        let enumerated = values.map(|_| true).unwrap_or(false);
        if let ConcreteValueRef::CanonicalEnum(c) = value {
            if c.identity().same_type(identity) {
                return Ok(());
            }
            return Err(TypeError::value_type_mismatch(
                name.to_string(),
                c.identity().to_string(),
            ));
        }
        if let ConcreteValueRef::EnumIdentifier(raw) = value {
            let enum_attr = CompiledAttributeType::enum_(
                identity.clone(),
                values.map(<[_]>::to_vec),
                dsl_aliases.to_vec(),
                validate.cloned(),
                to_dsl.cloned(),
            );
            if EnumValueResolver::new(&enum_attr)
                .resolve_raw(&RawEnumIdentifier::parse(raw.as_str()))
                .is_ok()
            {
                return Ok(());
            }
        }
        let resolved_value = Self::resolve_enum_input(identity, value);
        let validation_result = validate.map(|validate| validate(&resolved_value));
        let validation_ok = validation_result
            .as_ref()
            .map_or(!enumerated, Result::is_ok);

        if let ConcreteValueRef::String(s) = value {
            if !enumerated && validation_ok {
                return Ok(());
            }
            return Err(TypeError::StringLiteralExpectedEnum {
                user_typed: s.into(),
                attribute: None,
                type_name: name.to_string(),
                expected,
                extra_message: validation_result
                    .and_then(Result::err)
                    .map(validation_error_message),
            });
        }

        // Capture the user's original input for diagnostics. The parser
        // emits `ConcreteValue::EnumIdentifier` for bare identifier short
        // forms (`dedicated`) and dotted forms (`aws.s3.Bucket.VersioningStatus.Enabled`).
        // `resolve_enum_input` rewrites the non-dotted form into a
        // synthesized namespaced string for lookup. That synthesized form
        // must stay internal: error messages should show what the user
        // actually typed. See #2077.
        let user_input = match value {
            ConcreteValueRef::EnumIdentifier(s) => Some(s.as_str()),
            _ => None,
        };
        if let Value::Concrete(ConcreteValue::String(s)) = &resolved_value {
            // Check if the raw string directly matches a valid enum value
            // before namespace validation. This handles values containing
            // dots (e.g., "ipsec.1") that would be misinterpreted as
            // namespace separators.
            let direct_match = values
                .into_iter()
                .flatten()
                .any(|v| enum_value_matches(s.expose_plaintext(), v));
            let valid: Vec<&str> = values.into_iter().flatten().map(String::as_str).collect();
            let variant = if direct_match {
                s.expose_plaintext()
            } else if let Some(user_input) = user_input {
                // Namespace extraction is authorized by the parser's typed
                // EnumIdentifier source, never by this temporary String
                // representation's text shape.
                extract_enum_value_with_values(user_input, &valid)
            } else {
                s.expose_plaintext()
            };

            // Non-direct matches must have the exact form
            // `{namespace}.{name}.{variant}`. This rejects malformed
            // inputs like double-namespaced values while still allowing
            // enum values that themselves contain dots (e.g., "ipsec.1").
            if !direct_match && let Some(ns) = prefix_ref {
                let expected_prefix = format!("{}.{}.", ns, name);
                let prefix_matches = s.expose_plaintext().starts_with(&expected_prefix)
                    && &s.expose_plaintext()[expected_prefix.len()..] == variant;
                if !prefix_matches {
                    // Fall back to strict namespace validation, which
                    // produces a clear error for the common bare form.
                    let user_form = user_input
                        .map(DiagnosticValue::from)
                        .unwrap_or_else(|| DiagnosticValue::from(s.expose_plaintext()));
                    validate_enum_namespace(s.expose_plaintext(), identity).map_err(|message| {
                        TypeError::ValidationFailed {
                            message: format!(
                                "Invalid {name} {}: {message}",
                                user_form.render_enum_value(InvalidEnumValueKind::Identifier)
                            )
                            .into(),
                        }
                    })?;
                }
            }
            let matches_canonical = values
                .into_iter()
                .flatten()
                .any(|v| enum_value_matches(variant, v));
            let matches_alias = dsl_aliases
                .iter()
                .any(|(_api, dsl)| enum_value_matches(variant, dsl));
            // DSL surface convention is snake_case (see
            // `feedback_dsl_enum_snake_case_convention.md`). When an
            // enum has a `dsl_aliases` entry that rewrites its API
            // spelling (e.g. `("-1", "all")`, `("VPC", "vpc")`,
            // `("BucketOwnerEnforced", "bucket_owner_enforced")`),
            // the validator must reject the API form on DSL input —
            // the user is supposed to write the DSL spelling. An
            // enum whose `dsl_aliases` table is empty (or whose
            // matched value has no rewrite registered) keeps the
            // canonical fall-through enabled, so the change is a
            // no-op until codegen populates the table per enum.
            //
            // See carina#2980 for the full sweep plan.
            let rewritten_by_alias = dsl_map.api_for(variant) != variant
                || dsl_aliases
                    .iter()
                    .any(|(api, dsl)| api != dsl && enum_value_matches(variant, api));
            let canonical_ok = matches_canonical && !rewritten_by_alias;
            if matches_alias || canonical_ok || (!enumerated && validation_ok) {
                Ok(())
            } else {
                Err(TypeError::InvalidEnumVariant {
                    value: user_input
                        .map(DiagnosticValue::from)
                        .unwrap_or_else(|| DiagnosticValue::from(s.expose_plaintext())),
                    value_kind: InvalidEnumValueKind::Identifier,
                    attribute: None,
                    type_name: Some(name.to_string()),
                    expected,
                })
            }
        } else {
            Err(TypeError::value_type_mismatch(
                name.to_string(),
                resolved_value.type_name(),
            ))
        }
    }
}

impl<R: PatternForm> TypeInSchema<'_, R> {
    /// Check if a value of this source type can be assigned to `sink`.
    /// Identity widening is directional. Compatible scalar flows into identity-less
    /// sinks use overlap-or-defer; admitted constraints remain destination checks.
    /// Each side resolves references against its own [`TypeInSchema`] definitions.
    ///
    /// Rules (first match wins):
    /// 1. Peel top-level Ref chains on both sides. A missing definition,
    ///    cycle, or hop-limit failure rejects that comparison.
    /// 2. Union source: OK iff every source member is assignable to the sink.
    /// 3. Union sink: OK if source is assignable to any member.
    /// 4. List→List: recurse on the element types. Ordering and length metadata
    ///    remain intentionally ignored, matching the old `type_name` behavior.
    /// 5. Map→Map: recurse on both key and value types.
    /// 6. Struct→Struct requires the same field-name set and recursively
    ///    assignable field types. Struct→Map is allowed when every field is
    ///    assignable to the map value type, preserving the DSL's structural
    ///    object-to-homogeneous-map coercion.
    /// 7. Identified String/Int/Float leaves admit the same identity or a
    ///    widening allowed by structural axes or the sink authority's edges.
    ///    Provably disjoint bounds reject; remaining destination constraints
    ///    are value checks. Regex containment is not assumed.
    ///    An empty sink axis widens; an empty source axis cannot satisfy a
    ///    populated sink axis. Thus `aws.iam.Role.Arn` flows into `aws.Arn`,
    ///    and the reverse direction rejects. Different populated providers
    ///    also reject. Enum identities are checked before base recursion;
    ///    identity-less scalar bases follow rule 8a's overlap-or-defer rule,
    ///    with enum values checked at the resolved destination.
    ///    Reference sources into identified String sinks use this identity
    ///    admission too; identity-less String and Reference sinks retain their
    ///    wire-scalar compatibility.
    /// 8. Compatible scalar pairs are String→String, Int→Int, Float→Float,
    ///    and Int→Float:
    ///    - 8a. Identity-less pairs use overlap-or-defer (carina#4362).
    ///      String/Int bounds intersect both identity and member layers;
    ///      Float uses its range. Provably disjoint source and sink bounds
    ///      reject; otherwise type compatibility is admitted. Patterns and remaining
    ///      bounds are checked against the resolved value at the provider slot.
    ///    - 8b. Mixed pairs with an identified source and identity-less sink use
    ///      the same rule, with identity-layer source bounds only (carina#3805,
    ///      carina#4362). Sink bounds include both layers. An anonymous source
    ///      cannot satisfy an identified sink because it has no identity evidence.
    ///
    ///    Reference admission records `NeedsLocal` for constrained identity-less
    ///    sinks. Provider slots check resolved values against the full destination
    ///    declaration before dispatch. Unconstrained sinks are assignable.
    /// 9. Custom source → non-Custom sink: recurse on `source.base`.
    /// 10. A plain, unrefined primitive source follows rule 8a for compatible
    ///     identity-less scalar sinks, with no refinement evidence. An identified
    ///     sink (including every Enum) is still NG because the source has no
    ///     identity evidence. Rules 4–6 make the same
    ///     leaf decision recursively inside List/Map/Struct, and rules 2–3
    ///     preserve their normal all/any Union semantics.
    /// 11. Otherwise: same primitive type names.
    ///
    /// # Destination value checks and monotonicity
    ///
    /// Anonymous String/Int/Float refinements occur only in provider schema slots;
    /// annotations, module/export boundaries and function signatures use identified
    /// refinements or unconstrained scalars. Resolved resource/data-source inputs
    /// pass through `admit_apply_resource`/`admit_apply_data_source`; provider/backend
    /// configuration has its own field admission in `validation/admission/configuration/`.
    /// These checks validate the full destination declaration before dispatch,
    /// preserving #2218's safety without static containment. Function parameters/returns also
    /// have runtime constraint checks; backend schemas have no anonymous refinements.
    ///
    /// Preserve the #4362 invariant: adding constraints to a source never reduces
    /// assignability; only provably disjoint length/range bounds reject statically.
    /// Regex patterns never prove disjointness and defer to the destination check.
    pub fn is_assignable_to(self, sink: AssignmentSink<'_, R>) -> bool {
        match self.assignment_to(sink) {
            TypeAssignability::Assignable => true,
            TypeAssignability::Mismatch => false,
            TypeAssignability::Unchecked(_) => false,
        }
    }
}

/// Constraint-aware names for a type comparison, kept together until rendered.
/// Construct from types so equal nominal names cannot hide different bounds.
///
/// ```compile_fail,E0451
/// use carina_core::schema::MismatchTypeNames;
/// let _ = MismatchTypeNames { expected: "Name".into(), actual: "Name".into() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MismatchTypeNames {
    expected: String,
    actual: String,
}

impl MismatchTypeNames {
    pub fn for_resource_types(
        expected: &crate::parser::ResourceTypePath,
        actual: &crate::parser::ResourceTypePath,
    ) -> Self {
        Self::for_type_exprs(
            &crate::parser::TypeExpr::Ref(expected.clone()),
            &crate::parser::TypeExpr::Ref(actual.clone()),
        )
    }

    pub fn for_types<R: PatternForm>(
        expected: TypeInSchema<'_, R>,
        actual: TypeInSchema<'_, R>,
    ) -> Self {
        let (expected, actual) = actual.mismatch_type_names(expected);
        Self { expected, actual }
    }

    /// Lift resolved annotations before formatting to retain their constraints.
    /// Unresolved declarations have only their authored spelling available.
    pub fn for_type_exprs(
        expected: &crate::parser::TypeExpr,
        actual: &crate::parser::TypeExpr,
    ) -> Self {
        match (
            crate::validation::lift_type_expr(expected),
            crate::validation::lift_type_expr(actual),
        ) {
            (Some(expected), Some(actual)) => Self::for_types(
                TypeInSchema::schemaless(&expected),
                TypeInSchema::schemaless(&actual),
            ),
            _ => Self {
                expected: expected.to_string(),
                actual: actual.to_string(),
            },
        }
    }

    pub fn expected(&self) -> &str {
        &self.expected
    }

    pub fn actual(&self) -> &str {
        &self.actual
    }
}

impl std::fmt::Display for MismatchTypeNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "expected {}, got {}",
            DiagnosticText::new(self.expected()),
            DiagnosticText::new(self.actual())
        )
    }
}

/// A scalar kind comparison cannot discard the destination value obligation.
enum KnownAssignment<'source, 'sink> {
    Assignable,
    Mismatch,
    DeferToSinkValue,
    IdentityAdmission {
        source_identity: &'source TypeIdentity,
        source_length: Option<(Option<u64>, Option<u64>)>,
        target_binding: &'sink RefinementBinding,
    },
}

impl KnownAssignment<'_, '_> {
    fn from_bool(assignable: bool) -> Self {
        if assignable {
            Self::Assignable
        } else {
            Self::Mismatch
        }
    }
}

impl<'source, R: PatternForm> TypeInSchema<'source, R> {
    pub(crate) fn iterable_element(self) -> Option<Self> {
        let attr = match self.attr.shape_with_defs(self.defs) {
            Shape::List { element_type, .. } => element_type,
            Shape::Map { value, .. } => value,
            _ => return None,
        };
        Some(Self {
            attr,
            defs: self.defs,
        })
    }

    /// Borrow the source declaration after resolving its own definition scope.
    pub(crate) fn resolve(self) -> Result<ResolvedAttrType<'source, R>, TypeError> {
        resolve_refs_on_path(self.attr, self.defs, &mut Vec::new())
            .map(|resolved| ResolvedAttrType::new_after_peel(resolved.attr))
            .map_err(RefResolutionFailure::into_validation_error)
    }

    /// Pair a structurally Ref-free type with an empty definition context.
    ///
    /// Use this only when the type cannot contain [`AttrTypeKind::Ref`] at any
    /// depth, such as a type parsed from an exports annotation. A type derived
    /// from a resource schema must instead travel with that schema's defs via
    /// [`PatternResourceSchema::type_in_schema`] or [`PatternAttributeType::in_schema`].
    pub fn schemaless(attr: &'source PatternAttributeType<R>) -> Self {
        attr.in_schema(empty_defs_for_schema_walks())
    }

    /// Return a defs-aware display name, resolving Refs recursively through
    /// Union members and List/Map element types.
    ///
    /// Missing definitions, cycles, and hop-limit failures fall back to the
    /// raw declared name at the failing node so diagnostics remain total and
    /// never panic.
    pub fn resolved_type_name(&self) -> String {
        let mut visited_refs = Vec::new();
        self.resolved_type_name_on_path(&mut visited_refs, false)
    }

    /// A DSL annotation spelling, when the source has one. Diagnostic names
    /// for anonymous refinements and schema structs are not annotations.
    pub(crate) fn writable_type_name(self) -> Option<String> {
        fn spelling<R: PatternForm>(ty: TypeInSchema<'_, R>, depth: usize) -> Option<String> {
            if depth == 0 {
                return None;
            }
            let resolved = ty.resolve().ok()?;
            let child =
                |attr: &PatternAttributeType<R>| spelling(attr.in_schema(ty.defs), depth - 1);
            Some(match resolved.as_attr().kind() {
                AttrTypeKind::String {
                    identity_layer,
                    member_layer,
                } => {
                    let identity = identity_layer.parts();
                    let member = member_layer.parts();
                    if let Some(name) = identity.identity {
                        name.to_string()
                    } else if identity.pattern.is_none()
                        && identity.length.is_none()
                        && member.pattern.is_none()
                        && member.length.is_none()
                    {
                        "String".into()
                    } else {
                        return None;
                    }
                }
                AttrTypeKind::Int {
                    identity_layer,
                    member_layer,
                } => {
                    let identity = identity_layer.parts();
                    if let Some(name) = identity.identity {
                        name.to_string()
                    } else if identity.range.is_none() && member_layer.parts().range.is_none() {
                        "Int".into()
                    } else {
                        return None;
                    }
                }
                AttrTypeKind::Float { binding, range } => match binding.identity() {
                    Some(name) => name.to_string(),
                    None if range.is_none() => "Float".into(),
                    None => return None,
                },
                AttrTypeKind::Bool => "Bool".into(),
                AttrTypeKind::Duration => "Duration".into(),
                AttrTypeKind::Reference { identity, .. } | AttrTypeKind::Enum { identity, .. } => {
                    identity.to_string()
                }
                AttrTypeKind::UnloadedSchemaType(ty) => ty.identity().to_string(),
                AttrTypeKind::ResourceHandle {
                    provider,
                    resource_type,
                } => format!("{provider}.{resource_type}"),
                AttrTypeKind::StringLiteralSet { values } => values
                    .iter()
                    .map(|value| display_string_literal(value))
                    .collect::<Vec<_>>()
                    .join(" | "),
                AttrTypeKind::List { element_type, .. } => {
                    format!("list({})", child(element_type)?)
                }
                AttrTypeKind::Map { key, value, .. } => {
                    child(key)?;
                    if !matches!(key.in_schema(ty.defs).resolve().ok()?.as_attr().kind(),
                        AttrTypeKind::String { identity_layer, .. } if identity_layer.parts().identity.is_none())
                    {
                        return None;
                    }
                    format!("map({})", child(value)?)
                }
                AttrTypeKind::Union(members) => members
                    .as_raw_slice()
                    .iter()
                    .map(child)
                    .collect::<Option<Vec<_>>>()?
                    .join(" | "),
                AttrTypeKind::Struct { .. } | AttrTypeKind::Ref(_) => return None,
            })
        }
        spelling(self, 32)
    }

    /// Expand scalar constraints only when ordinary names hide a difference.
    /// The returned pair is (expected, actual), ready for mismatch diagnostics.
    pub fn mismatch_type_names(&self, expected: TypeInSchema<'_, R>) -> (String, String) {
        let actual_name = self.resolved_type_name();
        let expected_name = expected.resolved_type_name();
        let actual_constraints = self.resolved_type_name_on_path(&mut Vec::new(), true);
        let expected_constraints = expected.resolved_type_name_on_path(&mut Vec::new(), true);
        if (actual_name == expected_name && actual_constraints != expected_constraints)
            || actual_constraints.contains("empty intersection")
            || expected_constraints.contains("empty intersection")
        {
            return (expected_constraints, actual_constraints);
        }
        if actual_name == expected_name {
            let kind = |ty: TypeInSchema<'_, R>| {
                resolve_refs_on_path(ty.attr, ty.defs, &mut Vec::new())
                    .ok()
                    .and_then(|resolved| scalar_kind_for_schema_base(resolved.attr))
            };
            if let (Some(actual_kind), Some(expected_kind)) = (kind(*self), kind(expected))
                && actual_kind != expected_kind
            {
                return (
                    format!("{expected_name} ({expected_kind})"),
                    format!("{actual_name} ({actual_kind})"),
                );
            }
        }
        (expected_name, actual_name)
    }

    fn resolved_type_name_on_path(
        &self,
        visited_refs: &mut Vec<&'source str>,
        expand_constraints: bool,
    ) -> String {
        let Ok(resolution) = resolve_refs_on_path(self.attr, self.defs, visited_refs) else {
            return self.attr.type_name();
        };
        let resolved = resolution.attr;
        let name = match &resolved.kind {
            AttrTypeKind::UnloadedSchemaType(unloaded) => unloaded.identity().to_string(),
            AttrTypeKind::List {
                element_type: inner,
                ..
            } => format!(
                "List<{}>",
                inner
                    .in_schema(self.defs)
                    .resolved_type_name_on_path(visited_refs, expand_constraints)
            ),
            AttrTypeKind::Map {
                key,
                value,
                constraints: _,
            } if expand_constraints => format!(
                "Map<key: {}, value: {}>",
                key.in_schema(self.defs)
                    .resolved_type_name_on_path(visited_refs, true),
                value
                    .in_schema(self.defs)
                    .resolved_type_name_on_path(visited_refs, true),
            ),
            // Keep the ordinary value-only spelling outside expanded diagnostics.
            AttrTypeKind::Map { value: inner, .. } => format!(
                "Map<{}>",
                inner
                    .in_schema(self.defs)
                    .resolved_type_name_on_path(visited_refs, expand_constraints)
            ),
            AttrTypeKind::Union(members) => members
                .as_raw_slice()
                .iter()
                .map(|member| {
                    member
                        .in_schema(self.defs)
                        .resolved_type_name_on_path(visited_refs, expand_constraints)
                })
                .collect::<Vec<_>>()
                .join(" | "),
            AttrTypeKind::Struct { fields, .. } if expand_constraints => format!(
                "struct {{ {} }}",
                fields
                    .iter()
                    .map(|field| {
                        format!(
                            "{}: {}",
                            field.name,
                            field
                                .field_type
                                .in_schema(self.defs)
                                .resolved_type_name_on_path(visited_refs, true)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ if expand_constraints => resolved.scalar_diagnostic_name(),
            _ => resolved.type_name(),
        };
        visited_refs.truncate(resolution.restore_len);
        name
    }

    /// Scalar structural rules. Nominal and recursive decisions are made by
    /// `assignment_on_paths`, which always carries the sink's authority.
    fn is_assignable_to_known<'sink>(
        self,
        sink: AssignmentSink<'sink, R>,
    ) -> KnownAssignment<'source, 'sink> {
        use AttrTypeKind::*;
        match (&self.attr.kind, &sink.attr.kind) {
            // Scalar destinations without identity share one resolved-value
            // obligation, regardless of whether the source has an identity.
            (
                String {
                    identity_layer: _,
                    member_layer: _,
                },
                String {
                    identity_layer:
                        StringIdentityLayer {
                            binding: target, ..
                        },
                    member_layer: _,
                },
            )
            | (
                Int {
                    identity_layer: _,
                    member_layer: _,
                },
                Int {
                    identity_layer:
                        IntIdentityLayer {
                            binding: target, ..
                        },
                    member_layer: _,
                },
            )
            | (
                Float {
                    binding: _,
                    range: _,
                },
                Float {
                    binding: target,
                    range: _,
                },
            )
            | (
                Int {
                    identity_layer: _,
                    member_layer: _,
                },
                Float {
                    binding: target,
                    range: _,
                },
            ) if target.identity().is_none() => KnownAssignment::DeferToSinkValue,
            // Reference slots deliberately accept any string-based source (reference
            // inputs accept string outputs; constraints are checked on the materialized
            // value), and #4384 changed only Reference -> identified String admission.
            (
                String {
                    identity_layer: _,
                    member_layer: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                },
                Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                },
            ) => KnownAssignment::Assignable,
            (
                Reference {
                    identity,
                    pattern: _,
                    length,
                },
                String {
                    identity_layer: StringIdentityLayer { binding, .. },
                    member_layer: _,
                },
            ) => match binding {
                RefinementBinding::MetadataOnly(None) => KnownAssignment::Assignable,
                RefinementBinding::MetadataOnly(Some(_))
                | RefinementBinding::Annotation(_)
                | RefinementBinding::Validator { .. } => KnownAssignment::IdentityAdmission {
                    source_identity: identity,
                    source_length: *length,
                    target_binding: binding,
                },
            },

            (
                ResourceHandle {
                    provider: source_provider,
                    resource_type: source_resource,
                },
                ResourceHandle {
                    provider: sink_provider,
                    resource_type: sink_resource,
                },
            ) => KnownAssignment::from_bool(
                source_provider == sink_provider && source_resource == sink_resource,
            ),
            // Literal declarations carry string evidence but not the identity
            // evidence required by a provider custom type (#2648).
            (
                StringLiteralSet { values: _ },
                String {
                    identity_layer:
                        StringIdentityLayer {
                            binding: RefinementBinding::MetadataOnly(None),
                            ..
                        },
                    member_layer: _,
                },
            ) => KnownAssignment::Assignable,
            (
                StringLiteralSet { values: _ },
                String {
                    identity_layer: StringIdentityLayer { binding, .. },
                    member_layer: _,
                },
            ) if binding.identity().is_some() => KnownAssignment::Mismatch,
            (StringLiteralSet { values: source }, StringLiteralSet { values: sink }) => {
                KnownAssignment::from_bool(source.iter().all(|value| sink.contains(value)))
            }
            // Preserve the pre-existing declared String -> literal-union
            // behavior.
            (
                String {
                    identity_layer: _,
                    member_layer: _,
                },
                StringLiteralSet { values: _ },
            ) => KnownAssignment::Assignable,
            // Anonymous source → identified sink has no proof of identity.
            (
                String {
                    identity_layer:
                        StringIdentityLayer {
                            binding: RefinementBinding::MetadataOnly(None),
                            ..
                        },
                    member_layer: _,
                },
                String {
                    identity_layer: StringIdentityLayer { binding, .. },
                    member_layer: _,
                },
            ) if binding.identity().is_some() => KnownAssignment::Mismatch,
            (
                Int {
                    identity_layer:
                        IntIdentityLayer {
                            binding: RefinementBinding::MetadataOnly(None),
                            ..
                        },
                    member_layer: _,
                },
                Int {
                    identity_layer: IntIdentityLayer { binding, .. },
                    member_layer: _,
                },
            ) if binding.identity().is_some() => KnownAssignment::Mismatch,
            (
                Float {
                    binding: RefinementBinding::MetadataOnly(None),
                    range: _,
                },
                Float { binding, range: _ },
            ) if binding.identity().is_some() => KnownAssignment::Mismatch,
            // Identified scalar pairs are decided by assignment_on_paths'
            // identity pre-block or dedicated Float arm; identity-less sinks
            // already defer above.
            (
                Int {
                    identity_layer: _,
                    member_layer: _,
                },
                Float {
                    binding: _,
                    range: _,
                },
            )
            | (
                String {
                    identity_layer: _,
                    member_layer: _,
                },
                String {
                    identity_layer: _,
                    member_layer: _,
                },
            )
            | (
                Int {
                    identity_layer: _,
                    member_layer: _,
                },
                Int {
                    identity_layer: _,
                    member_layer: _,
                },
            )
            | (
                Float {
                    range: _,
                    binding: _,
                },
                Float {
                    range: _,
                    binding: _,
                },
            ) => KnownAssignment::Mismatch,
            (
                String {
                    identity_layer: _,
                    member_layer: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                },
                Int {
                    identity_layer: _,
                    member_layer: _,
                }
                | Float {
                    binding: _,
                    range: _,
                }
                | Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
            ) => KnownAssignment::from_bool(self.attr.type_name() == sink.attr.type_name()),
            (
                Int {
                    identity_layer: _,
                    member_layer: _,
                },
                String {
                    identity_layer: _,
                    member_layer: _,
                }
                | Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
            ) => KnownAssignment::from_bool(self.attr.type_name() == sink.attr.type_name()),
            (
                Float {
                    binding: _,
                    range: _,
                },
                String {
                    identity_layer: _,
                    member_layer: _,
                }
                | Int {
                    identity_layer: _,
                    member_layer: _,
                }
                | Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
            ) => KnownAssignment::from_bool(self.attr.type_name() == sink.attr.type_name()),
            (
                Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | StringLiteralSet { values: _ }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
                String {
                    identity_layer: _,
                    member_layer: _,
                }
                | Int {
                    identity_layer: _,
                    member_layer: _,
                }
                | Float {
                    binding: _,
                    range: _,
                }
                | Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
            ) => KnownAssignment::from_bool(self.attr.type_name() == sink.attr.type_name()),
            (
                ResourceHandle {
                    provider: _,
                    resource_type: _,
                },
                String {
                    identity_layer: _,
                    member_layer: _,
                }
                | Int {
                    identity_layer: _,
                    member_layer: _,
                }
                | Float {
                    binding: _,
                    range: _,
                }
                | Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                }
                | StringLiteralSet { values: _ }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
            ) => KnownAssignment::Mismatch,
            (
                String {
                    identity_layer: _,
                    member_layer: _,
                }
                | Int {
                    identity_layer: _,
                    member_layer: _,
                }
                | Float {
                    binding: _,
                    range: _,
                }
                | Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                }
                | StringLiteralSet { values: _ }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
                ResourceHandle {
                    provider: _,
                    resource_type: _,
                },
            ) => KnownAssignment::Mismatch,
            (
                Int {
                    identity_layer: _,
                    member_layer: _,
                }
                | Float {
                    binding: _,
                    range: _,
                }
                | Enum {
                    identity: _,
                    base: _,
                    values: _,
                    dsl_aliases: _,
                    validate: _,
                    to_dsl: _,
                }
                | Reference {
                    identity: _,
                    pattern: _,
                    length: _,
                }
                | List {
                    element_type: _,
                    ordered: _,
                    constraints: _,
                }
                | Map {
                    key: _,
                    value: _,
                    constraints: _,
                }
                | Struct {
                    name: _,
                    fields: _,
                    field_groups: _,
                    input_rules: _,
                }
                | UnloadedSchemaType(_)
                | Bool
                | Duration
                | Union(_)
                | Ref(_),
                StringLiteralSet { values: _ },
            ) => KnownAssignment::Mismatch,
        }
    }
}

/// Build a structured [`TypeIdentity`] from a `(name, namespace)`
/// pair — the inverse of [`TypeIdentity::dotted_prefix`].
///
/// `namespace` is a dot-joined `provider.<segments...>` string of the
/// shape providers used to carry on the pre-#3222 `Custom.namespace` /
/// `Enum.namespace` field. The provider segment is the head and
/// every following segment goes into `segments`; `name` becomes the
/// `kind`. A bare `name` with no namespace yields
/// `TypeIdentity::bare(name)`.
///
/// Kept as a public helper because provider repositories
/// (`carina-aws-types`, `carina-provider-{aws,awscc}`) still build
/// `Enum.identity` / `Enum.identity` from the same dotted
/// inputs their codegen has carried for years; expressing that as
/// "the inverse of `dotted_prefix`" is clearer than re-splitting at
/// every call site.
pub fn enum_identity(name: &str, namespace: Option<&str>) -> TypeIdentity {
    match namespace {
        Some(ns) if !ns.is_empty() => {
            let mut parts = ns.split('.');
            let provider = parts.next().map(String::from);
            let segments: Vec<String> = parts.map(String::from).collect();
            TypeIdentity {
                provider,
                segments,
                kind: name.to_string(),
            }
        }
        _ => TypeIdentity::bare(name),
    }
}

fn validation_error_message(err: TypeError) -> ProviderValidation {
    match err {
        TypeError::ValidationFailed { message } => message,
        other => other.into(),
    }
}

/// The ordinary scalar refinement gate, also used for schema input literals.
/// Annotation intersections, all annotation patterns and native callbacks stay
/// together even when a declaration has no inline range or pattern.
fn validate_scalar_refinement<P: crate::resource::ValueKind, B: BindingAddress>(
    binding: &RefinementBinding,
    value: ConcreteValueRef<'_, P, B>,
    constraints: impl FnOnce() -> Result<(), TypeError>,
) -> Result<(), TypeError> {
    if let Some(owned) = binding.annotation()
        && owned.has_empty_intersection()
    {
        return Err(TypeError::ValidationFailed {
            message: format!(
                "{} has an empty intersection of scalar constraints",
                owned.identity()
            )
            .into(),
        });
    }
    let mut result = constraints().and_then(|()| {
        binding
            .callback()
            .map_or(Ok(()), |validate| validate(&value.to_owned_value()))
    });
    if let Err(TypeError::ValueOutOfRange { type_name, .. }) = &mut result
        && type_name.is_none()
    {
        *type_name = binding.identity().map(|identity| identity.kind.clone());
    }
    result
}

/// Structural String checks shared by ordinary values and condition literals.
/// All identity patterns precede identity length, then the slot's member layer.
fn validate_string_layers(
    binding: &RefinementBinding,
    pattern: Option<&CompiledPattern>,
    length: Option<(Option<u64>, Option<u64>)>,
    member_pattern: Option<&CompiledPattern>,
    member_length: Option<(Option<u64>, Option<u64>)>,
    value: &ValueString,
) -> Result<(), TypeError> {
    validate_string_refinement(binding.identity(), pattern, None, value)?;
    if let Some(annotation) = binding.annotation() {
        for owner_pattern in annotation
            .owner_patterns()
            .filter(|owner_pattern| Some(*owner_pattern) != pattern)
        {
            validate_string_refinement(binding.identity(), Some(owner_pattern), None, value)?;
        }
    }
    validate_string_refinement(binding.identity(), None, length, value)?;
    validate_string_member_refinement(binding.identity(), member_pattern, member_length, value)
}

fn validate_string_refinement(
    identity: Option<&TypeIdentity>,
    pattern: Option<&CompiledPattern>,
    length: Option<(Option<u64>, Option<u64>)>,
    s: &ValueString,
) -> Result<(), TypeError> {
    inspect_string_refinement(identity.map(|id| id.kind.clone()), pattern, length, s)
}

fn validate_string_member_refinement(
    identity: Option<&TypeIdentity>,
    pattern: Option<&CompiledPattern>,
    length: Option<(Option<u64>, Option<u64>)>,
    value: &ValueString,
) -> Result<(), TypeError> {
    if pattern.is_none() && length.is_none() {
        return Ok(());
    }
    let identity = identity.map_or_else(|| "String".into(), ToString::to_string);
    inspect_string_refinement(
        Some(format!("{identity} (slot member constraint)")),
        pattern,
        length,
        value,
    )
}

fn inspect_string_refinement(
    type_name: Option<String>,
    pattern: Option<&CompiledPattern>,
    length: Option<(Option<u64>, Option<u64>)>,
    s: &ValueString,
) -> Result<(), TypeError> {
    if let Some(pattern) = pattern
        && !pattern.is_match(s.expose_plaintext())
    {
        return Err(TypeError::PatternMismatch {
            value: s.into(),
            pattern: pattern.as_ref().clone().into(),
            attribute: None,
            type_name,
        });
    }
    if let Some((min, max)) = length {
        let count = s.expose_plaintext().chars().count();
        let count_u64 = count as u64;
        if min.is_some_and(|min| count_u64 < min) || max.is_some_and(|max| count_u64 > max) {
            return Err(TypeError::LengthOutOfRange {
                value: s.into(),
                length: count,
                min,
                max,
                attribute: None,
                type_name,
            });
        }
    }
    Ok(())
}

fn validate_int_range(
    range: Option<(Option<i64>, Option<i64>)>,
    value: i64,
) -> Result<(), TypeError> {
    if let Some((min, max)) = range
        && (min.is_some_and(|min| value < min) || max.is_some_and(|max| value > max))
    {
        return Err(TypeError::value_out_of_range(
            DiagnosticNumber::Int(value),
            NumericRangeBounds::Int { min, max },
        ));
    }
    Ok(())
}

fn validate_float_range(
    range: Option<(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
    value: crate::FiniteF64,
) -> Result<(), TypeError> {
    if let Some((min, max)) = range
        && (min.is_some_and(|min| value < min) || max.is_some_and(|max| value > max))
    {
        return Err(TypeError::value_out_of_range(
            DiagnosticNumber::Float(value),
            NumericRangeBounds::Float { min, max },
        ));
    }
    Ok(())
}

fn validate_int_in_float_range(
    range: Option<(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
    value: i64,
) -> Result<(), TypeError> {
    if let Some((min, max)) = range
        && (min.is_some_and(|min| compare_int_float(value, min) == Ordering::Less)
            || max.is_some_and(|max| compare_int_float(value, max) == Ordering::Greater))
    {
        return Err(TypeError::value_out_of_range(
            DiagnosticNumber::Int(value),
            NumericRangeBounds::Float { min, max },
        ));
    }
    Ok(())
}

/// Ordered exactness accumulated across an entire value tree.
///
/// Fewer coercions always win. The secondary generic-map cost preserves the
/// historical preference for a closed Struct that accepts every supplied key
/// over an otherwise-equivalent homogeneous Map. Exact ties retain declaration
/// order.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct FitExactness {
    coercions: u32,
    generic_maps: u32,
}

impl FitExactness {
    const EXACT: Self = Self {
        coercions: 0,
        generic_maps: 0,
    };

    const COERCIBLE: Self = Self {
        coercions: 1,
        generic_maps: 0,
    };

    const GENERIC_MAP: Self = Self {
        coercions: 0,
        generic_maps: 1,
    };

    fn combine(&mut self, child: Self) {
        self.coercions = self.coercions.saturating_add(child.coercions);
        self.generic_maps = self.generic_maps.saturating_add(child.generic_maps);
    }

    fn is_maximal(self) -> bool {
        self == Self::EXACT
    }
}

impl PartialOrd for FitExactness {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FitExactness {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .coercions
            .cmp(&self.coercions)
            .then_with(|| other.generic_maps.cmp(&self.generic_maps))
    }
}

/// A successful purpose-aware fit plus the decisions needed to consume it.
///
/// The witness owns every nested Union choice and resolved enum value. A
/// canonicalization caller can therefore walk the chosen tree without running
/// validation or enum resolution a second time.
#[derive(Clone)]
pub(crate) struct Fit<'a> {
    exactness: FitExactness,
    pub(crate) attr: ResolvedAttrType<'a, Compiled>,
    pub(crate) kind: FitKind<'a>,
}

#[derive(Clone)]
pub(crate) enum FitKind<'a> {
    PassThrough,
    Deferred(PendingFit),
    Failed,
    HistoricalOpaque,
    Secret(Arc<Fit<'a>>),
    Coalesce {
        value: Arc<Fit<'a>>,
        default: Arc<Fit<'a>>,
    },
    Enum {
        canonical: CanonicalEnumValue,
        rewrite: bool,
    },
    List(Arc<[Fit<'a>]>),
    StringList(Arc<[Fit<'a>]>),
    Map(Arc<[MapEntryFit<'a>]>),
    Struct(Arc<[Fit<'a>]>),
    Union {
        member: &'a CompiledAttributeType,
        fit: Arc<Fit<'a>>,
    },
}

#[derive(Clone)]
pub(crate) struct MapEntryFit<'a> {
    pub(crate) canonical_key: Option<String>,
    pub(crate) value: Fit<'a>,
}

fn canonical_enum_key_from_fit(fit: &Fit<'_>) -> Option<String> {
    match &fit.kind {
        FitKind::Enum { canonical, .. } => Some(canonical.api_value().to_string()),
        FitKind::Union { fit, .. } => canonical_enum_key_from_fit(fit),
        FitKind::PassThrough
        | FitKind::Deferred(_)
        | FitKind::Failed
        | FitKind::HistoricalOpaque
        | FitKind::Secret(_)
        | FitKind::Coalesce { .. }
        | FitKind::List(_)
        | FitKind::StringList(_)
        | FitKind::Map(_)
        | FitKind::Struct(_) => None,
    }
}

/// Compare the ordinary JSON of a value canonicalized with its successful fit
/// for the active purpose. Unresolved elements, elements containing Secret
/// wrappers, and dispatch-unwrapped diagnostic-sensitive strings are not
/// comparable: even a masked duplicate would reveal equality. The provider
/// remains the final authority for them.
/// Canonicalization preserves integer/float spellings and struct block aliases,
/// so those spellings remain distinct keys: uniqueness can miss duplicates but
/// must never invent them (including by rounding large integers to floats).
/// Wait-condition right-hand sides are not checked for uniqueness.
/// Nested unordered lists compare in order, another possible missed duplicate.
#[derive(PartialEq, Eq, Hash)]
struct KnownListElement(serde_json::Value);

impl KnownListElement {
    fn from_fit<P: crate::resource::ValueKind, B: BindingAddress>(
        value: &Value<P, B>,
        fit: &Fit<'_>,
        defs: &BTreeMap<String, CompiledAttributeType>,
        purpose: CanonicalizationPurpose<'_>,
    ) -> Option<Self> {
        if crate::value::contains_secret(value) || value.contains_diagnostic_sensitive_string() {
            return None;
        }
        crate::value::canonical_json_with_fit(value.clone(), fit, defs, purpose).map(Self)
    }
}

/// A count failure belongs to the list; a duplicate belongs to its later item.
struct ListConstraintError {
    index: Option<usize>,
    error: Box<TypeError>,
}

impl MapConstraints {
    fn check(self, count: usize) -> Result<(), TypeError> {
        if let Some((min, max)) = self.length {
            let count_u64 = count as u64;
            if min.is_some_and(|min| count_u64 < min) || max.is_some_and(|max| count_u64 > max) {
                return Err(TypeError::LengthOutOfRange {
                    value: format!("{count} entries").into(),
                    length: count,
                    min,
                    max,
                    attribute: None,
                    type_name: Some("Map".to_string()),
                });
            }
        }
        Ok(())
    }
}

impl ListConstraints {
    /// Check count and canonical element equality through one traversal. The
    /// caller controls early exit by consuming the first error or every result.
    fn check<'schema, P, B, I>(
        self,
        items: I,
        defs: &BTreeMap<String, CompiledAttributeType>,
        ancestry: FieldAncestry,
        purpose: CanonicalizationPurpose<'_>,
        mut fit_item: impl FnMut(&Value<P, B>) -> Option<Fit<'schema>>,
    ) -> impl Iterator<Item = Result<(usize, Option<Fit<'schema>>), ListConstraintError>>
    where
        P: crate::resource::ValueKind,
        B: BindingAddress,
        I: ExactSizeIterator,
        I::Item: std::borrow::Borrow<Value<P, B>>,
    {
        let count = items.len();
        let length_error = self.length.and_then(|(min, max)| {
            let count_u64 = count as u64;
            (min.is_some_and(|min| count_u64 < min) || max.is_some_and(|max| count_u64 > max)).then(
                || ListConstraintError {
                    index: None,
                    error: Box::new(TypeError::LengthOutOfRange {
                        value: format!("{count} items").into(),
                        length: count,
                        min,
                        max,
                        attribute: None,
                        type_name: Some("List".to_string()),
                    }),
                },
            )
        });
        let mut seen: HashMap<KnownListElement, usize> = HashMap::new();
        let authored = match purpose {
            CanonicalizationPurpose::Desired(DesiredValueSource::AuthoredDsl)
            | CanonicalizationPurpose::ProviderConfig { provider_name: _ } => true,
            // A wait RHS compares against observed state; it is not provider input.
            CanonicalizationPurpose::WaitRhs
            | CanonicalizationPurpose::Desired(DesiredValueSource::ProviderOutput)
            | CanonicalizationPurpose::State => false,
        };
        length_error
            .into_iter()
            .map(Err)
            .chain(items.enumerate().map(move |(index, item)| {
                let value = std::borrow::Borrow::borrow(&item);
                let fit = fit_item(value);
                if authored
                    && !ancestry.in_secret
                    && self.elements == ListElements::Unique
                    && let Some(fit) = &fit
                    && let Some(key) = KnownListElement::from_fit(value, fit, defs, purpose)
                {
                    if let Some(first_index) = seen.get(&key) {
                        return Err(ListConstraintError {
                            index: Some(index),
                            error: Box::new(TypeError::DuplicateListElement {
                                value: crate::value::format_value(value).into(),
                                index,
                                first_index: *first_index,
                                attribute: None,
                            }),
                        });
                    }
                    seen.insert(key, index);
                }
                Ok((index, fit))
            }))
    }
}

impl Fit<'_> {
    fn with_kind<'a>(
        exactness: FitExactness,
        attr: &'a CompiledAttributeType,
        kind: FitKind<'a>,
    ) -> Fit<'a> {
        Fit {
            exactness,
            attr: ResolvedAttrType::new_after_peel(attr),
            kind,
        }
    }
}

impl InsideSecret for Fit<'_> {
    fn inside_secret(self) -> Self {
        Self::with_kind(
            self.exactness,
            self.attr.as_attr(),
            FitKind::Secret(Arc::new(self)),
        )
    }
}

impl InsideSecret for Option<Fit<'_>> {
    fn inside_secret(self) -> Self {
        self.map(InsideSecret::inside_secret)
    }
}

/// Only the schema walk may open classified protection; its knowledge cursor
/// requires a result that is protected before leaving the callback.
pub(crate) struct SchemaEvidenceAuthority(());

impl PartialEq for Fit<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.exactness == other.exactness
    }
}

impl Eq for Fit<'_> {}

impl PartialOrd for Fit<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Fit<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.exactness.cmp(&other.exactness)
    }
}

struct UnionFit<'a> {
    member: &'a CompiledAttributeType,
    fit: Fit<'a>,
}

/// Compute the complete fit of `value` against `attr` for `purpose`.
///
/// Ref paths are retained only while examining the same value node. Container
/// descent starts a fresh path because it consumes one value level, allowing a
/// recursive schema to revisit the same definition for a child value.
#[cfg(test)]
fn fit_value_to_type_on_path<'a, P: PlaceholderKind, B: BindingAddress>(
    attr: &'a PatternAttributeType<Compiled>,
    value: &Classification<'_, P, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<Fit<'a>> {
    inspect_structure_with_defs_on_path(attr, value.into(), defs, ancestry, purpose, visited_refs)
}
pub(crate) fn fit_value_to_resolved_type_on_path<'a, P: PlaceholderKind, B: BindingAddress>(
    attr: &'a PatternAttributeType<Compiled>,
    value: &Classification<'_, P, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<Fit<'a>> {
    inspect_value_structure_on_path(attr, value.into(), defs, ancestry, purpose, visited_refs)
}
pub(crate) fn inspect_snapshot_state_structure<'a, B: BindingAddress>(
    attr: &'a PatternAttributeType<Compiled>,
    value: &crate::resource::SnapshotValue<crate::resource::NoPlaceholder, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    visited_refs: &mut Vec<&'a str>,
) -> Option<Fit<'a>> {
    inspect_value_structure_on_path_snapshot(
        attr,
        value,
        defs,
        ancestry,
        CanonicalizationPurpose::State,
        visited_refs,
    )
}
fn inspect_structure_with_defs_on_path<
    'a,
    'v,
    P: PlaceholderKind,
    B: BindingAddress,
    T: StructuralPending<'v, P, B>,
>(
    attr: &'a PatternAttributeType<Compiled>,
    value: ClassifiedRef<'_, 'v, P, B, T>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<Fit<'a>> {
    let resolution = resolve_refs_on_path(attr, defs, visited_refs).ok()?;
    let resolved = resolution.attr;
    let fit =
        inspect_value_structure_on_path(resolved, value, defs, ancestry, purpose, visited_refs);
    visited_refs.truncate(resolution.restore_len);
    fit
}

fn inspect_value_structure_on_path<
    'a,
    'v,
    P: PlaceholderKind,
    B: BindingAddress,
    T: StructuralPending<'v, P, B>,
>(
    attr: &'a PatternAttributeType<Compiled>,
    value: ClassifiedRef<'_, 'v, P, B, T>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<Fit<'a>> {
    use AttrTypeKind as AT;

    match &attr.kind {
        AT::UnloadedSchemaType(_) => return None,
        AT::Reference { .. }
        | AT::String { .. }
        | AT::ResourceHandle { .. }
        | AT::StringLiteralSet { .. }
        | AT::Int { .. }
        | AT::Float { .. }
        | AT::Bool
        | AT::Duration
        | AT::Enum { .. }
        | AT::List { .. }
        | AT::Map { .. }
        | AT::Struct { .. }
        | AT::Union(_)
        | AT::Ref(_) => {}
    }
    if let Some(inner) = value.protected_for_schema(&SchemaEvidenceAuthority(())) {
        return inner.validate(|evidence| {
            inspect_value_structure_on_path(
                attr,
                evidence,
                defs,
                ancestry.inside_secret(),
                purpose,
                visited_refs,
            )
        });
    }

    if let Some((value, default)) = value.coalesce() {
        let value_fit = inspect_structure_with_defs_on_path(
            attr,
            value,
            defs,
            ancestry,
            purpose,
            &mut Vec::new(),
        )?;
        let default_fit = inspect_structure_with_defs_on_path(
            attr,
            default,
            defs,
            ancestry,
            purpose,
            &mut Vec::new(),
        )?;
        let mut exactness = value_fit.exactness;
        exactness.combine(default_fit.exactness);
        return Some(Fit::with_kind(
            exactness,
            attr,
            FitKind::Coalesce {
                value: Arc::new(value_fit),
                default: Arc::new(default_fit),
            },
        ));
    }

    if let ClassifiedRef::Pending(pending) = value {
        if pending.arithmetic() {
            return match &attr.kind {
                AT::UnloadedSchemaType(_) => None,
                AT::Int { .. } => Some(Fit::with_kind(
                    FitExactness::EXACT,
                    attr,
                    FitKind::Deferred(pending.fit()),
                )),
                AT::Float { .. } => Some(Fit::with_kind(
                    FitExactness::COERCIBLE,
                    attr,
                    FitKind::Deferred(pending.fit()),
                )),
                AT::Union(members) => {
                    let selected = inspect_union_structure_on_path(
                        members.as_raw_slice(),
                        value,
                        defs,
                        ancestry,
                        purpose,
                        visited_refs,
                    )?;
                    let exactness = selected.fit.exactness;
                    Some(Fit::with_kind(
                        exactness,
                        attr,
                        FitKind::Union {
                            member: selected.member,
                            fit: Arc::new(selected.fit),
                        },
                    ))
                }
                AT::Ref(_) => unreachable!("fit dispatch received an unresolved Ref"),
                AT::Reference { .. }
                | AT::String { .. }
                | AT::ResourceHandle { .. }
                | AT::StringLiteralSet { .. }
                | AT::Bool
                | AT::Duration
                | AT::Enum { .. }
                | AT::List { .. }
                | AT::Map { .. }
                | AT::Struct { .. } => None,
            };
        }
        return Some(Fit::with_kind(
            FitExactness::EXACT,
            attr,
            FitKind::Deferred(pending.fit()),
        ));
    }
    match value {
        ClassifiedRef::Failed(_) => {
            return Some(Fit::with_kind(FitExactness::EXACT, attr, FitKind::Failed));
        }
        ClassifiedRef::Known(_) | ClassifiedRef::Shape(_) | ClassifiedRef::Pending(_) => {}
    }
    let concrete = value.concrete()?;

    match (&attr.kind, concrete) {
        (AT::Enum { identity, .. }, ConcreteValueRef::CanonicalEnum(canonical))
            if canonical.identity().same_type(identity) =>
        {
            Some(Fit::with_kind(
                FitExactness::EXACT,
                attr,
                FitKind::Enum {
                    canonical: canonical.clone(),
                    rewrite: false,
                },
            ))
        }
        (AT::Enum { identity, .. }, ConcreteValueRef::EnumIdentifier(raw)) => {
            let resolver = EnumValueResolver::with_defs(attr, defs);
            let canonical = if purpose.resolves_identifiers_as_state_text() {
                resolver.resolve_state_text(raw.as_str())
            } else if let Some(provider_name) = purpose.provider_config_name() {
                crate::value::resolve_provider_config_enum_identifier(
                    &resolver,
                    raw,
                    identity,
                    provider_name,
                )
            } else {
                resolver.resolve_raw(raw)
            }
            .ok()?;
            Some(Fit::with_kind(
                FitExactness::EXACT,
                attr,
                FitKind::Enum {
                    canonical,
                    rewrite: true,
                },
            ))
        }
        (AT::Enum { values, .. }, ConcreteValueRef::String(text))
            if purpose.accepts_enum_string(values.is_some()) =>
        {
            let canonical = EnumValueResolver::with_defs(attr, defs)
                .resolve_state_text(text.expose_plaintext())
                .ok()?;
            Some(Fit::with_kind(
                FitExactness::COERCIBLE,
                attr,
                FitKind::Enum {
                    canonical,
                    rewrite: purpose.canonicalizes_full_shape(),
                },
            ))
        }
        (
            AT::List {
                element_type,
                constraints,
                ordered: _ordered,
            },
            ConcreteValueRef::List(items),
        ) => {
            let mut exactness = FitExactness::EXACT;
            let mut item_fits = Vec::with_capacity(items.len());
            let mut cached = value.list()?.into_iter();
            for result in constraints.check(items.iter(), defs, ancestry, purpose, |_| {
                inspect_structure_with_defs_on_path(
                    element_type,
                    cached.next().expect("cached list membership"),
                    defs,
                    ancestry,
                    purpose,
                    &mut Vec::new(),
                )
            }) {
                let (_, child) = result.ok()?;
                let child = child?;
                exactness.combine(child.exactness);
                item_fits.push(child);
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::List(item_fits.into()),
            ))
        }
        (
            AT::List {
                element_type,
                constraints,
                ordered: _ordered,
            },
            ConcreteValueRef::StringList(items),
        ) => {
            let mut exactness = FitExactness::EXACT;
            let mut item_fits = Vec::with_capacity(items.len());
            let values = items
                .iter()
                .map(|item| Value::Concrete(ConcreteValue::String(item.clone())));
            for result in
                constraints.check(values, defs, ancestry, purpose, |item: &Value<P, B>| {
                    inspect_structure_with_defs_on_path(
                        element_type,
                        (&item
                            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                            .map(|proof| proof.into_classification())
                            .ok()?)
                            .into(),
                        defs,
                        ancestry,
                        purpose,
                        &mut Vec::new(),
                    )
                })
            {
                let (_, child) = result.ok()?;
                let child = child?;
                exactness.combine(child.exactness);
                item_fits.push(child);
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::StringList(item_fits.into()),
            ))
        }
        (
            AT::Map {
                key,
                value: value_type,
                constraints,
            },
            ConcreteValueRef::Map(map),
        ) => {
            constraints.check(map.len()).ok()?;
            let mut exactness = FitExactness::GENERIC_MAP;
            let mut entry_fits = Vec::with_capacity(map.len());
            let cached = value.map()?;
            for (map_key, _map_value) in map {
                let lifted_key: Value<P, B> = lift_map_key(key, map_key, defs);
                let key_fit = inspect_structure_with_defs_on_path(
                    key,
                    (&lifted_key
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                        .ok()?)
                        .into(),
                    defs,
                    ancestry,
                    purpose,
                    &mut Vec::new(),
                )?;
                exactness.combine(key_fit.exactness);
                let canonical_key = canonical_enum_key_from_fit(&key_fit);
                let value_fit = inspect_structure_with_defs_on_path(
                    value_type,
                    cached[map_key.as_str()],
                    defs,
                    ancestry,
                    purpose,
                    &mut Vec::new(),
                )?;
                exactness.combine(value_fit.exactness);
                entry_fits.push(MapEntryFit {
                    canonical_key,
                    value: value_fit,
                });
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::Map(entry_fits.into()),
            ))
        }
        (
            AT::Struct {
                fields,
                field_groups,
                ..
            },
            ConcreteValueRef::Map(map),
        ) => {
            for field in fields {
                if ancestry.effective_input_mode(field).is_required()
                    && !struct_field_is_present(fields, map, field, ancestry)
                {
                    return None;
                }
            }
            if purpose.validates_struct_assignments()
                && violated_struct_field_groups(fields, field_groups, map, ancestry)
                    .next()
                    .is_some()
            {
                return None;
            }

            let mut exactness = FitExactness::EXACT;
            let mut field_fits = Vec::with_capacity(map.len());
            let cached = value.map()?;
            for (input_name, _field_value) in map {
                let field = struct_field_for_key(fields, input_name, ancestry)?;
                if purpose.validates_struct_assignments()
                    && validate_struct_field_assignment(field, input_name, ancestry).is_some()
                {
                    return None;
                }
                let child = inspect_structure_with_defs_on_path(
                    &field.field_type,
                    cached[input_name.as_str()],
                    defs,
                    ancestry.descend(field),
                    purpose,
                    &mut Vec::new(),
                )?;
                exactness.combine(child.exactness);
                field_fits.push(child);
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::Struct(field_fits.into()),
            ))
        }
        (AT::Union(members), _) => {
            let selected = inspect_union_structure_on_path(
                members.as_raw_slice(),
                value,
                defs,
                ancestry,
                purpose,
                visited_refs,
            )?;
            let exactness = selected.fit.exactness;
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::Union {
                    member: selected.member,
                    fit: Arc::new(selected.fit),
                },
            ))
        }
        (AT::Ref(_), _) => unreachable!("fit dispatch received an unresolved Ref"),
        (
            AT::Reference { .. }
            | AT::String { .. }
            | AT::ResourceHandle { .. }
            | AT::StringLiteralSet { .. }
            | AT::Int { .. }
            | AT::Float { .. }
            | AT::Bool
            | AT::Duration,
            _,
        ) => {
            attr.inspect_primitive(concrete).ok()?;
            let exactness = match value_validation::scalar_value_kind_fit(attr, concrete) {
                Some(fit) => fit.exactness()?,
                None => FitExactness::EXACT,
            };
            Some(Fit::with_kind(exactness, attr, FitKind::PassThrough))
        }
        _ => None,
    }
}

fn inspect_union_structure_on_path<
    'a,
    'v,
    P: PlaceholderKind,
    B: BindingAddress,
    T: StructuralPending<'v, P, B>,
>(
    members: &'a [PatternAttributeType<Compiled>],
    value: ClassifiedRef<'_, 'v, P, B, T>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<UnionFit<'a>> {
    let mut best: Option<UnionFit<'a>> = None;
    for member in members {
        let Some(fit) = inspect_structure_with_defs_on_path(
            member,
            value,
            defs,
            ancestry,
            purpose,
            visited_refs,
        ) else {
            continue;
        };
        if best.as_ref().is_none_or(|current| fit > current.fit) {
            best = Some(UnionFit { member, fit });
        }
        if best
            .as_ref()
            .is_some_and(|selected| selected.fit.exactness.is_maximal())
        {
            break;
        }
    }
    best
}

fn inspect_structure_with_defs_on_path_snapshot<'a, P: PlaceholderKind, B: BindingAddress>(
    attr: &'a PatternAttributeType<Compiled>,
    value: &crate::resource::SnapshotValue<P, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<Fit<'a>> {
    let resolution = resolve_refs_on_path(attr, defs, visited_refs).ok()?;
    let resolved = resolution.attr;
    let fit = inspect_value_structure_on_path_snapshot(
        resolved,
        value,
        defs,
        ancestry,
        purpose,
        visited_refs,
    );
    visited_refs.truncate(resolution.restore_len);
    fit
}

fn inspect_value_structure_on_path_snapshot<'a, P: PlaceholderKind, B: BindingAddress>(
    attr: &'a PatternAttributeType<Compiled>,
    value: &crate::resource::SnapshotValue<P, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<Fit<'a>> {
    use AttrTypeKind as AT;

    match &attr.kind {
        AT::UnloadedSchemaType(_) => return None,
        AT::Reference { .. }
        | AT::String { .. }
        | AT::ResourceHandle { .. }
        | AT::StringLiteralSet { .. }
        | AT::Int { .. }
        | AT::Float { .. }
        | AT::Bool
        | AT::Duration
        | AT::Enum { .. }
        | AT::List { .. }
        | AT::Map { .. }
        | AT::Struct { .. }
        | AT::Union(_)
        | AT::Ref(_) => {}
    }
    if let Value::Deferred(DeferredValue::Secret(inner)) = value {
        let inner = inner
            .value()
            .try_project_plaintext(|value| {
                inspect_value_structure_on_path_snapshot(
                    attr,
                    value,
                    defs,
                    ancestry.inside_secret(),
                    purpose,
                    visited_refs,
                )
                .ok_or(())
            })
            .ok()?;
        let exactness = inner.exactness;
        return Some(Fit::with_kind(
            exactness,
            attr,
            FitKind::Secret(Arc::new(inner)),
        ));
    }

    if let Value::Deferred(DeferredValue::Coalesce { value, default }) = value {
        let value_fit = inspect_structure_with_defs_on_path_snapshot(
            attr,
            value,
            defs,
            ancestry,
            purpose,
            &mut Vec::new(),
        )?;
        let default_fit = inspect_structure_with_defs_on_path_snapshot(
            attr,
            default,
            defs,
            ancestry,
            purpose,
            &mut Vec::new(),
        )?;
        let mut exactness = value_fit.exactness;
        exactness.combine(default_fit.exactness);
        return Some(Fit::with_kind(
            exactness,
            attr,
            FitKind::Coalesce {
                value: Arc::new(value_fit),
                default: Arc::new(default_fit),
            },
        ));
    }

    if matches!(value, Value::Deferred(DeferredValue::IntegerArithmetic(_))) {
        return match &attr.kind {
            AT::UnloadedSchemaType(_) => None,
            AT::Int { .. } => Some(Fit::with_kind(
                FitExactness::EXACT,
                attr,
                FitKind::HistoricalOpaque,
            )),
            AT::Float { .. } => Some(Fit::with_kind(
                FitExactness::COERCIBLE,
                attr,
                FitKind::HistoricalOpaque,
            )),
            AT::Union(members) => {
                let selected = inspect_union_structure_on_path_snapshot(
                    members.as_raw_slice(),
                    value,
                    defs,
                    ancestry,
                    purpose,
                    visited_refs,
                )?;
                let exactness = selected.fit.exactness;
                Some(Fit::with_kind(
                    exactness,
                    attr,
                    FitKind::Union {
                        member: selected.member,
                        fit: Arc::new(selected.fit),
                    },
                ))
            }
            AT::Ref(_) => unreachable!("fit dispatch received an unresolved Ref"),
            AT::Reference { .. }
            | AT::String { .. }
            | AT::ResourceHandle { .. }
            | AT::StringLiteralSet { .. }
            | AT::Bool
            | AT::Duration
            | AT::Enum { .. }
            | AT::List { .. }
            | AT::Map { .. }
            | AT::Struct { .. } => None,
        };
    }

    let Some(concrete) = value.as_concrete() else {
        return Some(Fit::with_kind(
            FitExactness::EXACT,
            attr,
            FitKind::HistoricalOpaque,
        ));
    };

    match (&attr.kind, concrete) {
        (AT::Enum { identity, .. }, ConcreteValueRef::CanonicalEnum(canonical))
            if canonical.identity().same_type(identity) =>
        {
            Some(Fit::with_kind(
                FitExactness::EXACT,
                attr,
                FitKind::Enum {
                    canonical: canonical.clone(),
                    rewrite: false,
                },
            ))
        }
        (AT::Enum { identity, .. }, ConcreteValueRef::EnumIdentifier(raw)) => {
            let resolver = EnumValueResolver::with_defs(attr, defs);
            let canonical = if purpose.resolves_identifiers_as_state_text() {
                resolver.resolve_state_text(raw.as_str())
            } else if let Some(provider_name) = purpose.provider_config_name() {
                crate::value::resolve_provider_config_enum_identifier(
                    &resolver,
                    raw,
                    identity,
                    provider_name,
                )
            } else {
                resolver.resolve_raw(raw)
            }
            .ok()?;
            Some(Fit::with_kind(
                FitExactness::EXACT,
                attr,
                FitKind::Enum {
                    canonical,
                    rewrite: true,
                },
            ))
        }
        (AT::Enum { values, .. }, ConcreteValueRef::String(text))
            if purpose.accepts_enum_string(values.is_some()) =>
        {
            let canonical = EnumValueResolver::with_defs(attr, defs)
                .resolve_state_text(text.expose_plaintext())
                .ok()?;
            Some(Fit::with_kind(
                FitExactness::COERCIBLE,
                attr,
                FitKind::Enum {
                    canonical,
                    rewrite: purpose.canonicalizes_full_shape(),
                },
            ))
        }
        (
            AT::List {
                element_type,
                constraints,
                ordered: _ordered,
            },
            ConcreteValueRef::List(items),
        ) => {
            let mut exactness = FitExactness::EXACT;
            let mut item_fits = Vec::with_capacity(items.len());
            for result in constraints.check(items.iter(), defs, ancestry, purpose, |item| {
                inspect_structure_with_defs_on_path_snapshot(
                    element_type,
                    item,
                    defs,
                    ancestry,
                    purpose,
                    &mut Vec::new(),
                )
            }) {
                let (_, child) = result.ok()?;
                let child = child?;
                exactness.combine(child.exactness);
                item_fits.push(child);
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::List(item_fits.into()),
            ))
        }
        (
            AT::List {
                element_type,
                constraints,
                ordered: _ordered,
            },
            ConcreteValueRef::StringList(items),
        ) => {
            let mut exactness = FitExactness::EXACT;
            let mut item_fits = Vec::with_capacity(items.len());
            let values = items
                .iter()
                .map(|item| Value::Concrete(ConcreteValue::String(item.clone())));
            for result in constraints.check(
                values,
                defs,
                ancestry,
                purpose,
                |item: &crate::resource::SnapshotValue<P, B>| {
                    inspect_structure_with_defs_on_path_snapshot(
                        element_type,
                        item,
                        defs,
                        ancestry,
                        purpose,
                        &mut Vec::new(),
                    )
                },
            ) {
                let (_, child) = result.ok()?;
                let child = child?;
                exactness.combine(child.exactness);
                item_fits.push(child);
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::StringList(item_fits.into()),
            ))
        }
        (
            AT::Map {
                key,
                value: value_type,
                constraints,
            },
            ConcreteValueRef::Map(map),
        ) => {
            constraints.check(map.len()).ok()?;
            let mut exactness = FitExactness::GENERIC_MAP;
            let mut entry_fits = Vec::with_capacity(map.len());
            for (map_key, map_value) in map {
                let lifted_key: crate::resource::SnapshotValue<P, B> =
                    lift_map_key(key, map_key, defs);
                let key_fit = inspect_structure_with_defs_on_path_snapshot(
                    key,
                    &lifted_key,
                    defs,
                    ancestry,
                    purpose,
                    &mut Vec::new(),
                )?;
                exactness.combine(key_fit.exactness);
                let canonical_key = canonical_enum_key_from_fit(&key_fit);
                let value_fit = inspect_structure_with_defs_on_path_snapshot(
                    value_type,
                    map_value,
                    defs,
                    ancestry,
                    purpose,
                    &mut Vec::new(),
                )?;
                exactness.combine(value_fit.exactness);
                entry_fits.push(MapEntryFit {
                    canonical_key,
                    value: value_fit,
                });
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::Map(entry_fits.into()),
            ))
        }
        (
            AT::Struct {
                fields,
                field_groups,
                ..
            },
            ConcreteValueRef::Map(map),
        ) => {
            for field in fields {
                if ancestry.effective_input_mode(field).is_required()
                    && !struct_field_is_present(fields, map, field, ancestry)
                {
                    return None;
                }
            }
            if purpose.validates_struct_assignments()
                && violated_struct_field_groups(fields, field_groups, map, ancestry)
                    .next()
                    .is_some()
            {
                return None;
            }

            let mut exactness = FitExactness::EXACT;
            let mut field_fits = Vec::with_capacity(map.len());
            for (input_name, field_value) in map {
                let field = struct_field_for_key(fields, input_name, ancestry)?;
                if purpose.validates_struct_assignments()
                    && validate_struct_field_assignment(field, input_name, ancestry).is_some()
                {
                    return None;
                }
                let child = inspect_structure_with_defs_on_path_snapshot(
                    &field.field_type,
                    field_value,
                    defs,
                    ancestry.descend(field),
                    purpose,
                    &mut Vec::new(),
                )?;
                exactness.combine(child.exactness);
                field_fits.push(child);
            }
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::Struct(field_fits.into()),
            ))
        }
        (AT::Union(members), _) => {
            let selected = inspect_union_structure_on_path_snapshot(
                members.as_raw_slice(),
                value,
                defs,
                ancestry,
                purpose,
                visited_refs,
            )?;
            let exactness = selected.fit.exactness;
            Some(Fit::with_kind(
                exactness,
                attr,
                FitKind::Union {
                    member: selected.member,
                    fit: Arc::new(selected.fit),
                },
            ))
        }
        (AT::Ref(_), _) => unreachable!("fit dispatch received an unresolved Ref"),
        (
            AT::Reference { .. }
            | AT::String { .. }
            | AT::ResourceHandle { .. }
            | AT::StringLiteralSet { .. }
            | AT::Int { .. }
            | AT::Float { .. }
            | AT::Bool
            | AT::Duration,
            _,
        ) => {
            attr.inspect_primitive(concrete).ok()?;
            let exactness = match value_validation::scalar_value_kind_fit(attr, concrete) {
                Some(fit) => fit.exactness()?,
                None => FitExactness::EXACT,
            };
            Some(Fit::with_kind(exactness, attr, FitKind::PassThrough))
        }
        _ => None,
    }
}

fn inspect_union_structure_on_path_snapshot<'a, P: PlaceholderKind, B: BindingAddress>(
    members: &'a [PatternAttributeType<Compiled>],
    value: &crate::resource::SnapshotValue<P, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    purpose: CanonicalizationPurpose<'_>,
    visited_refs: &mut Vec<&'a str>,
) -> Option<UnionFit<'a>> {
    let mut best: Option<UnionFit<'a>> = None;
    for member in members {
        let Some(fit) = inspect_structure_with_defs_on_path_snapshot(
            member,
            value,
            defs,
            ancestry,
            purpose,
            visited_refs,
        ) else {
            continue;
        };
        if best.as_ref().is_none_or(|current| fit > current.fit) {
            best = Some(UnionFit { member, fit });
        }
        if best
            .as_ref()
            .is_some_and(|selected| selected.fit.exactness.is_maximal())
        {
            break;
        }
    }
    best
}

/// Total ordering used only after every Union member rejects, to choose the
/// member error that best explains the supplied shape.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UnionFailureRank(u32);

impl UnionFailureRank {
    const NO_MATCH: Self = Self(0);
    const SAME_CONSTRUCTOR: Self = Self(80);
    const MAP_TO_STRUCT: Self = Self(100);

    fn is_match(self) -> bool {
        self != Self::NO_MATCH
    }

    fn list_with_inner(inner: Self) -> Self {
        Self(Self::SAME_CONSTRUCTOR.0 + inner.0 / 2)
    }
}

/// Exact supplied keys recognized by one closed-Struct Union arm.
///
/// The set is intentionally opaque: diagnostic selection reasons about field
/// identity and emptiness, never cardinality. It therefore cannot be compared
/// with [`UnionFailureRank`] or accidentally used as its numeric bonus.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecognizedStructFields(IndexSet<String>);

impl RecognizedStructFields {
    fn new<P: PlaceholderKind, B: BindingAddress>(
        fields: &IndexedStructFields<Compiled>,
        map: &IndexMap<String, Value<P, B>>,
        ancestry: FieldAncestry,
    ) -> Self {
        Self(
            map.keys()
                .filter(|field| struct_field_for_key(fields, field, ancestry).is_some())
                .cloned()
                .collect(),
        )
    }

    fn union<'a>(sets: impl Iterator<Item = &'a Self>) -> Self {
        let mut union = IndexSet::new();
        for set in sets {
            union.extend(set.0.iter().cloned());
        }
        Self(union)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn contains(&self, field: &str) -> bool {
        self.0.contains(field)
    }
}

/// Diagnostic equivalence axis carried by the shared structural judgement.
///
/// Unlike [`UnionFailureRank`], this type has no ordering. A Struct match
/// retains the actual recognized-field set so validation can distinguish one
/// uniquely relevant arm from multiple co-equal alternatives without reducing
/// those sets to counts.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UnionDiagnosticIdentity {
    ClosedStruct(RecognizedStructFields),
    OtherShape,
}

/// Shape judgement used exclusively for failure attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnionMemberJudgement {
    failure_rank: UnionFailureRank,
    diagnostic_identity: UnionDiagnosticIdentity,
}

impl UnionMemberJudgement {
    fn no_match() -> Self {
        Self::other_shape(UnionFailureRank::NO_MATCH)
    }

    fn other_shape(failure_rank: UnionFailureRank) -> Self {
        Self {
            failure_rank,
            diagnostic_identity: UnionDiagnosticIdentity::OtherShape,
        }
    }
}

/// Judge a Union member against a runtime value once, preserving both facts
/// its consumers need: the pre-#3754 structural rank and, for a closed Struct,
/// the exact supplied keys that arm recognizes.
///
/// The failure rank keeps #2219's tiers unchanged: Map↔Struct is 100,
/// same-constructor matches are 80, List peeks at its first element, nested
/// Union takes its best inner rank, and unrelated shapes are zero. Refined
/// primitives retain their declared primitive constructor. Callers that need
/// one member, such as canonicalization's closest-member selector, retain the
/// declaration-order strict-max tie-break. Diagnostic selection preserves all
/// co-maximal failures instead.
fn union_member_judgement_on_path<'a, P: PlaceholderKind, B: BindingAddress>(
    member: &'a PatternAttributeType<Compiled>,
    value: ConcreteValueRef<'_, P, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    visited_refs: &mut Vec<&'a str>,
) -> UnionMemberJudgement {
    use AttrTypeKind as AT;
    let Ok(resolution) = resolve_refs_on_path(member, defs, visited_refs) else {
        return UnionMemberJudgement::no_match();
    };
    let member = resolution.attr;
    let judgement = match (&member.kind, value) {
        (AT::UnloadedSchemaType(_), _) => UnionMemberJudgement::no_match(),
        // Map↔Struct: preserve the original flat rank. Field recognition is
        // diagnostic identity, not a numeric ordering bonus.
        (AT::Struct { fields, .. }, ConcreteValueRef::Map(map)) => UnionMemberJudgement {
            failure_rank: UnionFailureRank::MAP_TO_STRUCT,
            diagnostic_identity: UnionDiagnosticIdentity::ClosedStruct(
                RecognizedStructFields::new(fields, map, ancestry),
            ),
        },
        // Same-constructor match — second tier.
        (AT::Map { .. }, ConcreteValueRef::Map(_))
        | (AT::String { .. }, ConcreteValueRef::String(_))
        | (AT::StringLiteralSet { .. }, ConcreteValueRef::String(_))
        | (AT::Int { .. }, ConcreteValueRef::Int(_))
        | (AT::Float { .. }, ConcreteValueRef::Float(_))
        | (AT::Bool, ConcreteValueRef::Bool(_)) => {
            UnionMemberJudgement::other_shape(UnionFailureRank::SAME_CONSTRUCTOR)
        }
        // Enum is string-shaped for diagnostics even when membership fails:
        // this preserves InvalidEnumVariant / StringLiteralExpectedEnum and
        // their valid-value suggestions when no Union arm accepts.
        (AT::Enum { .. }, ConcreteValueRef::String(_))
        | (AT::Enum { .. }, ConcreteValueRef::EnumIdentifier(_))
        | (AT::Enum { .. }, ConcreteValueRef::CanonicalEnum(_)) => {
            UnionMemberJudgement::other_shape(UnionFailureRank::SAME_CONSTRUCTOR)
        }
        // List↔List: peek at the first element's structural match
        // against the member's inner type so `List<Struct>` outranks
        // `List<String>` for an input like `[{...}]`. Numeric tiers can
        // cross under nesting: `List<Struct>` ranks 130, above the direct
        // Map↔Struct rank 100. This is safe because an outer List value gives
        // a direct Struct arm rank zero; only List arms compete at that outer
        // shape. Halving bounds arbitrarily deep List recursion below 160
        // while preserving the pre-#3754 ordering. Empty lists fall back to
        // the bare same-constructor rank.
        // Inner peek requires
        // re-projecting the first element through `as_concrete()` —
        // a deferred element contributes no bonus (the projection
        // returns `None`). List descent consumes one value level, matching
        // The ancestry-aware validator's fresh-path element recursion;
        // retaining an
        // outer Union alias here would make selection disagree with validation.
        (
            AT::List {
                element_type: inner,
                ..
            },
            ConcreteValueRef::List(items),
        ) => {
            let inner_rank = items
                .first()
                .and_then(|first| first.as_concrete())
                .map(|first| {
                    let mut element_path = Vec::new();
                    union_member_judgement_on_path(inner, first, defs, ancestry, &mut element_path)
                        .failure_rank
                })
                .unwrap_or(UnionFailureRank::NO_MATCH);
            UnionMemberJudgement::other_shape(UnionFailureRank::list_with_inner(inner_rank))
        }
        // Nested Union: recurse and retain the first best inner judgement.
        (AT::Union(inner), v) => inner
            .as_raw_slice()
            .iter()
            .map(|member| union_member_judgement_on_path(member, v, defs, ancestry, visited_refs))
            .reduce(|best, candidate| {
                if candidate.failure_rank > best.failure_rank {
                    candidate
                } else {
                    best
                }
            })
            .unwrap_or_else(UnionMemberJudgement::no_match),
        _ => UnionMemberJudgement::no_match(),
    };
    visited_refs.truncate(resolution.restore_len);
    judgement
}

struct UnionMemberFailure {
    primary: diagnostic::PrimaryValueFinding,
    diagnostic_identity: UnionDiagnosticIdentity,
}

/// A non-empty set of failures in the best structural tier.
///
/// This accumulator never selects the first member as a fallback. Its complete
/// contents are either consumed by the closed-Struct diagnostic from #3754 or
/// passed to [`UnionArmFailures`], which owns deduplication and the at-least-two
/// invariant for general Union diagnostics.
struct BestUnionMemberFailures {
    failure_rank: UnionFailureRank,
    first: UnionMemberFailure,
    tied: Vec<UnionMemberFailure>,
}

impl BestUnionMemberFailures {
    fn new(failure_rank: UnionFailureRank, first: UnionMemberFailure) -> Self {
        Self {
            failure_rank,
            first,
            tied: Vec::new(),
        }
    }

    fn into_finding<P: PlaceholderKind, B: BindingAddress>(
        self,
        path: &FieldPath,
        value: ConcreteValueRef<'_, P, B>,
        members: UnionMembers<'_, Compiled>,
        ancestry: FieldAncestry,
    ) -> diagnostic::PrimaryValueFinding {
        let BestUnionMemberFailures {
            failure_rank: _,
            first,
            tied,
        } = self;

        let struct_context = if let ConcreteValueRef::Map(map) = value
            && !tied.is_empty()
            && let Some(alternatives) = describe_struct_union_members(members, ancestry)
            && std::iter::once(&first).chain(&tied).all(|failure| {
                matches!(
                    &failure.diagnostic_identity,
                    UnionDiagnosticIdentity::ClosedStruct(_)
                )
            }) {
            Some((map, alternatives))
        } else {
            None
        };

        let Some((map, alternatives)) = struct_context else {
            let primary = first.primary.clone();
            return primary.union_error(path, TypeError::from_union_member_failures(first, tied));
        };
        let mut failures = Vec::with_capacity(tied.len() + 1);
        failures.push(first);
        failures.extend(tied);

        // A Struct arm that otherwise fits but fails its own field-group
        // contract is more specific than the closed-Struct shape summary.
        // In particular, the summary must not advertise an empty form for an
        // arm whose group rejects `{}`. Preserve a sole group-only failure;
        // if several arms fail this way, retain the ordinary multi-arm error
        // instead of constructing an impossible-form suggestion.
        let group_failure_indices = failures
            .iter()
            .enumerate()
            .filter_map(|(index, failure)| {
                matches!(
                    failure.primary.error(),
                    TypeError::FieldGroupViolation { .. }
                )
                .then_some(index)
            })
            .collect::<Vec<_>>();
        if let [index] = group_failure_indices.as_slice() {
            return failures.swap_remove(*index).primary.in_container(path);
        }
        if !group_failure_indices.is_empty() {
            let first = failures.remove(0);
            let primary = first.primary.clone();
            return primary
                .union_error(path, TypeError::from_union_member_failures(first, failures));
        }

        // One non-empty recognized-field identity is a unique relevant arm,
        // even though every Struct shares the same canonical rank. Preserve
        // that member's detailed error verbatim (`{ days = "x" }`). Empty
        // identities are background alternatives, not competitors. Zero or
        // multiple non-empty identities require a Union-level diagnostic.
        let mut sole_non_empty = None;
        let mut non_empty_count = 0;
        for (index, failure) in failures.iter().enumerate() {
            let UnionDiagnosticIdentity::ClosedStruct(fields) = &failure.diagnostic_identity else {
                unreachable!("non-Struct identity rejected above")
            };
            if !fields.is_empty() {
                non_empty_count += 1;
                sole_non_empty = Some(index);
            }
        }
        if non_empty_count == 1 {
            return failures
                .swap_remove(sole_non_empty.expect("one non-empty identity has an index"))
                .primary
                .in_container(path);
        }

        let recognizable_fields = RecognizedStructFields::union(failures.iter().map(|failure| {
            let UnionDiagnosticIdentity::ClosedStruct(fields) = &failure.diagnostic_identity else {
                unreachable!("non-Struct identity rejected above")
            };
            fields
        }));
        let one_alternative_accepts_all_recognizable_fields = failures.iter().any(|failure| {
            let UnionDiagnosticIdentity::ClosedStruct(fields) = &failure.diagnostic_identity else {
                unreachable!("non-Struct identity rejected above")
            };
            fields == &recognizable_fields
        });
        let reason = if !recognizable_fields.is_empty()
            && !one_alternative_accepts_all_recognizable_fields
        {
            UnionStructMismatchReason::ConflictingAlternatives
        } else {
            let unrecognized_fields = map
                .keys()
                .filter(|supplied| !recognizable_fields.contains(supplied))
                .cloned()
                .collect();
            UnionStructMismatchReason::NoAlternativeSatisfied {
                unrecognized_fields,
            }
        };

        diagnostic::PrimaryValueFinding::new(
            path.clone(),
            TypeError::UnionStructMismatch {
                reason,
                supplied_fields: map.keys().cloned().collect(),
                alternatives,
            },
        )
    }
}

fn describe_struct_union_members(
    members: UnionMembers<'_, Compiled>,
    ancestry: FieldAncestry,
) -> Option<Vec<UnionStructAlternative>> {
    members
        .iter()
        .map(|member| {
            let member = member?.as_attr();
            let AttrTypeKind::Struct { name, fields, .. } = &member.kind else {
                return None;
            };
            let mut accepted_fields = Vec::with_capacity(fields.len() * 2);
            for field in fields {
                accepted_fields.push(field.name.clone());
                if let Some(block_name) = ancestry.block_name(field)
                    && !accepted_fields.iter().any(|name| name == block_name)
                {
                    accepted_fields.push(block_name.to_string());
                }
            }
            let required_fields = fields
                .iter()
                .filter(|field| ancestry.effective_input_mode(field).is_required())
                .map(|field| field.name.clone())
                .collect();
            Some(UnionStructAlternative {
                name: name.clone(),
                canonical_fields: fields.iter().map(|field| field.name.clone()).collect(),
                accepted_fields,
                required_fields,
            })
        })
        .collect()
}

/// Pick the shape-closest Union member for strict failure canonicalization.
///
/// This is intentionally separate from fit: it is reachable only after every
/// member returned `None`, and exists so provider-output enum failures retain
/// the same leaf error as a non-Union enum. It uses the established diagnostic
/// rank and declaration-order tie break without turning shape into acceptance.
pub(crate) fn closest_union_member_for_value_on_path<'a, P: PlaceholderKind, B: BindingAddress>(
    union: &'a PatternAttributeType<Compiled>,
    value: ConcreteValueRef<'_, P, B>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ancestry: FieldAncestry,
    visited_refs: &mut Vec<&'a str>,
) -> Option<&'a CompiledAttributeType> {
    let AttrTypeKind::Union(members) = &union.kind else {
        return None;
    };

    let mut best: Option<(UnionFailureRank, &'a CompiledAttributeType)> = None;
    for member in members.as_raw_slice() {
        let rank = union_member_judgement_on_path(member, value, defs, ancestry, visited_refs)
            .failure_rank;
        if rank.is_match() && best.is_none_or(|(current, _)| rank > current) {
            best = Some((rank, member));
        }
    }

    let (_, member) = best?;
    resolve_refs_on_path(member, defs, visited_refs)
        .ok()
        .map(|resolution| resolution.attr)
}

/// Resolve one host value-map key to its canonical [`StructField`].
///
/// Host maps use the DSL/schema name or its `block_name` syntax alias.
/// `provider_name` is transport metadata and is deliberately not a host-map
/// key. The reverse walk preserves the former accepted-field map's last-entry
/// behavior if a malformed schema declares colliding aliases.
///
/// Fit, validation, diagnostics, and canonicalization all call this helper so
/// accepted-key semantics cannot drift (#2214, #3877).
pub(crate) fn struct_field_for_key<'a>(
    fields: &'a IndexedStructFields<Compiled>,
    key: &str,
    ancestry: FieldAncestry,
) -> Option<&'a CompiledStructField> {
    fields.authored_field(key, |field| ancestry.block_name(field) == Some(key))
}

fn struct_field_is_present<P: crate::resource::ValueKind, B: BindingAddress>(
    fields: &IndexedStructFields<Compiled>,
    map: &IndexMap<String, Value<P, B>>,
    expected: &CompiledStructField,
    ancestry: FieldAncestry,
) -> bool {
    std::iter::once(expected.name.as_str())
        .chain(ancestry.block_name(expected))
        .any(|key| {
            map.contains_key(key)
                && struct_field_for_key(fields, key, ancestry)
                    .is_some_and(|found| std::ptr::eq(found, expected))
        })
}

fn violated_struct_field_groups<'a, P: crate::resource::ValueKind, B: BindingAddress>(
    fields: &'a IndexedStructFields<Compiled>,
    field_groups: &'a [FieldGroup],
    map: &'a IndexMap<String, Value<P, B>>,
    ancestry: FieldAncestry,
) -> impl Iterator<Item = &'a FieldGroup> {
    field_groups.iter().filter(move |group| {
        let present = group
            .fields()
            .iter()
            .filter(|name| {
                fields
                    .field(name)
                    .is_some_and(|field| struct_field_is_present(fields, map, field, ancestry))
            })
            .count();
        !group.is_satisfied_by_count(present)
    })
}

/// Reject an assignment that targets provider-populated struct data.
///
/// The value validator calls this gate before type-checking the field value,
/// keeping writability precedence identical in its primary and collected errors.
fn validate_struct_field_assignment(
    field: &CompiledStructField,
    input_name: &str,
    ancestry: FieldAncestry,
) -> Option<TypeError> {
    ancestry
        .effective_input_mode(field)
        .is_provider_populated()
        .then(|| TypeError::ReadOnlyAttribute {
            name: input_name.to_string(),
        })
}

fn i64_range_contains(
    source: Option<&(Option<i64>, Option<i64>)>,
    sink: Option<&(Option<i64>, Option<i64>)>,
) -> bool {
    let Some((s_min, s_max)) = source else {
        return matches!(sink, None | Some((None, None)));
    };
    let Some((k_min, k_max)) = sink else {
        return true;
    };
    let s_min = s_min.unwrap_or(i64::MIN);
    let s_max = s_max.unwrap_or(i64::MAX);
    let k_min = k_min.unwrap_or(i64::MIN);
    let k_max = k_max.unwrap_or(i64::MAX);
    k_min <= s_min && s_max <= k_max
}

fn f64_range_contains(
    source: Option<&(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
    sink: Option<&(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
) -> bool {
    let Some((s_min, s_max)) = source else {
        return matches!(sink, None | Some((None, None)));
    };
    let Some((k_min, k_max)) = sink else {
        return true;
    };
    let min_contained = k_min.is_none_or(|min| s_min.is_some_and(|source| min <= source));
    let max_contained = k_max.is_none_or(|max| s_max.is_some_and(|source| source <= max));
    min_contained && max_contained
}

fn i64_range_assignable_to_f64(
    source: Option<&(Option<i64>, Option<i64>)>,
    sink: Option<&(Option<crate::FiniteF64>, Option<crate::FiniteF64>)>,
) -> bool {
    let Some((source_min, source_max)) = source else {
        return matches!(sink, None | Some((None, None)));
    };
    let Some((sink_min, sink_max)) = sink else {
        return true;
    };
    let source_min = source_min.unwrap_or(i64::MIN);
    let source_max = source_max.unwrap_or(i64::MAX);
    let min_contained = sink_min.is_none_or(|bound| {
        matches!(
            compare_int_float(source_min, bound),
            Ordering::Greater | Ordering::Equal
        )
    });
    let max_contained = sink_max.is_none_or(|bound| {
        matches!(
            compare_int_float(source_max, bound),
            Ordering::Less | Ordering::Equal
        )
    });
    min_contained && max_contained
}

impl<R: PatternForm> fmt::Display for PatternAttributeType<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.type_name())
    }
}

fn custom_display_name(
    identity: Option<&TypeIdentity>,
    has_pattern: bool,
    length: Option<(Option<u64>, Option<u64>)>,
) -> String {
    if let Some(id) = identity {
        return id.to_string();
    }
    let mut s = String::from("String");
    let has_length = length.is_some();
    if has_pattern || has_length {
        s.push('(');
        if has_pattern {
            s.push_str("pattern");
        }
        if let Some((min, max)) = length {
            if has_pattern {
                s.push_str(", ");
            }
            s.push_str(&format!(
                "len: {}",
                length_display(min.as_ref(), max.as_ref())
            ));
        }
        s.push(')');
    }
    s
}

fn length_display(min: Option<&u64>, max: Option<&u64>) -> String {
    match (min, max) {
        (Some(lo), Some(hi)) => format!("{}..={}", lo, hi),
        (Some(lo), None) => format!("{}..", lo),
        (None, Some(hi)) => format!("..={}", hi),
        (None, None) => "..".to_string(),
    }
}

pub(crate) fn enum_value_matches(input: &str, expected: &str) -> bool {
    input == expected
        || input.eq_ignore_ascii_case(expected)
        || input.replace('_', "-").eq_ignore_ascii_case(expected)
}

fn enum_expected_variants(
    namespace: Option<&str>,
    type_name: &str,
    values: &[String],
    dsl_aliases: &[(String, String)],
) -> Vec<ExpectedEnumVariant> {
    let dsl_map = DslMap::new(dsl_aliases, None);
    let mut expected = Vec::new();
    let mut seen_values = HashSet::new();
    let mut canonical_dsl_values = HashSet::new();

    for value in values {
        let dsl_value = dsl_map.dsl_for(value);
        let owned = dsl_value.into_owned();
        canonical_dsl_values.insert(owned.clone());
        if !seen_values.contains(&owned) {
            expected.push(ExpectedEnumVariant::from_namespaced(
                namespace, type_name, &owned, false,
            ));
            seen_values.insert(owned);
        }
    }

    for (_api, dsl_value) in dsl_aliases {
        if !canonical_dsl_values.contains(dsl_value) && seen_values.insert(dsl_value.clone()) {
            expected.push(ExpectedEnumVariant::from_namespaced(
                namespace, type_name, dsl_value, true,
            ));
        }
    }

    expected
}

fn join_expected(expected: &[ExpectedEnumVariant]) -> String {
    expected
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) const SECRET_VALUE_MASK: &str = "(secret)";

fn format_string_literal_expected_enum(
    user_typed: &DiagnosticValue,
    attribute: Option<&str>,
    type_name: &str,
    expected: &[ExpectedEnumVariant],
    extra_message: Option<&ProviderValidation>,
) -> String {
    let target = match attribute {
        Some(a) => format!("'{}' ({})", a, type_name),
        None => type_name.to_string(),
    };
    // When `expected` is empty (Custom-namespaced reshape path) the
    // validator's own message stands in for the variants list, so the
    // tail reads "Use one of: <validator message>" — byte-identical to
    // the pre-#2220 string-vec rendering.
    let tail = if expected.is_empty() {
        extra_message.map(ToString::to_string).unwrap_or_default()
    } else {
        join_expected(expected)
    };
    let user_typed = user_typed.render_string_literal();
    format!(
        "{} expects an enum identifier, got a string literal {}. Use one of: {}",
        target, user_typed, tail
    )
}

/// Render the `InvalidEnumVariant` message with the richest available
/// context. Presence of `attribute` and `type_name` is independent — both,
/// either, or neither may be set. `expected` is rendered as-is; callers are
/// responsible for passing fully-qualified variants for namespaced enums.
fn format_invalid_enum(
    value: &DiagnosticValue,
    value_kind: InvalidEnumValueKind,
    attribute: Option<&str>,
    type_name: Option<&str>,
    expected: &[ExpectedEnumVariant],
) -> String {
    let suggestion = value.as_plain().and_then(|value| {
        let input = value.rsplit('.').next().unwrap_or(value);
        let names = |is_alias| {
            expected
                .iter()
                .filter(move |candidate| candidate.is_alias == is_alias)
                .map(|candidate| candidate.value.0.as_str())
                .collect::<Vec<_>>()
        };
        let suggested = suggest_similar_name(input, &names(false), &names(true))?;
        expected
            .iter()
            .find(|candidate| candidate.value.0 == suggested)
            .map(ToString::to_string)
    });
    let value = value.render_enum_value(value_kind);
    let joined = join_expected(expected);
    let qualifier = match (attribute, type_name) {
        (Some(a), Some(t)) => format!(" for '{}' ({})", a, t),
        (Some(a), None) => format!(" for '{}'", a),
        (None, Some(t)) => format!(" for {}", t),
        (None, None) => String::new(),
    };
    let message = if qualifier.is_empty() {
        format!("Invalid enum variant {value}, expected one of: {joined}")
    } else {
        format!("Invalid value {value}{qualifier}: expected one of {joined}")
    };
    match suggestion {
        Some(suggestion) => format!("{message}; did you mean '{suggestion}'?"),
        None => message,
    }
}

fn format_invalid_value_intro(
    value: &DiagnosticValue,
    attribute: Option<&str>,
    type_name: Option<&str>,
) -> String {
    let value = value.render_string_literal();
    match (attribute, type_name) {
        (Some(a), Some(t)) => format!("Invalid value {value} for '{a}' ({t})"),
        (Some(a), None) => format!("Invalid value {value} for '{a}'"),
        (None, Some(t)) => format!("Invalid {t} value {value}"),
        (None, None) => format!("Invalid value {value}"),
    }
}

fn format_pattern_mismatch(
    value: &DiagnosticValue,
    pattern: &PatternSpec,
    attribute: Option<&str>,
    type_name: Option<&str>,
) -> DiagnosticText {
    let mut text = DiagnosticTextBuilder::default();
    text.push_str(&format_invalid_value_intro(value, attribute, type_name));
    text.push_str(": does not match required pattern ");
    PatternSpecDisplay::new(pattern).push_to(&mut text);
    text.finish()
}

/// A DSL-spelled enum value that can be typed in a `.crn` file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct DslSpelling(String);

impl DslSpelling {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DslSpelling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        DiagnosticText::new(&self.0).fmt(f)
    }
}

impl PartialEq<str> for DslSpelling {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for DslSpelling {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for DslSpelling {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl PartialEq<DslSpelling> for str {
    fn eq(&self, other: &DslSpelling) -> bool {
        self == other.0
    }
}

impl PartialEq<DslSpelling> for &str {
    fn eq(&self, other: &DslSpelling) -> bool {
        *self == other.0
    }
}

impl PartialEq<DslSpelling> for String {
    fn eq(&self, other: &DslSpelling) -> bool {
        *self == other.0
    }
}

/// One candidate variant carried by `TypeError::InvalidEnumVariant` and
/// `TypeError::StringLiteralExpectedEnum`. Splits a fully-qualified enum
/// identifier into structured pieces so IDE / LSP code actions can
/// synthesize a fix without re-parsing the rendered string. The `Display`
/// impl re-renders the same form the user should type — fully-qualified
/// (`awscc.sso.Assignment.TargetType.AWS_ACCOUNT`) when `provider` is set,
/// bare (`fast`) otherwise. See #2220.
///
/// Serializes via `serde` so the LSP can ferry the structured data
/// through `Diagnostic.data` for `textDocument/codeAction` consumption
/// (#2309).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExpectedEnumVariant {
    /// Provider segment of the namespace (`"awscc"` for
    /// `awscc.sso.Assignment.TargetType.AWS_ACCOUNT`). `None` for
    /// non-namespaced enums whose variants are bare identifiers.
    pub provider: Option<String>,
    /// Service / resource segments between the provider and the enum
    /// type name (`["sso", "Assignment"]` for the example above). Empty
    /// for non-namespaced enums.
    pub segments: Vec<String>,
    /// Name of the enum type (`"TargetType"`).
    pub type_name: String,
    /// The variant value in the DSL spelling the user can type.
    pub value: DslSpelling,
    /// `true` when this entry came from a `to_dsl` alias rather than the
    /// canonical provider-side variant. Code actions should prefer the
    /// canonical form (`is_alias = false`) when offering a fix.
    pub is_alias: bool,
}

impl ExpectedEnumVariant {
    /// Original DSL text for edits and matching. Display is a diagnostic label.
    pub fn dsl_spelling(&self) -> String {
        match &self.provider {
            Some(provider) => std::iter::once(provider.as_str())
                .chain(self.segments.iter().map(String::as_str))
                .chain([self.type_name.as_str(), self.value.as_str()])
                .collect::<Vec<_>>()
                .join("."),
            None => self.value.as_str().to_owned(),
        }
    }

    /// Build the accepted fully-qualified DSL spelling directly from the
    /// structured enum identity. This avoids re-parsing a dotted display name
    /// at the binding/enum disambiguation seam.
    pub fn from_identity(
        identity: &TypeIdentity,
        value: impl Into<String>,
        is_alias: bool,
    ) -> Self {
        Self {
            provider: identity.provider.clone(),
            segments: identity.segments.clone(),
            type_name: identity.kind.clone(),
            value: DslSpelling(value.into()),
            is_alias,
        }
    }

    /// `namespace` head becomes `provider`; the rest become `segments`.
    /// `None` produces a bare-form variant.
    ///
    /// Callers must pass a DSL-spelled value; the sole production
    /// producer `enum_expected_variants` guarantees this via
    /// `DslMap::dsl_for`.
    pub fn from_namespaced(
        namespace: Option<&str>,
        type_name: &str,
        value: &str,
        is_alias: bool,
    ) -> Self {
        let (provider, segments) = match namespace {
            Some(ns) => {
                let mut parts = ns.split('.').map(String::from);
                let head = parts.next();
                (head, parts.collect())
            }
            None => (None, Vec::new()),
        };
        Self {
            provider,
            segments,
            type_name: type_name.to_string(),
            value: DslSpelling(value.to_string()),
            is_alias,
        }
    }
}

impl fmt::Display for ExpectedEnumVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        DiagnosticText::new(self.dsl_spelling()).fmt(f)
    }
}

/// Lexical declaration kind named by a binding/enum shadowing diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingKind {
    Let,
    Argument,
}

impl fmt::Display for BindingKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Let => f.write_str("let"),
            Self::Argument => f.write_str("argument"),
        }
    }
}

/// Why a map failed every closed-Struct arm of a Union [`AttributeType`] when
/// either no arm recognized a supplied field or more than one arm did. A sole
/// non-empty recognized-field identity keeps that member's detailed error, so
/// this variant primarily represents empty maps, wholly unknown maps, and maps
/// containing fields from multiple alternatives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnionStructMismatchReason {
    /// No one alternative accepts all recognizable supplied fields.
    ConflictingAlternatives,
    /// No alternative was satisfied without fields spanning alternatives.
    /// `unrecognized_fields` names keys accepted by no declared arm and is
    /// empty whenever every supplied field is accepted by at least one retained
    /// Struct arm.
    NoAlternativeSatisfied { unrecognized_fields: Vec<String> },
}

/// Display metadata for one declared closed-Struct arm carried by
/// [`TypeError::UnionStructMismatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionStructAlternative {
    /// Declared Struct name.
    pub name: String,
    /// Canonical field names, in schema declaration order.
    pub canonical_fields: Vec<String>,
    /// Canonical field names and accepted `block_name` aliases.
    pub accepted_fields: Vec<String>,
    /// Canonical names of fields required by this alternative.
    pub required_fields: Vec<String>,
}

/// CLI/LSP union diagnostics stay within one readable line. The formatter
/// elides whole alternatives or falls back to quoted form names; it never
/// slices a field or type name to meet this limit.
const UNION_STRUCT_DIAGNOSTIC_MAX_CHARS: usize = 160;

struct UnionAlternativeLabel {
    full: String,
    compact: String,
}

fn same_union_field_set(left: &[String], right: &[String]) -> bool {
    left.len() == right.len() && left.iter().all(|field| right.contains(field))
}

fn format_union_list(items: &[String], conjunction: &str) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} {conjunction} {second}"),
        [head @ .., last] => {
            format!("{}, {conjunction} {last}", head.join(", "))
        }
    }
}

fn format_union_field_set(fields: &[String]) -> String {
    let quoted = fields
        .iter()
        .map(|field| format!("'{field}'"))
        .collect::<Vec<_>>();
    match quoted.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        _ => format!("({})", format_union_list(&quoted, "and")),
    }
}

fn union_alternative_labels(alternatives: &[UnionStructAlternative]) -> Vec<UnionAlternativeLabel> {
    alternatives
        .iter()
        .map(|alternative| {
            let ambiguous = !alternative.required_fields.is_empty()
                && alternatives
                    .iter()
                    .filter(|other| {
                        same_union_field_set(&alternative.required_fields, &other.required_fields)
                    })
                    .count()
                    > 1;
            let fields = format_union_field_set(&alternative.required_fields);
            let full = if fields.is_empty() {
                format!("empty `{}` form", alternative.name)
            } else if ambiguous {
                format!("{fields} (`{}`)", alternative.name)
            } else {
                fields
            };
            UnionAlternativeLabel {
                full,
                compact: format!("`{}`", alternative.name),
            }
        })
        .collect()
}

fn union_struct_alternatives_are_disjoint(alternatives: &[UnionStructAlternative]) -> bool {
    alternatives.len() > 1
        && alternatives
            .iter()
            .all(|alternative| !alternative.required_fields.is_empty())
        && alternatives.iter().enumerate().all(|(index, alternative)| {
            alternatives.iter().skip(index + 1).all(|other| {
                alternative
                    .required_fields
                    .iter()
                    .all(|required| !other.accepted_fields.contains(required))
                    && other
                        .required_fields
                        .iter()
                        .all(|required| !alternative.accepted_fields.contains(required))
            })
        })
}

fn union_diagnostic_fits(message: &str) -> bool {
    message.chars().count() <= UNION_STRUCT_DIAGNOSTIC_MAX_CHARS
}

fn format_union_choice_message(prefix: &str, choices: &[String], suffix: &str) -> String {
    format!("{prefix}{}{suffix}", format_union_list(choices, "or"))
}

fn omitted_union_choices(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} more {noun}{plural}")
}

fn format_bounded_union_choices(
    prefix: &str,
    labels: &[UnionAlternativeLabel],
    suffix: &str,
    omitted_noun: &str,
) -> String {
    let full = labels
        .iter()
        .map(|label| label.full.clone())
        .collect::<Vec<_>>();
    let message = format_union_choice_message(prefix, &full, suffix);
    if union_diagnostic_fits(&message) {
        return message;
    }

    for shown in (1..labels.len()).rev() {
        let mut choices = full[..shown].to_vec();
        choices.push(omitted_union_choices(labels.len() - shown, omitted_noun));
        let message = format_union_choice_message(prefix, &choices, suffix);
        if union_diagnostic_fits(&message) {
            return message;
        }
    }

    let compact = labels
        .iter()
        .map(|label| label.compact.clone())
        .collect::<Vec<_>>();
    let message = format_union_choice_message(prefix, &compact, suffix);
    if union_diagnostic_fits(&message) {
        return message;
    }

    for shown in (1..labels.len()).rev() {
        let mut choices = compact[..shown].to_vec();
        choices.push(omitted_union_choices(labels.len() - shown, omitted_noun));
        let message = format_union_choice_message(prefix, &choices, suffix);
        if union_diagnostic_fits(&message) {
            return message;
        }
    }

    let generic = format!("{prefix}the declared union forms{suffix}");
    if union_diagnostic_fits(&generic) {
        generic
    } else {
        "Value does not match any declared union form".to_string()
    }
}

fn format_union_unknown_prefix(
    unrecognized_fields: &[String],
    alternatives: &[UnionStructAlternative],
    disjoint: bool,
) -> String {
    let expectation = if disjoint {
        "exactly one of "
    } else {
        "one of these forms: "
    };
    if let [field] = unrecognized_fields {
        let mut primary = Vec::new();
        let mut aliases = Vec::new();
        for alternative in alternatives {
            primary.extend(alternative.canonical_fields.iter().map(String::as_str));
            aliases.extend(
                alternative
                    .accepted_fields
                    .iter()
                    .filter(|field| !alternative.canonical_fields.contains(field))
                    .map(String::as_str),
            );
        }
        if let Some(suggestion) = suggest_similar_name(field, &primary, &aliases) {
            return format!(
                "Unknown field '{field}', did you mean '{suggestion}'? Expected {expectation}"
            );
        }
        return format!("Unknown field '{field}': expected {expectation}");
    }

    let fields = unrecognized_fields
        .iter()
        .map(|field| format!("'{field}'"))
        .collect::<Vec<_>>();
    format!(
        "Unknown fields {}: expected {expectation}",
        format_union_list(&fields, "and")
    )
}

fn format_union_struct_mismatch(
    reason: &UnionStructMismatchReason,
    supplied_fields: &[String],
    alternatives: &[UnionStructAlternative],
) -> String {
    let labels = union_alternative_labels(alternatives);
    let disjoint = union_struct_alternatives_are_disjoint(alternatives);
    if let UnionStructMismatchReason::NoAlternativeSatisfied {
        unrecognized_fields,
    } = reason
        && !unrecognized_fields.is_empty()
    {
        return format_bounded_union_choices(
            &format_union_unknown_prefix(unrecognized_fields, alternatives, disjoint),
            &labels,
            "",
            if disjoint { "alternative" } else { "form" },
        );
    }

    if !disjoint {
        return format_bounded_union_choices("Expected one of these forms: ", &labels, "", "form");
    }

    match reason {
        UnionStructMismatchReason::ConflictingAlternatives => format_bounded_union_choices(
            "Expected exactly one of ",
            &labels,
            if alternatives.len() == 2 {
                ", but both were supplied"
            } else {
                ", but more than one was supplied"
            },
            "alternative",
        ),
        UnionStructMismatchReason::NoAlternativeSatisfied { .. } => {
            let no_required_field_was_supplied = alternatives.iter().all(|alternative| {
                alternative
                    .required_fields
                    .iter()
                    .all(|required| !supplied_fields.iter().any(|supplied| supplied == required))
            });
            format_bounded_union_choices(
                "Expected exactly one of ",
                &labels,
                if no_required_field_was_supplied {
                    ", but none were supplied"
                } else {
                    ", but no alternative was satisfied"
                },
                "alternative",
            )
        }
    }
}

/// Surface kind of a rejected enum value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidEnumValueKind {
    String,
    Identifier,
}

/// User-derived diagnostic text that may be replaced by a secret mask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticValue {
    Plain(String),
    Masked,
}

/// Numeric diagnostic payload, preserving its representation until rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DiagnosticNumber {
    Int(i64),
    Float(crate::FiniteF64),
    Masked,
}

impl DiagnosticNumber {
    fn diagnostic_value(&self) -> DiagnosticValue {
        match self {
            Self::Int(value) => DiagnosticValue::Plain(value.to_string()),
            Self::Float(value) => DiagnosticValue::Plain(value.to_string()),
            Self::Masked => DiagnosticValue::Masked,
        }
    }
}

/// Inclusive numeric endpoints. An Int value may be checked against Float bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumericRangeBounds {
    Int {
        min: Option<i64>,
        max: Option<i64>,
    },
    Float {
        min: Option<crate::FiniteF64>,
        max: Option<crate::FiniteF64>,
    },
}

impl fmt::Display for NumericRangeBounds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int { min, max } => f.write_str(&format_refinement_bounds((*min, *max))),
            Self::Float { min, max } => f.write_str(&format_refinement_bounds((*min, *max))),
        }
    }
}

impl DiagnosticValue {
    pub fn as_plain(&self) -> Option<&str> {
        match self {
            Self::Plain(value) => Some(value),
            Self::Masked => None,
        }
    }

    fn render_string_literal(&self) -> String {
        self.render_enum_value(InvalidEnumValueKind::String)
    }

    fn render_enum_value(&self, value_kind: InvalidEnumValueKind) -> String {
        let text = match self {
            Self::Plain(value) => match value_kind {
                InvalidEnumValueKind::String => display_string_literal(value),
                InvalidEnumValueKind::Identifier => value.clone(),
            },
            Self::Masked => SECRET_VALUE_MASK.to_string(),
        };
        DiagnosticText::new(text).to_string()
    }
}

impl From<String> for DiagnosticValue {
    fn from(value: String) -> Self {
        Self::Plain(value)
    }
}

impl From<&str> for DiagnosticValue {
    fn from(value: &str) -> Self {
        Self::Plain(value.to_string())
    }
}

impl From<ValueString> for DiagnosticValue {
    fn from(value: ValueString) -> Self {
        Self::from(&value)
    }
}

impl From<&ValueString> for DiagnosticValue {
    fn from(value: &ValueString) -> Self {
        Self::Plain(value.expose_plaintext().to_owned())
    }
}

/// Declaration-ordered failures from distinct, equally relevant Union arms.
///
/// The fields are private and crate code constructs this value only after
/// deduplication, so every public instance contains at least two failures.
#[derive(Debug, Clone, PartialEq)]
pub struct UnionArmFailures {
    first: Box<TypeError>,
    second: Box<TypeError>,
    rest: Vec<TypeError>,
}

struct DistinctUnionErrors {
    first: TypeError,
    rest: Vec<TypeError>,
}

impl DistinctUnionErrors {
    fn new(error: TypeError) -> Self {
        match error {
            TypeError::UnionAlternativesMismatch { failures } => {
                let (first, rest) = failures.into_parts();
                let mut distinct = Self::new(first);
                for failure in rest {
                    distinct.push(failure);
                }
                distinct
            }
            first => Self {
                first,
                rest: Vec::new(),
            },
        }
    }

    fn push(&mut self, error: TypeError) {
        let Self { first, rest } = Self::new(error);
        self.push_distinct(first);
        for error in rest {
            self.push_distinct(error);
        }
    }

    fn push_distinct(&mut self, error: TypeError) {
        if error != self.first && !self.rest.contains(&error) {
            self.rest.push(error);
        }
    }

    fn into_parts(self) -> (TypeError, Vec<TypeError>) {
        (self.first, self.rest)
    }
}

impl UnionArmFailures {
    pub(crate) fn new(
        first: TypeError,
        rest: impl IntoIterator<Item = TypeError>,
    ) -> Result<Self, TypeError> {
        let mut distinct = DistinctUnionErrors::new(first);
        for failure in rest {
            distinct.push(failure);
        }

        let (first, rest) = distinct.into_parts();
        let mut failures = rest.into_iter();
        let Some(second) = failures.next() else {
            return Err(first);
        };
        Ok(Self {
            first: Box::new(first),
            second: Box::new(second),
            rest: failures.collect(),
        })
    }

    /// Iterate over the distinct failures in Union declaration order.
    pub fn iter(&self) -> impl Iterator<Item = &TypeError> {
        std::iter::once(self.first.as_ref())
            .chain(std::iter::once(self.second.as_ref()))
            .chain(self.rest.iter())
    }

    fn into_parts(self) -> (TypeError, Vec<TypeError>) {
        let mut rest = Vec::with_capacity(self.rest.len() + 1);
        rest.push(*self.second);
        rest.extend(self.rest);
        (*self.first, rest)
    }
}

fn format_union_alternatives_mismatch(failures: &UnionArmFailures) -> String {
    format!(
        "No union alternative accepts this value: {}",
        failures
            .iter()
            .map(|failure| {
                let rendered = failure.to_string();
                if contains_union_alternatives_mismatch(failure) {
                    format!("({rendered})")
                } else {
                    rendered
                }
            })
            .collect::<Vec<_>>()
            .join("; or ")
    )
}

fn contains_union_alternatives_mismatch(error: &TypeError) -> bool {
    match error {
        TypeError::AttributePrefix(_error) => false,
        TypeError::UnionAlternativesMismatch { .. } => true,
        TypeError::ListItemError { inner, .. }
        | TypeError::MapKeyError { inner, .. }
        | TypeError::MapValueError { inner, .. }
        | TypeError::StructFieldError { inner, .. } => contains_union_alternatives_mismatch(inner),
        TypeError::TypeMismatch { .. }
        | TypeError::BindingShadowsEnumMember(_)
        | TypeError::InvalidEnumVariant { .. }
        | TypeError::PatternMismatch { .. }
        | TypeError::LengthOutOfRange { .. }
        | TypeError::ValueOutOfRange { .. }
        | TypeError::DuplicateListElement {
            value: _,
            index: _,
            first_index: _,
            attribute: _,
        }
        | TypeError::StringLiteralExpectedEnum { .. }
        | TypeError::ValidationFailed { .. }
        | TypeError::Knowledge { .. }
        | TypeError::Reference { .. }
        | TypeError::CustomTypeValidation { .. }
        | TypeError::ResourceValidationFailed { .. }
        | TypeError::MissingRequired { .. }
        | TypeError::FieldGroupViolation { .. }
        | TypeError::ReadOnlyAttribute { .. }
        | TypeError::UnknownAttribute { .. }
        | TypeError::UnknownStructField { .. }
        | TypeError::UnionStructMismatch { .. }
        | TypeError::BlockSyntaxNotAllowed { .. } => false,
    }
}

fn format_field_group_violation(path: &FieldPath, group: &FieldGroup) -> String {
    let fields = group.fields().join(", ");
    let message = format!("{} of [{fields}] must be set", group.kind().description());
    if path.is_empty() {
        message
    } else {
        format!("{path}: {message}")
    }
}

/// Type error
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TypeError {
    #[error("{}", .0.diagnostic_message())]
    AttributePrefix(Box<crate::identifier::AttributePrefixFinding>),

    #[error("Type mismatch: {types}")]
    TypeMismatch { types: MismatchTypeNames },

    #[error(transparent)]
    BindingShadowsEnumMember(Box<BindingShadowsEnumMemberError>),

    #[error(
        "{}",
        DiagnosticText::new(format_invalid_enum(value, *value_kind, attribute.as_deref(), type_name.as_deref(), expected))
    )]
    InvalidEnumVariant {
        value: DiagnosticValue,
        value_kind: InvalidEnumValueKind,
        /// Attribute the value was assigned to (e.g. `"target_id"`). Set by
        /// caller-side wrapping (see `TypeError::with_attribute`) — the
        /// `AttrTypeKind::validate` primitive itself doesn't know the name.
        attribute: Option<String>,
        /// Name of the `Enum` type that was being matched against
        /// (e.g. `"TargetType"`). Set when available so the diagnostic can
        /// tell the reader which enum is expected; None for callers that
        /// build the error by hand without type context.
        type_name: Option<String>,
        /// Allowed variants as structured records. The `Display` impl on
        /// each entry renders the form the user should type
        /// (fully-qualified for namespaced enums, bare otherwise);
        /// programmatic consumers (LSP code actions, `carina explain-error`)
        /// can read the structured fields directly. See #2220.
        expected: Vec<ExpectedEnumVariant>,
    },

    #[error(
        "{}",
        format_pattern_mismatch(value, pattern.as_ref(), attribute.as_deref(), type_name.as_deref())
    )]
    PatternMismatch {
        value: DiagnosticValue,
        pattern: DiagnosticPatternSpec,
        attribute: Option<String>,
        type_name: Option<String>,
    },

    #[error(
        "{}",
        DiagnosticText::new(format!(
            "{}: length {length} is outside allowed range {}",
            format_invalid_value_intro(value, attribute.as_deref(), type_name.as_deref()),
            format_refinement_bounds((*min, *max))
        ))
    )]
    LengthOutOfRange {
        value: DiagnosticValue,
        length: usize,
        min: Option<u64>,
        max: Option<u64>,
        attribute: Option<String>,
        type_name: Option<String>,
    },

    #[error(
        "{}",
        DiagnosticText::new(format!(
            "{}: outside allowed range {bounds}",
            format_invalid_value_intro(&value.diagnostic_value(), attribute.as_deref(), type_name.as_deref())
        ))
    )]
    ValueOutOfRange {
        value: DiagnosticNumber,
        bounds: NumericRangeBounds,
        attribute: Option<String>,
        type_name: Option<String>,
    },

    #[error(
        "Duplicate list element {} at index {index} (first at index {first_index}){}",
        value.render_enum_value(InvalidEnumValueKind::Identifier),
        attribute.as_ref().map(|name| format!(" for '{}'", DiagnosticText::new(name))).unwrap_or_default()
    )]
    DuplicateListElement {
        value: DiagnosticValue,
        index: usize,
        first_index: usize,
        attribute: Option<String>,
    },

    /// The value was written in the source as a quoted string literal
    /// (e.g. `target_type = "aaa"`) on an attribute whose type is an enum
    /// of namespaced identifiers. This is a shape mismatch — the user
    /// needs to drop the quotes and type one of the enum identifiers —
    /// and is reported separately from `InvalidEnumVariant` so the
    /// message can explain the form, not just list valid variants.
    /// See #2094.
    #[error(
        "{}",
        DiagnosticText::new(format_string_literal_expected_enum(user_typed, attribute.as_deref(), type_name, expected, extra_message.as_ref()))
    )]
    StringLiteralExpectedEnum {
        /// The string the user typed between the quotes, or a secret mask.
        user_typed: DiagnosticValue,
        /// Attribute the value was assigned to (e.g. `"target_type"`).
        attribute: Option<String>,
        /// Name of the enum type the value was being matched against
        /// (e.g. `"TargetType"`). Always set for this variant — callers
        /// only build it when they already know the enum type.
        type_name: String,
        /// Allowed variants as structured records. Same shape as
        /// `InvalidEnumVariant.expected`. May be empty when the upstream
        /// schema is `Custom` and the validator does not enumerate
        /// variants — in that case `extra_message` carries the
        /// validator's text instead. See #2220.
        expected: Vec<ExpectedEnumVariant>,
        /// Free-form text used as the message tail **only when
        /// `expected` is empty** — i.e. the `Custom` namespaced reshape
        /// path, where the validator does not enumerate variants. When
        /// `expected` is non-empty, this field is silently ignored by
        /// the renderer; callers should not set both at once.
        extra_message: Option<ProviderValidation>,
    },

    #[error("Validation failed: {message}")]
    ValidationFailed { message: ProviderValidation },

    /// Classification/projection errors retain their typed diagnostic metadata.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::schema::TypeError;
    /// let _ = TypeError::Knowledge { error: Box::new("flattened".to_string()), attribute: None };
    /// ```
    #[error("{}: {error}", if attribute.is_some() { "Resource validation failed" } else { "Validation failed" })]
    Knowledge {
        error: Box<crate::resource::knowledge::KnowledgeDiagnostic>,
        attribute: Option<String>,
    },

    #[error("{error}")]
    Reference {
        error: Box<
            crate::resource::SecretDiagnosticError<
                crate::validation::admission::AdmissionReferenceError,
            >,
        >,
        attribute: Option<String>,
    },

    #[error("{error}")]
    CustomTypeValidation {
        error: Box<crate::parser::CustomTypeValidationError>,
        attribute: Option<String>,
    },

    #[error("Resource validation failed: {message}")]
    ResourceValidationFailed {
        message: ProviderValidation,
        /// Optional attribute name for precise diagnostic positioning.
        attribute: Option<String>,
    },

    #[error("Required attribute '{}' is missing", DiagnosticText::new(name))]
    MissingRequired { name: String },

    #[error("{}", DiagnosticText::new(format_field_group_violation(path, group)))]
    FieldGroupViolation { path: FieldPath, group: FieldGroup },

    #[error(
        "Attribute '{}' is populated by the provider and cannot be set",
        DiagnosticText::new(name)
    )]
    ReadOnlyAttribute { name: String },

    #[error("Unknown attribute '{}'{}", DiagnosticText::new(name), suggestion.as_ref().map(|s| format!(", did you mean '{}'?", DiagnosticText::new(s))).unwrap_or_default())]
    UnknownAttribute {
        name: String,
        suggestion: Option<String>,
    },

    #[error("Unknown field '{}' in {}{}", DiagnosticText::new(field), DiagnosticText::new(struct_name), suggestion.as_ref().map(|s| format!(", did you mean '{}'?", DiagnosticText::new(s))).unwrap_or_default())]
    UnknownStructField {
        struct_name: String,
        field: String,
        suggestion: Option<String>,
    },

    #[error(
        "{}",
        DiagnosticText::new(format_union_struct_mismatch(reason, supplied_fields, alternatives))
    )]
    UnionStructMismatch {
        /// Classification consumed by the concise renderer.
        reason: UnionStructMismatchReason,
        /// Map keys in user-supplied order.
        supplied_fields: Vec<String>,
        /// Display metadata for every declared closed-Struct arm.
        alternatives: Vec<UnionStructAlternative>,
    },

    #[error("{}", format_union_alternatives_mismatch(failures))]
    UnionAlternativesMismatch {
        /// Every distinct tied arm failure, in declaration order.
        failures: UnionArmFailures,
    },

    #[error("List item at index {index}: {inner}")]
    ListItemError { index: usize, inner: Box<TypeError> },

    #[error("Map key '{}': {inner}", DiagnosticText::new(key))]
    MapKeyError { key: String, inner: Box<TypeError> },

    #[error("Map value for key '{}': {inner}", DiagnosticText::new(key))]
    MapValueError { key: String, inner: Box<TypeError> },

    #[error("Struct field '{}': {inner}", DiagnosticText::new(field))]
    StructFieldError {
        field: String,
        inner: Box<TypeError>,
    },

    #[error(
        "'{0}' cannot use block syntax; use map assignment: {0} = {{ ... }}",
        DiagnosticText::new(attribute)
    )]
    BlockSyntaxNotAllowed { attribute: String },
}

impl<B: BindingAddress> From<crate::resource::knowledge::KnowledgeError<B>> for TypeError {
    fn from(error: crate::resource::knowledge::KnowledgeError<B>) -> Self {
        Self::Knowledge {
            error: Box::new(error.into()),
            attribute: None,
        }
    }
}

/// The complete causal shape of a validation category. Rendering and logical
/// sources consume this same value; neither guesses from a second variant map.
pub(crate) enum ValidationDiagnostic<'a> {
    Reason {
        prefix: String,
        reason: &'a ProviderValidation,
    },
    Child {
        prefix: String,
        child: &'a (dyn std::error::Error + 'static),
    },
    Alternatives(&'a UnionArmFailures),
    // The category retains this cause but deliberately omits its rendered text.
    HiddenChild {
        message: String,
        child: &'a (dyn std::error::Error + 'static),
    },
    Plain(&'a (dyn std::error::Error + 'static)),
}

impl ValidationDiagnostic<'_> {
    pub(crate) fn capture_text<S: crate::provider_text::TextState>(
        &self,
    ) -> crate::provider_text::ErrorText<S> {
        use crate::provider_text::{Diagnostic, ErrorText};
        let text = match self {
            Self::Reason { prefix, reason } => {
                let mut text = ErrorText::new(prefix);
                text.append(&reason.capture_text());
                text
            }
            Self::Child { prefix, child } => {
                let mut text = ErrorText::new(prefix);
                text.append(&Diagnostic::<S>::capture(*child));
                text
            }
            Self::Alternatives(failures) => {
                let mut text = ErrorText::new("No union alternative accepts this value: ");
                for (index, arm) in failures.iter().enumerate() {
                    if index != 0 {
                        text.append_host("; or ");
                    }
                    let nested = contains_union_alternatives_mismatch(arm);
                    if nested {
                        text.append_host("(");
                    }
                    text.append(&Diagnostic::<S>::capture(arm));
                    if nested {
                        text.append_host(")");
                    }
                }
                text
            }
            Self::HiddenChild { message, child } => {
                let inventory = Diagnostic::<S>::capture(*child).redaction_context();
                ErrorText::new(message).with_redaction_context(&inventory)
            }
            Self::Plain(error) => ErrorText::new(error.to_string()),
        };
        // Every alternative's inventory protects the complete diagnostic,
        // including sibling text, before any boundary chooses how to bind it.
        let inventory = text.redaction_context();
        text.with_redaction_context(&inventory)
    }
}

// Raw Error walkers stop at the opaque alternatives node. ProviderCause uses
// its typed arms and carries the complete union's redaction inventory.
impl fmt::Display for UnionArmFailures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<union alternatives>")
    }
}
impl std::error::Error for UnionArmFailures {}

impl From<crate::parser::CustomTypeValidationError> for TypeError {
    fn from(error: crate::parser::CustomTypeValidationError) -> Self {
        Self::CustomTypeValidation {
            error: Box::new(error),
            attribute: None,
        }
    }
}

impl TypeError {
    /// Use the resource attribute suggestion policy for every declaration owner.
    pub(crate) fn unknown_attribute(name: &str, primary: &[&str], aliases: &[&str]) -> Self {
        let id_attribute = format!("{name}_id");
        let suggestion = if primary.contains(&id_attribute.as_str())
            || aliases.contains(&id_attribute.as_str())
        {
            Some(id_attribute)
        } else {
            suggest_similar_name(name, primary, aliases)
        };
        Self::UnknownAttribute {
            name: name.to_owned(),
            suggestion,
        }
    }

    fn value_out_of_range(value: DiagnosticNumber, bounds: NumericRangeBounds) -> Self {
        Self::ValueOutOfRange {
            value,
            bounds,
            attribute: None,
            type_name: None,
        }
    }

    /// Report a concrete value's kind when no second static type is available.
    /// Comparisons of two static types must construct `TypeMismatch` with
    /// [`MismatchTypeNames::for_types`] or [`MismatchTypeNames::for_type_exprs`].
    pub fn value_type_mismatch(expected: String, got: String) -> Self {
        Self::TypeMismatch {
            types: MismatchTypeNames {
                expected,
                actual: got,
            },
        }
    }

    fn from_union_member_failures(
        first: UnionMemberFailure,
        rest: impl IntoIterator<Item = UnionMemberFailure>,
    ) -> Self {
        Self::from_union_arm_errors(
            first.primary.into_error(),
            rest.into_iter().map(|failure| failure.primary.into_error()),
        )
    }

    fn from_union_arm_errors(first: TypeError, rest: impl IntoIterator<Item = TypeError>) -> Self {
        match UnionArmFailures::new(first, rest) {
            Ok(failures) => Self::UnionAlternativesMismatch { failures },
            Err(error) => error,
        }
    }

    fn at_list_index(self, index: usize) -> Self {
        match self {
            Self::FieldGroupViolation { path, group } => Self::FieldGroupViolation {
                path: path.prepend_index(index),
                group,
            },
            inner => Self::ListItemError {
                index,
                inner: Box::new(inner),
            },
        }
    }

    fn at_map_value(self, key: &str) -> Self {
        match self {
            Self::FieldGroupViolation { path, group } => Self::FieldGroupViolation {
                path: path.prepend_field(key),
                group,
            },
            inner => Self::MapValueError {
                key: key.to_string(),
                inner: Box::new(inner),
            },
        }
    }

    fn at_struct_field(self, field: &str) -> Self {
        match self {
            Self::FieldGroupViolation { path, group } => Self::FieldGroupViolation {
                path: path.prepend_field(field),
                group,
            },
            inner => Self::StructFieldError {
                field: field.to_string(),
                inner: Box::new(inner),
            },
        }
    }

    /// Classify every category once for capture, rendering, and traversal.
    /// New TypeError variants must choose a shape here before they compile.
    pub(crate) fn diagnostic_shape(&self) -> ValidationDiagnostic<'_> {
        match self {
            Self::AttributePrefix(_error) => ValidationDiagnostic::Plain(self),
            Self::ValidationFailed { message } => ValidationDiagnostic::Reason {
                prefix: "Validation failed: ".into(),
                reason: message,
            },
            Self::ResourceValidationFailed { message, .. } => ValidationDiagnostic::Reason {
                prefix: "Resource validation failed: ".into(),
                reason: message,
            },
            Self::StringLiteralExpectedEnum {
                user_typed,
                attribute,
                type_name,
                expected,
                extra_message,
            } => {
                if let Some(reason) = extra_message {
                    let message = format_string_literal_expected_enum(
                        user_typed,
                        attribute.as_deref(),
                        type_name,
                        expected,
                        None,
                    );
                    if expected.is_empty() {
                        ValidationDiagnostic::Reason {
                            prefix: message,
                            reason,
                        }
                    } else {
                        ValidationDiagnostic::HiddenChild {
                            message,
                            child: reason,
                        }
                    }
                } else {
                    ValidationDiagnostic::Plain(self)
                }
            }
            Self::ListItemError { index, inner } => ValidationDiagnostic::Child {
                prefix: format!("List item at index {index}: "),
                child: inner.as_ref(),
            },
            Self::MapKeyError { key, inner } => ValidationDiagnostic::Child {
                prefix: format!("Map key '{}': ", DiagnosticText::new(key)),
                child: inner.as_ref(),
            },
            Self::MapValueError { key, inner } => ValidationDiagnostic::Child {
                prefix: format!("Map value for key '{}': ", DiagnosticText::new(key)),
                child: inner.as_ref(),
            },
            Self::StructFieldError { field, inner } => ValidationDiagnostic::Child {
                prefix: format!("Struct field '{}': ", DiagnosticText::new(field)),
                child: inner.as_ref(),
            },
            Self::CustomTypeValidation { error, .. } => ValidationDiagnostic::Child {
                prefix: String::new(),
                child: error.as_ref(),
            },
            Self::UnionAlternativesMismatch { failures } => {
                ValidationDiagnostic::Alternatives(failures)
            }
            // Knowledge failures retain typed terminal metadata; their Display
            // already includes the complete diagnostic, without a logical child.
            Self::Knowledge { .. } | Self::Reference { .. } => ValidationDiagnostic::Plain(self),
            Self::TypeMismatch { .. }
            | Self::BindingShadowsEnumMember(_)
            | Self::InvalidEnumVariant { .. }
            | Self::PatternMismatch { .. }
            | Self::LengthOutOfRange { .. }
            | Self::ValueOutOfRange { .. }
            | Self::DuplicateListElement { .. }
            | Self::MissingRequired { .. }
            | Self::FieldGroupViolation { .. }
            | Self::ReadOnlyAttribute { .. }
            | Self::UnknownAttribute { .. }
            | Self::UnknownStructField { .. }
            | Self::UnionStructMismatch { .. }
            | Self::BlockSyntaxNotAllowed { .. } => ValidationDiagnostic::Plain(self),
        }
    }

    /// Return the authored top-level attribute carried by this diagnostic.
    /// Container and union wrappers delegate to their leaf failures so
    /// consumers do not need variant-specific position recovery.
    pub fn attribute_name(&self) -> Option<&str> {
        match self {
            TypeError::AttributePrefix(_error) => None,
            TypeError::InvalidEnumVariant { attribute, .. }
            | TypeError::PatternMismatch { attribute, .. }
            | TypeError::LengthOutOfRange { attribute, .. }
            | TypeError::ValueOutOfRange { attribute, .. }
            | TypeError::DuplicateListElement {
                attribute,
                value: _,
                index: _,
                first_index: _,
            }
            | TypeError::StringLiteralExpectedEnum { attribute, .. }
            | TypeError::ResourceValidationFailed { attribute, .. }
            | TypeError::Knowledge { attribute, .. }
            | TypeError::Reference { attribute, .. } => attribute.as_deref(),
            TypeError::ReadOnlyAttribute { name }
            | TypeError::UnknownAttribute { name, .. }
            | TypeError::BlockSyntaxNotAllowed { attribute: name } => Some(name),
            TypeError::FieldGroupViolation { path, .. } => match path.steps().first() {
                Some(FieldPathStep::Field(name)) => Some(name),
                Some(FieldPathStep::Index(_) | FieldPathStep::Redacted(_)) | None => None,
            },
            TypeError::ListItemError { inner, .. }
            | TypeError::MapKeyError { inner, .. }
            | TypeError::MapValueError { inner, .. }
            | TypeError::StructFieldError { inner, .. } => inner.attribute_name(),
            TypeError::UnionAlternativesMismatch { failures } => {
                let mut attributes = failures.iter().filter_map(TypeError::attribute_name);
                let first = attributes.next()?;
                attributes
                    .all(|attribute| attribute == first)
                    .then_some(first)
            }
            TypeError::TypeMismatch { .. }
            | TypeError::BindingShadowsEnumMember(_)
            | TypeError::ValidationFailed { .. }
            | TypeError::MissingRequired { .. }
            | TypeError::UnknownStructField { .. }
            | TypeError::UnionStructMismatch { .. } => None,
            TypeError::CustomTypeValidation { attribute, .. } => attribute.as_deref(),
        }
    }

    /// Attach an attribute name to errors whose diagnostics include an
    /// attribute context; other variants return `self` unchanged.
    ///
    /// Callers that know which attribute produced the error (e.g. the
    /// attribute loop in [`ValidatedResourceSchema::validate`]) wrap the primitive
    /// error before it reaches CLI/LSP diagnostic text. This keeps
    /// leaf validator unaware of attribute names while still
    /// letting the final message say `for 'target_id'`.
    ///
    #[must_use]
    pub fn with_attribute(self, attribute: impl Into<String>) -> Self {
        let attribute = attribute.into();
        match self {
            TypeError::FieldGroupViolation { path, group } => TypeError::FieldGroupViolation {
                path: path.prepend_field(attribute),
                group,
            },
            TypeError::UnionAlternativesMismatch { failures } => {
                let (first, rest) = failures.into_parts();
                TypeError::from_union_arm_errors(
                    first.with_attribute(attribute.clone()),
                    rest.into_iter()
                        .map(|failure| failure.with_attribute(attribute.clone())),
                )
            }
            TypeError::Knowledge {
                error,
                attribute: existing,
            } => TypeError::Knowledge {
                error,
                attribute: existing.or(Some(attribute)),
            },
            TypeError::Reference {
                error,
                attribute: existing,
            } => TypeError::Reference {
                error,
                attribute: existing.or(Some(attribute)),
            },
            TypeError::ValidationFailed { message } => TypeError::ResourceValidationFailed {
                message,
                attribute: Some(attribute),
            },
            TypeError::ResourceValidationFailed {
                message,
                attribute: existing,
            } => TypeError::ResourceValidationFailed {
                message,
                attribute: existing.or(Some(attribute)),
            },
            TypeError::CustomTypeValidation {
                error,
                attribute: existing,
            } => TypeError::CustomTypeValidation {
                error,
                attribute: existing.or(Some(attribute)),
            },
            TypeError::ListItemError { index, inner } => TypeError::ListItemError {
                index,
                inner: Box::new(inner.with_attribute(attribute)),
            },
            TypeError::MapKeyError { key, inner } => TypeError::MapKeyError {
                key,
                inner: Box::new(inner.with_attribute(attribute)),
            },
            TypeError::MapValueError { key, inner } => TypeError::MapValueError {
                key,
                inner: Box::new(inner.with_attribute(attribute)),
            },
            TypeError::StructFieldError { field, inner } => TypeError::StructFieldError {
                field,
                inner: Box::new(inner.with_attribute(attribute)),
            },
            mut other => {
                match &mut other {
                    TypeError::InvalidEnumVariant {
                        attribute: attr_slot,
                        ..
                    }
                    | TypeError::PatternMismatch {
                        attribute: attr_slot,
                        ..
                    }
                    | TypeError::LengthOutOfRange {
                        attribute: attr_slot,
                        ..
                    }
                    | TypeError::ValueOutOfRange {
                        attribute: attr_slot,
                        ..
                    }
                    | TypeError::DuplicateListElement {
                        attribute: attr_slot,
                        value: _,
                        index: _,
                        first_index: _,
                    }
                    | TypeError::StringLiteralExpectedEnum {
                        attribute: attr_slot,
                        ..
                    } => {
                        *attr_slot = Some(attribute);
                    }
                    _ => {}
                }
                other
            }
        }
    }

    /// If this error describes an enum-variant mismatch on a value that
    /// was originally written as a quoted string literal, reshape it into
    /// `StringLiteralExpectedEnum` so the message reports the form
    /// mismatch rather than a missing variant. Returns the error
    /// unchanged when the variant doesn't carry a known enum type.
    #[must_use]
    pub fn into_string_literal_diagnostic(self) -> Self {
        match self {
            TypeError::InvalidEnumVariant {
                value,
                value_kind: InvalidEnumValueKind::String,
                attribute,
                type_name: Some(type_name),
                expected,
            } => TypeError::StringLiteralExpectedEnum {
                user_typed: value,
                attribute,
                type_name,
                expected,
                extra_message: None,
            },
            other => other,
        }
    }

    /// Host-side lifecycle marker retained from provider validation.
    pub fn host_cause(&self) -> Option<crate::provider::HostErrorCause> {
        match self {
            TypeError::CustomTypeValidation { error, .. } => error
                .provider_error()
                .and_then(|error| error.detail().host_cause()),
            TypeError::ListItemError { inner, .. }
            | TypeError::MapKeyError { inner, .. }
            | TypeError::MapValueError { inner, .. }
            | TypeError::StructFieldError { inner, .. } => inner.host_cause(),
            TypeError::UnionAlternativesMismatch { failures } => {
                failures.iter().find_map(TypeError::host_cause)
            }
            _ => None,
        }
    }

    /// Provider name retained from provider-backed validation.
    pub fn provider_name(&self) -> Option<DiagnosticText> {
        match self {
            TypeError::CustomTypeValidation { error, .. } => {
                error.provider_error().and_then(|error| {
                    error
                        .detail()
                        .provider_name
                        .as_ref()
                        .map(|name| name.as_diagnostic())
                })
            }
            TypeError::ListItemError { inner, .. }
            | TypeError::MapKeyError { inner, .. }
            | TypeError::MapValueError { inner, .. }
            | TypeError::StructFieldError { inner, .. } => inner.provider_name(),
            TypeError::UnionAlternativesMismatch { failures } => {
                failures.iter().find_map(TypeError::provider_name)
            }
            _ => None,
        }
    }
}

impl<P: crate::resource::ValueKind, B: BindingAddress> Value<P, B> {
    pub fn type_name(&self) -> String {
        match self {
            Value::Deferred(DeferredValue::ModuleIf(_)) => "ModuleIf".to_string(),
            Value::Concrete(ConcreteValue::String(_)) => "String".to_string(),
            Value::Concrete(ConcreteValue::EnumIdentifier(_)) => "EnumIdentifier".to_string(),
            Value::Concrete(ConcreteValue::CanonicalEnum(_)) => "CanonicalEnum".to_string(),
            Value::Concrete(ConcreteValue::Int(_)) => "Int".to_string(),
            Value::Concrete(ConcreteValue::Float(_)) => "Float".to_string(),
            Value::Concrete(ConcreteValue::Bool(_)) => "Bool".to_string(),
            Value::Concrete(ConcreteValue::Duration(_)) => "Duration".to_string(),
            Value::Concrete(ConcreteValue::List(_)) => "List".to_string(),
            Value::Concrete(ConcreteValue::StringList(_)) => "StringList".to_string(),
            Value::Concrete(ConcreteValue::Map(_)) => "Map".to_string(),
            Value::Deferred(DeferredValue::ResourceRef { path }) => {
                format!("ResourceRef({})", path.to_dot_string())
            }
            Value::Deferred(DeferredValue::BindingRef { binding }) => {
                format!("BindingRef({})", binding)
            }
            Value::Deferred(DeferredValue::Coalesce { .. }) => "Coalesce".to_string(),
            Value::Deferred(DeferredValue::IntegerArithmetic(_)) => "Int".to_string(),
            Value::Deferred(DeferredValue::Interpolation(_)) => "Interpolation".to_string(),
            Value::Deferred(
                DeferredValue::FunctionCall { name, .. } | DeferredValue::Unavailable { name, .. },
            ) => {
                format!("FunctionCall({name})")
            }
            Value::Deferred(DeferredValue::ResolvedFunctionCall { function, .. }) => {
                format!("FunctionCall({})", function.name)
            }
            Value::Deferred(DeferredValue::Access(_)) => "Access".to_string(),
            Value::Deferred(DeferredValue::Secret(_)) => "Secret".to_string(),

            Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_)) => {
                "Unknown".to_string()
            }
            Value::Deferred(DeferredValue::Placeholder(placeholder)) => placeholder.to_string(),
            crate::resource::Value::Reference(never) => {
                match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
            }
            crate::resource::Value::Conversion(never) => {
                match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
            }
        }
    }
}

impl<P: crate::resource::ValueKind, B: BindingAddress> ConcreteValueRef<'_, P, B> {
    /// Concrete-axis name used in type-mismatch diagnostics. Mirrors
    /// the labels [`Value::type_name`] produces for the same axis.
    fn type_name(&self) -> &'static str {
        match self {
            ConcreteValueRef::String(_) => "String",
            ConcreteValueRef::EnumIdentifier(_) => "EnumIdentifier",
            ConcreteValueRef::CanonicalEnum(_) => "CanonicalEnum",
            ConcreteValueRef::Int(_) => "Int",
            ConcreteValueRef::Float(_) => "Float",
            ConcreteValueRef::Bool(_) => "Bool",
            ConcreteValueRef::Duration(_) => "Duration",
            ConcreteValueRef::List(_) => "List",
            ConcreteValueRef::StringList(_) => "StringList",
            ConcreteValueRef::Map(_) => "Map",
        }
    }

    /// Materialize an owned [`Value`] from this borrow. Used at the
    /// few helper boundaries (`expand_enum_shorthand`, list-of-string
    /// inner re-validation) that still operate on `&Value` and cannot
    /// be migrated to the projection without a wider API change.
    fn to_owned_value(self) -> Value {
        match self {
            ConcreteValueRef::String(s) => Value::Concrete(ConcreteValue::String(s.clone())),
            ConcreteValueRef::EnumIdentifier(s) => {
                Value::Concrete(ConcreteValue::enum_identifier(s.to_string()))
            }
            ConcreteValueRef::CanonicalEnum(c) => {
                Value::Concrete(ConcreteValue::CanonicalEnum(c.clone()))
            }
            ConcreteValueRef::Int(n) => Value::Concrete(ConcreteValue::Int(n)),
            ConcreteValueRef::Float(f) => Value::Concrete(ConcreteValue::Float(f)),
            ConcreteValueRef::Bool(b) => Value::Concrete(ConcreteValue::Bool(b)),
            ConcreteValueRef::Duration(d) => Value::Concrete(ConcreteValue::Duration(d)),
            ConcreteValueRef::List(_) => {
                unreachable!("container values do not reach scalar validation")
            }
            ConcreteValueRef::StringList(items) => {
                Value::Concrete(ConcreteValue::StringList(items.to_vec()))
            }
            ConcreteValueRef::Map(_) => {
                unreachable!("container values do not reach scalar validation")
            }
        }
    }
}

/// Completion value for LSP completions
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CompletionValue {
    /// The value to insert (e.g., "aws.vpc.InstanceTenancy.default")
    pub value: String,
    /// Description shown in completion popup
    pub description: DiagnosticText,
}

/// Canonical name of a field in a struct-valued schema node.
///
/// The wrapper keeps keyed-list declarations from degrading into unrelated
/// strings once they cross schema validation. Its constructor is private:
/// provider authors name the field through the attribute builder, while
/// consumers receive it only from a validated [`EffectiveAttribute`].
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct FieldName(String);

impl FieldName {
    pub(crate) fn declared(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FieldName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated declaration that omission from a keyed list does not reset the
/// provider-side entry.
///
/// The value is readable only through [`EffectiveAttribute`], whose public
/// constructors require a [`ValidatedResourceSchema`] witness. Therefore a
/// consumer can rely on `key_field` naming a scalar-string field of the list
/// element struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedPartialUpdate {
    key_field: FieldName,
}

impl KeyedPartialUpdate {
    fn declared(key_field: impl Into<String>) -> Self {
        Self {
            key_field: FieldName::declared(key_field),
        }
    }

    pub fn key_field(&self) -> &FieldName {
        &self.key_field
    }
}

impl CompletionValue {
    pub fn new(value: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            description: DiagnosticText::new(description),
        }
    }
}

/// Schema for one top-level resource attribute.
///
/// Construction and mutation go through builders so conflicting flags and
/// input modes cannot be assembled by assigning fields directly.
///
/// ```compile_fail
/// use carina_core::schema::{AttributeSchema, AttributeType};
///
/// let _ = AttributeSchema {
///     write_only: true,
///     ..AttributeSchema::optional("arn", AttributeType::string()).build()
/// };
/// ```
///
/// ```compile_fail
/// use carina_core::schema::{AttributeSchema, AttributeType};
///
/// let mut attribute = AttributeSchema::optional("arn", AttributeType::string()).build();
/// attribute.write_only = true;
/// ```
///
/// Only an optional create-only attribute exposes when-present identity:
///
/// ```compile_fail,E0599
/// use carina_core::schema::{AttributeSchema, AttributeType};
/// let _ = AttributeSchema::required("name", AttributeType::string())
///     .create_only()
///     .identity_when_present();
/// ```
///
/// The read-only view remains exhaustively destructurable for conversion
/// seams:
///
/// ```
/// use carina_core::schema::{AttributeSchema, AttributeSchemaParts, AttributeType};
///
/// let attribute = AttributeSchema::optional("arn", AttributeType::string()).build();
/// let AttributeSchemaParts {
///     name,
///     attr_type,
///     declared_input_mode,
///     default,
///     description,
///     completions,
///     provider_name,
///     create_only,
///     removable,
///     block_name,
///     write_only,
///     keyed_partial_update,
///     identity_mode,
///     deferred_populate,
/// } = attribute.parts();
/// let _ = (
///     name,
///     attr_type,
///     declared_input_mode,
///     default,
///     description,
///     completions,
///     provider_name,
///     create_only,
///     removable,
///     block_name,
///     write_only,
///     keyed_partial_update,
///     identity_mode,
///     deferred_populate,
/// );
/// ```
#[derive(Debug, Clone)]
pub struct PatternAttributeSchema<R: PatternForm = Draft> {
    pub(crate) name: String,
    pub(crate) attr_type: PatternAttributeType<R>,
    /// Whether user input for this attribute is optional, required, or forbidden.
    pub(crate) input_mode: InputMode,
    pub(crate) default: Option<Value>,
    pub(crate) description: Option<DiagnosticText>,
    /// Completion values for this attribute (used by LSP)
    pub(crate) completions: Option<Vec<CompletionValue>>,
    /// Provider-side property name (e.g., "VpcId" for AWS Cloud Control)
    pub(crate) provider_name: Option<String>,
    /// Whether this attribute is create-only (immutable after creation)
    pub(crate) create_only: bool,
    /// Override for removability detection.
    /// `None` = auto-detect: removable when optional, mutable, and writable.
    /// `Some(false)` = explicitly non-removable (e.g., region inherited from provider).
    /// Only removable attributes trigger removal detection in the differ.
    pub(crate) removable: Option<bool>,
    /// Alternative block name for repeated block syntax (e.g., "operating_region" for "operating_regions")
    pub(crate) block_name: Option<String>,
    /// Whether this attribute is write-only (not returned by the provider's read API).
    /// Write-only attributes are sent to the provider during create/update but may not
    /// appear in read responses. This is NOT related to sensitive/secret values — it
    /// indicates a CloudFormation `writeOnlyProperties` attribute.
    pub(crate) write_only: bool,
    /// Key field for a list-of-structs whose provider API updates only the
    /// entries it receives and leaves omitted keys unchanged.
    pub(crate) keyed_partial_update: Option<KeyedPartialUpdate>,
    /// How this immutable attribute contributes to anonymous resource identity.
    /// When any identity path is declared, only identity values enter the anonymous
    /// address hash; other create-only values are deliberately excluded.
    pub(crate) identity_mode: IdentityMode,
    /// Whether the value of this attribute is populated by the provider
    /// asynchronously *after* the Create call returns. Downstream
    /// resources that read this attribute via a chained access
    /// (`<binding>.<this_attr>...`) without a synchronizing `wait`
    /// block on the binding will be rejected at validate time
    /// (carina#3034). Examples:
    /// - ACM `Certificate.status` (PENDING_VALIDATION → ISSUED)
    /// - CloudFront `Distribution.domain_name`
    /// - RDS `DBInstance.endpoint`
    ///
    /// Independent of `read_only`: a deferred-populate attribute may
    /// also be `read_only` (the user cannot set it), but a `read_only`
    /// attribute is not necessarily deferred-populate (it may be
    /// populated synchronously, e.g. an ARN echoed back by Create).
    pub(crate) deferred_populate: bool,
}

/// Exhaustive read-only view of an [`AttributeSchema`].
///
/// This deliberately has no `#[non_exhaustive]`: conversion seams should
/// destructure every field so additions become compile errors.
#[derive(Debug, Clone, Copy)]
pub struct AttributeSchemaParts<'a, R: PatternForm = Draft> {
    pub name: &'a str,
    pub attr_type: &'a PatternAttributeType<R>,
    /// The declared top-level mode. Top-level attributes have no schema
    /// ancestor, so this is also their effective mode.
    pub declared_input_mode: InputMode,
    pub default: Option<&'a Value>,
    pub description: Option<&'a str>,
    pub completions: Option<&'a [CompletionValue]>,
    pub provider_name: Option<&'a str>,
    pub create_only: bool,
    pub removable: Option<bool>,
    pub block_name: Option<&'a str>,
    pub write_only: bool,
    pub keyed_partial_update: Option<&'a KeyedPartialUpdate>,
    pub identity_mode: IdentityMode,
    pub deferred_populate: bool,
}

/// Builder for an optional user-input attribute.
pub struct OptionalAttributeSchemaBuilder<R: PatternForm = Draft> {
    attribute: PatternAttributeSchema<R>,
}

/// Builder for a required user-input attribute.
pub struct RequiredAttributeSchemaBuilder<R: PatternForm = Draft> {
    attribute: PatternAttributeSchema<R>,
}

/// Builder for an optional create-only user-input attribute.
pub struct CreateOnlyOptionalAttributeSchemaBuilder<R: PatternForm = Draft> {
    attribute: PatternAttributeSchema<R>,
}

/// Builder for a required create-only user-input attribute.
pub struct CreateOnlyRequiredAttributeSchemaBuilder<R: PatternForm = Draft> {
    attribute: PatternAttributeSchema<R>,
}

/// Builder for a provider-populated attribute.
pub struct ProviderPopulatedAttributeSchemaBuilder<R: PatternForm = Draft> {
    attribute: PatternAttributeSchema<R>,
}

impl<R: PatternForm> PatternAttributeSchema<R> {
    fn with_input_mode(
        name: impl Into<String>,
        attr_type: PatternAttributeType<R>,
        input_mode: InputMode,
    ) -> Self {
        Self {
            name: name.into(),
            attr_type,
            input_mode,
            default: None,
            description: None,
            completions: None,
            provider_name: None,
            create_only: false,
            removable: None,
            block_name: None,
            write_only: false,
            keyed_partial_update: None,
            identity_mode: IdentityMode::None,
            deferred_populate: false,
        }
    }

    pub fn optional(
        name: impl Into<String>,
        attr_type: PatternAttributeType<R>,
    ) -> OptionalAttributeSchemaBuilder<R> {
        OptionalAttributeSchemaBuilder {
            attribute: Self::with_input_mode(name, attr_type, InputMode::Optional),
        }
    }

    pub fn required(
        name: impl Into<String>,
        attr_type: PatternAttributeType<R>,
    ) -> RequiredAttributeSchemaBuilder<R> {
        RequiredAttributeSchemaBuilder {
            attribute: Self::with_input_mode(name, attr_type, InputMode::Required),
        }
    }

    pub fn provider_populated(
        name: impl Into<String>,
        attr_type: PatternAttributeType<R>,
    ) -> ProviderPopulatedAttributeSchemaBuilder<R> {
        ProviderPopulatedAttributeSchemaBuilder {
            attribute: Self::with_input_mode(name, attr_type, InputMode::ProviderPopulated),
        }
    }

    pub fn parts(&self) -> AttributeSchemaParts<'_, R> {
        AttributeSchemaParts {
            name: &self.name,
            attr_type: &self.attr_type,
            declared_input_mode: self.input_mode,
            default: self.default.as_ref(),
            description: self.description.as_deref(),
            completions: self.completions.as_deref(),
            provider_name: self.provider_name.as_deref(),
            create_only: self.create_only,
            removable: self.removable,
            block_name: self.block_name.as_deref(),
            write_only: self.write_only,
            keyed_partial_update: self.keyed_partial_update.as_ref(),
            identity_mode: self.identity_mode,
            deferred_populate: self.deferred_populate,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn attr_type(&self) -> &PatternAttributeType<R> {
        &self.attr_type
    }

    pub fn input_mode(&self) -> InputMode {
        self.input_mode
    }

    pub fn default_value(&self) -> Option<&Value> {
        self.default.as_ref()
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn completions(&self) -> Option<&[CompletionValue]> {
        self.completions.as_deref()
    }

    pub fn provider_name(&self) -> Option<&str> {
        self.provider_name.as_deref()
    }

    pub fn is_create_only(&self) -> bool {
        self.create_only
    }

    pub fn removability_override(&self) -> Option<bool> {
        self.removable
    }

    pub fn block_name(&self) -> Option<&str> {
        self.block_name.as_deref()
    }

    pub fn is_write_only(&self) -> bool {
        self.write_only
    }

    pub fn is_identity(&self) -> bool {
        self.identity_mode.is_identity()
    }

    pub fn identity_mode(&self) -> IdentityMode {
        self.identity_mode
    }

    pub fn is_deferred_populate(&self) -> bool {
        self.deferred_populate
    }

    pub fn is_required(&self) -> bool {
        self.input_mode.is_required()
    }

    pub fn is_read_only(&self) -> bool {
        self.input_mode.is_provider_populated()
    }

    /// Whether this attribute can be removed from infrastructure.
    /// Auto-detected: optional (not required), mutable (not create-only), and writable
    /// (not read-only) attributes are removable by default. Can be overridden with
    /// `.removable()` or `.non_removable()`.
    pub fn is_removable(&self) -> bool {
        self.removable
            .unwrap_or(!self.is_required() && !self.create_only && !self.is_read_only())
    }
}

macro_rules! impl_user_input_attribute_builder {
    ($builder:ident) => {
        impl<R: PatternForm> $builder<R> {
            pub fn write_only(mut self) -> Self {
                self.attribute.write_only = true;
                self
            }

            pub fn keyed_partial_update(mut self, key_field: impl Into<String>) -> Self {
                self.attribute.keyed_partial_update = Some(KeyedPartialUpdate::declared(key_field));
                self
            }

            pub fn with_description(mut self, description: impl Into<String>) -> Self {
                self.attribute.description = Some(DiagnosticText::new(description));
                self
            }

            pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
                self.attribute.provider_name = Some(name.into());
                self
            }

            pub fn with_block_name(mut self, name: impl Into<String>) -> Self {
                self.attribute.block_name = Some(name.into());
                self
            }

            pub fn with_completions(mut self, completions: Vec<CompletionValue>) -> Self {
                self.attribute.completions = Some(completions);
                self
            }

            pub fn build(self) -> PatternAttributeSchema<R> {
                self.attribute
            }
        }
    };
}

impl_user_input_attribute_builder!(OptionalAttributeSchemaBuilder);
impl_user_input_attribute_builder!(RequiredAttributeSchemaBuilder);
impl_user_input_attribute_builder!(CreateOnlyOptionalAttributeSchemaBuilder);
impl_user_input_attribute_builder!(CreateOnlyRequiredAttributeSchemaBuilder);

impl<R: PatternForm> OptionalAttributeSchemaBuilder<R> {
    pub fn create_only(mut self) -> CreateOnlyOptionalAttributeSchemaBuilder<R> {
        self.attribute.create_only = true;
        CreateOnlyOptionalAttributeSchemaBuilder {
            attribute: self.attribute,
        }
    }
}

impl<R: PatternForm> RequiredAttributeSchemaBuilder<R> {
    pub fn create_only(mut self) -> CreateOnlyRequiredAttributeSchemaBuilder<R> {
        self.attribute.create_only = true;
        CreateOnlyRequiredAttributeSchemaBuilder {
            attribute: self.attribute,
        }
    }
}

macro_rules! impl_identity_attribute_builder {
    ($builder:ident) => {
        impl<R: PatternForm> $builder<R> {
            pub fn identity(mut self) -> Self {
                self.attribute.identity_mode = IdentityMode::Required;
                self
            }
        }
    };
}

impl_identity_attribute_builder!(CreateOnlyOptionalAttributeSchemaBuilder);
impl_identity_attribute_builder!(CreateOnlyRequiredAttributeSchemaBuilder);

impl<R: PatternForm> CreateOnlyOptionalAttributeSchemaBuilder<R> {
    pub fn identity_when_present(mut self) -> Self {
        self.attribute.identity_mode = IdentityMode::WhenPresent;
        self
    }
}

impl<R: PatternForm> OptionalAttributeSchemaBuilder<R> {
    pub fn with_default(mut self, value: Value) -> Self {
        self.attribute.default = Some(value);
        self
    }

    pub fn removable(mut self) -> Self {
        self.attribute.removable = Some(true);
        self
    }

    pub fn non_removable(mut self) -> Self {
        self.attribute.removable = Some(false);
        self
    }
}

impl<R: PatternForm> CreateOnlyOptionalAttributeSchemaBuilder<R> {
    pub fn with_default(mut self, value: Value) -> Self {
        self.attribute.default = Some(value);
        self
    }

    pub fn removable(mut self) -> Self {
        self.attribute.removable = Some(true);
        self
    }

    pub fn non_removable(mut self) -> Self {
        self.attribute.removable = Some(false);
        self
    }
}

impl<R: PatternForm> ProviderPopulatedAttributeSchemaBuilder<R> {
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.attribute.description = Some(DiagnosticText::new(description));
        self
    }

    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.attribute.provider_name = Some(name.into());
        self
    }

    pub fn deferred_populate(mut self) -> Self {
        self.attribute.deferred_populate = true;
        self
    }

    pub fn build(self) -> PatternAttributeSchema<R> {
        self.attribute
    }
}

/// Classification of a resource schema: managed (full CRUD lifecycle) vs
/// data source (read-only lookup of existing infrastructure).
///
/// See `notes/specs/2026-05-02-resource-vs-data-source-design.md` (Decision 1-1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SchemaKind {
    Resource,
    DataSource,
}

/// Failure to resolve a dotted attribute path through one resource schema.
///
/// The first segment names a top-level attribute. Every following segment
/// names either a field on a `Struct` or a key in a `Map`. List indexing is
/// unsupported because dotted wait predicates do not carry an index syntax.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttributePathTypeError {
    #[error("attribute path cannot be empty")]
    Empty,
    #[error("unknown top-level attribute `{}`", DiagnosticText::new(attribute))]
    UnknownAttribute { attribute: String },
    #[error(
        "unknown field `{}` on struct `{}` after `{}`",
        DiagnosticText::new(field),
        DiagnosticText::new(struct_name),
        DiagnosticText::new(parent_path)
    )]
    UnknownStructField {
        parent_path: String,
        field: String,
        struct_name: String,
    },
    #[error(
        "cannot traverse `{}` because it has type {}; only struct fields and map values can be traversed",
        DiagnosticText::new(path),
        DiagnosticText::new(type_name)
    )]
    CannotTraverse { path: String, type_name: String },
}

pub(crate) fn struct_fields_with_defs<'a, R: PatternForm>(
    attr_type: &'a PatternAttributeType<R>,
    defs: &'a std::collections::BTreeMap<String, PatternAttributeType<R>>,
) -> Option<&'a IndexedStructFields<R>> {
    match attr_type.resolve_refs_with_defs(defs).as_attr().kind() {
        AttrTypeKind::Struct { fields, .. } => Some(fields),
        _ => None,
    }
}

pub(crate) fn union_members_with_defs<'a, R: PatternForm>(
    attr_type: &'a PatternAttributeType<R>,
    defs: &'a std::collections::BTreeMap<String, PatternAttributeType<R>>,
) -> Option<UnionMembers<'a, R>> {
    let mut visited_refs = Vec::new();
    match attr_type
        .resolve_refs_with_defs_on_path(defs, &mut visited_refs)
        .as_attr()
        .kind()
    {
        AttrTypeKind::Union(members) => Some(UnionMembers::new_after_union_on_path(
            members.as_raw_slice(),
            defs,
            visited_refs,
        )),
        _ => None,
    }
}

fn enum_identity_matches_input(
    input: &str,
    enum_name: &str,
    identity: Option<&TypeIdentity>,
) -> bool {
    if input.strip_prefix(&format!("{enum_name}.")).is_some() {
        return true;
    }
    if let Some(identity) = identity {
        return input
            .strip_prefix(&format!("{identity}."))
            .is_some_and(|value| !value.is_empty());
    }
    false
}

/// How a managed resource handles create-before-destroy name conflicts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UniqueNameSpec {
    /// User-chosen unique name attribute; create-first needs a different value or an authored prefix.
    Attribute(String),
    /// A replacement can coexist with the original without a unique-name restriction.
    Coexisting,
    /// No unique name and the replacement conflicts with the original (server-side uniqueness/scoping); create_before_destroy is a plan-time error.
    #[default]
    Conflicting,
}

/// Resource schema.
///
/// Construction and mutation go through chained builders. The read-only view
/// remains exhaustively destructurable for conversion seams:
///
/// ```
/// use carina_core::schema::{ResourceSchema, ResourceSchemaParts};
///
/// let schema = ResourceSchema::new("test.Widget");
/// let ResourceSchemaParts {
///     resource_type,
///     attributes,
///     description,
///     validation,
///     input_rules,
///     kind,
///     unique_name,
///     operation_config,
///     field_groups,
///     default_prevent_destroy,
///     default_wait_timeout,
///     default_wait_interval,
///     defs,
/// } = schema.parts();
/// let _ = (
///     resource_type,
///     attributes,
///     description,
///     validation,
///     input_rules,
///     kind,
///     unique_name,
///     operation_config,
///     field_groups,
///     default_prevent_destroy,
///     default_wait_timeout,
///     default_wait_interval,
///     defs,
/// );
/// ```
#[derive(Debug, Clone)]
pub struct PatternResourceSchema<R: PatternForm = Draft> {
    pub(crate) resource_type: String,
    pub(crate) attributes: BTreeMap<String, PatternAttributeSchema<R>>,
    duplicate_attributes: Vec<String>,
    pub(crate) description: Option<DiagnosticText>,
    /// Cross-attribute validation, including its fingerprintable source.
    pub(crate) validation: ResourceValidation,
    /// Scoped desired-input rules; only classified write sites may evaluate them.
    pub(crate) input_rules: Vec<InputRule<R>>,
    /// Whether this is a managed resource or a data source.
    /// Data sources must be used with the `read` keyword.
    pub(crate) kind: SchemaKind,
    /// How this resource handles create-before-destroy name conflicts.
    pub(crate) unique_name: UniqueNameSpec,
    /// Per-resource operational config (timeouts, retries).
    /// When None, provider defaults are used.
    pub(crate) operation_config: Option<OperationConfig>,
    /// Declarative cardinality constraints over sibling attributes.
    pub(crate) field_groups: Vec<FieldGroup>,
    /// Whether resources of this type are protected from destruction unless
    /// the user explicitly opts out.
    pub(crate) default_prevent_destroy: bool,
    /// Default total timeout for `wait <target> { ... }` polling against
    /// this resource type. `None` falls back to
    /// [`WAIT_DEFAULT_TIMEOUT`].
    pub(crate) default_wait_timeout: Option<std::time::Duration>,
    /// Default poll cadence between `read()` calls for `wait <target>`
    /// against this resource type. `None` falls back to
    /// [`WAIT_DEFAULT_INTERVAL`].
    pub(crate) default_wait_interval: Option<std::time::Duration>,
    /// Named definitions reachable via [`AttrTypeKind::Ref`] from this
    /// resource's attribute types. Empty for resources whose attribute
    /// graph contains no cycles (the common case).
    ///
    /// Introduced in carina#3340 so cyclic CloudFormation definition
    /// graphs (WAFv2 `WebACL.Statement`, AppSync `GraphQLApi`, ...) can
    /// be represented in the type system without flattening to
    /// `Map(String, String)` blobs. Walk-sites that traverse
    /// `AttributeType` (differ, detail_rows, LSP) MUST consult `defs`
    /// to resolve `Ref` variants rather than fall through a wildcard.
    pub(crate) defs: std::collections::BTreeMap<String, PatternAttributeType<R>>,
}

/// Exhaustive read-only view of a [`ResourceSchema`].
///
/// This deliberately has no `#[non_exhaustive]`: conversion seams should
/// destructure every field so additions become compile errors.
#[derive(Debug, Clone, Copy)]
pub struct ResourceSchemaParts<'a, R: PatternForm = Draft> {
    pub resource_type: &'a str,
    pub attributes: &'a BTreeMap<String, PatternAttributeSchema<R>>,
    pub description: Option<&'a str>,
    pub validation: &'a ResourceValidation,
    pub input_rules: &'a [InputRule<R>],
    pub kind: SchemaKind,
    pub unique_name: &'a UniqueNameSpec,
    pub operation_config: Option<&'a OperationConfig>,
    pub field_groups: &'a [FieldGroup],
    pub default_prevent_destroy: bool,
    pub default_wait_timeout: Option<std::time::Duration>,
    pub default_wait_interval: Option<std::time::Duration>,
    pub defs: &'a std::collections::BTreeMap<String, PatternAttributeType<R>>,
}

/// Source of a resource's executable cross-attribute validation.
#[derive(Debug, Clone, Default)]
pub enum ResourceValidation {
    #[default]
    None,
    /// Portable declarations received from a WASM provider by the plugin host.
    Declared(Vec<ValidatorType>),
}

impl ResourceValidation {
    /// Return the executable validator represented by this source, if any.
    fn validator(&self) -> Option<ResourceValidator> {
        match self {
            Self::None => None,
            Self::Declared(types) => build_validator_from_types(types),
        }
    }
}

/// Structured location of one whole-schema validation issue.
///
/// Attribute paths are kept distinct from schema-level declarations so wire
/// decoders and other adapters cannot accidentally present
/// `field_groups[0]` or `defs.Tag.key` as a resource attribute.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SchemaValidationIssueLocation {
    Attribute(ProviderKey),
    Definition(ProviderKey),
    FieldGroup(usize),
    InputRule(usize),
    UniqueName,
    DefaultPreventDestroy,
}

impl SchemaValidationIssueLocation {
    fn raw_path(&self) -> String {
        match self {
            Self::Attribute(path) => path.as_str().to_owned(),
            Self::Definition(path) => format!("defs.{}", path.as_str()),
            Self::FieldGroup(index) => format!("field_groups[{index}]"),
            Self::InputRule(index) => format!("input_rules[{index}]"),
            Self::UniqueName => "unique_name".into(),
            Self::DefaultPreventDestroy => "default_prevent_destroy".into(),
        }
    }

    fn with_suffix(&self, suffix: impl fmt::Display) -> Self {
        match self {
            Self::Attribute(path) => Self::Attribute(format!("{}{suffix}", path.as_str()).into()),
            Self::Definition(path) => Self::Definition(format!("{}{suffix}", path.as_str()).into()),
            Self::FieldGroup(_)
            | Self::InputRule(_)
            | Self::UniqueName
            | Self::DefaultPreventDestroy => {
                unreachable!("schema-level issue locations cannot have type-path descendants")
            }
        }
    }

    pub fn attribute_path(&self) -> Option<&str> {
        match self {
            Self::Attribute(path) => Some(path.as_str()),
            Self::Definition(_)
            | Self::FieldGroup(_)
            | Self::InputRule(_)
            | Self::UniqueName
            | Self::DefaultPreventDestroy => None,
        }
    }
}

impl fmt::Display for SchemaValidationIssueLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Attribute(path) => write!(f, "{path}"),
            Self::Definition(path) => write!(f, "defs.{path}"),
            Self::FieldGroup(index) => write!(f, "field_groups[{index}]"),
            Self::InputRule(index) => write!(f, "input_rules[{index}]"),
            Self::UniqueName => f.write_str("unique_name"),
            Self::DefaultPreventDestroy => f.write_str("default_prevent_destroy"),
        }
    }
}

/// An Enum base describes the enum definition, never a destination slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumBaseMemberLayerError;

impl EnumBaseMemberLayerError {
    fn message(self) -> &'static str {
        "enum base cannot contain slot-local member constraints"
    }
}

impl fmt::Display for EnumBaseMemberLayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for EnumBaseMemberLayerError {}

/// Environment-backed provider secrets must have a String type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretConfigAttributeTypeError;
impl SecretConfigAttributeTypeError {
    fn message(self) -> &'static str {
        "secret configuration attributes must have type String"
    }
}
impl fmt::Display for SecretConfigAttributeTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for SecretConfigAttributeTypeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SchemaDefinitionMessage {
    Text(DiagnosticText),
    EnumBaseMemberLayer(EnumBaseMemberLayerError),
    SecretConfigAttributeType(SecretConfigAttributeTypeError),
}

impl SchemaDefinitionMessage {
    fn as_str(&self) -> &str {
        match self {
            Self::Text(text) => text.as_str(),
            Self::EnumBaseMemberLayer(error) => error.message(),
            Self::SecretConfigAttributeType(error) => error.message(),
        }
    }
    fn enum_base_member_error(&self) -> Option<&EnumBaseMemberLayerError> {
        match self {
            Self::EnumBaseMemberLayer(error) => Some(error),
            Self::Text(_) | Self::SecretConfigAttributeType(_) => None,
        }
    }
}
impl From<String> for SchemaDefinitionMessage {
    fn from(text: String) -> Self {
        Self::Text(text.into())
    }
}
impl From<DiagnosticText> for SchemaDefinitionMessage {
    fn from(text: DiagnosticText) -> Self {
        Self::Text(text)
    }
}
impl fmt::Display for SchemaDefinitionMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SchemaDefinitionIssue {
    input_rule_error: Option<InputRuleError>,
    pattern_error: Option<PatternCompileError>,
    location: SchemaValidationIssueLocation,
    path: ProviderKey,
    message: SchemaDefinitionMessage,
}

impl fmt::Display for SchemaDefinitionIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

fn fmt_schema_issues(issues: &[SchemaDefinitionIssue], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for (index, issue) in issues.iter().enumerate() {
        if index != 0 {
            f.write_str("; ")?;
        }
        fmt::Display::fmt(issue, f)?;
    }
    Ok(())
}

/// Error returned when a resource-schema draft fails whole-schema validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSchemaValidationError {
    resource_type: ProviderKey,
    issues: Vec<SchemaDefinitionIssue>,
}

impl ResourceSchemaValidationError {
    pub fn enum_base_member_errors(
        &self,
    ) -> impl Iterator<Item = (&SchemaValidationIssueLocation, &EnumBaseMemberLayerError)> {
        self.issues.iter().filter_map(|issue| {
            issue
                .message
                .enum_base_member_error()
                .map(|error| (&issue.location, error))
        })
    }

    pub fn input_rule_errors(
        &self,
    ) -> impl Iterator<Item = (&SchemaValidationIssueLocation, &InputRuleError)> {
        self.issues.iter().filter_map(|issue| {
            issue
                .input_rule_error
                .as_ref()
                .map(|error| (&issue.location, error))
        })
    }

    pub fn pattern_errors(
        &self,
    ) -> impl Iterator<Item = (&SchemaValidationIssueLocation, &PatternCompileError)> {
        self.issues.iter().filter_map(|issue| {
            issue
                .pattern_error
                .as_ref()
                .map(|error| (&issue.location, error))
        })
    }

    /// Return the stable schema path and message for every rejected rule.
    pub fn issues(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.issues
            .iter()
            .map(|issue| (issue.path.as_str(), issue.message.as_str()))
    }

    /// Return each issue's typed location and message.
    pub fn located_issues(
        &self,
    ) -> impl ExactSizeIterator<Item = (&SchemaValidationIssueLocation, &str)> {
        self.issues
            .iter()
            .map(|issue| (&issue.location, issue.message.as_str()))
    }
}

impl fmt::Display for ResourceSchemaValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "resource schema `{}` is invalid: ", self.resource_type)?;
        fmt_schema_issues(&self.issues, f)
    }
}

impl std::error::Error for ResourceSchemaValidationError {}

/// Error returned when provider-config attribute types fail graph validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSchemaValidationError {
    issues: Vec<SchemaDefinitionIssue>,
}

impl ConfigSchemaValidationError {
    pub fn secret_type_errors(
        &self,
    ) -> impl Iterator<
        Item = (
            &SchemaValidationIssueLocation,
            &SecretConfigAttributeTypeError,
        ),
    > {
        self.issues.iter().filter_map(|issue| match &issue.message {
            SchemaDefinitionMessage::SecretConfigAttributeType(error) => {
                Some((&issue.location, error))
            }
            SchemaDefinitionMessage::Text(_) | SchemaDefinitionMessage::EnumBaseMemberLayer(_) => {
                None
            }
        })
    }

    pub fn enum_base_member_errors(
        &self,
    ) -> impl Iterator<Item = (&SchemaValidationIssueLocation, &EnumBaseMemberLayerError)> {
        self.issues.iter().filter_map(|issue| {
            issue
                .message
                .enum_base_member_error()
                .map(|error| (&issue.location, error))
        })
    }

    pub fn pattern_errors(
        &self,
    ) -> impl Iterator<Item = (&SchemaValidationIssueLocation, &PatternCompileError)> {
        self.issues.iter().filter_map(|issue| {
            issue
                .pattern_error
                .as_ref()
                .map(|error| (&issue.location, error))
        })
    }

    pub fn issues(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.issues
            .iter()
            .map(|issue| (issue.path.as_str(), issue.message.as_str()))
    }

    /// Return each issue's typed location and message.
    pub fn located_issues(
        &self,
    ) -> impl ExactSizeIterator<Item = (&SchemaValidationIssueLocation, &str)> {
        self.issues
            .iter()
            .map(|issue| (&issue.location, issue.message.as_str()))
    }
}

impl fmt::Display for ConfigSchemaValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("provider config schema is invalid: ")?;
        fmt_schema_issues(&self.issues, f)
    }
}

impl std::error::Error for ConfigSchemaValidationError {}

/// A top-level resource attribute read through a validated schema witness.
///
/// Top-level attributes have no schema ancestor, so their declared and
/// effective modes are identical. Descending through [`Self::value_type`]
/// carries that effective mode into every nested [`EffectiveField`].
#[derive(Debug, Clone)]
pub struct EffectiveAttribute<'a> {
    attribute: &'a PatternAttributeSchema<Compiled>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    path: Vec<String>,
}

impl<'a> EffectiveAttribute<'a> {
    pub fn name(&self) -> &'a str {
        &self.attribute.name
    }

    pub fn path(&self) -> &[String] {
        &self.path
    }

    pub fn field_type(&self) -> &'a PatternAttributeType<Compiled> {
        &self.attribute.attr_type
    }

    pub fn description(&self) -> Option<&'a str> {
        self.attribute.description.as_deref()
    }

    pub fn provider_name(&self) -> Option<&'a str> {
        self.attribute.provider_name.as_deref()
    }

    pub fn block_name(&self) -> Option<&'a str> {
        self.attribute.block_name.as_deref()
    }

    pub fn effective_input_mode(&self) -> InputMode {
        self.attribute.input_mode
    }

    pub fn is_required(&self) -> bool {
        self.effective_input_mode().is_required()
    }

    pub fn is_read_only(&self) -> bool {
        self.effective_input_mode().is_provider_populated()
    }

    pub fn is_write_only(&self) -> bool {
        self.attribute.write_only
    }

    /// Return keyed partial-update semantics proven by whole-schema
    /// validation.
    pub fn keyed_partial_update(&self) -> Option<&'a KeyedPartialUpdate> {
        self.attribute.keyed_partial_update.as_ref()
    }

    pub fn is_deferred_populate(&self) -> bool {
        self.attribute.deferred_populate
    }

    pub fn is_create_only(&self) -> bool {
        self.attribute.create_only
    }

    pub fn identity_mode(&self) -> IdentityMode {
        self.attribute.identity_mode
    }

    pub fn value_type(&self) -> EffectiveType<'a> {
        EffectiveType {
            attr_type: &self.attribute.attr_type,
            defs: self.defs,
            path: self.path.clone(),
            field_ancestry: FieldAncestry::from_input_mode(self.effective_input_mode()),
        }
    }

    /// Validate an authored value with this attribute's effective ancestry.
    pub fn validate<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Result<(), TypeError> {
        self.value_type().validate(value)
    }

    /// Validate an authored value and retain paths for every diagnostic.
    pub fn validate_collect<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Vec<(FieldPath, TypeError)> {
        self.value_type().validate_collect(value)
    }

    /// Canonicalize provider or persisted state with this attribute's
    /// effective ancestry.
    pub fn canonicalize_state(&self, value: Value) -> CanonicalState {
        self.value_type().canonicalize_state(value)
    }

    pub fn field_candidates_with_budget(
        &self,
        budget: &mut ShapeWalkBudget,
    ) -> Vec<EffectiveField<'a>> {
        self.value_type().field_candidates_with_budget(budget)
    }

    pub fn field_candidates(&self) -> Vec<EffectiveField<'a>> {
        self.value_type().field_candidates()
    }
}

/// A nested struct field whose input mode has been resolved for one concrete
/// reference path from a validated resource or config root.
///
/// This type has no public constructor. Consequently, callers cannot inspect
/// a nested field mode without first choosing the path that determines it.
#[derive(Debug, Clone)]
pub struct EffectiveField<'a> {
    field: &'a PatternStructField<Compiled>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    path: Vec<String>,
    ancestry: FieldAncestry,
}

impl<'a> EffectiveField<'a> {
    pub fn name(&self) -> &'a str {
        &self.field.name
    }

    pub fn path(&self) -> &[String] {
        &self.path
    }

    pub fn field_type(&self) -> &'a PatternAttributeType<Compiled> {
        &self.field.field_type
    }

    pub fn description(&self) -> Option<&'a str> {
        self.field.description.as_deref()
    }

    pub fn provider_name(&self) -> Option<&'a str> {
        self.field.provider_name.as_deref()
    }

    /// Return the authoring block alias only when it is active on this path.
    /// A declared alias below provider-populated output is inert.
    pub fn block_name(&self) -> Option<&'a str> {
        self.ancestry.block_name(self.field)
    }

    pub fn effective_input_mode(&self) -> InputMode {
        self.ancestry.effective_input_mode(self.field)
    }

    pub fn is_required(&self) -> bool {
        self.effective_input_mode().is_required()
    }

    pub fn is_read_only(&self) -> bool {
        self.effective_input_mode().is_provider_populated()
    }

    pub fn is_write_only(&self) -> bool {
        self.field.write_only
    }

    pub fn identity_mode(&self) -> IdentityMode {
        self.field.identity_mode
    }

    pub fn is_deferred_populate(&self) -> bool {
        self.field.deferred_populate
    }

    pub fn value_type(&self) -> EffectiveType<'a> {
        EffectiveType {
            attr_type: &self.field.field_type,
            defs: self.defs,
            path: self.path.clone(),
            field_ancestry: self.ancestry.descend(self.field),
        }
    }

    pub fn field_candidates_with_budget(
        &self,
        budget: &mut ShapeWalkBudget,
    ) -> Vec<EffectiveField<'a>> {
        self.value_type().field_candidates_with_budget(budget)
    }

    pub fn field_candidates(&self) -> Vec<EffectiveField<'a>> {
        self.value_type().field_candidates()
    }
}

/// A type cursor that retains the effective ancestry of the schema node whose
/// value it describes. Transparent list/union descent therefore cannot lose
/// the mode context needed when the cursor next reaches a struct field.
#[derive(Debug, Clone)]
pub struct EffectiveType<'a> {
    attr_type: &'a PatternAttributeType<Compiled>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    path: Vec<String>,
    field_ancestry: FieldAncestry,
}

impl<'a> EffectiveType<'a> {
    /// A structural value walk without an enclosing attribute's mode context.
    pub(crate) fn for_value_walk(
        attr_type: &'a PatternAttributeType<Compiled>,
        defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    ) -> Self {
        Self {
            attr_type,
            defs,
            path: Vec::new(),
            field_ancestry: FieldAncestry::WRITABLE,
        }
    }

    /// Whether this exact projected type inherits provider-populated mode.
    pub(crate) fn is_provider_populated(&self) -> bool {
        self.field_ancestry.provider_populated
    }

    pub fn as_type(&self) -> &'a PatternAttributeType<Compiled> {
        self.attr_type
    }

    pub fn path(&self) -> &[String] {
        &self.path
    }

    pub(crate) fn defs(&self) -> &'a BTreeMap<String, PatternAttributeType<Compiled>> {
        self.defs
    }

    pub(crate) fn ancestry(&self) -> FieldAncestry {
        self.field_ancestry
    }

    pub fn shape(&self) -> Shape<'a, Compiled> {
        self.attr_type.shape_with_defs(self.defs)
    }

    /// Validate an authored value without discarding the reference path that
    /// determines nested field modes.
    pub fn validate<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Result<(), TypeError> {
        validate_attr_with_defs(self.attr_type, value, self.defs, self.field_ancestry)
    }

    /// Retain the primary error and all diagnostic paths for this exact value.
    pub fn validate_findings<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> ValueValidationFindings {
        let knowledge = match value
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map(|proof| proof.into_classification())
        {
            Ok(value) => value,
            Err(error) => {
                return value_validation::classification_error(knowledge_type_error(error));
            }
        };
        value_validation::validate_value_locally(
            self.attr_type,
            &knowledge,
            self.defs,
            self.field_ancestry,
            None,
        )
    }

    /// Validate an authored value and retain paths for every diagnostic.
    pub fn validate_collect<P: PlaceholderKind, B: BindingAddress>(
        &self,
        value: &Value<P, B>,
    ) -> Vec<(FieldPath, TypeError)> {
        self.validate_findings(value)
            .local
            .into_iter()
            .map(|finding| (finding.path.clone(), finding.into_error()))
            .collect()
    }

    /// Canonicalize provider or persisted state without discarding the
    /// reference path that determines nested field modes.
    pub fn canonicalize_state(&self, value: Value) -> CanonicalState {
        crate::value::canonicalize_state_with_type_and_ancestry(
            value,
            self.attr_type,
            self.defs,
            self.field_ancestry,
        )
    }

    pub fn list_element(&self) -> Option<Self> {
        let Shape::List { element_type, .. } = self.shape() else {
            return None;
        };
        Some(Self {
            attr_type: element_type,
            defs: self.defs,
            path: self.path.clone(),
            field_ancestry: self.field_ancestry,
        })
    }

    pub(crate) fn union_members(&self) -> Vec<Self> {
        union_members_with_defs(self.attr_type, self.defs)
            .into_iter()
            .flat_map(|members| {
                members
                    .iter()
                    .flatten()
                    .map(|member| Self {
                        attr_type: member.as_attr(),
                        defs: self.defs,
                        path: self.path.clone(),
                        field_ancestry: self.field_ancestry,
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub fn map_value(&self) -> Option<Self> {
        let Shape::Map { value, .. } = self.shape() else {
            return None;
        };
        Some(Self {
            attr_type: value,
            defs: self.defs,
            path: self.path.clone(),
            field_ancestry: self.field_ancestry,
        })
    }

    /// Return whether this type graph can reach a `Struct` value through
    /// transparent containers, unions, or schema references.
    pub fn contains_struct_with_budget(&self, budget: &mut ShapeWalkBudget) -> bool {
        type_contains_struct(self.attr_type, self.defs, budget)
    }

    pub fn contains_struct(&self) -> bool {
        let mut budget = ShapeWalkBudget::new(64);
        self.contains_struct_with_budget(&mut budget)
    }

    pub fn field_candidates_with_budget(
        &self,
        budget: &mut ShapeWalkBudget,
    ) -> Vec<EffectiveField<'a>> {
        let mut fields = Vec::new();
        collect_effective_field_candidates(
            self.attr_type,
            self.defs,
            &self.path,
            self.field_ancestry,
            budget,
            &mut fields,
        );
        fields
    }

    pub fn field_candidates(&self) -> Vec<EffectiveField<'a>> {
        let mut budget = ShapeWalkBudget::new(64);
        self.field_candidates_with_budget(&mut budget)
    }

    pub fn find_field_with_budget(
        &self,
        name: &str,
        budget: &mut ShapeWalkBudget,
    ) -> Option<EffectiveField<'a>> {
        self.find_indexed_field(name, true, budget)
    }

    pub(crate) fn find_field_by_canonical_name_with_budget(
        &self,
        name: &str,
        budget: &mut ShapeWalkBudget,
    ) -> Option<EffectiveField<'a>> {
        self.find_indexed_field(name, false, budget)
    }

    fn find_indexed_field(
        &self,
        name: &str,
        authored: bool,
        budget: &mut ShapeWalkBudget,
    ) -> Option<EffectiveField<'a>> {
        let mut found = None;
        lookup_effective_field(
            self.attr_type,
            self.defs,
            &self.path,
            self.field_ancestry,
            (name, authored),
            budget,
            &mut found,
        );
        found
    }
}

fn lookup_effective_field<'a>(
    attr_type: &'a CompiledAttributeType,
    defs: &'a BTreeMap<String, CompiledAttributeType>,
    parent_path: &[String],
    ancestry: FieldAncestry,
    query: (&str, bool),
    budget: &mut ShapeWalkBudget,
    found: &mut Option<EffectiveField<'a>>,
) {
    if !budget.take() {
        return;
    }
    match attr_type.shape_with_defs(defs) {
        Shape::Struct { .. } => {
            let Some(fields) = struct_fields_with_defs(attr_type, defs) else {
                return;
            };
            let field = if query.1 {
                fields.first_authored_field(query.0, |field| {
                    ancestry.block_name(field) == Some(query.0)
                })
            } else {
                fields.field(query.0)
            };
            if found.is_none()
                && let Some(field) = field
            {
                let mut path = parent_path.to_vec();
                path.push(field.name.clone());
                *found = Some(EffectiveField {
                    field,
                    defs,
                    path,
                    ancestry,
                });
            }
        }
        Shape::List { element_type, .. } => lookup_effective_field(
            element_type,
            defs,
            parent_path,
            ancestry,
            query,
            budget,
            found,
        ),
        Shape::Union => {
            if let Some(members) = union_members_with_defs(attr_type, defs) {
                // Preserve the candidate walk's budget and declaration order.
                for member in members.iter().flatten() {
                    lookup_effective_field(
                        member.as_attr(),
                        defs,
                        parent_path,
                        ancestry,
                        query,
                        budget,
                        found,
                    );
                }
            }
        }
        Shape::UnloadedSchemaType(_)
        | Shape::Reference { .. }
        | Shape::String { .. }
        | Shape::Int { .. }
        | Shape::Float { .. }
        | Shape::Bool
        | Shape::Duration
        | Shape::Enum { .. }
        | Shape::Map { .. } => {}
    }
}

fn type_contains_struct(
    attr_type: &CompiledAttributeType,
    defs: &BTreeMap<String, CompiledAttributeType>,
    budget: &mut ShapeWalkBudget,
) -> bool {
    if !budget.take() {
        return false;
    }
    let Ok(resolution) = resolve_refs_on_path(attr_type, defs, &mut Vec::new()) else {
        return false;
    };
    match &resolution.attr.kind {
        AttrTypeKind::UnloadedSchemaType(_) => false,
        AttrTypeKind::Struct { .. } => true,
        AttrTypeKind::List { element_type, .. } => type_contains_struct(element_type, defs, budget),
        AttrTypeKind::Map { value, .. } => type_contains_struct(value, defs, budget),
        AttrTypeKind::Union(members) => members
            .as_raw_slice()
            .iter()
            .any(|member| type_contains_struct(member, defs, budget)),
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Ref(_) => false,
    }
}

fn collect_effective_field_candidates<'a>(
    attr_type: &'a PatternAttributeType<Compiled>,
    defs: &'a BTreeMap<String, PatternAttributeType<Compiled>>,
    parent_path: &[String],
    ancestry: FieldAncestry,
    budget: &mut ShapeWalkBudget,
    out: &mut Vec<EffectiveField<'a>>,
) {
    if !budget.take() {
        return;
    }
    match attr_type.shape_with_defs(defs) {
        Shape::UnloadedSchemaType(_) => {}
        Shape::Struct { name: _ } => {
            let Some(fields) = struct_fields_with_defs(attr_type, defs) else {
                return;
            };
            out.extend(fields.iter().map(|field| {
                let mut path = parent_path.to_vec();
                path.push(field.name.clone());
                EffectiveField {
                    field,
                    defs,
                    path,
                    ancestry,
                }
            }));
        }
        Shape::List { element_type, .. } => collect_effective_field_candidates(
            element_type,
            defs,
            parent_path,
            ancestry,
            budget,
            out,
        ),
        Shape::Union => {
            let Some(members) = union_members_with_defs(attr_type, defs) else {
                return;
            };
            for member in members.iter().flatten() {
                collect_effective_field_candidates(
                    member.as_attr(),
                    defs,
                    parent_path,
                    ancestry,
                    budget,
                    out,
                );
            }
        }
        Shape::Reference { .. }
        | Shape::String { .. }
        | Shape::Int { .. }
        | Shape::Float { .. }
        | Shape::Bool
        | Shape::Duration
        | Shape::Enum { .. }
        | Shape::Map { .. } => {}
    }
}

/// One resolved node on a path that begins at a resource attribute root.
#[derive(Debug, Clone)]
pub enum EffectiveSchemaNode<'a> {
    Attribute(EffectiveAttribute<'a>),
    Field(EffectiveField<'a>),
}

impl<'a> EffectiveSchemaNode<'a> {
    pub fn name(&self) -> &'a str {
        match self {
            Self::Attribute(attribute) => attribute.name(),
            Self::Field(field) => field.name(),
        }
    }

    pub fn path(&self) -> &[String] {
        match self {
            Self::Attribute(attribute) => attribute.path(),
            Self::Field(field) => field.path(),
        }
    }

    pub fn field_type(&self) -> &'a CompiledAttributeType {
        match self {
            Self::Attribute(attribute) => attribute.field_type(),
            Self::Field(field) => field.field_type(),
        }
    }

    pub fn description(&self) -> Option<&'a str> {
        match self {
            Self::Attribute(attribute) => attribute.description(),
            Self::Field(field) => field.description(),
        }
    }

    pub fn block_name(&self) -> Option<&'a str> {
        match self {
            Self::Attribute(attribute) => attribute.block_name(),
            Self::Field(field) => field.block_name(),
        }
    }

    pub fn effective_input_mode(&self) -> InputMode {
        match self {
            Self::Attribute(attribute) => attribute.effective_input_mode(),
            Self::Field(field) => field.effective_input_mode(),
        }
    }

    pub fn is_required(&self) -> bool {
        self.effective_input_mode().is_required()
    }

    pub fn is_read_only(&self) -> bool {
        self.effective_input_mode().is_provider_populated()
    }

    pub fn is_write_only(&self) -> bool {
        match self {
            Self::Attribute(attribute) => attribute.is_write_only(),
            Self::Field(field) => field.is_write_only(),
        }
    }

    pub fn identity_mode(&self) -> IdentityMode {
        match self {
            Self::Attribute(attribute) => attribute.identity_mode(),
            Self::Field(field) => field.identity_mode(),
        }
    }

    pub fn is_deferred_populate(&self) -> bool {
        match self {
            Self::Attribute(attribute) => attribute.is_deferred_populate(),
            Self::Field(field) => field.is_deferred_populate(),
        }
    }

    pub fn value_type(&self) -> EffectiveType<'a> {
        match self {
            Self::Attribute(attribute) => attribute.value_type(),
            Self::Field(field) => field.value_type(),
        }
    }

    pub fn field_candidates_with_budget(
        &self,
        budget: &mut ShapeWalkBudget,
    ) -> Vec<EffectiveField<'a>> {
        self.value_type().field_candidates_with_budget(budget)
    }

    pub fn field_candidates(&self) -> Vec<EffectiveField<'a>> {
        self.value_type().field_candidates()
    }
}

/// A resource schema that has passed every whole-schema rule.
#[derive(Clone)]
pub struct ValidatedResourceSchema {
    pub(crate) admission_identity: crate::validation::admission::DeclarationId,
    schema: Arc<PatternResourceSchema<Compiled>>,
    identity_paths: Vec<IdentityPath>,
    input_rule_declarations: Arc<crate::input_rules::InputRuleDeclarations>,
}

impl std::fmt::Debug for ValidatedResourceSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatedResourceSchema")
            .field("admission_identity", &self.admission_identity)
            .field("schema", &self.schema)
            .field("identity_paths", &self.identity_paths)
            .finish()
    }
}

impl ValidatedResourceSchema {
    pub(crate) fn input_rule_declarations(&self) -> &crate::input_rules::InputRuleDeclarations {
        &self.input_rule_declarations
    }
    pub fn as_schema(&self) -> &PatternResourceSchema<Compiled> {
        &self.schema
    }

    pub(crate) fn shared_schema(&self) -> Arc<CompiledResourceSchema> {
        Arc::clone(&self.schema)
    }

    pub fn parts(&self) -> ResourceSchemaParts<'_, Compiled> {
        self.schema.parts()
    }

    /// Return every declared identity in deterministic schema-path order.
    ///
    /// The path type preserves the distinction between a top-level attribute
    /// and each nested struct field. Callers must not reconstruct identity
    /// paths from dotted strings.
    pub fn identity_paths(&self) -> &[IdentityPath] {
        &self.identity_paths
    }

    /// Iterate top-level attributes in canonical-name order.
    ///
    /// [`PatternResourceSchema<Compiled>`] stores attributes in a [`BTreeMap`], so every
    /// declaration, diagnostic, and completion walk gets the same order by
    /// construction.
    pub fn effective_attributes(&self) -> impl Iterator<Item = EffectiveAttribute<'_>> {
        self.schema
            .attributes
            .values()
            .map(|attribute| EffectiveAttribute {
                attribute,
                defs: &self.schema.defs,
                path: vec![attribute.name.clone()],
            })
    }

    /// Look up a top-level attribute by its canonical schema name.
    ///
    /// Provider/state/differ paths must use this lookup. Block aliases are an
    /// authored-DSL concern and are accepted only by
    /// [`Self::effective_attribute_by_authored_name`].
    pub fn effective_attribute(&self, name: &str) -> Option<EffectiveAttribute<'_>> {
        let attribute = self.schema.attributes.get(name)?;
        Some(EffectiveAttribute {
            attribute,
            defs: &self.schema.defs,
            path: vec![attribute.name.clone()],
        })
    }

    /// Look up a top-level attribute by either its canonical name or its
    /// authored block alias.
    pub fn effective_attribute_by_authored_name(
        &self,
        name: &str,
    ) -> Option<EffectiveAttribute<'_>> {
        let attribute = self.schema.attributes.get(name).or_else(|| {
            self.schema
                .attributes
                .values()
                .find(|attribute| attribute.block_name.as_deref() == Some(name))
        })?;
        Some(EffectiveAttribute {
            attribute,
            defs: &self.schema.defs,
            path: vec![attribute.name.clone()],
        })
    }

    /// Resolve a canonical provider/state path while retaining the
    /// provider-populated ancestry of the selected reference path.
    pub fn effective_node_at_path(&self, path: &[String]) -> Option<EffectiveSchemaNode<'_>> {
        let (root, rest) = path.split_first()?;
        let mut node = EffectiveSchemaNode::Attribute(self.effective_attribute(root)?);
        for segment in rest {
            let mut budget = ShapeWalkBudget::new(64);
            let field = node
                .value_type()
                .find_field_by_canonical_name_with_budget(segment, &mut budget)?;
            node = EffectiveSchemaNode::Field(field);
        }
        Some(node)
    }

    /// Resolve a validated identity path to its effective schema node.
    pub fn effective_node_at_identity_path(
        &self,
        path: &IdentityPath,
    ) -> Option<EffectiveSchemaNode<'_>> {
        let names =
            path.segments()
                .iter()
                .map(|segment| match segment {
                    IdentityPathSegment::Attribute(name)
                    | IdentityPathSegment::StructField(name) => name.clone(),
                })
                .collect::<Vec<_>>();
        self.effective_node_at_path(&names)
    }

    /// Resolve an authored DSL path, including active block aliases, while
    /// retaining provider-populated ancestry.
    pub fn effective_node_at_authored_path(
        &self,
        path: &[String],
    ) -> Option<EffectiveSchemaNode<'_>> {
        let (root, rest) = path.split_first()?;
        let mut node =
            EffectiveSchemaNode::Attribute(self.effective_attribute_by_authored_name(root)?);
        for segment in rest {
            // Bound each transparent-shape search independently. A long valid
            // field path must not turn a later lookup into `None` merely
            // because earlier segments consumed a shared traversal budget.
            let mut budget = ShapeWalkBudget::new(64);
            let field = node
                .value_type()
                .find_field_with_budget(segment, &mut budget)?;
            node = EffectiveSchemaNode::Field(field);
        }
        Some(node)
    }

    /// Resolve the type at a runtime attribute path while retaining the
    /// provider-populated ancestry of every struct-field descent. Map keys are
    /// runtime path segments and therefore preserve the current ancestry.
    pub fn effective_type_at_attribute_path(
        &self,
        path: &[String],
    ) -> Result<EffectiveType<'_>, AttributePathTypeError> {
        let (first, rest) = path.split_first().ok_or(AttributePathTypeError::Empty)?;
        let attribute = self.schema.attributes.get(first).ok_or_else(|| {
            AttributePathTypeError::UnknownAttribute {
                attribute: first.clone(),
            }
        })?;
        let mut current = EffectiveAttribute {
            attribute,
            defs: &self.schema.defs,
            path: vec![attribute.name.clone()],
        }
        .value_type();
        let mut traversed = first.clone();

        for segment in rest {
            current = match current.shape() {
                Shape::Struct { name: struct_name } => {
                    let fields = struct_fields_with_defs(current.attr_type, current.defs)
                        .expect("Shape::Struct must expose struct fields internally");
                    let field = fields.field(segment).ok_or_else(|| {
                        AttributePathTypeError::UnknownStructField {
                            parent_path: traversed.clone(),
                            field: segment.clone(),
                            struct_name: struct_name.to_string(),
                        }
                    })?;
                    let mut field_path = current.path.clone();
                    field_path.push(field.name.clone());
                    EffectiveField {
                        field,
                        defs: current.defs,
                        path: field_path,
                        ancestry: current.field_ancestry,
                    }
                    .value_type()
                }
                Shape::Map { .. } => current
                    .map_value()
                    .expect("Shape::Map must expose its value type"),
                _ => {
                    return Err(AttributePathTypeError::CannotTraverse {
                        path: traversed,
                        type_name: current.attr_type.type_name(),
                    });
                }
            };
            traversed.push('.');
            traversed.push_str(segment);
        }

        Ok(current)
    }

    #[cfg(test)]
    pub(crate) fn validate(
        &self,
        attributes: &HashMap<String, Value>,
    ) -> Result<(), Vec<TypeError>> {
        self.validate_with_origins(attributes, &|_| false)
    }

    #[cfg(test)]
    pub(crate) fn validate_with_origins(
        &self,
        attributes: &HashMap<String, Value>,
        is_string_literal: &dyn Fn(&str) -> bool,
    ) -> Result<(), Vec<TypeError>> {
        self.validate_with_origins_and_lookup(
            &classified_attributes(attributes)?,
            is_string_literal,
            no_lookup(),
        )
    }

    #[cfg(test)]
    pub(crate) fn validate_with_origins_and_lookup<P: PlaceholderKind, B: BindingAddress>(
        &self,
        attributes: &indexmap::IndexMap<String, Classification<'_, P, B>>,
        is_string_literal: &dyn Fn(&str) -> bool,
        lookup: CustomTypeLookup<'_>,
    ) -> Result<(), Vec<TypeError>> {
        // Legacy schema fixtures inject a leaf callback into the shared value
        // walk. Production admission derives its lookup from the contract.
        self.as_schema()
            .validate_admission_report(
                attributes,
                attributes.iter(),
                is_string_literal,
                &value_validation::AttributeAdmission {
                    known: &|_, selected, proof| {
                        value_validation::validate_value_for_admission(
                            selected.effective.field_type(),
                            proof,
                            self.as_schema().defs(),
                            FieldAncestry::from_input_mode(
                                selected.effective.effective_input_mode(),
                            ),
                            lookup,
                            None,
                        )
                    },
                    unknown: None,
                },
            )
            .into_result()
    }
}

fn config_definition_issues(
    attribute_types: &BTreeMap<String, PatternAttributeType<Draft>>,
) -> Vec<SchemaDefinitionIssue> {
    let defs = BTreeMap::new();
    let mut issues = Vec::new();
    let mut visited_definitions = HashSet::new();
    let mut identified_kinds = HashMap::new();
    for (name, attr_type) in attribute_types {
        let location = SchemaValidationIssueLocation::Attribute(name.clone().into());
        validate_type_definition(
            attr_type,
            &defs,
            location.clone(),
            Some(false),
            &mut visited_definitions,
            &mut issues,
        );
        validate_identified_scalar_kind_consistency(
            attr_type,
            location,
            &mut identified_kinds,
            &mut issues,
        );
    }
    issues
}

/// Whether a provider configuration entry contains public or protected material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSecrecy {
    Public,
    Secret(SecretRequirement),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRequirement {
    Required,
    Optional,
}

/// A type and its secrecy are one declaration throughout schema compilation.
#[derive(Debug, Clone)]
pub struct ConfigAttribute<R: PatternForm = Draft> {
    attr_type: PatternAttributeType<R>,
    secrecy: ConfigSecrecy,
}

pub struct ConfigAttributeParts<'a, R: PatternForm> {
    pub attr_type: &'a PatternAttributeType<R>,
    pub secrecy: ConfigSecrecy,
}

impl<R: PatternForm> ConfigAttribute<R> {
    pub fn attr_type(&self) -> &PatternAttributeType<R> {
        &self.attr_type
    }
    pub fn secrecy(&self) -> ConfigSecrecy {
        self.secrecy
    }
    pub fn parts(&self) -> ConfigAttributeParts<'_, R> {
        ConfigAttributeParts {
            attr_type: &self.attr_type,
            secrecy: self.secrecy,
        }
    }
}
impl<R: PatternForm> std::ops::Deref for ConfigAttribute<R> {
    type Target = PatternAttributeType<R>;
    fn deref(&self) -> &Self::Target {
        &self.attr_type
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConfigSchemaBuilder {
    attributes: BTreeMap<String, ConfigAttribute>,
}
impl ConfigSchemaBuilder {
    pub fn attribute(mut self, name: impl Into<String>, attr_type: AttributeType) -> Self {
        self.attributes.insert(
            name.into(),
            ConfigAttribute {
                attr_type,
                secrecy: ConfigSecrecy::Public,
            },
        );
        self
    }
    pub fn secret_attribute(
        mut self,
        name: impl Into<String>,
        attr_type: AttributeType,
        requirement: SecretRequirement,
    ) -> Self {
        self.attributes.insert(
            name.into(),
            ConfigAttribute {
                attr_type,
                secrecy: ConfigSecrecy::Secret(requirement),
            },
        );
        self
    }
    pub fn build(self) -> Result<ValidatedConfigSchema, ConfigSchemaValidationError> {
        ValidatedConfigSchema::validate_attributes(self.attributes)
    }
}

/// Provider-config attribute types that have passed the shared graph validator.
#[derive(Debug, Clone, Default)]
pub struct ValidatedConfigSchema {
    attribute_types: BTreeMap<String, ConfigAttribute<Compiled>>,
}

#[cfg(test)]
mod config_secrecy_tests {
    use super::*;

    #[test]
    fn secret_config_schema_rejects_non_string_types() {
        for requirement in [SecretRequirement::Required, SecretRequirement::Optional] {
            let error = ValidatedConfigSchema::builder()
                .secret_attribute("port", AttributeType::int(), requirement)
                .build()
                .expect_err("env-backed secret attributes must be String");
            assert_eq!(
                error.issues().collect::<Vec<_>>(),
                vec![(
                    "port",
                    "secret configuration attributes must have type String"
                )]
            );
            let typed = error.secret_type_errors().collect::<Vec<_>>();
            assert_eq!(typed.len(), 1);
            assert_eq!(typed[0].0.attribute_path(), Some("port"));
            assert_eq!(*typed[0].1, SecretConfigAttributeTypeError);
        }
    }

    #[test]
    fn protocol_decode_rejects_non_string_secret_config() {
        use carina_provider_protocol::types as protocol;
        let wire = BTreeMap::from([(
            "port".into(),
            protocol::ConfigAttribute {
                attr_type: crate::protocol_convert::attribute_type_to_protocol(
                    &AttributeType::int()
                        .compile_patterns(
                            SchemaValidationIssueLocation::Attribute("port".into()),
                            &mut vec![],
                        )
                        .unwrap(),
                )
                .unwrap(),
                secrecy: protocol::ConfigSecrecy::Secret(protocol::SecretRequirement::Required),
            },
        )]);
        let error = crate::protocol_convert::protocol_to_config_schema(wire)
            .expect_err("protocol config admission must reject a non-String secret");
        let source = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<ConfigSchemaValidationError>()
            .expect("typed config schema error");
        assert_eq!(
            source.issues().collect::<Vec<_>>(),
            vec![(
                "port",
                "secret configuration attributes must have type String"
            )]
        );
        let typed = source.secret_type_errors().collect::<Vec<_>>();
        assert_eq!(typed.len(), 1);
        assert_eq!(typed[0].0.attribute_path(), Some("port"));
        assert_eq!(*typed[0].1, SecretConfigAttributeTypeError);
    }

    #[test]
    fn public_config_authoring_remains_public() {
        let schema = ValidatedConfigSchema::validate(BTreeMap::from([(
            "region".into(),
            AttributeType::string(),
        )]))
        .unwrap();
        assert_eq!(schema.parts()["region"].secrecy(), ConfigSecrecy::Public);
    }

    #[test]
    fn config_secrecy_survives_compilation_and_witness_walks() {
        let config = ValidatedConfigSchema::builder()
            .attribute("region", AttributeType::string())
            .secret_attribute(
                "api_token",
                AttributeType::string(),
                SecretRequirement::Required,
            )
            .secret_attribute(
                "opt_token",
                AttributeType::string(),
                SecretRequirement::Optional,
            )
            .build()
            .unwrap();
        let witness =
            ValidatedProviderSchemaWitness::new(vec![], config, Default::default(), vec![])
                .unwrap();
        let wire = crate::protocol_convert::config_schema_to_protocol(witness.config()).unwrap();
        let round_trip = crate::protocol_convert::protocol_to_config_schema(wire).unwrap();
        for (name, secrecy) in [
            ("region", ConfigSecrecy::Public),
            (
                "api_token",
                ConfigSecrecy::Secret(SecretRequirement::Required),
            ),
            (
                "opt_token",
                ConfigSecrecy::Secret(SecretRequirement::Optional),
            ),
        ] {
            assert_eq!(round_trip.parts()[name].secrecy(), secrecy);
            assert!(round_trip.effective_type(name).is_some());
            assert!(round_trip.rootless_type(name).is_some());
        }
    }

    #[test]
    fn secret_requirement_does_not_require_public_attributes() {
        let schema = ValidatedConfigSchema::builder()
            .attribute("region", AttributeType::string())
            .secret_attribute(
                "opt_token",
                AttributeType::string(),
                SecretRequirement::Optional,
            )
            .build()
            .unwrap();
        assert_eq!(schema.parts()["region"].secrecy(), ConfigSecrecy::Public);
        assert_eq!(
            schema.parts()["opt_token"].secrecy(),
            ConfigSecrecy::Secret(SecretRequirement::Optional)
        );
    }
}

impl ValidatedConfigSchema {
    /// Admit provider-facing drafts, including an unannotated empty map.
    pub fn validate(
        attribute_types: BTreeMap<String, AttributeType>,
    ) -> Result<Self, ConfigSchemaValidationError> {
        Self::validate_attributes(
            attribute_types
                .into_iter()
                .map(|(name, attr_type)| {
                    (
                        name,
                        ConfigAttribute {
                            attr_type,
                            secrecy: ConfigSecrecy::Public,
                        },
                    )
                })
                .collect(),
        )
    }

    pub fn builder() -> ConfigSchemaBuilder {
        ConfigSchemaBuilder::default()
    }

    fn validate_attributes(
        attributes: BTreeMap<String, ConfigAttribute>,
    ) -> Result<Self, ConfigSchemaValidationError> {
        let types = attributes
            .iter()
            .map(|(name, attr)| (name.clone(), attr.attr_type.clone()))
            .collect();
        let mut issues = config_definition_issues(&types);
        for (name, attribute) in &attributes {
            if matches!(attribute.secrecy, ConfigSecrecy::Secret(_))
                && !matches!(attribute.attr_type.raw_shape(), RawShape::String { .. })
            {
                issues.push(SchemaDefinitionIssue {
                    input_rule_error: None,
                    pattern_error: None,
                    location: SchemaValidationIssueLocation::Attribute(name.clone().into()),
                    path: name.clone().into(),
                    message: SchemaDefinitionMessage::SecretConfigAttributeType(
                        SecretConfigAttributeTypeError,
                    ),
                });
            }
        }
        let attribute_types = compile_schema::compile_all(attributes, |(name, attribute)| {
            let ConfigAttribute { attr_type, secrecy } = attribute;
            attr_type
                .compile_patterns(
                    SchemaValidationIssueLocation::Attribute(name.clone().into()),
                    &mut issues,
                )
                .map(|attr_type| (name, ConfigAttribute { attr_type, secrecy }))
        });
        Self::finish_validation(attribute_types, issues)
    }

    fn finish_validation(
        attribute_types: Option<BTreeMap<String, ConfigAttribute<Compiled>>>,
        mut issues: Vec<SchemaDefinitionIssue>,
    ) -> Result<Self, ConfigSchemaValidationError> {
        normalize_issues(&mut issues);
        match attribute_types {
            Some(attribute_types) if issues.is_empty() => Ok(Self { attribute_types }),
            _ => Err(ConfigSchemaValidationError { issues }),
        }
    }

    pub fn parts(&self) -> &BTreeMap<String, ConfigAttribute<Compiled>> {
        &self.attribute_types
    }

    /// Start an ancestry-carrying traversal at one provider-config type.
    /// Config roots have no input mode, so their first fields have no
    /// provider-populated ancestor.
    pub fn effective_type(&self, name: &str) -> Option<EffectiveType<'_>> {
        self.attribute_types
            .get(name)
            .map(|attr_type| EffectiveType {
                attr_type,
                defs: empty_defs_for_schema_walks(),
                path: vec![name.to_string()],
                field_ancestry: FieldAncestry::WRITABLE,
            })
    }

    /// Own one validated, genuinely pathless config type for APIs that need a
    /// standalone value validator/canonicalizer.
    ///
    /// There is deliberately no constructor that accepts an arbitrary
    /// [`PatternAttributeType<Compiled>`]: a type cloned from an [`EffectiveType`] must not be
    /// re-rooted and lose its resource-path ancestry.
    pub fn rootless_type(&self, name: &str) -> Option<RootlessType> {
        self.attribute_types
            .get(name)
            .map(|attribute| RootlessType::from_validated_config_type(attribute.attr_type.clone()))
    }

    pub fn effective_field_at_path(&self, path: &[String]) -> Option<EffectiveField<'_>> {
        let (root, rest) = path.split_first()?;
        let mut current = self.effective_type(root)?;
        let mut resolved = None;
        for segment in rest {
            let mut budget = ShapeWalkBudget::new(64);
            let field = current.find_field_with_budget(segment, &mut budget)?;
            current = field.value_type();
            resolved = Some(field);
        }
        resolved
    }
}

/// Provider-wide reference-form declarations keyed by semantic type identity.
pub type ReferenceForms = BTreeMap<TypeIdentity, ReferenceForm>;

/// The declaration shape attached to an identified provider type.
///
/// This is distinct from [`RefinedScalarKind`]: an enum with a String base is
/// transported through the String scalar bridge, but it is not a refined
/// String and therefore cannot declare a reference form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IdentifiedDeclarationKind {
    String,
    Int,
    Float,
    Reference,
    Enum,
}

impl fmt::Display for IdentifiedDeclarationKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::String => "refined String",
            Self::Int => "refined Int",
            Self::Float => "refined Float",
            Self::Reference => "Reference",
            Self::Enum => "Enum",
        })
    }
}

/// Failure to build one provider's aggregate schema witness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSchemaValidationError {
    FunctionDeclaration {
        message: String,
    },
    FunctionReturnType {
        function: String,
        declared_type: String,
    },
    BuiltinTypeCollision {
        identity: TypeIdentity,
    },
    MissingScalarKind {
        identity: TypeIdentity,
    },
    ConflictingIdentityDeclarations {
        identity: TypeIdentity,
    },
    ConflictingScalarKinds {
        identity: TypeIdentity,
        first_kind: RefinedScalarKind,
        second_kind: RefinedScalarKind,
    },
    DanglingReferenceForm {
        identity: TypeIdentity,
    },
    NonStringReferenceForm {
        identity: TypeIdentity,
        declaration: IdentifiedDeclarationKind,
    },
    DanglingAssignabilityEndpoint {
        identity: TypeIdentity,
    },
    EnumAssignabilityEndpoint {
        identity: TypeIdentity,
    },
    ReferenceAssignabilityEndpoint {
        identity: TypeIdentity,
    },
    BuiltinAssignabilityEndpoint {
        identity: TypeIdentity,
    },
    AssignabilityScalarKindMismatch {
        source: Box<TypeIdentity>,
        sink: Box<TypeIdentity>,
        source_kind: RefinedScalarKind,
        sink_kind: RefinedScalarKind,
    },
    SelfAssignabilityEdge {
        identity: TypeIdentity,
    },
    DuplicateAssignabilityEdge {
        source: Box<TypeIdentity>,
        sink: Box<TypeIdentity>,
    },
    AssignabilityCycle {
        cycle: Vec<TypeIdentity>,
    },
}

impl fmt::Display for ProviderSchemaValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FunctionDeclaration { message } => formatter.write_str(message),
            Self::FunctionReturnType {
                function,
                declared_type,
            } => write!(
                formatter,
                "function {} must declare a String secret return type, got {}",
                DiagnosticText::new(function),
                DiagnosticText::new(declared_type),
            ),
            Self::BuiltinTypeCollision { identity } => write!(
                formatter,
                "custom type `{identity}` conflicts with the built-in declaration; use the core types constructor (including its scalar kind and validator) or choose a different identity",
                identity = DiagnosticText::new(identity.to_string())
            ),
            Self::ConflictingIdentityDeclarations { identity } => write!(
                formatter,
                "custom type `{identity}` has conflicting identity-layer constraints",
                identity = DiagnosticText::new(identity.to_string())
            ),
            Self::MissingScalarKind { identity } => {
                write!(
                    formatter,
                    "custom type `{identity}` has no scalar bridge kind",
                    identity = DiagnosticText::new(identity.to_string())
                )
            }
            Self::ConflictingScalarKinds {
                identity,
                first_kind,
                second_kind,
            } => write!(
                formatter,
                "custom type `{identity}` is bound to both {first_kind} and {second_kind} within one provider",
                identity = DiagnosticText::new(identity.to_string())
            ),
            Self::DanglingReferenceForm { identity } => write!(
                formatter,
                "reference form identity `{identity}` is not declared by this provider",
                identity = DiagnosticText::new(identity.to_string())
            ),
            Self::NonStringReferenceForm {
                identity,
                declaration,
            } => write!(
                formatter,
                "reference form identity `{identity}` is declared as {declaration}, not refined String",
                identity = DiagnosticText::new(identity.to_string())
            ),
            Self::DanglingAssignabilityEndpoint { identity } => write!(
                formatter,
                "assignability endpoint `{}` is not declared by this provider",
                DiagnosticText::new(identity.to_string())
            ),
            Self::EnumAssignabilityEndpoint { identity } => write!(
                formatter,
                "assignability endpoint `{}` is an Enum; only provider-defined scalar String, Int, or Float identities are supported",
                DiagnosticText::new(identity.to_string())
            ),
            Self::ReferenceAssignabilityEndpoint { identity } => write!(
                formatter,
                "assignability endpoint `{}` is a Reference; only provider-defined scalar String, Int, or Float identities are supported",
                DiagnosticText::new(identity.to_string())
            ),
            Self::BuiltinAssignabilityEndpoint { identity } => write!(
                formatter,
                "assignability endpoint `{}` is a core built-in identity; only provider-defined scalar String, Int, or Float identities are supported",
                DiagnosticText::new(identity.to_string())
            ),
            Self::AssignabilityScalarKindMismatch {
                source,
                sink,
                source_kind,
                sink_kind,
            } => write!(
                formatter,
                "assignability edge `{} -> {}` has different scalar kinds: {source_kind} and {sink_kind}",
                DiagnosticText::new(source.to_string()),
                DiagnosticText::new(sink.to_string())
            ),
            Self::SelfAssignabilityEdge { identity } => write!(
                formatter,
                "assignability edge for `{}` points to itself",
                DiagnosticText::new(identity.to_string())
            ),
            Self::DuplicateAssignabilityEdge { source, sink } => write!(
                formatter,
                "duplicate assignability edge `{} -> {}`",
                DiagnosticText::new(source.to_string()),
                DiagnosticText::new(sink.to_string())
            ),
            Self::AssignabilityCycle { cycle } => write!(
                formatter,
                "assignability cycle: {}",
                DiagnosticText::new(
                    cycle
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" -> ")
                )
            ),
        }
    }
}

impl std::error::Error for ProviderSchemaValidationError {}

mod functions;
pub use functions::{
    FunctionDeclaration, FunctionDeclarationParts, FunctionParameter, FunctionParameterParts,
    ProviderNameKind,
};

/// Resource schemas, config, reference forms, and assignability edges admitted together.
///
/// The fields are private so no consumer can pair a provider's resource
/// schemas with a separately sourced config or reference-form table.
#[derive(Debug, Clone)]
pub struct ValidatedProviderSchemaWitness {
    functions: Vec<FunctionDeclaration<Compiled>>,
    resources: Vec<ValidatedResourceSchema>,
    config: ValidatedConfigSchema,
    reference_forms: ReferenceForms,
    assignability_edges: Vec<AssignabilityEdge>,
    assignability_closure: AssignabilityClosure,
}

/// Exhaustive borrowed projection used at the protocol boundary.
pub(crate) struct ProviderSchemaWitnessParts<'a> {
    pub functions: &'a [FunctionDeclaration<Compiled>],
    pub resources: &'a [ValidatedResourceSchema],
    pub config: &'a ValidatedConfigSchema,
    pub reference_forms: &'a ReferenceForms,
    pub assignability_edges: &'a [AssignabilityEdge],
    pub assignability_closure: &'a AssignabilityClosure,
}

impl ValidatedProviderSchemaWitness {
    /// Admit provider schemas and validate their explicit assignability edges.
    /// Pass an explicit empty collection when the provider declares no edges.
    pub fn new(
        resources: Vec<ValidatedResourceSchema>,
        config: ValidatedConfigSchema,
        reference_forms: ReferenceForms,
        assignability_edges: Vec<AssignabilityEdge>,
    ) -> Result<Self, ProviderSchemaValidationError> {
        Self::new_with_functions(
            resources,
            config,
            reference_forms,
            assignability_edges,
            Vec::new(),
        )
    }

    pub fn new_with_functions(
        resources: Vec<ValidatedResourceSchema>,
        config: ValidatedConfigSchema,
        reference_forms: ReferenceForms,
        assignability_edges: Vec<AssignabilityEdge>,
        functions: Vec<FunctionDeclaration>,
    ) -> Result<Self, ProviderSchemaValidationError> {
        let functions = functions::admit_functions(functions, &resources)?;
        let mut declarations = identified_declarations_from_witnesses(&resources, &config);
        for function in &functions {
            for attr_type in function
                .params
                .iter()
                .map(|parameter| &parameter.attr_type)
                .chain(std::iter::once(&function.returns))
            {
                visit_identified_declarations(attr_type, (), &mut |declaration, ()| {
                    declarations.push(declaration)
                });
            }
        }
        let mut identity_layers =
            BTreeMap::<TypeIdentity, IdentityDefinitionAgreement<'_, ()>>::new();
        let mut scalar_kinds = BTreeMap::<TypeIdentity, RefinedScalarKind>::new();
        let mut declaration_kinds =
            BTreeMap::<TypeIdentity, std::collections::BTreeSet<IdentifiedDeclarationKind>>::new();
        let edge_endpoints: std::collections::BTreeSet<_> = assignability_edges
            .iter()
            .flat_map(|edge| {
                let (source, sink) = edge.parts();
                [source, sink]
            })
            .collect();
        for identity in &edge_endpoints {
            if builtin_type_registry().contains_key(*identity) {
                return Err(
                    ProviderSchemaValidationError::BuiltinAssignabilityEndpoint {
                        identity: (*identity).clone(),
                    },
                );
            }
        }

        for declaration in declarations {
            if let Some(builtin) = builtin_identified_declarations().get(declaration.identity())
                && !same_builtin_declaration(&declaration, builtin)
            {
                return Err(ProviderSchemaValidationError::BuiltinTypeCollision {
                    identity: declaration.identity().clone(),
                });
            }
            let identity = declaration.identity();
            let kind = declaration.kind();
            if edge_endpoints.contains(identity) {
                match kind {
                    IdentifiedDeclarationKind::Enum => {
                        return Err(ProviderSchemaValidationError::EnumAssignabilityEndpoint {
                            identity: identity.clone(),
                        });
                    }
                    IdentifiedDeclarationKind::Reference => {
                        return Err(
                            ProviderSchemaValidationError::ReferenceAssignabilityEndpoint {
                                identity: identity.clone(),
                            },
                        );
                    }
                    IdentifiedDeclarationKind::String
                    | IdentifiedDeclarationKind::Int
                    | IdentifiedDeclarationKind::Float => {}
                }
            }
            let scalar_kind = declaration.scalar_kind().ok_or_else(|| {
                ProviderSchemaValidationError::MissingScalarKind {
                    identity: identity.clone(),
                }
            })?;
            if let Some(first_kind) = scalar_kinds.get(identity)
                && *first_kind != scalar_kind
            {
                return Err(ProviderSchemaValidationError::ConflictingScalarKinds {
                    identity: identity.clone(),
                    first_kind: *first_kind,
                    second_kind: scalar_kind,
                });
            }
            if identity_layers
                .entry(identity.clone())
                .or_insert_with(IdentityDefinitionAgreement::new)
                .check(declaration.definition(), ())
                .is_err()
            {
                return Err(
                    ProviderSchemaValidationError::ConflictingIdentityDeclarations {
                        identity: identity.clone(),
                    },
                );
            }
            scalar_kinds.entry(identity.clone()).or_insert(scalar_kind);
            declaration_kinds
                .entry(identity.clone())
                .or_default()
                .insert(kind);
        }

        for identity in reference_forms.keys() {
            let Some(kinds) = declaration_kinds.get(identity) else {
                return Err(ProviderSchemaValidationError::DanglingReferenceForm {
                    identity: identity.clone(),
                });
            };
            if let Some(declaration) = kinds.iter().copied().find(|kind| {
                !matches!(
                    kind,
                    IdentifiedDeclarationKind::String | IdentifiedDeclarationKind::Reference
                )
            }) {
                return Err(ProviderSchemaValidationError::NonStringReferenceForm {
                    identity: identity.clone(),
                    declaration,
                });
            }
        }

        let assignability_closure =
            AssignabilityClosure::validate(&assignability_edges, &scalar_kinds)?;
        Ok(Self {
            functions,
            resources,
            config,
            reference_forms,
            assignability_edges,
            assignability_closure,
        })
    }

    pub fn functions(&self) -> &[FunctionDeclaration<Compiled>] {
        &self.functions
    }

    pub fn resources(&self) -> &[ValidatedResourceSchema] {
        &self.resources
    }

    pub fn config(&self) -> &ValidatedConfigSchema {
        &self.config
    }

    pub fn reference_forms(&self) -> &ReferenceForms {
        &self.reference_forms
    }

    pub fn assignability_edges(&self) -> &[AssignabilityEdge] {
        &self.assignability_edges
    }

    pub(crate) fn assignability_closure(&self) -> &AssignabilityClosure {
        &self.assignability_closure
    }

    pub(crate) fn parts(&self) -> ProviderSchemaWitnessParts<'_> {
        let Self {
            functions,
            resources,
            config,
            reference_forms,
            assignability_edges,
            assignability_closure,
        } = self;
        ProviderSchemaWitnessParts {
            functions,
            resources,
            config,
            reference_forms,
            assignability_edges,
            assignability_closure,
        }
    }

    pub(crate) fn identified_declarations(&self) -> Vec<IdentifiedDeclaration<'_>> {
        let mut declarations =
            identified_declarations_from_witnesses(&self.resources, &self.config);
        for function in &self.functions {
            for attr_type in function
                .params
                .iter()
                .map(|parameter| &parameter.attr_type)
                .chain(std::iter::once(&function.returns))
            {
                visit_identified_declarations(attr_type, (), &mut |declaration, ()| {
                    declarations.push(declaration)
                });
            }
        }
        declarations
    }
}

/// Enumerate identified declarations in stable schema-defined order.
///
/// Resource schemas retain caller slice order. Roots and named definitions use
/// their canonical `BTreeMap` order, nested shapes retain declaration order,
/// and provider-config roots come last. Provider dispatch and aggregate
/// admission share this traversal rather than reconstructing identity tables.
pub(crate) fn identified_declarations_from_witnesses<'a>(
    resources: &'a [ValidatedResourceSchema],
    config: &'a ValidatedConfigSchema,
) -> Vec<IdentifiedDeclaration<'a>> {
    let mut declarations = Vec::new();
    let mut collect = |declaration, ()| declarations.push(declaration);
    for schema in resources {
        for attribute in schema.effective_attributes() {
            visit_identified_declarations(attribute.field_type(), (), &mut collect);
        }
        for definition in schema.parts().defs.values() {
            visit_identified_declarations(definition, (), &mut collect);
        }
    }
    for attribute_type in config.parts().values() {
        visit_identified_declarations(attribute_type, (), &mut collect);
    }
    declarations
}

fn normalize_issues(issues: &mut Vec<SchemaDefinitionIssue>) {
    issues.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.message.as_str().cmp(right.message.as_str()))
    });
    issues.dedup();
}

fn push_schema_issue(
    issues: &mut Vec<SchemaDefinitionIssue>,
    location: &SchemaValidationIssueLocation,
    message: impl Into<String>,
) {
    issues.push(SchemaDefinitionIssue {
        input_rule_error: None,
        pattern_error: None,
        path: location.raw_path().into(),
        location: location.clone(),
        message: DiagnosticText::new(message).into(),
    });
}

/// Retain the first scalar definition even if an enum appeared before it.
/// Context records the diagnostic origin without affecting agreement.
struct IdentityDefinitionAgreement<'a, C> {
    first: Option<(ScalarIdentityParts<'a>, C)>,
}

impl<'a, C> IdentityDefinitionAgreement<'a, C> {
    fn new() -> Self {
        Self { first: None }
    }

    fn check<R: PatternForm>(
        &mut self,
        definition: &IdentityDefinition<'a, R>,
        context: C,
    ) -> Result<(), &C> {
        let parts = match definition {
            IdentityDefinition::Scalar(parts) => *parts,
            IdentityDefinition::Reference(parts) => ScalarIdentityParts::String(*parts),
            // Enum definitions and canonical spellings agree through provider
            // enum resolution. An enum must not mask later scalar definitions.
            IdentityDefinition::Enum {
                base: _,
                values: _,
                dsl_aliases: _,
                to_dsl: _,
            } => return Ok(()),
        };
        match self.first {
            Some((first, ref first_context)) => {
                if first.agrees_with(parts) {
                    Ok(())
                } else {
                    Err(first_context)
                }
            }
            None => {
                self.first = Some((parts, context));
                Ok(())
            }
        }
    }
}

fn validate_identified_scalar_kind_consistency<'a>(
    attribute_type: &'a PatternAttributeType<Draft>,
    location: SchemaValidationIssueLocation,
    seen: &mut HashMap<
        TypeIdentity,
        (
            RefinedScalarKind,
            IdentityDefinitionAgreement<'a, SchemaValidationIssueLocation>,
            SchemaValidationIssueLocation,
        ),
    >,
    issues: &mut Vec<SchemaDefinitionIssue>,
) {
    visit_identified_declarations(attribute_type, location, &mut |declaration, location| {
        let identity = declaration.identity();
        let scalar_kind = declaration.scalar_kind();
        if scalar_kind.is_none() {
            push_schema_issue(
                issues,
                &location,
                format!("custom type `{identity}` must have a scalar base"),
            );
        }
        if let IdentityDefinition::Enum {
            base,
            values,
            dsl_aliases,
            to_dsl,
        } = declaration.definition()
        {
            match values {
                Some(_values) => {
                    if to_dsl.is_some() {
                        push_schema_issue(
                            issues,
                            &location,
                            format!(
                                "closed enum `{identity}` has a DSL transform that protocol v{} cannot represent",
                                carina_provider_protocol::PROTOCOL_VERSION
                            ),
                        );
                    }
                    if !matches!(
                        base.raw_shape(),
                        RawShape::String {
                            identity_layer: StringIdentityParts {
                                identity: None,
                                pattern: None,
                                length: None,
                                validate: None,
                                to_dsl: None,
                            },
                            member_layer: StringMemberParts {
                                pattern: None,
                                length: None
                            }
                        }
                    ) {
                        push_schema_issue(
                            issues,
                            &location,
                            format!(
                                "closed enum `{identity}` has base metadata that protocol v{} cannot represent",
                                carina_provider_protocol::PROTOCOL_VERSION
                            ),
                        );
                    }
                }
                None => {
                    if !dsl_aliases.is_empty() {
                        push_schema_issue(
                            issues,
                            &location,
                            format!(
                                "open enum `{identity}` has DSL aliases that protocol v{} cannot represent",
                                carina_provider_protocol::PROTOCOL_VERSION
                            ),
                        );
                    }
                    if identity.dotted_prefix().is_none() {
                        push_schema_issue(
                            issues,
                            &location,
                            format!(
                                "open enum `{identity}` has no namespace for protocol v{}",
                                carina_provider_protocol::PROTOCOL_VERSION
                            ),
                        );
                    }
                }
            }
        }
        let Some(kind) = scalar_kind else {
            return;
        };
        let (first_kind, agreement, first_location) = seen
            .entry(identity.clone())
            .or_insert_with(|| (kind, IdentityDefinitionAgreement::new(), location.clone()));
        if *first_kind != kind {
            push_schema_issue(
                issues,
                &location,
                format!(
                    "custom type `{identity}` is bound to both {first_kind} at {first_location} and {kind}"
                ),
            );
        } else if let Err(first_location) =
            agreement.check(declaration.definition(), location.clone())
        {
            push_schema_issue(
                issues,
                &location,
                format!(
                    "custom type `{identity}` has conflicting identity-layer constraints at {first_location} and {location}"
                ),
            );
        }
    });
}

/// Classify a scalar leaf independently of the caller's unloaded-type error policy.
pub(crate) fn scalar_kind_for_identified_leaf<R: PatternForm>(
    shape: RawShape<'_, R>,
) -> Option<RefinedScalarKind> {
    match shape {
        RawShape::UnloadedSchemaType(_) => None,
        RawShape::Reference {
            identity: _identity,
            pattern: _pattern,
            length: _length,
        } => Some(RefinedScalarKind::String),
        RawShape::String {
            identity_layer:
                StringIdentityParts {
                    identity: Some(_), ..
                },
            ..
        } => Some(RefinedScalarKind::String),
        RawShape::Int {
            identity_layer: IntIdentityParts {
                identity: Some(_), ..
            },
            ..
        } => Some(RefinedScalarKind::Int),
        RawShape::Float {
            identity: Some(_), ..
        } => Some(RefinedScalarKind::Float),
        RawShape::Enum {
            identity: _,
            base,
            values: _,
            dsl_aliases: _,
            validate: _,
            to_dsl: _,
        } => scalar_kind_for_schema_base(base),
        RawShape::String {
            identity_layer: StringIdentityParts { identity: None, .. },
            ..
        }
        | RawShape::Int {
            identity_layer: IntIdentityParts { identity: None, .. },
            ..
        }
        | RawShape::Float { identity: None, .. }
        | RawShape::Bool
        | RawShape::Duration
        | RawShape::List { .. }
        | RawShape::Map { .. }
        | RawShape::Struct { .. }
        | RawShape::Union(_)
        | RawShape::Ref(_) => None,
    }
}

pub(crate) fn scalar_kind_for_schema_base<R: PatternForm>(
    attribute_type: &PatternAttributeType<R>,
) -> Option<RefinedScalarKind> {
    match attribute_type.raw_shape() {
        RawShape::UnloadedSchemaType(_) => None,
        RawShape::Reference { .. } | RawShape::String { .. } => Some(RefinedScalarKind::String),
        RawShape::Int { .. } => Some(RefinedScalarKind::Int),
        RawShape::Float { .. } => Some(RefinedScalarKind::Float),
        RawShape::Enum { base, .. } => scalar_kind_for_schema_base(base),
        RawShape::Bool
        | RawShape::Duration
        | RawShape::List { .. }
        | RawShape::Map { .. }
        | RawShape::Struct { .. }
        | RawShape::Union(_)
        | RawShape::Ref(_) => None,
    }
}

fn validate_attribute_mode(
    attribute: &PatternAttributeSchema<Draft>,
    location: &SchemaValidationIssueLocation,
    issues: &mut Vec<SchemaDefinitionIssue>,
) {
    if attribute.identity_mode.is_identity() && !attribute.create_only {
        push_schema_issue(issues, location, "identity requires create-only");
    }
    if attribute.identity_mode == IdentityMode::WhenPresent
        && attribute.input_mode == InputMode::Required
    {
        push_schema_issue(
            issues,
            location,
            "when-present identity requires optional input",
        );
    }

    match attribute.input_mode {
        InputMode::Optional => {
            if attribute.deferred_populate {
                push_schema_issue(
                    issues,
                    location,
                    "optional user input cannot be deferred-populate",
                );
            }
        }
        InputMode::Required => {
            if attribute.default.is_some() {
                push_schema_issue(
                    issues,
                    location,
                    "required user input cannot have a default",
                );
            }
            if attribute.removable.is_some() {
                push_schema_issue(
                    issues,
                    location,
                    "required user input cannot override removability",
                );
            }
            if attribute.deferred_populate {
                push_schema_issue(
                    issues,
                    location,
                    "required user input cannot be deferred-populate",
                );
            }
        }
        InputMode::ProviderPopulated => {
            if attribute.default.is_some() {
                push_schema_issue(
                    issues,
                    location,
                    "provider-populated output cannot have a default",
                );
            }
            if attribute.write_only {
                push_schema_issue(
                    issues,
                    location,
                    "provider-populated output cannot be write-only",
                );
            }
            if attribute.create_only {
                push_schema_issue(
                    issues,
                    location,
                    "provider-populated output cannot be create-only",
                );
            }
            if attribute.identity_mode.is_identity() {
                push_schema_issue(
                    issues,
                    location,
                    "provider-populated output cannot be an identity attribute",
                );
            }
            if attribute.removable.is_some() {
                push_schema_issue(
                    issues,
                    location,
                    "provider-populated output cannot override removability",
                );
            }
            if attribute.block_name.is_some() {
                push_schema_issue(
                    issues,
                    location,
                    "provider-populated output cannot have a block name",
                );
            }
            if attribute.completions.is_some() {
                push_schema_issue(
                    issues,
                    location,
                    "provider-populated output cannot have completions",
                );
            }
        }
    }
}

fn validate_struct_field_mode(
    field: &PatternStructField<Draft>,
    location: &SchemaValidationIssueLocation,
    provider_populated_ancestor: Option<bool>,
    issues: &mut Vec<SchemaDefinitionIssue>,
) {
    if field.identity_mode.is_identity() && !field.create_only {
        push_schema_issue(issues, location, "identity requires create-only");
    }
    if field.identity_mode == IdentityMode::WhenPresent
        && field.declared_input_mode == InputMode::Required
    {
        push_schema_issue(
            issues,
            location,
            "when-present identity requires optional input",
        );
    }

    if provider_populated_ancestor == Some(true) && field.write_only {
        push_schema_issue(
            issues,
            location,
            "write-only field appears below a provider-populated ancestor",
        );
    }
    if field.declared_input_mode.is_provider_populated() {
        if field.write_only {
            push_schema_issue(
                issues,
                location,
                "provider-populated field cannot be write-only",
            );
        }
        if provider_populated_ancestor == Some(false) && field.block_name.is_some() {
            push_schema_issue(
                issues,
                location,
                "provider-populated field cannot have a block name",
            );
        }
    }

    if let Some(provider_populated_ancestor) = provider_populated_ancestor {
        let effectively_provider_populated =
            provider_populated_ancestor || field.declared_input_mode.is_provider_populated();
        if effectively_provider_populated && field.create_only {
            push_schema_issue(
                issues,
                location,
                "create-only field appears below a provider-populated ancestor",
            );
        }
        if effectively_provider_populated && field.identity_mode.is_identity() {
            push_schema_issue(
                issues,
                location,
                "identity field appears below a provider-populated ancestor",
            );
        }
        if field.deferred_populate && !effectively_provider_populated {
            push_schema_issue(
                issues,
                location,
                "user-input field cannot be deferred-populate",
            );
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FieldGroupMemberAdmission {
    input_mode: InputMode,
    has_default: bool,
}

/// Validate every declaration-level invariant for sibling-field groups.
///
/// Resource attributes and Struct fields adapt their metadata into the same
/// small record so unknown/provider/required/default checks and duplicate
/// canonicalization cannot drift between the two schema levels.
fn validate_field_group_admission(
    groups: &[FieldGroup],
    member_kind: &str,
    group_location: impl Fn(usize) -> SchemaValidationIssueLocation,
    member: impl Fn(&str) -> Option<FieldGroupMemberAdmission>,
    issues: &mut Vec<SchemaDefinitionIssue>,
) {
    let mut seen = HashMap::<(FieldGroupKind, Vec<String>), usize>::new();

    for (group_index, group) in groups.iter().enumerate() {
        let location = group_location(group_index);
        let fields = group.fields().join(", ");
        let group_name = format!("{} field group [{fields}]", group.kind().description());

        let mut canonical_fields = group.fields().to_vec();
        canonical_fields.sort_unstable();
        let duplicate_key = (group.kind(), canonical_fields.clone());
        if let Some(first_index) = seen.get(&duplicate_key) {
            push_schema_issue(
                issues,
                &location,
                format!(
                    "duplicate {} field group [{}]; matches field group at index {first_index}",
                    group.kind().description(),
                    canonical_fields.join(", ")
                ),
            );
        } else {
            seen.insert(duplicate_key, group_index);
        }

        for name in group.fields() {
            match member(name) {
                None => push_schema_issue(
                    issues,
                    &location,
                    format!("{group_name} names unknown {member_kind} `{name}`"),
                ),
                Some(member) if member.input_mode.is_provider_populated() => push_schema_issue(
                    issues,
                    &location,
                    format!("{group_name} names provider-populated {member_kind} `{name}`"),
                ),
                Some(member) if member.input_mode.is_required() => push_schema_issue(
                    issues,
                    &location,
                    format!("{group_name} names required {member_kind} `{name}`"),
                ),
                Some(member) if member.has_default => push_schema_issue(
                    issues,
                    &location,
                    format!("{group_name} names defaulted {member_kind} `{name}`"),
                ),
                Some(_) => {}
            }
        }
    }
}

fn enum_base_has_member_layer<'a>(
    base: &'a PatternAttributeType<Draft>,
    defs: &'a BTreeMap<String, PatternAttributeType<Draft>>,
    refs: &mut Vec<&'a str>,
) -> bool {
    let Ok(resolved) = resolve_refs_on_path(base, defs, refs) else {
        return false; // The existing definition checks report invalid refs.
    };
    let has_member_layer = match &resolved.attr.kind {
        AttrTypeKind::String {
            identity_layer: _,
            member_layer,
        } => {
            let StringMemberConstraints { pattern, length } = member_layer;
            pattern.is_some() || length.is_some()
        }
        AttrTypeKind::Int {
            identity_layer: _,
            member_layer: IntMemberConstraints { range },
        } => range.is_some(),
        AttrTypeKind::Enum {
            identity: _,
            base,
            values: _,
            dsl_aliases: _,
            validate: _,
            to_dsl: _,
        } => enum_base_has_member_layer(base, defs, refs),
        _ => false,
    };
    refs.truncate(resolved.restore_len);
    has_member_layer
}

fn validate_type_definition(
    attr_type: &PatternAttributeType<Draft>,
    defs: &BTreeMap<String, PatternAttributeType<Draft>>,
    location: SchemaValidationIssueLocation,
    provider_populated_ancestor: Option<bool>,
    visited_definitions: &mut HashSet<(String, Option<bool>)>,
    issues: &mut Vec<SchemaDefinitionIssue>,
) {
    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => push_schema_issue(
            issues,
            &location,
            "provider schema contains a type whose schema is not loaded".to_string(),
        ),
        AttrTypeKind::Ref(name) => {
            let Some(definition) = defs.get(name) else {
                push_schema_issue(
                    issues,
                    &location,
                    format!("schema reference `{name}` is not defined in the enclosing schema"),
                );
                return;
            };
            let path_entry = (name.clone(), provider_populated_ancestor);
            if !visited_definitions.insert(path_entry) {
                return;
            }
            validate_type_definition(
                definition,
                defs,
                location,
                provider_populated_ancestor,
                visited_definitions,
                issues,
            );
        }
        AttrTypeKind::List { element_type, .. } => validate_type_definition(
            element_type,
            defs,
            location.with_suffix("[]"),
            provider_populated_ancestor,
            visited_definitions,
            issues,
        ),
        AttrTypeKind::Map {
            key,
            value,
            constraints: _,
        } => {
            validate_type_definition(
                key,
                defs,
                location.with_suffix(".<key>"),
                provider_populated_ancestor,
                visited_definitions,
                issues,
            );
            validate_type_definition(
                value,
                defs,
                location.with_suffix(".<value>"),
                provider_populated_ancestor,
                visited_definitions,
                issues,
            );
        }
        AttrTypeKind::Struct {
            fields,
            field_groups,
            input_rules,
            ..
        } => {
            input_rules::validate_rule_collection(
                input_rules,
                |name| {
                    fields.field(name).map(|field| {
                        (
                            &field.field_type,
                            provider_populated_ancestor.unwrap_or(false)
                                || field.declared_input_mode.is_provider_populated(),
                        )
                    })
                },
                defs,
                |index| location.with_suffix(format_args!(".input_rules[{index}]")),
                issues,
            );
            let mut names = HashSet::new();
            for field in fields {
                let field_location = location.with_suffix(format_args!(".{}", field.name));
                if !names.insert(field.name.as_str()) {
                    push_schema_issue(
                        issues,
                        &field_location,
                        format!("duplicate struct-field name `{}`", field.name),
                    );
                }
                validate_struct_field_mode(
                    field,
                    &field_location,
                    provider_populated_ancestor,
                    issues,
                );
                if field.identity_mode.is_identity()
                    && identity_leaf_is_scalar_or_enum(&field.field_type, defs, &mut Vec::new())
                        == Some(false)
                {
                    push_schema_issue(
                        issues,
                        &field_location,
                        "identity value must have a scalar or enum type",
                    );
                }
                validate_type_definition(
                    &field.field_type,
                    defs,
                    field_location,
                    provider_populated_ancestor.map(|ancestor| {
                        ancestor || field.declared_input_mode.is_provider_populated()
                    }),
                    visited_definitions,
                    issues,
                );
            }
            validate_field_group_admission(
                field_groups,
                "field",
                |group_index| location.with_suffix(format_args!(".field_groups[{group_index}]")),
                |name| {
                    fields.field(name).map(|field| {
                        FieldGroupMemberAdmission {
                            input_mode: field.declared_input_mode,
                            // StructField has no default in the core or current
                            // protocol grammar. Keeping this explicit makes a
                            // future addition inherit the shared rejection.
                            has_default: false,
                        }
                    })
                },
                issues,
            );
        }
        AttrTypeKind::Union(members) => {
            for (index, member) in members.as_raw_slice().iter().enumerate() {
                validate_type_definition(
                    member,
                    defs,
                    location.with_suffix(format_args!(".<union:{index}>")),
                    provider_populated_ancestor,
                    visited_definitions,
                    issues,
                );
            }
        }
        AttrTypeKind::Enum {
            identity: _,
            base,
            values: _,
            dsl_aliases: _,
            validate: _,
            to_dsl: _,
        } => {
            if enum_base_has_member_layer(base, defs, &mut Vec::new()) {
                let location = location.with_suffix(".<base>");
                issues.push(SchemaDefinitionIssue {
                    input_rule_error: None,
                    pattern_error: None,
                    path: location.raw_path().into(),
                    location,
                    message: SchemaDefinitionMessage::EnumBaseMemberLayer(EnumBaseMemberLayerError),
                });
            }
        }
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration => {}
    }
}

struct IdentityPathCollection<'a> {
    ref_stack: Vec<String>,
    paths: &'a mut Vec<IdentityPath>,
    issues: &'a mut Vec<SchemaDefinitionIssue>,
}

fn collect_identity_paths_in_type(
    attr_type: &AttributeType,
    defs: &BTreeMap<String, AttributeType>,
    path: &IdentityPath,
    location: SchemaValidationIssueLocation,
    singular: bool,
    collection: &mut IdentityPathCollection<'_>,
) {
    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => {}
        AttrTypeKind::Ref(name) => {
            let Some(definition) = defs.get(name) else {
                return;
            };
            if collection.ref_stack.iter().any(|entry| entry == name) {
                return;
            }
            collection.ref_stack.push(name.clone());
            collect_identity_paths_in_type(definition, defs, path, location, singular, collection);
            collection.ref_stack.pop();
        }
        AttrTypeKind::List { element_type, .. } => collect_identity_paths_in_type(
            element_type,
            defs,
            path,
            location.with_suffix("[]"),
            false,
            collection,
        ),
        AttrTypeKind::Map {
            key,
            value,
            constraints: _,
        } => {
            collect_identity_paths_in_type(
                key,
                defs,
                path,
                location.with_suffix(".<key>"),
                false,
                collection,
            );
            collect_identity_paths_in_type(
                value,
                defs,
                path,
                location.with_suffix(".<value>"),
                false,
                collection,
            );
        }
        AttrTypeKind::Union(members) => {
            for (index, member) in members.as_raw_slice().iter().enumerate() {
                collect_identity_paths_in_type(
                    member,
                    defs,
                    path,
                    location.with_suffix(format_args!(".<union:{index}>")),
                    false,
                    collection,
                );
            }
        }
        AttrTypeKind::Struct { fields, .. } => {
            for field in fields {
                let field_path = path.with_struct_field(field.name.clone());
                let field_location = location.with_suffix(format_args!(".{}", field.name));
                if field.identity_mode.is_identity() {
                    if singular {
                        collection.paths.push(field_path.clone());
                    } else {
                        push_schema_issue(
                            collection.issues,
                            &field_location,
                            "identity cannot be declared inside a list, map, or union element",
                        );
                    }
                }
                collect_identity_paths_in_type(
                    &field.field_type,
                    defs,
                    &field_path,
                    field_location,
                    singular,
                    collection,
                );
            }
        }
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => {}
    }
}

pub(crate) fn identity_leaf_is_scalar_or_enum(
    attr_type: &AttributeType,
    defs: &BTreeMap<String, AttributeType>,
    ref_chain: &mut Vec<String>,
) -> Option<bool> {
    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => None,
        AttrTypeKind::Ref(name) => {
            if ref_chain.contains(name) {
                return None;
            }
            let definition = defs.get(name)?;
            ref_chain.push(name.clone());
            let result = identity_leaf_is_scalar_or_enum(definition, defs, ref_chain);
            ref_chain.pop();
            result
        }
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => Some(true),
        AttrTypeKind::List { .. }
        | AttrTypeKind::Map { .. }
        | AttrTypeKind::Struct { .. }
        | AttrTypeKind::Union(_) => Some(false),
    }
}

fn validate_portable_default(
    value: &Value,
    location: SchemaValidationIssueLocation,
    issues: &mut Vec<SchemaDefinitionIssue>,
) {
    match value {
        Value::Deferred(_) => push_schema_issue(
            issues,
            &location,
            "schema default is not a portable wire value",
        ),
        Value::Concrete(ConcreteValue::List(values)) => {
            for (index, value) in values.iter().enumerate() {
                validate_portable_default(
                    value,
                    location.with_suffix(format_args!("[{index}]")),
                    issues,
                );
            }
        }
        Value::Concrete(ConcreteValue::Map(values)) => {
            for (name, value) in values {
                validate_portable_default(
                    value,
                    location.with_suffix(format_args!(".{name}")),
                    issues,
                );
            }
        }
        Value::Concrete(
            ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Duration(_),
        ) => push_schema_issue(
            issues,
            &location,
            "schema default is not a portable wire value",
        ),
        Value::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::StringList(_),
        ) => {}
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

fn build_validator_from_types(types: &[ValidatorType]) -> Option<ResourceValidator> {
    let mut has_tags_key_value_check = false;
    for validator in types {
        match validator {
            ValidatorType::TagsKeyValueCheck => has_tags_key_value_check = true,
        }
    }
    has_tags_key_value_check.then_some(validate_tags_key_value)
}

fn validate_tags_key_value(attributes: &HashMap<String, Value>) -> Result<(), Vec<TypeError>> {
    if let Some(Value::Concrete(ConcreteValue::Map(map))) = attributes.get("tags") {
        let (mut has_key, mut has_value) = (false, false);
        for key in map.keys() {
            if key.eq_ignore_ascii_case("key") {
                has_key = true;
            } else if key.eq_ignore_ascii_case("value") {
                has_value = true;
            }
            if has_key && has_value {
                return Err(vec![TypeError::ResourceValidationFailed {
                    message: "tags map contains both 'key' and 'value' as keys, which looks like a Key/Value pair list. Use flat map syntax instead: tags = { Name = '...' }".into(),
                    attribute: Some("tags".to_string()),
                }]);
            }
        }
    }
    Ok(())
}

/// Return the top-level attribute keys the schema marks write-only.
///
/// Keeping this selection in the schema layer gives state persistence and
/// provider-value protection one definition of the schema-owned key set.
pub fn schema_write_only_keys<R: PatternForm>(
    schema: Option<&PatternResourceSchema<R>>,
) -> HashSet<String> {
    schema
        .into_iter()
        .flat_map(|schema| schema.attributes.iter())
        .filter(|(_key, attribute)| attribute.write_only)
        .map(|(key, _attribute)| key.clone())
        .collect()
}

#[derive(Debug, Clone, Copy, Default)]
struct WriteOnlyTypeAnalysis {
    contains_write_only: bool,
    union_conflict: bool,
    field_mode_conflict: bool,
}

fn type_write_only_analysis<'schema, R: PatternForm>(
    attr_type: &'schema PatternAttributeType<R>,
    defs: &'schema BTreeMap<String, PatternAttributeType<R>>,
    ref_chain: &mut Vec<&'schema str>,
) -> WriteOnlyTypeAnalysis {
    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => WriteOnlyTypeAnalysis::default(),
        AttrTypeKind::Ref(name) => {
            if ref_chain.contains(&name.as_str()) {
                return WriteOnlyTypeAnalysis::default();
            }
            let Some(definition) = defs.get(name) else {
                return WriteOnlyTypeAnalysis::default();
            };
            ref_chain.push(name);
            let analysis = type_write_only_analysis(definition, defs, ref_chain);
            ref_chain.pop();
            analysis
        }
        AttrTypeKind::List { element_type, .. } => {
            type_write_only_analysis(element_type, defs, ref_chain)
        }
        AttrTypeKind::Map { value, .. } => type_write_only_analysis(value, defs, ref_chain),
        AttrTypeKind::Struct { fields, .. } => {
            fields
                .iter()
                .fold(WriteOnlyTypeAnalysis::default(), |analysis, field| {
                    let nested = type_write_only_analysis(&field.field_type, defs, ref_chain);
                    WriteOnlyTypeAnalysis {
                        contains_write_only: analysis.contains_write_only
                            || field.write_only
                            || nested.contains_write_only,
                        union_conflict: analysis.union_conflict || nested.union_conflict,
                        field_mode_conflict: analysis.field_mode_conflict
                            || nested.field_mode_conflict
                            || (field.write_only
                                && field.declared_input_mode.is_provider_populated()),
                    }
                })
        }
        AttrTypeKind::Union(members) => {
            let nested = members.as_raw_slice().iter().fold(
                WriteOnlyTypeAnalysis::default(),
                |analysis, member| {
                    let member = type_write_only_analysis(member, defs, ref_chain);
                    WriteOnlyTypeAnalysis {
                        contains_write_only: analysis.contains_write_only
                            || member.contains_write_only,
                        union_conflict: analysis.union_conflict || member.union_conflict,
                        field_mode_conflict: analysis.field_mode_conflict
                            || member.field_mode_conflict,
                    }
                },
            );
            WriteOnlyTypeAnalysis {
                union_conflict: nested.contains_write_only || nested.union_conflict,
                ..nested
            }
        }
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => WriteOnlyTypeAnalysis::default(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteOnlySchemaConflictKind {
    TopLevelAndNested,
    UnionMemberBearing,
    NestedFieldReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOnlySchemaConflict {
    attribute: String,
    kind: WriteOnlySchemaConflictKind,
}

impl WriteOnlySchemaConflict {
    pub fn attribute(&self) -> &str {
        &self.attribute
    }

    pub fn message(&self) -> &'static str {
        match self.kind {
            WriteOnlySchemaConflictKind::TopLevelAndNested => {
                "top-level attribute cannot be both write-only and write-only-bearing"
            }
            WriteOnlySchemaConflictKind::UnionMemberBearing => {
                "union members cannot be write-only-bearing"
            }
            WriteOnlySchemaConflictKind::NestedFieldReadWrite => {
                "struct field cannot be both write-only and provider-populated"
            }
        }
    }
}

fn first_write_only_conflict_in<R: PatternForm>(
    attributes: &BTreeMap<String, PatternAttributeSchema<R>>,
    defs: &BTreeMap<String, PatternAttributeType<R>>,
) -> Option<WriteOnlySchemaConflict> {
    attributes.iter().find_map(|(name, attribute)| {
        let analysis = type_write_only_analysis(&attribute.attr_type, defs, &mut Vec::new());
        if analysis.field_mode_conflict {
            return Some(WriteOnlySchemaConflict {
                attribute: name.clone(),
                kind: WriteOnlySchemaConflictKind::NestedFieldReadWrite,
            });
        }
        if attribute.write_only && analysis.contains_write_only {
            return Some(WriteOnlySchemaConflict {
                attribute: name.clone(),
                kind: WriteOnlySchemaConflictKind::TopLevelAndNested,
            });
        }
        analysis.union_conflict.then(|| WriteOnlySchemaConflict {
            attribute: name.clone(),
            kind: WriteOnlySchemaConflictKind::UnionMemberBearing,
        })
    })
}

#[derive(Debug, Clone, Copy, Default)]
struct CreateOnlyTypeAnalysis {
    contains_create_only: bool,
    union_conflict: bool,
}

impl CreateOnlyTypeAnalysis {
    fn merge(self, other: Self) -> Self {
        Self {
            contains_create_only: self.contains_create_only || other.contains_create_only,
            union_conflict: self.union_conflict || other.union_conflict,
        }
    }
}

fn type_create_only_analysis<'schema, R: PatternForm>(
    attr_type: &'schema PatternAttributeType<R>,
    defs: &'schema BTreeMap<String, PatternAttributeType<R>>,
    ref_chain: &mut Vec<&'schema str>,
) -> CreateOnlyTypeAnalysis {
    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => CreateOnlyTypeAnalysis::default(),
        AttrTypeKind::Ref(name) => {
            if ref_chain.contains(&name.as_str()) {
                return CreateOnlyTypeAnalysis::default();
            }
            let Some(definition) = defs.get(name) else {
                return CreateOnlyTypeAnalysis::default();
            };
            ref_chain.push(name);
            let analysis = type_create_only_analysis(definition, defs, ref_chain);
            ref_chain.pop();
            analysis
        }
        AttrTypeKind::List { element_type, .. } => {
            type_create_only_analysis(element_type, defs, ref_chain)
        }
        AttrTypeKind::Map { value, .. } => type_create_only_analysis(value, defs, ref_chain),
        AttrTypeKind::Struct { fields, .. } => fields
            .iter()
            .map(|field| {
                let mut nested = type_create_only_analysis(&field.field_type, defs, ref_chain);
                nested.contains_create_only |= field.create_only;
                nested
            })
            .fold(
                CreateOnlyTypeAnalysis::default(),
                CreateOnlyTypeAnalysis::merge,
            ),
        AttrTypeKind::Union(members) => {
            let nested = members
                .as_raw_slice()
                .iter()
                .map(|member| type_create_only_analysis(member, defs, ref_chain))
                .fold(
                    CreateOnlyTypeAnalysis::default(),
                    CreateOnlyTypeAnalysis::merge,
                );
            CreateOnlyTypeAnalysis {
                union_conflict: nested.contains_create_only || nested.union_conflict,
                ..nested
            }
        }
        AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => CreateOnlyTypeAnalysis::default(),
    }
}

fn validate_keyed_partial_update(
    attribute: &PatternAttributeSchema<Draft>,
    defs: &BTreeMap<String, PatternAttributeType<Draft>>,
    location: &SchemaValidationIssueLocation,
    issues: &mut Vec<SchemaDefinitionIssue>,
) {
    let Some(keyed) = attribute.keyed_partial_update.as_ref() else {
        return;
    };

    let list = resolve_refs_on_path(&attribute.attr_type, defs, &mut Vec::new());
    let Some(AttrTypeKind::List {
        element_type,
        ordered: _ordered,
        constraints: _constraints,
    }) = list.ok().map(|resolved| &resolved.attr.kind)
    else {
        push_schema_issue(
            issues,
            location,
            "keyed partial-update attribute must be a list of structs",
        );
        return;
    };
    let element = resolve_refs_on_path(element_type, defs, &mut Vec::new());
    let Some(AttrTypeKind::Struct {
        name: struct_name,
        fields,
        ..
    }) = element.ok().map(|resolved| &resolved.attr.kind)
    else {
        push_schema_issue(
            issues,
            location,
            "keyed partial-update attribute must be a list of structs",
        );
        return;
    };
    let key_name = keyed.key_field.as_str();
    let Some(field) = fields.field(key_name) else {
        push_schema_issue(
            issues,
            location,
            format!(
                "keyed partial-update key `{key_name}` is not a field of list element struct `{struct_name}`"
            ),
        );
        return;
    };
    let key = resolve_refs_on_path(&field.field_type, defs, &mut Vec::new());
    if !key.is_ok_and(|resolved| matches!(resolved.attr.kind, AttrTypeKind::String { .. })) {
        push_schema_issue(
            issues,
            location,
            format!("keyed partial-update key field `{key_name}` must be a scalar string"),
        );
    }
}

fn project_write_only_leaves<'schema, R: PatternForm, P: crate::resource::ValueKind>(
    attr_type: &'schema PatternAttributeType<R>,
    value: &Value<P>,
    defs: &'schema BTreeMap<String, PatternAttributeType<R>>,
    path: &mut Vec<LeafPathSegment>,
    ref_chain: &mut Vec<&'schema str>,
    inherited_secret: Option<
        &crate::resource::SecretPayload<P, crate::resource::AbsoluteBindingAddress>,
    >,
    leaves: &mut Vec<(LeafPath, Value<P>, &'schema PatternAttributeType<R>)>,
) {
    if let Value::Deferred(DeferredValue::Secret(inner)) = value {
        let content = inner.value();
        content
            .try_project_plaintext(|value| {
                project_write_only_leaves(
                    attr_type,
                    value,
                    defs,
                    path,
                    ref_chain,
                    Some(inner),
                    leaves,
                );
                Ok::<_, std::convert::Infallible>(())
            })
            .unwrap();
        return;
    }

    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => {}
        AttrTypeKind::Ref(name) => {
            if ref_chain.contains(&name.as_str()) {
                return;
            }
            let Some(definition) = defs.get(name) else {
                return;
            };
            ref_chain.push(name);
            project_write_only_leaves(
                definition,
                value,
                defs,
                path,
                ref_chain,
                inherited_secret,
                leaves,
            );
            ref_chain.pop();
        }
        AttrTypeKind::List { element_type, .. } => {
            let Value::Concrete(ConcreteValue::List(items)) = value else {
                return;
            };
            for (index, item) in items.iter().enumerate() {
                path.push(LeafPathSegment::ListIndex(index));
                project_write_only_leaves(
                    element_type,
                    item,
                    defs,
                    path,
                    &mut Vec::new(),
                    inherited_secret,
                    leaves,
                );
                path.pop();
            }
        }
        AttrTypeKind::Map {
            value: value_type, ..
        } => {
            let Value::Concrete(ConcreteValue::Map(entries)) = value else {
                return;
            };
            for (key, entry) in entries {
                path.push(LeafPathSegment::MapKey(key.clone().into()));
                project_write_only_leaves(
                    value_type,
                    entry,
                    defs,
                    path,
                    &mut Vec::new(),
                    inherited_secret,
                    leaves,
                );
                path.pop();
            }
        }
        AttrTypeKind::Struct { fields, .. } => {
            let Value::Concrete(ConcreteValue::Map(entries)) = value else {
                return;
            };
            for field in fields {
                let Some(field_value) = entries.get(&field.name) else {
                    continue;
                };
                path.push(LeafPathSegment::StructField(field.name.clone()));
                if field.write_only {
                    let projected = if let Some(payload) = inherited_secret
                        && !matches!(field_value, Value::Deferred(DeferredValue::Secret(_)))
                    {
                        Value::Deferred(DeferredValue::Secret(
                            payload
                                .try_map(|_| Ok::<_, std::convert::Infallible>(field_value.clone()))
                                .unwrap(),
                        ))
                    } else {
                        field_value.clone()
                    };
                    leaves.push((
                        LeafPath::from_segments(path.iter().cloned()),
                        projected,
                        &field.field_type,
                    ));
                } else {
                    project_write_only_leaves(
                        &field.field_type,
                        field_value,
                        defs,
                        path,
                        &mut Vec::new(),
                        inherited_secret,
                        leaves,
                    );
                }
                path.pop();
            }
        }
        AttrTypeKind::Union(_)
        | AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => {}
    }
}

fn strip_write_only_leaves_from_value<'schema, P: crate::resource::ValueKind>(
    attr_type: &'schema CompiledAttributeType,
    value: &Value<P>,
    defs: &'schema BTreeMap<String, CompiledAttributeType>,
    ref_chain: &mut Vec<&'schema str>,
) -> Value<P> {
    if let Value::Deferred(DeferredValue::Secret(inner)) = value {
        return Value::Deferred(DeferredValue::Secret(
            inner
                .try_map(|value| {
                    Ok::<_, std::convert::Infallible>(strip_write_only_leaves_from_value(
                        attr_type, value, defs, ref_chain,
                    ))
                })
                .unwrap(),
        ));
    }

    match &attr_type.kind {
        AttrTypeKind::UnloadedSchemaType(_) => value.clone(),
        AttrTypeKind::Ref(name) => {
            if ref_chain.contains(&name.as_str()) {
                return value.clone();
            }
            let Some(definition) = defs.get(name) else {
                return value.clone();
            };
            ref_chain.push(name);
            let stripped = strip_write_only_leaves_from_value(definition, value, defs, ref_chain);
            ref_chain.pop();
            stripped
        }
        AttrTypeKind::List { element_type, .. } => {
            let Value::Concrete(ConcreteValue::List(items)) = value else {
                return value.clone();
            };
            Value::Concrete(ConcreteValue::List(
                items
                    .iter()
                    .map(|item| {
                        strip_write_only_leaves_from_value(
                            element_type,
                            item,
                            defs,
                            &mut Vec::new(),
                        )
                    })
                    .collect(),
            ))
        }
        AttrTypeKind::Map {
            value: value_type, ..
        } => {
            let Value::Concrete(ConcreteValue::Map(entries)) = value else {
                return value.clone();
            };
            Value::Concrete(ConcreteValue::Map(
                entries
                    .iter()
                    .map(|(key, entry)| {
                        (
                            key.clone(),
                            strip_write_only_leaves_from_value(
                                value_type,
                                entry,
                                defs,
                                &mut Vec::new(),
                            ),
                        )
                    })
                    .collect(),
            ))
        }
        AttrTypeKind::Struct { fields, .. } => {
            let Value::Concrete(ConcreteValue::Map(entries)) = value else {
                return value.clone();
            };
            Value::Concrete(ConcreteValue::Map(
                entries
                    .iter()
                    .filter_map(|(key, entry)| {
                        let field = fields.field(key);
                        match field {
                            Some(field) if field.write_only => None,
                            Some(field) => Some((
                                key.clone(),
                                strip_write_only_leaves_from_value(
                                    &field.field_type,
                                    entry,
                                    defs,
                                    &mut Vec::new(),
                                ),
                            )),
                            None => Some((key.clone(), entry.clone())),
                        }
                    })
                    .collect(),
            ))
        }
        AttrTypeKind::Union(_)
        | AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. } => value.clone(),
    }
}

/// Fallback total timeout when neither the user nor the resource schema
/// declares one. Conservative — real provider workloads should declare
/// their own (e.g. ACM Certificate at 75min, EC2 Instance Running at
/// 5min). Used by the differ when emitting `Effect::Wait`.
pub const WAIT_DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Fallback poll cadence when the resource schema declares none. The
/// executor pauses for this between `read()` calls. AWS API rate limits
/// drive the lower bound; 5 seconds is the same default Terraform uses
/// for `aws_acm_certificate_validation`.
pub const WAIT_DEFAULT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

fn check_secret_validation_value<E: InsideSecret>(
    value: &Value,
    check: &mut dyn FnMut(&Value) -> Result<(), E>,
) -> Result<(), E> {
    match value {
        Value::Deferred(DeferredValue::Secret(payload)) => payload
            .try_map(|value| {
                check_secret_validation_value(value, check)?;
                Ok(value.clone())
            })
            .map(|_| ()),
        Value::Concrete(ConcreteValue::List(items)) => {
            check_secret_validation_items(items, &mut |items| {
                check(&Value::Concrete(ConcreteValue::List(items.to_vec())))
            })
        }
        Value::Concrete(ConcreteValue::Map(entries)) => {
            let items: Vec<_> = entries.values().cloned().collect();
            check_secret_validation_items(&items, &mut |items| {
                let entries = entries.keys().cloned().zip(items.iter().cloned()).collect();
                check(&Value::Concrete(ConcreteValue::Map(entries)))
            })
        }
        other => check(other),
    }
}

fn check_secret_validation_items<E: InsideSecret>(
    items: &[Value],
    check: &mut dyn FnMut(&[Value]) -> Result<(), E>,
) -> Result<(), E> {
    let Some(index) = items.iter().position(crate::value::contains_secret) else {
        return check(items);
    };
    let (prefix, remaining) = items.split_at(index);
    let (first, rest) = remaining.split_first().expect("secret item");
    check_secret_validation_value(first, &mut |first| {
        check_secret_validation_items(rest, &mut |rest| {
            let mut values = Vec::with_capacity(prefix.len() + rest.len() + 1);
            values.extend_from_slice(prefix);
            values.push(first.clone());
            values.extend_from_slice(rest);
            check(&values)
        })
    })
}

fn run_resource_validator(
    validator: ResourceValidator,
    attributes: &HashMap<String, Value>,
) -> Result<(), Vec<TypeError>> {
    if attributes.values().any(crate::value::contains_secret) {
        let input = Value::Concrete(ConcreteValue::Map(
            attributes
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        ));
        check_secret_validation_value(&input, &mut |value| {
            let Value::Concrete(ConcreteValue::Map(entries)) = value else {
                unreachable!("resource attributes are a map")
            };
            validator(
                &entries
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            )
        })
    } else {
        validator(attributes)
    }
}

impl<R: PatternForm> PatternResourceSchema<R> {
    pub fn new(resource_type: impl Into<String>) -> Self {
        Self {
            resource_type: resource_type.into(),
            attributes: BTreeMap::new(),
            duplicate_attributes: Vec::new(),
            description: None,
            validation: ResourceValidation::None,
            input_rules: Vec::new(),
            kind: SchemaKind::Resource,
            unique_name: UniqueNameSpec::Conflicting,
            operation_config: None,
            field_groups: Vec::new(),
            default_prevent_destroy: false,
            default_wait_timeout: None,
            default_wait_interval: None,
            defs: std::collections::BTreeMap::new(),
        }
    }

    pub fn parts(&self) -> ResourceSchemaParts<'_, R> {
        ResourceSchemaParts {
            resource_type: &self.resource_type,
            attributes: &self.attributes,
            description: self.description.as_deref(),
            validation: &self.validation,
            input_rules: &self.input_rules,
            kind: self.kind,
            unique_name: &self.unique_name,
            operation_config: self.operation_config.as_ref(),
            field_groups: &self.field_groups,
            default_prevent_destroy: self.default_prevent_destroy,
            default_wait_timeout: self.default_wait_timeout,
            default_wait_interval: self.default_wait_interval,
            defs: &self.defs,
        }
    }

    pub fn resource_type(&self) -> &str {
        &self.resource_type
    }

    pub fn attributes(&self) -> &BTreeMap<String, PatternAttributeSchema<R>> {
        &self.attributes
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn validation(&self) -> &ResourceValidation {
        &self.validation
    }

    /// Add a portable rule with an explicit desired-write scope and target.
    pub fn input_rule(mut self, rule: InputRule<R>) -> Self {
        self.input_rules.push(rule);
        self
    }

    pub fn input_rules(&self) -> &[InputRule<R>] {
        &self.input_rules
    }

    pub fn kind(&self) -> SchemaKind {
        self.kind
    }

    pub fn unique_name(&self) -> &UniqueNameSpec {
        &self.unique_name
    }

    pub fn operation_config(&self) -> Option<&OperationConfig> {
        self.operation_config.as_ref()
    }

    pub fn field_groups(&self) -> &[FieldGroup] {
        &self.field_groups
    }

    /// Return whether this resource type is protected from destruction by
    /// default when no explicit directive is present.
    pub fn prevents_destroy_by_default(&self) -> bool {
        self.default_prevent_destroy
    }

    pub fn default_wait_timeout(&self) -> Option<std::time::Duration> {
        self.default_wait_timeout
    }

    pub fn default_wait_interval(&self) -> Option<std::time::Duration> {
        self.default_wait_interval
    }

    pub fn defs(&self) -> &std::collections::BTreeMap<String, PatternAttributeType<R>> {
        &self.defs
    }

    /// Attach a named definition reachable via [`AttrTypeKind::Ref`].
    ///
    /// Used by codegen to register cyclic CFN struct definitions
    /// (WAFv2 `WebACL.Statement`, AppSync `GraphQLApi`, ...). Each
    /// `Ref(name)` inside this resource's attribute types is resolved
    /// against this map.
    pub fn with_def(mut self, name: impl Into<String>, ty: PatternAttributeType<R>) -> Self {
        self.defs.insert(name.into(), ty);
        self
    }

    /// Set the schema-declared default total timeout for `wait` polling.
    pub fn with_default_wait_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.default_wait_timeout = Some(timeout);
        self
    }

    /// Set the schema-declared default poll interval for `wait` polling.
    pub fn with_default_wait_interval(mut self, interval: std::time::Duration) -> Self {
        self.default_wait_interval = Some(interval);
        self
    }

    pub fn attribute(mut self, schema: PatternAttributeSchema<R>) -> Self {
        if self.attributes.contains_key(&schema.name) {
            self.duplicate_attributes.push(schema.name.clone());
        } else {
            self.attributes.insert(schema.name.clone(), schema);
        }
        self
    }

    /// Return the first schema shape that cannot safely represent nested
    /// write-only provenance.
    pub fn first_write_only_conflict(&self) -> Option<WriteOnlySchemaConflict> {
        first_write_only_conflict_in(&self.attributes, &self.defs)
    }

    /// Return whether a top-level attribute contains a nested write-only field.
    pub fn write_only_bearing(&self, key: &str) -> bool {
        self.attributes.get(key).is_some_and(|attribute| {
            type_write_only_analysis(&attribute.attr_type, &self.defs, &mut Vec::new())
                .contains_write_only
        })
    }

    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(DiagnosticText::new(desc));
        self
    }

    /// Attach portable validator declarations received from a provider.
    pub fn with_declared_validators(mut self, validators: Vec<ValidatorType>) -> Self {
        self.validation = ResourceValidation::Declared(validators);
        self
    }

    /// Return this schema's executable cross-attribute validator, if any.
    fn validator(&self) -> Option<ResourceValidator> {
        self.validation.validator()
    }

    /// Add a declarative cardinality constraint over top-level attributes.
    pub fn field_group(mut self, group: FieldGroup) -> Self {
        self.field_groups.push(group);
        self
    }

    /// Protect resources of this type from destruction unless users write an
    /// explicit `prevent_destroy = false` directive.
    pub fn default_prevent_destroy(mut self) -> Self {
        self.default_prevent_destroy = true;
        self
    }

    pub fn as_data_source(mut self) -> Self {
        self.kind = SchemaKind::DataSource;
        self
    }

    pub fn is_data_source(&self) -> bool {
        matches!(self.kind, SchemaKind::DataSource)
    }

    pub fn with_unique_name_attribute(mut self, attr: impl Into<String>) -> Self {
        self.unique_name = UniqueNameSpec::Attribute(attr.into());
        self
    }

    pub fn with_coexisting_replacement(mut self) -> Self {
        self.unique_name = UniqueNameSpec::Coexisting;
        self
    }

    pub fn with_conflicting_replacement(mut self) -> Self {
        self.unique_name = UniqueNameSpec::Conflicting;
        self
    }

    pub fn with_operation_config(mut self, config: OperationConfig) -> Self {
        self.operation_config = Some(config);
        self
    }

    /// Returns a map of block_name -> canonical attribute name
    /// for all attributes that have a block_name set.
    pub fn block_name_map(&self) -> IndexMap<String, String> {
        self.attributes
            .iter()
            .filter_map(|(attr_name, schema)| {
                schema
                    .block_name
                    .as_ref()
                    .map(|bn| (bn.clone(), attr_name.clone()))
            })
            .collect()
    }

    /// Returns the names of read-only attributes (set by the provider after creation)
    pub fn read_only_attributes(&self) -> Vec<&str> {
        self.attributes
            .iter()
            .filter(|(_, schema)| schema.is_read_only())
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Returns attributes that have default values and are not read-only.
    /// Each entry is (attribute_name, default_value).
    pub fn default_value_attributes(&self) -> Vec<(&str, &Value)> {
        self.attributes
            .iter()
            .filter(|(_, schema)| schema.default.is_some() && !schema.is_read_only())
            .map(|(name, schema)| (name.as_str(), schema.default.as_ref().unwrap()))
            .collect()
    }

    /// Returns default-value attributes not specified by the user, sorted by name.
    /// Each entry is (attribute_name, rendered_default_value).
    pub fn compute_default_attrs(&self, user_keys: &HashSet<&str>) -> Vec<(String, RenderedValue)> {
        let mut default_attrs: Vec<(&str, &Value)> = self
            .default_value_attributes()
            .into_iter()
            .filter(|(a, _)| !user_keys.contains(a))
            .collect();
        default_attrs.sort_by_key(|(a, _)| *a);
        default_attrs
            .into_iter()
            .map(|(name, val)| (name.to_string(), render_value(val)))
            .collect()
    }

    /// Returns read-only attribute names not specified by the user, sorted.
    pub fn compute_read_only_attrs(&self, user_keys: &HashSet<&str>) -> Vec<String> {
        let mut ro_attrs: Vec<&str> = self
            .read_only_attributes()
            .into_iter()
            .filter(|a| !user_keys.contains(a))
            .collect();
        ro_attrs.sort();
        ro_attrs.into_iter().map(|a| a.to_string()).collect()
    }

    /// Returns the names of create-only (immutable) attributes
    pub fn create_only_attributes(&self) -> Vec<&str> {
        self.attributes
            .iter()
            .filter(|(_, schema)| schema.create_only)
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Returns the names of removable attributes.
    /// By default, optional and mutable attributes are removable.
    pub fn removable_attributes(&self) -> Vec<&str> {
        self.attributes
            .iter()
            .filter(|(_, schema)| schema.is_removable())
            .map(|(name, _)| name.as_str())
            .collect()
    }
}

#[derive(Clone, Copy)]
enum ValueEntryValidation<'a> {
    FullInput(&'a crate::identifier::PrefixObligations),
    KnownWritableOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockNameConflict {
    resource_id: String,
    path: String,
    alias: String,
    canonical: String,
}

impl BlockNameConflict {
    pub(crate) fn resource_id(&self) -> &str {
        &self.resource_id
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(crate) fn canonical(&self) -> &str {
        &self.canonical
    }
}

impl fmt::Display for BlockNameConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: cannot use both '{}' and '{}' (they refer to the same attribute)",
            DiagnosticText::new(&self.resource_id),
            DiagnosticText::new(&self.alias),
            DiagnosticText::new(&self.canonical)
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct BlockFieldRef<'a> {
    pub(crate) name: &'a str,
    block_name: Option<&'a str>,
    pub(crate) field_type: &'a CompiledAttributeType,
    pub(crate) child_ancestry: FieldAncestry,
}

pub(crate) struct BlockFields<'a> {
    ordered: Vec<BlockFieldRef<'a>>,
    canonical: HashMap<&'a str, usize>,
    aliases: HashMap<&'a str, usize>,
}

impl<'a> FromIterator<BlockFieldRef<'a>> for BlockFields<'a> {
    fn from_iter<T: IntoIterator<Item = BlockFieldRef<'a>>>(fields: T) -> Self {
        let ordered = fields.into_iter().collect::<Vec<_>>();
        let mut canonical = HashMap::with_capacity(ordered.len());
        let mut aliases = HashMap::new();
        for (index, field) in ordered.iter().enumerate() {
            #[cfg(test)]
            crate::input_rules::record_declaration_lookup_work(1);
            canonical.entry(field.name).or_insert(index);
            if let Some(alias) = field.block_name.filter(|alias| *alias != field.name) {
                aliases.entry(alias).or_insert(index);
            }
        }
        Self {
            ordered,
            canonical,
            aliases,
        }
    }
}
impl<'a> BlockFields<'a> {
    pub(crate) fn for_resource(schema: &'a CompiledResourceSchema) -> Self {
        block_fields(schema)
    }
    pub(crate) fn for_struct(
        fields: &'a IndexedStructFields<Compiled>,
        ancestry: FieldAncestry,
    ) -> Self {
        fields
            .iter()
            .map(|field| BlockFieldRef {
                name: &field.name,
                block_name: ancestry.block_name(field),
                field_type: &field.field_type,
                child_ancestry: ancestry.descend(field),
            })
            .collect()
    }
    pub(crate) fn canonical_name(
        &self,
        key: &str,
        is_list: bool,
        defs: &BTreeMap<String, CompiledAttributeType>,
    ) -> Option<&'a str> {
        self.selected_field(key, is_list, defs)
            .map(|field| field.name)
    }
    pub(crate) fn selected_field(
        &self,
        key: &str,
        is_list: bool,
        defs: &BTreeMap<String, CompiledAttributeType>,
    ) -> Option<BlockFieldRef<'a>> {
        let (canonical, alias) = self.candidates(key);
        match (canonical, alias) {
            // Parser blocks are lists. A concrete list selects the alias only
            // when the real field with that name cannot itself accept a list.
            (Some(canonical), Some(alias))
                if is_list
                    && !matches!(
                        canonical.field_type.shape_with_defs(defs),
                        Shape::List { .. }
                    ) =>
            {
                Some(alias)
            }
            (Some(canonical), _) => Some(canonical),
            (None, Some(alias)) => Some(alias),
            (None, None) => None,
        }
    }
    fn candidates(&self, key: &str) -> (Option<BlockFieldRef<'a>>, Option<BlockFieldRef<'a>>) {
        #[cfg(test)]
        crate::input_rules::record_declaration_lookup_work(2);
        (
            self.canonical.get(key).map(|index| self.ordered[*index]),
            self.aliases.get(key).map(|index| self.ordered[*index]),
        )
    }
}
impl<'a, 'b> IntoIterator for &'a BlockFields<'b> {
    type Item = &'a BlockFieldRef<'b>;
    type IntoIter = std::slice::Iter<'a, BlockFieldRef<'b>>;
    fn into_iter(self) -> Self::IntoIter {
        self.ordered.iter()
    }
}

#[derive(Clone, Copy)]
enum BlockFieldMatch<'a> {
    Canonical,
    Alias(BlockFieldRef<'a>),
}

#[cfg(test)]
thread_local! { static BLOCK_NAME_PATH_WORK: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) }; }

#[cfg(test)]
pub(crate) fn record_block_name_path_work(count: usize) {
    BLOCK_NAME_PATH_WORK.with(|work| {
        if let Some(current) = work.get() {
            work.set(Some(current + count));
        }
    });
}

#[cfg(test)]
pub(crate) fn with_block_name_path_work<R>(operation: impl FnOnce() -> R) -> (R, usize) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BLOCK_NAME_PATH_WORK.set(None);
        }
    }
    BLOCK_NAME_PATH_WORK.set(Some(0));
    let _reset = Reset;
    let result = operation();
    (result, BLOCK_NAME_PATH_WORK.get().unwrap())
}

fn nested_path(parent: &str, name: &str) -> String {
    #[cfg(test)]
    record_block_name_path_work(parent.len() + name.len() + 1);
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}.{name}")
    }
}

fn match_block_field<'a, P: PlaceholderKind, B: BindingAddress>(
    key: &str,
    value: &Value<P, B>,
    fields: &BlockFields<'a>,
    defs: &BTreeMap<String, CompiledAttributeType>,
) -> Option<BlockFieldMatch<'a>> {
    fields
        .selected_field(
            key,
            matches!(value, Value::Concrete(ConcreteValue::List(_))),
            defs,
        )
        .map(|field| {
            if field.name == key {
                BlockFieldMatch::Canonical
            } else {
                BlockFieldMatch::Alias(field)
            }
        })
}

pub(crate) fn block_name_conflict(
    resource_id: &str,
    parent_path: &str,
    alias: &str,
    canonical: &str,
) -> BlockNameConflict {
    BlockNameConflict {
        resource_id: resource_id.to_string(),
        path: nested_path(parent_path, alias),
        alias: alias.to_string(),
        canonical: canonical.to_string(),
    }
}

fn value_for_field<'a, P: PlaceholderKind, B: BindingAddress>(
    map: &'a IndexMap<String, Value<P, B>>,
    field: BlockFieldRef<'_>,
    fields: &BlockFields<'_>,
    defs: &BTreeMap<String, PatternAttributeType<Compiled>>,
) -> Option<&'a Value<P, B>> {
    if let Some(value) = map.get(field.name) {
        return Some(value);
    }
    let alias = field.block_name.filter(|alias| *alias != field.name)?;
    let value = map.get(alias)?;
    matches!(
        match_block_field(alias, value, fields, defs),
        Some(BlockFieldMatch::Alias(selected)) if selected.name == field.name
    )
    .then_some(value)
}

fn opened_block_fit<'f, 'schema>(mut fit: Option<&'f Fit<'schema>>) -> Option<&'f Fit<'schema>> {
    while let Some(Fit {
        kind: FitKind::Secret(inner),
        ..
    }) = fit
    {
        fit = Some(inner);
    }
    fit
}

fn block_authored_value<P: PlaceholderKind, B: BindingAddress>(
    mut value: Option<&Value<P, B>>,
) -> Option<&Value<P, B>> {
    while let Some(Value::Deferred(DeferredValue::Secret(payload))) = value {
        value = Some(payload.value().expose_plaintext());
    }
    value
}

fn block_union_fit<'schema, P: PlaceholderKind, B: BindingAddress>(
    attr_type: &'schema CompiledAttributeType,
    value: &Value<P, B>,
    context: BlockNameResolutionContext<'schema>,
) -> Option<value_validation::SelectedInputUnion<'schema>> {
    let resolved = attr_type.resolve_refs_with_defs(context.defs).as_attr();
    let RawShape::Union(members) = resolved.raw_shape() else {
        return None;
    };
    let proof = value
        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
        .ok()?
        .into_classification();
    if !matches!(proof, crate::resource::knowledge::Classification::Known(_)) {
        return None;
    }
    match context.authority.admit(
        members,
        &proof,
        context.defs,
        context.owner,
        &mut Vec::new(),
    ) {
        crate::input_rules::InputUnionAdmission::Selected(selected) => Some(selected),
        crate::input_rules::InputUnionAdmission::Withheld
        | crate::input_rules::InputUnionAdmission::Rejected => None,
    }
}

fn block_struct_fits<'fit, 'schema, P: PlaceholderKind, B: BindingAddress>(
    map: &IndexMap<String, Value<P, B>>,
    fields: &BlockFields<'_>,
    fit: Option<&'fit Fit<'schema>>,
    defs: &BTreeMap<String, CompiledAttributeType>,
) -> HashMap<String, &'fit Fit<'schema>> {
    let Some(Fit {
        kind: FitKind::Struct(fits),
        ..
    }) = opened_block_fit(fit)
    else {
        return HashMap::new();
    };
    map.iter()
        .zip(fits.iter())
        .filter_map(|((key, value), fit)| {
            fields
                .canonical_name(
                    key,
                    matches!(value, Value::Concrete(ConcreteValue::List(_))),
                    defs,
                )
                .map(|canonical| (canonical.to_owned(), fit))
        })
        .collect()
}

fn resolve_block_names_in_map<
    'schema,
    P: PlaceholderKind,
    B: BindingAddress,
    AB: BindingAddress,
>(
    map: &mut IndexMap<String, Value<P, B>>,
    authored_map: Option<&IndexMap<String, Value<P, AB>>>,
    fields: &BlockFields<'schema>,
    context: BlockNameResolutionContext<'schema>,
    edits: &mut BlockNameEdits,
    fit: Option<&Fit<'schema>>,
) {
    let fits = block_struct_fits(map, fields, fit, context.defs);
    // Keep the established authored rename order and canonical append order.
    let keys = map.keys().cloned().collect::<Vec<_>>();
    for key in keys {
        let Some(value) = map.get(&key) else {
            continue;
        };
        let field_match = match authored_map.and_then(|authored| authored.get(&key)) {
            Some(authored_value) => match_block_field(&key, authored_value, fields, context.defs),
            None => match_block_field(&key, value, fields, context.defs),
        };
        let Some(BlockFieldMatch::Alias(field)) = field_match else {
            continue;
        };
        if map.contains_key(field.name) {
            edits.conflicts.push(block_name_conflict(
                context.resource_id,
                &edits.path.display(),
                &key,
                field.name,
            ));
            continue;
        }
        if let Some(value) = map.shift_remove(&key) {
            edits.path.push_field(&key);
            edits
                .renames
                .push((edits.path.source_path(), field.name.to_owned()));
            edits.path.pop();
            map.insert(field.name.to_owned(), value);
        }
    }
    for field in fields {
        if !context.declarations.aliases_reachable(field.field_type) {
            continue;
        }
        let authored =
            authored_map.and_then(|map| value_for_field(map, *field, fields, context.defs));
        let Some(value) = map.get_mut(field.name) else {
            continue;
        };
        edits.path.push_field(field.name);
        resolve_block_names_in_value(
            value,
            authored,
            field.field_type,
            field.child_ancestry,
            context,
            edits,
            fits.get(field.name).copied(),
        );
        edits.path.pop();
    }
}

fn resolve_block_names_in_value<
    'schema,
    P: PlaceholderKind,
    B: BindingAddress,
    AB: BindingAddress,
>(
    value: &mut Value<P, B>,
    authored_value: Option<&Value<P, AB>>,
    attr_type: &'schema CompiledAttributeType,
    ancestry: FieldAncestry,
    context: BlockNameResolutionContext<'schema>,
    edits: &mut BlockNameEdits,
    fit: Option<&Fit<'schema>>,
) {
    let fit = opened_block_fit(fit);
    let authored_value = block_authored_value(authored_value);
    if let Value::Deferred(DeferredValue::Secret(payload)) = value {
        let old_scope = edits.path.secret;
        edits.path.secret = true;
        payload.canonicalize_schema_aliases(|inner| {
            resolve_block_names_in_value(
                inner,
                authored_value,
                attr_type,
                ancestry,
                context,
                edits,
                fit,
            )
        });
        edits.path.secret = old_scope;
        return;
    }
    match attr_type.shape_with_defs(context.defs) {
        Shape::Struct { .. } => {
            let Value::Concrete(ConcreteValue::Map(map)) = value else {
                return;
            };
            let Some(fields) = struct_fields_with_defs(attr_type, context.defs) else {
                return;
            };
            let fields = BlockFields::for_struct(fields, ancestry);
            let authored = match authored_value {
                Some(Value::Concrete(ConcreteValue::Map(map))) => Some(map),
                _ => None,
            };
            resolve_block_names_in_map(map, authored, &fields, context, edits, fit);
        }
        Shape::List { element_type, .. } => {
            let Value::Concrete(ConcreteValue::List(items)) = value else {
                return;
            };
            let authored = match authored_value {
                Some(Value::Concrete(ConcreteValue::List(items))) => Some(items),
                _ => None,
            };
            let fits = match fit {
                Some(Fit {
                    kind: FitKind::List(fits) | FitKind::StringList(fits),
                    ..
                }) => Some(fits),
                _ => None,
            };
            for (index, item) in items.iter_mut().enumerate() {
                edits.path.push_index(index);
                resolve_block_names_in_value(
                    item,
                    authored.and_then(|items| items.get(index)),
                    element_type,
                    ancestry,
                    context,
                    edits,
                    fits.and_then(|fits| fits.get(index)),
                );
                edits.path.pop();
            }
        }
        Shape::Map {
            value: value_type, ..
        } => {
            let Value::Concrete(ConcreteValue::Map(map)) = value else {
                return;
            };
            let authored = match authored_value {
                Some(Value::Concrete(ConcreteValue::Map(map))) => Some(map),
                _ => None,
            };
            let fits = match fit {
                Some(Fit {
                    kind: FitKind::Map(fits),
                    ..
                }) => Some(fits),
                _ => None,
            };
            for (index, (key, value)) in map.iter_mut().enumerate() {
                edits.path.push_key(key);
                resolve_block_names_in_value(
                    value,
                    authored.and_then(|map| map.get(key)),
                    value_type,
                    ancestry,
                    context,
                    edits,
                    fits.and_then(|fits| fits.get(index)).map(|fit| &fit.value),
                );
                edits.path.pop();
            }
        }
        Shape::Union => {
            if let Some(Fit {
                kind: FitKind::Union { member, fit },
                ..
            }) = fit
            {
                resolve_block_names_in_value(
                    value,
                    authored_value,
                    member,
                    ancestry,
                    context,
                    edits,
                    Some(fit),
                );
            } else if let Some(selected) = block_union_fit(attr_type, value, context) {
                resolve_block_names_in_value(
                    value,
                    authored_value,
                    selected.member,
                    ancestry,
                    context,
                    edits,
                    Some(&selected.fit),
                );
            }
        }
        Shape::UnloadedSchemaType(_)
        | Shape::Reference { .. }
        | Shape::String { .. }
        | Shape::Int { .. }
        | Shape::Float { .. }
        | Shape::Bool
        | Shape::Duration
        | Shape::Enum { .. } => {}
    }
}

#[derive(Default)]
struct BlockNameEdits {
    path: BlockNamePath,
    renames: Vec<AttributePathRename>,
    conflicts: Vec<BlockNameConflict>,
}

#[derive(Default)]
struct BlockNamePath {
    attributes: Vec<crate::parser::AttributePathSegment>,
    protected: Vec<usize>,
    secret: bool,
}
impl BlockNamePath {
    fn push_field(&mut self, name: &str) {
        #[cfg(test)]
        record_block_name_path_work(name.len() + 1);
        self.attributes.push(if self.attributes.is_empty() {
            crate::parser::AttributePathSegment::Attribute(name.to_owned())
        } else {
            crate::parser::AttributePathSegment::StructField(name.to_owned())
        });
    }
    fn push_index(&mut self, index: usize) {
        #[cfg(test)]
        record_block_name_path_work(1);
        self.attributes
            .push(crate::parser::AttributePathSegment::ListIndex(index));
    }
    fn push_key(&mut self, key: &str) {
        #[cfg(test)]
        record_block_name_path_work(key.len() + 1);
        if self.secret {
            self.protected.push(self.attributes.len());
        }
        self.attributes
            .push(crate::parser::AttributePathSegment::Key(key.to_owned()));
    }
    fn pop(&mut self) {
        if self.protected.last().copied() == self.attributes.len().checked_sub(1) {
            self.protected.pop();
        }
        self.attributes.pop();
    }
    fn source_path(&self) -> Vec<crate::parser::AttributePathSegment> {
        #[cfg(test)]
        record_block_name_path_work(self.attributes.len());
        self.attributes.clone()
    }
    fn display(&self) -> String {
        use crate::parser::AttributePathSegment as Segment;
        use std::fmt::Write;
        let mut text = String::new();
        let mut protected = self.protected.iter().copied().peekable();
        for (index, segment) in self.attributes.iter().enumerate() {
            #[cfg(test)]
            record_block_name_path_work(1);
            match segment {
                Segment::Attribute(name) | Segment::StructField(name) => {
                    let nested = !text.is_empty();
                    write_path_field(&mut text, name, nested).expect("write String");
                }
                Segment::ProtectedKey { key, kind } => match kind {
                    crate::parser::ProtectedPathKind::Key => {
                        write!(text, "[{key:?}]").expect("write String");
                    }
                    _ => {
                        let nested = !text.is_empty();
                        write_path_field(&mut text, "<redacted>", nested).expect("write String");
                    }
                },
                Segment::ListIndex(index) => write!(text, "[{index}]").expect("write String"),
                Segment::Key(key) => {
                    if protected.peek() == Some(&index) {
                        protected.next();
                        text.push_str("[\"<secret>\"]");
                    } else {
                        write!(text, "[{key:?}]").expect("write String");
                    }
                }
            }
        }
        text
    }
}

#[derive(Clone, Copy)]
struct BlockNameResolutionContext<'a> {
    defs: &'a BTreeMap<String, CompiledAttributeType>,
    declarations: &'a crate::input_rules::InputRuleDeclarations,
    resource_id: &'a str,
    owner: &'a str,
    authority: &'a crate::input_rules::InputSelectionAuthority,
}

type AttributePathRename = (Vec<crate::parser::AttributePathSegment>, String);

fn block_fields(schema: &CompiledResourceSchema) -> BlockFields<'_> {
    schema
        .attributes
        .values()
        .map(|attribute| BlockFieldRef {
            name: &attribute.name,
            block_name: attribute.block_name.as_deref(),
            field_type: &attribute.attr_type,
            child_ancestry: FieldAncestry::from_input_mode(attribute.input_mode),
        })
        .collect()
}

fn resolve_attribute_block_names<P: PlaceholderKind, B: BindingAddress>(
    resource_id: &ResourceId,
    attributes: &mut IndexMap<String, Value<P, B>>,
    declaration: &mut crate::parser::DeclarationProvenance,
    authored_attributes: Option<&IndexMap<String, Value<P, B>>>,
    schema: &ValidatedResourceSchema,
) -> Vec<BlockNameConflict> {
    resolve_attribute_block_names_with_authored(
        resource_id,
        attributes,
        declaration,
        authored_attributes,
        schema,
    )
}

fn resolve_attribute_block_names_with_authored<
    P: PlaceholderKind,
    B: BindingAddress,
    AB: BindingAddress,
>(
    resource_id: &ResourceId,
    attributes: &mut IndexMap<String, Value<P, B>>,
    declaration: &mut crate::parser::DeclarationProvenance,
    authored_attributes: Option<&IndexMap<String, Value<P, AB>>>,
    schema: &ValidatedResourceSchema,
) -> Vec<BlockNameConflict> {
    resolve_attribute_block_names_with_authority(
        resource_id,
        attributes,
        declaration,
        authored_attributes,
        schema,
        &crate::input_rules::InputSelectionAuthority::default(),
    )
}

fn resolve_attribute_block_names_with_authority<
    P: PlaceholderKind,
    B: BindingAddress,
    AB: BindingAddress,
>(
    resource_id: &ResourceId,
    attributes: &mut IndexMap<String, Value<P, B>>,
    declaration: &mut crate::parser::DeclarationProvenance,
    authored_attributes: Option<&IndexMap<String, Value<P, AB>>>,
    schema: &ValidatedResourceSchema,
    authority: &crate::input_rules::InputSelectionAuthority,
) -> Vec<BlockNameConflict> {
    let fields = block_fields(schema.as_schema());
    let mut edits = BlockNameEdits::default();
    resolve_block_names_in_map(
        attributes,
        authored_attributes,
        &fields,
        BlockNameResolutionContext {
            defs: schema.as_schema().defs(),
            declarations: schema.input_rule_declarations(),
            resource_id: &resource_id.to_string(),
            owner: &resource_id.provider,
            authority,
        },
        &mut edits,
        None,
    );
    declaration.rename_attribute_paths(edits.renames);
    edits.conflicts
}

pub(crate) fn resolve_resource_block_names_in_session<
    S,
    P: PlaceholderKind,
    B: BindingAddress,
    D,
>(
    resource: &mut Resource<S, P, B, D>,
    schemas: &SchemaRegistry,
    session: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Vec<BlockNameConflict> {
    let Some(schema) = schemas.get_for(resource) else {
        return Vec::new();
    };
    resolve_attribute_block_names_with_authority(
        &resource.id,
        &mut resource.attributes,
        &mut resource.declaration,
        None::<&IndexMap<String, Value<P, B>>>,
        schema.schema(),
        &crate::input_rules::InputSelectionAuthority::in_catalog(session.catalog()),
    )
}

fn find_block_name_alias_in_map<'schema, P: PlaceholderKind, B: BindingAddress>(
    map: &IndexMap<String, Value<P, B>>,
    fields: &BlockFields<'schema>,
    context: BlockNameResolutionContext<'schema>,
    path: &mut BlockNamePath,
    fit: Option<&Fit<'schema>>,
) -> Option<BlockNameConflict> {
    for (key, value) in map {
        if let Some(BlockFieldMatch::Alias(field)) =
            match_block_field(key, value, fields, context.defs)
        {
            return Some(block_name_conflict(
                context.resource_id,
                &path.display(),
                key,
                field.name,
            ));
        }
    }
    let fits = block_struct_fits(map, fields, fit, context.defs);
    for field in fields {
        if !context.declarations.aliases_reachable(field.field_type) {
            continue;
        }
        let Some(value) = map.get(field.name) else {
            continue;
        };
        path.push_field(field.name);
        let found = find_block_name_alias_in_value(
            value,
            field.field_type,
            field.child_ancestry,
            context,
            path,
            fits.get(field.name).copied(),
        );
        path.pop();
        if found.is_some() {
            return found;
        }
    }
    None
}

fn find_block_name_alias_in_value<'schema, P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
    attr_type: &'schema CompiledAttributeType,
    ancestry: FieldAncestry,
    context: BlockNameResolutionContext<'schema>,
    path: &mut BlockNamePath,
    fit: Option<&Fit<'schema>>,
) -> Option<BlockNameConflict> {
    let fit = opened_block_fit(fit);
    if let Value::Deferred(DeferredValue::Secret(payload)) = value {
        let old_scope = path.secret;
        path.secret = true;
        let found = find_block_name_alias_in_value(
            payload.value().expose_plaintext(),
            attr_type,
            ancestry,
            context,
            path,
            fit,
        );
        path.secret = old_scope;
        return found;
    }
    match attr_type.shape_with_defs(context.defs) {
        Shape::Struct { .. } => {
            let Value::Concrete(ConcreteValue::Map(map)) = value else {
                return None;
            };
            let fields = BlockFields::for_struct(
                struct_fields_with_defs(attr_type, context.defs)?,
                ancestry,
            );
            find_block_name_alias_in_map(map, &fields, context, path, fit)
        }
        Shape::List { element_type, .. } => {
            let Value::Concrete(ConcreteValue::List(items)) = value else {
                return None;
            };
            let fits = match fit {
                Some(Fit {
                    kind: FitKind::List(fits) | FitKind::StringList(fits),
                    ..
                }) => Some(fits),
                _ => None,
            };
            for (index, value) in items.iter().enumerate() {
                path.push_index(index);
                let found = find_block_name_alias_in_value(
                    value,
                    element_type,
                    ancestry,
                    context,
                    path,
                    fits.and_then(|fits| fits.get(index)),
                );
                path.pop();
                if found.is_some() {
                    return found;
                }
            }
            None
        }
        Shape::Map {
            value: value_type, ..
        } => {
            let Value::Concrete(ConcreteValue::Map(map)) = value else {
                return None;
            };
            let fits = match fit {
                Some(Fit {
                    kind: FitKind::Map(fits),
                    ..
                }) => Some(fits),
                _ => None,
            };
            for (index, (key, value)) in map.iter().enumerate() {
                path.push_key(key);
                let found = find_block_name_alias_in_value(
                    value,
                    value_type,
                    ancestry,
                    context,
                    path,
                    fits.and_then(|fits| fits.get(index)).map(|fit| &fit.value),
                );
                path.pop();
                if found.is_some() {
                    return found;
                }
            }
            None
        }
        Shape::Union => {
            if let Some(Fit {
                kind: FitKind::Union { member, fit },
                ..
            }) = fit
            {
                find_block_name_alias_in_value(value, member, ancestry, context, path, Some(fit))
            } else if let Some(selected) = block_union_fit(attr_type, value, context) {
                find_block_name_alias_in_value(
                    value,
                    selected.member,
                    ancestry,
                    context,
                    path,
                    Some(&selected.fit),
                )
            } else {
                None
            }
        }
        Shape::UnloadedSchemaType(_)
        | Shape::Reference { .. }
        | Shape::String { .. }
        | Shape::Int { .. }
        | Shape::Float { .. }
        | Shape::Bool
        | Shape::Duration
        | Shape::Enum { .. } => None,
    }
}

/// Find the first provable block alias with shared declaration/fit facts and
/// protected, lazily rendered paths. Unavailable union authority never guesses.
#[cfg(test)]
pub(crate) fn find_resource_block_name_alias<S, P: PlaceholderKind, B: BindingAddress, D>(
    resource: &Resource<S, P, B, D>,
    schema: &ValidatedResourceSchema,
) -> Option<BlockNameConflict> {
    find_resource_block_name_alias_with_authority(
        resource,
        schema,
        &crate::input_rules::InputSelectionAuthority::default(),
    )
}

pub(crate) fn find_resource_block_name_alias_with_authority<
    S,
    P: PlaceholderKind,
    B: BindingAddress,
    D,
>(
    resource: &Resource<S, P, B, D>,
    schema: &ValidatedResourceSchema,
    authority: &crate::input_rules::InputSelectionAuthority,
) -> Option<BlockNameConflict> {
    find_block_name_alias_in_map(
        &resource.attributes,
        &block_fields(schema.as_schema()),
        BlockNameResolutionContext {
            defs: schema.as_schema().defs(),
            declarations: schema.input_rule_declarations(),
            resource_id: &resource.id.to_string(),
            owner: &resource.id.provider,
            authority,
        },
        &mut BlockNamePath::default(),
        None,
    )
}

pub(crate) fn resolve_block_names_detailed<S, P: PlaceholderKind, B: BindingAddress>(
    resources: &mut [Resource<S, P, B>],
    registry: &SchemaRegistry,
) -> Vec<BlockNameConflict> {
    resources
        .iter_mut()
        .flat_map(|resource| {
            resolve_managed_attribute_block_names(
                &resource.id,
                &mut resource.attributes,
                &mut resource.declaration,
                None::<&IndexMap<String, Value<P, B>>>,
                registry,
            )
        })
        .collect()
}

fn resolve_managed_attribute_block_names<
    P: PlaceholderKind,
    B: BindingAddress,
    AB: BindingAddress,
>(
    id: &ResourceId,
    attributes: &mut IndexMap<String, Value<P, B>>,
    declaration: &mut crate::parser::DeclarationProvenance,
    authored_attributes: Option<&IndexMap<String, Value<P, AB>>>,
    registry: &SchemaRegistry,
) -> Vec<BlockNameConflict> {
    let Some(schema) = registry.get(&id.provider, &id.resource_type, SchemaKind::Resource) else {
        return Vec::new();
    };
    resolve_attribute_block_names_with_authored(
        id,
        attributes,
        declaration,
        authored_attributes,
        schema.schema(),
    )
}

fn resolve_block_names_detailed_with_authored<
    S,
    P: PlaceholderKind,
    B: BindingAddress,
    AB: BindingAddress,
>(
    resources: &mut [Resource<S, P, B>],
    authored: &[Resource<S, P, AB>],
    registry: &SchemaRegistry,
) -> Vec<BlockNameConflict> {
    resources
        .iter_mut()
        .flat_map(|resource| {
            let authored_attributes = authored
                .iter()
                .find(|candidate| candidate.id == resource.id)
                .map(|candidate| &candidate.attributes);
            resolve_managed_attribute_block_names(
                &resource.id,
                &mut resource.attributes,
                &mut resource.declaration,
                authored_attributes,
                registry,
            )
        })
        .collect()
}

#[cfg(test)]
fn resolve_block_names(
    resources: &mut [Resource],
    registry: &SchemaRegistry,
) -> Result<(), String> {
    let conflicts = resolve_block_names_detailed(resources, registry);
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(conflicts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

fn resolve_file_block_names<
    E,
    P: crate::resource::PlaceholderKind,
    T: crate::resource::PlaceholderKind,
    D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
    B: BindingAddress,
>(
    parsed: &mut crate::parser::File<E, P, T, D, B>,
    registry: &SchemaRegistry,
) -> Vec<BlockNameConflict> {
    let mut conflicts = Vec::new();
    for resource in parsed.iter_all_resources_mut() {
        match resource {
            crate::parser::ResourceMut::Resource(resource) => {
                conflicts.extend(resolve_block_names_detailed(
                    std::slice::from_mut(resource),
                    registry,
                ));
            }
            crate::parser::ResourceMut::Deferred {
                id,
                attributes,
                declaration,
                authored_slots: _,
            } => {
                conflicts.extend(resolve_managed_attribute_block_names(
                    id,
                    attributes,
                    declaration,
                    None::<&IndexMap<String, Value<T, B>>>,
                    registry,
                ));
            }
            crate::parser::ResourceMut::DataSource(data_source) => {
                if let Some(schema) = registry.get_for_data_source(data_source) {
                    conflicts.extend(resolve_attribute_block_names(
                        &data_source.id,
                        &mut data_source.attributes,
                        &mut data_source.declaration,
                        None,
                        schema.schema(),
                    ));
                }
            }
            crate::parser::ResourceMut::LiveComposition(_) => {}
        }
    }
    conflicts
}

fn managed_resource_by_id<'a, E, D>(
    parsed: &'a crate::parser::File<
        E,
        ParserPlaceholder,
        ParserPlaceholder,
        D,
        RelativeBindingName,
    >,
    id: &ResourceId,
) -> Option<&'a Resource<ModuleSource, ParserPlaceholder, RelativeBindingName>>
where
    D: crate::parser::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            RelativeBindingName,
        >,
{
    parsed
        .iter_all_resources()
        .find_map(|resource| match resource {
            crate::parser::ResourceRef::Resource(resource) if resource.id == *id => Some(resource),
            crate::parser::ResourceRef::Deferred {
                resource,
                deferred: _,
            } if resource.id() == id => Some(resource.as_resource()),
            crate::parser::ResourceRef::Resource(_)
            | crate::parser::ResourceRef::LiveComposition(_)
            | crate::parser::ResourceRef::DataSource(_)
            | crate::parser::ResourceRef::Deferred {
                resource: _,
                deferred: _,
            } => None,
        })
}

fn resolve_file_block_names_with_authored<E, D, A, AD>(
    parsed: &mut crate::parser::File<
        E,
        ParserPlaceholder,
        ParserPlaceholder,
        D,
        AbsoluteBindingAddress,
    >,
    authored: &crate::parser::File<
        A,
        ParserPlaceholder,
        ParserPlaceholder,
        AD,
        RelativeBindingName,
    >,
    registry: &SchemaRegistry,
) -> Vec<BlockNameConflict>
where
    D: crate::parser::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        >,
    AD: crate::parser::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            RelativeBindingName,
        >,
{
    let mut conflicts = Vec::new();
    for resource in parsed.iter_all_resources_mut() {
        match resource {
            crate::parser::ResourceMut::Resource(resource) => {
                let authored_resources = managed_resource_by_id(authored, &resource.id)
                    .map(std::slice::from_ref)
                    .unwrap_or_default();
                conflicts.extend(resolve_block_names_detailed_with_authored(
                    std::slice::from_mut(resource),
                    authored_resources,
                    registry,
                ));
            }
            crate::parser::ResourceMut::Deferred {
                id,
                attributes,
                declaration,
                authored_slots: _,
            } => {
                let authored_attributes =
                    managed_resource_by_id(authored, id).map(|resource| &resource.attributes);
                conflicts.extend(resolve_managed_attribute_block_names(
                    id,
                    attributes,
                    declaration,
                    authored_attributes,
                    registry,
                ));
            }
            crate::parser::ResourceMut::DataSource(data_source) => {
                if let Some(schema) = registry.get_for_data_source(data_source) {
                    let authored_attributes = authored
                        .data_sources
                        .iter()
                        .find(|candidate| candidate.id == data_source.id)
                        .map(|candidate| &candidate.attributes);
                    conflicts.extend(resolve_attribute_block_names_with_authored(
                        &data_source.id,
                        &mut data_source.attributes,
                        &mut data_source.declaration,
                        authored_attributes,
                        schema.schema(),
                    ));
                }
            }
            crate::parser::ResourceMut::LiveComposition(_) => {}
        }
    }
    conflicts
}

/// Resolve block names in one evaluated file, including deferred-for
/// templates that can materialize after refresh.
pub fn resolve_file_block_names_with_schemas<
    E,
    P: crate::resource::PlaceholderKind,
    T: crate::resource::PlaceholderKind,
    D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
    B: BindingAddress,
>(
    parsed: &mut crate::parser::File<E, P, T, D, B>,
    registry: &SchemaRegistry,
) -> Result<(), Vec<BlockNameConflict>> {
    let conflicts = resolve_file_block_names(parsed, registry);
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(conflicts)
    }
}

/// Resolve block names in an evaluated configuration and its authored
/// snapshot in one schema-aware operation.
///
/// This raw primitive returns plain values and carries no pairing guarantee.
/// Only carina-cli's validated-wiring transition may mint its canonical
/// resource pair from these values.
pub type ParserStageBlockNameResolution<E, D> = (
    crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, AbsoluteBindingAddress>,
    Vec<Resource<ModuleSource, ParserPlaceholder, AbsoluteBindingAddress>>,
);

pub fn resolve_config_block_names<E, D>(
    mut parsed: crate::parser::File<
        E,
        ParserPlaceholder,
        ParserPlaceholder,
        D,
        AbsoluteBindingAddress,
    >,
    unresolved: UnresolvedConfigSnapshot,
    registry: &SchemaRegistry,
) -> Result<ParserStageBlockNameResolution<E, D>, Vec<BlockNameConflict>>
where
    D: crate::parser::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        >,
{
    let mut unresolved = unresolved.into_inner();
    let mut conflicts = resolve_file_block_names_with_authored(&mut parsed, &unresolved, registry);
    let mut seen = conflicts.iter().cloned().collect::<HashSet<_>>();
    for conflict in resolve_file_block_names(&mut unresolved, registry) {
        if seen.insert(conflict.clone()) {
            conflicts.push(conflict);
        }
    }
    if conflicts.is_empty() {
        let unresolved = crate::module_resolver::expand_root_directory_file(unresolved).resources;
        Ok((parsed, unresolved))
    } else {
        Err(conflicts)
    }
}

/// Provider-agnostic types only. AWS-specific types (arn, aws_resource_id,
/// availability_zone, etc.) belong in provider crates.
/// See carina-provider-awscc/src/schemas/generated/mod.rs for AWS types.
pub mod types {
    use super::*;

    // Cache core declarations so provider admission can recognize reuse of
    // these constructors by validator identity, including after wire decoding.
    // Arbitrary callbacks cannot be compared by their behavior.
    /// Positive integer type
    pub fn positive_int() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_int_with_validator(
                TypeIdentity::bare("PositiveInt"),
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::Int(n)) = value {
                        if *n > 0 {
                            Ok(())
                        } else {
                            Err(("Value must be positive".to_string()).into())
                        }
                    } else {
                        Err(("Expected integer".to_string()).into())
                    }
                }),
            )
        })
        .clone()
    }

    /// IPv4 CIDR block type (e.g., "10.0.0.0/16")
    pub fn ipv4_cidr() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("Ipv4Cidr"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_ipv4_cidr(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// IPv4 address type (e.g., "10.0.1.5", "192.168.0.1")
    pub fn ipv4_address() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("Ipv4Address"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_ipv4_address(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// IPv6 address type (e.g., "2001:db8::1", "::1")
    pub fn ipv6_address() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("Ipv6Address"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_ipv6_address(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// IPv6 CIDR block type (e.g., "2001:db8::/32", "::/0")
    pub fn ipv6_cidr() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("Ipv6Cidr"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_ipv6_cidr(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// CIDR block type that accepts both IPv4 and IPv6 (e.g., "10.0.0.0/16" or "2001:db8::/32")
    pub fn cidr() -> AttributeType {
        AttributeType::union(vec![ipv4_cidr(), ipv6_cidr()])
    }

    /// Email address type (RFC 5322-ish lightweight validation).
    ///
    /// Validation is intentionally pragmatic, not a full RFC 5322 parser:
    /// requires a non-empty local part, a single `@`, and a domain that
    /// contains at least one dot with non-empty labels.
    pub fn email() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("Email"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_email(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// DNS domain name (e.g., "example.com", "EXAMPLE.Com.").
    ///
    /// Requires at least two ASCII letter/digit/hyphen labels of 1–63 characters,
    /// with no leading or trailing hyphens. Allows one trailing dot, excluded
    /// from the 253-character name limit. Wildcards and underscores are rejected,
    /// so this type is unsuitable for Route53 record names such as
    /// `_acme-challenge` or `_dmarc`. Punycode and numeric labels (including a
    /// numeric last label and dotted-IPv4-looking strings) are accepted,
    /// deliberately matching ACM's domain-name regex.
    pub fn domain_name() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("DomainName"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_domain_name(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// DNS domain name with an optional leftmost wildcard (e.g., "*.example.com").
    ///
    /// Accepts everything [`domain_name`] accepts, plus a single `*.` prefix.
    /// The full name, including `*.` but excluding one trailing dot, must be at
    /// most 253 characters. After removing `*.`, the remaining labels must
    /// satisfy [`domain_name`].
    pub fn wildcard_domain_name() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("WildcardDomainName"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_wildcard_domain_name(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// Absolute HTTPS URL with a DNS, IPv4, or bracketed IPv6 host.
    ///
    /// Requires the lowercase `https://` scheme and forbids userinfo, whitespace,
    /// and control characters. An optional decimal port must be in `1..=65535`.
    /// Paths, queries, and fragments use ASCII URL characters or percent escapes.
    /// Single-label hosts such as `localhost` and trailing-dot FQDNs are
    /// accepted; the host has no 253-character cap. A decimal or `0x`/`0X` hex
    /// last label (including bare `0x`/`0X`) requires canonical dotted-quad IPv4.
    /// Length caps and restrictions on ports or queries belong to attributes.
    /// RFC 6570 templates such as
    /// `{proxy}` are rejected, so this type is unsuitable for API Gateway HTTP
    /// integration URIs that contain templates.
    ///
    /// ```
    /// # use carina_core::schema::validate_https_url;
    /// assert!(validate_https_url("https://example.com").is_ok());
    /// assert!(validate_https_url("https://[2001:db8::1]:8443/keys?q=1#key").is_ok());
    /// assert!(validate_https_url("http://example.com").is_err());
    /// assert!(validate_https_url("https://user@example.com").is_err());
    /// ```
    pub fn https_url() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("HttpsUrl"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_https_url(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// HTTP response status code restricted to 2XX/4XX/5XX (3-digit string).
    ///
    /// Informational (1XX) and redirect (3XX) codes are excluded by design —
    /// this matches the constraint AWS documents for ELBv2 fixed-response
    /// actions. A future generic `http_status_code()` covering 1XX–5XX can be
    /// added as a sibling if a non-restricted consumer appears.
    pub fn http_response_status_code() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("HttpResponseStatusCode"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_http_response_status_code(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// ELBv2 redirect protocol restricted to `HTTP`, `HTTPS`, or `#{protocol}`.
    ///
    /// ```
    /// # use carina_core::schema::validate_redirect_protocol;
    /// assert!(validate_redirect_protocol("HTTPS").is_ok());
    /// assert!(validate_redirect_protocol("#{protocol}").is_ok());
    /// assert!(validate_redirect_protocol("#{path}").is_err());
    /// ```
    pub fn redirect_protocol() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("RedirectProtocol"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_redirect_protocol(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// ELBv2 redirect host, including wildcards and `#{host}`.
    ///
    /// ```
    /// # use carina_core::schema::validate_redirect_host;
    /// assert!(validate_redirect_host("example.com").is_ok());
    /// assert!(validate_redirect_host("#{path}").is_err());
    /// ```
    pub fn redirect_host() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("RedirectHost"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_redirect_host(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// ELBv2 redirect port restricted to `1..=65535` or `#{port}`.
    ///
    /// ```
    /// # use carina_core::schema::validate_redirect_port;
    /// assert!(validate_redirect_port("443").is_ok());
    /// assert!(validate_redirect_port("#{path}").is_err());
    /// ```
    pub fn redirect_port() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("RedirectPort"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_redirect_port(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// ELBv2 redirect path, including wildcards and ELBv2 redirect placeholders.
    ///
    /// ```
    /// # use carina_core::schema::validate_redirect_path;
    /// assert!(validate_redirect_path("/#{host}/#{path}").is_ok());
    /// assert!(validate_redirect_path("relative").is_err());
    /// ```
    pub fn redirect_path() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("RedirectPath"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_redirect_path(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }

    /// ELBv2 redirect query string, including ELBv2 redirect placeholders.
    ///
    /// ```
    /// # use carina_core::schema::validate_redirect_query;
    /// assert!(validate_redirect_query("next=#{path}&q=#{query}").is_ok());
    /// assert!(validate_redirect_query(&"a".repeat(129)).is_err());
    /// ```
    pub fn redirect_query() -> AttributeType {
        static TYPE: OnceLock<AttributeType> = OnceLock::new();
        TYPE.get_or_init(|| {
            AttributeType::refined_string_with_validator(
                TypeIdentity::bare("RedirectQuery"),
                None,
                None,
                legacy_validator(|value| {
                    if let Value::Concrete(ConcreteValue::String(s)) = value {
                        validate_redirect_query(s.expose_plaintext()).map_err(Into::into)
                    } else {
                        Err(("Expected string".to_string()).into())
                    }
                }),
                None,
            )
        })
        .clone()
    }
}

/// Primitive shape attached to an identified refinement.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum RefinedScalarKind {
    String,
    Int,
    Float,
}

impl fmt::Display for RefinedScalarKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::String => "String",
            Self::Int => "Int",
            Self::Float => "Float",
        })
    }
}

impl RefinedScalarKind {
    /// Scalar identity comparison for canonical enum values. This does not
    /// construct annotation evidence; annotations materialize their witness.
    pub(crate) fn identified_type<R: PatternForm>(
        self,
        identity: TypeIdentity,
    ) -> PatternAttributeType<R> {
        match self {
            Self::String => PatternAttributeType::refined_string(Some(identity), None, None, None),
            Self::Int => PatternAttributeType::refined_int(Some(identity), None),
            Self::Float => PatternAttributeType::refined_float(Some(identity), None),
        }
    }
}

/// Shared inclusive interval spelling for schema diagnostics and hover metadata.
pub fn format_refinement_bounds<T: fmt::Display>((min, max): (Option<T>, Option<T>)) -> String {
    match (min, max) {
        (Some(min), Some(max)) => format!("{min}..={max}"),
        (Some(min), None) => format!("{min}..unbounded"),
        (None, Some(max)) => format!("unbounded..={max}"),
        (None, None) => "unbounded".into(),
    }
}

impl<R: PatternForm> PatternAttributeType<R> {
    pub(crate) fn identity_patterns(&self) -> BTreeSet<&PatternSpec> {
        match &self.kind {
            AttrTypeKind::String {
                identity_layer:
                    StringIdentityLayer {
                        binding,
                        pattern,
                        length: _,
                        to_dsl: _,
                    },
                member_layer: _,
            } => {
                let mut patterns: BTreeSet<_> =
                    pattern.as_ref().map(AsRef::as_ref).into_iter().collect();
                if let Some(annotation) = binding.annotation() {
                    patterns.extend(annotation.owner_patterns().map(AsRef::as_ref));
                }
                patterns
            }
            AttrTypeKind::Reference {
                identity: _,
                pattern,
                length: _,
            } => pattern.as_ref().map(AsRef::as_ref).into_iter().collect(),
            _ => BTreeSet::new(),
        }
    }
    fn scalar_diagnostic_name(&self) -> String {
        let mut constraints = Vec::new();
        match &self.kind {
            AttrTypeKind::String {
                identity_layer:
                    StringIdentityLayer {
                        binding: _,
                        pattern: _,
                        length,
                        ..
                    },
                member_layer,
            } => {
                constraints.push(format!(
                    "length {}",
                    format_refinement_bounds(length.unwrap_or_default())
                ));
                for pattern in self.identity_patterns() {
                    constraints.push(format!(
                        "pattern {}",
                        PatternSpecDisplay::new(pattern).quoted()
                    ));
                }
                if let Some(pattern) = &member_layer.pattern {
                    constraints.push(format!(
                        "member pattern {}",
                        PatternSpecDisplay::new(pattern.as_ref()).quoted()
                    ));
                }
                if member_layer.length.is_some() {
                    constraints.push(format!(
                        "member length {}",
                        format_refinement_bounds(member_layer.length.unwrap_or_default())
                    ));
                }
            }
            AttrTypeKind::Reference {
                pattern, length, ..
            } => {
                constraints.push(format!(
                    "length {}",
                    format_refinement_bounds(length.unwrap_or_default())
                ));
                if let Some(pattern) = pattern {
                    constraints.push(format!(
                        "pattern {}",
                        PatternSpecDisplay::new(pattern.as_ref()).quoted()
                    ));
                }
            }
            AttrTypeKind::Int {
                identity_layer: IntIdentityLayer { binding: _, range },
                member_layer:
                    IntMemberConstraints {
                        range: member_range,
                    },
            } => {
                constraints.push(format!(
                    "range {}",
                    format_refinement_bounds(range.unwrap_or_default())
                ));
                if member_range.is_some() {
                    constraints.push(format!(
                        "member range {}",
                        format_refinement_bounds(member_range.unwrap_or_default())
                    ));
                }
            }
            AttrTypeKind::Float { range, .. } => constraints.push(format!(
                "range {}",
                format_refinement_bounds(range.unwrap_or_default())
            )),
            AttrTypeKind::Enum { base, values, .. } => {
                let values = values.as_ref().map_or_else(
                    || "any".into(),
                    |values| {
                        format!(
                            "[{}]",
                            values
                                .iter()
                                .map(|value| display_string_literal(value))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    },
                );
                return format!(
                    "{} ({}, values: {})",
                    self.type_name(),
                    base.scalar_diagnostic_name(),
                    values
                );
            }
            _ => return self.type_name(),
        }
        if self.has_empty_scalar_intersection() {
            constraints.push("empty intersection".into());
        }
        format!("{} ({})", self.type_name(), constraints.join(", "))
    }

    pub(crate) fn has_empty_scalar_intersection(&self) -> bool {
        match &self.kind {
            AttrTypeKind::String {
                identity_layer: StringIdentityLayer { binding, .. },
                ..
            }
            | AttrTypeKind::Int {
                identity_layer: IntIdentityLayer { binding, .. },
                ..
            }
            | AttrTypeKind::Float { binding, .. } => binding
                .annotation()
                .is_some_and(crate::parser::ResolvedSchemaType::has_empty_intersection),
            _ => false,
        }
    }
}

/// Constructor-backed declarations for every core-owned refinement.
/// Parser recognition, static lifting, provider admission, and validator
/// reconstruction all derive from these declarations.
pub fn builtin_type_registry() -> &'static HashMap<TypeIdentity, CompiledAttributeType> {
    static REGISTRY: OnceLock<HashMap<TypeIdentity, CompiledAttributeType>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let drafts = [
            types::positive_int(),
            types::ipv4_cidr(),
            types::ipv4_address(),
            types::ipv6_address(),
            types::ipv6_cidr(),
            types::email(),
            types::domain_name(),
            types::wildcard_domain_name(),
            types::https_url(),
            types::http_response_status_code(),
            types::redirect_protocol(),
            types::redirect_host(),
            types::redirect_port(),
            types::redirect_path(),
            types::redirect_query(),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, declaration)| (index.to_string(), declaration))
        .collect();
        ValidatedConfigSchema::validate(drafts)
            .expect("built-in declarations must pass schema admission")
            .attribute_types
            .into_values()
            .map(|declaration| {
                let identity = crate::provider::identified_custom_type_identity(&declaration)
                    .expect("built-in must have an identity");
                (identity.clone(), declaration.attr_type)
            })
            .collect()
    })
}

fn builtin_identified_declarations()
-> &'static HashMap<TypeIdentity, IdentifiedDeclaration<'static>> {
    static DECLARATIONS: OnceLock<HashMap<TypeIdentity, IdentifiedDeclaration<'static>>> =
        OnceLock::new();
    DECLARATIONS.get_or_init(|| {
        let mut declarations = HashMap::new();
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: fixed consistent builtin declarations have no competing definitions
        for builtin in builtin_type_registry().values() {
            visit_identified_declarations(builtin, (), &mut |declaration, ()| {
                declarations.insert(declaration.identity().clone(), declaration);
            });
        }
        declarations
    })
}

fn same_builtin_declaration(
    declaration: &IdentifiedDeclaration<'_>,
    builtin: &IdentifiedDeclaration<'_>,
) -> bool {
    let (declaration, builtin) = match (declaration.definition(), builtin.definition()) {
        (IdentityDefinition::Scalar(declaration), IdentityDefinition::Scalar(builtin)) => {
            (*declaration, *builtin)
        }
        (
            IdentityDefinition::Scalar(_),
            IdentityDefinition::Reference(_)
            | IdentityDefinition::Enum {
                base: _,
                values: _,
                dsl_aliases: _,
                to_dsl: _,
            },
        )
        | (
            IdentityDefinition::Reference(_)
            | IdentityDefinition::Enum {
                base: _,
                values: _,
                dsl_aliases: _,
                to_dsl: _,
            },
            IdentityDefinition::Scalar(_)
            | IdentityDefinition::Reference(_)
            | IdentityDefinition::Enum {
                base: _,
                values: _,
                dsl_aliases: _,
                to_dsl: _,
            },
        ) => return false,
    };
    if !declaration.agrees_with(builtin) {
        return false;
    }
    match (declaration.callback(), builtin.callback()) {
        (Some(actual), Some(expected)) => Arc::ptr_eq(actual, expected),
        (None, None) | (Some(_), None) | (None, Some(_)) => false,
    }
}

/// Return the validators for every core-owned identified refinement.
///
/// Derived from [`builtin_type_registry`], alongside the DSL declarations in
/// [`crate::parser::builtin_bare_custom_types`], so construction, static lifting,
/// and process-boundary reconstruction share one set of core types.
pub fn builtin_validator_registry()
-> &'static HashMap<(RefinedScalarKind, TypeIdentity), CustomValidator> {
    static REGISTRY: OnceLock<HashMap<(RefinedScalarKind, TypeIdentity), CustomValidator>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut validators = HashMap::new();
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: builtin validators have unique scalar identities
        for attr_type in builtin_type_registry().values() {
            let (kind, binding) = match &attr_type.kind {
                AttrTypeKind::UnloadedSchemaType(_) => {
                    unreachable!("built-ins carry scalar declarations")
                }
                AttrTypeKind::String {
                    identity_layer: StringIdentityLayer { binding, .. },
                    ..
                } => (RefinedScalarKind::String, binding),
                AttrTypeKind::Int {
                    identity_layer: IntIdentityLayer { binding, .. },
                    ..
                } => (RefinedScalarKind::Int, binding),
                AttrTypeKind::Float { binding, .. } => (RefinedScalarKind::Float, binding),
                _ => continue,
            };
            if let Some((identity, callback)) = binding.validator_parts() {
                validators.insert((kind, identity.clone()), callback.clone());
            }
        }
        validators
    })
}

pub fn builtin_validator(
    kind: RefinedScalarKind,
    identity: &TypeIdentity,
) -> Option<CustomValidator> {
    builtin_validator_registry()
        .get(&(kind, identity.clone()))
        .cloned()
}

/// Validate an IPv4 address (e.g., "10.0.1.5", "192.168.0.1")
pub fn validate_ipv4_address(ip: &str) -> Result<(), String> {
    let octets: Vec<&str> = ip.split('.').collect();
    if octets.len() != 4 {
        return Err(format!(
            "Invalid IPv4 address {}: expected 4 octets",
            display_string_literal(ip)
        ));
    }

    for octet in &octets {
        match octet.parse::<u8>() {
            Ok(_) => {}
            Err(_) => {
                return Err(format!(
                    "Invalid octet {} in IPv4 address: must be 0-255",
                    display_string_literal(octet)
                ));
            }
        }
    }

    Ok(())
}

/// Validate IPv4 CIDR block format (e.g., "10.0.0.0/16")
pub fn validate_ipv4_cidr(cidr: &str) -> Result<(), String> {
    let parts: Vec<&str> = cidr.split('/').collect();
    if parts.len() != 2 {
        return Err(format!(
            "Invalid CIDR format {}: expected IP/prefix",
            display_string_literal(cidr)
        ));
    }

    let ip = parts[0];
    let prefix = parts[1];

    // Validate IP address
    validate_ipv4_address(ip)?;

    // Validate prefix length
    match prefix.parse::<u8>() {
        Ok(p) if p <= 32 => Ok(()),
        Ok(p) => Err(format!(
            "Invalid prefix length {}: must be 0-32",
            display_string_literal(&p.to_string())
        )),
        Err(_) => Err(format!(
            "Invalid prefix length {}: must be a number",
            display_string_literal(prefix)
        )),
    }
}

/// Validate IPv6 CIDR block format (e.g., "2001:db8::/32", "::/0")
pub fn validate_ipv6_cidr(cidr: &str) -> Result<(), String> {
    let parts: Vec<&str> = cidr.split('/').collect();
    if parts.len() != 2 {
        return Err(format!(
            "Invalid IPv6 CIDR format {}: expected address/prefix",
            display_string_literal(cidr)
        ));
    }

    let addr = parts[0];
    let prefix = parts[1];

    // Validate IPv6 address
    validate_ipv6_address(addr)?;

    // Validate prefix length (0-128)
    match prefix.parse::<u8>() {
        Ok(p) if p <= 128 => Ok(()),
        Ok(p) => Err(format!(
            "Invalid IPv6 prefix length {}: must be 0-128",
            display_string_literal(&p.to_string())
        )),
        Err(_) => Err(format!(
            "Invalid IPv6 prefix length {}: must be a number",
            display_string_literal(prefix)
        )),
    }
}

/// Validate an IPv6 address (supports `::` shorthand)
pub fn validate_ipv6_address(addr: &str) -> Result<(), String> {
    if addr.is_empty() {
        return Err("Empty IPv6 address".to_string());
    }

    // Handle :: shorthand
    if addr.contains("::") {
        let halves: Vec<&str> = addr.splitn(2, "::").collect();
        if halves.len() != 2 {
            return Err(format!(
                "Invalid IPv6 address {}: malformed '::'",
                display_string_literal(addr)
            ));
        }

        // Check for multiple ::
        if halves[1].contains("::") {
            return Err(format!(
                "Invalid IPv6 address {}: only one '::' allowed",
                display_string_literal(addr)
            ));
        }

        let left_groups: Vec<&str> = if halves[0].is_empty() {
            vec![]
        } else {
            halves[0].split(':').collect()
        };
        let right_groups: Vec<&str> = if halves[1].is_empty() {
            vec![]
        } else {
            halves[1].split(':').collect()
        };

        let total = left_groups.len() + right_groups.len();
        if total > 7 {
            return Err(format!(
                "Invalid IPv6 address {}: too many groups with '::'",
                display_string_literal(addr)
            ));
        }

        for group in left_groups.iter().chain(right_groups.iter()) {
            validate_ipv6_group(group, addr)?;
        }
    } else {
        let groups: Vec<&str> = addr.split(':').collect();
        if groups.len() != 8 {
            return Err(format!(
                "Invalid IPv6 address {}: expected 8 groups, got {}",
                display_string_literal(addr),
                groups.len()
            ));
        }
        for group in &groups {
            validate_ipv6_group(group, addr)?;
        }
    }

    Ok(())
}

/// Validate an email address using a pragmatic, RFC 5322-ish lightweight check.
///
/// Requirements:
/// - Exactly one `@` separator
/// - Non-empty local part (no whitespace)
/// - Non-empty domain containing at least one `.`
/// - Every dot-separated domain label is non-empty (no leading/trailing dot,
///   no consecutive dots) and free of whitespace
///
/// This is intentionally not a full RFC 5322 parser; it catches the common
/// formatting mistakes without rejecting unusual-but-valid addresses.
pub fn validate_email(email: &str) -> Result<(), String> {
    if email.is_empty() {
        return Err("Empty email address".to_string());
    }

    let parts: Vec<&str> = email.split('@').collect();
    if parts.len() != 2 {
        return Err(format!(
            "Invalid email {}: expected exactly one '@'",
            display_string_literal(email)
        ));
    }

    let local = parts[0];
    let domain = parts[1];

    if local.is_empty() {
        return Err(format!(
            "Invalid email {}: empty local part",
            display_string_literal(email)
        ));
    }
    if local.chars().any(char::is_whitespace) {
        return Err(format!(
            "Invalid email {}: local part contains whitespace",
            display_string_literal(email)
        ));
    }

    if domain.is_empty() {
        return Err(format!(
            "Invalid email {}: empty domain",
            display_string_literal(email)
        ));
    }
    if !domain.contains('.') {
        return Err(format!(
            "Invalid email {}: domain must contain at least one dot",
            display_string_literal(email)
        ));
    }

    for label in domain.split('.') {
        if label.is_empty() {
            return Err(format!(
                "Invalid email {}: domain has empty label",
                display_string_literal(email)
            ));
        }
        if label.chars().any(char::is_whitespace) {
            return Err(format!(
                "Invalid email {}: domain label contains whitespace",
                display_string_literal(email)
            ));
        }
    }

    Ok(())
}

/// Validate a DNS domain name with at least two labels.
///
/// Each label contains 1–63 ASCII letters, digits, or hyphens, with no leading
/// or trailing hyphen. Uppercase letters and a single trailing dot are accepted.
/// The name excluding that dot must be at most 253 characters. Wildcards,
/// underscores, empty labels, whitespace, and non-ASCII characters are rejected.
/// This excludes Route53 record names such as `_acme-challenge` and `_dmarc`.
/// Punycode is accepted. Numeric labels, including a numeric last label and
/// dotted-IPv4-looking strings, are deliberately accepted to match ACM's regex.
///
/// ```
/// # use carina_core::schema::validate_domain_name;
/// assert!(validate_domain_name("example.com").is_ok());
/// assert!(validate_domain_name("EXAMPLE.Com.").is_ok());
/// assert!(validate_domain_name("*.example.com").is_err());
/// assert!(validate_domain_name("localhost").is_err());
/// ```
pub fn validate_domain_name(name: &str) -> Result<(), String> {
    validate_domain_name_syntax(name, false).map_err(|error| {
        format!(
            "Invalid domain name {}: {error}",
            display_string_literal(name)
        )
    })
}

fn validate_domain_name_syntax(name: &str, allow_wildcard: bool) -> Result<(), String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.len() > 253 {
        return Err(
            "Domain name must be at most 253 characters excluding a trailing dot".to_string(),
        );
    }
    let name = if allow_wildcard {
        name.strip_prefix("*.").unwrap_or(name)
    } else {
        name
    };
    if !name.contains('.') {
        return Err("Domain name must contain at least two labels".to_string());
    }
    validate_dns_labels(name)
}

/// Validate a [`DomainName`](types::domain_name) with an optional `*.` prefix.
///
/// A wildcard must be the entire leftmost label. The full name, including `*.`
/// but excluding one trailing dot, must be at most 253 characters. After
/// removing `*.`, the remaining labels must satisfy [`validate_domain_name`].
///
/// ```
/// # use carina_core::schema::validate_wildcard_domain_name;
/// assert!(validate_wildcard_domain_name("example.com").is_ok());
/// assert!(validate_wildcard_domain_name("*.EXAMPLE.Com.").is_ok());
/// assert!(validate_wildcard_domain_name("a.*.com").is_err());
/// assert!(validate_wildcard_domain_name("*.com").is_err());
/// ```
pub fn validate_wildcard_domain_name(name: &str) -> Result<(), String> {
    validate_domain_name_syntax(name, true).map_err(|error| {
        format!(
            "Invalid wildcard domain name {}: {error}",
            display_string_literal(name)
        )
    })
}

fn validate_dns_labels(name: &str) -> Result<(), String> {
    for label in name.split('.') {
        if !(1..=63).contains(&label.len())
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("DNS labels must contain 1–63 ASCII letters, digits, or hyphens and cannot start or end with a hyphen".to_string());
        }
    }
    Ok(())
}

/// Validate an absolute URL with the lowercase `https://` scheme.
///
/// DNS labels contain 1–63 ASCII letters, digits, or hyphens, with no leading or
/// trailing hyphen. Single-label hosts such as `localhost` and trailing-dot
/// FQDNs such as `example.com.` are allowed; the host has no 253-character cap.
/// Following WHATWG's "ends in a number" rule, a last label of decimal digits
/// or `0x`/`0X` followed by zero or more hex digits requires canonical dotted-quad
/// IPv4. IPv6 literals must be bracketed and cannot contain a zone identifier.
/// An optional port is decimal and in `1..=65535` (leading zeros are allowed).
///
/// Optional path, query, and fragment follow RFC 3986 character and percent-escape
/// syntax. Literal whitespace and control characters are rejected everywhere;
/// percent-encoded bytes are not decoded. No overall length limit is imposed.
/// RFC 6570 templates such as `{proxy}` are rejected, so this type is unsuitable
/// for API Gateway HTTP integration URIs that contain templates.
pub fn validate_https_url(url: &str) -> Result<(), String> {
    validate_https_url_syntax(url)
        .map_err(|error| format!("Invalid HTTPS URL {}: {error}", display_string_literal(url)))
}

fn validate_https_url_syntax(url: &str) -> Result<(), String> {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("HTTPS URL must not contain whitespace or control characters".to_string());
    }
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "Expected an absolute URL starting with lowercase https://".to_string())?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(authority_end);
    if authority.contains('@') {
        return Err("HTTPS URL must not contain userinfo".to_string());
    }

    let port = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after_host) = bracketed
            .split_once(']')
            .ok_or_else(|| "HTTPS URL IPv6 host must have a closing bracket".to_string())?;
        host.parse::<std::net::Ipv6Addr>()
            .map_err(|_| "HTTPS URL has an invalid IPv6 host".to_string())?;
        if after_host.is_empty() {
            None
        } else {
            Some(after_host.strip_prefix(':').ok_or_else(|| {
                "HTTPS URL allows only a port after the bracketed host".to_string()
            })?)
        }
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)));
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.is_empty() {
            return Err("HTTPS URL must have a host".to_string());
        }
        let last_label = host.rsplit('.').next().unwrap_or(host);
        let ends_in_a_number = (!last_label.is_empty()
            && last_label.bytes().all(|b| b.is_ascii_digit()))
            || last_label
                .strip_prefix("0x")
                .or_else(|| last_label.strip_prefix("0X"))
                .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()));
        if ends_in_a_number {
            host.parse::<std::net::Ipv4Addr>()
                .map_err(|_| "HTTPS URL has an invalid IPv4 host".to_string())?;
        } else {
            validate_dns_labels(host).map_err(|error| format!("HTTPS URL host: {error}"))?;
        }
        port
    };

    if let Some(port) = port
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || !port.parse::<u16>().is_ok_and(|n| n > 0))
    {
        return Err("HTTPS URL port must be a decimal integer in 1..=65535".to_string());
    }

    let (path_and_query, fragment) = suffix.split_once('#').unwrap_or((suffix, ""));
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    if !valid_https_url_component(path, false)
        || !valid_https_url_component(query, true)
        || !valid_https_url_component(fragment, true)
    {
        return Err(
            "HTTPS URL path, query, and fragment must use URL characters and valid percent escapes"
                .to_string(),
        );
    }
    Ok(())
}

fn valid_https_url_component(component: &str, allow_question_mark: bool) -> bool {
    let mut bytes = component.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            if !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
                || !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
            {
                return false;
            }
        } else if !(byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
            )
            || (allow_question_mark && byte == b'?'))
        {
            return false;
        }
    }
    true
}

/// Validate a 3-digit HTTP response status code restricted to 2XX/4XX/5XX.
pub fn validate_http_response_status_code(code: &str) -> Result<(), String> {
    if code.len() != 3 {
        return Err(format!(
            "must be exactly 3 digits, got {} characters",
            code.len()
        ));
    }
    if !code.chars().all(|c| c.is_ascii_digit()) {
        return Err("must contain only digits".to_string());
    }
    let first = code.chars().next().expect("length checked above");
    if !matches!(first, '2' | '4' | '5') {
        return Err(format!(
            "must start with 2, 4, or 5 (got {})",
            display_string_literal(&first.to_string())
        ));
    }
    Ok(())
}

/// Validate an ELBv2 redirect protocol value.
pub fn validate_redirect_protocol(protocol: &str) -> Result<(), String> {
    if matches!(protocol, "HTTP" | "HTTPS" | "#{protocol}") {
        return Ok(());
    }
    Err(format!(
        "Invalid redirect protocol {}: expected HTTP, HTTPS, or #{{protocol}}",
        display_string_literal(protocol)
    ))
}

/// Validate an ELBv2 redirect host value.
pub fn validate_redirect_host(host: &str) -> Result<(), String> {
    validate_char_length(host, 1, 128, "redirect host")?;
    validate_known_placeholders(host, &["#{host}"], "redirect host")
}

/// Validate an ELBv2 redirect port value.
pub fn validate_redirect_port(port: &str) -> Result<(), String> {
    if port == "#{port}" {
        return Ok(());
    }
    if port.starts_with('+') || (port.len() > 1 && port.starts_with('0')) {
        return Err(format!(
            "Invalid redirect port {}: expected decimal integer or #{{port}}",
            display_string_literal(port)
        ));
    }
    match port.parse::<u32>() {
        Ok(value) if (1..=65535).contains(&value) => Ok(()),
        Ok(value) => Err(format!(
            "Invalid redirect port {}: expected 1..=65535, got {value}",
            display_string_literal(port)
        )),
        Err(_) => Err(format!(
            "Invalid redirect port {}: expected decimal integer or #{{port}}",
            display_string_literal(port)
        )),
    }
}

/// Validate an ELBv2 redirect path value.
pub fn validate_redirect_path(path: &str) -> Result<(), String> {
    validate_char_length(path, 1, 128, "redirect path")?;
    if !path.starts_with('/') {
        return Err("Invalid redirect path: must start with '/'".to_string());
    }
    let placeholders = ["#{host}", "#{port}", "#{path}"];
    validate_known_placeholders(path, &placeholders, "redirect path")
}

/// Validate an ELBv2 redirect query value.
pub fn validate_redirect_query(query: &str) -> Result<(), String> {
    validate_char_length(query, 0, 128, "redirect query")?;
    validate_known_placeholders(
        query,
        &["#{protocol}", "#{host}", "#{port}", "#{path}", "#{query}"],
        "redirect query",
    )
}

fn validate_char_length(value: &str, min: usize, max: usize, field: &str) -> Result<(), String> {
    let len = value.chars().count();
    if len < min || len > max {
        return Err(format!(
            "Invalid {field}: expected {min}..={max} characters, got {len}"
        ));
    }
    Ok(())
}

fn validate_known_placeholders(value: &str, allowed: &[&str], field: &str) -> Result<(), String> {
    let mut rest = value;
    while let Some(start) = rest.find("#{") {
        let candidate = &rest[start..];
        let Some(end) = candidate.find('}') else {
            return Err(format!("Invalid {field}: malformed placeholder"));
        };
        let placeholder = &candidate[..=end];
        if !allowed.contains(&placeholder) {
            return Err(format!(
                "Invalid {field}: placeholder {placeholder} is not allowed"
            ));
        }
        rest = &candidate[end + 1..];
    }
    Ok(())
}

/// Compute Levenshtein edit distance between two strings.
pub(crate) fn levenshtein_distance(a: &str, b: &str) -> usize {
    let a_len = a.chars().count();
    let b_len = b.chars().count();

    if a_len == 0 {
        return b_len;
    }
    if b_len == 0 {
        return a_len;
    }

    let mut prev: Vec<usize> = (0..=b_len).collect();
    let mut curr = vec![0; b_len + 1];

    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.chars().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            curr[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(curr[j] + 1);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[b_len]
}

/// Suggest the most similar field name, if one is close enough.
/// Equal distances prefer primary names over aliases, then the lexically
/// smallest name. Candidate iteration order never affects the result.
pub fn suggest_similar_name(unknown: &str, primary: &[&str], aliases: &[&str]) -> Option<String> {
    let max_distance = match unknown.len() {
        0..=2 => 1,
        3..=5 => 2,
        _ => 3,
    };

    primary
        .iter()
        .map(|name| (*name, 0))
        .chain(aliases.iter().map(|name| (*name, 1)))
        .map(|(name, tier)| (levenshtein_distance(unknown, name), tier, name))
        .filter(|(distance, _, _)| *distance <= max_distance)
        .min()
        .map(|(_, _, name)| name.to_string())
}

/// Validate a single IPv6 group (1-4 hex digits)
fn validate_ipv6_group(group: &str, addr: &str) -> Result<(), String> {
    if group.is_empty() || group.len() > 4 {
        return Err(format!(
            "Invalid IPv6 group {} in address {}: must be 1-4 hex digits",
            display_string_literal(group),
            display_string_literal(addr)
        ));
    }
    if !group.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "Invalid IPv6 group {} in address {}: must be hex digits",
            display_string_literal(group),
            display_string_literal(addr)
        ));
    }
    Ok(())
}

// --- SchemaRegistry ---

/// A validated resource schema inseparably paired with the provider owner
/// under which it was registered.
///
/// The fields and constructor are private: only [`SchemaRegistry`] lookups can
/// produce this routing capability. Callers therefore cannot walk one schema
/// while independently supplying another provider name to custom-type
/// validation.
///
/// Resolver-backed validation is deliberately unavailable on an unbound
/// witness, so callers cannot pair one provider's lookup with another
/// provider's schema:
///
/// ```compile_fail,E0624
/// use std::collections::HashMap;
/// use carina_core::schema::{ResourceSchema, no_lookup};
///
/// let schema = ResourceSchema::new("test.Widget").validate().unwrap();
/// let _ = schema.validate_with_origins_and_lookup(
///     &HashMap::new(),
///     &|_| false,
///     no_lookup(),
/// );
/// ```
///
/// An unbound witness also has no public structural-only validation shortcut:
///
/// ```compile_fail,E0624
/// use std::collections::HashMap;
/// use carina_core::schema::ResourceSchema;
///
/// let schema = ResourceSchema::new("test.Widget").validate().unwrap();
/// let _ = schema.validate(&HashMap::new());
/// ```
///
/// Nor can external callers install an approve-all lookup for provider config:
///
/// ```compile_fail,E0603
/// use carina_core::schema::no_lookup;
///
/// let _ = no_lookup();
/// ```
///
/// Resource attributes must enter admission with boundary evidence; an
/// owner-bound schema cannot decide their validity by itself.
///
/// ```compile_fail,E0599
/// use std::collections::HashMap;
/// use carina_core::{parser::CustomTypeResolver, resource::{AbsoluteBindingAddress, NoPlaceholder}, schema::OwnerBoundResourceSchema};
/// fn bypass(schema: OwnerBoundResourceSchema<'_>, resolver: &dyn CustomTypeResolver) {
///     let _ = schema.validate_with_resolver::<NoPlaceholder, AbsoluteBindingAddress>(&HashMap::new(), &|_| false, resolver);
/// }
/// ```
///
/// ```compile_fail,E0599
/// use std::collections::HashMap;
/// use carina_core::{parser::CustomTypeResolver, resource::{AbsoluteBindingAddress, NoPlaceholder}, schema::OwnerBoundResourceSchema};
/// fn bypass(schema: OwnerBoundResourceSchema<'_>, resolver: &dyn CustomTypeResolver) {
///     let _ = schema.validate_values_with_resolver::<NoPlaceholder, AbsoluteBindingAddress>(&HashMap::new(), &|_| false, resolver);
/// }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct OwnerBoundResourceSchema<'a> {
    owner: &'a SchemaTypeOwner,
    schema: &'a ValidatedResourceSchema,
    reference_forms: &'a ReferenceForms,
    assignability_edges: &'a [AssignabilityEdge],
}

impl<'a> OwnerBoundResourceSchema<'a> {
    pub(crate) fn new(
        owner: &'a SchemaTypeOwner,
        schema: &'a ValidatedResourceSchema,
        reference_forms: &'a ReferenceForms,
        assignability_edges: &'a [AssignabilityEdge],
    ) -> Self {
        Self {
            owner,
            schema,
            reference_forms,
            assignability_edges,
        }
    }

    pub fn owner(self) -> &'a str {
        let SchemaTypeOwner::Provider(owner) = self.owner;
        owner
    }

    pub fn schema_type_owner(self) -> &'a SchemaTypeOwner {
        self.owner
    }

    /// Bind an attribute sink to its registered provider owner and edge catalog.
    pub fn assignment_sink(
        self,
        attr: &'a CompiledAttributeType,
        catalog: &'a crate::parser::ProviderCustomTypes,
    ) -> AssignmentSink<'a, Compiled> {
        self.schema
            .as_schema()
            .type_in_schema(attr)
            .with_authority(catalog, SinkAuthority::Owner(self.owner))
    }

    pub fn schema(self) -> &'a ValidatedResourceSchema {
        self.schema
    }

    /// Resolve provider-visible directives against this registered schema.
    pub fn resolve_directives(
        self,
        directives: &crate::resource::Directives,
    ) -> crate::provider::ProviderDirectives {
        crate::provider::ProviderDirectives::resolve(
            directives,
            crate::resource::ProviderDirectiveSchema::Available(self.schema.as_schema()),
        )
    }

    /// Return the complete reference-form table declared by this schema's
    /// owner. Forms are provider-wide rather than per resource occurrence.
    pub fn reference_forms(self) -> &'a ReferenceForms {
        self.reference_forms
    }

    /// Return the explicit edges declared by this schema's provider owner.
    pub fn assignability_edges(self) -> &'a [AssignabilityEdge] {
        self.assignability_edges
    }
}

impl std::ops::Deref for OwnerBoundResourceSchema<'_> {
    type Target = ValidatedResourceSchema;

    fn deref(&self) -> &Self::Target {
        self.schema
    }
}

/// A registry that holds resource schemas keyed by `(provider, resource_type)`
/// and `SchemaKind`. The same `(provider, resource_type)` may have **two
/// independent entries** — a `Managed` one and a `DataSource` one — so that
/// a type like `aws.s3.Bucket` can be used both for new-resource creation
/// and for `read`-keyword lookup of existing infrastructure.
///
/// See `notes/specs/2026-05-02-resource-vs-data-source-design.md` (Decision 1-2).
#[derive(Debug, Clone, Default)]
pub struct SchemaRegistry {
    functions: BTreeMap<String, Vec<FunctionDeclaration<Compiled>>>,
    managed: BTreeMap<(SchemaTypeOwner, String), ValidatedResourceSchema>,
    data_sources: BTreeMap<(SchemaTypeOwner, String), ValidatedResourceSchema>,
    reference_forms: BTreeMap<String, ReferenceForms>,
    witness_backed_reference_forms: HashSet<String>,
    assignability_closures: BTreeMap<SchemaTypeOwner, AssignabilityClosure>,
}

/// Failure to combine owner-bound schema registry declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaRegistryError {
    ConflictingReferenceForms {
        owner: String,
        existing: ReferenceForms,
        incoming: ReferenceForms,
    },
    ConflictingAssignabilityEdges {
        owner: String,
    },
}

impl fmt::Display for SchemaRegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConflictingReferenceForms {
                owner,
                existing: _existing,
                incoming: _incoming,
            } => write!(
                formatter,
                "schema owner `{}` has conflicting witness-backed reference-form tables",
                DiagnosticText::new(owner)
            ),
            Self::ConflictingAssignabilityEdges { owner } => write!(
                formatter,
                "schema owner `{}` has conflicting witness-backed assignability edges",
                DiagnosticText::new(owner)
            ),
        }
    }
}

impl std::error::Error for SchemaRegistryError {}

enum ExistingResourceSchemas {
    Replace,
    Keep,
}

impl SchemaRegistry {
    pub fn functions(&self, provider: &str) -> Option<&[FunctionDeclaration<Compiled>]> {
        self.functions.get(provider).map(Vec::as_slice)
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Every registered owner has a complete, possibly empty edge declaration.
    /// Supplemental witnesses retain their authority without a runtime factory.
    pub(crate) fn assignability_closures(
        &self,
    ) -> &BTreeMap<SchemaTypeOwner, AssignabilityClosure> {
        &self.assignability_closures
    }

    /// Insert one validated schema for test fixtures that intentionally have
    /// no provider-wide reference forms.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn insert(&mut self, provider: impl Into<String>, schema: ValidatedResourceSchema) {
        let provider = provider.into();
        self.reference_forms.entry(provider.clone()).or_default();
        self.assignability_closures
            .entry(SchemaTypeOwner::Provider(provider.clone()))
            .or_default();
        let key = (
            SchemaTypeOwner::Provider(provider),
            schema.as_schema().resource_type.clone(),
        );
        match schema.as_schema().kind {
            SchemaKind::Resource => {
                self.managed.insert(key, schema);
            }
            SchemaKind::DataSource => {
                self.data_sources.insert(key, schema);
            }
        }
    }

    /// Insert every resource schema, reference-form table, and assignability
    /// closure from the same validated aggregate witness.
    pub fn insert_provider_witness(
        &mut self,
        provider: impl Into<String>,
        witness: &ValidatedProviderSchemaWitness,
    ) -> Result<(), SchemaRegistryError> {
        self.register_provider_witness(provider.into(), witness, ExistingResourceSchemas::Replace)
    }

    /// Add missing resources while retaining every provider-wide declaration
    /// from the complete validated witness. No partial witness is minted.
    pub fn supplement_provider_witness(
        &mut self,
        provider: impl Into<String>,
        witness: &ValidatedProviderSchemaWitness,
    ) -> Result<(), SchemaRegistryError> {
        self.register_provider_witness(provider.into(), witness, ExistingResourceSchemas::Keep)
    }

    fn register_provider_witness(
        &mut self,
        provider: String,
        witness: &ValidatedProviderSchemaWitness,
        resources: ExistingResourceSchemas,
    ) -> Result<(), SchemaRegistryError> {
        let incoming = witness.reference_forms();
        if self.witness_backed_reference_forms.contains(&provider)
            && let Some(existing) = self.reference_forms.get(&provider)
            && existing != incoming
        {
            return Err(SchemaRegistryError::ConflictingReferenceForms {
                owner: provider,
                existing: existing.clone(),
                incoming: incoming.clone(),
            });
        }
        let owner = SchemaTypeOwner::Provider(provider.clone());
        if self.witness_backed_reference_forms.contains(&provider)
            && self.assignability_closures.get(&owner) != Some(witness.assignability_closure())
        {
            return Err(SchemaRegistryError::ConflictingAssignabilityEdges { owner: provider });
        }
        match resources {
            ExistingResourceSchemas::Replace => {
                self.functions
                    .insert(provider.clone(), witness.functions().to_vec());
            }
            ExistingResourceSchemas::Keep => {
                self.functions
                    .entry(provider.clone())
                    .or_insert_with(|| witness.functions().to_vec());
            }
        }
        self.assignability_closures
            .insert(owner, witness.assignability_closure().clone());
        self.reference_forms
            .insert(provider.clone(), incoming.clone());
        self.witness_backed_reference_forms.insert(provider.clone());
        for schema in witness.resources() {
            let key = (
                SchemaTypeOwner::Provider(provider.clone()),
                schema.as_schema().resource_type.clone(),
            );
            let target = match schema.as_schema().kind {
                SchemaKind::Resource => &mut self.managed,
                SchemaKind::DataSource => &mut self.data_sources,
            };
            match resources {
                ExistingResourceSchemas::Replace => {
                    target.insert(key, schema.clone());
                }
                ExistingResourceSchemas::Keep => {
                    target.entry(key).or_insert_with(|| schema.clone());
                }
            }
        }
        Ok(())
    }

    /// Merge another registry. Incoming resource schemas win on duplicate
    /// resource keys. Witness-backed owner form tables and edge closures must
    /// be identical; fixture-only insertions carry no competing declarations.
    pub fn extend(&mut self, other: SchemaRegistry) -> Result<(), SchemaRegistryError> {
        let SchemaRegistry {
            functions,
            managed,
            data_sources,
            reference_forms,
            witness_backed_reference_forms,
            assignability_closures,
        } = other;
        for (owner, incoming) in &reference_forms {
            if witness_backed_reference_forms.contains(owner)
                && self.witness_backed_reference_forms.contains(owner)
                && let Some(existing) = self.reference_forms.get(owner)
                && existing != incoming
            {
                return Err(SchemaRegistryError::ConflictingReferenceForms {
                    owner: owner.clone(),
                    existing: existing.clone(),
                    incoming: incoming.clone(),
                });
            }
            let typed_owner = SchemaTypeOwner::Provider(owner.clone());
            if witness_backed_reference_forms.contains(owner)
                && self.witness_backed_reference_forms.contains(owner)
                && self.assignability_closures.get(&typed_owner)
                    != assignability_closures.get(&typed_owner)
            {
                return Err(SchemaRegistryError::ConflictingAssignabilityEdges {
                    owner: owner.clone(),
                });
            }
        }
        self.functions.extend(functions);
        self.managed.extend(managed);
        self.data_sources.extend(data_sources);
        for (owner, forms) in reference_forms {
            if witness_backed_reference_forms.contains(&owner) {
                let typed_owner = SchemaTypeOwner::Provider(owner.clone());
                self.assignability_closures.insert(
                    typed_owner.clone(),
                    assignability_closures[&typed_owner].clone(),
                );
                self.reference_forms.insert(owner.clone(), forms);
                self.witness_backed_reference_forms.insert(owner);
            } else {
                self.assignability_closures
                    .entry(SchemaTypeOwner::Provider(owner.clone()))
                    .or_default();
                self.reference_forms.entry(owner).or_insert(forms);
            }
        }
        Ok(())
    }

    /// Look up a schema by explicit `(provider, resource_type, kind)`.
    pub fn get(
        &self,
        provider: &str,
        resource_type: &str,
        kind: SchemaKind,
    ) -> Option<OwnerBoundResourceSchema<'_>> {
        let key = (
            SchemaTypeOwner::Provider(provider.to_string()),
            resource_type.to_string(),
        );
        let map = match kind {
            SchemaKind::Resource => &self.managed,
            SchemaKind::DataSource => &self.data_sources,
        };
        map.get_key_value(&key)
            .map(|((owner, _resource_type), schema)| {
                let SchemaTypeOwner::Provider(provider) = owner;
                let reference_forms = self
                    .reference_forms
                    .get(provider)
                    .expect("every admitted schema owner has a reference-form table");
                let assignability_edges = self
                    .assignability_closures
                    .get(owner)
                    .expect("every admitted schema owner has an assignability closure")
                    .declared_edges();
                OwnerBoundResourceSchema::new(owner, schema, reference_forms, assignability_edges)
            })
    }

    /// Resolve a type path carrying no [`SchemaKind`] (handles/Ref types),
    /// trying the managed schema first, then the data source.
    /// #4425 tracks removing this guess.
    pub fn get_kindless(
        &self,
        provider: &str,
        resource_type: &str,
    ) -> Option<OwnerBoundResourceSchema<'_>> {
        self.get(provider, resource_type, SchemaKind::Resource)
            .or_else(|| self.get(provider, resource_type, SchemaKind::DataSource))
    }

    /// Look up the `Managed` schema for a given [`Resource`].
    pub fn get_for<S, P: crate::resource::ValueKind, B: crate::resource::BindingAddress, D>(
        &self,
        resource: &crate::resource::Resource<S, P, B, D>,
    ) -> Option<OwnerBoundResourceSchema<'_>> {
        self.get(
            &resource.id.provider,
            &resource.id.resource_type,
            SchemaKind::Resource,
        )
    }

    /// Resolve every provider-visible directive with one missing-schema policy.
    ///
    /// Registry misses use the named schema-unavailable compatibility path.
    /// Callers that require a schema must use [`Self::try_resolve_directives`]
    /// and surface the miss as an error.
    pub fn resolve_directives(
        &self,
        resource_id: &crate::resource::ResourceId,
        kind: SchemaKind,
        directives: &crate::resource::Directives,
    ) -> crate::provider::ProviderDirectives {
        self.try_resolve_directives(resource_id, kind, directives)
            .unwrap_or_else(|| {
                crate::provider::ProviderDirectives::resolve(
                    directives,
                    crate::resource::ProviderDirectiveSchema::Unavailable,
                )
            })
    }

    /// Resolve directives only when the explicitly selected schema exists.
    pub fn try_resolve_directives(
        &self,
        resource_id: &crate::resource::ResourceId,
        kind: SchemaKind,
        directives: &crate::resource::Directives,
    ) -> Option<crate::provider::ProviderDirectives> {
        self.get(&resource_id.provider, &resource_id.resource_type, kind)
            .map(|schema| schema.resolve_directives(directives))
    }

    /// Look up the `DataSource` schema for a given [`DataSource`].
    pub fn get_for_data_source<
        S,
        P: crate::resource::ValueKind,
        B: crate::resource::BindingAddress,
        D,
    >(
        &self,
        resource: &crate::resource::DataSource<S, P, B, D>,
    ) -> Option<OwnerBoundResourceSchema<'_>> {
        self.get(
            &resource.id.provider,
            &resource.id.resource_type,
            SchemaKind::DataSource,
        )
    }

    pub fn has_managed(&self, provider: &str, resource_type: &str) -> bool {
        self.get(provider, resource_type, SchemaKind::Resource)
            .is_some()
    }

    pub fn has_data_source(&self, provider: &str, resource_type: &str) -> bool {
        self.get(provider, resource_type, SchemaKind::DataSource)
            .is_some()
    }

    /// Iterate every schema in the registry without discarding its validation
    /// witness. Consumers that need the raw conversion view must opt in with
    /// [`ValidatedResourceSchema::as_schema`].
    pub fn iter(
        &self,
    ) -> impl Iterator<Item = (&str, &str, SchemaKind, &ValidatedResourceSchema)> + '_ {
        self.managed
            .iter()
            .map(|((SchemaTypeOwner::Provider(p), t), s)| {
                (p.as_str(), t.as_str(), SchemaKind::Resource, s)
            })
            .chain(
                self.data_sources
                    .iter()
                    .map(|((SchemaTypeOwner::Provider(p), t), s)| {
                        (p.as_str(), t.as_str(), SchemaKind::DataSource, s)
                    }),
            )
    }

    pub fn len(&self) -> usize {
        self.managed.len() + self.data_sources.len()
    }

    pub fn is_empty(&self) -> bool {
        self.managed.is_empty() && self.data_sources.is_empty()
    }
}

impl PatternResourceSchema<Draft> {
    fn validate_definition(&self, issues: &mut Vec<SchemaDefinitionIssue>) -> Vec<IdentityPath> {
        let mut visited_definitions = HashSet::new();
        let mut identified_kinds = HashMap::new();
        let mut identity_paths = Vec::new();

        if self.kind == SchemaKind::DataSource && self.default_prevent_destroy {
            push_schema_issue(
                issues,
                &SchemaValidationIssueLocation::DefaultPreventDestroy,
                "data-source schemas cannot set `default_prevent_destroy`".to_string(),
            );
        }

        for name in &self.duplicate_attributes {
            let location = SchemaValidationIssueLocation::Attribute(name.clone().into());
            push_schema_issue(
                issues,
                &location,
                format!("duplicate top-level attribute name `{name}`"),
            );
        }

        for (name, attribute) in &self.attributes {
            let location = SchemaValidationIssueLocation::Attribute(name.clone().into());
            validate_attribute_mode(attribute, &location, issues);
            if attribute.identity_mode.is_identity()
                && identity_leaf_is_scalar_or_enum(
                    &attribute.attr_type,
                    &self.defs,
                    &mut Vec::new(),
                ) == Some(false)
            {
                push_schema_issue(
                    issues,
                    &location,
                    "identity value must have a scalar or enum type",
                );
            }
            validate_keyed_partial_update(attribute, &self.defs, &location, issues);
            if let Some(default) = &attribute.default {
                validate_portable_default(default, location.clone(), issues);
            }
            validate_type_definition(
                &attribute.attr_type,
                &self.defs,
                location.clone(),
                Some(attribute.input_mode.is_provider_populated()),
                &mut visited_definitions,
                issues,
            );
            validate_identified_scalar_kind_consistency(
                &attribute.attr_type,
                location.clone(),
                &mut identified_kinds,
                issues,
            );
            let path = IdentityPath::attribute(name.clone());
            if attribute.identity_mode.is_identity() {
                identity_paths.push(path.clone());
            }
            let mut identity_path_collection = IdentityPathCollection {
                ref_stack: Vec::new(),
                paths: &mut identity_paths,
                issues,
            };
            collect_identity_paths_in_type(
                &attribute.attr_type,
                &self.defs,
                &path,
                location,
                true,
                &mut identity_path_collection,
            );
        }

        for (name, definition) in &self.defs {
            validate_identified_scalar_kind_consistency(
                definition,
                SchemaValidationIssueLocation::Definition(name.clone().into()),
                &mut identified_kinds,
                issues,
            );
            if !visited_definitions.insert((name.clone(), None)) {
                continue;
            }
            validate_type_definition(
                definition,
                &self.defs,
                SchemaValidationIssueLocation::Definition(name.clone().into()),
                None,
                &mut visited_definitions,
                issues,
            );
        }

        validate_field_group_admission(
            &self.field_groups,
            "attribute",
            SchemaValidationIssueLocation::FieldGroup,
            |name| {
                self.attributes
                    .get(name)
                    .map(|attribute| FieldGroupMemberAdmission {
                        input_mode: attribute.input_mode,
                        has_default: attribute.default.is_some(),
                    })
            },
            issues,
        );

        if let UniqueNameSpec::Attribute(name) = &self.unique_name
            && !self.attributes.contains_key(name)
        {
            let location = SchemaValidationIssueLocation::UniqueName;
            push_schema_issue(
                issues,
                &location,
                format!("unique name names unknown attribute `{name}`"),
            );
        }

        if let Some(conflict) = self.first_write_only_conflict() {
            let location = SchemaValidationIssueLocation::Attribute(conflict.attribute().into());
            push_schema_issue(issues, &location, conflict.message());
        }

        if let Some((name, _)) = self.attributes.iter().find(|(_, attribute)| {
            type_create_only_analysis(&attribute.attr_type, &self.defs, &mut Vec::new())
                .union_conflict
        }) {
            let location = SchemaValidationIssueLocation::Attribute(name.clone().into());
            push_schema_issue(
                issues,
                &location,
                "union members cannot be create-only-bearing",
            );
        }

        identity_paths.sort();
        identity_paths.dedup();
        identity_paths
    }

    /// Validate the complete draft graph and compile every string pattern.
    pub fn validate(self) -> Result<ValidatedResourceSchema, ResourceSchemaValidationError> {
        let mut issues = Vec::new();
        let identity_paths = self.validate_definition(&mut issues);
        self.validate_input_rules(&mut issues);
        let resource_type = self.resource_type.clone();
        let schema = self.compile_patterns(&mut issues);
        finish_resource_schema_validation(resource_type, schema, identity_paths, issues)
    }
}

fn finish_resource_schema_validation(
    resource_type: String,
    schema: Option<CompiledResourceSchema>,
    identity_paths: Vec<IdentityPath>,
    mut issues: Vec<SchemaDefinitionIssue>,
) -> Result<ValidatedResourceSchema, ResourceSchemaValidationError> {
    normalize_issues(&mut issues);
    match schema {
        Some(mut schema) if issues.is_empty() => {
            schema.duplicate_attributes.clear();
            let schema = Arc::new(schema);
            let input_rule_declarations =
                Arc::new(crate::input_rules::InputRuleDeclarations::new(&schema));
            Ok(ValidatedResourceSchema {
                admission_identity: Default::default(),
                schema,
                identity_paths,
                input_rule_declarations,
            })
        }
        _ => Err(ResourceSchemaValidationError {
            resource_type: resource_type.into(),
            issues,
        }),
    }
}

impl<R: PatternForm> PatternResourceSchema<R> {
    /// Project the write-only fields that exist in one desired attribute value.
    ///
    /// Paths are derived from the desired value, including concrete list
    /// indices and map keys. The field type accompanies each value so callers
    /// can use the normal type-aware and secret-hash comparison path.
    pub fn write_only_leaf_projection<'schema, P: crate::resource::ValueKind>(
        &'schema self,
        key: &str,
        value: &Value<P>,
    ) -> Vec<(LeafPath, Value<P>, &'schema PatternAttributeType<R>)> {
        let Some(attribute) = self.attributes.get(key) else {
            return Vec::new();
        };
        let mut leaves = Vec::new();
        project_write_only_leaves(
            &attribute.attr_type,
            value,
            &self.defs,
            &mut Vec::new(),
            &mut Vec::new(),
            None,
            &mut leaves,
        );
        leaves.sort_by(|(left, _, _), (right, _, _)| left.cmp(right));
        leaves
    }

    /// Pair an attribute or derived subtype with this resource's definitions.
    ///
    /// Prefer this over [`PatternAttributeType::in_schema`] whenever the owning
    /// resource schema is in hand so the attribute cannot accidentally be
    /// paired with another resource's same-shaped defs map.
    pub fn type_in_schema<'a>(&'a self, attr: &'a PatternAttributeType<R>) -> TypeInSchema<'a, R> {
        attr.in_schema(&self.defs)
    }

    /// Resolve `ty` against this resource schema's definition map.
    pub fn resolve_of<'a>(&'a self, ty: &'a PatternAttributeType<R>) -> ResolvedAttrType<'a, R> {
        ty.resolve_refs_with_defs(&self.defs)
    }

    /// Project `ty` onto a [`Shape`] using this resource schema's
    /// definition map.
    pub fn shape_of<'a>(&'a self, ty: &'a PatternAttributeType<R>) -> Shape<'a, R> {
        ty.shape_with_defs(&self.defs)
    }

    pub fn struct_fields_with_budget<'a>(
        &'a self,
        ty: &'a PatternAttributeType<R>,
        budget: &mut ShapeWalkBudget,
    ) -> Option<&'a [PatternStructField<R>]> {
        if !budget.take() {
            return None;
        }
        struct_fields_with_defs(ty, &self.defs).map(IndexedStructFields::as_slice)
    }

    pub fn union_members_with_budget<'a>(
        &'a self,
        ty: &'a PatternAttributeType<R>,
        budget: &mut ShapeWalkBudget,
    ) -> Option<UnionMembers<'a, R>> {
        if !budget.take() {
            return None;
        }
        union_members_with_defs(ty, &self.defs)
    }

    /// Return the valid API values for a top-level Enum attribute
    /// referenced by a namespaced DSL alias.
    ///
    /// This intentionally does not walk into `Struct` fields. Enum alias
    /// resolution already dispatches with the user-visible attribute name:
    /// list items keep the same name and map values use the map key as the
    /// next name. Looking up that top-level attribute and peeling only
    /// transparent wrappers keeps recursive schemas (for example WAFv2
    /// `Statement`) out of the alias hot path.
    pub fn enum_valid_values_for_attr_alias(&self, attr_name: &str, input: &str) -> Vec<String> {
        let Some(attr_schema) = self.attributes.get(attr_name) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        self.append_enum_values_from_top_level_attr_type(&attr_schema.attr_type, input, &mut out);
        out
    }

    fn append_enum_values_from_top_level_attr_type(
        &self,
        attr_type: &PatternAttributeType<R>,
        input: &str,
        out: &mut Vec<String>,
    ) {
        match self.shape_of(attr_type) {
            Shape::UnloadedSchemaType(_) => {}
            Shape::Enum {
                identity, values, ..
            } => {
                let identity_matches =
                    enum_identity_matches_input(input, &identity.kind, Some(identity));
                for value in values.into_iter().flatten().filter(|_| identity_matches) {
                    if !out.contains(value) {
                        out.push(value.clone());
                    }
                }
            }
            Shape::List {
                element_type: inner,
                ..
            } => {
                self.append_enum_values_from_top_level_attr_type(inner, input, out);
            }
            Shape::Map { value, .. } => {
                self.append_enum_values_from_top_level_attr_type(value, input, out);
            }
            Shape::Union => {
                if let Some(members) = self.union_members_of(attr_type) {
                    for member in members.iter().flatten() {
                        self.append_enum_values_from_top_level_attr_type(
                            member.as_attr(),
                            input,
                            out,
                        );
                    }
                }
            }
            Shape::Reference { .. }
            | Shape::String { .. }
            | Shape::Int { .. }
            | Shape::Float { .. }
            | Shape::Bool
            | Shape::Duration
            | Shape::Struct { .. } => {}
        }
    }

    pub(crate) fn union_members_of<'a>(
        &'a self,
        ty: &'a PatternAttributeType<R>,
    ) -> Option<UnionMembers<'a, R>> {
        union_members_with_defs(ty, &self.defs)
    }
}

impl PatternResourceSchema<Compiled> {
    pub(crate) fn strip_write_only_leaves<P: crate::resource::ValueKind>(
        &self,
        key: &str,
        value: &Value<P>,
    ) -> Value<P> {
        self.attributes.get(key).map_or_else(
            || value.clone(),
            |attribute| {
                strip_write_only_leaves_from_value(
                    &attribute.attr_type,
                    value,
                    &self.defs,
                    &mut Vec::new(),
                )
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn validate_admission_report<
        'a,
        'v: 'a,
        P: PlaceholderKind,
        B: BindingAddress,
        T: StructuralPending<'v, P, B>,
    >(
        &self,
        attributes: &'a indexmap::IndexMap<String, Classification<'v, P, B, T>>,
        entries: impl IntoIterator<Item = (&'a String, &'a Classification<'v, P, B, T>)>,
        is_string_literal: &dyn Fn(&str) -> bool,
        admission: &value_validation::AttributeAdmission<'_, 'v, P, B, T>,
    ) -> ResourceValueValidation {
        let (report, _empty_prefixes) = self
            .validate_admission_report_with_obligations(
                attributes,
                entries,
                is_string_literal,
                admission,
                &Default::default(),
            )
            .into_parts();
        report
    }

    pub(crate) fn validate_admission_report_with_obligations<
        'a,
        'v: 'a,
        P: PlaceholderKind,
        B: BindingAddress,
        T: StructuralPending<'v, P, B>,
    >(
        &self,
        attributes: &'a indexmap::IndexMap<String, Classification<'v, P, B, T>>,
        entries: impl IntoIterator<Item = (&'a String, &'a Classification<'v, P, B, T>)>,
        is_string_literal: &dyn Fn(&str) -> bool,
        admission: &value_validation::AttributeAdmission<'_, 'v, P, B, T>,
        awaiting: &crate::identifier::PrefixObligations,
    ) -> crate::identifier::PrefixAdmitted<ResourceValueValidation> {
        let mut report = ResourceValueValidation::default();

        // Check required attributes
        for (name, schema) in &self.attributes {
            if schema.is_required()
                && !attributes.contains_key(name)
                && !awaiting.awaits_base(name)
                && schema.default.is_none()
            {
                report
                    .errors
                    .push(SchemaDiagnostic::unlocated(TypeError::MissingRequired {
                        name: name.clone(),
                    }));
            }
        }

        let values = self.validate_value_entries(
            entries,
            is_string_literal,
            ValueEntryValidation::FullInput(awaiting),
            None,
            admission,
        );
        report.append_values(values);

        for group in &self.field_groups {
            let present = group
                .fields()
                .iter()
                .filter(|name| attributes.contains_key(name.as_str()) || awaiting.awaits_base(name))
                .count();
            if !group.is_satisfied_by_count(present) {
                report.errors.push(SchemaDiagnostic::unlocated(
                    TypeError::FieldGroupViolation {
                        path: FieldPath::new(),
                        group: group.clone(),
                    },
                ));
            }
        }

        // Run custom validator if present
        if let Some(validator) = self.validator()
            && let Some(attributes) = attributes_without_placeholders(
                &attributes
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            ClassifiedRef::from(value).diagnostic_value().clone(),
                        )
                    })
                    .collect(),
            )
            && let Err(validation_errors) = run_resource_validator(validator, &attributes)
        {
            report.errors.extend(
                validation_errors
                    .into_iter()
                    .map(SchemaDiagnostic::unlocated),
            );
        }

        awaiting.clone().admit(report)
    }

    pub(crate) fn validate_resolved_admission_report<
        'v,
        T: StructuralPending<
                'v,
                crate::resource::NoPlaceholder,
                crate::resource::AbsoluteBindingAddress,
            >,
    >(
        &self,
        attributes: &indexmap::IndexMap<
            String,
            Classification<
                'v,
                crate::resource::NoPlaceholder,
                crate::resource::AbsoluteBindingAddress,
                T,
            >,
        >,
        selected: Option<&HashSet<String>>,
        is_string_literal: &dyn Fn(&str) -> bool,
        admission: value_validation::KnownAttributeAdmission<
            '_,
            'v,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            T,
        >,
    ) -> ResourceValueValidation {
        let mut report = self.validate_value_entries(
            attributes.iter(),
            is_string_literal,
            ValueEntryValidation::KnownWritableOnly,
            selected,
            &value_validation::AttributeAdmission {
                known: admission,
                unknown: None,
            },
        );
        if selected.is_none_or(|names| !names.is_empty())
            && let Some(validator) = self.validator()
            && let Err(errors) = run_resource_validator(
                validator,
                &attributes
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            ClassifiedRef::from(value).diagnostic_value().clone(),
                        )
                    })
                    .collect(),
            )
        {
            report
                .errors
                .extend(errors.into_iter().map(SchemaDiagnostic::unlocated));
        }
        report
    }

    fn validate_value_entries<
        'a,
        'v: 'a,
        P: PlaceholderKind,
        B: BindingAddress,
        T: StructuralPending<'v, P, B> + 'a,
    >(
        &self,
        entries: impl IntoIterator<Item = (&'a String, &'a Classification<'v, P, B, T>)>,
        is_string_literal: &dyn Fn(&str) -> bool,
        mode: ValueEntryValidation<'_>,
        selected: Option<&HashSet<String>>,
        admission: &value_validation::AttributeAdmission<'_, 'v, P, B, T>,
    ) -> ResourceValueValidation {
        let mut report = ResourceValueValidation::default();

        // Build block_name -> canonical_name map for alias resolution
        let bn_map = self.block_name_map();

        let known: Vec<&str> = self.attributes.keys().map(String::as_str).collect();
        let aliases: Vec<&str> = bn_map.keys().map(String::as_str).collect();

        // Type check each attribute and reject unknown ones
        for (name, value) in entries {
            if selected.is_some_and(|selected| !selected.contains(name)) {
                continue;
            }

            // Resolve block_name alias to canonical name
            let canonical = bn_map.get(name).map(|s| s.as_str()).unwrap_or(name);

            if let Some((ordinal, (_, schema))) = self
                .attributes
                .iter()
                .enumerate()
                .find(|(_, (name, _))| name.as_str() == canonical)
            {
                let effective_attribute = EffectiveAttribute {
                    attribute: schema,
                    defs: &self.defs,
                    path: vec![schema.name.clone()],
                };
                // `read_only` attributes are provider-populated, so accepting a user
                // value would silently drop it. Reject before type checking so the
                // diagnostic reports writability instead of a confusing type error.
                if schema.is_read_only() && matches!(mode, ValueEntryValidation::FullInput(_)) {
                    report
                        .errors
                        .push(SchemaDiagnostic::unlocated(TypeError::ReadOnlyAttribute {
                            name: name.clone(),
                        }));
                    continue;
                }

                let findings = (admission.known)(
                    name,
                    value_validation::SchemaAttribute {
                        ordinal,
                        effective: effective_attribute.clone(),
                    },
                    value,
                );
                for (index, primary) in findings.primary_findings().enumerate() {
                    let error = primary.error();
                    let tagged = error.clone().with_attribute(name);
                    let reshaped = if is_string_literal(name.as_str())
                        && matches!(effective_attribute.value_type().shape(), Shape::Enum { .. })
                    {
                        tagged.into_string_literal_diagnostic()
                    } else {
                        tagged
                    };
                    let diagnostic = primary
                        .diagnostic(name, reshaped)
                        .with_coverage(findings.located.get(index).map(|(path, _)| path));
                    report.errors.push(diagnostic);
                }
                for (path, error) in &findings.provider {
                    report.errors.push(SchemaDiagnostic::from_value(
                        name,
                        path.canonical(),
                        error.clone().with_attribute(name),
                    ));
                }
                report.insert_attribute(name.clone(), findings);
            } else if let ValueEntryValidation::FullInput(companions) = mode {
                if let Some(admit) = admission.unknown {
                    report.insert_attribute(name.clone(), admit(name, value));
                }
                // A recognized companion still admits its expression, including
                // reference/resolution errors. Only its unknown-key judgement waits.
                if !companions.awaits_prefix(name) {
                    report.errors.push(SchemaDiagnostic::from_value(
                        name,
                        LeafPath::from_segments([]),
                        TypeError::unknown_attribute(name, &known, &aliases),
                    ));
                }
            }
        }

        report
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
pub(crate) fn assignment_catalog_without_edges_for_test()
-> &'static crate::parser::ProviderCustomTypes {
    static CATALOG: std::sync::LazyLock<crate::parser::ProviderCustomTypes> =
        std::sync::LazyLock::new(|| {
            crate::parser::ProviderCustomTypes::loaded(
                std::collections::HashSet::new(),
                Box::new(|_target, _value| Ok(())),
            )
        });
    &CATALOG
}

impl crate::resource::InsideSecret for LeafPath {
    fn inside_secret(self) -> Self {
        Self(
            self.0
                .into_iter()
                .map(|segment| match segment {
                    LeafPathSegment::StructField(_) => {
                        LeafPathSegment::StructField(SECRET_VALUE_MASK.to_owned())
                    }
                    LeafPathSegment::MapKey(_) => LeafPathSegment::MapKey(SECRET_VALUE_MASK.into()),
                    LeafPathSegment::ListIndex(index) => LeafPathSegment::ListIndex(index),
                })
                .collect(),
            LeafPathRendering::Redacted,
        )
    }
}

impl crate::resource::InsideSecret for FieldPath {
    fn inside_secret(self) -> Self {
        let segments = self.materialized();
        let mut path = Self::new();
        for (step, canonical) in segments.steps.iter().zip(&segments.canonical) {
            let step = match step {
                FieldPathStep::Field(_) | FieldPathStep::Redacted(_) => {
                    FieldPathStep::Redacted(RedactedPathField::SecretValue)
                }
                FieldPathStep::Index(index) => FieldPathStep::Index(*index),
            };
            let canonical = match canonical {
                LeafPathSegment::StructField(_) => {
                    LeafPathSegment::StructField(SECRET_VALUE_MASK.to_string())
                }
                LeafPathSegment::MapKey(_) => LeafPathSegment::MapKey(SECRET_VALUE_MASK.into()),
                LeafPathSegment::ListIndex(index) => LeafPathSegment::ListIndex(*index),
            };
            path = path.pushed(step, canonical, FieldPathDirection::After);
        }
        path
    }
}

impl crate::resource::InsideSecret for TypeError {
    fn inside_secret(self) -> Self {
        match self {
            TypeError::AttributePrefix(error) => TypeError::AttributePrefix(error),
            TypeError::InvalidEnumVariant {
                value_kind,
                attribute,
                type_name,
                expected,
                ..
            } => TypeError::InvalidEnumVariant {
                value: DiagnosticValue::Masked,
                value_kind,
                attribute,
                type_name,
                expected,
            },
            TypeError::PatternMismatch {
                pattern,
                attribute,
                type_name,
                ..
            } => TypeError::PatternMismatch {
                value: DiagnosticValue::Masked,
                pattern,
                attribute,
                type_name,
            },
            TypeError::LengthOutOfRange {
                length,
                min,
                max,
                attribute,
                type_name,
                ..
            } => TypeError::LengthOutOfRange {
                value: DiagnosticValue::Masked,
                length,
                min,
                max,
                attribute,
                type_name,
            },
            TypeError::ValueOutOfRange {
                bounds,
                attribute,
                type_name,
                ..
            } => TypeError::ValueOutOfRange {
                value: DiagnosticNumber::Masked,
                bounds,
                attribute,
                type_name,
            },
            TypeError::DuplicateListElement {
                index,
                first_index,
                attribute,
                value: _,
            } => TypeError::DuplicateListElement {
                value: DiagnosticValue::Masked,
                index,
                first_index,
                attribute,
            },
            TypeError::StringLiteralExpectedEnum {
                attribute,
                type_name,
                expected,
                extra_message,
                ..
            } => TypeError::StringLiteralExpectedEnum {
                user_typed: DiagnosticValue::Masked,
                attribute,
                type_name,
                expected,
                extra_message: extra_message.map(ProviderValidation::inside_secret),
            },
            TypeError::Reference { error, attribute } => {
                use crate::resource::SecretDiagnosticError;
                use crate::validation::admission::AdmissionReferenceError;
                let error = match *error {
                    SecretDiagnosticError::Public(
                        AdmissionReferenceError::UnknownBinding { .. }
                        | AdmissionReferenceError::ProtectedBinding,
                    ) => SecretDiagnosticError::Public(AdmissionReferenceError::ProtectedBinding),
                    SecretDiagnosticError::Public(
                        AdmissionReferenceError::Path(_)
                        | AdmissionReferenceError::ProtectedAttribute,
                    ) => SecretDiagnosticError::Public(AdmissionReferenceError::ProtectedAttribute),
                    SecretDiagnosticError::Public(AdmissionReferenceError::Authored(finding)) => {
                        SecretDiagnosticError::Public(AdmissionReferenceError::Authored(Box::new(
                            (*finding).inside_secret(),
                        )))
                    }
                    SecretDiagnosticError::Public(
                        AdmissionReferenceError::Computed(_)
                        | AdmissionReferenceError::Arithmetic(_)
                        | AdmissionReferenceError::Resolution(_)
                        | AdmissionReferenceError::ResourceHandle { .. },
                    )
                    | SecretDiagnosticError::InsideSecret => SecretDiagnosticError::InsideSecret,
                };
                TypeError::Reference {
                    error: Box::new(error),
                    attribute,
                }
            }
            TypeError::Knowledge { error, attribute } => TypeError::Knowledge {
                error: Box::new((*error).inside_secret()),
                attribute,
            },
            TypeError::ValidationFailed { message } => TypeError::ValidationFailed {
                message: message.inside_secret(),
            },
            TypeError::CustomTypeValidation { error, attribute } => {
                TypeError::CustomTypeValidation {
                    error: Box::new((*error).inside_secret()),
                    attribute,
                }
            }
            TypeError::ResourceValidationFailed { attribute, message } => {
                TypeError::ResourceValidationFailed {
                    message: message.inside_secret(),
                    attribute,
                }
            }
            TypeError::UnknownAttribute { .. } => TypeError::UnknownAttribute {
                name: SECRET_VALUE_MASK.to_string(),
                suggestion: None,
            },
            TypeError::UnknownStructField { struct_name, .. } => TypeError::UnknownStructField {
                struct_name,
                field: SECRET_VALUE_MASK.to_string(),
                suggestion: None,
            },
            TypeError::UnionStructMismatch {
                reason,
                alternatives,
                ..
            } => TypeError::UnionStructMismatch {
                reason: match reason {
                    UnionStructMismatchReason::ConflictingAlternatives => {
                        UnionStructMismatchReason::ConflictingAlternatives
                    }
                    UnionStructMismatchReason::NoAlternativeSatisfied { .. } => {
                        UnionStructMismatchReason::NoAlternativeSatisfied {
                            unrecognized_fields: vec![SECRET_VALUE_MASK.to_string()],
                        }
                    }
                },
                supplied_fields: Vec::new(),
                alternatives,
            },
            TypeError::UnionAlternativesMismatch { failures } => {
                let (first, rest) = failures.into_parts();
                TypeError::from_union_arm_errors(
                    first.inside_secret(),
                    rest.into_iter().map(TypeError::inside_secret),
                )
            }
            TypeError::ListItemError { index, inner } => TypeError::ListItemError {
                index,
                inner: Box::new((*inner).inside_secret()),
            },
            TypeError::MapKeyError { inner, .. } => TypeError::MapKeyError {
                key: SECRET_VALUE_MASK.to_string(),
                inner: Box::new((*inner).inside_secret()),
            },
            TypeError::MapValueError { inner, .. } => TypeError::MapValueError {
                key: SECRET_VALUE_MASK.to_string(),
                inner: Box::new((*inner).inside_secret()),
            },
            TypeError::StructFieldError { inner, .. } => TypeError::StructFieldError {
                field: SECRET_VALUE_MASK.to_string(),
                inner: Box::new((*inner).inside_secret()),
            },
            TypeError::FieldGroupViolation { path, group } => TypeError::FieldGroupViolation {
                path: path.inside_secret(),
                group,
            },
            TypeError::TypeMismatch { .. }
            | TypeError::BindingShadowsEnumMember(_)
            | TypeError::MissingRequired { .. }
            | TypeError::ReadOnlyAttribute { .. }
            | TypeError::BlockSyntaxNotAllowed { .. } => self,
        }
    }
}
