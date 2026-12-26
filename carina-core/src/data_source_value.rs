//! Total, typed outcomes for configured data-source reads.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::resource::{
    AbsoluteBindingAddress, AccessPath, ApplyTimeUnknown, DataSource, ModuleSource, ResourceId,
    SnapshotState as State,
};

/// A data-source input attribute whose unresolved value shapes make the read
/// apply-time dependent or unsafe to hand to a provider.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct UnresolvedDataSourceInput {
    pub attribute: String,
    paths: Vec<AccessPath>,
    bindings: Vec<AbsoluteBindingAddress>,
    unknowns: Vec<UnresolvedDataSourceValue>,
    #[serde(default = "secret_scope")]
    diagnostic_scope: crate::resource::DiagnosticScope,
}

fn secret_scope() -> crate::resource::DiagnosticScope {
    crate::resource::DiagnosticScope::Secret
}

/// Unknown query values retain only the reason for deferral. A function recipe,
/// its arguments and its eventual result are never diagnostic or saved material.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum UnresolvedDataSourceValue {
    ProviderFunction,
    // Preserve the existing ApplyTimeUnknown representation in saved plans.
    #[serde(untagged)]
    ApplyTime(ApplyTimeUnknown),
}

impl std::fmt::Display for UnresolvedDataSourceValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProviderFunction => formatter.write_str("provider function call"),
            Self::ApplyTime(reason) => std::fmt::Display::fmt(reason, formatter),
        }
    }
}

impl UnresolvedDataSourceInput {
    /// Collect identities and their diagnostic protection in the same operation.
    pub fn collect(attribute: impl Into<String>, value: &crate::resource::Value) -> Option<Self> {
        use crate::resource::DiagnosticScope;
        let mut input = Self {
            attribute: attribute.into(),
            paths: Vec::new(),
            bindings: Vec::new(),
            unknowns: Vec::new(),
            diagnostic_scope: DiagnosticScope::Public,
        };
        value.visit_resource_refs_for_diagnostics(&mut |reference, _| {
            if reference.is_secret() {
                input.diagnostic_scope = DiagnosticScope::Secret;
            }
            let _: Result<(), std::convert::Infallible> = reference.check(|path| {
                input.paths.push(path.clone());
                Ok(())
            });
        });
        value.visit_binding_refs_for_diagnostics(&mut |reference| {
            if reference.is_secret() {
                input.diagnostic_scope = DiagnosticScope::Secret;
            }
            reference.identity().record_graph_key(&mut input.bindings);
        });
        visit_unknowns(value, DiagnosticScope::Public, &mut |reason, scope| {
            if scope.is_secret() {
                input.diagnostic_scope = scope;
            }
            input.unknowns.push(reason);
        });
        (!input.paths.is_empty() || !input.bindings.is_empty() || !input.unknowns.is_empty())
            .then_some(input)
    }

    pub fn has_unknowns(&self) -> bool {
        !self.unknowns.is_empty()
    }

    /// Render inventory findings without exposing identities collected inside secrets.
    pub fn diagnostic_references(&self) -> Vec<String> {
        if self.diagnostic_scope.is_secret() {
            return vec![
                crate::resource::DiagnosticScope::Secret
                    .path::<AbsoluteBindingAddress>(None)
                    .to_dot_string(),
            ];
        }
        self.paths
            .iter()
            .map(AccessPath::to_dot_string)
            .chain(self.bindings.iter().map(ToString::to_string))
            .chain(
                self.unknowns
                    .iter()
                    .map(|reason| format!("unknown({reason})")),
            )
            .collect()
    }
}

impl std::fmt::Debug for UnresolvedDataSourceInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("UnresolvedDataSourceInput");
        debug.field("attribute", &self.attribute);
        if self.diagnostic_scope.is_secret() {
            debug.field(
                "references",
                &crate::resource::DiagnosticScope::Secret.path::<AbsoluteBindingAddress>(None),
            );
        } else {
            debug
                .field("paths", &self.paths)
                .field("bindings", &self.bindings)
                .field("unknowns", &self.unknowns);
        }
        debug.finish()
    }
}

