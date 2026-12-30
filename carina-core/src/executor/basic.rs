//! Single-effect execution: Create, Update, Delete dispatch, resource resolution,
//! Secret unwrapping, and post-apply binding updates.

#[cfg(test)]
use crate::provider::HostPartialReadDiagnostic as PartialReadDiagnostic;
use crate::provider_call_time::{ProviderCallTime, measure};
use std::collections::{HashMap, HashSet};

use super::scheduler::PreparedResume;
use crate::binding_index::{
    AppliedOperation, BindingCompleteness, BindingOperation, PartialReadBack, ResolvedBindings,
    SecretPreservingAttributes,
};
use crate::differ::secret_grafted_comparison_view;
use crate::effect::{DeletedInstanceKey, Effect};
use crate::executor::provider_ready::{
    CheckInput, DataSourceCheckInput, ProviderPreparationContext, ResolvedCheckInput,
    ResourceCheckInput, managed_update_schema, prepare_provider_ready_resource_after_resolution,
};
use crate::managed_read::read_managed_resource;
use crate::provider::{
    AppliedIdentifier, CreateRequest, HostCompletedResume, HostCreateFailureKind,
    HostPartialReadDiagnostic, HostPartialResume, HostProvider, HostResumeFailureKind,
    HostResumeOutcomeKind, ProviderReadyResource, ProviderRouter, ReadBackEnd, UpdateRequest,
};
use crate::replacement::ScheduledBasicEffect;
use crate::resolver::resolve_required_ref_value;
#[cfg(test)]
use crate::resource::Resource;
use crate::resource::SameContent;
use crate::resource::{
    AbsoluteBindingAddress, ApplyTimeUnknown, ConcreteValue, Current, DataSource, DeferredValue,
    DiagnosticPath, DiagnosticScope, ReferencePath, ResourceId, SnapshotState as State, Value,
};
use crate::value::{SerializationContext, SerializationError};

use super::wait::{InFlightStart, StartedEffect};
use super::{
    AcceptedRequest, Applied, EffectFailureKind, ExecutionAccumulator, ExecutionCheckpointSink,
    ExecutionEvent, ExecutionObserver, ProgressCounter, ReportedError,
};

pub(super) struct CompletedEffect {
    state: Box<State>,
    request: AcceptedRequest,
}

/// Result of executing a basic effect (Create, Update, or Delete).
///
/// This is the shared result type used by `execute_basic_effect` to avoid
/// duplicating effect dispatch logic across sequential and phased paths.
pub(super) enum BasicEffectResult {
    Success {
        completed: CompletedEffect,
        resource_id: ResourceId,
        binding: Option<AbsoluteBindingAddress>,
    },
    PartialSuccess {
        completed: CompletedEffect,
        resource_id: ResourceId,
        diagnostic: HostPartialReadDiagnostic,
        read_back_end: ReadBackEnd,
        binding: Option<AbsoluteBindingAddress>,
    },
    Failure {
        failure: EffectFailureKind,
        refresh: Option<(ResourceId, AppliedIdentifier)>,
    },
    ResumeSuccess {
        completed: HostCompletedResume,
        resource_id: ResourceId,
        binding: Option<AbsoluteBindingAddress>,
    },
    ResumePartialSuccess {
        partial: HostPartialResume,
        resource_id: ResourceId,
        binding: Option<AbsoluteBindingAddress>,
    },
    ClassifiedFailure {
        failure: EffectFailureKind,
        recovery: Option<Box<crate::plan::PlanError>>,
        resource_id: ResourceId,
        applied: Applied,
    },
    Deleted {
        instance_key: DeletedInstanceKey,
    },
}

/// Terminal ownership outcome of a processed provider mutation.
///
/// In particular, `Deleted` is produced only after the provider delete has
/// succeeded, so schedulers can release current-state identity ownership
/// without inferring success from effect shape or completion timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BasicEffectCompletion {
    Succeeded,
    Failed,
    Deleted,
    Interrupted,
}

/// A completed basic operation, including a create that never received its
/// record-write proof. Only the started variant owns a terminal-event token.
pub(super) enum StartedBasicEffectResult<'a, S> {
    Started {
        started: StartedEffect<'a, S>,
        duration: ProviderCallTime,
        outcome: Box<BasicEffectResult>,
    },
    NotSent {
        effect: Effect<S>,
        observer: &'a dyn ExecutionObserver<S>,
        counter: ProgressCounter,
        reason: CreateNotSentReason,
    },
}

pub(super) enum CreateNotSentReason {
    Interrupted,
    WriteFailed(EffectFailureKind),
}

impl<'a, S> StartedBasicEffectResult<'a, S> {
    fn new(
        started: StartedEffect<'a, S>,
        duration: ProviderCallTime,
        outcome: BasicEffectResult,
    ) -> Self {
        Self::Started {
            started,
            duration,
            outcome: Box::new(outcome),
        }
    }

    fn not_sent(
        effect: Effect<S>,
        observer: &'a dyn ExecutionObserver<S>,
        counter: ProgressCounter,
        reason: CreateNotSentReason,
    ) -> Self {
        Self::NotSent {
            effect,
            observer,
            counter,
            reason,
        }
    }
}

/// Mutable execution state shared across effect processing.
///
/// Groups the counters, result maps, and binding state that are threaded
/// through every call to `process_basic_result`, reducing parameter count.
pub(super) struct ExecutionState<'a, S> {
    pub(super) schemas: &'a crate::schema::SchemaRegistry,
    pub(super) idx: usize,
    pub(super) accumulator: &'a mut ExecutionAccumulator<S>,
    pub(super) failed_indices: &'a mut std::collections::HashSet<usize>,
    pub(super) pending_refreshes: &'a mut HashMap<ResourceId, AppliedIdentifier>,
}

/// Queue a state refresh for a resource after a failed operation.
pub(super) fn queue_state_refresh(
    pending_refreshes: &mut HashMap<ResourceId, AppliedIdentifier>,
    id: &ResourceId,
    identifier: &AppliedIdentifier,
) {
    pending_refreshes.insert(id.clone(), identifier.clone());
}

/// Refresh states for resources whose operations failed.
pub(super) async fn refresh_pending_states<S: Clone>(
    provider: &dyn HostProvider,
    accumulator: &mut ExecutionAccumulator<S>,
    pending_refreshes: &HashMap<ResourceId, AppliedIdentifier>,
    observer: &dyn ExecutionObserver<S>,
    checkpoint_sink: &ExecutionCheckpointSink<S>,
) {
    if pending_refreshes.is_empty() {
        return;
    }

    observer.on_event(&ExecutionEvent::RefreshStarted);

    let mut refreshes: Vec<_> = pending_refreshes.iter().collect();
    refreshes.sort_by_key(|(left_id, _)| left_id.to_string());
    for (id, identifier) in refreshes {
        match read_managed_resource(provider, id, identifier).await {
            Ok(outcome) => {
                observer.on_event(&ExecutionEvent::RefreshSucceeded { id });
                accumulator.mutate(|result| {
                    result.managed_current.insert(
                        id.clone(),
                        Current::from_snapshot(outcome.clone().into_state()),
                    );
                    result.recovery_reads.insert(id.clone(), outcome);
                });
            }
            Err(error) => {
                observer.on_event(&ExecutionEvent::RefreshFailed { id, error: &error });
                accumulator.mutate(|result| {
                    result.failed_refreshes.insert(id.clone());
                });
            }
        }
        accumulator.publish_if_dirty(checkpoint_sink);
    }
}

fn authored_requires_resolution(
    knowledge: Result<
        crate::resource::knowledge::Classification<'_>,
        crate::resource::knowledge::KnowledgeError,
    >,
) -> bool {
    match knowledge {
        Ok(crate::resource::knowledge::Classification::Known(_)) => false,
        Ok(
            crate::resource::knowledge::Classification::ShapeKnown(_)
            | crate::resource::knowledge::Classification::Pending(_)
            | crate::resource::knowledge::Classification::Failed(_),
        )
        | Err(_) => true,
    }
}

/// Resolve a resource's attributes using the current bindings.
/// Secret values are unwrapped so the provider receives the plain inner value.
///
/// Any attribute that still contains a `Value::Deferred(ResourceRef|
/// BindingRef|Interpolation|FunctionCall)` after resolution is rejected
/// here — pre-#3032 the executor passed such values straight through
/// to the provider, where the WASM serializer surfaced them as a
/// generic "cannot serialize at WASM provider boundary" error with no
/// hint about *why* the reference was unresolved.
///
/// The fail-fast happens at the executor seam rather than at the WASM
/// boundary so the error names the attribute and points the user at
/// `wait` as the synchronization mechanism for upstream attributes
/// that populate asynchronously (ACM `domain_validation_options`,
/// CloudFront `domain_name`, etc.).
pub(super) async fn resolve_resource<S: Clone>(
    input: Result<ResourceCheckInput<S>, String>,
    context: &ProviderPreparationContext<'_>,
) -> Result<(ProviderReadyResource, SecretPreservingAttributes), EffectFailureKind> {
    let bindings = context.bindings();
    let input = input.map_err(EffectFailureKind::message)?;
    let checked = match input {
        CheckInput::Authored(source) => {
            let mut resolved = source.clone();
            for (key, expr) in &source.attributes {
                let resolved_value =
                    resolve_required_ref_value(expr, bindings, context.type_checks())
                        .map_err(EffectFailureKind::execution)?;
                assert_resolved_write_attribute(&resolved_value, key, bindings)
                    .map_err(|error| EffectFailureKind::Execution { error })?;
                resolved.attributes.insert(key.clone(), resolved_value);
            }
            ResolvedCheckInput::authored(resolved)
        }
        CheckInput::PlanNormalized {
            resolved: target,
            authored: source,
        } => {
            let mut resolved = target.clone();
            let mut validation_attributes = source.resolved_attributes();
            let mut apply_resolved_attributes = HashSet::new();
            for (key, target_expr) in &target.attributes {
                let source_expr = source.attributes.get(key);
                let resolves_at_apply = source_expr.is_some_and(|value| {
                    authored_requires_resolution(
                        value
                            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                            .map(|proof| proof.into_classification()),
                    )
                });
                let expr = source_expr
                    .filter(|_| resolves_at_apply)
                    .unwrap_or(target_expr);
                let resolved_value =
                    resolve_required_ref_value(expr, bindings, context.type_checks())
                        .map_err(EffectFailureKind::execution)?;
                assert_resolved_write_attribute(&resolved_value, key, bindings)
                    .map_err(|error| EffectFailureKind::Execution { error })?;
                if resolves_at_apply {
                    validation_attributes.insert(key.clone(), resolved_value.clone());
                    apply_resolved_attributes.insert(key.clone());
                }
                resolved.attributes.insert(key.clone(), resolved_value);
            }
            for (key, source_expr) in &source.attributes {
                if target.attributes.contains_key(key) {
                    continue;
                }
                let resolved_value =
                    resolve_required_ref_value(source_expr, bindings, context.type_checks())
                        .map_err(EffectFailureKind::execution)?;
                assert_resolved_write_attribute(&resolved_value, key, bindings)
                    .map_err(|error| EffectFailureKind::Execution { error })?;
                if authored_requires_resolution(
                    source_expr
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification()),
                ) {
                    validation_attributes.insert(key.clone(), resolved_value.clone());
                    apply_resolved_attributes.insert(key.clone());
                }
                resolved.attributes.insert(key.clone(), resolved_value);
            }
            ResolvedCheckInput::plan_normalized(
                resolved,
                validation_attributes,
                apply_resolved_attributes,
            )
        }
    };
    let resolved_secret_shapes = checked.value().resolved_attributes();
    let provider_ready = prepare_provider_ready_resource_after_resolution(checked, context)
        .await
        .map_err(EffectFailureKind::execution)?;
    let provider_values = provider_ready.as_resource().resolved_attributes();
    let resolved_desired_attributes =
        SecretPreservingAttributes::from_provider_values(&resolved_secret_shapes, &provider_values);
    Ok((provider_ready, resolved_desired_attributes))
}

pub(super) fn resolve_data_source<S: Clone>(
    input: Result<DataSourceCheckInput<S>, String>,
    context: &ProviderPreparationContext<'_>,
) -> Result<
    ResolvedCheckInput<
        DataSource<S, crate::resource::NoPlaceholder, crate::resource::AbsoluteBindingAddress, ()>,
    >,
    ReportedError,
