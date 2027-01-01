//! Type-aware comparison logic for diffing resource attributes.

use crate::resource::DifferEq;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use indexmap::IndexMap;

#[cfg(test)]
use crate::explicit::ExplicitFieldsView;
use crate::explicit::{ExplicitFieldsViewNode, ExplicitProjection, PriorAuthoring};
use crate::numeric::compare_int_float;
use crate::provider::NestedWriteOnlyRecord;
use crate::references::{ReferenceOperand, ReferenceSide};
use crate::resource::knowledge::is_known_public;
use crate::resource::{
    ApplyTimeUnknown, CanonicalComparisonAttributes, ConcreteValue, DeferredValue,
    InterpolationPart, MaskedComparisonAttributes, ResolvedIgnoreChanges, SavedValueViews,
    SnapshotValue as Value, ValueString, merge_with_saved, value_at_leaf,
};
use crate::schema::{
    CompiledAttributeType as AttributeType, CompiledResourceSchema as ResourceSchema, DslTransform,
    LeafPath, TypeIdentity, empty_defs_for_schema_walks,
};
use crate::value::{PersistedValue, SerializationError, contains_secret};

#[cfg(any(test, feature = "test-utils"))]
thread_local! {
    static PUBLIC_HASH_VERIFICATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub fn public_hash_verification_count_for_test() -> u64 {
    PUBLIC_HASH_VERIFICATIONS.with(std::cell::Cell::get)
}

/// A comparison cannot publish a verdict without its required evidence.
#[derive(Debug, thiserror::Error)]
pub enum ComparisonError {
    #[error(transparent)]
    Reference(#[from] Box<crate::references::ReferencePlanError>),
    #[error(transparent)]
    Secret(#[from] SerializationError),
}

impl From<ComparisonError> for crate::provider::HostError {
    fn from(error: ComparisonError) -> Self {
        Self::invalid_input_caused_by(
            "Failed to compare resource attributes",
            crate::provider_text::HostDiagnostic::capture_host_or_provider(error),
        )
    }
}

#[derive(Debug, Clone, Copy)]
enum ComparisonErrors<'a> {
    Scoped(&'a std::cell::RefCell<Option<ComparisonError>>),
    #[cfg(any(test, feature = "test-utils"))]
    Test,
}

impl ComparisonErrors<'_> {
    fn retain(self, error: ComparisonError) {
        match self {
            Self::Scoped(errors) => {
                errors.borrow_mut().get_or_insert(error);
            }
            #[cfg(any(test, feature = "test-utils"))]
            Self::Test => panic!("unexpected comparison failure in test fixture: {error}"),
        }
    }
}

/// Shared comparison core parameterized by an explicit reference equality policy.
/// Planning entry points accept only [`PlanningComparison`].
#[derive(Debug, Clone, Copy)]
pub struct ComparisonContext<'a, R: ReferenceEquality> {
    references: R,
    errors: ComparisonErrors<'a>,
    path: &'a str,
    paths: Option<&'a [String; 2]>,
    indices: Option<&'a [Vec<usize>; 2]>,
    reversed_paths: bool,
    sides: [ReferenceSide; 2],
    origins: [Option<&'a OperandOrigins>; 2],
    merge_origins: Option<&'a std::cell::RefCell<OperandOrigins>>,
    rendered: Option<&'a std::cell::RefCell<RenderedChanges>>,
    values: ComparedValues,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComparedValues {
    Observations,
    StoredAndFinalDesired,
}

pub type PlanningComparison<'a> = ComparisonContext<'a, PlanningEquality<'a>>;
pub type ObservationComparison<'a> = ComparisonContext<'a, ObservationEquality>;
pub type AuthoringComparison<'a> = ComparisonContext<'a, AuthoringEquality<'a>>;
pub(crate) type SavedPlanComparison<'a> = ComparisonContext<'a, DisplayEquality>;

mod sealed {
    pub trait Sealed {}
}

/// A closed set of policies for shared structural comparison helpers.
pub trait ReferenceEquality: sealed::Sealed + std::fmt::Debug + Copy {
    #[doc(hidden)]
    const PLANNING: bool = false;

    #[doc(hidden)]
    fn validate_secret(
        &self,
        _operand: &ReferenceOperand,
        _value: &Value,
        _ty: &AttributeType,
        _defs: &BTreeMap<String, AttributeType>,
    ) {
    }

    #[doc(hidden)]
    fn equal(
        &self,
        operands: &[ReferenceOperand; 2],
        identity: &TypeIdentity,
        a: &ValueString,
        b: &ValueString,
    ) -> bool;
}

#[derive(Debug, Clone, Copy)]
pub struct PlanningEquality<'a>(&'a ReferenceComparisonSession<'a>);

/// Observation changes are byte changes, including reference-typed leaves.
#[derive(Debug, Clone, Copy)]
pub struct ObservationEquality;

/// Reuse prepared identities solely for authoring correspondence during state
/// writeback. Missing evidence stays unequal and never blocks persistence of
/// a provider operation that has already completed.
#[derive(Debug, Clone, Copy)]
pub struct AuthoringEquality<'a> {
    references: Option<&'a crate::references::ResolvedReferences>,
    resource: &'a crate::resource::ResourceId,
}

/// Byte equality for rendering recorded effects. This policy cannot enter a
/// planning API and never resolves references or changes recorded effects.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DisplayEquality;

impl sealed::Sealed for PlanningEquality<'_> {}
impl sealed::Sealed for ObservationEquality {}
impl sealed::Sealed for AuthoringEquality<'_> {}
impl sealed::Sealed for DisplayEquality {}

impl ReferenceEquality for PlanningEquality<'_> {
    const PLANNING: bool = true;

    fn validate_secret(
        &self,
        operand: &ReferenceOperand,
        value: &Value,
        ty: &AttributeType,
        defs: &BTreeMap<String, AttributeType>,
    ) {
        if let Err(error) = crate::references::validate_secret_operand(
            self.0.resource,
            value,
            crate::schema::EffectiveType::for_value_walk(ty, defs),
            &operand.path,
        ) {
            self.0.error.borrow_mut().get_or_insert(error.into());
        }
    }

    fn equal(
        &self,
        operands: &[ReferenceOperand; 2],
        identity: &TypeIdentity,
        a: &ValueString,
        b: &ValueString,
    ) -> bool {
        match self
            .0
            .references
            .equal(self.0.resource, identity, a, b, operands)
        {
            Ok(equal) => equal,
            Err(error) => {
                self.0.error.borrow_mut().get_or_insert(error.into());
                false
            }
        }
    }
}

impl ReferenceEquality for ObservationEquality {
    fn equal(
        &self,
        _: &[ReferenceOperand; 2],
        _: &TypeIdentity,
        a: &ValueString,
        b: &ValueString,
    ) -> bool {
        a == b
    }
}

impl ReferenceEquality for AuthoringEquality<'_> {
    fn equal(
        &self,
        operands: &[ReferenceOperand; 2],
        identity: &TypeIdentity,
        a: &ValueString,
        b: &ValueString,
    ) -> bool {
        self.references.map_or(a == b, |references| {
            references
                .equal(self.resource, identity, a, b, operands)
                .unwrap_or(false)
        })
    }
}

impl ReferenceEquality for DisplayEquality {
    fn equal(
        &self,
        _: &[ReferenceOperand; 2],
        _: &TypeIdentity,
        a: &ValueString,
        b: &ValueString,
    ) -> bool {
        a == b
    }
}

#[derive(Debug)]
struct ReferenceComparisonSession<'a> {
    references: &'a crate::references::ResolvedReferences,
    resource: &'a crate::resource::ResourceId,
    error: std::cell::RefCell<Option<ComparisonError>>,
}

fn comparison_context<'a, R: ReferenceEquality>(
    references: R,
    errors: ComparisonErrors<'a>,
) -> ComparisonContext<'a, R> {
    ComparisonContext {
        references,
        errors,
        path: "",
        paths: None,
        indices: None,
        reversed_paths: false,
        sides: [ReferenceSide::Current, ReferenceSide::Desired],
        origins: [None, None],
        merge_origins: None,
        rendered: None,
        values: ComparedValues::Observations,
    }
}

fn checked_comparison<R: ReferenceEquality, T>(
    references: R,
    compare: impl for<'session> FnOnce(ComparisonContext<'session, R>) -> T,
) -> Result<T, ComparisonError> {
    let errors = std::cell::RefCell::new(None);
    let result = compare(comparison_context(
        references,
        ComparisonErrors::Scoped(&errors),
    ));
    match errors.into_inner() {
        Some(error) => Err(error),
        None => Ok(result),
    }
}

impl<'a> ObservationComparison<'a> {
    /// Compare observations only after every secret verification succeeds.
    pub fn with_observation<T>(
        compare: impl for<'session> FnOnce(&ObservationComparison<'session>) -> T,
    ) -> Result<T, ComparisonError> {
        checked_comparison(ObservationEquality, |context| compare(&context))
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test() -> Self {
        comparison_context(ObservationEquality, ComparisonErrors::Test)
    }
}

impl AuthoringComparison<'_> {
    pub fn with_authoring<T>(
        references: Option<&crate::references::ResolvedReferences>,
        resource: &crate::resource::ResourceId,
        compare: impl for<'session> FnOnce(&AuthoringComparison<'session>) -> T,
    ) -> Result<T, ComparisonError> {
        checked_comparison(
            AuthoringEquality {
                references,
                resource,
            },
            |context| compare(&context),
        )
    }
}

impl PlanningComparison<'_> {
    /// Only this scope constructs a planning context. Its higher-ranked
    /// callback cannot release output until missing witness entries have been
    /// checked, and cannot return the context itself. Secret verification errors
    /// share that boundary and can never become a changed verdict.
    pub fn with_references<T>(
        references: &crate::references::ResolvedReferences,
        resource: &crate::resource::ResourceId,
        compare: impl for<'session> FnOnce(&PlanningComparison<'session>) -> T,
    ) -> Result<T, ComparisonError> {
        let session = ReferenceComparisonSession {
            references,
            resource,
            error: std::cell::RefCell::new(None),
        };
        let context = comparison_context(
            PlanningEquality(&session),
            ComparisonErrors::Scoped(&session.error),
        );
        let result = compare(&context);
        match session.error.into_inner() {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }
}

impl SavedPlanComparison<'_> {
    pub(crate) fn with_recorded_effects<T>(
        compare: impl for<'session> FnOnce(SavedPlanComparison<'session>) -> T,
    ) -> Result<T, ComparisonError> {
        checked_comparison(DisplayEquality, compare)
    }
}

/// Origin overrides for values introduced by saved merges or projections.
/// These are created where values are copied, never by pairing a second time.
pub(crate) type OperandOrigins = HashMap<String, ReferenceOperand>;
pub(crate) type RenderedChanges = std::collections::BTreeSet<(ReferenceSide, String)>;