fn visit_unknowns(
    value: &crate::resource::Value,
    scope: crate::resource::DiagnosticScope,
    f: &mut impl FnMut(UnresolvedDataSourceValue, crate::resource::DiagnosticScope),
) {
    use crate::resource::{ConcreteValue, DeferredValue, InterpolationPart, Value};
    match value {
        Value::Deferred(DeferredValue::ProviderFunction(_)) => {
            f(UnresolvedDataSourceValue::ProviderFunction, scope)
        }
        Value::Deferred(DeferredValue::Unknown(reason)) => {
            f(UnresolvedDataSourceValue::ApplyTime(reason.clone()), scope)
        }
        Value::Concrete(ConcreteValue::List(items)) => {
            for item in items {
                visit_unknowns(item, scope, f);
            }
        }
        Value::Concrete(ConcreteValue::Map(map)) => {
            for item in map.values() {
                visit_unknowns(item, scope, f);
            }
        }
        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            for part in parts {
                if let InterpolationPart::Expr(value) = part {
                    visit_unknowns(value, scope, f);
                }
            }
        }
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => {
            for arg in args {
                visit_unknowns(arg.walker_value(), scope, f);
            }
        }
        Value::Deferred(DeferredValue::Access(access)) => visit_unknowns(access.base(), scope, f),
        Value::Deferred(DeferredValue::Secret(inner)) => inner
            .visit_plaintext_reference_inventory(|value, scope| visit_unknowns(value, scope, f)),
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            visit_unknowns(value, scope, f);
            visit_unknowns(default, scope, f);
        }
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            deferred
                .values()
                .into_iter()
                .for_each(|value| visit_unknowns(value, scope, f));
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            visit_unknowns(expression.lhs(), scope, f);
            visit_unknowns(expression.rhs(), scope, f);
        }
        Value::Concrete(_)
        | Value::Deferred(DeferredValue::ResourceRef { .. })
        | Value::Deferred(DeferredValue::BindingRef { .. }) => {}
        Value::Deferred(DeferredValue::Placeholder(never)) => match *never {},
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

/// The value status of one configured data source after the pre-apply read
/// phase has classified every query.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum DataSourceValue {
    /// The provider query completed and returned this transient state.
    Read(Box<State>),
    /// The query depends on a value that will only exist during apply.
    DeferredToApply(Vec<UnresolvedDataSourceInput>),
    /// Planning already has a structured error that forbids provider
    /// dispatch, so this query was deliberately not executed.
    BlockedByPlanError,
}

impl crate::resource::DifferEq for DataSourceValue {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Read(left_0), Self::Read(right_0)) => {
                crate::resource::DifferEq::differ_eq(left_0, right_0)
            }
            (Self::DeferredToApply(left_0), Self::DeferredToApply(right_0)) => left_0 == right_0,
            (Self::BlockedByPlanError, Self::BlockedByPlanError) => true,
            (Self::Read(_left_0), Self::DeferredToApply(_right_0)) => false,
            (Self::Read(_left_0), Self::BlockedByPlanError) => false,
            (Self::DeferredToApply(_left_0), Self::Read(_right_0)) => false,
            (Self::DeferredToApply(_left_0), Self::BlockedByPlanError) => false,
            (Self::BlockedByPlanError, Self::Read(_right_0)) => false,
            (Self::BlockedByPlanError, Self::DeferredToApply(_right_0)) => false,
        }
    }
}

impl DataSourceValue {
    pub fn read(state: State) -> Self {
        Self::Read(Box::new(state))
    }

    pub fn deferred_to_apply(unresolved: Vec<UnresolvedDataSourceInput>) -> Self {
        Self::DeferredToApply(unresolved)
    }

    pub fn blocked_by_plan_error() -> Self {
        Self::BlockedByPlanError
    }
}

/// Frozen read scheduling derived from the planner's total outcomes. Both wait
/// lowering and action classification use this owner, so completed observations
/// cannot independently be reinterpreted as apply-time work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DataSourceReadTiming {
    #[cfg(any(test, feature = "test-utils"))]
    BeforeReads,
    Outcomes(HashSet<ResourceId>),
}

impl DataSourceReadTiming {
    pub(crate) fn runs_at_apply(&self, id: &ResourceId) -> bool {
        match self {
            #[cfg(any(test, feature = "test-utils"))]
            Self::BeforeReads => true,
            Self::Outcomes(apply_reads) => apply_reads.contains(id),
        }
    }
}