> {
    let bindings = context.bindings();
    let checked = match input.map_err(ReportedError::message)? {
        CheckInput::Authored(source) => {
            let mut resolved = source.clone();
            for (key, expr) in &source.attributes {
                let resolved_value =
                    resolve_required_ref_value(expr, bindings, context.type_checks())
                        .map_err(ReportedError::new)?;
                assert_known_attribute(&resolved_value, key, bindings)?;
                resolved.attributes.insert(key.clone(), resolved_value);
            }
            ResolvedCheckInput::authored(resolved)
        }
        CheckInput::PlanNormalized {
            resolved: target,
            authored: source,
        } => {
            let mut resolved = target.clone();
            let mut validation_attributes = crate::resource::attrs_to_hashmap(&source.attributes);
            let mut apply_resolved_attributes = HashSet::new();
            for (key, target_expr) in &target.attributes {
                let source_expr = source.attributes.get(key);
                let resolves_at_apply = source_expr.is_some_and(|value| {
                    authored_requires_resolution(
                        value
                            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                            .map(|proof| proof.into_classification()),
                    )
                });
                let expr = source_expr
                    .filter(|_| resolves_at_apply)
                    .unwrap_or(target_expr);
                let resolved_value =
                    resolve_required_ref_value(expr, bindings, context.type_checks())
                        .map_err(ReportedError::new)?;
                assert_known_attribute(&resolved_value, key, bindings)?;
                if resolves_at_apply {
                    validation_attributes.insert(key.clone(), resolved_value.clone());
                    apply_resolved_attributes.insert(key.clone());
                }
                resolved.attributes.insert(key.clone(), resolved_value);
            }
            for (key, source_expr) in &source.attributes {
                if target.attributes.contains_key(key) {
                    continue;
                }
                let resolved_value =
                    resolve_required_ref_value(source_expr, bindings, context.type_checks())
                        .map_err(ReportedError::new)?;
                assert_known_attribute(&resolved_value, key, bindings)?;
                if authored_requires_resolution(
                    source_expr
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification()),
                ) {
                    validation_attributes.insert(key.clone(), resolved_value.clone());
                    apply_resolved_attributes.insert(key.clone());
                }
                resolved.attributes.insert(key.clone(), resolved_value);
            }
            ResolvedCheckInput::plan_normalized(
                resolved,
                validation_attributes,
                apply_resolved_attributes,
            )
        }
    };
    Ok(checked)
}

#[cfg(test)]
pub(super) fn resolved_resource(
    resource: Resource,
) -> Result<crate::resource::ResolvedResource, SerializationError> {
    crate::resource::assert_resource_known_for_apply(
        &resource,
        &crate::resource::knowledge::KnowledgeContext::apply(&ResolvedBindings::default()),
    )?;
    Ok(crate::resource::ResolvedResource::new(
        resource.with_dependency_phase(()),
    ))
}

/// Reject a resolved attribute value that still carries an unresolved
/// `Deferred` payload (carina#3032).
///
/// Walks `List` / `Map` containers so a chained `[idx].field` ref
/// hidden inside `resource_records = [cert.dvo[0].rrv]` is caught.
/// `Secret` is peeled and recursed — secret-tagged refs still need to
/// be resolved before reaching the provider (the executor unwraps
/// secrets just downstream of this check).
///
#[derive(Debug, thiserror::Error)]
#[error("Attribute '{attribute}' could not be resolved: {error}")]
struct AttributeKnowledgeError {
    attribute: String,
    error: crate::resource::knowledge::KnowledgeError,
}
fn knowledge_attribute_diagnostic(
    attribute: &str,
    error: crate::resource::knowledge::KnowledgeError,
) -> ReportedError {
    ReportedError::new(AttributeKnowledgeError {
        attribute: attribute.to_owned(),
        error,
    })
}

// Reference resolution must finish before resource preparation. A direct
// producer intent waits for the mandatory materialization inside that boundary;
// all other deferred inputs still fail the existing knowledge check here.
fn assert_resolved_write_attribute(
    value: &Value,
    attribute_key: &str,
    bindings: &ResolvedBindings,
) -> Result<(), ReportedError> {
    match value {
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(_))) => Ok(()),
        _ => assert_known_attribute(value, attribute_key, bindings),
    }
}

fn assert_known_attribute(
    value: &Value,
    attribute_key: &str,
    bindings: &ResolvedBindings,
) -> Result<(), ReportedError> {
    let knowledge = value
        .knowledge(&crate::resource::knowledge::KnowledgeContext::apply(
            bindings,
        ))
        .map_err(|error| {
            let error = knowledge_attribute_diagnostic(attribute_key, error);
            if matches!(value, Value::Deferred(DeferredValue::Secret(_))) {
                error.with_public_context(super::PublicReportContext::SecretAttribute {
                    attribute: attribute_key.to_owned(),
                })
            } else {
                error
            }
        })?;
    crate::resource::knowledge::KnownValue::from_apply(knowledge)
        .map(|_| ())
        .map_err(|error| {
            unresolved_attribute_diagnostic(value, attribute_key, bindings)
                .unwrap_or_else(|| knowledge_attribute_diagnostic(attribute_key, error))
        })
}

// This formatter selects an established diagnostic after the proof gate
// rejects a value. None describes a known diagnostic leaf; it never admits it.
fn unresolved_attribute_diagnostic(
    value: &Value,
    attribute_key: &str,
    bindings: &ResolvedBindings,
) -> Option<ReportedError> {
    match value {
        Value::Deferred(DeferredValue::ProviderFunction(_)) => None,
        Value::Concrete(ConcreteValue::List(items)) => items
            .iter()
            .find_map(|item| unresolved_attribute_diagnostic(item, attribute_key, bindings)),
        Value::Concrete(ConcreteValue::Map(items)) => items
            .values()
            .find_map(|item| unresolved_attribute_diagnostic(item, attribute_key, bindings)),
        Value::Deferred(DeferredValue::Secret(inner)) => inner
            .value()
            .try_inspect(|value| {
                match unresolved_attribute_diagnostic(value, attribute_key, bindings) {
                    Some(error) => Err(error),
                    None => Ok(()),
                }
            })
            .err()
            .map(|error| {
                error.with_public_context(super::PublicReportContext::SecretAttribute {
                    attribute: attribute_key.to_owned(),
                })
            }),
        Value::Deferred(DeferredValue::Placeholder(never)) => match *never {},
        Value::Deferred(DeferredValue::ModuleIf(_)) => Some(ReportedError::message(format!(
            "Attribute '{}' contains an unresolved module-template conditional",
            attribute_key
        ))),

        Value::Deferred(DeferredValue::ResourceRef { path }) => Some(unresolved_binding_message(
            attribute_key,
            UnresolvedSite::Ref {
                path: path.to_dot_string(),
            },
            Some(
                crate::resource::DiagnosticScope::Public.path(ReferencePath::Access(path.clone())),
            ),
            bindings,
            value,
        )),
        Value::Deferred(DeferredValue::BindingRef { binding }) => Some(unresolved_binding_message(
            attribute_key,
            UnresolvedSite::Ref {
                path: binding.to_string(),
            },
            Some(
                crate::resource::DiagnosticScope::Public
                    .path(ReferencePath::Binding(binding.clone())),
            ),
            bindings,
            value,
        )),
        Value::Deferred(DeferredValue::Coalesce { .. }) => {
            Some(ReportedError::new(SerializationError::UnresolvedCoalesce {
                context: SerializationContext::WasmBoundary,
            }))
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(_)) => {
            let leaf = pick_unresolved_binding_for_diagnostic(value, bindings);
            Some(unresolved_binding_message(
                attribute_key,
                UnresolvedSite::IntegerArithmetic {
                    expression: crate::value::format_value(value),
                },
                leaf,
                bindings,
                value,
            ))
        }
        Value::Deferred(DeferredValue::Interpolation(_)) => {
            let leaf = pick_unresolved_binding_for_diagnostic(value, bindings);
            Some(unresolved_binding_message(
                attribute_key,
                UnresolvedSite::Interpolation,
                leaf,
                bindings,
                value,
            ))
        }
        Value::Deferred(
            DeferredValue::FunctionCall { name, .. } | DeferredValue::Unavailable { name, .. },
        ) => {
            let leaf = pick_unresolved_binding_for_diagnostic(value, bindings);
            Some(unresolved_binding_message(
                attribute_key,
                UnresolvedSite::FunctionCall {
                    name: name.to_string(),
                },
                leaf,
                bindings,
                value,
            ))
        }
        Value::Deferred(DeferredValue::ResolvedFunctionCall { function, .. }) => {
            let leaf = pick_unresolved_binding_for_diagnostic(value, bindings);
            Some(unresolved_binding_message(
                attribute_key,
                UnresolvedSite::FunctionCall {
                    name: function.name.clone(),
                },
                leaf,
                bindings,
                value,
            ))
        }
        Value::Deferred(DeferredValue::Access(_)) => {
            let leaf = pick_unresolved_binding_for_diagnostic(value, bindings);
            Some(unresolved_binding_message(
                attribute_key,
                UnresolvedSite::Access {
                    expression: crate::value::format_value(value),
                },
                leaf,
                bindings,
                value,
            ))
        }
        Value::Deferred(DeferredValue::Unknown(reason)) => {
            Some(ReportedError::new(SerializationError::UnknownNotAllowed {
                reason: Box::new(reason.clone()),
                context: SerializationContext::WasmBoundary,
            }))
        }
        Value::Concrete(ConcreteValue::String(_))
        | Value::Concrete(ConcreteValue::EnumIdentifier(_))
        | Value::Concrete(ConcreteValue::CanonicalEnum(_))
        | Value::Concrete(ConcreteValue::Int(_))
        | Value::Concrete(ConcreteValue::Float(_))
        | Value::Concrete(ConcreteValue::Bool(_))
        | Value::Concrete(ConcreteValue::Duration(_))
        | Value::Concrete(ConcreteValue::StringList(_)) => None,
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

enum UnresolvedSite {
    Ref { path: String },
    IntegerArithmetic { expression: String },
    Interpolation,
    FunctionCall { name: String },
    Access { expression: String },
}

fn unresolved_binding_message(
    attribute_key: &str,
    site: UnresolvedSite,
    referenced_path: Option<DiagnosticPath>,
    bindings: &ResolvedBindings,
    referenced_value: &Value,
) -> ReportedError {
    let opener = match &site {
        UnresolvedSite::Ref { path } => format!(
            "attribute `{attribute_key}` references `{path}` which has not been published yet by the upstream binding."
        ),
        UnresolvedSite::IntegerArithmetic { expression } => format!(
            "attribute `{attribute_key}` contains integer arithmetic `{expression}` that did not fully resolve at apply time."
        ),
        UnresolvedSite::Interpolation => format!(
            "attribute `{attribute_key}` contains an interpolation that did not fully resolve at apply time."
        ),
        UnresolvedSite::FunctionCall { name } => format!(
            "attribute `{attribute_key}` calls function `{name}()` whose arguments did not fully resolve at apply time."
        ),
        UnresolvedSite::Access { expression } => format!(
            "attribute `{attribute_key}` contains access expression `{expression}` that did not fully resolve at apply time."
        ),
    };

    if referenced_path
        .as_ref()
        .is_some_and(DiagnosticPath::is_secret)
    {
        return ReportedError::message(format!(
            "{opener} {}",
            crate::resource::INSIDE_SECRET_MESSAGE
        ));
    }
    let referenced_binding = referenced_path
        .as_ref()
        .map(|path| path.render(|path| path.as_ref().binding().to_string(), String::new))
        .unwrap_or_default();

    if let Some(message) = referenced_path.as_ref().and_then(|path| path.render(
        |path| match path.as_ref() {
            crate::resource::ReferencePathRef::Access(path) if bindings.reference_was_withheld(path) => {
                let target = match bindings.source(path.binding()) {
                    Some(crate::binding_index::BindingValueSource::WaitAlias { target, .. }) => target.as_str(),
                    _ => path.binding(),
                };
                Some(format!(
                    "attribute `{attribute_key}` cannot use `{}`: `{target}.{}` held a secret in the last apply and the provider may still hold it, \
                     and the configuration of `{target}` gives no value at this path. Write the value in the configuration of `{target}`, \
                     or remove this reference.", path.to_dot_string(), path.attribute(),
                ))
            },
            _ => None,
        },
        || None,
    )) {
        return ReportedError::message(message);
    }

    let partial = match bindings.completeness(&referenced_binding) {
        Some(BindingCompleteness::PartialReadBack(partial)) => {
            let mut references_missing_attribute = false;
            referenced_value.visit_resource_refs(&mut |path, _usage| {
                references_missing_attribute |=
                    path.binding_key().matches_name(&referenced_binding)
                        && partial.attribute_key_is_missing(&path.attribute_key());
            });
            references_missing_attribute.then_some(partial)
        }
        _ => None,
    };
    let remediation = match partial {
        Some(partial) if partial.end() == ReadBackEnd::HostDeadline =>
        {
            format!(
                "`{referenced_binding}` was {} but its read-back did not complete within the configured budget: {}. \
                 The value will be filled on the next apply or refresh.",
                partial.operation().past_tense(),
                partial.reason(),
            )
        }
        Some(partial) => format!(
            "`{referenced_binding}` was {}, but the read-back was incomplete: {}; \
             the value will be filled on the next apply or refresh.",
            partial.operation().past_tense(),
            partial.reason(),
        ),
        _ => match bindings.source(&referenced_binding) {
            Some(crate::binding_index::BindingValueSource::Upstream) => format!(
                "Binding `{referenced_binding}` comes from an `upstream_state` block, but the referenced export is not present in the upstream's saved state. \
                 Apply the upstream stack first, then re-run apply here. \
                 A `wait` block cannot be used here — `wait` only synchronizes on attributes of managed resources in this configuration."
            ),
            _ => "At least one referenced binding has not been published yet; add a `wait` block on the upstream binding to synchronize before downstream resources read it.".to_string(),
        },
    };

    ReportedError::message(format!("{opener} {remediation}"))
}

fn collect_unresolved_bindings<'a>(
    value: &'a Value,
    scope: DiagnosticScope,
    out: &mut Vec<(&'a str, DiagnosticPath)>,
) {
    use crate::resource::InterpolationPart;
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => out.push((
            path.binding(),
            scope.path(ReferencePath::Access(path.clone())),
        )),
        Value::Deferred(DeferredValue::BindingRef { binding }) => out.push((
            binding.as_str(),
            scope.path(ReferencePath::Binding(binding.clone())),
        )),
        Value::Deferred(DeferredValue::Secret(inner)) => {
            inner.visit_plaintext_reference_inventory(|value, scope| {
                collect_unresolved_bindings(value, scope, out)
            })
        }
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            deferred
                .values()
                .into_iter()
                .for_each(|value| collect_unresolved_bindings(value, scope, out));
        }

        Value::Deferred(DeferredValue::Interpolation(parts)) => {
            for p in parts {
                if let InterpolationPart::Expr(v) = p {
                    collect_unresolved_bindings(v, scope, out);
                }
            }
        }
        Value::Deferred(
            DeferredValue::FunctionCall { args, .. }
            | DeferredValue::Unavailable { args, .. }
            | DeferredValue::ResolvedFunctionCall { args, .. },
        ) => {
            for a in args {
                collect_unresolved_bindings(a.walker_value(), scope, out);
            }
        }
        Value::Deferred(DeferredValue::Access(access)) => {
            collect_unresolved_bindings(access.base(), scope, out)
        }
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            collect_unresolved_bindings(value, scope, out);
            collect_unresolved_bindings(default, scope, out);
        }
        Value::Deferred(DeferredValue::IntegerArithmetic(expression)) => {
            collect_unresolved_bindings(expression.lhs(), scope, out);
            collect_unresolved_bindings(expression.rhs(), scope, out);
        }
        Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_)) => {}
        Value::Deferred(DeferredValue::Placeholder(never)) => match *never {},
        Value::Concrete(ConcreteValue::List(items)) => {
            for v in items {
                collect_unresolved_bindings(v, scope, out);
            }
        }
        Value::Concrete(ConcreteValue::Map(map)) => {
            for v in map.values() {
                collect_unresolved_bindings(v, scope, out);
            }
        }
        Value::Concrete(ConcreteValue::String(_))
        | Value::Concrete(ConcreteValue::EnumIdentifier(_))
        | Value::Concrete(ConcreteValue::CanonicalEnum(_))
        | Value::Concrete(ConcreteValue::Int(_))
        | Value::Concrete(ConcreteValue::Float(_))
        | Value::Concrete(ConcreteValue::Bool(_))
        | Value::Concrete(ConcreteValue::Duration(_))
        | Value::Concrete(ConcreteValue::StringList(_)) => {}
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

