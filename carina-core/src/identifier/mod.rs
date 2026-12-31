//! Identifier and prefix handling for resources
//!
//! Functions for generating random suffixes, resolving attribute prefixes,
//! reconciling prefixed names with state, and computing anonymous resource identifiers.

mod diagnostics;
mod prefix;
pub use diagnostics::{
    anonymous_identity_diagnostics, attribute_derived_conflict_diagnostics,
    legacy_loop_move_target_diagnostics,
};
pub use prefix::{
    AwaitingPrefixArguments, CanonicalAnalysisTree, CanonicalAttributeValues, CanonicalResource,
    DeferredPrefixPublication, MatchedResourceProjection, ModuleResolvedFileRead, PrefixAdmitted,
    PrefixCanonicalized, PrefixFileRead, PrefixObligations, ResourceProjection,
    canonicalize_file_prefixes,
};
pub(crate) use prefix::{CanonicalSchemaInputs, CanonicalSchemaResource};

#[cfg(any(test, feature = "test-utils"))]
pub(crate) use prefix::canonicalize_fixture_prefix_values;
pub(crate) use prefix::input_rule_prefix_resource;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::binding_index::{BindingCompleteness, BindingValueSource, ResolvedBindings};
use crate::differ::ObservationComparison;
use crate::effect::{MoveEdge, ResolvedMove};
use crate::name_override::NameOverride;
use crate::parser::{SourceSpan, StateBlock, StateBlockAddress};
use crate::provider::{
    ComparisonResolutionError, IssuedNames, ProviderFactory, ResourceComparisonResolver,
};
use crate::resource::{
    AnonymousIdentityModuleSource, ApplyTimeUnknown, BindingAddress, ConcreteValue, DataSource,
    DeferredValue, LegacyLoopAddress, LoopElementOrigin, PendingReRead, PlaceholderKind,
    ResolvedResourceId, Resource, ResourceId, ResourceIdentity, Value,
};
use crate::schema::{
    CompiledAttributeType as AttributeType, CompiledResourceSchema as ResourceSchema, IdentityMode,
    IdentityPath, IdentityPathSegment, SchemaRegistry, Shape, ValidatedResourceSchema,
};
use crate::value::{CanonicalizedProviderConfigs, CanonicalizedResources};

/// Inputs for evaluating deferred identity attributes and screening candidate rows.
pub struct IdentityEvaluationContext<'a> {
    pub schemas: &'a SchemaRegistry,
    pub provider_context: &'a crate::parser::ProviderContext,
    pub instance_matching: InstanceMatching,
}

/// Automatic moves stay on the same provider instance. The second pass may
/// ignore instances solely to gather deletion-protection evidence.
#[derive(Clone, Copy)]
pub enum InstanceMatching {
    Same,
    Any,
}

/// Uniquely matched persisted rows and their declarations on other instances.
/// These are protection evidence, never address projections or move claims.
#[derive(Debug, Clone, Default)]
pub struct OtherInstanceMatches {
    declarations: BTreeMap<ResolvedResourceId, ResolvedResourceId>,
}

impl OtherInstanceMatches {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Detect each declaration independently, retaining only uncontested rows.
    /// The callback runs the existing automatic matcher without applying moves.
    /// It must keep all desired addresses reserved and exclude real move origins.
    pub fn detect<E>(
        resources: &[Resource],
        mut detect: impl FnMut(&Resource) -> Result<AnonymousIdentifierMatches, E>,
    ) -> Result<Self, E> {
        let mut candidates = BTreeMap::<_, Vec<_>>::new();
        for resource in resources {
            let Some(declared) = ResolvedResourceId::try_new(resource.id.clone()) else {
                continue;
            };
            for (row, matched_declaration) in detect(resource)?.declarations {
                if matched_declaration == declared {
                    candidates.entry(row).or_default().push(matched_declaration);
                }
            }
        }
        Ok(Self::retain_unique(candidates))
    }

    fn retain_unique(candidates: BTreeMap<ResolvedResourceId, Vec<ResolvedResourceId>>) -> Self {
        let declarations = candidates
            .into_iter()
            .filter_map(|(row, declarations)| {
                let [declared] = declarations.as_slice() else {
                    return None;
                };
                (row.provider_instance() != declared.provider_instance())
                    .then(|| (row, declared.clone()))
            })
            .collect();
        Self { declarations }
    }

    pub fn get(&self, row: &ResolvedResourceId) -> Option<&ResolvedResourceId> {
        self.declarations.get(row)
    }

    pub fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }
}

/// Addresses claimed by operator-written state blocks. Heuristic move
/// detectors must not consume a claimed `from` state entry nor synthesize a
/// move onto a claimed `to` name — operator intent always wins over
/// similarity heuristics.
///
/// `from` claims: `moved.from`, `removed.from`.
/// `to` claims: `moved.to`, `import.to`.
#[derive(Debug, Clone, Default)]
pub struct StateBlockClaims {
    from: HashSet<StateBlockAddress>,
    to: HashSet<StateBlockAddress>,
}

/// State entries screened against state-block `from` claims for one provider and
/// resource type, retaining both the complete entry set and the safe heuristic
/// candidate subset.
pub struct ScreenedStateEntries<T> {
    entries: Vec<ScreenedStateEntry<T>>,
}

struct ScreenedStateEntry<T> {
    value: T,
    claimed: bool,
    candidate_eligible: bool,
}

impl<T> ScreenedStateEntries<T> {
    pub fn candidates(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().filter_map(|entry| {
            (!entry.claimed && entry.candidate_eligible).then_some(&entry.value)
        })
    }

    pub(crate) fn all(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|entry| &entry.value)
    }

    pub(crate) fn claimed(&self) -> impl Iterator<Item = &T> {
        self.entries
            .iter()
            .filter_map(|entry| entry.claimed.then_some(&entry.value))
    }

    /// Retain entries for exact-address existence checks while excluding
    /// entries that do not carry enough state to participate in heuristics.
    pub fn exclude_candidates(mut self, excluded: impl Fn(&T) -> bool) -> Self {
        for entry in &mut self.entries {
            if excluded(&entry.value) {
                entry.candidate_eligible = false;
            }
        }
        self
    }
}

impl StateBlockClaims {
    pub fn new(from: HashSet<StateBlockAddress>, to: HashSet<StateBlockAddress>) -> Self {
        Self { from, to }
    }

    // Test-only convenience. Production call sites must resolve operator
    // claims from parsed state blocks instead of defaulting to no claims.
    #[doc(hidden)]
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn screen_entries<T>(
        &self,
        provider: &str,
        resource_type: &str,
        entries: impl IntoIterator<Item = T>,
        name_of: impl Fn(&T) -> &str,
    ) -> ScreenedStateEntries<T> {
        ScreenedStateEntries {
            entries: entries
                .into_iter()
                .map(|entry| {
                    let claimed = ResourceIdentity::try_from(name_of(&entry).to_owned()).is_ok_and(
                        |identity| {
                            let resource_id = ResourceId::with_provider_identity(
                                provider.to_owned(),
                                resource_type.to_owned(),
                                identity,
                                None,
                            );
                            self.claims_from(&resource_id)
                        },
                    );
                    ScreenedStateEntry {
                        value: entry,
                        claimed,
                        candidate_eligible: true,
                    }
                })
                .collect(),
        }
    }

    /// Whether an operator-written state block owns this persisted source
    /// address. Projected state views use this to keep the source claim after
    /// presenting the row under a moved-to address.
    pub fn claims_from(&self, resource_id: &ResourceId) -> bool {
        self.from
            .iter()
            .any(|address| address.matches_resource_id(resource_id))
    }

    pub fn claims_to(&self, resource_id: &ResourceId) -> bool {
        self.to
            .iter()
            .any(|address| address.matches_resource_id(resource_id))
    }
}

pub(crate) const GENERATED_NAME_SUFFIX_LENGTH: usize = 8;

/// Generate a random 8-character lowercase hex suffix using UUID v4.
pub fn generate_random_suffix() -> String {
    let uuid = uuid::Uuid::new_v4();
    let hex = uuid.as_simple().to_string();
    hex[..GENERATED_NAME_SUFFIX_LENGTH].to_string()
}

/// Whether an anonymous resource's generated identity is anchored in schema
/// fields that cannot change in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnonymousIdentityBasis {
    /// Every declared identity path is complete (including typed
    /// when-present absence), or (when no identity is declared) at least one
    /// configured create-only attribute is set, so the normal identifier hash
    /// is based on immutable input.
    Stable,
    /// No stable schema attribute is set, so the identifier is derived from
    /// mutable user attributes.
    AttributeDerived,
    /// The schema declares identity paths, but at least one required value is
    /// absent or one written value has no stable value or reference expression
    /// at plan time. Anonymous resources cannot derive an address from this
    /// basis.
    IncompleteDeclaredIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CompleteIdentityValue {
    /// An optional when-present identity path that was not written at all.
    Absent,
    /// A user-written value in its schema-canonical spelling.
    Written(String),
    /// An authored expression whose leaves are references or literals. The
    /// deterministic spelling is hashed, so resolving its references later
    /// cannot change this identity input.
    ReferenceExpression(String),
    /// A generated-name prefix written through `<attribute>_prefix`.
    Prefix(String),
    /// An authored expression written through `<attribute>_prefix`. Its
    /// deterministic spelling is hashed independently from an ordinary
    /// identity expression and from a literal generated-name prefix.
    PrefixExpression(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CompleteIdentityValues(BTreeMap<IdentityPath, CompleteIdentityValue>);

impl CompleteIdentityValues {
    fn as_map(&self) -> &BTreeMap<IdentityPath, CompleteIdentityValue> {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IdentityValues {
    Complete(CompleteIdentityValues),
    Incomplete { missing_paths: Vec<IdentityPath> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AnonymousIdentityInputs {
    /// A schema with declared identity hashes only those paths. Completeness
    /// is carried in the type so an incomplete set cannot reach the hash
    /// function.
    DeclaredIdentity(IdentityValues),
    /// The legacy rule, retained byte-for-byte for schemas without identity.
    CreateOnly(BTreeMap<String, String>),
}

fn top_level_stable_hash_value<S, P: PlaceholderKind, B: BindingAddress, D>(
    resource: &Resource<S, P, B, D>,
    attribute: &str,
) -> Option<String> {
    if let Some(prefix) = resource.prefixes.get(attribute) {
        return Some(format!("Prefix({prefix:?})"));
    }

    // Identity intentionally describes authored deferred prefixes too. This is
    // not companion recognition: the canonicalizer admits only concrete Strings.
    let unresolved_prefix = prefix_companion_attribute(attribute);
    resource
        .attributes
        .get(&unresolved_prefix)
        .map(|value| match value {
            Value::Concrete(ConcreteValue::String(prefix)) => {
                format!("Prefix({:?})", prefix.expose_plaintext())
            }
            value => format!("Prefix({})", deterministic_value_string(value)),
        })
        .or_else(|| resource.get_attr(attribute).map(deterministic_value_string))
}

fn value_has_authored_plan_time_expression<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> bool {
    match value {
        Value::Concrete(ConcreteValue::List(values)) => {
            values.iter().all(value_has_authored_plan_time_expression)
        }
        Value::Concrete(ConcreteValue::Map(values)) => {
            values.values().all(value_has_authored_plan_time_expression)
        }
        Value::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::StringList(_)
            | ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Duration(_),
        ) => true,
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => deferred
            .values()
            .into_iter()
            .all(value_has_authored_plan_time_expression),
        Value::Deferred(DeferredValue::ResourceRef { .. } | DeferredValue::BindingRef { .. }) => {
            true
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            value_has_authored_plan_time_expression(value)
                && value_has_authored_plan_time_expression(default)
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            value_has_authored_plan_time_expression(expression.lhs())
                && value_has_authored_plan_time_expression(expression.rhs())
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            parts.iter().all(|part| match part {
                crate::resource::InterpolationPart::Literal(_) => true,
                crate::resource::InterpolationPart::Expr(value) => {
                    value_has_authored_plan_time_expression(value)
                }
            })
        }
        Value::Deferred(DeferredValue::FunctionCall { args, .. })
        | Value::Deferred(DeferredValue::ResolvedFunctionCall { args, .. }) => args
            .iter()
            .all(|argument| value_has_authored_plan_time_expression(argument.walker_value())),
        Value::Deferred(DeferredValue::Access(access)) => {
            value_has_authored_plan_time_expression(access.base())
        }
        // Main retained secret(<ref>) as a FunctionCall until resolution. Its
        // authored reference expression was complete, while literal secrets
        // remained opaque. Keep that addressing rule at the intrinsic arm.
        Value::Deferred(DeferredValue::Secret(payload)) => {
            let content = payload.value();
            content.visit(|value| {
                secret_has_reference_expression(value)
                    && value_has_authored_plan_time_expression(value)
            })
        }
        Value::Deferred(
            DeferredValue::Unavailable { .. }
            | DeferredValue::ProviderFunction(_)
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        ) => false,
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
}

fn secret_has_reference_expression<P: crate::resource::ValueKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> bool {
    !value.root_bindings().is_empty()
}

enum IdentityPathInput<'a, P: PlaceholderKind, B: BindingAddress> {
    /// No value was authored at this path.
    Absent,
    /// An ancestor was written, but its plan-time shape is unavailable, so
    /// the leaf cannot be classified as absent.
    Unavailable,
    GeneratedPrefix(&'a str),
    AuthoredPrefix(&'a Value<P, B>),
    Value(&'a Value<P, B>),
}

/// Missing roots or fields are absent; an unavailable ancestor shape is an error.
fn value_at_identity_path<'a, P: crate::resource::ValueKind, B: BindingAddress>(
    root: Option<&'a Value<P, B>>,
    path: &IdentityPath,
) -> Result<Option<&'a Value<P, B>>, ()> {
    let Some(mut value) = root else {
        return Ok(None);
    };
    for field in path.struct_fields() {
        let Value::Concrete(ConcreteValue::Map(fields)) = value else {
            return Err(());
        };
        let Some(field_value) = fields.get(field) else {
            return Ok(None);
        };
        value = field_value;
    }
    Ok(Some(value))
}

fn identity_path_input<'a, S, P: PlaceholderKind, B: BindingAddress, D>(
    resource: &'a Resource<S, P, B, D>,
    path: &IdentityPath,
) -> IdentityPathInput<'a, P, B> {
    if path.segments().len() == 1 {
        if let Some(prefix) = resource.prefixes.get(path.attribute_name()) {
            return IdentityPathInput::GeneratedPrefix(prefix);
        }
        // Stable identity also fingerprints unrecognized/deferred authored keys;
        // changing this to admission eligibility would change persisted identity.
        if let Some(prefix) = resource
            .attributes
            .get(&prefix_companion_attribute(path.attribute_name()))
        {
            return IdentityPathInput::AuthoredPrefix(prefix);
        }
    }
    match value_at_identity_path(resource.get_attr(path.attribute_name()), path) {
        Ok(None) => IdentityPathInput::Absent,
        Ok(Some(value)) => IdentityPathInput::Value(value),
        Err(()) => IdentityPathInput::Unavailable,
    }
}

fn complete_identity_value<S, P: PlaceholderKind, B: BindingAddress, D>(
    resource: &Resource<S, P, B, D>,
    schema: &ValidatedResourceSchema,
    path: &IdentityPath,
) -> Option<CompleteIdentityValue> {
    let node = schema.effective_node_at_identity_path(path)?;
    let identity_mode = node.identity_mode();
    match identity_path_input(resource, path) {
        IdentityPathInput::Absent if identity_mode.allows_absence() => {
            Some(CompleteIdentityValue::Absent)
        }
        IdentityPathInput::Absent | IdentityPathInput::Unavailable => None,
        IdentityPathInput::GeneratedPrefix(prefix) => {
            Some(CompleteIdentityValue::Prefix(format!("Prefix({prefix:?})")))
        }
        IdentityPathInput::AuthoredPrefix(Value::Concrete(ConcreteValue::String(prefix))) => Some(
            CompleteIdentityValue::Prefix(format!("Prefix({:?})", prefix.expose_plaintext())),
        ),
        IdentityPathInput::AuthoredPrefix(value @ Value::Deferred(_))
            if value_has_authored_plan_time_expression(value) =>
        {
            Some(CompleteIdentityValue::PrefixExpression(
                deterministic_value_string(value),
            ))
        }
        IdentityPathInput::AuthoredPrefix(
            Value::Concrete(
                ConcreteValue::Int(_)
                | ConcreteValue::Float(_)
                | ConcreteValue::Bool(_)
                | ConcreteValue::List(_)
                | ConcreteValue::Map(_)
                | ConcreteValue::StringList(_)
                | ConcreteValue::EnumIdentifier(_)
                | ConcreteValue::CanonicalEnum(_)
                | ConcreteValue::Duration(_),
            )
            | Value::Deferred(_),
        ) => None,
        IdentityPathInput::Value(value @ Value::Deferred(_))
            if value_has_authored_plan_time_expression(value) =>
        {
            Some(CompleteIdentityValue::ReferenceExpression(
                deterministic_value_string(value),
            ))
        }
        IdentityPathInput::Value(value) if value_has_authored_plan_time_expression(value) => {
            schema_canonical_value_string(value, Some(node.field_type()), schema.as_schema().defs())
                .map(CompleteIdentityValue::Written)
        }
        IdentityPathInput::Value(
            Value::Concrete(
                ConcreteValue::String(_)
                | ConcreteValue::Int(_)
                | ConcreteValue::Float(_)
                | ConcreteValue::Bool(_)
                | ConcreteValue::List(_)
                | ConcreteValue::Map(_)
                | ConcreteValue::StringList(_)
                | ConcreteValue::EnumIdentifier(_)
                | ConcreteValue::CanonicalEnum(_)
                | ConcreteValue::Duration(_),
            )
            | Value::Deferred(_),
        ) => None,
        IdentityPathInput::AuthoredPrefix(crate::resource::Value::Reference(never))
        | IdentityPathInput::Value(crate::resource::Value::Reference(never)) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        IdentityPathInput::AuthoredPrefix(crate::resource::Value::Conversion(never))
        | IdentityPathInput::Value(crate::resource::Value::Conversion(never)) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
}

/// Return the immutable schema inputs that participate in an anonymous
/// resource's standard identity hash.
///
/// This is the single selection seam for the identity-only and legacy
/// create-only rules. For both rules, an unresolved top-level
/// `<attribute>_prefix` is treated identically to the same stable user prefix
/// after [`resolve_attr_prefixes`] moves it into [`Resource::prefixes`]. Nested
/// identity paths read their value directly from the enclosing concrete struct.
fn anonymous_identity_inputs<S, P: PlaceholderKind, B: BindingAddress, D>(
    resource: &Resource<S, P, B, D>,
    schema: &ValidatedResourceSchema,
) -> AnonymousIdentityInputs {
    if !schema.identity_paths().is_empty() {
        let mut values = BTreeMap::new();
        let mut missing_paths = Vec::new();
        for path in schema.identity_paths() {
            match complete_identity_value(resource, schema, path) {
                Some(value) => {
                    values.insert(path.clone(), value);
                }
                None => missing_paths.push(path.clone()),
            }
        }
        let values = if missing_paths.is_empty() {
            IdentityValues::Complete(CompleteIdentityValues(values))
        } else {
            IdentityValues::Incomplete { missing_paths }
        };
        AnonymousIdentityInputs::DeclaredIdentity(values)
    } else {
        let values = schema
            .as_schema()
            .create_only_attributes()
            .into_iter()
            .filter_map(|attribute| {
                top_level_stable_hash_value(resource, attribute)
                    .map(|value| (attribute.to_string(), value))
            })
            .collect();
        AnonymousIdentityInputs::CreateOnly(values)
    }
}

fn anonymous_identity_basis(inputs: &AnonymousIdentityInputs) -> AnonymousIdentityBasis {
    match inputs {
        AnonymousIdentityInputs::DeclaredIdentity(IdentityValues::Complete(_)) => {
            AnonymousIdentityBasis::Stable
        }
        AnonymousIdentityInputs::DeclaredIdentity(IdentityValues::Incomplete { .. }) => {
            AnonymousIdentityBasis::IncompleteDeclaredIdentity
        }
        AnonymousIdentityInputs::CreateOnly(values) if !values.is_empty() => {
            AnonymousIdentityBasis::Stable
        }
        AnonymousIdentityInputs::CreateOnly(_) => AnonymousIdentityBasis::AttributeDerived,
    }
}

#[cfg(not(feature = "test-utils"))]
type IdentityHasher = Sha256;
#[cfg(feature = "test-utils")]
type IdentityHasher = crate::identity_recording::RecordingSha256;

fn encode_count(hasher: &mut IdentityHasher, count: usize) {
    let count = u64::try_from(count).expect("identity encoding count fits in u64");
    hasher.update(count.to_le_bytes());
}

fn encode_length_prefixed(hasher: &mut IdentityHasher, value: &[u8]) {
    encode_count(hasher, value.len());
    hasher.update(value);
}

/// Hash schema-declared identity with a versioned canonical byte encoding.
///
/// Encoding `v1` is: domain string; provider-entry count followed by sorted
/// `key,value` UTF-8 strings; identity-path count followed by each path's
/// segment count, a segment tag (`0` attribute, `1` struct field), its UTF-8
/// name, and a value-kind tag (`0` written, `1` reference expression, `2`
/// literal prefix, `3` prefix expression, `4` absent). Kinds `0` through `3`
/// are followed by the deterministic value spelling; kind `4` has no payload.
/// Counts and every string's byte length are unsigned 64-bit little-endian
/// integers. SHA-256 is truncated to its first 32 bits for the existing
/// eight-hex-character address suffix. Tags `0` through `3` are stable and
/// retain their original encodings.
fn hash_declared_identity_inputs(
    provider_identity: &BTreeMap<String, String>,
    identity: &CompleteIdentityValues,
) -> u32 {
    let hasher = Sha256::new();
    #[cfg(not(feature = "test-utils"))]
    let mut hasher = hasher;
    #[cfg(feature = "test-utils")]
    let mut hasher = crate::identity_recording::RecordingSha256::new(hasher, "declared-identity");
    encode_length_prefixed(&mut hasher, b"carina-anonymous-identity-v1");
    encode_count(&mut hasher, provider_identity.len());
    for (key, value) in provider_identity {
        encode_length_prefixed(&mut hasher, key.as_bytes());
        encode_length_prefixed(&mut hasher, value.as_bytes());
    }
    encode_count(&mut hasher, identity.as_map().len());
    for (path, value) in identity.as_map() {
        encode_count(&mut hasher, path.segments().len());
        for segment in path.segments() {
            let (tag, bytes) = match segment {
                IdentityPathSegment::Attribute(name) => (0, name.as_bytes()),
                IdentityPathSegment::StructField(name) => (1, name.as_bytes()),
            };
            hasher.update([tag]);
            encode_length_prefixed(&mut hasher, bytes);
        }
        let (tag, bytes) = match value {
            CompleteIdentityValue::Absent => (4, None),
            CompleteIdentityValue::Written(value) => (0, Some(value.as_bytes())),
            CompleteIdentityValue::ReferenceExpression(value) => (1, Some(value.as_bytes())),
            CompleteIdentityValue::Prefix(value) => (2, Some(value.as_bytes())),
            CompleteIdentityValue::PrefixExpression(value) => (3, Some(value.as_bytes())),
        };
        hasher.update([tag]);
        if let Some(bytes) = bytes {
            encode_length_prefixed(&mut hasher, bytes);
        }
    }
    let digest = hasher.finalize();
    u32::from_be_bytes(digest[..4].try_into().expect("SHA-256 has four bytes"))
}

/// Classify the identity basis for an anonymous resource.
///
/// Returns `None` when the resource has no schema, so its identity basis is
/// unknown. Otherwise, the selected policy input values determine whether the
/// basis is stable. Declared identity is incomplete when any required selected
/// value is absent or any written value has no stable expression at plan time.
/// When-present absence is a complete typed value. Authored resource
/// references are complete because their expressions, rather than their later
/// resolved values, enter the hash.
pub fn classify_anonymous_identity_basis<S, P: PlaceholderKind, B: BindingAddress, D>(
    resource: &Resource<S, P, B, D>,
    registry: &SchemaRegistry,
) -> Option<AnonymousIdentityBasis> {
    let schema = registry.get_for(resource)?;
    Some(anonymous_identity_basis(&anonymous_identity_inputs(
        resource,
        schema.schema(),
    )))
}

#[derive(Debug, Clone)]
struct AnonymousResourceKind {
    provider: String,
    resource_type: String,
    provider_instance: Option<String>,
    module_scope_key: Option<String>,
    module_scope_description: Option<String>,
}

impl PartialEq for AnonymousResourceKind {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for AnonymousResourceKind {}

impl PartialOrd for AnonymousResourceKind {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AnonymousResourceKind {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            &self.provider,
            &self.resource_type,
            &self.provider_instance,
            &self.module_scope_key,
        )
            .cmp(&(
                &other.provider,
                &other.resource_type,
                &other.provider_instance,
                &other.module_scope_key,
            ))
    }
}

impl AnonymousResourceKind {
    fn of<S: AnonymousIdentityModuleSource, P: PlaceholderKind, B: BindingAddress, D>(
        resource: &Resource<S, P, B, D>,
    ) -> Self {
        let module_scope = resource
            .module_source
            .as_ref()
            .and_then(AnonymousIdentityModuleSource::anonymous_scope);
        Self {
            provider: resource.id.provider.clone(),
            resource_type: resource.id.resource_type.clone(),
            provider_instance: resource.id.provider_instance.clone(),
            module_scope_key: module_scope.as_ref().map(|(key, _)| key.clone()),
            module_scope_description: module_scope.map(|(_, description)| description),
        }
    }

    fn display_type(&self) -> String {
        if self.provider.is_empty() {
            self.resource_type.clone()
        } else {
            format!("{}.{}", self.provider, self.resource_type)
        }
    }
}

/// Authored source range retained for one anonymous-identity error member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnonymousIdentitySourceLocation {
    file: PathBuf,
    span: SourceSpan,
}

impl AnonymousIdentitySourceLocation {
    pub fn file(&self) -> &Path {
        &self.file
    }

    pub fn span(&self) -> SourceSpan {
        self.span
    }
}

/// One concrete declaration represented by a typed anonymous-identity error.
///
/// The process-local pending [`ResourceId`] is a system-assigned identity even
/// before a persistent anonymous address can be computed. Carrying it through
/// canonicalization lets source-aware callers map the exact declaration
/// without re-running identity policy on a raw resource shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnonymousIdentityErrorMember {
    resource_id: ResourceId,
    source_locations: Vec<AnonymousIdentitySourceLocation>,
}

impl AnonymousIdentityErrorMember {
    fn from_resource<S: AnonymousIdentityModuleSource, P: PlaceholderKind, B: BindingAddress, D>(
        resource: &Resource<S, P, B, D>,
    ) -> Self {
        let source_locations = if let Some(origin) = resource.loop_provenance.display_origin()
            && let Some(span) = origin.source_span()
        {
            vec![AnonymousIdentitySourceLocation {
                file: PathBuf::from(origin.file()),
                span,
            }]
        } else {
            resource
                .module_source
                .as_ref()
                .into_iter()
                .flat_map(AnonymousIdentityModuleSource::anonymous_authored_locations)
                .map(|(file, span)| AnonymousIdentitySourceLocation { file, span })
                .collect()
        };
        Self {
            resource_id: resource.id.clone(),
            source_locations,
        }
    }

    pub fn resource_id(&self) -> &ResourceId {
        &self.resource_id
    }

    pub fn source_locations(&self) -> &[AnonymousIdentitySourceLocation] {
        &self.source_locations
    }
}

fn anonymous_identity_error_members<
    S: AnonymousIdentityModuleSource,
    P: PlaceholderKind,
    B: BindingAddress,
    D,
>(
    resources: &[Resource<S, P, B, D>],
    resource_indices: &[usize],
) -> Vec<AnonymousIdentityErrorMember> {
    resource_indices
        .iter()
        .map(|&index| AnonymousIdentityErrorMember::from_resource(&resources[index]))
        .collect()
}

/// An anonymous resource whose schema-declared identity cannot produce an
/// address because one or more values have no authored plan-time material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteDeclaredIdentity {
    kind: AnonymousResourceKind,
    missing_paths: Vec<IdentityPath>,
    members: Vec<AnonymousIdentityErrorMember>,
}

impl IncompleteDeclaredIdentity {
    /// Identity paths whose values have no authored plan-time material.
    pub fn missing_paths(&self) -> &[IdentityPath] {
        &self.missing_paths
    }

    /// Every concrete declaration represented by this grouped failure.
    pub fn members(&self) -> &[AnonymousIdentityErrorMember] {
        &self.members
    }
}

impl std::fmt::Display for IncompleteDeclaredIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let paths = self
            .missing_paths
            .iter()
            .map(|path| format!("'{path}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let (value_noun, unavailable_verb, repair_noun) = if self.missing_paths.len() == 1 {
            ("identity value", "is", "the identity value")
        } else {
            ("identity values", "are", "each identity value")
        };
        write!(
            formatter,
            "Anonymous resource of type '{}' cannot derive an address because {value_noun} \
             {paths} {unavailable_verb} not available as a written value or authored expression \
             at plan time. Write {repair_noun} or give the resource a name with `let`.",
            self.kind.display_type(),
        )
    }
}

impl std::error::Error for IncompleteDeclaredIdentity {}

/// Find every anonymous declaration group with incomplete schema-declared
/// identity. Equal failures are grouped so CLI output is deterministic while
/// source-aware callers can still attach the error to each declaration.
pub fn check_incomplete_declared_identities<
    S: AnonymousIdentityModuleSource,
    P: PlaceholderKind,
    B: BindingAddress,
    D,
>(
    resources: &[Resource<S, P, B, D>],
    registry: &SchemaRegistry,
) -> Vec<IncompleteDeclaredIdentity> {
    let mut failures = BTreeMap::<
        (AnonymousResourceKind, Vec<IdentityPath>),
        Vec<AnonymousIdentityErrorMember>,
    >::new();
    for resource in resources {
        if resource.binding.is_some() || resource.id.identity_str().is_some() {
            continue;
        }
        let Some(schema) = registry.get_for(resource) else {
            continue;
        };
        let AnonymousIdentityInputs::DeclaredIdentity(IdentityValues::Incomplete { missing_paths }) =
            anonymous_identity_inputs(resource, schema.schema())
        else {
            continue;
        };
        failures
            .entry((AnonymousResourceKind::of(resource), missing_paths))
            .or_default()
            .push(AnonymousIdentityErrorMember::from_resource(resource));
    }
    failures
        .into_iter()
        .map(
            |((kind, missing_paths), members)| IncompleteDeclaredIdentity {
                kind,
                missing_paths,
                members,
            },
        )
        .collect()
}

/// A group of anonymous resources whose identities would all be derived from
/// mutable attributes within the same ownership scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeDerivedAnonymousResourceConflict {
    kind: AnonymousResourceKind,
}