/// One outcome for every data source in one configuration.
///
/// The parallel vectors are private and every constructor evaluates its
/// callback once per configured data source. Consumers therefore iterate
/// paired `(DataSource, DataSourceValue)` entries and cannot observe a query
/// that is absent from both the read-state and deferred sets.
#[derive(Clone, Debug)]
pub struct DataSourceValues<S = ModuleSource, D = crate::resource::UnexpandedDependencyFields> {
    data_sources: Vec<DataSource<S, crate::resource::NoPlaceholder, AbsoluteBindingAddress, D>>,
    values: Vec<DataSourceValue>,
}

impl<S: PartialEq, D: PartialEq> crate::resource::DifferEq for DataSourceValues<S, D>
where
    Vec<DataSource<S, crate::resource::NoPlaceholder, AbsoluteBindingAddress, D>>:
        crate::resource::DifferEq,
{
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            data_sources: left_data_sources,
            values: left_values,
        } = self;
        let Self {
            data_sources: right_data_sources,
            values: right_values,
        } = other;
        crate::resource::DifferEq::differ_eq(left_data_sources, right_data_sources)
            && crate::resource::DifferEq::differ_eq(left_values, right_values)
    }
}

/// Completed observations for output protection. Declaration and execution
/// dependency phases are deliberately absent: protection needs only the
/// data source's full identity and the observation that belongs to it.
pub struct ObservedDataSourceReads<'a> {
    reads: Vec<ObservedDataSourceRead<'a>>,
}

pub(crate) struct ObservedDataSourceRead<'a> {
    pub(crate) id: &'a ResourceId,
    pub(crate) state: &'a State,
}

impl<'a> ObservedDataSourceReads<'a> {
    pub fn empty() -> Self {
        Self { reads: Vec::new() }
    }
    pub(crate) fn into_observations(self) -> impl Iterator<Item = ObservedDataSourceRead<'a>> {
        self.reads.into_iter()
    }
}