impl<R: ReferenceEquality> ComparisonContext<'_, R> {
    /// Observation policy within the same checked comparison scope.
    pub fn observation(&self) -> ObservationComparison<'_> {
        ComparisonContext {
            references: ObservationEquality,
            errors: self.errors,
            path: self.path,
            paths: self.paths,
            indices: self.indices,
            reversed_paths: self.reversed_paths,
            sides: self.sides,
            origins: self.origins,
            merge_origins: self.merge_origins,
            rendered: self.rendered,
            values: ComparedValues::Observations,
        }
    }

    fn secret_matches_state(
        &self,
        payload: &crate::resource::SecretPayload<
            crate::resource::SnapshotLeaf,
            crate::resource::AbsoluteBindingAddress,
        >,
        state: &Value,
    ) -> bool {
        let content = payload.value();
        match content.try_inspect(|value| secret_matches_state(value, state)) {
            Ok(equal) => equal,
            Err(error) => {
                self.errors.retain(error.into());
                false
            }
        }
    }

    fn validate_secret_operands(
        &self,
        a: &Value,
        b: &Value,
        ty: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) {
        if let Some(ty) = ty {
            for (value, operand) in [a, b].into_iter().zip(self.reference_operands()) {
                if contains_secret(value) {
                    self.references.validate_secret(&operand, value, ty, defs);
                }
            }
        }
    }

    pub(crate) fn at_path<'p>(&'p self, path: &'p str) -> ComparisonContext<'p, R> {
        ComparisonContext {
            references: self.references,
            path,
            paths: None,
            indices: None,
            reversed_paths: false,
            ..*self
        }
    }

    pub(crate) fn tracking_rows<'p>(
        &'p self,
        rendered: &'p std::cell::RefCell<RenderedChanges>,
    ) -> ComparisonContext<'p, R> {
        ComparisonContext {
            rendered: Some(rendered),
            ..*self
        }
    }

    /// Called only when a changed leaf/whole-value row is emitted. This tracks
    /// row provenance, not equality, and never enumerates comparison pairs.
    pub(crate) fn rendered_change(
        &self,
        old: Option<&Value>,
        new: Option<&Value>,
        ty: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) {
        let Some(rendered) = self.rendered else {
            return;
        };
        fn leaves<R: ReferenceEquality>(
            value: &Value,
            side: usize,
            ty: Option<&AttributeType>,
            defs: &BTreeMap<String, AttributeType>,
            context: &ComparisonContext<'_, R>,
            changes: &mut RenderedChanges,
        ) {
            match value {
                Value::Concrete(ConcreteValue::Map(values)) => {
                    for (key, value) in values {
                        let paths = context.entry_paths(key, ty, defs);
                        leaves(
                            value,
                            side,
                            crate::diff_helpers::map_entry_subtype(ty, key, defs),
                            defs,
                            &context.at_paths(&paths),
                            changes,
                        );
                    }
                }
                Value::Concrete(ConcreteValue::List(values)) => {
                    for (index, value) in values.iter().enumerate() {
                        let paths = context.index_paths(index, index);
                        leaves(
                            value,
                            side,
                            crate::diff_helpers::list_element_type(ty, defs),
                            defs,
                            &context.at_paths(&paths),
                            changes,
                        );
                    }
                }
                Value::Concrete(ConcreteValue::StringList(values)) => {
                    for index in 0..values.len() {
                        let paths = context.index_paths(index, index);
                        changes.insert((context.sides[side], paths[side].clone()));
                    }
                }
                _ => {
                    let origin = &context.reference_operands()[side];
                    changes.insert((origin.side, origin.path.clone()));
                }
            }
        }
        if old.differ_eq(&new) {
            return;
        }
        let mut changes = rendered.borrow_mut();
        if let Some(old) = old {
            leaves(old, 0, ty, defs, self, &mut changes);
        }
        if let Some(new) = new {
            leaves(new, 1, ty, defs, self, &mut changes);
        }
    }

    pub(crate) fn with_sides(&self, left: ReferenceSide, right: ReferenceSide) -> Self {
        Self {
            sides: [left, right],
            origins: [
                (left == self.sides[0]).then_some(self.origins[0]).flatten(),
                (right == self.sides[1])
                    .then_some(self.origins[1])
                    .flatten(),
            ],
            ..*self
        }
    }

    pub(crate) fn swapped(&self) -> Self {
        Self {
            sides: [self.sides[1], self.sides[0]],
            origins: [self.origins[1], self.origins[0]],
            reversed_paths: !self.reversed_paths,
            ..*self
        }
    }

    pub(crate) fn at_paths<'p>(&'p self, paths: &'p [String; 2]) -> ComparisonContext<'p, R> {
        ComparisonContext {
            path: &paths[0],
            paths: Some(paths),
            indices: None,
            reversed_paths: false,
            ..*self
        }
    }

    fn operand_paths(&self) -> [&str; 2] {
        let paths = self.paths.map_or([self.path, self.path], |paths| {
            [paths[0].as_str(), paths[1].as_str()]
        });
        if self.reversed_paths {
            [paths[1], paths[0]]
        } else {
            paths
        }
    }

    pub(crate) fn reference_operands(&self) -> [ReferenceOperand; 2] {
        let paths = self.operand_paths();
        std::array::from_fn(|index| {
            self.origins[index]
                .and_then(|origins| {
                    let exact = origins
                        .get(paths[index])
                        .map(|origin| (paths[index].len(), origin));
                    exact
                        .or_else(|| {
                            paths[index]
                                .rmatch_indices(['.', '['])
                                .find_map(|(length, _)| {
                                    origins
                                        .get(&paths[index][..length])
                                        .map(|origin| (length, origin))
                                })
                        })
                        .map(|(length, origin)| ReferenceOperand {
                            side: origin.side,
                            path: format!("{}{}", origin.path, &paths[index][length..]),
                        })
                })
                .unwrap_or_else(|| ReferenceOperand {
                    path: paths[index].into(),
                    side: self.sides[index],
                })
        })
    }

    pub(crate) fn index_paths(&self, left: usize, right: usize) -> [String; 2] {
        let paths = self.operand_paths();
        let left = self.indices.map_or(left, |indices| indices[0][left]);
        let right = self.indices.map_or(right, |indices| indices[1][right]);
        [
            format!("{}[{left}]", paths[0]),
            format!("{}[{right}]", paths[1]),
        ]
    }

    pub(crate) fn remap_indices(&self, left: &[usize], right: &[usize]) -> [Vec<usize>; 2] {
        let remap = |side: usize, indices: &[usize]| {
            indices
                .iter()
                .map(|&index| self.indices.map_or(index, |outer| outer[side][index]))
                .collect()
        };
        [remap(0, left), remap(1, right)]
    }

    pub(crate) fn with_indices<'p>(
        &'p self,
        indices: &'p [Vec<usize>; 2],
    ) -> ComparisonContext<'p, R> {
        ComparisonContext {
            indices: Some(indices),
            ..*self
        }
    }

    pub(crate) fn desired_pair(&self) -> Self {
        Self {
            sides: [ReferenceSide::Desired, self.sides[0]],
            origins: [None, self.origins[0]],
            ..*self
        }
    }

    pub(crate) fn raw_saved_paths(&self) -> [String; 2] {
        [
            self.operand_paths()[0].into(),
            self.reference_operands()[1].path.clone(),
        ]
    }

    pub(crate) fn raw_saved_pair(&self) -> Self {
        Self {
            origins: [self.origins[0], None],
            ..*self
        }
    }

    pub(crate) fn saved_pair(&self) -> Self {
        Self {
            sides: [ReferenceSide::Saved, ReferenceSide::Saved],
            origins: [self.origins[1], None],
            ..*self
        }
    }

    pub(crate) fn right_path(&self) -> &str {
        self.operand_paths()[1]
    }

    pub(crate) fn field_paths(&self, field: &str) -> [String; 2] {
        self.operand_paths().map(|path| {
            if path.is_empty() {
                field.into()
            } else {
                format!("{path}.{field}")
            }
        })
    }

    pub(crate) fn map_key_paths(&self, key: &str) -> [String; 2] {
        self.operand_paths()
            .map(|path| format!("{path}[{}]", crate::parser::display_string_literal(key)))
    }

    pub(crate) fn entry_paths(
        &self,
        key: &str,
        ty: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) -> [String; 2] {
        if crate::diff_helpers::map_entry_is_map(ty, defs) {
            self.map_key_paths(key)
        } else {
            self.field_paths(key)
        }
    }

    pub(crate) fn with_left_origins<'p>(
        &'p self,
        origins: &'p OperandOrigins,
    ) -> ComparisonContext<'p, R> {
        ComparisonContext {
            origins: [Some(origins), self.origins[1]],
            ..*self
        }
    }

    pub(crate) fn left_path(&self) -> &str {
        self.operand_paths()[0]
    }

    fn with_right_origins<'p>(&'p self, origins: &'p OperandOrigins) -> ComparisonContext<'p, R> {
        ComparisonContext {
            origins: [self.origins[0], Some(origins)],
            ..*self
        }
    }

    fn merging<'p>(
        &'p self,
        origins: &'p std::cell::RefCell<OperandOrigins>,
        saved: Option<&'p OperandOrigins>,
    ) -> ComparisonContext<'p, R> {
        ComparisonContext {
            sides: [ReferenceSide::Desired, ReferenceSide::Saved],
            origins: [None, saved],
            merge_origins: Some(origins),
            ..*self
        }
    }

    /// A saved-only subtree is copied here by merge_maps. Record its origin as
    /// part of that copy, so equal can distinguish it from an authored value.
    pub(crate) fn copied_saved(&self) {
        let Some(origins) = self.merge_origins else {
            return;
        };
        let output = self.operand_paths()[0];
        let source = self.reference_operands()[1].clone();
        origins.borrow_mut().insert(output.into(), source);
    }

    pub(crate) fn field_path(&self, field: &str) -> String {
        if self.path.is_empty() {
            field.into()
        } else {
            format!("{}.{field}", self.path)
        }
    }

    pub(crate) fn index_path(&self, index: usize) -> String {
        format!("{}[{index}]", self.path)
    }

    pub(crate) fn map_key_path(&self, key: &str) -> String {
        format!(
            "{}[{}]",
            self.path,
            crate::parser::display_string_literal(key)
        )
    }

    pub(crate) fn entry_path(
        &self,
        key: &str,
        ty: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) -> String {
        if crate::diff_helpers::map_entry_is_map(ty, defs) {
            self.map_key_path(key)
        } else {
            self.field_path(key)
        }
    }

    pub(crate) fn leaf_path(&self, leaf: &LeafPath) -> String {
        let mut path = self.path.to_string();
        for segment in leaf.segments() {
            path = match segment {
                crate::schema::LeafPathSegment::StructField(name) => format!("{path}.{name}"),
                crate::schema::LeafPathSegment::MapKey(key) => {
                    format!(
                        "{path}[{}]",
                        crate::parser::display_string_literal(key.expose_plaintext())
                    )
                }
                crate::schema::LeafPathSegment::ListIndex(index) => format!("{path}[{index}]"),
            };
        }
        path
    }
}

/// Apply the declared DSL spelling transform before comparing strings.
pub(crate) fn canonical_string<'b>(value: &'b str, to_dsl: Option<&DslTransform>) -> Cow<'b, str> {
    to_dsl
        .map(|transform| transform.apply(value))
        .unwrap_or(Cow::Borrowed(value))
}

/// Type-aware semantic comparison of two Values.
///
/// When an `AttributeType` is provided, the comparison uses type information
/// to detect semantically equivalent values that differ textually:
/// - Int/Float coercion: `Int(1)` equals `Float(1.0)` for numeric types
/// - List/Map: recurse with inner element type
/// - Struct: recurse with per-field type information, tolerating extra fields
///   with default values (e.g., `false` for Bool)
/// - Enum: resolve typed enum identifiers and compare API spellings
///   case-insensitively (e.g., `awscc.s3.Bucket.Type.AES256` equals `"AES256"`)
///
/// Without type information, falls back to `Value::semantically_equal()`.
///
/// # Invariant: `Union[String, list(String)]` is canonicalized upstream
///
/// For attributes typed as `Union[String, list(String)]` (the IAM-style
/// `string_or_list_of_strings` shape — see #2481), **both** `a` and
/// `b` reach this function as the canonical `Value::Concrete(ConcreteValue::StringList)` form,
/// never as a mix of `Value::Concrete(ConcreteValue::String)` and `Value::Concrete(ConcreteValue::List([String]))`. The
/// canonicalization happens upstream in
/// `value::canonicalize_resources_with_schemas` (#2511) for the
/// desired side and `value::canonicalize_states_with_schemas` (#2513)
/// for the actual side, both run before the differ. Persisted values that
/// `merge_with_saved` adds to the effective desired side are canonicalized by
/// `provider::RawSavedAttrs::lift` at the raw-to-lifted seam (carina#3740).
///
/// A `StringList` pair compared under any List shape uses that List's `ordered`
/// flag to select positional or multiset comparison and compares each element
/// through the inner type. The `Union[String, list(String)]` List member is the
/// main case (carina-rs/carina-provider-aws#535).
///
/// **Do not add a special-case equality here that treats `"x"` and
/// `["x"]` as equal for this Union type.** Doing so would mask the
/// canonicalization invariant: if a non-canonical value reaches the
/// differ, that is an upstream bug and should fail the comparison so
/// the diff surfaces it. Special-case equality at the comparator
/// hides the divergence and leaves state files recording the
/// non-canonical shape, so plan diffs would keep firing on the next
/// run — exactly the phantom-diff regression that #2481 set out to
/// eliminate.
// `pub(crate)` (not `pub(super)`): the plan detail-row renderer
// (`crate::detail_rows`) reuses this exact function so the rendered
// rows agree with `find_changed_attributes`' own verdict. Reusing it
// — never reimplementing — is the carina#3073 fix; a second equality
// notion is precisely the drift this avoids.
pub(crate) fn type_aware_equal<
    R: ReferenceEquality,
    P: crate::resource::StateValueLeaf,
    Q: crate::resource::StateValueLeaf,