impl AttributeDerivedAnonymousResourceConflict {
    /// Return whether `resource` is one of the declarations represented by
    /// this conflict. This lets source-aware callers attach the shared error to
    /// each declaration without reimplementing the grouping rule.
    pub fn includes<S: AnonymousIdentityModuleSource, P: PlaceholderKind, B: BindingAddress, D>(
        &self,
        resource: &Resource<S, P, B, D>,
        registry: &SchemaRegistry,
    ) -> bool {
        resource.binding.is_none()
            && classify_anonymous_identity_basis(resource, registry)
                == Some(AnonymousIdentityBasis::AttributeDerived)
            && AnonymousResourceKind::of(resource) == self.kind
    }
}

impl std::fmt::Display for AttributeDerivedAnonymousResourceConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let display_type = self.kind.display_type();
        let provider_instance = self
            .kind
            .provider_instance
            .as_deref()
            .unwrap_or("<default>");
        let scope = self
            .kind
            .module_scope_description
            .as_deref()
            .unwrap_or("the root scope");
        write!(
            f,
            "Anonymous resource identity is derived from mutable attributes for multiple \
             '{display_type}' declarations using provider instance '{provider_instance}' in \
             {scope}. Use `let` bindings to give them distinct stable identities."
        )
    }
}

impl std::error::Error for AttributeDerivedAnonymousResourceConflict {}

/// Why one authored unbound loop cannot receive anonymous identities safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopConflictReason {
    AttributeDerived,
    IdenticalIdentityInputs,
}

#[derive(Debug, Clone)]
struct LoopRewriteMove {
    provider: String,
    resource_type: String,
    from: LegacyLoopAddress,
    to: String,
}

/// A hard anonymous-identity error that can be repaired by binding one loop.
#[derive(Debug, Clone)]
pub struct LoopAnonymousIdentityConflict {
    reason: LoopConflictReason,
    origin: LoopElementOrigin,
    resource_type: String,
    suggested_binding: String,
    moves: Vec<LoopRewriteMove>,
}

impl LoopAnonymousIdentityConflict {
    pub fn origin(&self) -> &LoopElementOrigin {
        &self.origin
    }

    pub fn file(&self) -> &str {
        self.origin.file()
    }

    pub fn line(&self) -> usize {
        self.origin.line()
    }

    pub fn source_span(&self) -> Option<crate::parser::SourceSpan> {
        self.origin.source().source_span()
    }
}

impl std::fmt::Display for LoopAnonymousIdentityConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self.reason {
            LoopConflictReason::AttributeDerived => "derive identity from mutable attributes",
            LoopConflictReason::IdenticalIdentityInputs => "have identical stable identity inputs",
        };
        write!(
            formatter,
            "Anonymous resources produced by the unbound `{}` at {}:{} cannot be identified \
             safely because multiple '{}' elements {reason}.",
            self.origin.kind().loop_kind(),
            self.file(),
            self.line(),
            self.resource_type,
        )?;

        let Some(source) = self.origin.source().source_text() else {
            return Ok(());
        };
        let Some(source) = crate::parser::indexed_bound_loop_rewrite(source) else {
            return Ok(());
        };
        let Some(declaration) = crate::keywords::let_declaration(&self.suggested_binding, &source)
        else {
            return Ok(());
        };
        write!(
            formatter,
            "\nRewrite the loop with a binding and migrate its existing state addresses:\n\n\
             {declaration}",
        )?;
        for migration in &self.moves {
            let display_type = if migration.provider.is_empty() {
                migration.resource_type.clone()
            } else {
                format!("{}.{}", migration.provider, migration.resource_type)
            };
            write!(
                formatter,
                "\n\nmoved {{\n  from = {} {}\n  to = {} {}\n}}",
                display_type,
                crate::parser::display_string_literal(migration.from.exact_state_name()),
                display_type,
                crate::parser::display_string_literal(&migration.to),
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for LoopAnonymousIdentityConflict {}

/// The invariant violated by an anonymous-resource collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnonymousResourceIdentifierCollisionKind {
    /// Distinct identity inputs produced the same generated address.
    SharedAddress,
    /// The declarations have the same complete schema-declared natural key.
    EqualDeclaredIdentity { same_identifier: bool },
}

/// Anonymous declarations that either share one generated address or declare
/// the same complete natural key for one provider and resource type, regardless
/// of provider instance.
#[derive(Debug, Clone)]
pub struct AnonymousResourceIdentifierCollision {
    identifier: String,
    kind: AnonymousResourceIdentifierCollisionKind,
    members: Vec<AnonymousIdentityErrorMember>,
}

impl AnonymousResourceIdentifierCollision {
    /// The shared address, or the first declaration's address when equal
    /// natural keys occur below different module prefixes.
    pub fn identifier(&self) -> &str {
        &self.identifier
    }

    /// The typed invariant violated by this collision.
    pub fn kind(&self) -> AnonymousResourceIdentifierCollisionKind {
        self.kind
    }

    /// Every concrete declaration participating in this collision.
    pub fn members(&self) -> &[AnonymousIdentityErrorMember] {
        &self.members
    }
}

impl std::fmt::Display for AnonymousResourceIdentifierCollision {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let first_type = self.members[0].resource_id.display_type();
        match self.kind {
            AnonymousResourceIdentifierCollisionKind::SharedAddress => write!(
                formatter,
                "Anonymous resource identifier collision: '{}' and '{}' produce the same \
                 identifier '{}'. Use `let` bindings to give them distinct names.",
                first_type,
                self.members[1].resource_id.display_type(),
                self.identifier,
            ),
            AnonymousResourceIdentifierCollisionKind::EqualDeclaredIdentity { same_identifier } => {
                let first_provider_instance = self
                    .members
                    .first()
                    .and_then(|member| member.resource_id.provider_instance.as_deref());
                let provider_scope = if self.members.iter().all(|member| {
                    member.resource_id.provider_instance.as_deref() == first_provider_instance
                }) {
                    "on the same provider route"
                } else {
                    "across provider instances"
                };
                if same_identifier {
                    write!(
                        formatter,
                        "Anonymous resources of type '{}' {provider_scope} have equal declared \
                         identity values and produce address '{}'. Give one of them a name with \
                         `let`.",
                        first_type, self.identifier,
                    )
                } else {
                    write!(
                        formatter,
                        "Anonymous resources of type '{}' {provider_scope} have equal declared \
                         identity values even though their module-scoped addresses differ. Give \
                         one of them a name with `let`.",
                        first_type,
                    )
                }
            }
        }
    }
}

impl std::error::Error for AnonymousResourceIdentifierCollision {}

/// Typed failures from anonymous identity assignment.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AnonymousIdentityError {
    #[error(transparent)]
    IncompleteDeclaredIdentity(Box<IncompleteDeclaredIdentity>),
    #[error(transparent)]
    AttributeDerived(Box<AttributeDerivedAnonymousResourceConflict>),
    #[error(transparent)]
    Collision(#[from] AnonymousResourceIdentifierCollision),
    #[error(transparent)]
    Loop(Box<LoopAnonymousIdentityConflict>),
    #[error(transparent)]
    LegacyMoveTarget(Box<LegacyLoopMoveTargetError>),
    #[error(transparent)]
    Aggregate(AnonymousIdentityErrors),
}

/// Deterministically ordered anonymous-identity failures discovered in one
/// assignment pass.
#[derive(Debug, Clone)]
pub struct AnonymousIdentityErrors(Vec<AnonymousIdentityError>);

impl std::fmt::Display for AnonymousIdentityErrors {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, error) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str("\n\n")?;
            }
            std::fmt::Display::fmt(error, formatter)?;
        }
        Ok(())
    }
}

impl std::error::Error for AnonymousIdentityErrors {}

impl AnonymousIdentityError {
    fn from_errors(mut errors: Vec<Self>) -> Self {
        debug_assert!(!errors.is_empty());
        if errors.len() == 1 {
            errors.pop().expect("one anonymous identity error")
        } else {
            Self::Aggregate(AnonymousIdentityErrors(errors))
        }
    }

    /// Flatten an aggregate into the typed failures it contains. Single
    /// failures are returned unchanged so adapters can report every authored
    /// conflict without parsing display text.
    pub fn into_individual_errors(self) -> Vec<Self> {
        match self {
            Self::Aggregate(errors) => errors
                .0
                .into_iter()
                .flat_map(Self::into_individual_errors)
                .collect(),
            error => vec![error],
        }
    }
}