fn pick_unresolved_binding_for_diagnostic(
    value: &Value,
    bindings: &ResolvedBindings,
) -> Option<DiagnosticPath> {
    let mut names = Vec::new();
    collect_unresolved_bindings(value, DiagnosticScope::Public, &mut names);
    names
        .iter()
        .find(|(_, path)| {
            path.render(
                |path| match path.as_ref() {
                    crate::resource::ReferencePathRef::Access(path) => {
                        bindings.reference_was_withheld(path)
                    }
                    _ => false,
                },
                || false,
            )
        })
        .or_else(|| {
            names.iter().find(|(name, _)| {
                matches!(
                    bindings.source(name),
                    Some(crate::binding_index::BindingValueSource::Upstream)
                )
            })
        })
        .or_else(|| names.first())
        .map(|(_, path)| path.clone())
}

/// Process a `BasicEffectResult` by updating shared execution state.
///
/// This helper is used by both sequential and phased execution paths to avoid
/// duplicating the result-processing logic for Create/Update/Delete effects.
pub(super) fn process_basic_result<S: Clone>(
    result: StartedBasicEffectResult<'_, S>,
    exec: &mut ExecutionState<'_, S>,
) -> BasicEffectCompletion {
    let (started, duration, outcome) = match result {
        StartedBasicEffectResult::Started {
            started,
            duration,
            outcome,
        } => (started, duration, outcome),
        StartedBasicEffectResult::NotSent {
            effect,
            observer,
            counter,
            reason,
        } => {
            let completion = counter.emit_terminal(|progress| match reason {
                CreateNotSentReason::Interrupted => {
                    observer.on_event(&ExecutionEvent::EffectSkipped {
                        effect: &effect,
                        reason: super::wait::SKIP_REASON_CANCELLED,
                        progress,
                    });
                    exec.accumulator.mutate(|result| result.skip_count += 1);
                    BasicEffectCompletion::Interrupted
                }
                CreateNotSentReason::WriteFailed(failure) => {
                    super::record_effect_failure(
                        exec.accumulator,
                        observer,
                        &effect,
                        failure,
                        super::FailureEventContext {
                            recovery: None,
                            duration: ProviderCallTime::not_called(),
                            progress,
                        },
                    );
                    BasicEffectCompletion::Failed
                }
            });
            exec.failed_indices.insert(exec.idx);
            return completion;
        }
    };
    let idx = exec.idx;
    let schemas = exec.schemas;
    let failed_indices = &mut *exec.failed_indices;
    let pending_refreshes = &mut *exec.pending_refreshes;
    match *outcome {
        BasicEffectResult::Success {
            completed,
            resource_id,
            binding,
        } => {
            started.succeeded(Some(&completed.state), duration);
            let CompletedEffect { state, request } = completed;
            exec.accumulator.mutate(|accumulated| {
                accumulated.success_count += 1;
                accumulated.bindings.record_applied(
                    binding.as_ref().map(|binding| binding.as_str()),
                    request.resolved_desired_attributes(),
                    &state,
                    BindingCompleteness::Complete,
                    schemas,
                    request.binding_operation(),
                );
            });
            let state = *state;
            exec.accumulator.insert_published(
                resource_id,
                Applied::Complete {
                    state: state.clone(),
                    request,
                },
                &state,
            );
            BasicEffectCompletion::Succeeded
        }
        BasicEffectResult::Failure { failure, refresh } => {
            started.failed(exec.accumulator, failure, duration);
            failed_indices.insert(idx);
            if let Some((id, identifier)) = &refresh {
                queue_state_refresh(pending_refreshes, id, identifier);
            }
            BasicEffectCompletion::Failed
        }
        BasicEffectResult::ResumeSuccess {
            completed,
            resource_id,
            binding,
        } => {
            let created = completed.into_identified_create();
            let state = created.observed_state();
            started.succeeded(Some(&state), duration);
            exec.accumulator.mutate(|accumulated| {
                accumulated.success_count += 1;
                accumulated.bindings.record_applied(
                    binding.as_ref().map(|binding| binding.as_str()),
                    created.resolved_desired_attributes(),
                    &state,
                    BindingCompleteness::Complete,
                    schemas,
                    BindingOperation::Created,
                );
            });
            exec.accumulator.insert_published(
                resource_id,
                Applied::Observed(std::sync::Arc::new(created)),
                &state,
            );
            BasicEffectCompletion::Succeeded
        }
        BasicEffectResult::ResumePartialSuccess {
            partial,
            resource_id,
            binding,
        } => {
            let (created, state, diagnostic, read_back_end) = partial.into_parts();
            started.partially_succeeded(&state, &diagnostic, duration);
            let completeness =
                BindingCompleteness::PartialReadBack(PartialReadBack::from_diagnostic(
                    AppliedOperation::Create,
                    &diagnostic,
                    read_back_end,
                ));
            exec.accumulator.mutate(|accumulated| {
                accumulated.partial_count += 1;
                accumulated.bindings.record_applied(
                    binding.as_ref().map(|binding| binding.as_str()),
                    created.resolved_desired_attributes(),
                    &state,
                    completeness,
                    schemas,
                    BindingOperation::Created,
                );
                accumulated
                    .partial_diagnostics
                    .push((resource_id.clone(), diagnostic));
            });
            exec.accumulator.insert_published(
                resource_id,
                Applied::Observed(std::sync::Arc::new(created)),
                &state,
            );
            BasicEffectCompletion::Succeeded
        }
        BasicEffectResult::ClassifiedFailure {
            failure,
            recovery,
            resource_id,
            applied,
        } => {
            started.failed_with_recovery(exec.accumulator, failure, recovery.as_deref(), duration);
            failed_indices.insert(idx);
            exec.accumulator.insert_unpublished(resource_id, applied);
            BasicEffectCompletion::Failed
        }
        BasicEffectResult::PartialSuccess {
            completed: CompletedEffect { state, request },
            resource_id,
            diagnostic,
            read_back_end,
            binding,
        } => {
            started.partially_succeeded(&state, &diagnostic, duration);
            let operation = match request.kind() {
                super::AcceptedRequestKind::Create(_) => AppliedOperation::Create,
                super::AcceptedRequestKind::Update { .. } => AppliedOperation::Update,
            };
            let completeness = BindingCompleteness::PartialReadBack(
                PartialReadBack::from_diagnostic(operation, &diagnostic, read_back_end),
            );
            exec.accumulator.mutate(|accumulated| {
                accumulated.partial_count += 1;
                accumulated.bindings.record_applied(
                    binding.as_ref().map(|binding| binding.as_str()),
                    request.resolved_desired_attributes(),
                    &state,
                    completeness,
                    schemas,
                    request.binding_operation(),
                );
                accumulated
                    .partial_diagnostics
                    .push((resource_id.clone(), diagnostic));
            });
            let state = *state;
            exec.accumulator.insert_published(
                resource_id,
                Applied::Complete {
                    state: state.clone(),
                    request,
                },
                &state,
            );
            BasicEffectCompletion::Succeeded
        }
        BasicEffectResult::Deleted { instance_key } => {
            started.succeeded(None, duration);
            exec.accumulator.mutate(|accumulated| {
                accumulated.success_count += 1;
                accumulated.successfully_deleted.insert(instance_key);
            });
            BasicEffectCompletion::Deleted
        }
    }
}

/// Count the number of actionable effects (excluding Read and state operations).
pub(super) fn count_actionable_effects<S>(effects: &[Effect<S>]) -> usize {
    effects
        .iter()
        .filter(|e| {
            !matches!(e, Effect::Read { .. }) && !e.is_state_operation() && !e.is_scheduler_meta()
        })
        .count()
}

/// Resolution + dispatch context for a basic effect, bundled to keep
/// `execute_basic_effect`'s arity in check (clippy `too_many_arguments`)
/// and keeping dispatch context fields grouped consistently.
pub(super) struct BasicEffectCtx<'a, S> {
    pub(super) shutdown: &'a crate::shutdown::ShutdownToken,
    pub(super) provider: &'a dyn HostProvider,
    pub(super) comparison_provider: &'a ProviderRouter,
    pub(super) provider_check_inputs: &'a super::ProviderCheckInputs<'a, S>,
    pub(super) runtime_authored: bool,
    pub(super) preparation: &'a ProviderPreparationContext<'a>,
    pub(super) progress: &'a ProgressCounter,
}

/// Requests admitted for scheduled dispatch. A raw ProviderReadyResource cannot
/// enter the execution path; construction and discharge happen in preparation.
pub(super) enum PreparedBasicRequest {
    Create(super::PreparedWrite<CreateRequest>),
    CreateRecording {
        waiting: super::checkpoint::PendingRecordedCreate,
    },
    RecordedCreate(super::RecordedCreate),
    Resume(super::PreparedWrite<CreateRequest>),
    Update(super::PreparedWrite<UpdateRequest>),
    Delete(super::DeletePermit),
}