impl<S: Clone, D: Clone> DataSourceValues<S, D> {
    pub fn observed_reads(&self) -> ObservedDataSourceReads<'_> {
        ObservedDataSourceReads {
            reads: self
                .read_states()
                .map(|(id, state)| ObservedDataSourceRead { id, state })
                .collect(),
        }
    }
    /// Build a total collection by classifying every configured data source.
    pub fn from_data_sources(
        data_sources: &[crate::resource::DataSource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >],
        mut value_for: impl FnMut(
            &crate::resource::DataSource<
                S,
                crate::resource::NoPlaceholder,
                crate::resource::AbsoluteBindingAddress,
                D,
            >,
        ) -> DataSourceValue,
    ) -> Self {
        Self {
            data_sources: data_sources.to_vec(),
            values: data_sources.iter().map(&mut value_for).collect(),
        }
    }

    /// Fallible counterpart used at serialization and provider-I/O
    /// boundaries. An error aborts construction; it cannot produce a partial
    /// collection.
    pub fn try_from_data_sources<E>(
        data_sources: &[crate::resource::DataSource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >],
        mut value_for: impl FnMut(
            &crate::resource::DataSource<
                S,
                crate::resource::NoPlaceholder,
                crate::resource::AbsoluteBindingAddress,
                D,
            >,
        ) -> Result<DataSourceValue, E>,
    ) -> Result<Self, E> {
        let values = data_sources
            .iter()
            .map(&mut value_for)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            data_sources: data_sources.to_vec(),
            values,
        })
    }

    /// The total collection for a configuration with no data sources.
    pub fn empty() -> Self {
        Self {
            data_sources: Vec::new(),
            values: Vec::new(),
        }
    }

    pub fn iter(
        &self,
    ) -> impl Iterator<
        Item = (
            &DataSource<S, crate::resource::NoPlaceholder, AbsoluteBindingAddress, D>,
            &DataSourceValue,
        ),
    > {
        self.data_sources.iter().zip(&self.values)
    }

    pub fn data_sources(
        &self,
    ) -> &[DataSource<S, crate::resource::NoPlaceholder, AbsoluteBindingAddress, D>] {
        &self.data_sources
    }

    pub fn read_states(&self) -> impl Iterator<Item = (&ResourceId, &State)> {
        self.iter().filter_map(|(data_source, value)| match value {
            DataSourceValue::Read(state) => Some((&data_source.id, state.as_ref())),
            DataSourceValue::DeferredToApply(_) | DataSourceValue::BlockedByPlanError => None,
        })
    }

    pub fn iter_read_states_mut(&mut self) -> impl Iterator<Item = (&ResourceId, &mut State)> {
        self.data_sources.iter().zip(&mut self.values).filter_map(
            |(data_source, value)| match value {
                DataSourceValue::Read(state) => Some((&data_source.id, state.as_mut())),
                DataSourceValue::DeferredToApply(_) | DataSourceValue::BlockedByPlanError => None,
            },
        )
    }

    pub fn read_states_map(&self) -> HashMap<ResourceId, State> {
        self.read_states()
            .map(|(id, state)| (id.clone(), state.clone()))
            .collect()
    }

    pub fn into_read_states(self) -> HashMap<ResourceId, State> {
        self.data_sources
            .into_iter()
            .zip(self.values)
            .filter_map(|(data_source, value)| match value {
                DataSourceValue::Read(state) => Some((data_source.id, *state)),
                DataSourceValue::DeferredToApply(_) | DataSourceValue::BlockedByPlanError => None,
            })
            .collect()
    }

    pub fn deferred_reads(
        &self,
    ) -> impl Iterator<Item = (&ResourceId, &[UnresolvedDataSourceInput])> {
        self.iter().filter_map(|(data_source, value)| match value {
            DataSourceValue::Read(_) => None,
            DataSourceValue::DeferredToApply(unresolved) => {
                Some((&data_source.id, unresolved.as_slice()))
            }
            DataSourceValue::BlockedByPlanError => None,
        })
    }

    pub fn apply_graph_inputs(&self) -> crate::effect::deps::ApplyGraphInputs {
        crate::effect::deps::ApplyGraphInputs::from_read_timing(DataSourceReadTiming::Outcomes(
            self.deferred_reads().map(|(id, _)| id.clone()).collect(),
        ))
    }

    /// Merge pre-apply reads into their existing typed outcomes.
    ///
    /// This is a partial update: reads not yet resolved stay deferred. Unknown
    /// ids are rejected rather than manufacturing a new collection entry.
    pub fn merge_read_states(
        &mut self,
        states: &HashMap<ResourceId, State>,
    ) -> Result<(), DataSourceReadStateMergeError> {
        let configured = self
            .data_sources
            .iter()
            .map(|data_source| &data_source.id)
            .collect::<HashSet<_>>();
        if let Some(id) = states.keys().find(|id| !configured.contains(id)) {
            return Err(DataSourceReadStateMergeError::Unexpected(id.clone()));
        }

        for (data_source, value) in self.data_sources.iter().zip(&mut self.values) {
            if let Some(state) = states.get(&data_source.id) {
                *value = DataSourceValue::read(state.clone());
            }
        }
        Ok(())
    }

    /// Cross the executor boundary only after planning has eliminated every
    /// blocked outcome. The returned type has no `BlockedByPlanError` variant,
    /// so execution cannot silently reinterpret a blocked read as pre-read.
    pub fn into_executable(
        self,
    ) -> Result<ExecutableDataSourceValues<S>, BlockedDataSourceValuesError> {
        let apply_inputs = self.apply_graph_inputs();
        let mut blocked = Vec::new();
        let values = self
            .data_sources
            .iter()
            .zip(self.values)
            .filter_map(|(data_source, value)| match value {
                DataSourceValue::Read(state) => Some(ExecutableDataSourceValue::Read(state)),
                DataSourceValue::DeferredToApply(unresolved) => {
                    Some(ExecutableDataSourceValue::DeferredToApply(unresolved))
                }
                DataSourceValue::BlockedByPlanError => {
                    blocked.push(data_source.id.clone());
                    None
                }
            })
            .collect::<Vec<_>>();
        if !blocked.is_empty() {
            return Err(BlockedDataSourceValuesError { blocked });
        }
        Ok(ExecutableDataSourceValues {
            data_sources: self
                .data_sources
                .into_iter()
                .map(DataSource::into_value_snapshot)
                .collect(),
            values,
            apply_inputs,
        })
    }

    pub fn into_value_snapshot(self) -> DataSourceValues<S, ()> {
        DataSourceValues {
            data_sources: self
                .data_sources
                .into_iter()
                .map(DataSource::into_value_snapshot)
                .collect(),
            values: self.values,
        }
    }
}

/// Executor-safe outcome for one configured data source.
#[derive(Clone, Debug)]
pub(crate) enum ExecutableDataSourceValue {
    Read(Box<State>),
    DeferredToApply(Vec<UnresolvedDataSourceInput>),
}

pub(crate) struct DeferredReadSlot(usize);