/// Failure at either typed-input boundary of anonymous identity assignment.
#[derive(Debug, thiserror::Error)]
pub enum AnonymousIdentityComputationError {
    #[error(transparent)]
    ProviderConfig(#[from] crate::value::ProviderConfigCanonicalizationError),
    #[error(transparent)]
    Identity(#[from] AnonymousIdentityError),
}

/// Which anonymous-identity conflicts are policy errors at this call site.
///
/// Generated identifier collisions are representational failures and remain
/// errors under both policies. Recovery commands may permit the broader
/// mutable-attribute ambiguity so broken configuration cannot block destroy
/// or state repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnonymousIdentityConflictPolicy {
    RejectAttributeDerived,
    RepresentabilityOnly,
}

impl AnonymousIdentityConflictPolicy {
    const fn rejects_attribute_derived(self) -> bool {
        matches!(self, Self::RejectAttributeDerived)
    }
}

/// Canonicalize provider identity inputs and assign anonymous resource IDs
/// through the same factory lookup on every plan, editor, and apply path.
pub fn compute_anonymous_identifiers_with_factories<
    S: AnonymousIdentityModuleSource,
    P: PlaceholderKind,
    D,
>(
    resources: CanonicalizedResources<'_, S, P, crate::resource::AbsoluteBindingAddress, D>,
    providers: &[crate::parser::ProviderConfig<P, crate::resource::AbsoluteBindingAddress>],
    factories: &[Box<dyn ProviderFactory>],
    registry: &SchemaRegistry,
    conflict_policy: AnonymousIdentityConflictPolicy,
) -> Result<(), AnonymousIdentityComputationError> {
    let providers =
        crate::value::canonicalize_provider_configs_with_schemas(providers, &|provider_name| {
            crate::provider::find_factory(factories, provider_name)
                .map(|factory| factory.schema_witness().config().clone())
        })?;
    compute_anonymous_identifiers_with_provider_configs(
        resources,
        &providers,
        registry,
        conflict_policy,
        &|provider_name| {
            crate::provider::find_factory(factories, provider_name)
                .map(|factory| {
                    factory
                        .identity_attributes()
                        .into_iter()
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        },
    )?;
    Ok(())
}

impl From<AttributeDerivedAnonymousResourceConflict> for AnonymousIdentityError {
    fn from(error: AttributeDerivedAnonymousResourceConflict) -> Self {
        Self::AttributeDerived(Box::new(error))
    }
}

impl From<IncompleteDeclaredIdentity> for AnonymousIdentityError {
    fn from(error: IncompleteDeclaredIdentity) -> Self {
        Self::IncompleteDeclaredIdentity(Box::new(error))
    }
}

impl From<LoopAnonymousIdentityConflict> for AnonymousIdentityError {
    fn from(error: LoopAnonymousIdentityConflict) -> Self {
        Self::Loop(Box::new(error))
    }
}

impl From<LegacyLoopMoveTargetError> for AnonymousIdentityError {
    fn from(error: LegacyLoopMoveTargetError) -> Self {
        Self::LegacyMoveTarget(Box::new(error))
    }
}

/// An operator-written move whose destination is one of Carina's historical
/// synthetic loop identities.
#[derive(Debug, Clone)]
pub struct LegacyLoopMoveTargetError {
    target: StateBlockAddress,
    replacement: Option<StateBlockAddress>,
    destination: StateBlockDestination,
    source_span: Option<SourceSpan>,
}

#[derive(Debug, Clone, Copy)]
enum StateBlockDestination {
    Import,
    Moved,
}

impl StateBlockDestination {
    const fn field_name(self) -> &'static str {
        match self {
            Self::Import => "import.to",
            Self::Moved => "moved.to",
        }
    }
}

impl LegacyLoopMoveTargetError {
    pub fn target(&self) -> &StateBlockAddress {
        &self.target
    }

    pub fn source_span(&self) -> Option<SourceSpan> {
        self.source_span
    }
}

fn display_state_block_address(address: &StateBlockAddress) -> String {
    format!(
        "{} {}",
        address.display_type(),
        crate::parser::display_string_literal(address.name_str()),
    )
}

impl std::fmt::Display for LegacyLoopMoveTargetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "The `{}` address {} is a legacy synthetic loop address and cannot be a \
             destination.",
            self.destination.field_name(),
            display_state_block_address(&self.target),
        )?;
        if let Some(replacement) = &self.replacement {
            write!(
                formatter,
                " Use the current anonymous address {} instead.",
                display_state_block_address(replacement),
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for LegacyLoopMoveTargetError {}

fn has_legacy_synthetic_identity_segment(identity: &str) -> bool {
    let mut characters = identity.chars().peekable();
    let mut at_segment_start = true;
    let mut bracket_depth = 0usize;
    let mut quote = None;
    let mut escaped = false;

    while let Some(character) = characters.next() {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == delimiter {
                quote = None;
            }
            continue;
        }
        if bracket_depth > 0 {
            match character {
                '\'' | '"' => quote = Some(character),
                '[' => bracket_depth += 1,
                ']' => bracket_depth -= 1,
                _ => {}
            }
            continue;
        }
        match character {
            '[' => {
                bracket_depth = 1;
                at_segment_start = false;
            }
            '.' => at_segment_start = true,
            '_' if at_segment_start => {
                if !matches!(characters.peek().copied(), None | Some('[' | '.')) {
                    return true;
                }
                at_segment_start = false;
            }
            _ => at_segment_start = false,
        }
    }

    false
}

/// Reject historical synthetic loop identities as state-block destinations.
///
/// A legacy identity remains valid as `moved.from`, which is how users can
/// explicitly migrate old state to a newly bound loop. It is never a valid
/// `moved.to` or `import.to` address. When provenance points to exactly one
/// current resource, include that resource's resolved address in the repair
/// text.
pub fn check_legacy_loop_move_targets<S, D>(
    state_blocks: &[StateBlock<impl PlaceholderKind, impl crate::resource::BindingAddress>],
    resources: &[Resource<S, impl PlaceholderKind, impl crate::resource::BindingAddress, D>],
) -> Vec<LegacyLoopMoveTargetError> {
    state_blocks
        .iter()
        .filter_map(|block| {
            let (target, destination, source_span) = match block {
                StateBlock::Import {
                    to,
                    to_location,
                    id: _,
                } => (
                    to.clone(),
                    StateBlockDestination::Import,
                    to_location
                        .as_ref()
                        .map(crate::parser::DeclarationLocation::span),
                ),
                StateBlock::Moved { addresses } => (
                    addresses.to(),
                    StateBlockDestination::Moved,
                    addresses.to_span(),
                ),
                StateBlock::Removed { from: _ } => return None,
            };
            let is_desired_address = resources
                .iter()
                .any(|resource| target.matches_resource_id(&resource.id));
            if is_desired_address {
                return None;
            }
            let has_reserved_segment = has_legacy_synthetic_identity_segment(target.name_str());

            let mut replacements = Vec::new();
            for resource in resources {
                if resource.id.provider != target.provider
                    || resource.id.resource_type != target.resource_type
                {
                    continue;
                }
                let Some(identity) = resource.id.identity() else {
                    continue;
                };
                if !resource
                    .loop_provenance
                    .legacy_candidates(identity)
                    .iter()
                    .any(|legacy| legacy.exact_state_name() == target.name_str())
                {
                    continue;
                }
                let replacement = StateBlockAddress::new(
                    resource.id.provider.clone(),
                    resource.id.resource_type.clone(),
                    identity.clone(),
                );
                if !replacements.contains(&replacement) {
                    replacements.push(replacement);
                }
            }

            if !has_reserved_segment && replacements.is_empty() {
                return None;
            }

            Some(LegacyLoopMoveTargetError {
                target,
                replacement: match replacements.as_slice() {
                    [replacement] => Some(replacement.clone()),
                    _ => None,
                },
                destination,
                source_span,
            })
        })
        .collect()
}

/// Find ambiguous anonymous-resource groups before any generated identity is
/// assigned. A mutable-attribute identity is safe to reconcile only when it is
/// the sole anonymous declaration of its kind and ownership scope.
pub fn check_attribute_derived_anonymous_resource_conflicts<
    S: AnonymousIdentityModuleSource,
    P: PlaceholderKind,
    B: BindingAddress,
    D,
>(
    resources: &[Resource<S, P, B, D>],
    registry: &SchemaRegistry,
) -> Vec<AttributeDerivedAnonymousResourceConflict> {
    let mut counts = BTreeMap::<AnonymousResourceKind, usize>::new();
    for resource in resources {
        if resource.binding.is_some()
            || classify_anonymous_identity_basis(resource, registry)
                != Some(AnonymousIdentityBasis::AttributeDerived)
        {
            continue;
        }
        *counts
            .entry(AnonymousResourceKind::of(resource))
            .or_default() += 1;
    }

    counts
        .into_iter()
        .filter_map(|(kind, declaration_count)| {
            (declaration_count >= 2).then_some(AttributeDerivedAnonymousResourceConflict { kind })
        })
        .collect()
}

/// Return bindings that must be retained because anonymizing the resource
/// could make its identity ambiguous or impossible to derive.
///
/// Schema-backed attribute-derived groups need bindings when at least two
/// resources of the same kind share an ownership scope. Schema-less resources
/// are always retained conservatively: plan cannot derive an anonymous
/// identity for them, so removing the binding would turn valid lint advice
/// into a later hard error. Stable and singleton attribute-derived resources
/// remain safe to anonymize.
pub(crate) fn identity_required_bindings<
    S: AnonymousIdentityModuleSource,
    P: PlaceholderKind,
    B: BindingAddress,
    D,
>(
    resources: &[Resource<S, P, B, D>],
    registry: &SchemaRegistry,
) -> HashSet<String> {
    let mut required = HashSet::new();
    let mut resources_by_kind =
        BTreeMap::<AnonymousResourceKind, Vec<&Resource<S, P, B, D>>>::new();
    for resource in resources {
        match classify_anonymous_identity_basis(resource, registry) {
            None => {
                if let Some(binding) = &resource.binding {
                    required.insert(binding.to_string());
                }
            }
            Some(AnonymousIdentityBasis::AttributeDerived) => {
                resources_by_kind
                    .entry(AnonymousResourceKind::of(resource))
                    .or_default()
                    .push(resource);
            }
            Some(AnonymousIdentityBasis::IncompleteDeclaredIdentity) => {
                if let Some(binding) = &resource.binding {
                    required.insert(binding.to_string());
                }
            }
            Some(AnonymousIdentityBasis::Stable) => {}
        }
    }

    required.extend(
        resources_by_kind
            .into_values()
            .filter(|resources| resources.len() >= 2)
            .flatten()
            .filter_map(|resource| resource.binding.as_ref().map(ToString::to_string)),
    );
    required
}

const PREFIX_COMPANION_SUFFIX: &str = "_prefix";

fn prefix_companion_attribute(base: &str) -> String {
    format!("{base}{PREFIX_COMPANION_SUFFIX}")
}

/// Return an authored value view with canonical prefix metadata and reconciled
/// destination values. Preserve other authored expressions and dependency operands.
///
/// Consumed prefix companions are removed from this view. Resolve dependency
/// provenance from the uncarried authored resource instead.
pub(crate) fn resource_with_canonical_prefixes<S, C, D>(
    canonical: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        C,
    >,
    mut authored: Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
) -> Resource<S, crate::resource::NoPlaceholder, crate::resource::AbsoluteBindingAddress, D> {
    carry_prefix_canonicalization(canonical, &mut authored);
    authored
}

/// Carry canonical prefix metadata and reconciled values onto an authored resource.
/// Other authored attributes retain their unresolved expressions.
pub(crate) fn carry_prefix_canonicalization<S, C, D>(
    canonical: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        C,
    >,
    authored: &mut Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
) {
    authored.prefixes.clone_from(&canonical.prefixes);
    for attribute in canonical.prefixes.keys() {
        authored
            .attributes
            .shift_remove(&prefix_companion_attribute(attribute));
        if let Some(value) = canonical.attributes.get(attribute) {
            authored.attributes.insert(attribute.clone(), value.clone());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ResourcePrefixSource(());

/// A blocking prefix rejection. Its reason cannot contain a deferred finding.
#[derive(Debug, Clone, PartialEq)]
pub struct AttributePrefixRejection {
    resource: ResourceId,
    prefix: String,
    failure: AttributePrefixRejectionReason,
    owner: crate::finding::FindingOwner,
}
#[derive(Debug, Clone, PartialEq)]
enum AttributePrefixRejectionReason {
    Empty,
    Conflict(String),
}

/// A non-blocking companion finding; siblings still enter resource admission.
#[derive(Debug, Clone, PartialEq)]
pub struct DeferredPrefixFinding {
    resource: ResourceId,
    prefix: String,
    base: String,
    dependencies: Box<DeferredPrefixDependencies>,
    owner: crate::finding::FindingOwner,
}

/// Reporting can present both kinds; admission and name resolution use the
/// separate typed collections below, never this presentation union.
#[derive(Debug, Clone, PartialEq)]
pub enum AttributePrefixFinding {
    Rejection(AttributePrefixRejection),
    Deferred(DeferredPrefixFinding),
}
impl From<AttributePrefixRejection> for AttributePrefixFinding {
    fn from(value: AttributePrefixRejection) -> Self {
        Self::Rejection(value)
    }
}
impl From<DeferredPrefixFinding> for AttributePrefixFinding {
    fn from(value: DeferredPrefixFinding) -> Self {
        Self::Deferred(value)
    }
}
impl From<&AttributePrefixRejection> for AttributePrefixFinding {
    fn from(value: &AttributePrefixRejection) -> Self {
        value.clone().into()
    }
}
impl From<&DeferredPrefixFinding> for AttributePrefixFinding {
    fn from(value: &DeferredPrefixFinding) -> Self {
        value.clone().into()
    }
}

/// A rejected caller-value projection must contain an actual rejection.
/// Deferred findings remain available for reporting alongside that rejection.
#[derive(Debug, Clone)]
pub struct RejectedPrefixValues {
    first: Box<AttributePrefixRejection>,
    rest: Vec<AttributePrefixRejection>,
    companions: PrefixObligations,
}
impl RejectedPrefixValues {
    pub fn rejections(&self) -> impl Iterator<Item = &AttributePrefixRejection> {
        std::iter::once(self.first.as_ref()).chain(&self.rest)
    }
    #[cfg(test)]
    pub(crate) fn deferred_findings(&self) -> &[DeferredPrefixFinding] {
        self.companions.deferred_findings()
    }
    pub fn into_live_findings(self) -> Vec<AttributePrefixFinding> {
        let Self {
            first,
            rest,
            companions,
        } = self;
        PrefixFindings {
            rejections: std::iter::once(*first).chain(rest).collect(),
            companions,
        }
        .into_live_findings()
    }
}

/// Recognition retains rejections and companion obligations together.
/// Consuming a prefix outcome exposes its deferred/argument side too.
/// ```compile_fail,E0599
/// use carina_core::identifier::{AttributePrefixRejection, PrefixFindings};
/// fn discard_deferred(findings: PrefixFindings) -> Vec<AttributePrefixRejection> {
///     findings.into_rejections()
/// }
/// ```
/// An owning extractor cannot discard the companion side either:
/// ```compile_fail,E0599
/// use carina_core::identifier::{AttributePrefixRejection, PrefixFindings};
/// fn discard_arguments(findings: PrefixFindings) -> Vec<AttributePrefixRejection> {
///     findings.into_parts().0
/// }
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct PrefixFindings {
    rejections: Vec<AttributePrefixRejection>,
    companions: PrefixObligations,
}
impl PrefixFindings {
    pub fn rejections(&self) -> &[AttributePrefixRejection] {
        &self.rejections
    }
    #[cfg(test)]
    pub(crate) fn deferred_findings(&self) -> &[DeferredPrefixFinding] {
        self.companions.deferred_findings()
    }
    /// Publish the complete prefix outcome. A Live caller cannot separate and
    /// discard formal-argument obligations from the findings that replace them.
    pub fn into_live_findings(self) -> Vec<AttributePrefixFinding> {
        let Self {
            rejections,
            companions,
        } = self;
        rejections
            .into_iter()
            .map(Into::into)
            .chain(companions.into_live_findings().into_iter().map(Into::into))
            .collect()
    }
    pub fn is_empty(&self) -> bool {
        self.rejections.is_empty() && self.companions.is_empty()
    }
}

/// A deferred companion always retains a cause; it cannot masquerade as an
/// unrecognized attribute or authorize ordinary required-attribute admission.
#[derive(Debug, Clone, PartialEq)]
struct DeferredPrefixDependencies {
    first: PrefixDependency,
    rest: Vec<PrefixDependency>,
}

/// Recognition retains the reference kind even when its name is redacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrefixDependencyKind {
    ProviderAttribute,
    ModuleOutput,
    UpstreamExport,
    ResourceInput,
    // Managed-input origin attribution applies only to ResourceInput.
    DataSourceAttribute,
    UnresolvedReference,
}

#[derive(Debug, Clone, PartialEq)]
struct PrefixDependency {
    path: String,
    through: Option<String>,
    kind: PrefixDependencyKind,
}

impl std::fmt::Display for PrefixDependency {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "'{}'", self.path)?;
        if let Some(alias) = &self.through {
            write!(formatter, " (through '{alias}')")?;
        }
        Ok(())
    }
}

impl std::fmt::Display for DeferredPrefixDependencies {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.first.fmt(formatter)?;
        for dependency in &self.rest {
            write!(formatter, " and {dependency}")?;
        }
        Ok(())
    }
}

impl AttributePrefixRejection {
    pub fn owner(&self) -> &crate::finding::FindingOwner {
        &self.owner
    }
    pub fn location(&self) -> Option<&crate::parser::DeclarationLocation> {
        self.owner.location()
    }
    fn semantic_message(&self) -> String {
        match &self.failure {
            AttributePrefixRejectionReason::Empty => format!("'{}' cannot be empty", self.prefix),
            AttributePrefixRejectionReason::Conflict(base) => {
                format!("cannot specify both '{}' and '{}'", self.prefix, base)
            }
        }
    }
    pub fn diagnostic_message(&self) -> String {
        self.to_string()
    }
}
impl std::fmt::Display for AttributePrefixRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.resource, self.semantic_message())
    }
}
impl std::error::Error for AttributePrefixRejection {}

impl DeferredPrefixFinding {
    pub fn owner(&self) -> &crate::finding::FindingOwner {
        &self.owner
    }
    pub fn location(&self) -> Option<&crate::parser::DeclarationLocation> {
        self.owner.location()
    }
    pub fn diagnostic_message(&self) -> String {
        deferred_prefix_message(&self.prefix, &self.base, &self.dependencies)
    }
}
/// Render every reason here; recognition supplies kinds, never rendered names.
fn deferred_prefix_message(
    prefix: &str,
    base: &str,
    dependencies: &DeferredPrefixDependencies,
) -> String {
    // Keep this match exhaustive: a new reference kind needs a wording decision.
    let clause = |kind| match kind {
        PrefixDependencyKind::ProviderAttribute => "which is known only after apply",
        PrefixDependencyKind::ModuleOutput
        | PrefixDependencyKind::UpstreamExport
        | PrefixDependencyKind::ResourceInput
        | PrefixDependencyKind::DataSourceAttribute
        | PrefixDependencyKind::UnresolvedReference => {
            "which is not resolved when names are generated"
        }
    };
    let dependencies = if dependencies
        .rest
        .iter()
        .all(|dependency| clause(dependency.kind) == clause(dependencies.first.kind))
    {
        let reason = clause(dependencies.first.kind);
        format!("{dependencies}, {reason}")
    } else {
        std::iter::once(&dependencies.first)
            .chain(&dependencies.rest)
            .map(|dependency| {
                let reason = clause(dependency.kind);
                format!("{dependency}, {reason}")
            })
            .collect::<Vec<_>>()
            .join(", and ")
    };
    format!(
        "'{prefix}' must be known at plan time to generate '{base}', but it depends on {dependencies}"
    )
}
impl std::fmt::Display for DeferredPrefixFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = self.diagnostic_message();
        write!(f, "{}: {message}", self.resource)
    }
}
impl std::error::Error for DeferredPrefixFinding {}

impl AttributePrefixFinding {
    pub fn owner(&self) -> &crate::finding::FindingOwner {
        match self {
            Self::Rejection(finding) => finding.owner(),
            Self::Deferred(finding) => finding.owner(),
        }
    }
    pub(crate) fn resource_id(&self) -> &ResourceId {
        match self {
            Self::Rejection(finding) => &finding.resource,
            Self::Deferred(finding) => &finding.resource,
        }
    }
    pub fn location(&self) -> Option<&crate::parser::DeclarationLocation> {
        self.owner().location()
    }
    pub fn diagnostic_message(&self) -> String {
        match self {
            Self::Rejection(finding) => finding.diagnostic_message(),
            Self::Deferred(finding) => finding.diagnostic_message(),
        }
    }
}
impl std::fmt::Display for AttributePrefixFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejection(finding) => finding.fmt(f),
            Self::Deferred(finding) => finding.fmt(f),
        }
    }
}
impl std::error::Error for AttributePrefixFinding {}

/// Resolve `<attr>_prefix` meta-attributes in resources.
///
/// For each resource attribute ending in `_prefix`, checks if the base attribute
/// (without `_prefix`) exists in the schema as a string-compatible type. If so:
/// - Removes the `_prefix` attribute
/// - Stores the prefix in `resource.prefixes`
/// - Records pending name intent for allocation during final create preparation
///
/// Errors if both `<attr>_prefix` and `<attr>` are specified, or if prefix is empty.
pub fn resolve_attr_prefixes<
    X,
    P: PlaceholderKind,
    T: PlaceholderKind,
    D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
    B: BindingAddress,
>(
    file: &mut crate::parser::File<X, P, T, D, B>,
    registry: &SchemaRegistry,
) -> Result<(), String> {
    let errors = resolve_attr_prefix_findings(file, registry).into_live_findings();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

/// All entry points require the retained file environment; a resource slice
/// alone cannot attribute aliases or module-argument dependencies.
pub fn resolve_attr_prefix_findings<
    X,
    P: PlaceholderKind,
    T: PlaceholderKind,
    D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
    B: BindingAddress,
>(
    file: &mut crate::parser::File<X, P, T, D, B>,
    registry: &SchemaRegistry,
) -> PrefixFindings {
    prefix::resolve_file(file, registry)
}

/// State information needed for prefix reconciliation.
///
/// Issued names can only be read from a persisted pending record:
///
/// ```compile_fail,E0451
/// use carina_core::{identifier::PrefixStateInfo, provider::IssuedNames};
/// let info = PrefixStateInfo {
///     prefixes: Default::default(),
///     attribute_values: Default::default(),
///     issued_names: IssuedNames::NotRecorded,
/// };
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::{identifier::PrefixStateInfo, provider::IssuedNames};
/// fn replace(info: &mut PrefixStateInfo) { info.issued_names = IssuedNames::NotRecorded; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::identifier::PrefixStateInfo;
/// fn read(info: &PrefixStateInfo) { let _ = &info.prefixes; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::identifier::PrefixStateInfo;
/// fn replace(info: &mut PrefixStateInfo) { info.prefixes = Default::default(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::identifier::PrefixStateInfo;
/// fn read(info: &PrefixStateInfo) { let _ = &info.attribute_values; }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::identifier::PrefixStateInfo;
/// fn replace(info: &mut PrefixStateInfo) { info.attribute_values = Default::default(); }
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::identifier::PrefixStateInfo;
/// fn read(info: &PrefixStateInfo) { let _ = &info.issued_names; }
/// ```
///
#[derive(Clone)]
pub struct PrefixStateInfo {
    /// Attribute prefixes stored in state (e.g., {"bucket_name": "my-app-"})
    prefixes: BTreeMap<String, String>,
    /// Attribute values available for prefix reconciliation.
    attribute_values: BTreeMap<String, PrefixStateValue>,
    /// Prefix-generated names sent by an unfinished create, if recorded.
    issued_names: IssuedNames,
}

impl PrefixStateInfo {
    pub(crate) fn from_state_row(
        row: &crate::state_document::DecodedResourceState,
        current: Option<&crate::resource::SnapshotState>,
    ) -> Option<Self> {
        use crate::state_document::CurrentInstance;

        let (persisted_values, persisted_marker, issued_names) = match row.current() {
            CurrentInstance::Applied {
                attributes,
                partial_read,
                ..
            }
            | CurrentInstance::MissingIdentifier {
                attributes,
                partial_read,
                ..
            } => (
                attributes.plain_string_values(),
                partial_read.as_ref(),
                IssuedNames::NotRecorded,
            ),
            CurrentInstance::CreateInFlight { pending } => {
                (BTreeMap::new(), None, pending.issued_names().clone())
            }
            CurrentInstance::None | CurrentInstance::CreateOutcomeUnknown { .. } => return None,
        };
        let mut attribute_values = BTreeMap::new();
        if let Some(current) = current {
            attribute_values.extend(current.attributes.iter().filter_map(|(name, value)| {
                let Value::Concrete(ConcreteValue::String(value)) = value else {
                    return None;
                };
                Some((
                    name.clone(),
                    PrefixStateValue::Known(value.expose_plaintext().to_string()),
                ))
            }));
            if let Some(marker) = current.partial_read.as_ref() {
                for attribute in marker.missing_attributes() {
                    attribute_values
                        .entry(attribute.clone())
                        .or_insert_with(|| {
                            PrefixStateValue::PendingReRead(marker.pending().clone())
                        });
                }
            }
            for (name, value) in persisted_values {
                attribute_values
                    .entry(name)
                    .or_insert(PrefixStateValue::Known(value));
            }
        } else {
            attribute_values.extend(
                persisted_values
                    .into_iter()
                    .map(|(name, value)| (name, PrefixStateValue::Known(value))),
            );
            if let Some(marker) = persisted_marker {
                for attribute in marker.missing_attributes() {
                    attribute_values
                        .entry(attribute.clone())
                        .or_insert_with(|| {
                            PrefixStateValue::PendingReRead(marker.pending().clone())
                        });
                }
            }
        }
        Some(Self {
            prefixes: row.prefixes().clone(),
            attribute_values,
            issued_names,
        })
    }
}

/// Persisted prefix value, including the typed case where a completed create
/// could not read the generated name back yet.
#[derive(Clone)]
pub enum PrefixStateValue {
    Known(String),
    PendingReRead(PendingReRead),
}

/// Route-exact prefix inputs built only from complete decoded rows.
/// Refreshed snapshots are indexed by their own complete resource IDs.
/// Raw row construction stays inside core; public inputs must be complete decoded documents.
///
/// ```compile_fail,E0624
/// use carina_core::{identifier::PrefixReconciliation, state_document::DecodedResourceState};
/// fn bypass(row: &DecodedResourceState) {
///     let _ = PrefixReconciliation::from_state_rows([row], std::iter::empty());
/// }
/// ```
#[derive(Clone, Default)]
pub struct PrefixReconciliation {
    by_id: HashMap<ResourceId, PrefixStateInfo>,
}

impl PrefixReconciliation {
    /// Build the view using only rows owned by complete decoded documents.
    pub fn from_state_documents<'rows, 'current>(
        documents: impl IntoIterator<Item = &'rows crate::state_document::DecodedStateDocument>,
        current: impl IntoIterator<Item = &'current crate::resource::SnapshotState>,
    ) -> Self {
        Self::from_state_rows(
            documents
                .into_iter()
                .flat_map(|document| document.resources()),
            current,
        )
    }

    pub(crate) fn from_state_rows<'rows, 'current>(
        rows: impl IntoIterator<Item = &'rows crate::state_document::DecodedResourceState>,
        current: impl IntoIterator<Item = &'current crate::resource::SnapshotState>,
    ) -> Self {
        let current: HashMap<_, _> = current
            .into_iter()
            .map(|state| (&state.id, state))
            .collect();
        let by_id = rows
            .into_iter()
            .filter_map(|row| {
                let id = row.id().into_inner();
                let info = row.prefix_state_info(current.get(&id).copied())?;
                Some((id, info))
            })
            .collect();
        Self { by_id }
    }
}

/// Reconcile prefixed names with existing state.
///
/// For resources that have prefixes and a matching entry in state (same prefix),
/// reuses the existing name from state instead of pending creation intent.
/// If the prefix has changed or there's no state match, keeps the pending name.
///
/// Arbitrary per-resource prefix views cannot be supplied by a caller:
///
/// ```compile_fail,E0308
/// use carina_core::{identifier::{reconcile_prefixed_names, PrefixStateInfo}, resource::Resource};
/// fn bypass(resources: &mut [Resource], lookup: &dyn Fn(&str, &str, &str) -> Option<PrefixStateInfo>) {
///     reconcile_prefixed_names(resources, lookup);
/// }
/// ```
pub fn reconcile_prefixed_names(resources: &mut [Resource], state: &PrefixReconciliation) {
    for resource in resources.iter_mut() {
        if resource.prefixes.is_empty() {
            continue;
        }
        let Some(state_info) = state.by_id.get(&resource.id) else {
            continue;
        };

        let issued_values = match &state_info.issued_names {
            IssuedNames::NotRecorded => BTreeMap::new(),
            IssuedNames::Recorded(names) => names
                .attributes()
                .plain_string_values()
                .into_iter()
                .map(|(attribute, name)| (attribute, PrefixStateValue::Known(name)))
                .collect(),
        };

        let updates: Vec<_> = resource
            .prefixes
            .iter()
            .filter_map(|(attr_name, prefix)| {
                if let Some(state_prefix) = state_info.prefixes.get(attr_name)
                    && state_prefix == prefix
                {
                    state_info
                        .attribute_values
                        .get(attr_name)
                        .or_else(|| issued_values.get(attr_name))
                        .map(|value| {
                            let value = match value {
                                PrefixStateValue::Known(name) => {
                                    Value::Concrete(ConcreteValue::String(name.clone().into()))
                                }
                                PrefixStateValue::PendingReRead(pending) => {
                                    Value::Deferred(DeferredValue::Unknown(
                                        ApplyTimeUnknown::PendingReRead(pending.clone()),
                                    ))
                                }
                            };
                            (attr_name.clone(), value)
                        })
                } else {
                    None
                }
            })
            .collect();
        for (attr_name, value) in updates {
            resource.set_attr(attr_name, value);
        }
    }
}

/// Produce a deterministic string representation of a Value for hashing.
///
/// Unlike `format!("{:?}", value)`, this ensures Map entries are sorted by key,
/// so the output is consistent across runs (HashMap iteration order is random).
pub(crate) fn deterministic_value_string<P: crate::resource::ValueKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> String {
    match value {
        Value::Deferred(DeferredValue::ProviderFunction(call)) => call.identity_label(),

        Value::Deferred(DeferredValue::ModuleIf(deferred)) => format!(
            "ModuleIf({}, {}, {})",
            deterministic_value_string(deferred.condition().value()),
            deterministic_value_string(deferred.then_value()),
            deterministic_value_string(deferred.else_value())
        ),
        Value::Concrete(ConcreteValue::String(s)) => {
            format!("String({:?})", s.expose_plaintext())
        }
        Value::Concrete(ConcreteValue::EnumIdentifier(s)) => {
            format!("EnumIdentifier({:?})", s.as_str())
        }
        Value::Concrete(ConcreteValue::CanonicalEnum(c)) => {
            format!("EnumApiValue({:?})", c.api_value())
        }
        Value::Concrete(ConcreteValue::Int(i)) => format!("Int({})", i),
        Value::Concrete(ConcreteValue::Float(f)) => format!("Float({})", f),
        Value::Concrete(ConcreteValue::Bool(b)) => format!("Bool({})", b),
        Value::Concrete(ConcreteValue::Duration(d)) => format!("Duration({})", d.as_secs()),
        Value::Concrete(ConcreteValue::List(items)) => {
            let parts: Vec<String> = items.iter().map(deterministic_value_string).collect();
            format!("List([{}])", parts.join(", "))
        }
        Value::Concrete(ConcreteValue::StringList(items)) => {
            let parts: Vec<String> = items
                .iter()
                .map(|s| format!("{:?}", s.expose_plaintext()))
                .collect();
            format!("StringList([{}])", parts.join(", "))
        }
        Value::Concrete(ConcreteValue::Map(map)) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            let parts: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{:?}: {}", k, deterministic_value_string(v)))
                .collect();
            format!("Map({{{}}})", parts.join(", "))
        }
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            format!("ResourceRef({})", path.to_plaintext_dot_string())
        }
        Value::Deferred(DeferredValue::BindingRef { binding }) => {
            format!("BindingRef({})", binding)
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => format!(
            "Coalesce({}, {})",
            deterministic_value_string(value),
            deterministic_value_string(default)
        ),
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => format!(
            "IntegerArithmetic({:?}, {}, {})",
            expression.op(),
            deterministic_value_string(expression.lhs()),
            deterministic_value_string(expression.rhs())
        ),
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            use crate::resource::InterpolationPart;
            let strs: Vec<String> = parts
                .iter()
                .map(|p| match p {
                    InterpolationPart::Literal(s) => {
                        format!("Literal({:?})", s.expose_plaintext())
                    }
                    InterpolationPart::Expr(v) => {
                        format!("Expr({})", deterministic_value_string(v))
                    }
                })
                .collect();
            format!("Interpolation([{}])", strs.join(", "))
        }
        Value::Deferred(
            DeferredValue::FunctionCall { name, args, .. }
            | DeferredValue::Unavailable { name, args, .. },
        ) => {
            let arg_strs: Vec<String> = args
                .iter()
                .map(|argument| deterministic_value_string(argument.walker_value()))
                .collect();
            format!("FunctionCall({}({}))", name, arg_strs.join(", "))
        }
        Value::Deferred(DeferredValue::ResolvedFunctionCall { function, args, .. }) => {
            let arg_strs: Vec<String> = args
                .iter()
                .map(|argument| deterministic_value_string(argument.walker_value()))
                .collect();
            format!("FunctionCall({}({}))", function.name, arg_strs.join(", "))
        }
        Value::Deferred(DeferredValue::Access(access)) => format!(
            "Access({}{})",
            deterministic_value_string(access.base()),
            access.step().to_plaintext_dot_string()
        ),
        Value::Deferred(DeferredValue::Secret(inner)) => {
            if let Some(label) = inner.provider_function_identity_label() {
                return label.to_owned();
            }
            let content = inner.value();
            content
                .try_project_plaintext(|value| {
                    let material = if secret_has_reference_expression(value) {
                        format!(
                            "FunctionCall(secret({}))",
                            deterministic_value_string(value)
                        )
                    } else {
                        format!("Secret({})", deterministic_value_string(value))
                    };
                    Ok::<_, std::convert::Infallible>(material)
                })
                .unwrap()
        }
        Value::Deferred(DeferredValue::Unknown(reason)) => {
            use crate::resource::ApplyTimeUnknown;
            // Variant labels feed identity hashes; keep them stable across Rust renames.
            match reason {
                ApplyTimeUnknown::PendingPrefixName(pending) => {
                    format!("Unknown(PendingPrefixName({:?}))", pending.prefix())
                }
                ApplyTimeUnknown::PendingReRead(pending) => match pending.reason() {
                    crate::resource::ReReadReason::Incomplete { detail } => {
                        format!("Unknown(PendingReRead(Incomplete({:?})))", detail.as_str())
                    }
                    crate::resource::ReReadReason::ReadFailed { detail } => {
                        format!("Unknown(PendingReRead(ReadFailed({:?})))", detail.as_str())
                    }
                    crate::resource::ReReadReason::NotFound => {
                        "Unknown(PendingReRead(NotFound))".to_string()
                    }
                },
            }
        }
        Value::Deferred(DeferredValue::Placeholder(placeholder))
            if placeholder.redacted_secret_hash().is_some() =>
        {
            format!(
                "RedactedSecret(_secret:{})",
                placeholder
                    .redacted_secret_hash()
                    .expect("checked hash leaf")
                    .encoded_digest()
            )
        }
        Value::Deferred(DeferredValue::Placeholder(placeholder)) => {
            format!("Placeholder({placeholder})")
        }
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
}