impl PreparedBasicRequest {
    pub(super) fn delete_receipts(&self) -> Vec<super::input_discharge::DeleteDischargeReceipt> {
        match self {
            Self::Create(write) | Self::Resume(write) => write.delete_receipts(),
            Self::CreateRecording { waiting } => waiting.delete_receipts(),
            Self::RecordedCreate(recorded) => recorded.prepared_write().delete_receipts(),
            Self::Update(write) => write.delete_receipts(),
            Self::Delete(_) => Vec::new(),
        }
    }
}

pub(super) async fn prepare_basic_request<S: Clone>(
    effect: &Effect<S>,
    ctx: &BasicEffectCtx<'_, S>,
    check: super::input_discharge::WriteCheck,
    delete: Option<super::DeletePermit>,
) -> Result<PreparedBasicRequest, EffectFailureKind> {
    match effect {
        Effect::Create(resource) | Effect::ResumeCreate { resource, .. } => {
            let input = ctx
                .provider_check_inputs
                .resource_input(resource.as_inner(), ctx.runtime_authored);
            let (ready, writeback) = Box::pin(resolve_resource(input, ctx.preparation)).await?;
            let write = check.prepare_create(
                CreateRequest::checked(ready),
                writeback,
                ctx.preparation.schemas(),
            )?;
            if matches!(effect, Effect::ResumeCreate { .. }) {
                Ok(PreparedBasicRequest::Resume(write))
            } else {
                Ok(PreparedBasicRequest::Create(write))
            }
        }
        Effect::Update {
            from,
            to,
            changed_attributes,
            ..
        } => Box::pin(prepare_update_request_for_dispatch(
            from,
            to,
            changed_attributes,
            ctx,
            check,
        ))
        .await
        .map(PreparedBasicRequest::Update),
        Effect::Delete { .. } => delete
            .map(PreparedBasicRequest::Delete)
            .ok_or_else(|| EffectFailureKind::message("delete dispatch authorization missing")),
        _ => Err(EffectFailureKind::message("effect is not a provider write")),
    }
}

fn resolution_preserved_value(source: Option<&Value>, resolved: &Value) -> bool {
    source.same_content(&Some(resolved))
}

async fn prepare_update_request_for_dispatch<S: Clone>(
    from: &State,
    to: &crate::resource::ResolvedResource<S>,
    changed_attributes: &[String],
    ctx: &BasicEffectCtx<'_, S>,
    check: super::input_discharge::WriteCheck,
) -> Result<super::PreparedWrite<UpdateRequest>, EffectFailureKind> {
    let preparation = ctx.preparation;
    let check_input = ctx
        .provider_check_inputs
        .resource_input(to.as_inner(), ctx.runtime_authored);
    let resolve_source_attributes = check_input
        .as_ref()
        .ok()
        .and_then(|input| match input {
            CheckInput::Authored(_) => None,
            CheckInput::PlanNormalized { authored, .. } => Some(authored.attributes.clone()),
        })
        .unwrap_or_else(|| to.attributes.clone());
    let (resolved_to, resolved_desired_attributes) =
        Box::pin(resolve_resource(check_input, preparation)).await?;
    // Augment plan-time `changed_attributes` with any
    // ResourceRef-derived attributes whose resolved value at
    // apply time differs from `from`. This catches the case
    // where a dependency was just replaced (and the binding
    // map flipped to a new computed value) but the plan-time
    // diff did not see the change because both the old and
    // new ResourceRef expressions are syntactically identical.
    // Without this, the patch would omit the changed
    // reference value and the provider would never be told
    // to update it.
    let mut effective_changed: Vec<String> = changed_attributes.to_vec();
    let resolved_resource = resolved_to.as_resource();
    let schema = managed_update_schema(preparation.schemas(), resolved_resource)
        .map_err(EffectFailureKind::execution)?;
    let owner_schema = preparation
        .schemas()
        .get_for(resolved_resource)
        .expect("managed_update_schema proved that the owner-bound schema exists");
    let mut candidates = HashMap::new();
    for (key, new_value) in &resolved_resource.attributes {
        if effective_changed.contains(key)
            || resolution_preserved_value(resolve_source_attributes.get(key), new_value)
        {
            continue;
        }
        if let Some(value) = secret_grafted_comparison_view(
            &new_value.to_snapshot(),
            resolve_source_attributes
                .get(key)
                .map(Value::to_snapshot)
                .as_ref(),
        ) {
            candidates.insert(key.clone(), value.into_owned());
        }
    }
    if !candidates.is_empty() {
        // A concrete plan value can be re-resolved from its authored
        // ResourceRef at apply (PlanNormalized retains that origin).
        // Patch membership is a planning decision, so compare fresh
        // identities before checked request construction. Only keys
        // actually changed by resolution enter this preparation.
        let current = crate::resource::CanonicalComparisonAttributes::canonicalize(
            from.attributes
                .iter()
                .filter(|(key, _)| candidates.contains_key(*key))
                .map(|(key, value)| (key.clone(), value.clone())),
            schema,
        );
        let desired =
            crate::resource::CanonicalComparisonAttributes::canonicalize_preserving_secret_shapes(
                candidates, schema,
            );
        let masked = resolved_to.ignore_changes().mask_comparison_attributes(
            &desired,
            &current,
            None,
            Some(schema),
        );
        let additional = crate::references::ReferencePreparation::default()
            .apply_time(&resolved_to, &masked, owner_schema, ctx.comparison_provider)
            .await
            .map_err(|error| match error {
                crate::differ::ApplyTimeComparisonError::Secret(error) => {
                    EffectFailureKind::execution(error)
                }
                crate::differ::ApplyTimeComparisonError::CreateOnly(error) => {
                    EffectFailureKind::execution(error)
                }
                crate::differ::ApplyTimeComparisonError::Reference(error) => {
                    EffectFailureKind::provider(error)
                }
            })?;
        effective_changed.extend(additional.value);
    }
    check.prepare_update(
        from.clone(),
        &effective_changed,
        resolved_to,
        resolved_desired_attributes,
        preparation,
    )
}

async fn dispatch_timed<F: std::future::Future>(
    duration: &mut ProviderCallTime,
    future: F,
) -> F::Output {
    let (result, elapsed) = measure(future).await;
    *duration = elapsed;
    result
}

/// Execute a single Create, Update, or Delete effect.
///
/// Takes a [`BasicEffect`] — a type-level narrowing of `Effect` to the
/// three variants this function actually handles. Non-basic variants
/// (`Replace`/`Read`/`Import`/`Remove`/`Move`/`Wait`) cannot reach this
/// function because [`Effect::as_basic`] is the only constructor and
/// returns `None` for them. This contract used to live in caller-side
/// filters with an `unreachable!()` backstop; a missed filter
/// (carina#3164) panicked apply with `execute_basic_effect called
/// with non-basic effect`. The type now enforces it.
///
/// Returns a started result or an unsent create result. Processing either
/// outcome reports its terminal event and folds its state changes together.
pub(super) async fn execute_basic_effect<'observer, S: Clone>(
    basic: ScheduledBasicEffect<S>,
    prepared: Result<PreparedBasicRequest, EffectFailureKind>,
    ctx: &BasicEffectCtx<'_, S>,
    in_flight_start: InFlightStart<S>,
    observer: &'observer dyn ExecutionObserver<S>,
) -> StartedBasicEffectResult<'observer, S> {
    let provider = ctx.provider;
    let preparation = ctx.preparation;
    let mut duration = ProviderCallTime::not_called();
    let effect = basic.as_effect();
    // Waiting for the record is preparation, not a started provider call.
    // Keep EffectStarted at the dispatch boundary, after durability is known.
    let prepared = match prepared {
        Ok(PreparedBasicRequest::CreateRecording { waiting }) => {
            let acknowledgement = tokio::select! {
                biased;
                _ = ctx.shutdown.cancelled() => None,
                result = waiting.wait() => Some(result),
            };
            match acknowledgement {
                Some(Ok(recorded)) => Ok(PreparedBasicRequest::RecordedCreate(recorded)),
                Some(Err(error)) => {
                    return StartedBasicEffectResult::not_sent(
                        effect.clone(),
                        observer,
                        ctx.progress.clone(),
                        CreateNotSentReason::WriteFailed(EffectFailureKind::execution(error)),
                    );
                }
                None => {
                    return StartedBasicEffectResult::not_sent(
                        effect.clone(),
                        observer,
                        ctx.progress.clone(),
                        CreateNotSentReason::Interrupted,
                    );
                }
            }
        }
        prepared => prepared,
    };
    let started_effect = in_flight_start.emit_started(observer, effect, ctx.progress);

    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(failure) => {
            return StartedBasicEffectResult::new(
                started_effect,
                duration,
                BasicEffectResult::Failure {
                    failure,
                    refresh: None,
                },
            );
        }
    };

    let outcome = match basic {
        ScheduledBasicEffect::Create { .. } => {
            unreachable!("initial creates enter recording before basic dispatch")
        }
        ScheduledBasicEffect::RecordingCreate { resource, .. } => {
            let PreparedBasicRequest::RecordedCreate(recorded) = prepared else {
                unreachable!("acknowledged create variant")
            };
            match dispatch_timed(&mut duration, recorded.dispatch(provider)).await {
                Ok(super::CreateWriteback {
                    state,
                    request,
                    diagnostic,
                    read_back_end,
                    ..
                }) => {
                    if let Some(diagnostic) = diagnostic {
                        BasicEffectResult::PartialSuccess {
                            completed: CompletedEffect {
                                state: Box::new(state),
                                request,
                            },
                            resource_id: resource.id.clone(),
                            diagnostic,
                            read_back_end,
                            binding: resource.binding.clone(),
                        }
                    } else {
                        BasicEffectResult::Success {
                            completed: CompletedEffect {
                                state: Box::new(state),
                                request,
                            },
                            resource_id: resource.id.clone(),
                            binding: resource.binding.clone(),
                        }
                    }
                }
                Err(failure) => match failure.into_kind() {
                    HostCreateFailureKind::NoResource(error) => BasicEffectResult::Failure {
                        failure: EffectFailureKind::provider(error),
                        refresh: None,
                    },
                    HostCreateFailureKind::OutcomeUnknown { unknown, error } => {
                        BasicEffectResult::ClassifiedFailure {
                            failure: EffectFailureKind::provider(error),
                            recovery: Some(Box::new(
                                crate::plan::PlanError::create_outcome_unknown(&unknown),
                            )),
                            resource_id: resource.id.clone(),
                            applied: Applied::CreateOutcomeUnknown(unknown),
                        }
                    }
                    HostCreateFailureKind::IdentifierReported { identified, error } => {
                        let note = identified.post_error_note();
                        BasicEffectResult::ClassifiedFailure {
                            failure: EffectFailureKind::provider_with_note(error, note),
                            recovery: None,
                            resource_id: resource.id.clone(),
                            applied: Applied::Observed(identified.into()),
                        }
                    }
                    HostCreateFailureKind::InFlight { pending, error } => {
                        let note = pending.post_error_note();
                        BasicEffectResult::ClassifiedFailure {
                            failure: EffectFailureKind::provider_with_note(error, note),
                            recovery: None,
                            resource_id: resource.id.clone(),
                            applied: Applied::CreateInFlight(pending),
                        }
                    }
                },
            }
        }
        ScheduledBasicEffect::ResumeCreate {
            resource, resume, ..
        } => {
            let PreparedBasicRequest::Resume(write) = prepared else {
                unreachable!("prepared resume variant")
            };
            let (request, accepted_request) = match resume.prepare(&resource, write) {
                Ok(prepared) => prepared,
                Err(failure) => {
                    return StartedBasicEffectResult::new(
                        started_effect,
                        duration,
                        BasicEffectResult::Failure {
                            failure,
                            refresh: None,
                        },
                    );
                }
            };
            let outcome = match request {
                PreparedResume::Resend(request) => {
                    dispatch_timed(
                        &mut duration,
                        super::dispatch_resume_create(provider, request),
                    )
                    .await
                }
                PreparedResume::Poll(request) => {
                    dispatch_timed(
                        &mut duration,
                        super::dispatch_poll_create(provider, request),
                    )
                    .await
                }
            };
            match outcome.map(crate::provider::HostResumeOutcome::into_kind) {
                Ok(HostResumeOutcomeKind::Resumed(completed)) => BasicEffectResult::ResumeSuccess {
                    completed: *completed,
                    resource_id: resource.id.clone(),
                    binding: resource.binding.clone(),
                },
                Ok(HostResumeOutcomeKind::PartialSuccess(partial)) => {
                    let partial = *partial;
                    BasicEffectResult::ResumePartialSuccess {
                        partial,
                        resource_id: resource.id.clone(),
                        binding: resource.binding.clone(),
                    }
                }
                Ok(HostResumeOutcomeKind::Resent(outcome)) => {
                    let (state, request, diagnostic, read_back_end) =
                        super::complete_create_for_writeback(*outcome, accepted_request);
                    if let Some(diagnostic) = diagnostic {
                        BasicEffectResult::PartialSuccess {
                            completed: CompletedEffect {
                                state: Box::new(state),
                                request,
                            },
                            resource_id: resource.id.clone(),
                            diagnostic,
                            read_back_end,
                            binding: resource.binding.clone(),
                        }
                    } else {
                        BasicEffectResult::Success {
                            completed: CompletedEffect {
                                state: Box::new(state),
                                request,
                            },
                            resource_id: resource.id.clone(),
                            binding: resource.binding.clone(),
                        }
                    }
                }
                Err(failure) => match failure.into_kind() {
                    HostResumeFailureKind::NoResource(error) => {
                        BasicEffectResult::ClassifiedFailure {
                            failure: EffectFailureKind::provider(error),
                            recovery: None,
                            resource_id: resource.id.clone(),
                            applied: Applied::CreateEnded,
                        }
                    }
                    HostResumeFailureKind::IdentifierReported { identified, error } => {
                        let note = identified.post_error_note();
                        BasicEffectResult::ClassifiedFailure {
                            failure: EffectFailureKind::provider_with_note(error, note),
                            recovery: None,
                            resource_id: resource.id.clone(),
                            applied: Applied::Observed(identified.into()),
                        }
                    }
                    HostResumeFailureKind::InFlight { pending, error } => {
                        let note = pending.post_error_note();
                        BasicEffectResult::ClassifiedFailure {
                            failure: EffectFailureKind::provider_with_note(error, note),
                            recovery: None,
                            resource_id: resource.id.clone(),
                            applied: Applied::CreateInFlight(pending),
                        }
                    }
                },
            }
        }
        ScheduledBasicEffect::Update {
            identifier,
            to,
            update,
            ..
        } => {
            let id = &to.id;
            let PreparedBasicRequest::Update(write) = prepared else {
                unreachable!("prepared update variant")
            };
            let accepted_request = AcceptedRequest::from_update_request(&write);
            match dispatch_timed(
                &mut duration,
                super::dispatch_update(provider, update.authorize(write)),
            )
            .await
            {
                Ok(outcome) => {
                    let diagnostic = outcome.diagnostic().cloned();
                    let read_back_end = outcome.read_back_end();
                    let state = outcome.into_state_for_writeback();
                    if let Some(diagnostic) = diagnostic {
                        BasicEffectResult::PartialSuccess {
                            completed: CompletedEffect {
                                state: Box::new(state),
                                request: accepted_request,
                            },
                            resource_id: id.clone(),
                            diagnostic,
                            read_back_end,
                            binding: to.binding.clone(),
                        }
                    } else {
                        BasicEffectResult::Success {
                            completed: CompletedEffect {
                                state: Box::new(state),
                                request: accepted_request,
                            },
                            resource_id: id.clone(),
                            binding: to.binding.clone(),
                        }
                    }
                }
                Err(error) => BasicEffectResult::Failure {
                    failure: EffectFailureKind::provider(error),
                    refresh: Some((id.clone(), identifier.clone())),
                },
            }
        }
        ScheduledBasicEffect::Delete { .. } => {
            let PreparedBasicRequest::Delete(authorization) = prepared else {
                unreachable!("authorized delete variant")
            };
            dispatch_timed(
                &mut duration,
                authorization.dispatch(provider, preparation.schemas()),
            )
            .await
        }
    };
    StartedBasicEffectResult::new(started_effect, duration, outcome)
}