/// Total data-source outcomes after structured plan errors have been handled.
///
/// Unlike [`DataSourceValues`], this type cannot represent
/// [`DataSourceValue::BlockedByPlanError`]. It is the only data-source input
/// accepted by the executor.
///
/// Returned outcomes can be inspected as a total collection:
///
/// ```
/// use carina_core::{data_source_value::DataSourceValues, executor::ExecutionResult};
/// use carina_core::resource::ModuleSource;
/// fn outcomes(result: &ExecutionResult) -> DataSourceValues<ModuleSource, ()> {
///     result.data_source_values.to_values()
/// }
/// ```
///
/// Recording reads is internal to the executor:
///
/// ```compile_fail,E0624
/// use carina_core::{executor::ExecutionResult, resource::ResourceId};
/// fn lookup(result: &ExecutionResult, id: &ResourceId) {
///     result.data_source_values.deferred_read_slot(id);
/// }
/// ```
///
/// ```compile_fail,E0624
/// use carina_core::{executor::ExecutionResult, resource::SnapshotState};
/// fn inject(result: &mut ExecutionResult, state: SnapshotState) {
///     result.data_source_values.record_read(unreachable!(), state);
/// }
/// ```
#[derive(Clone, Debug)]
pub struct ExecutableDataSourceValues<S = ModuleSource> {
    data_sources: Vec<DataSource<S, crate::resource::NoPlaceholder, AbsoluteBindingAddress, ()>>,
    values: Vec<ExecutableDataSourceValue>,
    apply_inputs: crate::effect::deps::ApplyGraphInputs,
}

impl<S> ExecutableDataSourceValues<S> {
    pub fn empty() -> Self {
        Self {
            data_sources: Vec::new(),
            values: Vec::new(),
            apply_inputs: crate::effect::deps::ApplyGraphInputs::from_read_timing(
                DataSourceReadTiming::Outcomes(HashSet::new()),
            ),
        }
    }
}

impl<S: Clone> ExecutableDataSourceValues<S> {
    pub fn apply_graph_inputs(&self) -> &crate::effect::deps::ApplyGraphInputs {
        &self.apply_inputs
    }

    pub(crate) fn entries(
        &self,
    ) -> impl Iterator<
        Item = (
            &DataSource<S, crate::resource::NoPlaceholder, AbsoluteBindingAddress, ()>,
            &ExecutableDataSourceValue,
        ),
    > {
        self.data_sources.iter().zip(&self.values)
    }
    pub(crate) fn deferred_read_slot(&self, id: &ResourceId) -> Option<DeferredReadSlot> {
        let index = self
            .data_sources
            .iter()
            .position(|data_source| &data_source.id == id)?;
        matches!(
            self.values[index],
            ExecutableDataSourceValue::DeferredToApply(_)
        )
        .then_some(DeferredReadSlot(index))
    }

    pub(crate) fn record_read(&mut self, slot: DeferredReadSlot, state: State) {
        self.values[slot.0] = ExecutableDataSourceValue::Read(Box::new(state));
    }

    pub fn to_values(&self) -> DataSourceValues<S, ()> {
        DataSourceValues {
            data_sources: self.data_sources.clone(),
            values: self
                .values
                .iter()
                .map(|value| match value {
                    ExecutableDataSourceValue::Read(state) => DataSourceValue::Read(state.clone()),
                    ExecutableDataSourceValue::DeferredToApply(unresolved) => {
                        DataSourceValue::DeferredToApply(unresolved.clone())
                    }
                })
                .collect(),
        }
    }

    pub fn deferred_inputs(&self, id: &ResourceId) -> Option<&[UnresolvedDataSourceInput]> {
        self.data_sources
            .iter()
            .position(|data_source| &data_source.id == id)
            .and_then(|index| match &self.values[index] {
                ExecutableDataSourceValue::Read(_) => None,
                ExecutableDataSourceValue::DeferredToApply(unresolved) => {
                    Some(unresolved.as_slice())
                }
            })
    }