/// Stable concrete-value spelling used to decide whether a create-only value
/// can participate in reconciliation. Provider-independent schema
/// canonicalization is layered on top by [`schema_canonical_value_string`].
fn comparable_create_only_value_string<P: crate::resource::ValueKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> Option<String> {
    match value {
        Value::Concrete(ConcreteValue::String(s)) => Some(s.expose_plaintext().to_owned()),
        Value::Concrete(ConcreteValue::EnumIdentifier(raw)) => Some(raw.as_str().to_string()),
        Value::Concrete(ConcreteValue::CanonicalEnum(c)) => {
            Some(format!("EnumApiValue({:?})", c.api_value()))
        }
        Value::Concrete(ConcreteValue::Int(i)) => Some(format!("Int({})", i)),
        Value::Concrete(ConcreteValue::Float(f)) => Some(format!("Float({})", f)),
        Value::Concrete(ConcreteValue::Bool(b)) => Some(format!("Bool({})", b)),
        // State JSON stores durations as integer seconds, so the comparison
        // channel must use the same form as the state-side Int round-trip.
        Value::Concrete(ConcreteValue::Duration(d)) => Some(format!("Int({})", d.as_secs())),
        Value::Concrete(ConcreteValue::List(items)) => {
            let parts: Vec<String> = items
                .iter()
                .map(comparable_create_only_feature_string)
                .collect();
            Some(format!("List([{}])", parts.join(", ")))
        }
        // State JSON cannot distinguish StringList from List, so the
        // canonical comparison channel uses the List form.
        Value::Concrete(ConcreteValue::StringList(items)) => Some(format!(
            "List([{}])",
            items
                .iter()
                .map(|item| item.expose_plaintext())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Value::Concrete(ConcreteValue::Map(map)) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            let parts: Vec<String> = entries
                .iter()
                .map(|(key, item)| {
                    format!("{:?}: {}", key, comparable_create_only_feature_string(item))
                })
                .collect();
            Some(format!("Map({{{}}})", parts.join(", ")))
        }
        _ => None,
    }
}

fn comparable_create_only_feature_string<P: crate::resource::ValueKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> String {
    comparable_create_only_value_string(value).unwrap_or_else(|| deterministic_value_string(value))
}

/// Provider-independent canonical spelling for identity and create-only keys.
/// Enum identifiers, provider/state strings, and already-canonical enum values
/// all reduce to the schema's API value.
fn schema_canonical_value_string<P: crate::resource::ValueKind, B: BindingAddress>(
    value: &Value<P, B>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
) -> Option<String> {
    if attr_type
        .is_some_and(|attr_type| matches!(attr_type.shape_with_defs(defs), Shape::Enum { .. }))
    {
        let attr_type = attr_type.expect("checked above");
        let resolver = crate::resource::EnumValueResolver::with_defs(attr_type, defs);
        let canonical = match value {
            Value::Concrete(ConcreteValue::EnumIdentifier(raw)) => resolver.resolve_raw(raw).ok(),
            Value::Concrete(ConcreteValue::CanonicalEnum(canonical)) => {
                resolver.resolve_state_text(canonical.api_value()).ok()
            }
            Value::Concrete(ConcreteValue::String(value)) => {
                resolver.resolve_state_text(value.expose_plaintext()).ok()
            }
            _ => None,
        };
        if let Some(canonical) = canonical {
            return Some(format!("EnumApiValue({:?})", canonical.api_value()));
        }
    }
    comparable_create_only_value_string(value)
}

/// Canonical comparison spelling for one create-only value under the owning
/// resource's schema and initialized provider route.
///
/// Refined strings use the same DSL spelling transform as `type_aware_equal`,
/// so equivalent spellings produce the same prefix-match keys. Resolved
/// candidates compare directly through `type_aware_equal`.
fn canonical_create_only_value_string<P: crate::resource::ValueKind>(
    value: &Value<P>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
) -> Option<String> {
    match (
        value,
        attr_type.map(|attr_type| attr_type.shape_with_defs(defs)),
    ) {
        (
            Value::Concrete(ConcreteValue::String(value)),
            Some(Shape::String {
                identity_layer:
                    crate::schema::StringIdentityParts {
                        identity: _identity,
                        to_dsl,
                        ..
                    },
                ..
            }),
        ) => Some(crate::differ::canonical_string(value.expose_plaintext(), to_dsl).into_owned()),
        _ => schema_canonical_value_string(value, attr_type, defs),
    }
}

/// Maximum Hamming distance (out of 64 bits) for SimHash-based reconciliation.
/// Two identifiers with distance below this threshold are considered the "same resource"
/// with modified attributes.
pub(crate) const SIMHASH_HAMMING_THRESHOLD: u32 = 20;

/// A 64-bit SimHash value. The field is private so standard create-only
/// hashes cannot be smuggled into Hamming-distance comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SimHash(u64);

impl SimHash {
    pub(crate) fn parse_16_hex(identifier_suffix: &str) -> Option<Self> {
        if identifier_suffix.len() != 16 {
            return None;
        }
        u64::from_str_radix(identifier_suffix, 16).ok().map(Self)
    }

    pub(crate) fn distance(self, other: SimHash) -> u32 {
        (self.0 ^ other.0).count_ones()
    }

    #[cfg(test)]
    pub(crate) fn with_flipped_mask_for_test(self, mask: u64) -> Self {
        Self(self.0 ^ mask)
    }

    #[cfg(test)]
    pub(crate) fn is_zero_for_test(self) -> bool {
        self.0 == 0
    }
}

impl std::fmt::LowerHex for SimHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::LowerHex::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnonymousHashSuffix {
    Standard(u32),
    SimHash(SimHash),
}

impl AnonymousHashSuffix {
    fn discriminator(self) -> String {
        match self {
            Self::Standard(hash) => format!("{hash:08x}"),
            Self::SimHash(hash) => format!("{hash:016x}"),
        }
    }
}

/// Find the unique candidate closest (by Hamming distance) to `target` SimHash
/// among `candidates`, below `SIMHASH_HAMMING_THRESHOLD`. Returns `None` when
/// no candidate qualifies, or when two or more candidates tie at the minimum
/// distance — the latter is an ambiguous match the caller should refuse to
/// commit to (rebinding to the wrong state entry would silently corrupt
/// addresses).
pub(crate) fn closest_unique_simhash_match<C: Copy>(
    target: SimHash,
    candidates: impl IntoIterator<Item = C>,
    hash_of: impl Fn(C) -> SimHash,
) -> Option<C> {
    let mut best: Option<(C, u32)> = None;
    let mut unique = true;
    for c in candidates {
        let distance = target.distance(hash_of(c));
        if distance >= SIMHASH_HAMMING_THRESHOLD {
            continue;
        }
        match best {
            None => best = Some((c, distance)),
            Some((_, prev)) => {
                if distance < prev {
                    best = Some((c, distance));
                    unique = true;
                } else if distance == prev {
                    unique = false;
                }
            }
        }
    }
    best.and_then(|(c, _)| if unique { Some(c) } else { None })
}

/// Flatten a Value into individual SimHash features.
///
/// Map values are expanded so each entry becomes a separate feature (e.g., `tags.Environment`),
/// allowing SimHash to produce close hashes when only one map entry changes.
/// Non-map values use `deterministic_value_string` as the feature value.
pub(crate) fn flatten_value_for_simhash<P: PlaceholderKind, B: BindingAddress>(
    prefix: &str,
    value: &Value<P, B>,
    out: &mut std::collections::BTreeMap<String, String>,
) {
    match value {
        Value::Concrete(ConcreteValue::Map(map)) => {
            for (k, v) in map {
                let key = format!("{}.{}", prefix, k);
                flatten_value_for_simhash(&key, v, out);
            }
        }
        Value::Concrete(ConcreteValue::List(items)) => {
            for (i, item) in items.iter().enumerate() {
                let key = format!("{}[{}]", prefix, i);
                flatten_value_for_simhash(&key, item, out);
            }
        }
        _ => {
            out.insert(prefix.to_string(), deterministic_value_string(value));
        }
    }
}

/// Compute SimHash of a set of key-value attributes.
///
/// SimHash is a locality-sensitive hash: changing one attribute flips only a few bits,
/// so similar inputs produce similar hashes. This enables similarity-based reconciliation
/// using Hamming distance on the identifier alone.
pub(crate) fn compute_simhash<K: std::fmt::Display>(
    attributes: &std::collections::BTreeMap<K, String>,
) -> SimHash {
    use std::hash::{Hash, Hasher};

    #[cfg(feature = "test-utils")]
    let recording = crate::identity_recording::begin_simhash(attributes.len());
    let mut v = [0i32; 64];
    for (key, value) in attributes {
        let feature = format!("{}={}", key, value);
        let hasher = std::hash::DefaultHasher::new();
        #[cfg(not(feature = "test-utils"))]
        let mut hasher = hasher;
        #[cfg(feature = "test-utils")]
        let mut hasher = crate::identity_recording::RecordingHasher::new(hasher, "simhash-feature");
        feature.hash(&mut hasher);
        let hash = hasher.finish();
        for (i, count) in v.iter_mut().enumerate() {
            if (hash >> i) & 1 == 1 {
                *count += 1;
            } else {
                *count -= 1;
            }
        }
    }
    let mut result: u64 = 0;
    for (i, count) in v.iter().enumerate() {
        if *count > 0 {
            result |= 1 << i;
        }
    }
    #[cfg(feature = "test-utils")]
    if let Some(recording) = recording {
        recording.finish("simhash", &result.to_le_bytes());
    }
    SimHash(result)
}

/// Extract the hash portion from an anonymous resource identifier.
///
/// Supports both 8 hex chars (standard hash, u32) and 16 hex chars (SimHash, u64).
/// Identifier format: `{resource_type}_{hex}` (e.g., `ec2_eip_a3f2b1c8d79f1524`).
pub(crate) fn extract_hash_from_identifier(identifier: &str) -> Option<AnonymousHashSuffix> {
    let hex_part = identifier.rsplit('_').next()?;
    match hex_part.len() {
        16 => SimHash::parse_16_hex(hex_part).map(AnonymousHashSuffix::SimHash),
        8 => u32::from_str_radix(hex_part, 16)
            .ok()
            .map(AnonymousHashSuffix::Standard),
        _ => None,
    }
}

/// Return the canonical discriminator carried by a generated anonymous identity.
///
/// This is a value-free display projection of the same 8- or 16-hex suffix
/// parsed by anonymous-resource reconciliation. Callers must still use typed
/// resource metadata (such as `Resource::binding`) to decide whether a
/// resource is anonymous; a matching suffix alone does not establish that.
pub fn anonymous_identity_discriminator(identity: &ResourceIdentity) -> Option<String> {
    extract_hash_from_identifier(identity.as_str()).map(AnonymousHashSuffix::discriminator)
}

/// Build the stem of an anonymous resource identifier.
///
/// Lower provider and type segments to snake_case to follow identifier naming rules.
/// The provider segment distinguishes providers in plan output and state files.
/// A module instance prefix prevents pending module resources from colliding with
/// root resources with matching create-only attributes (#2516).
///
/// The generator and state-block classifier share this function.
pub(crate) fn anonymous_identity_stem<S: AnonymousIdentityModuleSource>(
    id: &ResourceId,
    module_source: Option<&S>,
) -> String {
    let provider = id
        .provider
        .split('.')
        .map(crate::parser::pascal_to_snake)
        .collect::<Vec<_>>()
        .join("_");
    let resource_type = id
        .resource_type
        .split('.')
        .map(crate::parser::pascal_to_snake)
        .collect::<Vec<_>>()
        .join("_");
    let stem = format!("{provider}_{resource_type}");
    match module_source.and_then(AnonymousIdentityModuleSource::anonymous_outer_instance_identity) {
        Some(instance) => format!("{instance}.{stem}"),
        None => stem,
    }
}

/// Build a SimHash over the combined set of provider identity values plus
/// a resource's user-specified attributes (flattened).
///
/// This is the shared feature set used by both anonymous identifier computation
/// (when the schema has no create-only attributes) and `compute_resource_simhash`
/// so the two always agree on what a resource's anonymous ID would be.
fn simhash_from_identity_and_resource<S, P: PlaceholderKind, B: BindingAddress, D>(
    identity_values: &BTreeMap<String, String>,
    resource: &Resource<S, P, B, D>,
) -> SimHash {
    let mut simhash_values = identity_values.clone();
    for (key, value) in &resource.attributes {
        flatten_value_for_simhash(key, value, &mut simhash_values);
    }
    compute_simhash(&simhash_values)
}

/// Compute the SimHash anonymous identifier generation would produce for a
/// single resource. Used by `detect_anonymous_to_named_renames` to recover the
/// anonymous ID of a resource that has since been wrapped in a `let` binding.
fn compute_resource_simhash(
    resource: &Resource,
    providers: &CanonicalizedProviderConfigs,
    identity_attributes_fn: &dyn Fn(&str) -> Vec<String>,
) -> SimHash {
    let mut identity_values: BTreeMap<String, String> = BTreeMap::new();
    if !resource.id.provider.is_empty() {
        let identity_attrs = identity_attributes_fn(&resource.id.provider);
        if let Some(pc) = providers
            .as_slice()
            .iter()
            .find(|p| p.name == resource.id.provider)
        {
            for attr_name in &identity_attrs {
                if let Some(crate::parser::ProviderConfigValue::Resolved(value)) =
                    pc.attributes.get(attr_name.as_str())
                {
                    identity_values.insert(attr_name.clone(), deterministic_value_string(value));
                }
            }
        }
    }

    simhash_from_identity_and_resource(&identity_values, resource)
}

#[derive(Default)]
struct LoopBindingReservations {
    by_scope: BTreeMap<String, BTreeSet<String>>,
}

impl LoopBindingReservations {
    fn suggest(&mut self, origin: &LoopElementOrigin, base: &str) -> String {
        let occupied = self
            .by_scope
            .entry(origin.source().binding_scope_key())
            .or_insert_with(|| origin.source().binding_scope().cloned().unwrap_or_default());
        let mut suggested = base.to_string();
        let mut suffix = 2usize;
        while occupied.contains(&suggested)
            || crate::keywords::ReservedName::parse(&suggested).is_some()
        {
            suggested = format!("{base}_{suffix}");
            suffix += 1;
        }
        occupied.insert(suggested.clone());
        suggested
    }
}

fn record_direct_loop_conflict(
    conflicts: &mut Vec<(LoopConflictReason, LoopElementOrigin)>,
    reason: LoopConflictReason,
    origin: &LoopElementOrigin,
) {
    if conflicts.iter().any(|(seen_reason, seen)| {
        *seen_reason == reason && seen.source().same_authored_source(origin.source())
    }) {
        return;
    }
    conflicts.push((reason, origin.clone()));
}

fn direct_loop_conflicts<S, P: PlaceholderKind, D>(
    sources: &[(LoopConflictReason, LoopElementOrigin)],
    resources: &[Resource<S, P, crate::resource::AbsoluteBindingAddress, D>],
    reservations: &mut LoopBindingReservations,
) -> Vec<LoopAnonymousIdentityConflict> {
    let mut conflicts = Vec::new();
    for (reason, seed_origin) in sources {
        let matching: Vec<_> = resources
            .iter()
            .filter_map(|resource| {
                let origin = resource.loop_provenance.direct_origin()?;
                seed_origin
                    .source()
                    .same_authored_source(origin.source())
                    .then_some((resource, origin))
            })
            .collect();
        let Some((seed_resource, _)) = matching.first() else {
            continue;
        };
        let base = seed_resource
            .id
            .resource_type
            .rsplit('.')
            .next()
            .map(crate::parser::pascal_to_snake)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "resource".to_string());
        let resource_type = seed_resource.id.display_type();
        let suggested_binding = reservations.suggest(seed_origin, &base);
        let moves = matching
            .into_iter()
            .map(|(resource, origin)| LoopRewriteMove {
                provider: resource.id.provider.clone(),
                resource_type: resource.id.resource_type.clone(),
                from: origin.legacy_address().clone(),
                to: origin.rewritten_address(&suggested_binding),
            })
            .collect();

        conflicts.push(LoopAnonymousIdentityConflict {
            reason: *reason,
            origin: seed_origin.clone(),
            resource_type,
            suggested_binding,
            moves,
        });
    }
    conflicts
}

#[derive(Debug, Clone)]
struct LoopModuleConflictSource {
    origin: LoopElementOrigin,
    module_name: String,
}

struct LoopModuleCollisionDiscovery {
    sources: Vec<LoopModuleConflictSource>,
    colliding_current_prefixes: BTreeSet<String>,
    plain_errors: Vec<AnonymousIdentityError>,
}