>(
    a: &crate::resource::Value<P>,
    b: &crate::resource::Value<Q>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    context: &ComparisonContext<'_, R>,
) -> bool {
    let a = crate::resource::state_value_snapshot(a);
    let b = crate::resource::state_value_snapshot(b);
    context.validate_secret_operands(&a, &b, attr_type, defs);
    type_aware_equal_on_path(&a, &b, attr_type, defs, &[], context)
}

impl<'a, R: ReferenceEquality> ComparisonContext<'a, R> {
    fn for_effect_decision(&self) -> Self {
        Self {
            values: ComparedValues::StoredAndFinalDesired,
            ..*self
        }
    }
}

/// Only attribute effect decisions enter this role. Structural comparisons
/// used by observation, authoring and recorded display keep their own role.
pub(super) fn planned_values_equal<
    R: ReferenceEquality,
    P: crate::resource::StateValueLeaf,
    Q: crate::resource::StateValueLeaf,
>(
    stored: &crate::resource::Value<P>,
    desired: &crate::resource::Value<Q>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    context: &ComparisonContext<'_, R>,
) -> bool {
    type_aware_equal(
        stored,
        desired,
        attr_type,
        defs,
        &context.for_effect_decision(),
    )
}

fn canonical_planned_values_equal<R: ReferenceEquality>(
    stored: Option<&Value>,
    desired: Option<&Value>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    context: &ComparisonContext<'_, R>,
) -> bool {
    match (stored, desired) {
        (None, None) => true,
        (Some(stored), Some(desired)) => {
            planned_values_equal(stored, desired, attr_type, defs, context)
        }
        _ => false,
    }
}

/// Compare plaintext provider material with the final desired value through planning's
/// canonical projection and typed comparison; two absent projections are equal and one is different.
/// Missing configured attributes, unknown values and comparison failures return false.
pub fn public_final_desired_matches_provider(
    provider: &crate::resource::Value,
    desired: &crate::validation::admission::final_input::FinalDesiredAttributes,
    key: &str,
    schema: Option<&ResourceSchema>,
) -> bool {
    let Some(desired_value) = desired.attributes().get(key).filter(|v| is_known_public(v)) else {
        return false;
    };
    if !is_known_public(provider) {
        return false;
    }
    let canonical = |value: &crate::resource::Value| match schema {
        Some(schema) => crate::resource::CanonicalComparisonAttributes::canonicalize(
            [(key.to_owned(), value.clone())],
            schema,
        ),
        None => crate::resource::CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new::<crate::resource::SnapshotLeaf>(
                [(key.to_owned(), value.to_snapshot())],
            ),
        ),
    };
    let provider = canonical(provider);
    let desired_value = canonical(desired_value);
    let provider = provider.get(key);
    let desired_value = desired_value.get(key);
    let attr_type = schema.and_then(|schema| schema.attributes.get(key).map(|a| &a.attr_type));
    let defs = schema
        .map(|schema| &schema.defs)
        .unwrap_or(empty_defs_for_schema_walks());
    match desired.prepared_comparison() {
        Some((resource, references)) => {
            crate::differ::PlanningComparison::with_references(references, resource, |context| {
                canonical_planned_values_equal(
                    provider,
                    desired_value,
                    attr_type,
                    defs,
                    &context.at_path(key),
                )
            })
            .unwrap_or(false)
        }
        // Only test-utils constructors omit the final preparation evidence.
        None => crate::differ::ObservationComparison::with_observation(|context| {
            canonical_planned_values_equal(
                provider,
                desired_value,
                attr_type,
                defs,
                &context.at_path(key),
            )
        })
        .unwrap_or(false),
    }
}

fn type_aware_equal_on_path<'a, R: ReferenceEquality>(
    a: &Value,
    b: &Value,
    attr_type: Option<&'a AttributeType>,
    defs: &'a BTreeMap<String, AttributeType>,
    visited_refs: &[&'a str],
    context: &ComparisonContext<'_, R>,
) -> bool {
    // Secret comparison: compare the desired secret with the typed hash
    // decoded from state. Desired carries `DeferredValue::Secret(inner)`.
    if let Value::Deferred(DeferredValue::Secret(inner)) = a {
        return context.secret_matches_state(inner, b);
    }
    if let Value::Deferred(DeferredValue::Secret(inner)) = b {
        return context.secret_matches_state(inner, a);
    }

    // Public-desired verification belongs only to a planning effect decision.
    // Operand sides retain this direction through list pairing and saved merges.
    let stored_and_desired = match context.sides {
        [
            ReferenceSide::Current | ReferenceSide::Saved,
            ReferenceSide::Desired,
        ] => Some((a, b)),
        [
            ReferenceSide::Desired,
            ReferenceSide::Current | ReferenceSide::Saved,
        ] => Some((b, a)),
        _ => None,
    };
    if R::PLANNING
        && context.values == ComparedValues::StoredAndFinalDesired
        && let Some((stored, desired)) = stored_and_desired
        && stored.secret_hash().is_some()
        && desired
            .to_value_at("comparison.secret")
            .is_ok_and(|value| is_known_public(&value))
    {
        #[cfg(any(test, feature = "test-utils"))]
        PUBLIC_HASH_VERIFICATIONS.with(|count| count.set(count.get() + 1));
        return match secret_matches_state(desired, stored) {
            Ok(equal) => equal,
            Err(error) => {
                context.errors.retain(error.into());
                false
            }
        };
    }

    // Retain top-level Ref names across non-consuming Union recursion. Each
    // recursive branch receives its own copy, so sibling probes cannot pollute
    // one another.
    let mut current_path = visited_refs.to_vec();
    let resolved_attr_type = attr_type.map(|attr_type| {
        attr_type
            .resolve_refs_with_defs_on_path(defs, &mut current_path)
            .as_attr()
    });
    // Dispatch through `Shape` so the wildcard `_ => …` arm cannot be reached
    // by a Ref-typed attr_type. The resolver above proves this projection is
    // Ref-free without starting another path.
    let shape = resolved_attr_type.map(|attr_type| {
        attr_type
            .shape_ref_free()
            .expect("resolve_refs_with_defs_on_path must peel every top-level Ref")
    });

    match shape {
        None => {
            // Even without type info, use type_aware_maps_equal / type_aware_lists_equal
            // for Maps/Lists so that nested Secret values are compared via their hashes.
            // semantically_equal uses DifferEq which doesn't handle Secret↔hash comparison.
            match (a, b) {
                (
                    Value::Concrete(ConcreteValue::Map(ma)),
                    Value::Concrete(ConcreteValue::Map(mb)),
                ) => type_aware_maps_equal(ma, mb, |_key| None, defs, context),
                (
                    Value::Concrete(ConcreteValue::List(la)),
                    Value::Concrete(ConcreteValue::List(lb)),
                ) => type_aware_lists_equal(la, lb, None, defs, false, context),
                _ => a.semantically_equal(b),
            }
        }
        Some(at) => match (a, b, at) {
            // Int/Float coercion for numeric types
            (
                Value::Concrete(ConcreteValue::Int(i)),
                Value::Concrete(ConcreteValue::Float(f)),
                crate::schema::Shape::Float { .. } | crate::schema::Shape::Int { .. },
            )
            | (
                Value::Concrete(ConcreteValue::Float(f)),
                Value::Concrete(ConcreteValue::Int(i)),
                crate::schema::Shape::Float { .. } | crate::schema::Shape::Int { .. },
            ) => compare_int_float(*i, *f) == Ordering::Equal,

            // Preserve provider/API-to-DSL transform equality.
            (
                Value::Concrete(ConcreteValue::String(sa)),
                Value::Concrete(ConcreteValue::String(sb)),
                crate::schema::Shape::String {
                    identity_layer: crate::schema::StringIdentityParts { to_dsl, .. },
                    ..
                },
            ) => {
                let a = sa.expose_plaintext();
                let b = sb.expose_plaintext();
                canonical_string(a, to_dsl) == canonical_string(b, to_dsl)
            }

            (
                Value::Concrete(ConcreteValue::String(a)),
                Value::Concrete(ConcreteValue::String(b)),
                crate::schema::Shape::Reference {
                    identity,
                    pattern: _,
                    length: _,
                },
            ) => context
                .references
                .equal(&context.reference_operands(), identity, a, b),

            // Lists: ordered or multiset comparison with inner type awareness
            (
                Value::Concrete(ConcreteValue::List(la)),
                Value::Concrete(ConcreteValue::List(lb)),
                crate::schema::Shape::List {
                    element_type: inner,
                    ordered,
                    constraints: _constraints,
                },
            ) => type_aware_lists_equal(la, lb, Some(inner), defs, ordered, context),

            (
                Value::Concrete(ConcreteValue::StringList(la)),
                Value::Concrete(ConcreteValue::StringList(lb)),
                crate::schema::Shape::List {
                    element_type: inner,
                    ordered,
                    constraints: _constraints,
                },
            ) => {
                // A StringList pair can reach any List shape; the
                // `Union[String, list(String)]` List member is the main case.
                // Honor this List's ordering and inner element type.
                let as_values = |items: &[_]| {
                    items
                        .iter()
                        .cloned()
                        .map(ConcreteValue::String)
                        .map(Value::Concrete)
                        .collect::<Vec<_>>()
                };
                let la = as_values(la);
                let lb = as_values(lb);
                type_aware_lists_equal(&la, &lb, Some(inner), defs, ordered, context)
            }

            // Maps: recursive comparison with inner value type
            (
                Value::Concrete(ConcreteValue::Map(ma)),
                Value::Concrete(ConcreteValue::Map(mb)),
                crate::schema::Shape::Map { value: inner, .. },
            ) => type_aware_maps_equal(ma, mb, |_key| Some(inner), defs, context),

            // Struct: per-field type-aware comparison with default-value tolerance
            (
                Value::Concrete(ConcreteValue::Map(ma)),
                Value::Concrete(ConcreteValue::Map(mb)),
                crate::schema::Shape::Struct { .. },
            ) => {
                let attr_type =
                    resolved_attr_type.expect("Some(shape) implies Some(resolved attr_type)");
                let fields = crate::schema::struct_fields_with_defs(attr_type, defs)
                    .expect("Shape::Struct must expose struct fields internally");
                type_aware_struct_equal(ma, mb, fields, defs, context)
            }

            // Union: try each member type; if any says equal, they're equal
            (_, _, crate::schema::Shape::Union) => {
                let attr_type =
                    resolved_attr_type.expect("Some(shape) implies Some(resolved attr_type)");
                let types = crate::schema::union_members_with_defs(attr_type, defs)
                    .expect("Shape::Union must expose union members internally");
                // Also check Int/Float coercion for unions containing numeric types
                match (a, b) {
                    (
                        Value::Concrete(ConcreteValue::Int(i)),
                        Value::Concrete(ConcreteValue::Float(f)),
                    )
                    | (
                        Value::Concrete(ConcreteValue::Float(f)),
                        Value::Concrete(ConcreteValue::Int(i)),
                    ) if types.any_on_path(&mut current_path, |member, _| {
                        matches!(
                            &member.as_attr().kind,
                            crate::schema::AttrTypeKind::Float { .. }
                                | crate::schema::AttrTypeKind::Int { .. }
                        )
                    }) =>
                    {
                        compare_int_float(*i, *f) == Ordering::Equal
                    }
                    _ => types.any_on_path(&mut current_path, |member, member_path| {
                        type_aware_equal_on_path(
                            a,
                            b,
                            Some(member.as_attr()),
                            defs,
                            member_path,
                            context,
                        )
                    }),
                }
            }

            // Enum: resolve namespaced text only for typed EnumIdentifier
            // values, then compare. Phase 5 of carina#2986: accept the cross-shape
            // `String × EnumIdentifier` pair so the differ is stable
            // across "state file stores plain string, desired-side parsed
            // as identifier short form" — the steady-state shape for any
            // enum-typed attribute whose value flowed through a provider
            // `read`. Comparison is text-based and case-insensitive on
            // the enum value, matching the existing String × String arm.
            (
                a,
                b,
                crate::schema::Shape::Enum {
                    values,
                    dsl_aliases,
                    to_dsl,
                    ..
                },
            ) if matches!(
                a,
                Value::Concrete(
                    ConcreteValue::String(_)
                        | ConcreteValue::EnumIdentifier(_)
                        | ConcreteValue::CanonicalEnum(_)
                )
            ) && matches!(
                b,
                Value::Concrete(
                    ConcreteValue::String(_)
                        | ConcreteValue::EnumIdentifier(_)
                        | ConcreteValue::CanonicalEnum(_)
                )
            ) =>
            {
                if let (
                    Value::Concrete(ConcreteValue::CanonicalEnum(left)),
                    Value::Concrete(ConcreteValue::CanonicalEnum(right)),
                ) = (a, b)
                    && left == right
                {
                    return true;
                }
                // `CanonicalEnumValue` equality remains identity-strict:
                // `aws.Region.ap-northeast-1` and
                // `awscc.Region.ap-northeast-1` are different typed values.
                // Diffing answers a narrower question: would applying change
                // provider API text? If strict equality fails, fall through to
                // the canonical text comparison below so cross-provider export
                // flows do not produce phantom updates.
                // Provider-read/state paths may still surface API values as
                // String. Treat that text literally; only typed enum variants
                // may strip a namespace or apply a DSL alias.
                let valid_values: Vec<&str> =
                    values.into_iter().flatten().map(String::as_str).collect();
                let dsl_map = crate::schema::DslMap::new(dsl_aliases, to_dsl);
                let canonical = |value: &Value| -> Option<String> {
                    match value {
                        Value::Concrete(ConcreteValue::String(s)) => {
                            Some(s.expose_plaintext().to_owned())
                        }
                        Value::Concrete(ConcreteValue::EnumIdentifier(raw)) => {
                            Some(raw.canonical_api_spelling(&valid_values, &dsl_map))
                        }
                        Value::Concrete(ConcreteValue::CanonicalEnum(canonical)) => {
                            Some(canonical.api_value().to_string())
                        }
                        _ => None,
                    }
                };
                let (Some(left), Some(right)) = (canonical(a), canonical(b)) else {
                    return a.semantically_equal(b);
                };
                crate::resource::enum_values_equal(&left, &right)
            }

            // `Shape` has no `Ref` variant by construction (see
            // `crate::schema::Shape`'s type-level docs), so the
            // carina#3340 / carina#3349 invariant — "every walk-site
            // peels Ref before matching" — is enforced by the type
            // system rather than by a hand-written `Ref(_) =>
            // unreachable!()` arm.

            // All other cases: fall back to semantic equality
            _ => a.semantically_equal(b),
        },
    }
}