    pub fn has_deferred_reads(&self) -> bool {
        self.values
            .iter()
            .any(|value| matches!(value, ExecutableDataSourceValue::DeferredToApply(_)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("data-source outcomes blocked by plan errors: {blocked:?}")]
pub struct BlockedDataSourceValuesError {
    blocked: Vec<ResourceId>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DataSourceReadStateMergeError {
    #[error("cannot merge read state for unconfigured data source `{0}`")]
    Unexpected(ResourceId),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::{
        AbsoluteBindingAddress, ConcreteValue, RelativeBindingName, RootScope,
        SnapshotValue as Value,
    };

    fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(binding))
    }

    fn data_source(binding: &str) -> DataSource {
        let identity = crate::resource::ResourceIdentity::try_from(binding.to_string())
            .expect("test identity");
        let mut data_source = DataSource::with_provider("mock", "iam.Roles", identity, None);
        data_source.binding = Some(absolute_binding(binding));
        data_source
    }

    fn provider_function_input() -> crate::resource::Value {
        use crate::parser::retained::ExprKind;
        use crate::resource::{AuthoredValue, ConcreteValue, DeferredValue, PublicValue, Value};
        let inventory = crate::parser::parse_syntax_inventory(
            "provider mock {} mock.Resource { value = secret(mock.kms.decrypt('CIPHERTEXT_CANARY')) }",
            std::path::Path::new("data-source-function.crn"),
        ).unwrap();
        let mut nodes = inventory
            .syntax()
            .expressions()
            .roots()
            .iter()
            .collect::<Vec<_>>();
        let location = loop {
            let node = nodes.pop().unwrap();
            if matches!(node.authored_kind(), ExprKind::ProviderCall { .. }) {
                break node.location();
            }
            nodes.extend(node.authored_children());
        };
        let arguments = inventory
            .syntax()
            .provider_argument_syntax(location)
            .unwrap()
            .lower(vec![
                PublicValue::admit(AuthoredValue::Concrete(ConcreteValue::String(
                    "CIPHERTEXT_CANARY".into(),
                )))
                .unwrap(),
            ])
            .unwrap();
        Value::Deferred(DeferredValue::ProviderFunction(
            inventory.syntax().secret_uses().allowed_positions()[0].provider_call(
                "mock".into(),
                "kms.decrypt".into(),
                arguments,
                None,
            ),
        ))
    }

    #[test]
    fn round6_provider_function_is_an_unknown_data_source_input() {
        let input = UnresolvedDataSourceInput::collect("name_regex", &provider_function_input())
            .expect("a pending provider call must defer the read");
        assert!(input.has_unknowns());
        assert_eq!(
            input.diagnostic_references(),
            ["unknown(provider function call)"]
        );
    }

    #[test]
    fn round6_provider_function_unknown_round_trips_without_arguments() {
        let input = UnresolvedDataSourceInput::collect("name_regex", &provider_function_input())
            .expect("a pending provider call must defer the read");
        let encoded = serde_json::to_value(&input).unwrap();
        let decoded: UnresolvedDataSourceInput = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(input, decoded);
        assert!(decoded.has_unknowns());
        assert_eq!(
            decoded.diagnostic_references(),
            ["unknown(provider function call)"]
        );
        assert!(!encoded.to_string().contains("CIPHERTEXT_CANARY"));
        assert!(!format!("{input:?}").contains("CIPHERTEXT_CANARY"));
    }

    #[test]
    fn round6_apply_unknown_wire_shape_is_unchanged() {
        let reason = ApplyTimeUnknown::PendingReRead(crate::resource::PendingReRead::not_found());
        let input = UnresolvedDataSourceInput::collect(
            "name_regex",
            &crate::resource::Value::Deferred(crate::resource::DeferredValue::Unknown(
                reason.clone(),
            )),
        )
        .unwrap();
        let encoded = serde_json::to_value(&input).unwrap();
        assert_eq!(
            encoded["unknowns"],
            serde_json::to_value(vec![reason]).unwrap()
        );
        let decoded: UnresolvedDataSourceInput = serde_json::from_value(encoded).unwrap();
        assert_eq!(input, decoded);
    }

    #[test]
    fn round6_known_secret_data_source_input_is_not_deferred() {
        let value = crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(crate::resource::Value::Concrete(
                crate::resource::ConcreteValue::String("RESOLVED_RETURN_CANARY".into()),
            )),
        ));
        assert!(UnresolvedDataSourceInput::collect("name_regex", &value).is_none());
    }