fn module_prefix_collision_fully_explains_members<S, P: PlaceholderKind, D>(
    member_indices: &[usize],
    resources: &[Resource<S, P, crate::resource::AbsoluteBindingAddress, D>],
    discovery: &LoopModuleCollisionDiscovery,
) -> bool {
    if member_indices.len() < 2 {
        return false;
    }

    discovery.colliding_current_prefixes.iter().any(|prefix| {
        let mut origins = Vec::with_capacity(member_indices.len());
        for &index in member_indices {
            let Some(origin) = resources[index]
                .loop_provenance
                .module_prefixes()
                .iter()
                .find(|candidate| candidate.current_prefix().as_str() == prefix)
                .map(|candidate| candidate.origin())
            else {
                return false;
            };
            if origins.contains(&origin) {
                // Two declarations from one module call still collide after
                // the outer call receives a distinct bound prefix. That is an
                // independent module-internal error, not part of this rewrite.
                return false;
            }
            origins.push(origin);
        }
        true
    })
}

fn module_name_from_instance_prefix(prefix: &str) -> String {
    let tail = prefix.rsplit('.').next().unwrap_or(prefix);
    tail.rsplit_once('_')
        .filter(|(_, hash)| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|(module, _)| module.to_string())
        .filter(|module| !module.is_empty())
        .unwrap_or_else(|| "module".to_string())
}

fn discover_loop_module_prefix_collisions<
    S: AnonymousIdentityModuleSource,
    P: PlaceholderKind,
    D,
>(
    resources: &[Resource<S, P, crate::resource::AbsoluteBindingAddress, D>],
) -> LoopModuleCollisionDiscovery {
    let mut by_current_prefix = BTreeMap::<String, Vec<(usize, usize)>>::new();
    for (resource_index, resource) in resources.iter().enumerate() {
        for (prefix_index, prefix) in resource
            .loop_provenance
            .module_prefixes()
            .iter()
            .enumerate()
        {
            by_current_prefix
                .entry(prefix.current_prefix().as_str().to_string())
                .or_default()
                .push((resource_index, prefix_index));
        }
    }

    let mut sources = Vec::<LoopModuleConflictSource>::new();
    let mut colliding_current_prefixes = BTreeSet::new();
    let mut plain_errors = Vec::new();
    for (current_prefix, entries) in by_current_prefix {
        let mut distinct_origins = Vec::<(usize, usize)>::new();
        for entry in entries.iter().copied() {
            let origin = resources[entry.0].loop_provenance.module_prefixes()[entry.1].origin();
            if distinct_origins.iter().any(|seen| {
                resources[seen.0].loop_provenance.module_prefixes()[seen.1].origin() == origin
            }) {
                continue;
            }
            distinct_origins.push(entry);
        }
        if distinct_origins.len() < 2 {
            continue;
        }

        let seed = resources[distinct_origins[0].0]
            .loop_provenance
            .module_prefixes()[distinct_origins[0].1]
            .origin();
        let one_authored_source = distinct_origins.iter().all(|entry| {
            let origin = resources[entry.0].loop_provenance.module_prefixes()[entry.1].origin();
            seed.source().same_authored_source(origin.source())
        });
        if one_authored_source {
            if !sources
                .iter()
                .any(|source| source.origin.source().same_authored_source(seed.source()))
            {
                sources.push(LoopModuleConflictSource {
                    origin: seed.clone(),
                    module_name: module_name_from_instance_prefix(&current_prefix),
                });
            }
        } else {
            plain_errors.push(
                AnonymousResourceIdentifierCollision {
                    identifier: current_prefix.clone(),
                    kind: AnonymousResourceIdentifierCollisionKind::SharedAddress,
                    members: anonymous_identity_error_members(
                        resources,
                        &distinct_origins
                            .iter()
                            .map(|(resource_index, _)| *resource_index)
                            .collect::<Vec<_>>(),
                    ),
                }
                .into(),
            );
        }
        colliding_current_prefixes.insert(current_prefix);
    }

    LoopModuleCollisionDiscovery {
        sources,
        colliding_current_prefixes,
        plain_errors,
    }
}

fn loop_module_conflicts<S, P: PlaceholderKind, D>(
    sources: &[LoopModuleConflictSource],
    resources: &[Resource<S, P, crate::resource::AbsoluteBindingAddress, D>],
    computed_identities: &HashMap<usize, String>,
    reservations: &mut LoopBindingReservations,
) -> Vec<LoopAnonymousIdentityConflict> {
    let mut conflicts = Vec::new();
    for source in sources {
        let base = crate::parser::pascal_to_snake(&source.module_name);
        let base = if base.is_empty() { "module" } else { &base };
        let suggested_binding = reservations.suggest(&source.origin, base);
        let mut seen_moves = BTreeSet::new();
        let mut moves = Vec::new();
        for (index, resource) in resources.iter().enumerate() {
            let Some(current_identity) = resource.id.identity().cloned().or_else(|| {
                computed_identities
                    .get(&index)
                    .cloned()
                    .map(ResourceIdentity::new)
            }) else {
                continue;
            };
            for prefix in resource.loop_provenance.module_prefixes() {
                if !source
                    .origin
                    .source()
                    .same_authored_source(prefix.origin().source())
                {
                    continue;
                }
                let Some((from, to)) =
                    prefix.rewritten_resource_addresses(&current_identity, &suggested_binding)
                else {
                    continue;
                };
                let key = (
                    resource.id.provider.clone(),
                    resource.id.resource_type.clone(),
                    from.exact_state_name().to_string(),
                    to.clone(),
                );
                if !seen_moves.insert(key) {
                    continue;
                }
                moves.push(LoopRewriteMove {
                    provider: resource.id.provider.clone(),
                    resource_type: resource.id.resource_type.clone(),
                    from,
                    to,
                });
            }
        }
        conflicts.push(LoopAnonymousIdentityConflict {
            reason: LoopConflictReason::IdenticalIdentityInputs,
            origin: source.origin.clone(),
            resource_type: format!("module {}", source.module_name),
            suggested_binding,
            moves,
        });
    }
    conflicts
}

#[cfg(test)]
pub fn compute_anonymous_identifiers_for_test(
    resources: &mut [Resource],
    providers: &[crate::parser::ExpandedProviderConfig],
    registry: &SchemaRegistry,
    identity_attributes_fn: &dyn Fn(&str) -> Vec<String>,
) -> Result<(), AnonymousIdentityError> {
    let providers = CanonicalizedProviderConfigs::from_configs_for_test(providers.to_vec());
    let resources = crate::value::canonicalize_resources_with_schemas(resources, registry)
        .expect("anonymous-identity test resources must canonicalize");
    compute_anonymous_identifiers_with_provider_configs(
        resources,
        &providers,
        registry,
        AnonymousIdentityConflictPolicy::RejectAttributeDerived,
        identity_attributes_fn,
    )
}

/// Compute stable identifiers for anonymous resources (those without ResourceId identity).
/// Declared identity paths are the complete resource-side hash input when
/// present; schemas without them retain the legacy create-only fallback.
/// Provider identity attributes are included under either rule.
///
/// `identity_attributes_fn` takes a provider name and returns the list of identity attribute names
/// for that provider (e.g., `["region"]`).
pub fn compute_anonymous_identifiers_with_provider_configs<
    S: AnonymousIdentityModuleSource,
    P: PlaceholderKind,
    D,
>(
    resources: CanonicalizedResources<'_, S, P, crate::resource::AbsoluteBindingAddress, D>,
    providers: &CanonicalizedProviderConfigs<P>,
    registry: &SchemaRegistry,
    conflict_policy: AnonymousIdentityConflictPolicy,
    identity_attributes_fn: &dyn Fn(&str) -> Vec<String>,
) -> Result<(), AnonymousIdentityError> {
    use std::hash::{Hash, Hasher};

    let resources = resources.into_mut_slice();

    let mut module_collision_discovery = discover_loop_module_prefix_collisions(resources);
    let mut identity_errors = std::mem::take(&mut module_collision_discovery.plain_errors);
    identity_errors.extend(
        check_incomplete_declared_identities(resources, registry)
            .into_iter()
            .map(AnonymousIdentityError::from),
    );
    let mut direct_conflict_sources = Vec::new();

    if conflict_policy.rejects_attribute_derived() {
        for conflict in check_attribute_derived_anonymous_resource_conflicts(resources, registry) {
            let members: Vec<usize> = resources
                .iter()
                .enumerate()
                .filter_map(|(index, resource)| {
                    conflict.includes(resource, registry).then_some(index)
                })
                .collect();
            let explained_by_module_prefix = module_prefix_collision_fully_explains_members(
                &members,
                resources,
                &module_collision_discovery,
            );
            if !explained_by_module_prefix
                && members
                    .iter()
                    .any(|&index| resources[index].loop_provenance.direct_origin().is_none())
            {
                identity_errors.push(conflict.into());
            }
            if !explained_by_module_prefix {
                for origin in members
                    .iter()
                    .filter_map(|&index| resources[index].loop_provenance.direct_origin().cloned())
                {
                    record_direct_loop_conflict(
                        &mut direct_conflict_sources,
                        LoopConflictReason::AttributeDerived,
                        &origin,
                    );
                }
            }
        }
    }

    // First pass: compute identifiers and detect collisions.
    let mut computed: Vec<(usize, String, AnonymousIdentityInputs)> = Vec::new();

    for (idx, resource) in resources.iter().enumerate() {
        if resource.id.identity_str().is_some() {
            continue;
        }

        // Look up schema for this resource's provider (skip if no provider set)
        if resource.id.provider.is_empty() {
            continue;
        }
        let provider_name = &resource.id.provider;

        let Some(schema) = registry.get_for(resource) else {
            continue;
        };

        // Collect identity attribute values (e.g., region) from provider config
        let mut identity_values: BTreeMap<String, String> = BTreeMap::new();
        let identity_attrs = identity_attributes_fn(provider_name);
        if let Some(pc) = providers
            .as_slice()
            .iter()
            .find(|p| p.name == *provider_name)
        {
            for attr_name in &identity_attrs {
                if let Some(crate::parser::ProviderConfigValue::Resolved(value)) =
                    pc.attributes.get(attr_name.as_str())
                {
                    identity_values.insert(attr_name.clone(), deterministic_value_string(value));
                }
            }
        }

        #[cfg(feature = "test-utils")]
        let _recording_context = crate::identity_recording::resource_context(resource);
        let hash_values = anonymous_identity_inputs(resource, schema.schema());
        let hash_suffix = match &hash_values {
            AnonymousIdentityInputs::DeclaredIdentity(IdentityValues::Complete(values)) => {
                AnonymousHashSuffix::Standard(hash_declared_identity_inputs(
                    &identity_values,
                    values,
                ))
            }
            AnonymousIdentityInputs::DeclaredIdentity(IdentityValues::Incomplete { .. }) => {
                // The typed error was collected above. There is deliberately
                // no hash branch for incomplete identity values.
                continue;
            }
            AnonymousIdentityInputs::CreateOnly(values) if values.is_empty() => {
                // Use SimHash for locality-sensitive hashing: similar inputs
                // produce similar hashes, enabling Hamming-distance
                // reconciliation for the legacy no-identity rule.
                AnonymousHashSuffix::SimHash(simhash_from_identity_and_resource(
                    &identity_values,
                    resource,
                ))
            }
            AnonymousIdentityInputs::CreateOnly(values) => {
                // Preserve the legacy create-only encoding exactly for
                // resource types that declare no identity paths.
                let hasher = std::hash::DefaultHasher::new();
                #[cfg(not(feature = "test-utils"))]
                let mut hasher = hasher;
                #[cfg(feature = "test-utils")]
                let mut hasher =
                    crate::identity_recording::RecordingHasher::new(hasher, "create-only");
                for (key, value) in &identity_values {
                    key.hash(&mut hasher);
                    value.hash(&mut hasher);
                }
                for (key, value) in values {
                    key.hash(&mut hasher);
                    value.hash(&mut hasher);
                }
                AnonymousHashSuffix::Standard((hasher.finish() & 0xFFFFFFFF) as u32)
            }
        };
        let hash_str = hash_suffix.discriminator();

        let identifier = format!(
            "{}_{hash_str}",
            anonymous_identity_stem(&resource.id, resource.module_source.as_ref())
        );

        computed.push((idx, identifier, hash_values));
    }

    let computed_identities = computed
        .iter()
        .map(|(index, identity, _)| (*index, identity.clone()))
        .collect::<HashMap<_, _>>();

    // Neither a module-instance prefix nor a provider-instance route is part
    // of the persisted state-row key. Detect equal complete declared
    // identities by provider and resource type before grouping ordinary
    // address collisions, so different scoped addresses and routes cannot
    // hide one real-world key that state cannot represent independently.
    let mut declared_identity_groups =
        BTreeMap::<(String, String, CompleteIdentityValues), Vec<usize>>::new();
    for (computed_index, (resource_index, _, inputs)) in computed.iter().enumerate() {
        let AnonymousIdentityInputs::DeclaredIdentity(IdentityValues::Complete(values)) = inputs
        else {
            continue;
        };
        let resource = &resources[*resource_index];
        declared_identity_groups
            .entry((
                resource.id.provider.clone(),
                resource.id.resource_type.clone(),
                values.clone(),
            ))
            .or_default()
            .push(computed_index);
    }
    let mut reported_declared_identity_groups = Vec::<BTreeSet<usize>>::new();
    for (_, collision_members) in declared_identity_groups {
        if collision_members.len() < 2 {
            continue;
        }
        let resource_indices = collision_members
            .iter()
            .map(|&computed_index| computed[computed_index].0)
            .collect::<Vec<_>>();
        let mut has_direct_member = false;
        for origin in resource_indices
            .iter()
            .filter_map(|&index| resources[index].loop_provenance.direct_origin().cloned())
        {
            has_direct_member = true;
            record_direct_loop_conflict(
                &mut direct_conflict_sources,
                LoopConflictReason::IdenticalIdentityInputs,
                &origin,
            );
        }
        let has_plain_member = resource_indices
            .iter()
            .any(|&index| resources[index].loop_provenance.direct_origin().is_none());
        if has_direct_member && !has_plain_member {
            reported_declared_identity_groups
                .push(collision_members.into_iter().collect::<BTreeSet<_>>());
            continue;
        }
        let first_identifier = &computed[collision_members[0]].1;
        let same_identifier = collision_members
            .iter()
            .all(|&computed_index| &computed[computed_index].1 == first_identifier);
        identity_errors.push(
            AnonymousResourceIdentifierCollision {
                identifier: first_identifier.clone(),
                kind: AnonymousResourceIdentifierCollisionKind::EqualDeclaredIdentity {
                    same_identifier,
                },
                members: anonymous_identity_error_members(resources, &resource_indices),
            }
            .into(),
        );
        reported_declared_identity_groups
            .push(collision_members.into_iter().collect::<BTreeSet<_>>());
    }

    // Detect collisions among identities generated in this pass.
    let mut collisions: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (computed_index, (_, identifier, _)) in computed.iter().enumerate() {
        collisions
            .entry(identifier.clone())
            .or_default()
            .push(computed_index);
    }
    for (identifier, collision_members) in collisions {
        if collision_members.len() < 2 {
            continue;
        }
        if reported_declared_identity_groups.iter().any(|reported| {
            collision_members
                .iter()
                .all(|member| reported.contains(member))
        }) {
            continue;
        }
        let resource_indices: Vec<usize> = collision_members
            .iter()
            .map(|&computed_index| computed[computed_index].0)
            .collect();
        if module_prefix_collision_fully_explains_members(
            &resource_indices,
            resources,
            &module_collision_discovery,
        ) {
            continue;
        }
        let first_inputs = &computed[collision_members[0]].2;
        let identical_stable_inputs = anonymous_identity_basis(first_inputs)
            == AnonymousIdentityBasis::Stable
            && collision_members
                .iter()
                .all(|&computed_index| &computed[computed_index].2 == first_inputs);
        if identical_stable_inputs {
            let mut has_direct_member = false;
            for origin in resource_indices
                .iter()
                .filter_map(|&index| resources[index].loop_provenance.direct_origin().cloned())
            {
                has_direct_member = true;
                record_direct_loop_conflict(
                    &mut direct_conflict_sources,
                    LoopConflictReason::IdenticalIdentityInputs,
                    &origin,
                );
            }
            let has_plain_member = resource_indices
                .iter()
                .any(|&index| resources[index].loop_provenance.direct_origin().is_none());
            if has_direct_member && !has_plain_member {
                continue;
            }
        }
        identity_errors.push(
            AnonymousResourceIdentifierCollision {
                identifier,
                kind: AnonymousResourceIdentifierCollisionKind::SharedAddress,
                members: anonymous_identity_error_members(resources, &resource_indices),
            }
            .into(),
        );
    }

    // Module-internal resources with assigned names never enter the generated
    // identity pass above. Still reject two anonymous module calls that
    // resolve to the same complete resource address.
    let mut resolved_identities =
        BTreeMap::<(String, String, Option<String>, String), Vec<usize>>::new();
    for (index, resource) in resources.iter().enumerate() {
        let Some(identity) = resource.id.identity_str() else {
            continue;
        };
        resolved_identities
            .entry((
                resource.id.provider.clone(),
                resource.id.resource_type.clone(),
                resource.id.provider_instance.clone(),
                identity.to_string(),
            ))
            .or_default()
            .push(index);
    }
    for ((_, _, _, identity), resource_indices) in resolved_identities {
        if resource_indices.len() < 2
            || module_prefix_collision_fully_explains_members(
                &resource_indices,
                resources,
                &module_collision_discovery,
            )
        {
            continue;
        }
        identity_errors.push(
            AnonymousResourceIdentifierCollision {
                identifier: identity,
                kind: AnonymousResourceIdentifierCollisionKind::SharedAddress,
                members: anonymous_identity_error_members(resources, &resource_indices),
            }
            .into(),
        );
    }

    let mut reservations = LoopBindingReservations::default();
    identity_errors.extend(
        direct_loop_conflicts(&direct_conflict_sources, resources, &mut reservations)
            .into_iter()
            .map(AnonymousIdentityError::from),
    );
    identity_errors.extend(
        loop_module_conflicts(
            &module_collision_discovery.sources,
            resources,
            &computed_identities,
            &mut reservations,
        )
        .into_iter()
        .map(AnonymousIdentityError::from),
    );

    if !identity_errors.is_empty() {
        return Err(AnonymousIdentityError::from_errors(identity_errors));
    }

    // Second pass: apply identifiers
    for (idx, identifier, _) in computed {
        let provider = resources[idx].id.provider.clone();
        let resource_type = resources[idx].id.resource_type.clone();
        let provider_instance = resources[idx].id.provider_instance.clone();
        resources[idx].id = ResourceId::with_provider_identity(
            &provider,
            &resource_type,
            ResourceIdentity::new(identifier),
            provider_instance,
        );
    }

    Ok(())
}

#[cfg(test)]
pub fn compute_anonymous_identifiers_with_provider_configs_for_test(
    resources: &mut [Resource],
    providers: &[crate::parser::ExpandedProviderConfig],
    registry: &SchemaRegistry,
    identity_attributes_fn: &dyn Fn(&str) -> Vec<String>,
) -> Result<(), AnonymousIdentityError> {
    let providers = CanonicalizedProviderConfigs::from_configs_for_test(providers.to_vec());
    let resources = crate::value::canonicalize_resources_with_schemas(resources, registry)
        .expect("anonymous-identity test resources must canonicalize");
    compute_anonymous_identifiers_with_provider_configs(
        resources,
        &providers,
        registry,
        AnonymousIdentityConflictPolicy::RejectAttributeDerived,
        identity_attributes_fn,
    )
}

/// State information needed for anonymous identifier reconciliation.
#[derive(Clone)]
pub struct AnonymousIdStateInfo {
    projection: MoveEdge,
    create_only_values: StateCreateOnlyValues,
    identity_values: StateRowIdentityValues,
}

impl ScreenedStateEntries<AnonymousIdStateInfo> {
    /// Screen every automatic detector's rows before matching or reporting
    /// identity errors by projected provider, resource type, and instance.
    /// The original entries remain available for occupancy.
    fn for_resource(
        &self,
        desired: &ResolvedResourceId,
        instance_matching: InstanceMatching,
    ) -> ScreenedStateEntries<&AnonymousIdStateInfo> {
        ScreenedStateEntries {
            entries: self
                .entries
                .iter()
                .filter(|entry| {
                    entry
                        .value
                        .matches_provider_type_and_instance(desired, instance_matching)
                })
                .map(|entry| ScreenedStateEntry {
                    value: &entry.value,
                    claimed: entry.claimed,
                    candidate_eligible: entry.candidate_eligible,
                })
                .collect(),
        }
    }
}

impl AnonymousIdStateInfo {
    /// Build one reconciliation row from a decoded origin and its projection
    /// through an already resolved move scope.
    ///
    /// Addresses come from the decoded row and its resolved projection. The
    /// schema, attribute values, and name overrides used for matching come
    /// from the caller.
    ///
    /// The full typed ids keep the effective name, persisted origin, and
    /// provider route together. A projection across provider or resource type
    /// is rejected instead of allowing callers to assemble inconsistent
    /// identity fields. Schema-declared identity values retain both the observed real name
    /// and the historical authored name for compatibility row association.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::{effect::ResolvedMovePairs, identifier::AnonymousIdStateInfo, resource::{ResolvedResourceId, ExpandedValue}, schema::ValidatedResourceSchema};
    /// fn forge(id: ResolvedResourceId, moves: &ResolvedMovePairs, schema: &ValidatedResourceSchema) {
    ///     let attributes = std::collections::BTreeMap::<String, ExpandedValue>::new();
    ///     let _ = AnonymousIdStateInfo::try_from_state_row(&id, moves, schema, &attributes, &Default::default());
    /// }
    /// ```
    pub fn try_from_state_row<P: crate::resource::StateValueLeaf>(
        origin: &crate::state_document::StateRowId,
        moves: &crate::effect::ResolvedMovePairs,
        schema: &ValidatedResourceSchema,
        attributes: &BTreeMap<String, Value<P>>,
        name_overrides: &HashMap<String, NameOverride>,
    ) -> Option<Self> {
        Self::try_from_comparable_values(
            origin,
            moves,
            StateCreateOnlyValues::from_state_attributes(schema, attributes),
            StateRowIdentityValues::from_state_row(schema, attributes, name_overrides),
        )
    }

    /// Build an address-only row when no resource schema is available.
    ///
    /// Exact legacy-address migration can still use such a row when there is
    /// only one possible owner. It cannot participate in stable-value
    /// disambiguation or create-only reconciliation.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::{effect::ResolvedMovePairs, identifier::AnonymousIdStateInfo, resource::ResolvedResourceId};
    /// fn forge(id: ResolvedResourceId, moves: &ResolvedMovePairs) {
    ///     let _ = AnonymousIdStateInfo::try_without_comparable_attributes(&id, moves);
    /// }
    /// ```
    pub fn try_without_comparable_attributes(
        origin: &crate::state_document::StateRowId,
        moves: &crate::effect::ResolvedMovePairs,
    ) -> Option<Self> {
        Self::try_from_comparable_values(
            origin,
            moves,
            StateCreateOnlyValues::default(),
            StateRowIdentityValues::default(),
        )
    }