/// List comparison with type-aware element comparison.
/// When `ordered` is true, elements are compared positionally (sequential).
/// When `ordered` is false, elements are compared as multisets (order-insensitive).
fn type_aware_lists_equal<R: ReferenceEquality>(
    a: &[Value],
    b: &[Value],
    inner: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    ordered: bool,
    context: &ComparisonContext<'_, R>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if ordered {
        // Sequential comparison: element order matters
        a.iter().enumerate().zip(b.iter()).all(|((index, va), vb)| {
            type_aware_equal(
                va,
                vb,
                inner,
                defs,
                &context.at_paths(&context.index_paths(index, index)),
            )
        })
    } else {
        // Multiset comparison: order-insensitive
        let (matched_a, mut matched) = crate::resource::match_equal_concrete_items(a, b);
        for (i, item_a) in a.iter().enumerate() {
            if matched_a[i].is_some() {
                continue;
            }
            let mut found = false;
            for (j, item_b) in b.iter().enumerate() {
                if !matched[j]
                    && type_aware_equal(
                        item_a,
                        item_b,
                        inner,
                        defs,
                        &context.at_paths(&context.index_paths(i, j)),
                    )
                {
                    matched[j] = true;
                    found = true;
                    break;
                }
            }
            if !found {
                return false;
            }
        }
        true
    }
}

/// Map comparison with per-key type lookup.
fn type_aware_maps_equal<'a, F, R: ReferenceEquality>(
    a: &IndexMap<String, Value>,
    b: &IndexMap<String, Value>,
    get_type: F,
    defs: &BTreeMap<String, AttributeType>,
    context: &ComparisonContext<'_, R>,
) -> bool
where
    F: Fn(&str) -> Option<&'a AttributeType>,
{
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, va)| {
        b.get(k)
            .map(|vb| {
                type_aware_equal(
                    va,
                    vb,
                    get_type(k),
                    defs,
                    &context.at_paths(&context.map_key_paths(k)),
                )
            })
            .unwrap_or(false)
    })
}

/// Struct comparison that tolerates extra fields with default values.
///
/// When comparing structs, one map may have extra keys that the other doesn't.
/// If the extra key's value is the "zero/default" for its type (e.g., `false`
/// for Bool, `0` for Int), the extra field is ignored. This prevents false diffs
/// when AWS returns default values for fields the user didn't specify.
fn type_aware_struct_equal<R: ReferenceEquality>(
    a: &IndexMap<String, Value>,
    b: &IndexMap<String, Value>,
    fields: &[crate::schema::CompiledStructField],
    defs: &BTreeMap<String, AttributeType>,
    context: &ComparisonContext<'_, R>,
) -> bool {
    let field_types: HashMap<&str, &AttributeType> = fields
        .iter()
        .map(|f| (f.name.as_str(), &f.field_type))
        .collect();

    // Check all keys present in both maps are equal
    for (k, va) in a {
        match b.get(k) {
            Some(vb) => {
                if !type_aware_equal(
                    va,
                    vb,
                    field_types.get(k.as_str()).copied(),
                    defs,
                    &context.at_paths(&context.field_paths(k)),
                ) {
                    return false;
                }
            }
            None => {
                // Key only in `a` — must be a type default to be tolerated
                let ft = field_types.get(k.as_str()).copied();
                if !is_type_default(va, ft, defs) {
                    return false;
                }
            }
        }
    }

    // Check keys only in `b`
    for (k, vb) in b {
        if a.contains_key(k) {
            continue; // Already checked above
        }
        let ft = field_types.get(k.as_str()).copied();
        if !is_type_default(vb, ft, defs) {
            return false;
        }
    }

    true
}

/// Check if a value is the "zero/default" for its type.
///
/// - Bool: `false`
/// - Int: `0`
/// - Float: `0.0`
/// - String / Enum: `""`
/// - List: empty list
/// - Map: empty map
fn is_type_default(
    value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
) -> bool {
    // Dispatch through `Shape` so the wildcard arm cannot be reached
    // by a `Ref`-typed `attr_type` (carina#3340 / carina#3349). The
    // `Shape` enum has no `Ref` variant by construction, so the type
    // system rather than convention enforces that every default-value
    // classification has seen its target shape.
    let shape = attr_type.map(|attr_type| attr_type.shape_with_defs(defs));
    match (value, shape) {
        (Value::Concrete(ConcreteValue::Bool(false)), Some(crate::schema::Shape::Bool) | None) => {
            true
        }
        (Value::Concrete(ConcreteValue::Int(0)), Some(crate::schema::Shape::Int { .. })) => true,
        (Value::Concrete(ConcreteValue::Float(f)), Some(crate::schema::Shape::Float { .. }))
            if f.get() == 0.0 =>
        {
            true
        }
        (Value::Concrete(ConcreteValue::Duration(d)), Some(crate::schema::Shape::Duration))
            if d.is_zero() =>
        {
            true
        }
        (Value::Concrete(ConcreteValue::String(s)), Some(crate::schema::Shape::String { .. }))
            if s.expose_plaintext().is_empty() =>
        {
            true
        }
        (Value::Concrete(ConcreteValue::String(s)), Some(crate::schema::Shape::Enum { .. }))
            if s.expose_plaintext().is_empty() =>
        {
            true
        }
        (
            Value::Concrete(ConcreteValue::EnumIdentifier(s)),
            Some(crate::schema::Shape::Enum { .. }),
        ) if s.as_str().is_empty() => true,
        (Value::Concrete(ConcreteValue::List(l)), Some(crate::schema::Shape::List { .. }))
            if l.is_empty() =>
        {
            true
        }
        (Value::Concrete(ConcreteValue::Map(m)), Some(crate::schema::Shape::Map { .. }))
            if m.is_empty() =>
        {
            true
        }
        _ => false,
    }
}

/// Check if a secret's inner value matches a state value.
///
/// Two cases are handled:
/// 1. **Typed persisted hash** (from state file, `--refresh=false`): the state
///    decoder has already lifted the structural `$secret` tag to
///    `RedactedSecret`. We hash the inner value and compare hashes.
/// 2. **Plain-text string** (from provider read, `--refresh=true`): the state
///    value is the raw secret. We compare the inner value directly. This is the
///    fix for issue #1249 where secrets nested in Maps (e.g., tags) caused false
///    diffs because the provider returns plain-text values on read.
///
fn secret_matches_state(inner: &Value, state_value: &Value) -> Result<bool, SerializationError> {
    if state_value.secret_hash().is_some() {
        return state_value.verify_secret(&inner.to_value_at("comparison.secret")?);
    }

    // Case 2: State has plain-text value (from provider read / --refresh=true).
    // Compare the inner secret value directly against the raw state string.
    Ok(match (inner, state_value) {
        (
            Value::Concrete(ConcreteValue::String(inner_str)),
            Value::Concrete(ConcreteValue::String(state_str)),
        ) => inner_str == state_str,
        _ => false,
    })
}

#[derive(Clone, Copy)]
pub(crate) struct TypedAttr<'a> {
    pub(crate) attr_type: &'a AttributeType,
    pub(crate) defs: &'a BTreeMap<String, AttributeType>,
}

#[derive(Clone, Copy)]
pub(crate) struct SavedAttr<'a> {
    pub(crate) views: SavedValueViews<'a>,
    pub(crate) authoring: &'a ExplicitFieldsViewNode,
    pub(crate) origins: Option<&'a OperandOrigins>,
}

pub(crate) struct AttrComparison<'a> {
    pub(crate) from: Option<&'a Value>,
    pub(crate) to: &'a Value,
    pub(crate) saved: Option<SavedAttr<'a>>,
    pub(crate) type_info: Option<TypedAttr<'a>>,
}

/// Authority for the unobservable leaf half of a key comparison.
///
/// Planning compares desired leaves with the saved accepted-request record.
/// Apply-time augmentation and Update display already have a plan verdict, so
/// they must state that verdict explicitly instead of treating an absent
/// record as a request for reconciliation.
#[derive(Clone, Copy)]
pub(crate) enum LeafProvenance<'a> {
    Recorded(Option<&'a [(LeafPath, PersistedValue)]>),
    DecidedByPlan { key_changed: bool },
}

fn contains_pending_reread(value: &Value) -> bool {
    match value {
        Value::Deferred(DeferredValue::ProviderFunction(_)) => false,

        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(_))) => true,
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(_))) => false,
        Value::Concrete(ConcreteValue::List(items)) => items.iter().any(contains_pending_reread),
        Value::Concrete(ConcreteValue::Map(map)) => map.values().any(contains_pending_reread),
        Value::Deferred(DeferredValue::Interpolation(parts)) => parts.iter().any(|part| {
            matches!(
                part,
                InterpolationPart::Expr(value) if contains_pending_reread(value)
            )
        }),
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => args
            .iter()
            .any(|argument| contains_pending_reread(argument.walker_value())),
        Value::Deferred(DeferredValue::Access(access)) => contains_pending_reread(access.base()),
        Value::Deferred(DeferredValue::Secret(inner)) => {
            let content = inner.value();
            content.visit(contains_pending_reread)
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            contains_pending_reread(value) || contains_pending_reread(default)
        }
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            deferred.values().into_iter().any(contains_pending_reread)
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            contains_pending_reread(expression.lhs()) || contains_pending_reread(expression.rhs())
        }
        Value::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_),
        )
        | Value::Deferred(DeferredValue::ResourceRef { .. } | DeferredValue::BindingRef { .. }) => {
            false
        }
        Value::Deferred(DeferredValue::Placeholder(_)) => false,
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