    #[test]
    fn review3_unresolved_inventory_defaults_secret_and_round_trips_public_scope() {
        let public = UnresolvedDataSourceInput::collect(
            "query",
            &crate::resource::Value::Deferred(crate::resource::DeferredValue::ResourceRef {
                path: AccessPath::new("private_producer", "token").resolve_root(&RootScope::new()),
            }),
        )
        .unwrap();
        let encoded = serde_json::to_value(&public).unwrap();
        let decoded: UnresolvedDataSourceInput = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(public, decoded);
        assert_eq!(decoded.diagnostic_references(), ["private_producer.token"]);
        let mut legacy = encoded;
        legacy.as_object_mut().unwrap().remove("diagnostic_scope");
        let decoded: UnresolvedDataSourceInput = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.diagnostic_references(), ["(secret)"]);
        assert!(!format!("{decoded:?}").contains("private_producer"));
    }

    #[test]
    fn construction_classifies_every_configured_data_source() {
        let data_sources = [data_source("read_now"), data_source("read_later")];
        let mut visited = Vec::new();
        let values = DataSourceValues::from_data_sources(&data_sources, |data_source| {
            visited.push(data_source.id.clone());
            if data_source
                .binding
                .as_ref()
                .map(AbsoluteBindingAddress::as_str)
                == Some("read_now")
            {
                DataSourceValue::read(State::existing(
                    data_source.id.clone(),
                    HashMap::from([(
                        "names".to_string(),
                        Value::Concrete(ConcreteValue::List(Vec::new())),
                    )]),
                ))
            } else {
                DataSourceValue::deferred_to_apply(Vec::new())
            }
        });

        let expected_ids = data_sources
            .iter()
            .map(|data_source| data_source.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(visited, expected_ids);
        assert_eq!(values.iter().count(), 2);
        assert_eq!(values.read_states().count(), 1);
        assert!(matches!(
            values.iter().nth(1).map(|(_, value)| value),
            Some(DataSourceValue::DeferredToApply(_))
        ));
    }

    #[test]
    fn fallible_construction_never_returns_a_partial_collection() {
        let data_sources = [data_source("one"), data_source("two")];
        let result = DataSourceValues::try_from_data_sources(&data_sources, |data_source| {
            if data_source
                .binding
                .as_ref()
                .map(AbsoluteBindingAddress::as_str)
                == Some("two")
            {
                Err("second query failed")
            } else {
                Ok(DataSourceValue::deferred_to_apply(Vec::new()))
            }
        });

        crate::assert_differ_eq!(result, Err("second query failed"));
    }

    #[test]
    fn pre_apply_read_merge_updates_deferred_outcome_in_place() {
        let data_sources = [data_source("read_now"), data_source("read_later")];
        let deferred = UnresolvedDataSourceInput {
            attribute: "name_regex".to_string(),
            paths: vec![AccessPath::new("producer", "name").resolve_root(&RootScope::new())],
            bindings: vec![absolute_binding("producer")],
            unknowns: Vec::new(),
            diagnostic_scope: crate::resource::DiagnosticScope::Public,
        };
        let mut values = DataSourceValues::from_data_sources(&data_sources, |data_source| {
            if data_source
                .binding
                .as_ref()
                .map(AbsoluteBindingAddress::as_str)
                == Some("read_now")
            {
                DataSourceValue::read(State::existing(data_source.id.clone(), HashMap::new()))
            } else {
                DataSourceValue::deferred_to_apply(vec![deferred.clone()])
            }
        });
        let read_state = State::existing(
            data_sources[1].id.clone(),
            HashMap::from([(
                "names".to_string(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("resolved".into()),
                )])),
            )]),
        );

        values
            .merge_read_states(&HashMap::from([(
                data_sources[1].id.clone(),
                read_state.clone(),
            )]))
            .expect("a pre-apply read must update its configured outcome");

        crate::assert_differ_eq!(
            values
                .read_states()
                .find_map(|(id, state)| (id == &data_sources[1].id).then_some(state)),
            Some(&read_state)
        );
        assert_eq!(values.read_states().count(), 2);
    }

    #[test]
    fn read_state_merge_rejects_an_unknown_data_source() {
        let data_sources = [data_source("read_now"), data_source("read_later")];
        let mut values = DataSourceValues::from_data_sources(&data_sources, |data_source| {
            if data_source
                .binding
                .as_ref()
                .map(AbsoluteBindingAddress::as_str)
                == Some("read_now")
            {
                DataSourceValue::read(State::not_found(data_source.id.clone()))
            } else {
                DataSourceValue::deferred_to_apply(Vec::new())
            }
        });
        let unexpected = data_source("unexpected").id;

        assert_eq!(
            values.merge_read_states(&HashMap::from([(
                unexpected.clone(),
                State::not_found(unexpected.clone()),
            )])),
            Err(DataSourceReadStateMergeError::Unexpected(unexpected)),
        );
        assert_eq!(values.read_states().count(), 1);
    }

    #[test]
    fn executable_values_preserve_read_and_deferred_outcomes() {
        let data_sources = [data_source("read_now"), data_source("read_later")];
        let deferred = UnresolvedDataSourceInput {
            attribute: "name_regex".to_string(),
            paths: vec![AccessPath::new("producer", "name").resolve_root(&RootScope::new())],
            bindings: vec![absolute_binding("producer")],
            unknowns: Vec::new(),
            diagnostic_scope: crate::resource::DiagnosticScope::Public,
        };
        let values = DataSourceValues::from_data_sources(&data_sources, |data_source| {
            if data_source.id == data_sources[0].id {
                DataSourceValue::read(State::existing(data_source.id.clone(), HashMap::new()))
            } else {
                DataSourceValue::deferred_to_apply(vec![deferred.clone()])
            }
        });

        let executable = values
            .clone()
            .into_executable()
            .expect("read and deferred outcomes are executable");

        assert!(
            executable
                .to_values()
                .read_states_map()
                .contains_key(&data_sources[0].id)
        );
        assert_eq!(
            executable.deferred_inputs(&data_sources[1].id),
            Some(std::slice::from_ref(&deferred)),
        );
        crate::assert_differ_eq!(executable.to_values(), values.into_value_snapshot());
    }

    #[test]
    fn deferred_read_slot_requires_a_configured_deferred_outcome() {
        let data_sources = [data_source("read_now"), data_source("read_later")];
        let values = DataSourceValues::from_data_sources(&data_sources, |source| {
            if source.id == data_sources[0].id {
                DataSourceValue::read(State::not_found(source.id.clone()))
            } else {
                DataSourceValue::deferred_to_apply(Vec::new())
            }
        })
        .into_executable()
        .expect("read and deferred outcomes are executable");

        assert!(
            values
                .deferred_read_slot(&data_source("unconfigured").id)
                .is_none()
        );
        assert!(values.deferred_read_slot(&data_sources[0].id).is_none());
        assert!(values.deferred_read_slot(&data_sources[1].id).is_some());
    }

    #[test]
    fn record_read_updates_only_its_slot() {
        let data_sources = [
            data_source("read_now"),
            data_source("read_later"),
            data_source("still_deferred"),
        ];
        let mut values = DataSourceValues::from_data_sources(&data_sources, |source| {
            if source.id == data_sources[0].id {
                DataSourceValue::read(State::not_found(source.id.clone()))
            } else {
                DataSourceValue::deferred_to_apply(Vec::new())
            }
        })
        .into_executable()
        .expect("read and deferred outcomes are executable");
        let before = values.to_values();
        let slot = values
            .deferred_read_slot(&data_sources[1].id)
            .expect("the configured deferred read has a slot");
        let read_state = State::existing(
            data_sources[1].id.clone(),
            HashMap::from([(
                "names".to_string(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("resolved".into()),
                )])),
            )]),
        );

        values.record_read(slot, read_state.clone());

        let after = values.to_values();
        assert_eq!(after.iter().count(), data_sources.len());
        for ((source, value), (previous_source, previous_value)) in after.iter().zip(before.iter())
        {
            crate::assert_differ_eq!(source, previous_source);
            if source.id == data_sources[1].id {
                crate::assert_differ_eq!(value, &DataSourceValue::read(read_state.clone()));
            } else {
                crate::assert_differ_eq!(value, previous_value);
            }
        }
        assert!(values.deferred_read_slot(&data_sources[1].id).is_none());
        assert!(values.has_deferred_reads());

        let slot = values
            .deferred_read_slot(&data_sources[2].id)
            .expect("the remaining deferred read has a slot");
        values.record_read(slot, State::not_found(data_sources[2].id.clone()));

        assert!(!values.has_deferred_reads());
    }

    #[test]
    fn blocked_outcome_cannot_become_executable() {
        let data_sources = [data_source("blocked")];
        let values = DataSourceValues::from_data_sources(&data_sources, |_| {
            DataSourceValue::blocked_by_plan_error()
        });

        let error = values
            .into_executable()
            .expect_err("a plan-error-blocked read must not cross the executor boundary");

        assert_eq!(
            error,
            BlockedDataSourceValuesError {
                blocked: vec![data_sources[0].id.clone()],
            }
        );
    }
}