    fn try_from_comparable_values(
        origin: &crate::state_document::StateRowId,
        moves: &crate::effect::ResolvedMovePairs,
        create_only_values: StateCreateOnlyValues,
        identity_values: StateRowIdentityValues,
    ) -> Option<Self> {
        let projection = moves.projection(origin);
        if projection.from().provider() != projection.to().provider()
            || projection.from().resource_type() != projection.to().resource_type()
        {
            return None;
        }
        Some(Self {
            projection,
            create_only_values,
            identity_values,
        })
    }

    pub fn name(&self) -> &str {
        self.projected_id().identity_str()
    }

    pub fn origin_id(&self) -> &ResolvedResourceId {
        self.projection.from()
    }

    pub fn projected_id(&self) -> &ResolvedResourceId {
        self.projection.to()
    }

    pub fn provider_instance(&self) -> Option<&str> {
        self.projected_id().provider_instance()
    }

    fn matches_provider_type_and_instance(
        &self,
        desired: &ResolvedResourceId,
        instance_matching: InstanceMatching,
    ) -> bool {
        self.projected_id().provider() == desired.provider()
            && self.projected_id().resource_type() == desired.resource_type()
            && (matches!(instance_matching, InstanceMatching::Any)
                || self.provider_instance() == desired.provider_instance())
    }

    pub fn create_only_values(&self) -> &StateCreateOnlyValues {
        &self.create_only_values
    }

    /// Build a detected move with this row's projected provider, resource type,
    /// and provider instance, and the caller's destination identity.
    ///
    /// Only core reconciliation may choose the destination identity:
    ///
    /// ```compile_fail,E0624
    /// use carina_core::{effect::ResolvedMove, identifier::AnonymousIdStateInfo, resource::ResourceIdentity};
    /// fn forge(row: &AnonymousIdStateInfo, to: ResourceIdentity) -> ResolvedMove {
    ///     row.move_to(to)
    /// }
    /// ```
    pub(crate) fn move_to(&self, to: ResourceIdentity) -> ResolvedMove {
        ResolvedMove::from_detected_rename(self.projection.clone(), to)
    }
}

/// Canonical state-side values for every schema-declared identity path.
///
/// Identity is necessarily create-only, but this projection remains separate
/// from top-level create-only reconciliation: identity-declared address
/// migrations must match the real-world key and must not be redirected by a
/// different mutable create-only collection from the legacy hash rule. Values
/// are built only from a complete state row plus its name overrides, which
/// retain observed names and historical authored names for row association.
#[derive(Clone, Default)]
struct StateRowIdentityValues {
    values: BTreeMap<IdentityPath, StateIdentityValue>,
    recorded_values: BTreeMap<IdentityPath, StateIdentityValue>,
    override_hidden_attributes: BTreeSet<String>,
}

/// Preserve path presence even when a persisted value cannot be compared.
#[derive(Clone)]
enum StateIdentityValue {
    Absent,
    Comparable(ResolvedCreateOnlyValue<crate::resource::SnapshotLeaf>),
    Uncomparable,
}

impl StateIdentityValue {
    fn at_path(root: Option<&crate::resource::SnapshotValue>, path: &IdentityPath) -> Self {
        match value_at_identity_path(root, path) {
            Ok(None) => Self::Absent,
            Ok(Some(value)) => ResolvedCreateOnlyValue::from_value(value.clone())
                .map(Self::Comparable)
                .unwrap_or(Self::Uncomparable),
            Err(()) => Self::Uncomparable,
        }
    }
}

impl StateRowIdentityValues {
    fn from_state_row<P: crate::resource::StateValueLeaf>(
        schema: &ValidatedResourceSchema,
        observed_attributes: &BTreeMap<String, Value<P>>,
        name_overrides: &HashMap<String, NameOverride>,
    ) -> Self {
        let mut canonical = observed_attributes
            .iter()
            .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value)))
            .collect::<BTreeMap<_, _>>();
        let identity_attributes = schema
            .identity_paths()
            .iter()
            .map(|path| path.attribute_name())
            .collect::<BTreeSet<_>>();
        let mut unknown_override_origins = BTreeSet::new();
        let mut recorded = BTreeMap::new();
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: per-attribute overrides feed ordered identity maps and origin sets
        for (attribute, override_) in name_overrides {
            if !identity_attributes.contains(attribute.as_str()) {
                continue;
            }
            match &override_.original_value {
                Some(original_value) => {
                    recorded.insert(
                        attribute.clone(),
                        Value::Concrete(ConcreteValue::String(original_value.clone().into())),
                    );
                }
                None => {
                    unknown_override_origins.insert(attribute.clone());
                }
            }
        }
        crate::value::canonicalize_snapshot_attribute_map_with_schema(
            &mut canonical,
            schema.as_schema(),
        );
        crate::value::canonicalize_snapshot_attribute_map_with_schema(
            &mut recorded,
            schema.as_schema(),
        );
        let recorded_values = schema
            .identity_paths()
            .iter()
            .filter(|path| recorded.contains_key(path.attribute_name()))
            .map(|path| {
                (
                    path.clone(),
                    StateIdentityValue::at_path(recorded.get(path.attribute_name()), path),
                )
            })
            .collect();
        let values = schema
            .identity_paths()
            .iter()
            .map(|path| {
                let value = StateIdentityValue::at_path(canonical.get(path.attribute_name()), path);
                (path.clone(), value)
            })
            .collect();
        Self {
            values,
            recorded_values,
            override_hidden_attributes: unknown_override_origins,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeclaredIdentityRowOutcome {
    Match,
    Mismatch,
    Undecidable(DeclaredIdentityRowUndecidability),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeclaredIdentityRowUndecidability {
    DesiredUnresolved,
    StateUncomparable,
    OverrideOriginUnknown { attributes: BTreeSet<String> },
    DesiredUnresolvedAndOverrideOriginUnknown { attributes: BTreeSet<String> },
}

impl DeclaredIdentityRowUndecidability {
    fn desired_is_unresolved(&self) -> bool {
        match self {
            Self::DesiredUnresolved | Self::DesiredUnresolvedAndOverrideOriginUnknown { .. } => {
                true
            }
            Self::StateUncomparable | Self::OverrideOriginUnknown { .. } => false,
        }
    }

    fn override_hidden_attributes(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::DesiredUnresolved | Self::StateUncomparable => None,
            Self::OverrideOriginUnknown { attributes }
            | Self::DesiredUnresolvedAndOverrideOriginUnknown { attributes } => Some(attributes),
        }
    }
}

/// Desired values for every schema-declared identity path.
struct DesiredIdentityValues {
    values: BTreeMap<IdentityPath, DesiredIdentityValue>,
}

enum DesiredIdentityValue {
    Absent,
    Resolved(ResolvedCreateOnlyValue),
    Prefix(String),
    Unresolved,
}

impl DesiredIdentityValues {
    fn from_resource(
        resource: &Resource,
        schema: &ValidatedResourceSchema,
        find_state_by_binding: &dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
        provider_context: &crate::parser::ProviderContext,
    ) -> Result<Self, crate::resource::UnavailableSecretError> {
        let mut values = BTreeMap::new();
        for path in schema.identity_paths() {
            let value = match identity_path_input(resource, path) {
                IdentityPathInput::Absent => schema
                    .effective_node_at_identity_path(path)
                    .is_some_and(|node| node.identity_mode() == IdentityMode::WhenPresent)
                    .then_some(DesiredIdentityValue::Absent),
                IdentityPathInput::Unavailable => None,
                IdentityPathInput::GeneratedPrefix(prefix) => {
                    Some(DesiredIdentityValue::Prefix(prefix.to_string()))
                }
                IdentityPathInput::AuthoredPrefix(Value::Concrete(ConcreteValue::String(
                    prefix,
                ))) => Some(DesiredIdentityValue::Prefix(
                    prefix.expose_plaintext().to_string(),
                )),
                IdentityPathInput::AuthoredPrefix(value) => {
                    let value = resolve_deferred_create_only_value(
                        value,
                        find_state_by_binding,
                        provider_context,
                    )?
                    .and_then(|resolved| match resolved {
                        Value::Concrete(ConcreteValue::String(prefix)) => Some(
                            DesiredIdentityValue::Prefix(prefix.expose_plaintext().to_string()),
                        ),
                        Value::Concrete(
                            ConcreteValue::Int(_)
                            | ConcreteValue::Float(_)
                            | ConcreteValue::Bool(_)
                            | ConcreteValue::List(_)
                            | ConcreteValue::Map(_)
                            | ConcreteValue::StringList(_)
                            | ConcreteValue::EnumIdentifier(_)
                            | ConcreteValue::CanonicalEnum(_)
                            | ConcreteValue::Duration(_),
                        )
                        | Value::Deferred(_) => None,
                    })
                    .unwrap_or(DesiredIdentityValue::Unresolved);
                    Some(value)
                }
                IdentityPathInput::Value(value) if path.segments().len() == 1 => {
                    let resolved = resolve_deferred_create_only_value(
                        value,
                        find_state_by_binding,
                        provider_context,
                    )?
                    .unwrap_or_else(|| value.clone());
                    let value = match canonical_create_only_value(
                        resolved,
                        schema.as_schema(),
                        path.attribute_name(),
                    ) {
                        Ok(value) => value
                            .map(DesiredIdentityValue::Resolved)
                            .unwrap_or(DesiredIdentityValue::Unresolved),
                        Err(UnresolvedReason::Type(_) | UnresolvedReason::NotComparable) => {
                            DesiredIdentityValue::Unresolved
                        }
                    };
                    Some(value)
                }
                IdentityPathInput::Value(value) => {
                    let resolved = resolve_deferred_create_only_value(
                        value,
                        find_state_by_binding,
                        provider_context,
                    )?
                    .unwrap_or_else(|| value.clone());
                    Some(
                        ResolvedCreateOnlyValue::from_value(resolved)
                            .map(DesiredIdentityValue::Resolved)
                            .unwrap_or(DesiredIdentityValue::Unresolved),
                    )
                }
            };
            if let Some(value) = value {
                values.insert(path.clone(), value);
            }
        }
        Ok(Self { values })
    }

    fn compare_row(
        &self,
        state_values: &StateRowIdentityValues,
        schema: &ValidatedResourceSchema,
        context: &ObservationComparison<'_>,
    ) -> DeclaredIdentityRowOutcome {
        let mut desired_unresolved = false;
        let mut override_hidden_attributes = BTreeSet::new();
        let mut state_uncomparable = false;

        for path in schema.identity_paths() {
            let desired = self
                .values
                .get(path)
                .unwrap_or(&DesiredIdentityValue::Unresolved);
            if state_values
                .override_hidden_attributes
                .contains(path.attribute_name())
            {
                // An exact observed key can associate the physical row even
                // when its historical authored key is unknown. This is not
                // admission: the configuration-plus-state transition still
                // rejects every record lacking its original value.
                let observed_matches = match (
                    desired,
                    state_values.values.get(path),
                    schema.effective_node_at_identity_path(path),
                ) {
                    (
                        DesiredIdentityValue::Resolved(desired),
                        Some(StateIdentityValue::Comparable(observed)),
                        Some(node),
                    ) => desired.semantically_equal(
                        observed,
                        schema.as_schema(),
                        node.field_type(),
                        context,
                    ),
                    _ => false,
                };
                if observed_matches {
                    continue;
                }
                desired_unresolved |= matches!(desired, DesiredIdentityValue::Unresolved);
                override_hidden_attributes.insert(path.attribute_name().to_string());
                continue;
            }
            // Preserve historical identity even when the observed attribute
            // is absent or unavailable. This evidence only associates rows;
            // the shared admission transition checks the authored name.
            let historical_matches = match (
                desired,
                state_values.recorded_values.get(path),
                schema.effective_node_at_identity_path(path),
            ) {
                (
                    DesiredIdentityValue::Resolved(desired),
                    Some(StateIdentityValue::Comparable(recorded)),
                    Some(node),
                ) => desired.semantically_equal(
                    recorded,
                    schema.as_schema(),
                    node.field_type(),
                    context,
                ),
                (
                    DesiredIdentityValue::Prefix(prefix),
                    Some(StateIdentityValue::Comparable(recorded)),
                    Some(node),
                ) => recorded.starts_with(prefix, schema.as_schema(), node.field_type()),
                _ => false,
            };
            if historical_matches {
                continue;
            }
            let state = state_values
                .values
                .get(path)
                .unwrap_or(&StateIdentityValue::Uncomparable);
            match (desired, state) {
                (DesiredIdentityValue::Absent, StateIdentityValue::Absent) => {}
                (
                    DesiredIdentityValue::Absent,
                    StateIdentityValue::Comparable(_) | StateIdentityValue::Uncomparable,
                )
                | (
                    DesiredIdentityValue::Resolved(_) | DesiredIdentityValue::Prefix(_),
                    StateIdentityValue::Absent,
                ) => return DeclaredIdentityRowOutcome::Mismatch,
                (
                    DesiredIdentityValue::Unresolved,
                    StateIdentityValue::Absent
                    | StateIdentityValue::Comparable(_)
                    | StateIdentityValue::Uncomparable,
                ) => {
                    desired_unresolved = true;
                }
                (
                    DesiredIdentityValue::Resolved(_) | DesiredIdentityValue::Prefix(_),
                    StateIdentityValue::Uncomparable,
                ) => {
                    state_uncomparable = true;
                }
                (
                    DesiredIdentityValue::Resolved(desired),
                    StateIdentityValue::Comparable(state),
                ) => {
                    let Some(node) = schema.effective_node_at_identity_path(path) else {
                        return DeclaredIdentityRowOutcome::Mismatch;
                    };
                    if !desired.semantically_equal(
                        state,
                        schema.as_schema(),
                        node.field_type(),
                        context,
                    ) {
                        return DeclaredIdentityRowOutcome::Mismatch;
                    }
                }
                (DesiredIdentityValue::Prefix(prefix), StateIdentityValue::Comparable(state)) => {
                    let Some(node) = schema.effective_node_at_identity_path(path) else {
                        return DeclaredIdentityRowOutcome::Mismatch;
                    };
                    if !state.starts_with(prefix, schema.as_schema(), node.field_type()) {
                        return DeclaredIdentityRowOutcome::Mismatch;
                    }
                }
            }
        }

        match (desired_unresolved, override_hidden_attributes.is_empty()) {
            (true, true) => DeclaredIdentityRowOutcome::Undecidable(
                DeclaredIdentityRowUndecidability::DesiredUnresolved,
            ),
            (false, false) => DeclaredIdentityRowOutcome::Undecidable(
                DeclaredIdentityRowUndecidability::OverrideOriginUnknown {
                    attributes: override_hidden_attributes,
                },
            ),
            (true, false) => DeclaredIdentityRowOutcome::Undecidable(
                DeclaredIdentityRowUndecidability::DesiredUnresolvedAndOverrideOriginUnknown {
                    attributes: override_hidden_attributes,
                },
            ),
            (false, true) if state_uncomparable => DeclaredIdentityRowOutcome::Undecidable(
                DeclaredIdentityRowUndecidability::StateUncomparable,
            ),
            (false, true) => DeclaredIdentityRowOutcome::Match,
        }
    }
}

fn legacy_row_stable_identity_matches(
    candidate: &LegacyLoopMoveCandidate<'_>,
    state_entry: &AnonymousIdStateInfo,
    registry: &SchemaRegistry,
    comparison_provider: &dyn ResourceComparisonResolver,
    find_state_by_binding: &dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
    provider_context: &crate::parser::ProviderContext,
) -> Result<Option<bool>, AnonymousIdentifierReconciliationError> {
    let Some(schema) = registry.get_for(candidate.resource) else {
        return Ok(None);
    };
    comparison_provider.comparison_for(registry, &candidate.resource.id)?;
    let schema = schema.schema();
    if !schema.identity_paths().is_empty() {
        let desired_identity = DesiredIdentityValues::from_resource(
            candidate.resource,
            schema,
            find_state_by_binding,
            provider_context,
        )?;
        return Ok(
            match crate::differ::ObservationComparison::with_observation(|observation| {
                desired_identity.compare_row(&state_entry.identity_values, schema, observation)
            })? {
                DeclaredIdentityRowOutcome::Match => Some(true),
                DeclaredIdentityRowOutcome::Mismatch => Some(false),
                DeclaredIdentityRowOutcome::Undecidable(
                    DeclaredIdentityRowUndecidability::DesiredUnresolved
                    | DeclaredIdentityRowUndecidability::StateUncomparable
                    | DeclaredIdentityRowUndecidability::OverrideOriginUnknown { .. }
                    | DeclaredIdentityRowUndecidability::DesiredUnresolvedAndOverrideOriginUnknown {
                        ..
                    },
                ) => None,
            },
        );
    }

    let desired_create_only = DesiredCreateOnlyValues::from_resource(
        candidate.resource,
        schema.as_schema(),
        find_state_by_binding,
        provider_context,
    )?;
    if state_entry.create_only_values.is_empty() {
        return Ok(None);
    }
    let (create_only_count, create_only_matches) =
        crate::differ::ObservationComparison::with_observation(|observation| {
            desired_create_only.resolved_subset_match(
                state_entry.create_only_values(),
                schema.as_schema(),
                observation,
            )
        })?;
    Ok((create_only_count > 0).then_some(create_only_matches))
}

type LegacyLoopAddressKey = (String, String, String, Option<String>);

fn loop_address_key(id: &ResolvedResourceId) -> LegacyLoopAddressKey {
    (
        id.provider().to_string(),
        id.resource_type().to_string(),
        id.identity_str().to_string(),
        id.provider_instance().map(str::to_string),
    )
}

struct LegacyLoopMoveCandidate<'a> {
    resource: &'a Resource,
    destination: ResolvedResourceId,
    legacy: LegacyLoopAddress,
}

/// Detect exact state moves from historical synthetic loop addresses to the
/// anonymous identities now assigned to the same authored elements.
///
/// This is deliberately an exact-address migration oracle. It never falls
/// back to SimHash or distance matching. When multiple desired elements claim
/// the same historical address, the persisted stable identity fields must
/// select exactly one owner.
/// The destination identity comes from the desired resource; its provider,
/// resource type, and instance come from the matched row's projected ID.
pub fn detect_legacy_loop_address_moves(
    resources: &[Resource],
    context: IdentityEvaluationContext<'_>,
    comparison_provider: &dyn ResourceComparisonResolver,
    find_state_by_type: &dyn Fn(&str, &str) -> ScreenedStateEntries<AnonymousIdStateInfo>,
    find_state_by_binding: &dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
    claims: &StateBlockClaims,
    reserved_moves: &[ResolvedMove],
) -> Result<Vec<ResolvedMove>, AnonymousIdentifierReconciliationError> {
    let IdentityEvaluationContext {
        schemas: registry,
        provider_context,
        instance_matching,
    } = context;
    let desired_ids: HashSet<LegacyLoopAddressKey> = resources
        .iter()
        .filter_map(|resource| ResolvedResourceId::try_new(resource.id.clone()))
        .map(|id| loop_address_key(&id))
        .collect();
    let reserved_sources: HashSet<LegacyLoopAddressKey> = reserved_moves
        .iter()
        .map(|migration| loop_address_key(migration.from()))
        .collect();

    let mut candidates = Vec::new();
    for resource in resources {
        let Some(destination) = ResolvedResourceId::try_new(resource.id.clone()) else {
            continue;
        };
        let Some(identity) = resource.id.identity() else {
            continue;
        };
        for legacy in resource.loop_provenance.legacy_candidates(identity) {
            if candidates
                .iter()
                .any(|candidate: &LegacyLoopMoveCandidate<'_>| {
                    candidate.destination == destination && candidate.legacy == legacy
                })
            {
                continue;
            }
            candidates.push(LegacyLoopMoveCandidate {
                resource,
                destination: destination.clone(),
                legacy,
            });
        }
    }

    let mut visited_groups = HashSet::new();
    let mut used_sources = HashSet::new();
    let mut migrations = Vec::new();
    for candidate in &candidates {
        let group_key = (
            candidate.destination.provider().to_string(),
            candidate.destination.resource_type().to_string(),
            candidate.legacy.exact_state_name().to_string(),
            candidate
                .destination
                .provider_instance()
                .map(str::to_string),
        );
        if !visited_groups.insert(group_key.clone()) {
            continue;
        }

        let state_entries = find_state_by_type(&group_key.0, &group_key.1);
        let candidate_entries =
            state_entries.for_resource(&candidate.destination, instance_matching);
        let exact_rows: Vec<&AnonymousIdStateInfo> = candidate_entries
            .all()
            .copied()
            .filter(|entry| entry.name() == group_key.2)
            .collect();
        let [state_entry] = exact_rows.as_slice() else {
            continue;
        };
        let source_key = loop_address_key(state_entry.origin_id());
        let projected_source_key = loop_address_key(state_entry.projected_id());
        if claims.claims_from(state_entry.origin_id().as_inner())
            || reserved_sources.contains(&source_key)
            || desired_ids.contains(&projected_source_key)
            || used_sources.contains(&source_key)
        {
            continue;
        }

        let eligible: Vec<&LegacyLoopMoveCandidate<'_>> = candidates
            .iter()
            .filter(|other| {
                other.destination.provider() == group_key.0
                    && other.destination.resource_type() == group_key.1
                    && other.legacy.exact_state_name() == group_key.2
                    && other.destination.provider_instance() == group_key.3.as_deref()
            })
            .filter(|other| {
                !claims.claims_to(other.destination.as_inner())
                    && !state_entries
                        .all()
                        .any(|entry| entry.name() == other.destination.identity_str())
            })
            .collect();
        let selected = match eligible.as_slice() {
            [only] => match legacy_row_stable_identity_matches(
                only,
                state_entry,
                registry,
                comparison_provider,
                find_state_by_binding,
                provider_context,
            )? {
                Some(true) | None => Some(*only),
                Some(false) => None,
            },
            [] => None,
            multiple => {
                let mut stable_matches = Vec::new();
                for candidate in multiple.iter().copied() {
                    if legacy_row_stable_identity_matches(
                        candidate,
                        state_entry,
                        registry,
                        comparison_provider,
                        find_state_by_binding,
                        provider_context,
                    )? == Some(true)
                    {
                        stable_matches.push(candidate);
                    }
                }
                match stable_matches.as_slice() {
                    [only] => Some(*only),
                    _ => None,
                }
            }
        };

        if let Some(selected) = selected {
            migrations.push(state_entry.move_to(selected.destination.identity().clone()));
            used_sources.insert(source_key);
        }
    }
    Ok(migrations)
}

/// Cross-resource state information used to resolve deferred create-only
/// references like `route_table_id = private_rtb.id` and longer access paths.
#[derive(Clone)]
pub struct AnonymousIdBindingStateInfo {
    /// The producer's kind, including identifier-less legacy data-source rows.
    pub kind: crate::schema::SchemaKind,
    /// The resource name stored in state. Let-bound resources are usually
    /// named by their binding (`private_rtb`, `inst.x`).
    pub name: String,
    /// Persisted attribute values keyed by DSL attribute name (the state JSON
    /// attribute key). The consuming create-only schema canonicalizes them.
    pub attribute_values: BTreeMap<String, crate::resource::SnapshotValue>,
}