/// Return whether a single attribute's values differ semantically.
pub(crate) fn should_patch_attr<R: ReferenceEquality>(
    cmp: AttrComparison<'_>,
    context: &ComparisonContext<'_, R>,
) -> bool {
    // A post-apply read failure can leave a generated desired value unknown.
    // There is no concrete target value to send, so it cannot form a patch
    // (and, in particular, cannot force replacement for a create-only name).
    // Keep an unknown on the current side comparable in the normal way: once
    // the desired value is concrete, the existing partial-read contract is to
    // surface an Update that retries the missing attribute.
    if contains_pending_reread(cmp.to) {
        return false;
    }
    let Some(from_value) = cmp.from else {
        return true;
    };
    let (attr_type, defs) = cmp
        .type_info
        .map(|info| (Some(info.attr_type), info.defs))
        .unwrap_or((None, empty_defs_for_schema_walks()));

    // Validate the operands before saved-list merging can choose an echoed
    // ordinary string in place of a sensitive desired spelling.
    context.validate_secret_operands(from_value, cmp.to, attr_type, defs);

    if from_value.differ_eq(cmp.to) {
        // A raw no-change needs no saved merge, but still crosses typed
        // equality so sensitive Reference strings are rejected.
        return !type_aware_equal(from_value, cmp.to, attr_type, defs, context);
    }
    match cmp.saved {
        Some(saved) => {
            let origins = std::cell::RefCell::new(OperandOrigins::new());
            let effective_to = merge_with_saved(
                cmp.to,
                saved.views,
                saved.authoring,
                attr_type,
                defs,
                &context.merging(&origins, saved.origins),
            );
            !type_aware_equal(
                from_value,
                &effective_to,
                attr_type,
                defs,
                &context.with_right_origins(&origins.into_inner()),
            )
        }
        None => !type_aware_equal(from_value, cmp.to, attr_type, defs, context),
    }
}

/// Return whether a key is eligible for a provider patch and semantically changed.
pub(crate) fn key_should_enter_patch<R: ReferenceEquality>(
    key: &str,
    schema: Option<&ResourceSchema>,
    leaf_provenance: LeafProvenance<'_>,
    cmp: AttrComparison<'_>,
    context: &ComparisonContext<'_, R>,
) -> bool {
    key_should_enter_patch_with_ignores(
        key,
        schema,
        leaf_provenance,
        cmp,
        &ResolvedIgnoreChanges::default(),
        context,
    )
}

pub(crate) fn key_should_enter_patch_with_ignores<R: ReferenceEquality>(
    key: &str,
    schema: Option<&ResourceSchema>,
    leaf_provenance: LeafProvenance<'_>,
    cmp: AttrComparison<'_>,
    ignore_changes: &ResolvedIgnoreChanges,
    context: &ComparisonContext<'_, R>,
) -> bool {
    if ignore_changes.ignores_whole_attribute(key) {
        return false;
    }
    // CloudControl reads omit write-only values. Ignore that absence only when
    // the key cannot be updated: otherwise the value must enter an Update and
    // exact accepted-request provenance can make subsequent plans converge.
    if schema
        .and_then(|s| s.attributes.get(key))
        .is_some_and(|attr| attr.write_only && attr.create_only && cmp.from.is_none())
    {
        return false;
    }
    let from_saved = cmp.from.is_none()
        && schema
            .and_then(|schema| schema.attributes.get(key))
            .is_some_and(|attribute| attribute.write_only);
    let context = if from_saved {
        context.with_sides(ReferenceSide::Saved, ReferenceSide::Desired)
    } else {
        *context
    };
    let context = &context;
    let cmp = if cmp.from.is_none()
        && schema
            .and_then(|schema| schema.attributes.get(key))
            .is_some_and(|attribute| attribute.write_only)
    {
        AttrComparison {
            from: cmp.saved.map(|saved| saved.views.projected()),
            ..cmp
        }
    } else {
        cmp
    };
    if let Some(schema) = schema
        && schema.write_only_bearing(key)
    {
        return nested_write_only_should_enter_patch(
            key,
            schema,
            leaf_provenance,
            cmp,
            ignore_changes,
            &context.at_path(key),
        );
    }
    should_patch_attr(cmp, &context.at_path(key))
}

fn nested_write_only_should_enter_patch<R: ReferenceEquality>(
    key: &str,
    schema: &ResourceSchema,
    leaf_provenance: LeafProvenance<'_>,
    cmp: AttrComparison<'_>,
    ignore_changes: &ResolvedIgnoreChanges,
    context: &ComparisonContext<'_, R>,
) -> bool {
    if contains_pending_reread(cmp.to) {
        return false;
    }
    let attr_type = &schema.attributes[key].attr_type;

    let origins = std::cell::RefCell::new(OperandOrigins::new());
    let effective_to = cmp.saved.map_or_else(
        || Cow::Borrowed(cmp.to),
        |saved| {
            Cow::Owned(merge_with_saved(
                cmp.to,
                saved.views,
                saved.authoring,
                Some(attr_type),
                &schema.defs,
                &context.merging(&origins, saved.origins),
            ))
        },
    );
    let observable_equal = write_only_observable_equal(
        schema,
        key,
        cmp.from,
        effective_to.as_ref(),
        attr_type,
        &context.with_right_origins(&origins.into_inner()),
    );

    let desired_leaves = schema
        .write_only_leaf_projection(key, cmp.to)
        .into_iter()
        .filter(|(path, _, _)| !ignore_changes.ignores_leaf(key, path))
        .collect::<Vec<_>>();
    let leaf_equal = match leaf_provenance {
        LeafProvenance::Recorded(saved_leaves) => {
            if schema
                .attributes
                .get(key)
                .is_some_and(|attribute| attribute.create_only)
                && saved_leaves.is_none()
            {
                return !observable_equal;
            }
            saved_leaves.map_or(desired_leaves.is_empty(), |saved_leaves| {
                let saved_leaves = saved_leaves
                    .iter()
                    .filter(|(path, _)| !ignore_changes.ignores_leaf(key, path))
                    .collect::<Vec<_>>();
                saved_leaves.len() == desired_leaves.len()
                    && desired_leaves.iter().zip(saved_leaves).all(
                        |((path, desired, field_type), (saved_path, saved))| {
                            saved_path == path
                                && saved.decode().is_some_and(|saved| {
                                    type_aware_equal(
                                        desired,
                                        &saved,
                                        Some(field_type),
                                        &schema.defs,
                                        &context.at_path(&context.leaf_path(path)).with_sides(
                                            ReferenceSide::Desired,
                                            ReferenceSide::Saved,
                                        ),
                                    )
                                })
                        },
                    )
            })
        }
        LeafProvenance::DecidedByPlan { key_changed } => !key_changed,
    };

    !(observable_equal && leaf_equal)
}

fn has_observable_content(value: &Value) -> bool {
    match value {
        Value::Concrete(ConcreteValue::Map(entries)) => {
            entries.values().any(has_observable_content)
        }
        Value::Concrete(ConcreteValue::List(items)) => items.iter().any(has_observable_content),
        Value::Concrete(ConcreteValue::StringList(items)) => !items.is_empty(),
        Value::Deferred(DeferredValue::Secret(inner)) => {
            let content = inner.value();
            content.visit(has_observable_content)
        }
        Value::Deferred(DeferredValue::ModuleIf(_)) => true,
        Value::Concrete(ConcreteValue::String(_))
        | Value::Concrete(ConcreteValue::EnumIdentifier(_))
        | Value::Concrete(ConcreteValue::CanonicalEnum(_))
        | Value::Concrete(ConcreteValue::Int(_))
        | Value::Concrete(ConcreteValue::Float(_))
        | Value::Concrete(ConcreteValue::Bool(_))
        | Value::Concrete(ConcreteValue::Duration(_))
        | Value::Deferred(DeferredValue::ResourceRef { .. })
        | Value::Deferred(DeferredValue::BindingRef { .. })
        | Value::Deferred(DeferredValue::Coalesce { .. })
        | Value::Deferred(DeferredValue::IntegerArithmetic(_))
        | Value::Deferred(DeferredValue::Interpolation(_))
        | Value::Deferred(DeferredValue::FunctionCall { .. })
        | Value::Deferred(DeferredValue::ResolvedFunctionCall { .. })
        | Value::Deferred(DeferredValue::Access(_))
        | Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_))
        | Value::Deferred(DeferredValue::Unavailable { .. }) => true,
        Value::Deferred(DeferredValue::Placeholder(_)) => true,
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

/// Compare observable projections for `key_should_enter_patch`'s nested
/// write-only branch.
///
/// A provider may omit the whole attribute when stripping its write-only
/// leaves produces no observable content.
fn write_only_observable_equal<R: ReferenceEquality>(
    schema: &ResourceSchema,
    key: &str,
    from: Option<&Value>,
    to: &Value,
    attr_type: &AttributeType,
    context: &ComparisonContext<'_, R>,
) -> bool {
    let observable_to = schema.strip_write_only_leaves(key, to);
    let Some(from) = from else {
        return !has_observable_content(&observable_to);
    };
    let observable_from = schema.strip_write_only_leaves(key, from);
    type_aware_equal(
        &observable_from,
        &observable_to,
        Some(attr_type),
        &schema.defs,
        context,
    )
}

/// Build a comparison-only view that grafts `Secret` wrappers from source.
///
/// Apply-time resolution unwraps secrets before provider calls. Re-wrapping the
/// comparison view lets the same hash semantics as plan-time diffing run without
/// changing the normalized value sent to the provider patch.
///
/// Matching `(Map, Map)` and equal-length `(List, List)` shapes are walked
/// recursively. Resolved-only map keys are retained as resolved values; source-only
/// keys are ignored unless they contain a secret that cannot be grafted. If a
/// source secret sits behind a divergent shape, there is no unambiguous resolved
/// position to graft it into, so callers get `None` and must fail closed by not
/// patching that key. Callers on normalization paths that change container shape
/// must not assume secret hash comparison remains available.
pub(crate) fn secret_grafted_comparison_view<'a>(
    resolved: &'a Value,
    source: Option<&'a Value>,
) -> Option<Cow<'a, Value>> {
    let Some(source) = source else {
        return Some(Cow::Borrowed(resolved));
    };
    if !contains_secret(source) {
        return Some(Cow::Borrowed(resolved));
    }
    let view = match (resolved, source) {
        (_, Value::Deferred(DeferredValue::Secret(_))) => Cow::Borrowed(source),
        (
            Value::Concrete(ConcreteValue::Map(resolved)),
            Value::Concrete(ConcreteValue::Map(source)),
        ) => {
            let mut out = resolved.clone();
            for (key, resolved_value) in resolved {
                if let Some(source_value) = source.get(key) {
                    out.insert(
                        key.clone(),
                        secret_grafted_comparison_view(resolved_value, Some(source_value))?
                            .into_owned(),
                    );
                }
            }
            if source.iter().any(|(key, source_value)| {
                !resolved.contains_key(key) && contains_secret(source_value)
            }) {
                return None;
            }
            Cow::Owned(Value::Concrete(ConcreteValue::Map(out)))
        }
        (
            Value::Concrete(ConcreteValue::List(resolved)),
            Value::Concrete(ConcreteValue::List(source)),
        ) if resolved.len() == source.len() => Cow::Owned(Value::Concrete(ConcreteValue::List(
            resolved
                .iter()
                .zip(source)
                .map(|(resolved_value, source_value)| {
                    secret_grafted_comparison_view(resolved_value, Some(source_value))
                        .map(Cow::into_owned)
                })
                .collect::<Option<Vec<_>>>()?,
        ))),
        _ => return None,
    };
    Some(view)
}

/// Find changed attributes between desired and current state.
/// If `saved` is provided, each desired value is merged with the saved value
/// before comparison, filling in unmanaged nested fields.
/// The row's looked-up authoring record projects the actual-state side before
/// comparison so server-side defaults the user never wrote do not surface as
/// diffs (refs awscc#206). With no record, values remain unprojected. `saved`
/// values anchor per-element list authoring when available; otherwise lists
/// use the legacy union projection. Top-level keys absent from
/// the record and current desired authoring are excluded. Stored
/// list values also anchor the per-element records used to remove uniquely
/// paired server-added list elements (refs carina-provider-awscc#511).
/// The record's top-level keys also detect attributes the user previously
/// wrote but no longer mentions.
/// If `schema` is provided, type-aware comparison is used for each attribute.
pub(super) struct AttributeChanges<'a> {
    pub changed: Vec<String>,
    pub ignored_readable_differences: usize,
    pub authored_views: AuthoredAttributeViews<'a>,
}