#[cfg(test)]
mod process_basic_result_tests {
    use super::*;
    use crate::executor::ExecutionResult;
    use crate::provider::PartialReadDiagnostic;
    use crate::resource::State;
    use std::collections::HashSet;

    fn process_created_outcome(
        resource: Resource,
        outcome: BasicEffectResult,
        exec: &mut ExecutionState<'_, crate::resource::ModuleSource>,
    ) {
        let effect = Effect::Create(crate::resource::ResolvedResource::new(
            resource.into_value_snapshot(),
        ));
        process_basic_result(
            StartedBasicEffectResult::new(
                super::super::wait::started_effect_for_test(
                    &super::super::NoopExecutionObserver,
                    &effect,
                ),
                ProviderCallTime::not_called(),
                outcome,
            ),
            exec,
        );
    }

    fn empty_execution_result() -> ExecutionResult {
        ExecutionResult::empty()
    }

    #[test]
    fn published_non_data_source_state_overwrites_wait_identifier() {
        let managed_id =
            ResourceId::with_provider_identity("mock", "test.resource", "waited", None);
        let managed_identifier = crate::provider::AppliedIdentifier::new("waited-id").unwrap();
        let managed_state =
            State::existing(managed_id.clone(), HashMap::new()).with_identifier("waited-id");
        let data_source_id =
            ResourceId::with_provider_identity("mock", "test.lookup", "lookup", None);
        let data_source_state =
            State::existing(data_source_id.clone(), HashMap::new()).with_identifier("lookup-id");
        let (mut accumulator, wait_identifiers) =
            ExecutionAccumulator::new(empty_execution_result());

        accumulator.insert_published(
            managed_id.clone(),
            Applied::Imported(managed_state.clone()),
            &managed_state,
        );
        accumulator.insert_published(
            data_source_id.clone(),
            Applied::DataSource(data_source_state.clone()),
            &data_source_state,
        );

        assert_eq!(
            crate::executor::wait::resolve_wait_identifier(&wait_identifiers, &managed_id),
            Some(managed_identifier),
            "managed publication must update the wait identifier registry"
        );

        let ended_state = State::existing(managed_id.clone(), HashMap::new());
        accumulator.insert_published(managed_id.clone(), Applied::CreateEnded, &ended_state);
        assert_eq!(
            crate::executor::wait::resolve_wait_identifier(&wait_identifiers, &managed_id),
            None,
            "ended create publication must clear a stale wait identifier"
        );

        assert_eq!(
            crate::executor::wait::resolve_wait_identifier(&wait_identifiers, &data_source_id),
            None,
            "data-source publication must not update the managed wait identifier registry"
        );
    }

    fn assert_created_result_releases_protection(case: &str) {
        let text = |value: &str| -> Value { Value::Concrete(ConcreteValue::String(value.into())) };
        let mut resource: Resource = Resource::with_provider("mock", "test.resource", "r", None);
        resource.set_attr(
            "config",
            Value::Concrete(ConcreteValue::Map(
                indexmap::indexmap! {"sibling".into() => text("configured")},
            )),
        );
        let id = resource.id.clone();
        let desired = SecretPreservingAttributes::from_planned_values(&resource.attributes);
        let history = crate::provider::PersistedAttributes::from_encoded([("config".into(),
            serde_json::json!({"x": crate::value::value_to_json(&text("EXAMPLEoldsecret").into_secret()).unwrap()}),
        )]).unwrap();
        let returned = HashMap::from([(
            "config".into(),
            Value::Concrete(ConcreteValue::Map(
                indexmap::indexmap! {"x".into() => text("provider-default"), "sibling".into() => text("provider-sibling")},
            )),
        )]);
        let state = crate::resource::SnapshotState::existing(
            id.clone(),
            crate::test_support::snapshot_attributes(returned.clone()),
        )
        .with_identifier("new-object");
        let permit = crate::test_utils::prepared_write::create_permit(&resource);
        let binding = Some(crate::resource::absolute_binding_address_for_test("r"));
        let outcome = if case == "fresh" {
            BasicEffectResult::Success {
                completed: CompletedEffect {
                    state: Box::new(state.clone()),
                    request: AcceptedRequest::from_create_permit_for_test(&permit),
                },
                resource_id: id.clone(),
                binding,
            }
        } else {
            // This new object's accepted create already omitted x. Its pending
            // payload never held the former object's secret.
            let pending = crate::provider::CreateAttempt::new(id.clone())
                .0
                .issued(
                    AppliedIdentifier::new("new-object").unwrap(),
                    crate::provider::Sent::AllRequestAttributes,
                )
                .pending(crate::provider::PendingToken::new("new-object-pending"), 1)
                .persist(Default::default(), Default::default());
            let request = crate::provider::ResumeCreateRequest::new(
                crate::provider::ResumableCreate::for_test(pending),
                permit,
            )
            .unwrap();
            let writeback = request.writeback().clone();
            let (crate::provider::Resume::Issued(resume), _) = request.into_parts() else {
                panic!("issued continuation")
            };
            let outcome = if case == "resumed" {
                resume.completed(crate::provider::AppliedState::from_identifier(
                    id.clone(),
                    AppliedIdentifier::new("new-object").unwrap(),
                    returned,
                ))
            } else {
                resume.partial(
                    returned,
                    crate::provider::PartialReadDiagnostic::new(
                        crate::provider_text::ProviderDiagnostic::message(
                            "computed is pending".into(),
                        ),
                        vec!["computed".into()].try_into().unwrap(),
                    ),
                )
            }
            .into_host_for_test()
            .into_writeback(crate::executor::CreateResultWriteback::resumed(writeback));
            match outcome.into_kind() {
                HostResumeOutcomeKind::Resumed(completed) => BasicEffectResult::ResumeSuccess {
                    completed: *completed,
                    resource_id: id.clone(),
                    binding,
                },
                HostResumeOutcomeKind::PartialSuccess(partial) => {
                    BasicEffectResult::ResumePartialSuccess {
                        partial: *partial,
                        resource_id: id.clone(),
                        binding,
                    }
                }
                HostResumeOutcomeKind::Resent(_) => panic!("must resume without resending"),
            }
        };
        let mut initial = empty_execution_result();
        initial.bindings.protect_for_test(&id, &history, &desired);
        let (mut accumulator, _) = ExecutionAccumulator::new(initial);
        let schemas = crate::schema::SchemaRegistry::new();
        let mut failed = HashSet::new();
        let mut refreshes = HashMap::new();
        process_created_outcome(
            resource,
            outcome,
            &mut ExecutionState {
                schemas: &schemas,
                idx: 0,
                accumulator: &mut accumulator,
                failed_indices: &mut failed,
                pending_refreshes: &mut refreshes,
            },
        );
        let published = accumulator.result().bindings.get("r").unwrap().clone();
        crate::assert_differ_eq!(published["config"], state.attributes["config"]);
        assert!(!accumulator.result().bindings.reference_was_withheld(
            &crate::resource::AccessPath::root_with_fields("r", "config", vec!["x".into()])
        ));
        accumulator
            .mutate(|result| {
                result.bindings.record_wait(
                    "w",
                    &crate::resource::absolute_binding_address_for_test("r"),
                    &state,
                    &schemas,
                )
            })
            .unwrap();
        crate::assert_differ_eq!(accumulator.result().bindings.get("w").unwrap(), &published);
    }

    #[test]
    fn fresh_create_releases_former_map_key_protection_and_wait_agrees() {
        assert_created_result_releases_protection("fresh");
    }

    #[test]
    fn resumed_create_releases_former_map_key_protection_and_wait_agrees() {
        assert_created_result_releases_protection("resumed");
    }

    #[test]
    fn resumed_partial_create_releases_former_map_key_protection_and_wait_agrees() {
        assert_created_result_releases_protection("resumed-partial");
    }