fn state_entry_matches_binding_scope(binding: &str, state_name: &str) -> bool {
    binding.contains('.') || !state_name.contains('.')
}

fn resolve_deferred_create_only_value(
    value: &Value,
    find_state_by_binding: &dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
    provider_context: &crate::parser::ProviderContext,
) -> Result<Option<Value>, crate::resource::UnavailableSecretError> {
    let root_bindings = value.root_bindings();
    if root_bindings.is_empty() {
        return Ok(None);
    }
    let mut bindings = ResolvedBindings::default();
    for binding in root_bindings {
        let candidates = find_state_by_binding(binding.as_str())
            .into_iter()
            .filter(|entry| state_entry_matches_binding_scope(binding.as_str(), &entry.name))
            .collect::<Vec<_>>();
        let [entry] = candidates.as_slice() else {
            continue;
        };
        bindings.set_historical_with_completeness(
            binding.as_str(),
            entry.attribute_values.clone(),
            match entry.kind {
                crate::schema::SchemaKind::Resource => BindingValueSource::Managed,
                crate::schema::SchemaKind::DataSource => BindingValueSource::DataSource,
            },
            BindingCompleteness::Complete,
        );
    }
    match crate::resolver::project_deferred_ref_value_status(value, &bindings, provider_context) {
        Ok(crate::resolver::ValueResolution::Present(resolved)) => Ok(Some(resolved)),
        Ok(
            crate::resolver::ValueResolution::Absent(_)
            | crate::resolver::ValueResolution::Unknown(_),
        )
        | Err(
            crate::resolver::ResolutionError::Message(_)
            | crate::resolver::ResolutionError::SecretInPublicPosition(_)
            | crate::resolver::ResolutionError::ProviderFunction(_)
            | crate::resolver::ResolutionError::CollectionPayload(_)
            | crate::resolver::ResolutionError::MissingUpstreamExport { .. }
            | crate::resolver::ResolutionError::MissingManagedAttribute { .. }
            | crate::resolver::ResolutionError::ReferenceCycle { .. }
            | crate::resolver::ResolutionError::Knowledge(_)
            | crate::resolver::ResolutionError::AdmissionConstraints(_)
            | crate::resolver::ResolutionError::DeferredForExpansion(_)
            | crate::resolver::ResolutionError::Context { .. }
            | crate::resolver::ResolutionError::InsideSecret { .. },
        ) => Ok(None),
        Err(crate::resolver::ResolutionError::UnavailableSecret(error)) => Err(error),
    }
}

fn canonical_create_only_value(
    resolved: Value,
    schema: &ResourceSchema,
    attribute: &str,
) -> Result<Option<ResolvedCreateOnlyValue>, UnresolvedReason> {
    let canonical =
        crate::value::canonicalize_desired_attribute_value_with_schema(resolved, schema, attribute)
            .map_err(UnresolvedReason::Type)?;
    let canonical =
        crate::value::canonicalize_state_attribute_value_with_schema(canonical, schema, attribute);
    match canonical {
        crate::value::CanonicalState::Absent => Ok(None),
        crate::value::CanonicalState::Present(value) => ResolvedCreateOnlyValue::from_value(value)
            .map(Some)
            .ok_or(UnresolvedReason::NotComparable),
    }
}

#[derive(Clone)]
struct ResolvedCreateOnlyValue<P: crate::resource::StateValueLeaf = crate::resource::NoPlaceholder>
{
    value: Value<P>,
}

impl<P: crate::resource::StateValueLeaf> ResolvedCreateOnlyValue<P> {
    fn from_value(value: Value<P>) -> Option<Self> {
        comparable_create_only_value_string(&value)?;
        Some(Self { value })
    }

    fn semantically_equal<Q: crate::resource::StateValueLeaf>(
        &self,
        other: &ResolvedCreateOnlyValue<Q>,
        schema: &ResourceSchema,
        attr_type: &AttributeType,
        context: &ObservationComparison<'_>,
    ) -> bool {
        crate::differ::type_aware_equal(
            &self.value,
            &other.value,
            Some(attr_type),
            &schema.defs,
            context,
        )
    }

    fn starts_with(
        &self,
        prefix: &str,
        schema: &ResourceSchema,
        attr_type: &AttributeType,
    ) -> bool {
        let state_key =
            canonical_create_only_value_string(&self.value, Some(attr_type), &schema.defs);
        let prefix_key = canonical_create_only_value_string(
            &Value::<crate::resource::NoPlaceholder>::Concrete(ConcreteValue::String(
                prefix.into(),
            )),
            Some(attr_type),
            &schema.defs,
        );
        state_key
            .zip(prefix_key)
            .is_some_and(|(state, prefix)| state.starts_with(&prefix))
    }
}

/// Whether one configured desired create-only value can be compared yet.
enum DesiredCreateOnlyValue {
    Resolved(ResolvedCreateOnlyValue),
    Prefix(String),
    Unresolved,
}

impl DesiredCreateOnlyValue {
    fn matches_state(
        &self,
        state: &ResolvedCreateOnlyValue<crate::resource::SnapshotLeaf>,
        schema: &ResourceSchema,
        attribute: &str,
        context: &ObservationComparison<'_>,
    ) -> Option<bool> {
        let attr_type = schema
            .attributes
            .get(attribute)
            .map(|attribute| &attribute.attr_type);
        match self {
            Self::Resolved(desired) => Some(attr_type.is_some_and(|attr_type| {
                desired.semantically_equal(state, schema, attr_type, context)
            })),
            Self::Prefix(prefix) => Some(
                attr_type.is_some_and(|attr_type| state.starts_with(prefix, schema, attr_type)),
            ),
            Self::Unresolved => None,
        }
    }
}

#[derive(Debug)]
enum UnresolvedReason {
    NotComparable,
    Type(crate::schema::TypeError),
}

/// Desired create-only values selected by a resource schema.
///
/// Every configured desired attribute with a comparison presence is retained
/// as either a resolved value or an unresolved marker. Values canonicalized to
/// absence are indistinguishable from unconfigured attributes. Persisted values use the separate
/// [`StateCreateOnlyValues`] type so unresolved desired values cannot enter the
/// state side of a comparison.
pub struct DesiredCreateOnlyValues {
    values: BTreeMap<String, DesiredCreateOnlyValue>,
}

fn desired_comparable_values<'attribute, S, D, E>(
    resource: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
    schema: &ResourceSchema,
    attributes: impl IntoIterator<Item = &'attribute str>,
    resolve_value: impl Fn(&Value) -> Result<Value, E>,
    prefer_prefixes: bool,
) -> Result<BTreeMap<String, DesiredCreateOnlyValue>, E> {
    let mut values = BTreeMap::new();
    for attribute in attributes {
        if prefer_prefixes && let Some(prefix) = resource.prefixes.get(attribute) {
            values.insert(
                attribute.to_string(),
                DesiredCreateOnlyValue::Prefix(prefix.clone()),
            );
            continue;
        }
        let Some(value) = resource.get_attr(attribute) else {
            continue;
        };
        let canonical = canonical_create_only_value(resolve_value(value)?, schema, attribute);
        let value = match canonical {
            Ok(None) => continue,
            Ok(Some(value)) => DesiredCreateOnlyValue::Resolved(value),
            Err(UnresolvedReason::NotComparable) => {
                tracing::debug!(
                    attribute = %crate::provider_text::DiagnosticText::new(attribute),
                    reason = "value has no stable comparison form",
                    "stable value is not available for identity comparison"
                );
                DesiredCreateOnlyValue::Unresolved
            }
            Err(UnresolvedReason::Type(error)) => {
                tracing::debug!(
                    attribute = %crate::provider_text::DiagnosticText::new(attribute),
                    error = %crate::provider_text::DiagnosticText::new(error.to_string()),
                    "stable value is not available for identity comparison"
                );
                DesiredCreateOnlyValue::Unresolved
            }
        };
        values.insert(attribute.to_string(), value);
    }
    Ok(values)
}

fn resolved_subset_match(
    desired_values: &BTreeMap<String, DesiredCreateOnlyValue>,
    state_values: &HashMap<String, ResolvedCreateOnlyValue<crate::resource::SnapshotLeaf>>,
    schema: &ResourceSchema,
    context: &ObservationComparison<'_>,
) -> (usize, bool) {
    let mut resolved = 0;
    let mut all_match = true;
    for (attribute, desired) in desired_values {
        let Some(matches) = state_values
            .get(attribute)
            .and_then(|state| desired.matches_state(state, schema, attribute, context))
        else {
            if !matches!(desired, DesiredCreateOnlyValue::Unresolved) {
                resolved += 1;
                all_match = false;
            }
            continue;
        };
        resolved += 1;
        all_match &= matches;
    }
    (resolved, all_match)
}

impl DesiredCreateOnlyValues {
    /// Extract create-only values configured on a resource, resolving simple
    /// state-backed binding references through `find_state_by_binding`.
    pub fn from_resource<S, D>(
        resource: &Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >,
        schema: &ResourceSchema,
        find_state_by_binding: &dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
        provider_context: &crate::parser::ProviderContext,
    ) -> Result<Self, crate::resource::UnavailableSecretError> {
        let values = desired_comparable_values(
            resource,
            schema,
            schema.create_only_attributes(),
            |value| {
                Ok::<_, crate::resource::UnavailableSecretError>(
                    resolve_deferred_create_only_value(
                        value,
                        find_state_by_binding,
                        provider_context,
                    )?
                    .unwrap_or_else(|| value.clone()),
                )
            },
            true,
        )?;
        Ok(Self { values })
    }

    /// Extract desired values when binding resolution is intentionally not
    /// available, such as post-diff moved-block hinting.
    pub fn without_binding_resolution<S, D>(
        resource: &Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >,
        schema: &ResourceSchema,
    ) -> Self {
        let values = desired_comparable_values(
            resource,
            schema,
            schema.create_only_attributes(),
            |value| Ok::<_, std::convert::Infallible>(value.clone()),
            true,
        );
        let values = match values {
            Ok(values) => values,
            Err(never) => match never {},
        };
        Self { values }
    }

    /// Whether at least one create-only attribute was configured.
    pub fn has_configured_values(&self) -> bool {
        !self.values.is_empty()
    }

    fn has_resolved_values(&self) -> bool {
        self.values.values().any(|value| {
            matches!(
                value,
                DesiredCreateOnlyValue::Resolved(_) | DesiredCreateOnlyValue::Prefix(_)
            )
        })
    }

    /// Whether every configured create-only attribute has a comparable value.
    pub fn all_configured_values_resolved(&self) -> bool {
        self.values.values().all(|value| {
            matches!(
                value,
                DesiredCreateOnlyValue::Resolved(_) | DesiredCreateOnlyValue::Prefix(_)
            )
        })
    }

    fn resolved_subset_match(
        &self,
        state_values: &StateCreateOnlyValues,
        schema: &ResourceSchema,
        context: &ObservationComparison<'_>,
    ) -> (usize, bool) {
        resolved_subset_match(&self.values, &state_values.values, schema, context)
    }

    fn match_counts(
        &self,
        state_values: &StateCreateOnlyValues,
        schema: &ResourceSchema,
        context: &ObservationComparison<'_>,
    ) -> (usize, usize) {
        let mut matched = 0;
        let mut mismatched = 0;
        for (attribute, desired_value) in &self.values {
            let Some(state_value) = state_values.values.get(attribute) else {
                continue;
            };
            let Some(matches) =
                desired_value.matches_state(state_value, schema, attribute, context)
            else {
                continue;
            };
            if matches {
                matched += 1;
            } else {
                mismatched += 1;
            }
        }
        (matched, mismatched)
    }

    /// Compare every configured desired value with canonical persisted state
    /// using the resource schema's type-aware equality rules.
    pub fn all_match(
        &self,
        state_values: &StateCreateOnlyValues,
        schema: &ResourceSchema,
        context: &ObservationComparison<'_>,
    ) -> bool {
        self.values.iter().all(|(attribute, desired)| {
            let Some(state) = state_values.values.get(attribute) else {
                return false;
            };
            desired
                .matches_state(state, schema, attribute, context)
                .unwrap_or(false)
        })
    }
}

/// Comparable create-only values selected from state-side observations.
///
/// Inputs may come from a persisted state row or from provider-refreshed
/// [`crate::resource::Current`] attributes. Construction applies each schema attribute's
/// `canonicalize_state` conversion before comparison. Unlike
/// [`DesiredCreateOnlyValues`], this type cannot represent an unresolved
/// configured value. Historical hash leaves stay in the snapshot and are
/// verified by the shared type-aware comparison.
#[derive(Clone, Default)]
pub struct StateCreateOnlyValues {
    values: HashMap<String, ResolvedCreateOnlyValue<crate::resource::SnapshotLeaf>>,
}

impl StateCreateOnlyValues {
    /// Canonicalize and select create-only values from observed state-side
    /// attributes. Missing or non-comparable attributes remain absent.
    pub fn from_state_attributes<P: crate::resource::StateValueLeaf>(
        schema: &ValidatedResourceSchema,
        observed_attributes: &BTreeMap<String, Value<P>>,
    ) -> Self {
        let mut canonical = observed_attributes
            .iter()
            .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value)))
            .collect::<BTreeMap<_, _>>();
        crate::value::canonicalize_snapshot_attribute_map_with_schema(
            &mut canonical,
            schema.as_schema(),
        );
        let values = schema
            .as_schema()
            .create_only_attributes()
            .into_iter()
            .filter_map(|attribute| {
                canonical
                    .get(attribute)
                    .cloned()
                    .and_then(ResolvedCreateOnlyValue::from_value)
                    .map(|value| (attribute.to_string(), value))
            })
            .collect();
        Self { values }
    }

    fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// A complete declared identity that cannot select one legacy state row
/// without operator intent.
#[derive(Debug, Clone)]
pub struct AmbiguousDeclaredIdentityMatch {
    resource: ResolvedResourceId,
    candidate_rows: Vec<ResolvedResourceId>,
}

impl AmbiguousDeclaredIdentityMatch {
    /// The desired anonymous resource whose identity matched multiple rows.
    pub fn resource(&self) -> &ResolvedResourceId {
        &self.resource
    }

    /// Persisted rows that matched the resource's complete declared identity.
    pub fn candidate_rows(&self) -> &[ResolvedResourceId] {
        &self.candidate_rows
    }
}

fn display_candidate_rows(candidate_rows: &[ResolvedResourceId]) -> String {
    candidate_rows
        .iter()
        .map(|candidate| format!("`{candidate}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl std::fmt::Display for AmbiguousDeclaredIdentityMatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let candidates = display_candidate_rows(&self.candidate_rows);
        write!(
            formatter,
            "Anonymous resource `{}` has complete declared identity matching more than one \
             unclaimed legacy state row: {candidates}. Add a `moved` block to select the \
             intended state row.",
            self.resource,
        )
    }
}

impl std::error::Error for AmbiguousDeclaredIdentityMatch {}

/// One legacy row whose identity-bearing name override has no recorded
/// permanent value.
#[derive(Debug, Clone)]
pub struct UnknownIdentityOverrideOriginRow {
    row: ResolvedResourceId,
    attributes: Vec<String>,
}

impl UnknownIdentityOverrideOriginRow {
    pub fn row(&self) -> &ResolvedResourceId {
        &self.row
    }

    pub fn attributes(&self) -> &[String] {
        &self.attributes
    }
}

/// Legacy state cannot expose the natural-key value hidden by a temporary
/// name override, so automatic reconciliation requires operator intent.
#[derive(Debug, Clone)]
pub struct UnknownIdentityOverrideOrigin {
    resource: ResolvedResourceId,
    candidate_rows: Vec<UnknownIdentityOverrideOriginRow>,
}

impl UnknownIdentityOverrideOrigin {
    pub fn resource(&self) -> &ResolvedResourceId {
        &self.resource
    }

    pub fn candidate_rows(&self) -> &[UnknownIdentityOverrideOriginRow] {
        &self.candidate_rows
    }
}

impl std::fmt::Display for UnknownIdentityOverrideOrigin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let candidates = self
            .candidate_rows
            .iter()
            .map(|candidate| {
                let attributes = candidate
                    .attributes
                    .iter()
                    .map(|attribute| format!("`{attribute}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("`{}` ({attributes})", candidate.row)
            })
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            formatter,
            "Anonymous resource `{}` cannot safely reconcile legacy state because the original \
             identity value behind a temporary name override was not recorded for {candidates}. \
             Add a `moved` block to select the intended state row.",
            self.resource,
        )
    }
}

impl std::error::Error for UnknownIdentityOverrideOrigin {}

/// A complete authored identity expression could not be evaluated from the
/// available binding state while legacy rows remain eligible for migration.
#[derive(Debug, Clone)]
pub struct UnresolvedDeclaredIdentityMigration {
    resource: ResolvedResourceId,
    candidate_rows: Vec<ResolvedResourceId>,
}

impl UnresolvedDeclaredIdentityMigration {
    pub fn resource(&self) -> &ResolvedResourceId {
        &self.resource
    }

    pub fn candidate_rows(&self) -> &[ResolvedResourceId] {
        &self.candidate_rows
    }
}

impl std::fmt::Display for UnresolvedDeclaredIdentityMigration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let candidates = display_candidate_rows(&self.candidate_rows);
        write!(
            formatter,
            "Anonymous resource `{}` has an authored declared-identity expression that cannot \
             be evaluated from binding state while unclaimed legacy state rows remain: \
             {candidates}. Add a `moved` block to select the intended state row.",
            self.resource,
        )
    }
}

impl std::error::Error for UnresolvedDeclaredIdentityMigration {}