pub(super) struct AttributeValueViews<'a> {
    masked: &'a MaskedComparisonAttributes,
    desired: &'a CanonicalComparisonAttributes,
    current: &'a CanonicalComparisonAttributes,
    nested_write_only: &'a NestedWriteOnlyRecord,
}

pub(super) struct AuthoredAttributeViews<'a> {
    masked: &'a MaskedComparisonAttributes,
    current: CanonicalComparisonAttributes,
    saved: Option<CanonicalComparisonAttributes>,
    pub(super) current_origins: OperandOrigins,
    saved_origins: OperandOrigins,
    removal_evidence: AuthoredRemovalEvidence,
    previously_authored_top_level_attributes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthoredRemovalEvidence {
    Recorded,
    Unrecorded,
}

impl AuthoredAttributeViews<'_> {
    pub(super) fn current(&self) -> &CanonicalComparisonAttributes {
        &self.current
    }

    pub(super) fn removal_evidence(&self) -> AuthoredRemovalEvidence {
        self.removal_evidence
    }

    pub(super) fn desired(&self) -> &CanonicalComparisonAttributes {
        self.masked.desired()
    }

    pub(super) fn was_previously_authored(&self, attribute: &str) -> bool {
        self.previously_authored_top_level_attributes
            .iter()
            .any(|previous| previous == attribute)
    }
}

/// Apply the persisted authoring tree to current and saved values.
///
/// Ordinary diffing, replacement cascades and apply-time widening share this
/// removal evidence, including nested create-only detection. Recorded field
/// trees hide provider-only values but retain previously authored values that
/// desired omits. Without a record, both views remain unprojected.
pub(super) fn project_authored_attribute_views<'a, R: ReferenceEquality>(
    masked: &'a MaskedComparisonAttributes,
    prior_authoring: &PriorAuthoring<'_>,
    schema: Option<&ResourceSchema>,
    context: &ComparisonContext<'_, R>,
) -> AuthoredAttributeViews<'a> {
    let current = masked.current();
    let saved = masked.saved();
    let prev_explicit = prior_authoring.view();
    let (removal_evidence, previously_authored_top_level_attributes) =
        match prev_explicit.map(|view| &view.node) {
            Some(ExplicitFieldsViewNode::Struct { children }) => (
                AuthoredRemovalEvidence::Recorded,
                children.keys().cloned().collect(),
            ),
            Some(
                ExplicitFieldsViewNode::Leaf
                | ExplicitFieldsViewNode::List { .. }
                | ExplicitFieldsViewNode::ListElements { .. }
                | ExplicitFieldsViewNode::WholeList { .. }
                | ExplicitFieldsViewNode::Unrecorded,
            )
            | None => (AuthoredRemovalEvidence::Unrecorded, Vec::new()),
        };
    let projection = prev_explicit
        .map(|explicit| ExplicitProjection::for_desired(masked, explicit, schema, context));
    let (current, current_origins) = projection.as_ref().map_or_else(
        || (current.clone(), OperandOrigins::new()),
        |projection| projection.current().into_comparison_parts(),
    );
    let (saved, saved_origins) = projection
        .as_ref()
        .and_then(|projection| projection.saved())
        .map(|saved| {
            let (attributes, origins) = saved.into_comparison_parts();
            (Some(attributes), origins)
        })
        .unwrap_or_else(|| (saved.cloned(), OperandOrigins::new()));
    AuthoredAttributeViews {
        masked,
        current,
        saved,
        current_origins,
        saved_origins,
        removal_evidence,
        previously_authored_top_level_attributes,
    }
}

impl<'a> AttributeValueViews<'a> {
    pub(super) fn new(
        masked: &'a MaskedComparisonAttributes,
        desired: &'a CanonicalComparisonAttributes,
        current: &'a CanonicalComparisonAttributes,
        nested_write_only: &'a NestedWriteOnlyRecord,
    ) -> Self {
        Self {
            masked,
            desired,
            current,
            nested_write_only,
        }
    }
}

pub(super) fn find_changed_attributes_with_ignores<'a>(
    values: AttributeValueViews<'a>,
    prior_authoring: &PriorAuthoring<'_>,
    schema: Option<&ResourceSchema>,
    ignore_changes: &ResolvedIgnoreChanges,
    context: &PlanningComparison<'_>,
    observations: &ObservationComparison<'_>,
) -> AttributeChanges<'a> {
    let AttributeValueViews {
        masked,
        desired,
        current,
        nested_write_only,
    } = values;
    let mut changed = Vec::new();

    // Pull the cyclic-struct definition map (`Ref` targets) from the
    // resource schema if available, otherwise an empty map. Walk-sites
    // resolve `Ref` against this map (carina#3340).
    let defs: &BTreeMap<String, AttributeType> = schema
        .map(|s| &s.defs)
        .unwrap_or(empty_defs_for_schema_walks());

    // Project `current` through `prev_explicit` so server-side defaults
    // the user never authored disappear before any comparison runs.
    // The projection is idempotent and shape-preserving for keys the
    // user did author. Saved values anchor per-element list records when they
    // are available. Without an anchor, projection retains every list item
    // and applies the legacy union restriction to each one.
    //
    // `saved` undergoes the same projection so the saved-merge fallback
    // doesn't smuggle server-only fields back into `effective_desired`
    // (refs awscc#206).
    let raw_saved = masked.saved();
    let projected = project_authored_attribute_views(masked, prior_authoring, schema, context);
    let prev_explicit = prior_authoring.view();
    let context = context.with_left_origins(&projected.current_origins);
    let context = &context;
    let projected_current = &projected.current;
    let projected_saved = projected.saved.as_ref();

    let mut differing_ignored_paths = std::collections::HashSet::new();
    for path in ignore_changes.iter().filter(|path| !path.is_write_only()) {
        let Some(desired_value) = desired.get(path.attribute()) else {
            continue;
        };
        let desired_leaf = value_at_leaf(desired_value, path.leaf());
        let current_leaf = current
            .get(path.attribute())
            .and_then(|value| value_at_leaf(value, path.leaf()));
        let equal = match (desired_leaf, current_leaf) {
            (Some(desired), Some(current)) => {
                let attr_type = path
                    .leaf()
                    .segments()
                    .is_empty()
                    .then(|| {
                        schema?
                            .attributes
                            .get(path.attribute())
                            .map(|attr| &attr.attr_type)
                    })
                    .flatten();
                // Ignored-change counts describe raw observations; they do
                // not decide a provider effect and must not trigger resolution.
                type_aware_equal(current, desired, attr_type, defs, observations)
            }
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        };
        if !equal {
            differing_ignored_paths.insert(path.authored());
        }
    }

    let effect_decision = context.for_effect_decision();
    for (key, desired_value) in masked.desired() {
        if ignore_changes.ignores_whole_attribute(key) {
            continue;
        }
        let type_info = schema.and_then(|s| {
            s.attributes.get(key).map(|attr| TypedAttr {
                attr_type: &attr.attr_type,
                defs,
            })
        });
        // A previously unmanaged attribute is normally absent from the
        // projected current view. If its persisted value is an opaque secret
        // digest and the user now authors a secret at that key, the digest is
        // nevertheless authoritative comparison material: it cannot smuggle
        // a provider default into desired state, and verification proves
        // whether the newly-authored plaintext is the value already stored.
        let current_value = projected_current.get(key).or_else(|| {
            if !desired.get(key).is_some_and(contains_secret) {
                return None;
            }
            raw_saved?
                .get(key)
                .filter(|value| crate::value::contains_redacted_secret(value))
        });

        let comparison = AttrComparison {
            from: current_value,
            to: desired_value,
            saved: projected_saved.and_then(|projected_saved| {
                projected_saved.get(key).map(|projected_value| SavedAttr {
                    views: raw_saved
                        .and_then(|raw_saved| raw_saved.get(key))
                        .map(|raw_value| SavedValueViews::new(projected_value, raw_value))
                        .unwrap_or_else(|| SavedValueViews::same(projected_value)),
                    origins: Some(&projected.saved_origins),
                    authoring: match prev_explicit.map(|view| &view.node) {
                        Some(ExplicitFieldsViewNode::Struct { children }) => children
                            .get(key)
                            .unwrap_or(&ExplicitFieldsViewNode::Unrecorded),
                        Some(authoring @ ExplicitFieldsViewNode::Unrecorded) => authoring,
                        Some(
                            ExplicitFieldsViewNode::Leaf
                            | ExplicitFieldsViewNode::List { .. }
                            | ExplicitFieldsViewNode::ListElements { .. }
                            | ExplicitFieldsViewNode::WholeList { .. },
                        )
                        | None => &ExplicitFieldsViewNode::Unrecorded,
                    },
                })
            }),
            type_info,
        };
        let should_patch = key_should_enter_patch_with_ignores(
            key,
            schema,
            LeafProvenance::Recorded(nested_write_only.get(key)),
            comparison,
            ignore_changes,
            &effect_decision,
        );
        if should_patch {
            changed.push(key.clone());
        }
    }

    // Detect attributes removed from desired but still present in current.
    // Only flag attributes that were previously in the user's desired
    // state (top-level children of `prev_explicit`'s root `Struct`).
    // This prevents false removals for computed/provider-returned
    // attributes the user never specified. With `Unrecorded` (no
    // authoring record) there is nothing to compare against, so
    // attribute removal is not detected for those rows. A later desired-backed
    // state write can seed the record from desired keys (never provider keys),
    // after which removals of those recorded keys are detectable.
    // When a schema is available, keys it no longer declares are stale state,
    // not removals. Without a schema, retain the existing removal inventory.
    for key in &projected.previously_authored_top_level_attributes {
        if masked.desired().contains_key(key)
            || schema.is_some_and(|schema| !schema.attributes.contains_key(key))
        {
            continue;
        }
        if projected_current.contains_key(key) {
            changed.push(key.clone());
        }
    }

    AttributeChanges {
        changed,
        ignored_readable_differences: differing_ignored_paths.len(),
        authored_views: projected,
    }
}

/// Apply cannot widen an Update into a replacement after planning.
#[derive(Debug, thiserror::Error)]
#[error("Create-only attributes changed after planning ({}) for {resource}; create a new plan before applying", .attributes.join(", "))]
pub(crate) struct ApplyTimeCreateOnlyChange {
    pub(crate) resource: Box<crate::resource::ResourceId>,
    pub(crate) attributes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ApplyTimeComparisonError {
    #[error(transparent)]
    Secret(SerializationError),
    #[error(transparent)]
    Reference(#[from] Box<crate::references::ReferencePlanError>),
    #[error("Create-only augmentation failed")] // error-chain: caller-renders-sources
    CreateOnly(#[from] ApplyTimeCreateOnlyChange),
}

impl From<ComparisonError> for ApplyTimeComparisonError {
    fn from(error: ComparisonError) -> Self {
        match error {
            ComparisonError::Reference(error) => Self::Reference(error),
            ComparisonError::Secret(error) => Self::Secret(error),
        }
    }
}

/// Reconsider only apply-resolved keys excluded by the original plan. The
/// caller prepares fresh reference evidence against these same masked values
/// and supplies the row's looked-up authoring record for projection.
pub(crate) fn find_apply_time_changed_attributes<S>(
    masked: &MaskedComparisonAttributes,
    authored: &crate::resource::ResolvedResource<S>,
    prior_authoring: &PriorAuthoring<'_>,
    schema: &ResourceSchema,
    ignores: &ResolvedIgnoreChanges,
    context: &PlanningComparison<'_>,
) -> Result<Vec<String>, ApplyTimeCreateOnlyChange> {
    let views = project_authored_attribute_views(masked, prior_authoring, Some(schema), context);
    let projected_context = context.with_left_origins(&views.current_origins);
    let effect_decision = projected_context.for_effect_decision();
    let changed = masked
        .desired()
        .iter()
        .filter_map(|(key, desired)| {
            let type_info = schema.attributes.get(key).map(|attribute| TypedAttr {
                attr_type: &attribute.attr_type,
                defs: &schema.defs,
            });
            key_should_enter_patch_with_ignores(
                key,
                Some(schema),
                LeafProvenance::DecidedByPlan { key_changed: false },
                AttrComparison {
                    from: views.current().get(key),
                    to: desired,
                    saved: None,
                    type_info,
                },
                ignores,
                &effect_decision.at_path(key),
            )
            .then(|| key.clone())
        })
        .collect::<Vec<_>>();
    let create_only =
        super::plan::find_changed_create_only(&changed, authored, &views, schema, context);
    if !create_only.is_empty() {
        return Err(ApplyTimeCreateOnlyChange {
            resource: Box::new(authored.id.clone()),
            attributes: create_only,
        });
    }
    Ok(changed)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn find_changed_attributes(
    desired: &BTreeMap<String, Value>,
    current: &BTreeMap<String, Value>,
    saved: Option<&BTreeMap<String, Value>>,
    nested_write_only: &NestedWriteOnlyRecord,
    prev_explicit: Option<&ExplicitFieldsView>,
    schema: Option<&ResourceSchema>,
    context: &PlanningComparison<'_>,
    observations: &ObservationComparison<'_>,
) -> Vec<String> {
    let prior_authoring = PriorAuthoring::from_public_diff_input(prev_explicit);
    let canonicalize = |attributes| match schema {
        Some(schema) => CanonicalComparisonAttributes::canonicalize(attributes, schema),
        None => CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(attributes),
        ),
    };
    let desired = canonicalize(desired.clone());
    let current = canonicalize(current.clone());
    let saved = saved.cloned().map(canonicalize);
    let masked = ResolvedIgnoreChanges::default().mask_comparison_attributes(
        &desired,
        &current,
        saved.as_ref(),
        schema,
    );
    find_changed_attributes_with_ignores(
        AttributeValueViews::new(&masked, &desired, &current, nested_write_only),
        &prior_authoring,
        schema,
        &ResolvedIgnoreChanges::default(),
        context,
        observations,
    )
    .changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{DslTransform, TypeIdentity};

    fn map_value(fields: &[(&str, &str)]) -> crate::resource::Value {
        crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(
            fields
                .iter()
                .map(|(key, value)| {
                    (
                        (*key).into(),
                        crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
                            (*value).into(),
                        )),
                    )
                })
                .collect(),
        ))
    }