    #[test]
    fn partial_success_records_state_and_diagnostic() {
        let resource: Resource = Resource::with_provider("mock", "test.resource", "r1", None);
        let request = AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&resource),
        );
        let id = resource.id.clone();
        let state = State::existing(id.clone(), HashMap::new()).with_identifier("mock-id");
        let diagnostic = PartialReadDiagnostic::new(
            "mock partial create".into(),
            (vec!["computed".to_string()])
                .try_into()
                .expect("nonempty partial attributes"),
        );
        let writeback_state = diagnostic.clone().into_state_for_writeback(state.clone());
        let (mut accumulator, _) = ExecutionAccumulator::new(empty_execution_result());
        let mut failed_indices = HashSet::new();
        let mut pending_refreshes = HashMap::new();
        let mut exec = ExecutionState {
            schemas: &crate::schema::SchemaRegistry::new(),
            idx: 7,
            accumulator: &mut accumulator,
            failed_indices: &mut failed_indices,
            pending_refreshes: &mut pending_refreshes,
        };

        let effect = Effect::Create(crate::resource::ResolvedResource::new(
            resource.into_value_snapshot(),
        ));
        process_basic_result(
            StartedBasicEffectResult::new(
                super::super::wait::started_effect_for_test(
                    &super::super::NoopExecutionObserver,
                    &effect,
                ),
                ProviderCallTime::not_called(),
                BasicEffectResult::PartialSuccess {
                    completed: CompletedEffect {
                        request,
                        state: Box::new(writeback_state),
                    },
                    resource_id: id.clone(),
                    diagnostic: diagnostic.clone(),
                    read_back_end: ReadBackEnd::ProviderReported,
                    binding: Some(crate::resource::absolute_binding_address_for_test(
                        "upstream",
                    )),
                },
            ),
            &mut exec,
        );

        let result = accumulator.result();
        assert_eq!(result.success_count, 0);
        assert_eq!(result.failure_count(), 0);
        assert_eq!(result.partial_count, 1);
        assert_eq!(
            result.partial_diagnostics,
            vec![(id.clone(), diagnostic.clone())]
        );
        let applied_states = accumulator.applied_states();
        let applied = applied_states
            .get(&id)
            .expect("partial state must be recorded");
        let applied = match applied {
            Applied::Complete {
                state,
                request: _request,
            } => state,
            Applied::Observed(_created) => panic!("unexpected observed create"),
            Applied::CreateInFlight(_pending) => panic!("unexpected in-flight create"),
            Applied::CreateOutcomeUnknown(_unknown) => {
                panic!("unexpected unknown create outcome")
            }
            Applied::CreateEnded => panic!("unexpected ended create"),
            Applied::Imported(_state) => panic!("unexpected import"),
            Applied::Moved { .. } => panic!("unexpected move"),
            Applied::DataSource(_state) => panic!("unexpected data source"),
            Applied::WaitSnapshot(_state) => panic!("unexpected wait snapshot"),
        };
        assert_eq!(applied.identifier, state.identifier);
        crate::assert_differ_eq!(applied.attributes, state.attributes);
        let marker = applied
            .partial_read
            .as_ref()
            .expect("partial result records a marker");
        assert_eq!(
            marker.pending(),
            &crate::resource::PendingReRead::incomplete("mock partial create")
        );
        assert!(marker.missing_attributes().contains("computed"));
        assert_eq!(
            result.bindings.completeness("upstream"),
            Some(&crate::binding_index::BindingCompleteness::PartialReadBack(
                crate::binding_index::PartialReadBack::from_diagnostic(
                    crate::binding_index::AppliedOperation::Create,
                    &diagnostic,
                    ReadBackEnd::ProviderReported,
                ),
            )),
            "a partial read-back must not publish a complete binding snapshot",
        );
    }

    #[test]
    fn partial_success_marks_only_reported_missing_attributes_unknown() {
        let resource: Resource = Resource::with_provider("mock", "test.resource", "r1", None);
        let request = AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&resource),
        );
        let id = resource.id.clone();
        let state = State::existing(
            id.clone(),
            HashMap::from([(
                "arn".to_string(),
                Value::Concrete(ConcreteValue::String("present-arn".into())),
            )]),
        )
        .with_identifier("mock-id");
        let diagnostic = PartialReadDiagnostic::new(
            "computed is not visible yet".to_string(),
            (vec!["computed".to_string()])
                .try_into()
                .expect("nonempty partial attributes"),
        );
        let writeback_state = diagnostic.clone().into_state_for_writeback(state);
        let (mut accumulator, _) = ExecutionAccumulator::new(empty_execution_result());
        let mut failed_indices = HashSet::new();
        let mut pending_refreshes = HashMap::new();
        let mut exec = ExecutionState {
            schemas: &crate::schema::SchemaRegistry::new(),
            idx: 0,
            accumulator: &mut accumulator,
            failed_indices: &mut failed_indices,
            pending_refreshes: &mut pending_refreshes,
        };

        process_created_outcome(
            resource,
            BasicEffectResult::PartialSuccess {
                completed: CompletedEffect {
                    request,
                    state: Box::new(writeback_state),
                },
                resource_id: id,
                diagnostic: diagnostic.clone(),
                read_back_end: ReadBackEnd::ProviderReported,
                binding: Some(crate::resource::absolute_binding_address_for_test("source")),
            },
            &mut exec,
        );

        let bindings = &accumulator.result().bindings;
        assert!(
            bindings.attribute_value_is_definitive("source", "arn"),
            "a returned attribute remains usable by same-apply dependents",
        );
        assert!(
            !bindings.attribute_value_is_definitive("source", "computed"),
            "the explicitly missing attribute remains unknown",
        );
    }

    #[test]
    fn partial_success_treats_unlisted_absent_attribute_as_definitive() {
        let resource: Resource = Resource::with_provider("mock", "test.resource", "r1", None);
        let request = AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&resource),
        );
        let id = resource.id.clone();
        let state = State::existing(
            id.clone(),
            HashMap::from([(
                "present".to_string(),
                Value::Concrete(ConcreteValue::String("value".into())),
            )]),
        )
        .with_identifier("mock-id");
        let diagnostic = PartialReadDiagnostic::new(
            "computed is not visible yet".to_string(),
            (vec!["computed".to_string()])
                .try_into()
                .expect("nonempty partial attributes"),
        );
        let writeback_state = diagnostic.clone().into_state_for_writeback(state);
        let (mut accumulator, _) = ExecutionAccumulator::new(empty_execution_result());
        let mut failed_indices = HashSet::new();
        let mut pending_refreshes = HashMap::new();
        let mut exec = ExecutionState {
            schemas: &crate::schema::SchemaRegistry::new(),
            idx: 0,
            accumulator: &mut accumulator,
            failed_indices: &mut failed_indices,
            pending_refreshes: &mut pending_refreshes,
        };

        process_created_outcome(
            resource,
            BasicEffectResult::PartialSuccess {
                completed: CompletedEffect {
                    request,
                    state: Box::new(writeback_state),
                },
                resource_id: id,
                diagnostic,
                read_back_end: ReadBackEnd::ProviderReported,
                binding: Some(crate::resource::absolute_binding_address_for_test("source")),
            },
            &mut exec,
        );

        let bindings = &accumulator.result().bindings;
        let fallback = Value::Concrete(ConcreteValue::String("fallback".into()));
        let expression = Value::Deferred(DeferredValue::Coalesce {
            value: Box::new(Value::root_resource_ref("source", "optional_unset", vec![])),
            default: Box::new(fallback.clone()),
        });
        crate::assert_differ_eq!(
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| crate::resolver::resolve_required_ref_value_status(
                    &expression,
                    bindings,
                    session
                )
            ),
            Ok(crate::resolver::ValueResolution::Present(fallback)),
            "an absent attribute not listed as missing is definitively absent",
        );
        assert_eq!(
            bindings.access_miss_policy_for_value(&expression),
            crate::resource::AccessMissPolicy::Error,
            "known attributes of a partial binding use strict access misses",
        );
    }

    #[test]
    fn partial_success_completeness_does_not_extract_state_marker() {
        let resource: Resource = Resource::with_provider("mock", "test.resource", "r1", None);
        let request = AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&resource),
        );
        let id = resource.id.clone();
        let state = State::existing(id.clone(), HashMap::new()).with_identifier("mock-id");
        let diagnostic = PartialReadDiagnostic::new(
            "computed is not visible yet".to_string(),
            (vec!["computed".to_string()])
                .try_into()
                .expect("nonempty partial attributes"),
        );
        let (mut accumulator, _) = ExecutionAccumulator::new(empty_execution_result());
        let mut failed_indices = HashSet::new();
        let mut pending_refreshes = HashMap::new();
        let mut exec = ExecutionState {
            schemas: &crate::schema::SchemaRegistry::new(),
            idx: 0,
            accumulator: &mut accumulator,
            failed_indices: &mut failed_indices,
            pending_refreshes: &mut pending_refreshes,
        };

        process_created_outcome(
            resource,
            BasicEffectResult::PartialSuccess {
                completed: CompletedEffect {
                    request,
                    state: Box::new(state),
                },
                resource_id: id,
                diagnostic,
                read_back_end: ReadBackEnd::ProviderReported,
                binding: None,
            },
            &mut exec,
        );

        assert_eq!(accumulator.result().partial_count, 1);
    }
}

#[cfg(test)]
mod assert_known_attribute_tests {
    //! Unit-level coverage of the apply-time fail-fast contract added
    //! for carina#3032 (the "did not resolve at apply" matrix) and
    //! the kind-aware diagnostic added for carina#3334 (upstream_state
    //! binding gets a remediation that is actually actionable, not
    //! `wait`). The end-to-end executor variant lives at
    //! `executor::tests::test_chained_index_then_field_missing_after_create_reports_absence_without_wait_hint`;
    //! these tests cover the deferred-variant matrix without going
    //! through the executor + mock provider scaffolding.
    use super::*;
    use crate::binding_index::{BindingValueSource, ResolvedBindings};
    use crate::resource::{
        AccessPath, ApplyTimeUnknown, ConcreteValue, DeferredValue, InterpolationPart, PathSegment,
        RelativeBindingName, RootScope, Subscript, Value,
    };

    fn absolute_binding(binding: &str) -> crate::resource::AbsoluteBindingAddress {
        RootScope::new().resolve(RelativeBindingName::new(binding))
    }