/// Failures that prevent safe anonymous-state reconciliation.
#[derive(Debug, thiserror::Error)]
pub enum AnonymousIdentifierReconciliationError {
    /// The initialized provider comparison context was unavailable.
    #[error(transparent)]
    Comparison(#[from] ComparisonResolutionError),
    #[error(transparent)]
    SecretComparison(#[from] crate::differ::ComparisonError),
    /// Resolving a desired identity selected historical secret evidence.
    #[error(transparent)]
    UnavailableSecret(#[from] crate::resource::UnavailableSecretError),
    /// More than one legacy row has the same complete declared identity.
    #[error(transparent)]
    AmbiguousDeclaredIdentity(#[from] AmbiguousDeclaredIdentityMatch),
    /// A candidate row's temporary name override lost its permanent origin.
    #[error(transparent)]
    UnknownIdentityOverrideOrigin(#[from] UnknownIdentityOverrideOrigin),
    /// Authored identity evaluation was impossible while legacy rows remain.
    #[error(transparent)]
    UnresolvedDeclaredIdentity(#[from] UnresolvedDeclaredIdentityMigration),
}

/// Reconcile anonymous resource identifiers with existing state.
///
/// For schemas with declared identity, this function matches a legacy state
/// row only when every typed identity-path value recorded in state equals the
/// desired value. Desired when-present absence matches only absence of that
/// path in state. Other create-only values are ignored. For schemas without
/// identity, it retains the historical full/partial create-only matching and
/// SimHash fallback. Every accepted match returns a resolved move from the old
/// row to the resource's freshly computed identifier.
///
/// `find_state_by_type` takes (provider, resource_type) and returns screened
/// state entries for that resource type with their identity-path and
/// create-only values. Existence checks inspect every entry, while heuristic
/// matching only inspects unclaimed candidates.
/// `find_state_by_binding` takes a binding name and returns state entries
/// carrying that binding across resource types, for resolving deferred
/// create-only refs rooted at `binding.attr`, including longer access paths.
/// Binding resolution is unresolvable when zero state entries match and ambiguous when
/// multiple state entries with the same binding are visible in scope. Dotted
/// bindings are already module-qualified by their binding string, while bare
/// bindings only resolve against dot-free root state entry names. An
/// unresolved ordinary create-only value remains eligible for partial-match
/// reconciliation. An unresolved declared-identity expression instead returns
/// a typed error when an unclaimed legacy row exists, because silently skipping
/// that row would turn an address migration into delete plus create.
/// Binding lookup reads an exact address's attributes; it does not select an
/// identity to adopt or re-key, so it is not an identity-candidate source.
/// A configured create-only attribute whose desired value cannot be resolved
/// is represented as `Unresolved`. Reconciliation deliberately excludes it
/// from both the matched and mismatched counts, preserving the existing
/// partial-match behavior. If none of the configured values resolve, the
/// existing SimHash fallback remains in effect.
/// `data_sources` reserves resolved identities because active managed and
/// data-source rows later meet in wait-identifier and execution-result maps
/// keyed by `ResourceId`; reconciliation must not make those entries alias.
/// The reservation uses the state-row uniqueness key
/// `(provider, resource_type, identity)`. It deliberately excludes
/// `provider_instance`, matching state address uniqueness and
/// `StateFile::find_resource`. Candidate matching separately requires the
/// projected row's provider, resource type, and provider instance to equal
/// those of the desired resource.
///
/// Every matching branch returns a [`ResolvedMove`] from the matched persisted
/// row with the desired resource's destination identity. This includes SimHash
/// matches for older identifier formats and unique full or partial create-only
/// matches. When an earlier move has already projected that row, the move also
/// retains the projected source used for in-memory transfer. The persisted
/// origin and projected source keep their provider-instance routes;
/// the destination inherits the matched projected row's provider, resource
/// type, and instance. Matching uses caller-supplied schemas and values.
pub fn reconcile_anonymous_identifiers(
    resources: &[Resource],
    data_sources: &[DataSource],
    context: IdentityEvaluationContext<'_>,
    comparison_provider: &dyn ResourceComparisonResolver,
    find_state_by_type: &dyn Fn(&str, &str) -> ScreenedStateEntries<AnonymousIdStateInfo>,
    find_state_by_binding: &dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
    claims: &StateBlockClaims,
) -> Result<AnonymousIdentifierMatches, AnonymousIdentifierReconciliationError> {
    let IdentityEvaluationContext {
        schemas: registry,
        provider_context,
        instance_matching,
    } = context;
    let mut moves = Vec::new();
    let mut used_names: HashMap<(String, String), HashSet<String>> = HashMap::new();
    for id in resources
        .iter()
        .map(|resource| &resource.id)
        .chain(data_sources.iter().map(|data_source| &data_source.id))
    {
        let Some(identity) = id.identity_str() else {
            continue;
        };
        let key = (id.provider.clone(), id.resource_type.clone());
        used_names
            .entry(key)
            .or_default()
            .insert(identity.to_string());
    }

    let mut claimed_names: HashMap<(String, String), HashSet<String>> = HashMap::new();

    for resource in resources {
        let Some(resolved_resource_id) = ResolvedResourceId::try_new(resource.id.clone()) else {
            continue;
        };
        let resource_identity = resolved_resource_id.identity_str().to_string();

        // Skip let-bound (named) resources entirely. Reconciliation is only
        // meaningful for anonymous hash-derived identifiers. Named resources
        // should never be rebound to a different state entry.
        if resource.binding.is_some() {
            continue;
        }

        if claims.claims_to(&resource.id) {
            continue;
        }

        let Some(schema) = registry.get_for(resource) else {
            continue;
        };
        comparison_provider.comparison_for(registry, &resource.id)?;
        let validated_schema = schema.schema();
        let schema = validated_schema.as_schema();

        let state_entries = find_state_by_type(&resource.id.provider, &resource.id.resource_type);
        let key = (
            resource.id.provider.clone(),
            resource.id.resource_type.clone(),
        );

        // If the resource's name already exists in state, no reconciliation is needed.
        if state_entries
            .all()
            .any(|entry| entry.name() == resource_identity)
        {
            continue;
        }
        let candidate_entries =
            state_entries.for_resource(&resolved_resource_id, instance_matching);

        let candidate_is_available = |entry: &AnonymousIdStateInfo| {
            entry.name() != resource_identity
                && !used_names
                    .get(&key)
                    .is_some_and(|names| names.contains(entry.name()))
                && !claimed_names
                    .get(&key)
                    .is_some_and(|names| names.contains(entry.name()))
        };

        if !validated_schema.identity_paths().is_empty() {
            let available_candidates = candidate_entries
                .candidates()
                .copied()
                .filter(|entry| candidate_is_available(entry));

            let desired_identity = DesiredIdentityValues::from_resource(
                resource,
                validated_schema,
                find_state_by_binding,
                provider_context,
            )?;
            let candidate_outcomes =
                crate::differ::ObservationComparison::with_observation(|observation| {
                    available_candidates
                        .map(|entry| {
                            let outcome = desired_identity.compare_row(
                                &entry.identity_values,
                                validated_schema,
                                observation,
                            );
                            (entry, outcome)
                        })
                        .collect::<Vec<_>>()
                })?;

            let mut unknown_override_rows = candidate_outcomes
                .iter()
                .filter_map(|(entry, outcome)| match outcome {
                    DeclaredIdentityRowOutcome::Match | DeclaredIdentityRowOutcome::Mismatch => {
                        None
                    }
                    DeclaredIdentityRowOutcome::Undecidable(reason) => reason
                        .override_hidden_attributes()
                        .map(|attributes| UnknownIdentityOverrideOriginRow {
                            row: entry.origin_id().clone(),
                            attributes: attributes.iter().cloned().collect(),
                        }),
                })
                .collect::<Vec<_>>();
            if !unknown_override_rows.is_empty() {
                unknown_override_rows.sort_by_key(|candidate| candidate.row.to_string());
                return Err(UnknownIdentityOverrideOrigin {
                    resource: resolved_resource_id,
                    candidate_rows: unknown_override_rows,
                }
                .into());
            }

            let mut unresolved_candidate_rows = candidate_outcomes
                .iter()
                .filter_map(|(entry, outcome)| match outcome {
                    DeclaredIdentityRowOutcome::Match | DeclaredIdentityRowOutcome::Mismatch => {
                        None
                    }
                    DeclaredIdentityRowOutcome::Undecidable(reason) => reason
                        .desired_is_unresolved()
                        .then(|| entry.origin_id().clone()),
                })
                .collect::<Vec<_>>();
            if !unresolved_candidate_rows.is_empty() {
                unresolved_candidate_rows.sort_by_key(ToString::to_string);
                return Err(UnresolvedDeclaredIdentityMigration {
                    resource: resolved_resource_id,
                    candidate_rows: unresolved_candidate_rows,
                }
                .into());
            }

            let matches = candidate_outcomes
                .iter()
                .filter_map(|(entry, outcome)| match outcome {
                    DeclaredIdentityRowOutcome::Match => Some(*entry),
                    DeclaredIdentityRowOutcome::Mismatch => None,
                    DeclaredIdentityRowOutcome::Undecidable(
                        DeclaredIdentityRowUndecidability::DesiredUnresolved
                        | DeclaredIdentityRowUndecidability::StateUncomparable
                        | DeclaredIdentityRowUndecidability::OverrideOriginUnknown { .. }
                        | DeclaredIdentityRowUndecidability::DesiredUnresolvedAndOverrideOriginUnknown {
                            ..
                        },
                    ) => None,
                })
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [matched_entry] => {
                    moves.push(matched_entry.move_to(resolved_resource_id.identity().clone()));
                    claimed_names
                        .entry(key)
                        .or_default()
                        .insert(matched_entry.name().to_string());
                }
                [] => {}
                _ => {
                    let mut candidate_rows = matches
                        .iter()
                        .map(|entry| entry.origin_id().clone())
                        .collect::<Vec<_>>();
                    candidate_rows.sort_by_key(ToString::to_string);
                    return Err(AmbiguousDeclaredIdentityMatch {
                        resource: resolved_resource_id,
                        candidate_rows,
                    }
                    .into());
                }
            }
            continue;
        }

        let resource_co_values = DesiredCreateOnlyValues::from_resource(
            resource,
            schema,
            find_state_by_binding,
            provider_context,
        )?;

        if !resource_co_values.has_resolved_values() {
            // No create-only properties or none set: use SimHash-based Hamming distance
            // matching to find the closest state entry.
            let Some(AnonymousHashSuffix::SimHash(resource_hash)) =
                extract_hash_from_identifier(&resource_identity)
            else {
                continue;
            };

            let candidates = candidate_entries
                .candidates()
                .copied()
                .filter(|entry| candidate_is_available(entry))
                .filter_map(|entry| match extract_hash_from_identifier(entry.name()) {
                    Some(AnonymousHashSuffix::SimHash(hash)) => Some((entry, hash)),
                    _ => None,
                });

            if let Some((state_entry, _)) =
                closest_unique_simhash_match(resource_hash, candidates, |(_, hash)| hash)
            {
                // The state entry may use an older identifier format (e.g.
                // pre-provider-prefix). Keep our freshly-computed new-format
                // name on the resource and record a move so the wiring
                // layer can re-key the state entry.
                moves.push(state_entry.move_to(resolved_resource_id.identity().clone()));
                claimed_names
                    .entry(key)
                    .or_default()
                    .insert(state_entry.name().to_string());
            }
            continue;
        }

        // Full matches handle no-edit upgrades where the hash input changed
        // across Carina versions but every create-only value is unchanged.
        // Prefer a unique full match over partial matches; if full matches are
        // ambiguous, skip rather than guessing. Partial matches keep the
        // existing "some create-only values changed" reconciliation behavior.
        // Entries already used by another current resource are live and must
        // not be stolen; entries claimed earlier in this pass are also excluded
        // so two resources cannot collapse onto the same state row.
        let mut full_matches: Vec<&AnonymousIdStateInfo> = Vec::new();
        let mut partial_matches: Vec<&AnonymousIdStateInfo> = Vec::new();
        for entry in candidate_entries.candidates().copied() {
            if !candidate_is_available(entry) {
                continue;
            }

            let (matched, mismatched) =
                crate::differ::ObservationComparison::with_observation(|observation| {
                    resource_co_values.match_counts(entry.create_only_values(), schema, observation)
                })?;

            if matched > 0 && mismatched == 0 {
                full_matches.push(entry);
            } else if matched > 0 && mismatched > 0 {
                partial_matches.push(entry);
            }
        }

        let matched_name = if full_matches.len() == 1 {
            Some(full_matches[0])
        } else if full_matches.is_empty() && partial_matches.len() == 1 {
            Some(partial_matches[0])
        } else {
            None
        };

        if let Some(matched_entry) = matched_name {
            moves.push(matched_entry.move_to(resolved_resource_id.identity().clone()));
            claimed_names
                .entry(key)
                .or_default()
                .insert(matched_entry.name().to_string());
        }
    }
    Ok(AnonymousIdentifierMatches::from_detection(resources, moves))
}

/// Automatic matches with separate exits for real moves and protection evidence.
#[derive(Debug)]
pub struct AnonymousIdentifierMatches {
    moves: Vec<ResolvedMove>,
    declarations: Vec<(ResolvedResourceId, ResolvedResourceId)>,
}

impl AnonymousIdentifierMatches {
    pub fn empty() -> Self {
        Self {
            moves: Vec::new(),
            declarations: Vec::new(),
        }
    }

    // Only the matching routines can associate a row with its declaration.
    fn from_detection(resources: &[Resource], moves: Vec<ResolvedMove>) -> Self {
        if moves.is_empty() {
            return Self::empty();
        }
        let address = |id: &ResolvedResourceId| {
            (
                id.provider().to_owned(),
                id.resource_type().to_owned(),
                id.identity().clone(),
            )
        };
        let mut by_destination = HashMap::<_, Vec<_>>::new();
        for resource in resources {
            if let Some(declared) = ResolvedResourceId::try_new(resource.id.clone()) {
                by_destination
                    .entry(address(&declared))
                    .or_default()
                    .push(declared);
            }
        }
        let declarations = moves
            .iter()
            .filter_map(|matched| {
                let [declared] = by_destination.get(&address(matched.to()))?.as_slice() else {
                    return None;
                };
                Some((matched.from().clone(), declared.clone()))
            })
            .collect();
        Self {
            moves,
            declarations,
        }
    }

    pub fn into_moves(self) -> Vec<ResolvedMove> {
        self.moves
    }
}

/// Full desired-resource context plus the subset still eligible and the
/// origins already claimed by earlier anonymous-to-named fixed-point passes.
pub struct AnonymousToNamedCandidates<'a> {
    resources: &'a [Resource],
    eligible_ids: &'a HashSet<ResourceId>,
    claimed_origins: &'a AnonymousToNamedClaimedOrigins,
}

impl<'a> AnonymousToNamedCandidates<'a> {
    /// Keep all desired addresses visible for orphan screening while limiting
    /// move detection to `eligible_ids` and retaining earlier-pass claims.
    pub fn new(
        resources: &'a [Resource],
        eligible_ids: &'a HashSet<ResourceId>,
        claimed_origins: &'a AnonymousToNamedClaimedOrigins,
    ) -> Self {
        Self {
            resources,
            eligible_ids,
            claimed_origins,
        }
    }

    fn eligible(&self) -> impl Iterator<Item = &Resource> {
        self.resources
            .iter()
            .filter(|resource| self.eligible_ids.contains(&resource.id))
    }
}

/// Persisted origins already assigned by earlier anonymous-to-named passes.
///
/// Keeping the incumbent desired address with each origin lets a later pass
/// report both sides of a cross-pass contest without inferring ownership from
/// the projected state name.
#[derive(Default)]
pub struct AnonymousToNamedClaimedOrigins {
    claimant_by_origin: HashMap<ResourceId, ResourceId>,
}

impl AnonymousToNamedClaimedOrigins {
    /// Index accepted detected moves by their persisted origins.
    pub fn from_moves(moves: &[ResolvedMove]) -> Self {
        let claimant_by_origin = moves
            .iter()
            .map(|resolved_move| {
                (
                    resolved_move.from().as_inner().clone(),
                    resolved_move.to().as_inner().clone(),
                )
            })
            .collect();
        Self { claimant_by_origin }
    }

    fn claimant_for(&self, origin: &ResolvedResourceId) -> Option<&ResourceId> {
        self.claimant_by_origin.get(origin.as_inner())
    }

    fn contains(&self, origin: &ResolvedResourceId) -> bool {
        self.claimant_for(origin).is_some()
    }
}

/// A desired resource whose full create-only match is an origin assigned in
/// an earlier fixed-point pass.
pub struct AnonymousToNamedCrossPassContest {
    origin: ResolvedResourceId,
    incumbent: ResourceId,
    contender: ResourceId,
}

impl AnonymousToNamedCrossPassContest {
    /// Return the contested origin, incumbent destination, and later
    /// contender destination.
    pub fn into_parts(self) -> (ResolvedResourceId, ResourceId, ResourceId) {
        (self.origin, self.incumbent, self.contender)
    }
}

/// Moves accepted in one detection pass plus contests against earlier passes.
pub struct AnonymousToNamedRenameDetection {
    matches: AnonymousIdentifierMatches,
    cross_pass_contests: Vec<AnonymousToNamedCrossPassContest>,
}

impl AnonymousToNamedRenameDetection {
    /// Separate accepted moves from contests against earlier passes.
    pub fn into_parts(self) -> (Vec<ResolvedMove>, Vec<AnonymousToNamedCrossPassContest>) {
        (self.matches.into_moves(), self.cross_pass_contests)
    }

    pub fn into_protection_candidates(self) -> AnonymousIdentifierMatches {
        if self.cross_pass_contests.is_empty() {
            self.matches
        } else {
            AnonymousIdentifierMatches::empty()
        }
    }
}

/// State indexes used while matching named resources to anonymous state rows.
pub struct AnonymousToNamedStateLookup<'a> {
    find_by_type: &'a dyn Fn(&str, &str) -> ScreenedStateEntries<AnonymousIdStateInfo>,
    find_by_binding: &'a dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
}

impl<'a> AnonymousToNamedStateLookup<'a> {
    pub fn new(
        find_by_type: &'a dyn Fn(&str, &str) -> ScreenedStateEntries<AnonymousIdStateInfo>,
        find_by_binding: &'a dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
    ) -> Self {
        Self {
            find_by_type,
            find_by_binding,
        }
    }
}

/// Detect let-bound (named) resources that were previously anonymous.
///
/// When a user converts an anonymous resource to a `let`-bound resource while
/// preserving the same create-only attributes, the old state entry (with a
/// hash-derived name) doesn't match the new binding name. Without this
/// detection the differ treats the change as delete + create, which for
/// destructive resources (e.g., `awscc.sso.Instance`) can wipe out live data.
///
/// Returns resolved moves from each old anonymous state row to the matched
/// named resource. The wiring layer applies them before running the differ.
/// The destination identity comes from the desired resource; its provider,
/// resource type, and instance come from the matched row's projected ID.
/// `find_state_by_binding` resolves the same `binding.attr`-rooted reference
/// chains as [`reconcile_anonymous_identifiers`]; missing or ambiguous
/// binding rows leave that create-only value unresolved. Unlike anonymous
/// reconciliation's documented partial matching, rename detection never uses
/// a create-only subset: every configured value must be resolved before the
/// create-only path is eligible.
///
/// Matching rules:
/// 1. Only `let`-bound resources are candidates (those with `binding.is_some()`)
/// 2. The resource's binding name must not already exist in state
/// 3. For resources with fully resolved configured create-only attributes:
///    exactly one orphaned anonymous state entry whose values all match wins.
///    Ambiguous matches are skipped without a fallback. If otherwise-unique
///    matches from multiple desired resources select the same orphan in one
///    pass, every claim on that orphan is also skipped. A full match on an
///    origin claimed in an earlier pass is reported as a cross-pass contest,
///    also without a SimHash fallback.
/// 4. For resources with no configured create-only attributes, or with a
///    fully resolved create-only set that matches zero state rows, fall back
///    to SimHash Hamming-distance matching among rows that do not explicitly
///    contradict any desired create-only value. This uses the same SimHash
///    that `compute_anonymous_identifiers` would have produced. A partially
///    unresolved desired set does not fall back because its identity inputs
///    are not known well enough to select a prior row safely.
///
/// An "orphaned" state entry is one whose name is not used by any current DSL
/// resource (so it would otherwise appear as a Delete in the plan).
pub fn detect_anonymous_to_named_renames(
    candidates: AnonymousToNamedCandidates<'_>,
    context: IdentityEvaluationContext<'_>,
    comparison_provider: &dyn ResourceComparisonResolver,
    state_lookup: AnonymousToNamedStateLookup<'_>,
    providers: &CanonicalizedProviderConfigs,
    identity_attributes_fn: &dyn Fn(&str) -> Vec<String>,
    claims: &StateBlockClaims,
) -> Result<AnonymousToNamedRenameDetection, AnonymousIdentifierReconciliationError> {
    let IdentityEvaluationContext {
        schemas: registry,
        provider_context,
        instance_matching,
    } = context;
    // Collect the set of resource names currently used in the DSL per
    // (provider, resource_type). Any state entry not in this set is an orphan.
    let mut used_names: HashMap<(String, String), HashSet<String>> = HashMap::new();
    for resource in candidates.resources {
        let Some(identity) = resource.id.identity_str() else {
            continue;
        };
        let key = (
            resource.id.provider.clone(),
            resource.id.resource_type.clone(),
        );
        used_names
            .entry(key)
            .or_default()
            .insert(identity.to_string());
    }

    let mut renames = Vec::new();
    let mut cross_pass_contests = Vec::new();

    for resource in candidates.eligible() {
        // Only rename let-bound resources whose binding was previously anonymous.
        if resource.binding.is_none() {
            continue;
        }
        let Some(to) = ResolvedResourceId::try_new(resource.id.clone()) else {
            continue;
        };
        let resource_identity = to.identity_str();
        if claims.claims_to(&resource.id) {
            continue;
        }

        let Some(schema) = registry.get_for(resource) else {
            continue;
        };
        comparison_provider.comparison_for(registry, &resource.id)?;
        let schema = schema.as_schema();

        let state_entries =
            (state_lookup.find_by_type)(&resource.id.provider, &resource.id.resource_type);

        // Skip if the binding name already exists in state — nothing to rename.
        if state_entries
            .all()
            .any(|entry| entry.name() == resource_identity)
        {
            continue;
        }
        let candidate_entries = state_entries.for_resource(&to, instance_matching);

        let used_in_dsl = used_names
            .get(&(
                resource.id.provider.clone(),
                resource.id.resource_type.clone(),
            ))
            .cloned()
            .unwrap_or_default();

        // This is empty only when the resource configures no create-only
        // attributes. Configured-but-unresolved values remain explicit.
        let resource_co_values = DesiredCreateOnlyValues::from_resource(
            resource,
            schema,
            state_lookup.find_by_binding,
            provider_context,
        )?;

        let simhash_match = || {
            crate::differ::ObservationComparison::with_observation(|observation| {
                let resource_hash =
                    compute_resource_simhash(resource, providers, identity_attributes_fn);
                let candidates = candidate_entries
                    .candidates()
                    .copied()
                    .filter(|entry| !used_in_dsl.contains(entry.name()))
                    .filter(|entry| !candidates.claimed_origins.contains(entry.origin_id()))
                    .filter(|entry| {
                        let (_matched, mismatched) = resource_co_values.match_counts(
                            entry.create_only_values(),
                            schema,
                            observation,
                        );
                        mismatched == 0
                    })
                    .filter_map(|entry| match extract_hash_from_identifier(entry.name()) {
                        Some(AnonymousHashSuffix::SimHash(hash)) => Some((entry, hash)),
                        _ => None,
                    });
                closest_unique_simhash_match(resource_hash, candidates, |(_, hash)| hash)
                    .map(|(entry, _)| entry)
            })
        };

        let matched_entry: Option<&AnonymousIdStateInfo> = if resource_co_values
            .has_configured_values()
            && resource_co_values.all_configured_values_resolved()
        {
            // Create-only path: find orphaned entries whose create-only values all match.
            let mut matches: Vec<&AnonymousIdStateInfo> = Vec::new();
            let mut prior_claimed_matches = Vec::new();
            for entry in candidate_entries.candidates().copied() {
                let prior_claimant = candidates.claimed_origins.claimant_for(entry.origin_id());
                let anonymous_identity = prior_claimant
                    .map_or_else(|| entry.name(), |_| entry.origin_id().identity_str());
                if extract_hash_from_identifier(anonymous_identity).is_none() {
                    continue;
                }
                let all_match =
                    crate::differ::ObservationComparison::with_observation(|observation| {
                        resource_co_values.all_match(
                            entry.create_only_values(),
                            schema,
                            observation,
                        )
                    })?;
                if !all_match {
                    continue;
                }
                if let Some(incumbent) = prior_claimant {
                    prior_claimed_matches.push((entry, incumbent));
                } else if !used_in_dsl.contains(entry.name()) {
                    matches.push(entry);
                }
            }
            if prior_claimed_matches.is_empty() {
                match matches.as_slice() {
                    [entry] => Some(*entry),
                    [] => simhash_match()?,
                    _ => None,
                }
            } else {
                cross_pass_contests.extend(prior_claimed_matches.into_iter().map(
                    |(entry, incumbent)| AnonymousToNamedCrossPassContest {
                        origin: entry.origin_id().clone(),
                        incumbent: incumbent.clone(),
                        contender: resource.id.clone(),
                    },
                ));
                None
            }
        } else if resource_co_values.has_configured_values() {
            // At least one configured value is unresolved. Neither a subset
            // comparison nor SimHash is safe enough to select a prior row.
            None
        } else {
            simhash_match()?
        };

        if let Some(entry) = matched_entry {
            renames.push(entry.move_to(to.identity().clone()));
        }
    }

    let mut claims_per_origin = HashMap::<ResourceId, usize>::new();
    for resolved_move in &renames {
        *claims_per_origin
            .entry(resolved_move.from().as_inner().clone())
            .or_default() += 1;
    }
    renames.retain(|resolved_move| {
        claims_per_origin
            .get(resolved_move.from().as_inner())
            .is_some_and(|count| *count == 1)
    });

    Ok(AnonymousToNamedRenameDetection {
        matches: AnonymousIdentifierMatches::from_detection(candidates.resources, renames),
        cross_pass_contests,
    })
}

#[cfg(test)]
pub fn detect_anonymous_to_named_renames_for_test(
    resources: &[Resource],
    registry: &SchemaRegistry,
    find_state_by_type: &dyn Fn(&str, &str) -> ScreenedStateEntries<AnonymousIdStateInfo>,
    find_state_by_binding: &dyn Fn(&str) -> Vec<AnonymousIdBindingStateInfo>,
    providers: &[crate::parser::ExpandedProviderConfig],
    identity_attributes_fn: &dyn Fn(&str) -> Vec<String>,
    claims: &StateBlockClaims,
) -> Vec<(ResolvedResourceId, ResolvedResourceId)> {
    let providers = CanonicalizedProviderConfigs::from_configs_for_test(providers.to_vec());
    let (_, comparison_provider) = crate::provider::comparison_fixture_for_test(
        registry,
        resources.iter().map(|resource| &resource.id),
    );
    let candidates = resources
        .iter()
        .map(|resource| resource.id.clone())
        .collect();
    let claimed_origins = AnonymousToNamedClaimedOrigins::default();
    let (moves, contests) = detect_anonymous_to_named_renames(
        AnonymousToNamedCandidates::new(resources, &candidates, &claimed_origins),
        IdentityEvaluationContext {
            schemas: registry,
            provider_context: &crate::parser::ProviderContext::new(
                crate::EnvironmentSnapshot::empty(),
            ),
            instance_matching: InstanceMatching::Same,
        },
        &comparison_provider,
        AnonymousToNamedStateLookup::new(find_state_by_type, find_state_by_binding),
        &providers,
        identity_attributes_fn,
        claims,
    )
    .expect("anonymous-to-named comparison fixture must resolve")
    .into_parts();
    debug_assert!(contests.is_empty());
    moves
        .into_iter()
        .map(|movement| {
            let edge = movement.into_edge();
            (edge.from().clone(), edge.to().clone())
        })
        .collect()
}

#[cfg(test)]
mod tests;