    fn apply_time_changes_for_test(
        authored: &crate::resource::ResolvedResource,
        current: BTreeMap<String, Value>,
        schema: &ResourceSchema,
        prior_authoring: &PriorAuthoring<'_>,
    ) -> Result<Vec<String>, ApplyTimeCreateOnlyChange> {
        let desired =
            CanonicalComparisonAttributes::canonicalize(authored.resolved_attributes(), schema);
        let current = CanonicalComparisonAttributes::canonicalize(current, schema);
        let masked = authored.ignore_changes().mask_comparison_attributes(
            &desired,
            &current,
            None,
            Some(schema),
        );
        PlanningComparison::with_references(
            &crate::references::prepare_empty_for_tests(),
            &authored.id,
            |context| {
                find_apply_time_changed_attributes(
                    &masked,
                    authored,
                    prior_authoring,
                    schema,
                    authored.ignore_changes(),
                    context,
                )
            },
        )
        .expect("apply-time fixture has no reference comparisons")
    }

    fn apply_time_map_fixture() -> (crate::resource::ResolvedResource, ResourceSchema) {
        use crate::resource::{ResolvedResource, Resource};
        use crate::schema::CompiledAttributeSchema as AttributeSchema;

        let resource = ResolvedResource::new(
            Resource::new("test.Resource", "e")
                .with_attribute("tags", map_value(&[("a", "r")]))
                .with_dependency_phase(()),
        );
        let schema = ResourceSchema::new("test.Resource").attribute(
            AttributeSchema::optional("tags", AttributeType::map(AttributeType::string())).build(),
        );
        (resource, schema)
    }

    #[test]
    fn apply_time_unchanged_map_with_record_ignores_outside_key() {
        let (resource, schema) = apply_time_map_fixture();
        let records = HashMap::from([(
            resource.id.clone(),
            ExplicitFieldsView::from_desired(crate::explicit::build_from_resource(
                resource.as_resource(),
            )),
        )]);
        let prior_authoring = PriorAuthoring::from_plan(&records, &resource.id);
        for outside in [false, true] {
            let current = if outside {
                map_value(&[("a", "r"), ("outside", "1")])
            } else {
                map_value(&[("a", "r")])
            };
            let changes = apply_time_changes_for_test(
                &resource,
                BTreeMap::from([("tags".into(), current.to_snapshot())]),
                &schema,
                &prior_authoring,
            )
            .unwrap();
            assert!(changes.is_empty(), "outside={outside}: {changes:?}");
        }
    }

    #[test]
    fn apply_time_map_without_record_keeps_outside_key_difference() {
        let (resource, schema) = apply_time_map_fixture();
        let changes = apply_time_changes_for_test(
            &resource,
            BTreeMap::from([(
                "tags".into(),
                map_value(&[("a", "r"), ("outside", "1")]).to_snapshot(),
            )]),
            &schema,
            &PriorAuthoring::without_record_for_test(),
        )
        .unwrap();
        assert_eq!(changes, ["tags"]);
    }

    #[test]
    fn apply_time_nested_create_only_removal_requires_prior_authoring() {
        use crate::resource::{ResolvedResource, Resource};
        use crate::schema::{
            CompiledAttributeSchema as AttributeSchema, CompiledStructField as StructField,
        };

        let resource = ResolvedResource::new(
            Resource::new("test.Resource", "e")
                .with_attribute("config", map_value(&[("mutable", "new")]))
                .with_dependency_phase(()),
        );
        let schema = ResourceSchema::new("test.Resource").attribute(
            AttributeSchema::optional(
                "config",
                AttributeType::struct_(
                    "Config",
                    vec![
                        StructField::optional("immutable", AttributeType::string())
                            .create_only()
                            .build(),
                        StructField::optional("mutable", AttributeType::string()).build(),
                    ],
                ),
            )
            .build(),
        );
        for authored_immutable in [false, true] {
            let mut previous = resource.as_resource().clone();
            if authored_immutable {
                previous.set_attr(
                    "config",
                    map_value(&[("immutable", "fixed"), ("mutable", "old")]),
                );
            }
            let records = HashMap::from([(
                resource.id.clone(),
                ExplicitFieldsView::from_desired(crate::explicit::build_from_resource(&previous)),
            )]);
            let current = BTreeMap::from([(
                "config".into(),
                map_value(&[("immutable", "fixed"), ("mutable", "old")]).to_snapshot(),
            )]);
            let unrecorded = apply_time_changes_for_test(
                &resource,
                current.clone(),
                &schema,
                &PriorAuthoring::without_record_for_test(),
            )
            .unwrap();
            assert_eq!(unrecorded, ["config"]);
            let result = apply_time_changes_for_test(
                &resource,
                current,
                &schema,
                &PriorAuthoring::from_plan(&records, &resource.id),
            );
            if authored_immutable {
                let error = result.unwrap_err();
                assert_eq!(*error.resource, resource.id);
                assert_eq!(error.attributes, ["config"]);
            } else {
                assert_eq!(result.unwrap(), ["config"]);
            }
        }
    }