    fn dvo_chained_ref() -> Value {
        let path = AccessPath::root_with_segments(
            "cert",
            "domain_validation_options",
            vec![
                PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                },
                PathSegment::Field {
                    name: "resource_record_value".to_string(),
                },
            ],
        );
        Value::Deferred(DeferredValue::ResourceRef { path })
    }

    fn bindings_with(name: &str, source: BindingValueSource) -> ResolvedBindings {
        let mut b = ResolvedBindings::default();
        b.set(name, HashMap::new(), source);
        b
    }

    fn empty_bindings() -> ResolvedBindings {
        ResolvedBindings::default()
    }

    #[test]
    fn withheld_reference_explains_missing_configuration_without_disclosing_values() {
        let value = |text: &str| -> Value { Value::Concrete(ConcreteValue::String(text.into())) };
        let encoded =
            crate::value::value_to_json(&value("EXAMPLEoldsecret").into_secret()).unwrap();
        for (attribute, previous, configured, observed, segments) in [
            (
                "tags",
                serde_json::json!({"a": encoded.clone()}),
                serde_json::json!({}),
                serde_json::json!({"a": "EXAMPLEoldsecret"}),
                vec![PathSegment::Field { name: "a".into() }],
            ),
            (
                "rules",
                serde_json::json!([{"action": encoded}, {"action": "public"}]),
                serde_json::json!([{}, {}]),
                serde_json::json!([{"action": "EXAMPLEoldsecret"}, {"action": "public"}]),
                // This index never held a secret; the containing list did.
                vec![
                    PathSegment::Subscript {
                        index: Subscript::Int { index: 1 },
                    },
                    PathSegment::Field {
                        name: "action".into(),
                    },
                ],
            ),
        ] {
            let history =
                crate::provider::PersistedAttributes::from_encoded([(attribute.into(), previous)])
                    .unwrap();
            let desired: HashMap<String, Value> = HashMap::from([(
                attribute.into(),
                crate::value::json_to_dsl_value(&configured)
                    .unwrap()
                    .unwrap(),
            )]);
            let state = crate::resource::State::existing(
                ResourceId::with_identity("test.resource", "r"),
                [(
                    attribute.into(),
                    crate::value::json_to_dsl_value(&observed).unwrap().unwrap(),
                )],
            );
            let mut resource: Resource = Resource::from_id(state.id.clone()).with_root_binding("r");
            resource.attributes = desired.clone().into_iter().collect();
            resource.directives.ignore_changes =
                vec![crate::resource::ParsedIgnorePath::new(vec![
                    crate::resource::ParsedIgnorePathSegment::Attribute(attribute.into()),
                ])];
            use crate::schema::{
                PatternAttributeSchema, PatternAttributeType, PatternResourceSchema,
            };
            let value_type = PatternAttributeType::map(PatternAttributeType::string());
            let value_type = if attribute == "rules" {
                PatternAttributeType::list(value_type)
            } else {
                value_type
            };
            let mut schemas = crate::schema::SchemaRegistry::new();
            schemas.insert(
                &state.id.provider,
                PatternResourceSchema::new(&state.id.resource_type)
                    .attribute(PatternAttributeSchema::optional(attribute, value_type).build())
                    .validate()
                    .unwrap(),
            );
            let resource =
                crate::resource::ResolvedResource::resolve_raw_fixture(resource, &schemas).unwrap();
            let rows = HashMap::from([(state.id.clone(), history)]);
            for binding in ["r", "w"] {
                let mut bindings = crate::binding_index::ExecutionBindings::new(
                    ResolvedBindings::default(),
                    std::slice::from_ref(&resource),
                    &crate::plan::Plan::new(),
                    Some(&rows),
                    &schemas,
                );
                bindings.record_applied(
                    Some("r"),
                    &SecretPreservingAttributes::from_planned_values(&desired),
                    &state,
                    BindingCompleteness::Complete,
                    &crate::schema::SchemaRegistry::new(),
                    BindingOperation::Updated,
                );
                if binding == "w" {
                    bindings
                        .record_wait(
                            "w",
                            &absolute_binding("r"),
                            &state,
                            &crate::schema::SchemaRegistry::new(),
                        )
                        .unwrap();
                }
                let path = AccessPath::root_with_segments(binding, attribute, segments.clone());
                let reference = path.to_dot_string();
                let error = assert_known_attribute(
                    &Value::Deferred(DeferredValue::ResourceRef { path }),
                    "comment",
                    &bindings,
                )
                .unwrap_err();
                let text = error.to_string();
                let expected = format!(
                    "attribute `comment` cannot use `{reference}`: `r.{attribute}` held a secret in the last apply and the provider may still hold it, \
                     and the configuration of `r` gives no value at this path. Write the value in the configuration of `r`, or remove this reference."
                );
                assert_eq!(text, expected);
                let interpolation = Value::Deferred(DeferredValue::Interpolation(vec![
                    InterpolationPart::Expr(Value::root_resource_ref("other", "missing", vec![])),
                    InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef {
                        path: AccessPath::root_with_segments(binding, attribute, segments.clone()),
                    })),
                ]));
                assert_eq!(
                    assert_known_attribute(&interpolation, "comment", &bindings)
                        .unwrap_err()
                        .to_string(),
                    expected
                );
                assert!(!text.contains("EXAMPLEoldsecret"));
                assert!(!text.contains("add a `wait`"));
                assert!(!text.contains("has not been published yet"));
            }
        }
    }

    #[test]
    fn review2_f8_nested_secret_unresolved_binding_does_not_name_private_producer() {
        let value = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Deferred(
                DeferredValue::FunctionCall {
                    name: crate::builtins::BuiltinFunction::upper,
                    args: vec![
                        (Value::root_resource_ref("private_producer", "private_attr", vec![]))
                            .try_into()
                            .unwrap(),
                    ],
                    source_line: 0.into(),
                },
            )),
        ));
        let bindings = bindings_with("private_producer", BindingValueSource::Upstream);
        let error = assert_known_attribute(&value, "password", &bindings).unwrap_err();
        let rendered = crate::executor::render_error_chain(error.as_error());
        assert!(!rendered.contains("private_"), "{rendered}");
        assert!(!format!("{error:?}").contains("private_"));
        assert_eq!(
            rendered,
            "Attribute 'password': invalid value inside secret(...)\ncaused by: invalid value inside secret(...)"
        );
    }

    #[test]
    fn secret_origin_4275_provider_input_keeps_typed_reread_reason() {
        let value: Value = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Deferred(
                DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                    crate::resource::PendingReRead::not_found(),
                )),
            )),
        ));
        let error = assert_known_attribute(&value, "password", &empty_bindings()).unwrap_err();
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error.as_error());
        let mut found = false;
        while let Some(error) = cause {
            if let Some(SerializationError::UnknownNotAllowed { reason, .. }) =
                error.downcast_ref::<SerializationError>()
            {
                found = matches!(reason.as_ref(), ApplyTimeUnknown::PendingReRead(pending) if pending == &crate::resource::PendingReRead::not_found());
            }
            cause = error.source();
        }
        assert!(found, "typed reread reason was discarded: {error:?}");
    }

    #[test]
    fn secret_origin_4275_unresolved_provider_input_keeps_its_scope() {
        let value = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::root_resource_ref(
                "private-producer",
                "private-attribute",
                Vec::new(),
            )),
        ));
        let error = assert_known_attribute(&value, "password", &empty_bindings()).unwrap_err();
        let diagnostic = format!("{error} {error:?}");
        assert!(diagnostic.contains("password"), "{diagnostic}");
        assert!(!diagnostic.contains("private-"), "{diagnostic}");
    }

    #[test]
    fn concrete_value_is_fully_resolved() {
        assert!(
            assert_known_attribute(
                &Value::Concrete(ConcreteValue::String("ok".into())),
                "name",
                &empty_bindings(),
            )
            .is_ok()
        );
    }

    #[test]
    fn unknown_is_rejected_at_apply_seam() {
        let v = Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            crate::resource::PendingReRead::not_found(),
        )));
        let err = assert_known_attribute(&v, "name", &empty_bindings())
            .expect_err("Unknown must be rejected at apply seam");
        assert!(
            err.to_string().contains("value is not yet known"),
            "got: {err}"
        );
    }

    #[test]
    fn saved_plan_secret_placeholder_is_rejected_at_apply_seam() {
        let snapshot: crate::resource::SnapshotValue = crate::resource::SnapshotValue::redacted(
            crate::resource::RedactedSecretHash::generate(b"placeholder"),
        );
        let error = snapshot
            .to_value_at("state.password")
            .expect_err("historical hashes cannot enter apply evaluation");
        assert_eq!(error.path(), "state.password");
    }

    #[test]
    fn direct_chained_resource_ref_is_rejected_with_path_and_wait_hint() {
        let err = assert_known_attribute(&dvo_chained_ref(), "name", &empty_bindings())
            .expect_err("direct ResourceRef must be rejected at apply seam");
        assert!(
            err.to_string()
                .contains("cert.domain_validation_options[0].resource_record_value"),
            "error must name the unresolved path; got: {err}",
        );
        assert!(
            err.to_string().contains("wait"),
            "error must point at `wait` as the workaround; got: {err}",
        );
    }

    #[test]
    fn unlisted_attribute_of_partial_binding_uses_ordinary_guidance() {
        for end in [ReadBackEnd::ProviderReported, ReadBackEnd::HostDeadline] {
            let diagnostic = PartialReadDiagnostic::new(
                "DVO is not populated yet".into(),
                (vec!["domain_validation_options".into()])
                    .try_into()
                    .expect("nonempty partial attributes"),
            );
            let mut bindings = ResolvedBindings::default();
            bindings.set_with_completeness(
                "cert",
                HashMap::new(),
                BindingValueSource::Managed,
                BindingCompleteness::PartialReadBack(
                    crate::binding_index::PartialReadBack::from_diagnostic(
                        crate::binding_index::AppliedOperation::Create,
                        &diagnostic,
                        end,
                    ),
                ),
            );
            let reference = Value::root_resource_ref("cert", "unlisted", vec![]);
            for value in [
                reference.clone(),
                Value::Deferred(DeferredValue::Interpolation(vec![InterpolationPart::Expr(
                    reference,
                )])),
                Value::Deferred(DeferredValue::BindingRef {
                    binding: absolute_binding("cert"),
                }),
            ] {
                let error = assert_known_attribute(&value, "records", &bindings)
                    .expect_err("unresolved unlisted reference")
                    .to_string();
                assert!(error.contains("add a `wait` block"), "{error}");
                assert!(!error.contains("read-back"), "{error}");
                assert!(!error.contains(diagnostic.reason().as_str()), "{error}");
            }
        }
    }

    #[test]
    fn direct_partial_read_back_uses_neutral_guidance_without_wait_hint() {
        for (operation, verb) in [
            (crate::binding_index::AppliedOperation::Create, "created"),
            (crate::binding_index::AppliedOperation::Update, "updated"),
        ] {
            let diagnostic = crate::provider::PartialReadDiagnostic::new(
                "DVO is not populated yet".to_string(),
                (vec!["domain_validation_options".to_string()])
                    .try_into()
                    .expect("nonempty partial attributes"),
            );
            let mut bindings = ResolvedBindings::default();
            bindings.set_with_completeness(
                "cert",
                HashMap::new(),
                BindingValueSource::Managed,
                crate::binding_index::BindingCompleteness::PartialReadBack(
                    crate::binding_index::PartialReadBack::from_diagnostic(
                        operation,
                        &diagnostic,
                        ReadBackEnd::ProviderReported,
                    ),
                ),
            );

            let error = assert_known_attribute(&dvo_chained_ref(), "records", &bindings)
                .expect_err("the partial read-back must keep the missing value unresolved")
                .to_string();
            assert!(
                error.contains(&format!(
                    "`cert` was {verb}, but the read-back was incomplete: DVO is not populated yet; the value will be filled on the next apply or refresh."
                )),
                "unexpected partial read-back guidance: {error}",
            );
            assert!(
                !error.contains("configured budget"),
                "a direct provider partial must not claim that the host exhausted its budget: {error}",
            );
            assert!(
                !error.contains("wait"),
                "partial read-back guidance must not suggest a wait block: {error}",
            );
        }
    }

    #[test]
    fn final_attempt_partial_read_back_reports_budget_without_wait_hint() {
        let diagnostic = crate::provider::PartialReadDiagnostic::new(
            "DVO is not populated yet".to_string(),
            (vec!["domain_validation_options".to_string()])
                .try_into()
                .expect("nonempty partial attributes"),
        );
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "cert",
            HashMap::new(),
            BindingValueSource::Managed,
            crate::binding_index::BindingCompleteness::PartialReadBack(
                crate::binding_index::PartialReadBack::from_diagnostic(
                    crate::binding_index::AppliedOperation::Create,
                    &diagnostic,
                    ReadBackEnd::HostDeadline,
                ),
            ),
        );

        let error = assert_known_attribute(&dvo_chained_ref(), "records", &bindings)
            .expect_err("the partial read-back must keep the missing value unresolved")
            .to_string();
        assert!(
            error.contains(
                "`cert` was created but its read-back did not complete within the configured budget: DVO is not populated yet. The value will be filled on the next apply or refresh."
            ),
            "unexpected budget-exhausted guidance: {error}",
        );
        assert!(
            !error.contains("read after apply was incomplete"),
            "the diagnostic prefix must not be doubled: {error}",
        );
        assert!(
            !error.contains("wait"),
            "partial read-back guidance must not suggest a wait block: {error}",
        );
    }

    #[test]
    fn list_wrapped_chained_ref_is_rejected() {
        // The exact carina#3032 failing form: `resource_records =
        // [cert.dvo[0].rrv]`. The list literal must be walked.
        let v = Value::Concrete(ConcreteValue::List(vec![dvo_chained_ref()]));
        let err = assert_known_attribute(&v, "resource_records", &empty_bindings())
            .expect_err("list-wrapped ResourceRef must be rejected");
        assert!(
            err.to_string().contains("resource_record_value"),
            "got: {err}"
        );
    }

    #[test]
    fn map_wrapped_chained_ref_is_rejected() {
        let mut m: indexmap::IndexMap<String, Value> = indexmap::IndexMap::new();
        m.insert("nested".to_string(), dvo_chained_ref());
        let err = assert_known_attribute(
            &Value::Concrete(ConcreteValue::Map(m)),
            "tags",
            &empty_bindings(),
        )
        .expect_err("map-wrapped ResourceRef must be rejected");
        assert!(
            err.to_string().contains("resource_record_value"),
            "got: {err}"
        );
    }

    #[test]
    fn secret_wrapped_ref_is_peeled_and_rejected() {
        // `Secret(ResourceRef)` would otherwise sneak past — the
        // secret tag would survive but the ref would still be
        // unresolved at the WASM boundary.
        let v = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(dvo_chained_ref()),
        ));
        let err = assert_known_attribute(&v, "password", &empty_bindings())
            .expect_err("Secret wrapping does not exempt unresolved refs");
        assert!(
            err.to_string().contains("password") && err.to_string().contains("secret(...)"),
            "got: {err}"
        );
    }

    #[test]
    fn binding_ref_is_rejected() {
        let v = Value::Deferred(DeferredValue::BindingRef {
            binding: crate::resource::RootScope::new().resolve("vpc".into()),
        });
        let err = assert_known_attribute(&v, "vpc_id", &empty_bindings())
            .expect_err("bare BindingRef must be rejected");
        assert!(err.to_string().contains("vpc"), "got: {err}");
        assert!(err.to_string().contains("wait"), "got: {err}");
    }

    #[test]
    fn interpolation_with_unresolved_part_is_rejected() {
        let v = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("prefix-".into()),
            InterpolationPart::Expr(dvo_chained_ref()),
        ]));
        let err = assert_known_attribute(&v, "name", &empty_bindings())
            .expect_err("Interpolation that did not collapse must be rejected");
        assert!(err.to_string().contains("interpolation"), "got: {err}");
    }

    #[test]
    fn function_call_with_unresolved_args_is_rejected() {
        let v = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::concat,
            args: vec![dvo_chained_ref().try_into().unwrap()],
            source_line: (0).into(),
        });
        let err = assert_known_attribute(&v, "name", &empty_bindings())
            .expect_err("FunctionCall that did not evaluate must be rejected");
        assert!(err.to_string().contains("concat"), "got: {err}");
    }

    #[test]
    fn computed_list_out_of_range_surfaces_range_error_before_provider_boundary() {
        let mut attrs = HashMap::new();
        attrs.insert(
            "identifier".to_string(),
            Value::Concrete(ConcreteValue::String("a-b-c".into())),
        );
        let mut bindings = ResolvedBindings::default();
        bindings.set("q", attrs, BindingValueSource::Managed);
        let value = crate::resource::apply_postfix_access(
            Value::Deferred(DeferredValue::FunctionCall {
                name: crate::builtins::BuiltinFunction::split,
                args: vec![
                    Value::Concrete(ConcreteValue::String("-".into()))
                        .try_into()
                        .unwrap(),
                    Value::root_resource_ref("q", "identifier", vec![])
                        .try_into()
                        .unwrap(),
                ],
                source_line: (0).into(),
            }),
            PathSegment::Subscript {
                index: Subscript::Int { index: 5 },
            },
            4,
            crate::resource::AccessMissPolicy::Error,
        )
        .unwrap();

        let error = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_required_ref_value(&value, &bindings, session),
        )
        .map_err(ReportedError::new)
        .and_then(|resolved| assert_known_attribute(&resolved, "name", &bindings))
        .expect_err("the apply path must reject the final computed list access");

        assert!(matches!(
            error
                .as_error()
                .downcast_ref::<crate::resolver::ResolutionError>(),
            Some(crate::resolver::ResolutionError::Message(_))
        ));
        assert!(
            error
                .to_string()
                .contains("index 5 out of range for list of length 3"),
            "unexpected apply error: {error}"
        );
        assert!(
            !error.to_string().contains("did not fully resolve")
                && !error.to_string().contains("wait"),
            "a concrete range failure must not use unresolved/wait wording: {error}"
        );
    }

    // -------------------------------------------------------------
    // carina#3334: kind-aware remediation for `upstream_state`
    // bindings. The pre-fix message proposed a `wait` block, which
    // is structurally inapplicable to upstream_state reads — `wait`
    // synchronizes on managed-resource lifecycles in *this* config.
    // -------------------------------------------------------------

    /// `infra.cloudfront_distribution_id` where `infra` is an
    /// `upstream_state` binding whose owning stack has not been
    /// applied yet (the export is absent from the upstream's saved
    /// state). The diagnostic must point at "apply the upstream
    /// stack first", not at `wait`.
    #[test]
    fn resource_ref_to_upstream_state_binding_does_not_suggest_wait() {
        let path = AccessPath::root_with_segments("infra", "cloudfront_distribution_id", vec![]);
        let v = Value::Deferred(DeferredValue::ResourceRef { path });
        let bindings = bindings_with("infra", BindingValueSource::Upstream);

        let err = assert_known_attribute(&v, "policy_document", &bindings)
            .expect_err("ResourceRef against unpublished upstream_state must be rejected");

        assert!(
            !err.to_string().contains("Add a `wait` block")
                && !err
                    .to_string()
                    .contains("add a `wait` block on the upstream binding"),
            "upstream_state remediation must not suggest a `wait` block; got: {err}",
        );
        assert!(
            err.to_string().contains("upstream_state")
                && err.to_string().contains("Apply the upstream stack first"),
            "upstream_state remediation must name `upstream_state` and tell the user to apply the upstream stack first; got: {err}",
        );
        assert!(
            err.to_string().contains("infra"),
            "error must name the upstream binding; got: {err}",
        );
    }

    /// The exact failing form from carina#3334's apply trace: an
    /// interpolation that did not collapse, whose unresolved part
    /// reaches an upstream_state binding through an argument /
    /// `let` chain.
    #[test]
    fn interpolation_into_upstream_state_binding_does_not_suggest_wait() {
        let path = AccessPath::root_with_segments("infra", "cloudfront_distribution_id", vec![]);
        let v = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("arn:aws:cloudfront::123:distribution/".into()),
            InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef { path })),
        ]));
        let bindings = bindings_with("infra", BindingValueSource::Upstream);

        let err = assert_known_attribute(&v, "policy_document", &bindings)
            .expect_err("Interpolation containing upstream_state ref must be rejected");

        assert!(
            !err.to_string().contains("Add a `wait` block")
                && !err
                    .to_string()
                    .contains("add a `wait` block on the upstream"),
            "interpolation-with-upstream_state must not suggest `wait`; got: {err}",
        );
        assert!(
            err.to_string().contains("upstream_state")
                && err.to_string().contains("Apply the upstream stack first"),
            "upstream_state remediation expected; got: {err}",
        );
    }

    #[test]
    fn integer_arithmetic_names_its_unresolved_upstream_binding() {
        let value = crate::integer_arithmetic::evaluate_integer_values(
            Value::Deferred(DeferredValue::ResourceRef {
                path: AccessPath::root_with_segments("infra", "port", Vec::new()),
            }),
            crate::integer_arithmetic::IntegerOp::Add,
            Value::Concrete(ConcreteValue::Int(1)),
            crate::integer_arithmetic::IntegerOperatorSpan::synthetic(),
        )
        .expect("resource arithmetic remains deferred");
        let bindings = bindings_with("infra", BindingValueSource::Upstream);

        let error = assert_known_attribute(&value, "port", &bindings)
            .expect_err("unresolved arithmetic must fail before provider dispatch");
        assert!(
            error.to_string().contains("infra"),
            "binding must be named: {error}"
        );
        assert!(
            error.to_string().contains("upstream_state")
                && error.to_string().contains("Apply the upstream stack first"),
            "upstream remediation must be selected: {error}"
        );
    }

    /// `BindingRef` (bare alias, not a path) against an
    /// upstream_state binding must also get the upstream-aware
    /// remediation.
    #[test]
    fn binding_ref_to_upstream_state_binding_does_not_suggest_wait() {
        let v = Value::Deferred(DeferredValue::BindingRef {
            binding: crate::resource::RootScope::new().resolve("infra".into()),
        });
        let bindings = bindings_with("infra", BindingValueSource::Upstream);

        let err = assert_known_attribute(&v, "policy_document", &bindings)
            .expect_err("BindingRef against upstream_state binding must be rejected");

        assert!(
            !err.to_string().contains("Add a `wait` block")
                && !err
                    .to_string()
                    .contains("add a `wait` block on the upstream"),
            "upstream_state BindingRef must not suggest `wait`; got: {err}",
        );
        assert!(
            err.to_string().contains("upstream_state"),
            "remediation must name `upstream_state`; got: {err}",
        );
    }

    /// An interpolation whose parts reference both a local
    /// managed-resource binding and an `upstream_state` binding must
    /// surface the upstream-state remediation: that is the binding
    /// the operator must address outside the current configuration,
    /// and `wait` (the local-binding remediation) cannot fix it.
    #[test]
    fn interpolation_with_mixed_bindings_prefers_upstream_state_remediation() {
        let local_path =
            AccessPath::root_with_segments("cert", "domain_validation_options", vec![]);
        let upstream_path =
            AccessPath::root_with_segments("infra", "cloudfront_distribution_id", vec![]);
        let v = Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef {
                path: local_path,
            })),
            InterpolationPart::Literal("-".into()),
            InterpolationPart::Expr(Value::Deferred(DeferredValue::ResourceRef {
                path: upstream_path,
            })),
        ]));

        let mut bindings = ResolvedBindings::default();
        bindings.set("cert", HashMap::new(), BindingValueSource::Managed);
        bindings.set("infra", HashMap::new(), BindingValueSource::Upstream);

        let err = assert_known_attribute(&v, "policy_document", &bindings)
            .expect_err("Interpolation with unresolved upstream ref must be rejected");

        assert!(
            err.to_string().contains("upstream_state")
                && err.to_string().contains("Apply the upstream stack first"),
            "mixed-binding remediation must point at upstream_state; got: {err}",
        );
        assert!(
            err.to_string().contains("infra"),
            "remediation must name the upstream binding (`infra`); got: {err}",
        );
    }

    /// Sanity check: when the referenced binding is a *local*
    /// managed-resource binding (the original carina#3032 scenario),
    /// the existing `wait`-block remediation must still appear —
    /// the kind-aware branch only kicks in for `Upstream`.
    #[test]
    fn local_binding_keeps_existing_wait_block_hint() {
        let path = AccessPath::root_with_segments("cert", "domain_validation_options", vec![]);
        let v = Value::Deferred(DeferredValue::ResourceRef { path });
        let bindings = bindings_with("cert", BindingValueSource::Managed);

        let err = assert_known_attribute(&v, "resource_records", &bindings)
            .expect_err("Local ResourceRef must still be rejected with wait hint");

        assert!(
            err.to_string().contains("wait"),
            "local-binding error must still mention `wait`; got: {err}",
        );
        assert!(
            !err.to_string().contains("upstream_state"),
            "local-binding error must not invoke upstream_state wording; got: {err}",
        );
    }
}