    #[test]
    fn public_final_desired_matches_provider_empty_struct_table() {
        use crate::resource::{ConcreteValue, Value};
        use crate::schema::{
            CompiledAttributeSchema as AttributeSchema, CompiledStructField as StructField,
        };
        use crate::validation::admission::final_input::FinalDesiredAttributes;

        let with_fields = AttributeType::struct_(
            "Config",
            vec![
                StructField::optional("list", AttributeType::list(AttributeType::string())).build(),
                StructField::optional(
                    "nested",
                    AttributeType::struct_(
                        "Nested",
                        vec![StructField::optional("value", AttributeType::string()).build()],
                    ),
                )
                .build(),
            ],
        );
        let empty: Value = Value::Concrete(ConcreteValue::Map(IndexMap::new()));
        let nested_empty = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "nested".into(),
            empty.clone(),
        )])));
        let with_list = |items| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "list".into(),
                Value::Concrete(ConcreteValue::List(items)),
            )])))
        };
        let empty_list = with_list(vec![]);
        let non_empty = with_list(vec![Value::Concrete(ConcreteValue::String("x".into()))]);

        // Each row lists the provider value before the configured value.
        for (case, attr_type, provider, configured, expected) in [
            (
                "empty_structs",
                with_fields.clone(),
                empty.clone(),
                empty.clone(),
                true,
            ),
            (
                "nested_empty_provider_empty_configured",
                with_fields.clone(),
                nested_empty.clone(),
                empty.clone(),
                true,
            ),
            (
                "empty_provider_nested_empty_configured",
                with_fields.clone(),
                empty.clone(),
                nested_empty,
                true,
            ),
            (
                "empty_provider_non_empty_configured",
                with_fields.clone(),
                empty.clone(),
                non_empty.clone(),
                false,
            ),
            (
                "non_empty_provider_empty_configured",
                with_fields.clone(),
                non_empty.clone(),
                empty.clone(),
                false,
            ),
            (
                "empty_provider_configured_empty_list",
                with_fields.clone(),
                empty.clone(),
                empty_list.clone(),
                false,
            ),
            (
                "provider_empty_list_empty_configured",
                with_fields.clone(),
                empty_list,
                empty.clone(),
                false,
            ),
            (
                "equal_non_empty_structs",
                with_fields,
                non_empty.clone(),
                non_empty,
                true,
            ),
            (
                "zero_field_marker_structs",
                AttributeType::struct_("Marker", vec![]),
                empty.clone(),
                empty,
                true,
            ),
        ] {
            let schema = ResourceSchema::new("test.resource")
                .attribute(AttributeSchema::optional("config", attr_type).build());
            let desired =
                FinalDesiredAttributes::for_test(IndexMap::from([("config".into(), configured)]));
            assert_eq!(
                public_final_desired_matches_provider(&provider, &desired, "config", Some(&schema)),
                expected,
                "{case}",
            );
        }
    }

    fn public_comparison_hash(material: &crate::resource::Value) -> Value {
        crate::value::PersistedValue::encode_desired_value(
            &crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(material.clone()),
            )),
            None,
        )
        .unwrap()
        .decode()
        .unwrap()
    }

    fn planned_equal(
        stored: &Value,
        desired: &Value,
        attr_type: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) -> bool {
        crate::differ::PlanningComparison::with_references(
            &crate::references::prepare_empty_for_tests(),
            &crate::resource::ResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "sink",
                None,
            ),
            |context| super::planned_values_equal(stored, desired, attr_type, defs, context),
        )
        .unwrap()
    }

    #[test]
    fn comparison_planning_reference_scope_does_not_grant_effect_role() {
        let material = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            "public".into(),
        ));
        let hash = public_comparison_hash(&material);
        let desired = material.to_snapshot();
        crate::differ::PlanningComparison::with_references(
            &crate::references::prepare_empty_for_tests(),
            &crate::resource::ResourceId::with_provider_identity(
                "mock",
                "test.resource",
                "sink",
                None,
            ),
            |context| {
                let before = public_hash_verification_count_for_test();
                let display_changed = super::key_should_enter_patch(
                    "computed",
                    None,
                    LeafProvenance::DecidedByPlan { key_changed: true },
                    AttrComparison {
                        from: Some(&hash),
                        to: &desired,
                        saved: None,
                        type_info: None,
                    },
                    context,
                );
                assert!(
                    display_changed,
                    "a display comparison must show the hash-to-plaintext transition"
                );
                assert_eq!(public_hash_verification_count_for_test() - before, 0);
                assert!(super::planned_values_equal(
                    &hash,
                    &desired,
                    None,
                    &BTreeMap::new(),
                    context
                ));
                assert_eq!(public_hash_verification_count_for_test() - before, 1);
            },
        )
        .unwrap();
    }

    #[test]
    fn comparison_previous_secret_hash_matches_public_desired() {
        let public = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            "public".into(),
        ));
        let hash = public_comparison_hash(&public);
        let public = crate::resource::state_value_snapshot(&public);
        assert!(!planned_equal(
            &public,
            &hash,
            None,
            empty_defs_for_schema_walks()
        ));
        assert!(planned_equal(
            &hash,
            &public,
            None,
            empty_defs_for_schema_walks()
        ));
    }

    #[test]
    fn comparison_previous_secret_hash_mismatch_is_changed() {
        let hash = public_comparison_hash(&crate::resource::Value::Concrete(
            crate::resource::ConcreteValue::String("old material".into()),
        ));
        let public = Value::Concrete(ConcreteValue::String("public".into()));
        assert!(!planned_equal(
            &hash,
            &public,
            None,
            empty_defs_for_schema_walks()
        ));
    }

    #[test]
    fn comparison_previous_secret_hash_matches_public_nested_leaf() {
        let material = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            "public".into(),
        ));
        let public = crate::resource::state_value_snapshot(&material);
        let hash = public_comparison_hash(&material);
        let nested = |leaf| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "nested".into(),
                Value::Concrete(ConcreteValue::List(vec![leaf])),
            )])))
        };
        assert!(planned_equal(
            &nested(hash),
            &nested(public),
            None,
            empty_defs_for_schema_walks()
        ));
    }

    #[test]
    fn comparison_public_hash_typed_path_is_planning_only() {
        let public = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            "public".into(),
        ));
        let hash = public_comparison_hash(&public);
        let public = crate::resource::state_value_snapshot(&public);
        let ty = AttributeType::string();
        assert!(planned_equal(
            &hash,
            &public,
            Some(&ty),
            empty_defs_for_schema_walks()
        ));
        assert!(!type_aware_equal(
            &hash,
            &public,
            Some(&ty),
            empty_defs_for_schema_walks()
        ));
        assert!(!type_aware_equal(
            &public,
            &hash,
            Some(&ty),
            empty_defs_for_schema_walks()
        ));
    }

    #[test]
    fn comparison_public_hash_typed_numeric_control_does_not_coerce_hash_material() {
        let float = crate::resource::Value::Concrete(crate::resource::ConcreteValue::Float(
            crate::finite(1.0),
        ));
        let hash = public_comparison_hash(&float);
        let integer = Value::Concrete(ConcreteValue::Int(1));
        let ty = AttributeType::float();
        assert!(!planned_equal(
            &hash,
            &integer,
            Some(&ty),
            empty_defs_for_schema_walks()
        ));
        assert!(planned_equal(
            &float.to_snapshot(),
            &integer,
            Some(&ty),
            empty_defs_for_schema_walks()
        ));
    }

    #[test]
    fn comparison_public_hash_unordered_list_verifies_nested_leaves() {
        let text = |s: &str| {
            crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(s.into()))
        };
        let stored = Value::Concrete(ConcreteValue::List(vec![
            public_comparison_hash(&text("second")),
            public_comparison_hash(&text("first")),
        ]));
        let desired = Value::Concrete(ConcreteValue::List(vec![
            text("first").to_snapshot(),
            text("second").to_snapshot(),
        ]));
        let ty = AttributeType::unordered_list(AttributeType::string());
        assert!(planned_equal(
            &stored,
            &desired,
            Some(&ty),
            empty_defs_for_schema_walks()
        ));
    }

    #[test]
    fn comparison_public_hash_pending_desired_control_never_verifies() {
        let hash = public_comparison_hash(&crate::resource::Value::Concrete(
            crate::resource::ConcreteValue::String("public".into()),
        ));
        let pending: Value =
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::incomplete("pending".to_owned()),
            )));
        let before = public_hash_verification_count_for_test();
        let _equal = planned_equal(
            &hash,
            &pending,
            Some(&AttributeType::string()),
            empty_defs_for_schema_walks(),
        );
        assert_eq!(public_hash_verification_count_for_test() - before, 0);
    }

    #[test]
    fn comparison_public_hash_hash_control_never_verifies() {
        let material = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            "public".into(),
        ));
        let first = public_comparison_hash(&material);
        let second = public_comparison_hash(&crate::resource::Value::Concrete(
            crate::resource::ConcreteValue::String("other".into()),
        ));
        let before = public_hash_verification_count_for_test();
        assert!(planned_equal(
            &first,
            &first,
            Some(&AttributeType::string()),
            empty_defs_for_schema_walks()
        ));
        assert!(!planned_equal(
            &first,
            &second,
            Some(&AttributeType::string()),
            empty_defs_for_schema_walks()
        ));
        assert_eq!(public_hash_verification_count_for_test() - before, 0);
    }

    #[test]
    fn comparison_previous_secret_hash_desired_secret_is_unchanged() {
        let material = crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
            "public".into(),
        ));
        let hash = public_comparison_hash(&material);
        let desired = crate::resource::state_value_snapshot(&crate::resource::Value::Deferred(
            crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(material),
            ),
        ));
        assert!(type_aware_equal(
            &desired,
            &hash,
            None,
            empty_defs_for_schema_walks()
        ));
    }

    fn type_aware_equal(
        a: &Value,
        b: &Value,
        attr_type: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) -> bool {
        super::type_aware_equal(
            a,
            b,
            attr_type,
            defs,
            &crate::differ::exact_comparison_context_for_tests(),
        )
    }

    #[test]
    fn secret_comparison_propagates_unavailable_material() {
        let plaintext = crate::resource::ExpandedValue::Concrete(
            crate::resource::ExpandedConcreteValue::String("saved secret".into()),
        );
        let hash =
            crate::value::redact_secrets_in_value(&crate::resource::ExpandedValue::Deferred(
                crate::resource::ExpandedDeferredValue::Secret(
                    crate::resource::SecretPayload::from_observation(plaintext),
                ),
            ))
            .unwrap();
        let material = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "opaque".into(),
            hash.clone(),
        )])));
        let error = secret_matches_state(&material, &hash)
            .expect_err("unavailable material must not become a changed verdict");
        assert!(
            matches!(error, crate::value::SerializationError::UnavailableSecret(ref error)
            if error.path() == "comparison.secret.opaque")
        );

        let secret = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(material),
        ));
        let witnesses = crate::references::prepare_empty_for_tests();
        let resource = crate::resource::ResourceId::with_identity("test.Resource", "example");
        let planning = crate::differ::PlanningComparison::with_references(
            &witnesses,
            &resource,
            |comparison| {
                super::type_aware_equal(
                    &secret,
                    &hash,
                    None,
                    empty_defs_for_schema_walks(),
                    comparison,
                )
            },
        );
        let observation = crate::differ::ObservationComparison::with_observation(|comparison| {
            super::type_aware_equal(
                &secret,
                &hash,
                None,
                empty_defs_for_schema_walks(),
                comparison,
            )
        });
        let authoring =
            crate::differ::AuthoringComparison::with_authoring(None, &resource, |comparison| {
                super::type_aware_equal(
                    &secret,
                    &hash,
                    None,
                    empty_defs_for_schema_walks(),
                    comparison,
                )
            });
        let recorded = crate::differ::SavedPlanComparison::with_recorded_effects(|comparison| {
            super::type_aware_equal(
                &secret,
                &hash,
                None,
                empty_defs_for_schema_walks(),
                &comparison,
            )
        });
        for verdict in [planning, observation, authoring, recorded] {
            assert!(matches!(verdict, Err(ComparisonError::Secret(
                SerializationError::UnavailableSecret(ref error)
            )) if error.path() == "(secret)"));
        }
    }

    #[test]
    fn saved_plan_display_equality_compares_reference_bytes_without_a_witness() {
        let attr_type = AttributeType::reference(
            TypeIdentity::new(Some("test"), ["keys", "Key"], "Reference"),
            None,
            None,
        );
        let value = Value::Concrete(ConcreteValue::String("alias/live".into()));
        let other = Value::Concrete(ConcreteValue::String("key/a".into()));
        crate::differ::SavedPlanComparison::with_recorded_effects(|comparison| {
            assert!(super::type_aware_equal(
                &value,
                &value,
                Some(&attr_type),
                empty_defs_for_schema_walks(),
                &comparison
            ));
            assert!(!super::type_aware_equal(
                &value,
                &other,
                Some(&attr_type),
                empty_defs_for_schema_walks(),
                &comparison
            ));
        })
        .expect("recorded comparison must succeed");
    }

    #[test]
    fn observation_reference_equality_detects_byte_changes_without_a_witness() {
        let attr_type = AttributeType::reference(
            TypeIdentity::new(Some("test"), ["keys", "Key"], "Reference"),
            None,
            None,
        );
        let alias = Value::Concrete(ConcreteValue::String("alias/live".into()));
        let canonical = Value::Concrete(ConcreteValue::String("key/a".into()));
        let comparison = crate::differ::exact_comparison_context_for_tests();
        assert!(super::type_aware_equal(
            &alias,
            &alias,
            Some(&attr_type),
            empty_defs_for_schema_walks(),
            &comparison
        ));
        assert!(!super::type_aware_equal(
            &alias,
            &canonical,
            Some(&attr_type),
            empty_defs_for_schema_walks(),
            &comparison
        ));
    }

    #[test]
    fn refined_string_to_dsl_transform_is_applied_before_comparison() {
        let attr_type = AttributeType::refined_string(
            None,
            None,
            None,
            Some(DslTransform::StripSuffix(".".to_string())),
        );
        let state = Value::Concrete(ConcreteValue::String("foo.example.com.".into()));
        let desired = Value::Concrete(ConcreteValue::String("foo.example.com".into()));

        assert!(type_aware_equal(
            &state,
            &desired,
            Some(&attr_type),
            empty_defs_for_schema_walks(),
        ));
    }

    #[test]
    fn canonical_enum_cross_identity_same_api_value_is_no_change() {
        let attr_type = AttributeType::enum_(
            TypeIdentity::new(Some("awscc"), Vec::<String>::new(), "Region"),
            Some(vec!["ap-northeast-1".to_string()]),
            Vec::new(),
            None,
            Some(DslTransform::HyphenToUnderscore),
        );
        let producer = Value::Concrete(ConcreteValue::CanonicalEnum(
            crate::resource::CanonicalEnumValue::new_for_test(
                TypeIdentity::new(Some("aws"), Vec::<String>::new(), "Region"),
                "ap-northeast-1",
            ),
        ));
        let consumer = Value::Concrete(ConcreteValue::CanonicalEnum(
            crate::resource::CanonicalEnumValue::new_for_test(
                TypeIdentity::new(Some("awscc"), Vec::<String>::new(), "Region"),
                "ap-northeast-1",
            ),
        ));

        assert!(type_aware_equal(
            &producer,
            &consumer,
            Some(&attr_type),
            empty_defs_for_schema_walks(),
        ));
    }

    #[test]
    fn canonical_enum_cross_identity_different_api_value_is_change() {
        let attr_type = AttributeType::enum_(
            TypeIdentity::new(Some("awscc"), Vec::<String>::new(), "Region"),
            Some(vec!["ap-northeast-1".to_string(), "us-east-1".to_string()]),
            Vec::new(),
            None,
            Some(DslTransform::HyphenToUnderscore),
        );
        let producer = Value::Concrete(ConcreteValue::CanonicalEnum(
            crate::resource::CanonicalEnumValue::new_for_test(
                TypeIdentity::new(Some("aws"), Vec::<String>::new(), "Region"),
                "ap-northeast-1",
            ),
        ));
        let consumer = Value::Concrete(ConcreteValue::CanonicalEnum(
            crate::resource::CanonicalEnumValue::new_for_test(
                TypeIdentity::new(Some("awscc"), Vec::<String>::new(), "Region"),
                "us-east-1",
            ),
        ));

        assert!(!type_aware_equal(
            &producer,
            &consumer,
            Some(&attr_type),
            empty_defs_for_schema_walks(),
        ));
    }

    #[test]
    fn dotted_string_on_enum_attribute_is_compared_literally() {
        let attr_type = AttributeType::enum_(
            TypeIdentity::bare("Format"),
            Some(vec!["json".to_string()]),
            Vec::new(),
            None,
            None,
        );
        let desired = Value::Concrete(ConcreteValue::String("A.json".into()));
        let state = Value::Concrete(ConcreteValue::String("json".into()));

        assert!(!type_aware_equal(
            &desired,
            &state,
            Some(&attr_type),
            empty_defs_for_schema_walks(),
        ));
    }

    #[test]
    fn dotted_api_enum_strings_remain_literal_values() {
        for api_value in ["TLSv1.1", "ipsec.1"] {
            let attr_type = AttributeType::enum_(
                TypeIdentity::bare("Protocol"),
                Some(vec![api_value.to_string()]),
                Vec::new(),
                None,
                None,
            );
            let string = Value::Concrete(ConcreteValue::String(api_value.into()));
            let canonical = Value::Concrete(ConcreteValue::CanonicalEnum(
                crate::resource::CanonicalEnumValue::new_for_test(
                    TypeIdentity::bare("Protocol"),
                    api_value,
                ),
            ));

            assert!(type_aware_equal(
                &string,
                &canonical,
                Some(&attr_type),
                empty_defs_for_schema_walks(),
            ));
        }
    }
}