#[cfg(test)]
mod diagnostic_tests {
    #[test]
    fn classification_failure_is_a_typed_attribute_diagnostic() {
        let error = super::knowledge_attribute_diagnostic(
            "comment",
            crate::resource::knowledge::KnowledgeError::Cycle {
                operation: "user function",
            },
        );
        let cause = error
            .as_error()
            .downcast_ref::<super::AttributeKnowledgeError>()
            .unwrap();
        assert!(matches!(
            cause.error,
            crate::resource::knowledge::KnowledgeError::Cycle { .. }
        ));
    }
    #[test]
    fn known_scalar_is_admitted_without_an_unresolved_diagnostic() {
        let value = crate::resource::Value::Concrete(crate::resource::ConcreteValue::Int(7));
        let bindings = crate::binding_index::ResolvedBindings::default();
        assert!(super::assert_known_attribute(&value, "comment", &bindings).is_ok());
        assert!(super::unresolved_attribute_diagnostic(&value, "comment", &bindings).is_none());
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    #[test]
    fn executor_gate_rejects_an_unevaluated_known_shape() {
        let bindings = ResolvedBindings::default();
        for value in crate::resource::known_value_gate_tests::coalesces() {
            assert!(assert_known_attribute(&value, "records", &bindings).is_err());
        }
    }
}

#[cfg(test)]
mod final_prefix_input_tests {
    use super::*;

    #[test]
    fn issue_4745_update_resolution_recognizes_unchanged_unknowns() {
        use crate::resource::{PendingPrefixName, PendingReRead};

        for unknown in [
            ApplyTimeUnknown::PendingPrefixName(PendingPrefixName::new("a-".into())),
            ApplyTimeUnknown::PendingReRead(PendingReRead::not_found()),
        ] {
            let value = Value::Deferred(DeferredValue::Unknown(unknown));
            let copy = value.clone();
            assert!(resolution_preserved_value(Some(&value), &copy));
            assert!(!resolution_preserved_value(None, &copy));
            let nested = Value::Concrete(ConcreteValue::List(vec![value]));
            assert!(resolution_preserved_value(Some(&nested), &nested.clone()));
            assert!(!resolution_preserved_value(
                Some(&nested),
                &Value::Concrete(ConcreteValue::String("changed".into())),
            ));
        }
    }

    #[tokio::test]
    async fn issue_4304_3a_cleanup_authored_prefix_is_not_reinserted_into_dispatch() {
        use crate::schema::{
            PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, SchemaRegistry,
        };
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            PatternResourceSchema::new("test.Prefix")
                .attribute(
                    PatternAttributeSchema::required("name", PatternAttributeType::string())
                        .build(),
                )
                .validate()
                .unwrap(),
        );
        let mut source = Resource::with_provider("mock", "test.Prefix", "example", None)
            .with_attribute(
                "name_prefix",
                Value::Concrete(crate::resource::ConcreteValue::String("example-".into())),
            );
        let mut target = source.clone();
        target.attributes.shift_remove("name_prefix");
        target.set_attr(
            "name",
            Value::Concrete(crate::resource::ConcreteValue::String(
                "example-generated".into(),
            )),
        );
        target.prefixes.insert("name".into(), "example-".into());
        crate::identifier::carry_prefix_canonicalization(&target, &mut source);
        let bindings = ResolvedBindings::default();
        let gate = super::super::provider_ready::ModuleConstraintGate::from_live_compositions(&[]);
        crate::validation::deferred_types::with_session_for_test_async(
            &crate::parser::LoadedProviderContext::empty_for_test(), async |session| {
                let context = ProviderPreparationContext::for_test(&bindings, &gate, &[],
                    &crate::provider::NoopNormalizer, &schemas, session);
                let (ready, _) = resolve_resource(Ok(CheckInput::PlanNormalized { resolved: target.into(), authored: source.into() }), &context)
                    .await.expect("the canonical name is the provider input; the authored prefix is host metadata");
                assert!(!ready.attributes.contains_key("name_prefix"));
                crate::assert_differ_eq!(ready.attributes["name"], Value::Concrete(crate::resource::ConcreteValue::String("example-generated".into())));
            }).await;
    }
}
