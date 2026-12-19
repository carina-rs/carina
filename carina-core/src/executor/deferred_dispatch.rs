use std::collections::HashSet;

use crate::binding_index::{BindingCompleteness, ResolvedBindings};
use crate::effect::Effect;
use crate::parser::{
    CompiledDeferredForExpression as DeferredForExpression, DeferredForExpansionError,
    DeferredForTarget, ShapeMismatch,
};
use crate::resource::{
    AbsoluteBindingAddress, AccessPath, DeferredValue, LoopSlot, NoPlaceholder,
    ResolvedResourceError, ResourceId, Value,
};
#[cfg(test)]
use crate::schema::SchemaRegistry;

#[derive(Clone, Copy)]
pub(super) struct DeferredIdentityInputs<'a> {
    pub(super) provider_configs: &'a [crate::parser::ProviderConfig<
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
    >],
    pub(super) type_checks: &'a dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    pub(super) factories: &'a [Box<dyn crate::provider::ProviderFactory>],
    pub(super) schemas: &'a crate::schema::SchemaRegistry,
}

/// Failure while expanding a deferred-for create half against apply-time
/// upstream state.
#[derive(Debug)]
pub enum DeferredCreateFailure {
    /// Multiple state operations address one child. The last operation keeps
    /// ownership; each earlier operation is reported without being applied.
    ConflictingTakeover {
        id: ResourceId,
        kept: DeferredChildOperation,
        dropped: DeferredChildOperation,
    },
    /// Expansion completed without producing the addressed child. Other
    /// materialized children may still apply and must be checkpointed.
    MissingTarget {
        id: ResourceId,
        operation: DeferredChildOperation,
    },
    Replacement {
        error: crate::replacement::ReplacementAdmissionError,
    },
    /// Every candidate was complete, but a direct iterable reference was
    /// absent and there was no coalesce fallback.
    IterableAbsent {
        file: Option<String>,
        line: usize,
        binding: Box<DeferredForTarget>,
        expression: String,
        reference: Option<Box<AccessPath>>,
        empty_iterable: &'static str,
        candidates: Vec<String>,
    },
    /// The iterable still depends on an incomplete producer even though the
    /// scheduler attempted to dispatch the deferred effect.
    IterableUnknown {
        file: Option<String>,
        line: usize,
        binding: Box<DeferredForTarget>,
        expression: String,
        incomplete_producers: Vec<String>,
        candidates: Vec<String>,
    },
    /// The iterable evaluated successfully to a scalar rather than a collection.
    IterableNotCollection {
        file: Option<String>,
        line: usize,
        binding: Box<DeferredForTarget>,
        expression: String,
        expected: &'static str,
        got: String,
    },
    /// Evaluation failed, so retrying a pending producer cannot resolve it.
    IterableEvaluationFailed {
        file: Option<String>,
        line: usize,
        binding: Box<DeferredForTarget>,
        expression: String,
        candidates: Vec<String>,
        error: Box<crate::resource::knowledge::KnowledgeError>,
    },
    /// The iterable attribute exists but is not a collection shape supported
    /// by deferred-for expansion.
    ShapeMismatch {
        file: Option<String>,
        line: usize,
        binding: Box<DeferredForTarget>,
        expression: String,
        candidates: Vec<String>,
        mismatch: Box<ShapeMismatch>,
    },
    ValueAccess {
        error: DeferredForExpansionError,
    },
    Directives {
        error: crate::resource::DirectiveResolutionErrors,
    },
    ResolveResource {
        error: ResolvedResourceError,
    },
    ProviderConfig {
        error: crate::value::ProviderConfigCanonicalizationError,
    },
    EnumCanonicalization {
        error: crate::value::EnumCanonicalizationError,
    },
    AnonymousIdentity {
        error: crate::identifier::AnonymousIdentityError,
    },
    AnonymousIdentityCollision {
        id: ResourceId,
        occupied_by: AnonymousIdentityCollisionSource,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredChildOperation {
    Move,
    Import,
}

impl std::fmt::Display for DeferredChildOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Move => "move",
            Self::Import => "import",
        })
    }
}

/// Exactly one action is chosen for each materialized child. In particular,
/// takeover children never enter replacement admission as Creates.
pub(super) enum DeferredChildAction<S> {
    Create(crate::resource::ResolvedResource<S>),
    Move {
        resource: Box<crate::resource::ResolvedResource<S>>,
        from: crate::resource::ResolvedResourceId,
        origin: Option<crate::resource::LoopElementOrigin>,
    },
    Import {
        resource: crate::resource::ResolvedResource<S>,
        identifier: Value,
    },
}

impl<S: Clone> DeferredChildAction<S> {
    pub(super) fn resource(&self) -> &crate::resource::ResolvedResource<S> {
        match self {
            Self::Create(resource) | Self::Import { resource, .. } => resource,
            Self::Move { resource, .. } => resource,
        }
    }

    pub(super) fn effect(&self) -> Effect<S> {
        match self {
            Self::Create(resource) => Effect::Create(resource.clone()),
            Self::Move {
                resource,
                from,
                origin,
            } => Effect::Move {
                from: from.clone(),
                to: resource.resolved_id(),
                origin: origin.clone(),
            },
            Self::Import {
                resource,
                identifier,
            } => Effect::Import {
                id: resource.resolved_id(),
                identifier: identifier.clone(),
            },
        }
    }
}

/// The gate executes takeovers before releasing its remaining create children.
/// `None` means shutdown interrupted the read, so no ownership was transferred.
pub(super) async fn execute_deferred_takeover<S: Clone>(
    action: &DeferredChildAction<S>,
    bindings: &ResolvedBindings,
    current: &std::collections::HashMap<ResourceId, crate::resource::Current>,
    provider: &dyn crate::provider::HostProvider,
    shutdown: &crate::shutdown::ShutdownToken,
    type_checks: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    on_read: impl FnOnce(&str),
) -> Result<Option<crate::resource::SnapshotState>, super::EffectFailureKind> {
    use super::{EffectFailureKind, ImportOutcome, execute_import};

    match action {
        DeferredChildAction::Create(_) => unreachable!("only takeovers execute at the gate"),
        DeferredChildAction::Move { resource, from, .. } => {
            // Live and saved-plan planning project moved rows to their target.
            // Core callers can also supply the unprojected source row.
            let Some(crate::resource::Current::Present(present)) = current
                .get(&resource.id)
                .or_else(|| current.get(from.as_inner()))
            else {
                return Err(EffectFailureKind::message(format!(
                    "move from {from} to {} was not applied: source state is unavailable",
                    resource.id
                )));
            };
            let mut state = present.state().clone();
            state.id = resource.id.clone();
            Ok(Some(state))
        }
        DeferredChildAction::Import {
            resource,
            identifier,
        } => {
            let identifier = match crate::resolver::resolve_required_ref_value_status(
                identifier,
                bindings,
                type_checks,
            )
            .map_err(|error| {
                EffectFailureKind::execution_with_context(
                    "Import identifier resolution failed",
                    error,
                )
            })? {
                crate::resolver::ValueResolution::Present(value)
                | crate::resolver::ValueResolution::Unknown(value) => value,
                // Let the shared import boundary diagnose an unresolved
                // identifier, including an absent reference.
                crate::resolver::ValueResolution::Absent(_) => identifier.clone(),
            };
            match execute_import(
                &resource.resolved_id(),
                &identifier,
                provider,
                shutdown,
                on_read,
            )
            .await
            {
                ImportOutcome::Imported(state) => Ok(Some(state)),
                ImportOutcome::Failed(failure) => Err(failure),
                ImportOutcome::Interrupted => Ok(None),
            }
        }
    }
}

pub(super) struct DeferredMaterialization<S> {
    pub(super) admitted: crate::replacement::AdmittedReplacementEffects<S>,
    pub(super) takeovers: Vec<DeferredChildAction<S>>,
    pub(super) missing: Vec<DeferredCreateFailure>,
}

pub(super) fn pair_deferred_children<S: Clone>(
    children: Vec<crate::resource::ResolvedResource<S>>,
    takeovers: &[crate::effect::DeferredChildOp],
) -> (Vec<DeferredChildAction<S>>, Vec<DeferredCreateFailure>) {
    use crate::effect::DeferredChildOp;
    let mut pending = takeovers.iter().map(Some).collect::<Vec<_>>();
    let mut by_target = takeovers
        .iter()
        .enumerate()
        .map(|(index, operation)| (operation.target(), index))
        .collect::<std::collections::HashMap<_, _>>();
    let operation_kind = |operation: &DeferredChildOp| match operation {
        DeferredChildOp::Move { .. } => DeferredChildOperation::Move,
        DeferredChildOp::Import { .. } => DeferredChildOperation::Import,
    };
    let mut failures = Vec::new();
    for (index, operation) in takeovers.iter().enumerate() {
        let kept = by_target[operation.target()];
        if index != kept {
            pending[index] = None;
            failures.push(DeferredCreateFailure::ConflictingTakeover {
                id: operation.target().as_inner().clone(),
                kept: operation_kind(&takeovers[kept]),
                dropped: operation_kind(operation),
            });
        }
    }
    let actions = children
        .into_iter()
        .map(|resource| {
            let Some(index) = by_target.remove(&resource.resolved_id()) else {
                return DeferredChildAction::Create(resource);
            };
            match pending[index].take().expect("one operation per child") {
                DeferredChildOp::Move { from, origin, .. } => DeferredChildAction::Move {
                    resource: Box::new(resource),
                    from: from.clone(),
                    origin: origin.as_deref().cloned(),
                },
                DeferredChildOp::Import { identifier, .. } => DeferredChildAction::Import {
                    resource,
                    identifier: identifier.clone(),
                },
            }
        })
        .collect();
    failures.extend(pending.into_iter().flatten().map(|operation| {
        DeferredCreateFailure::MissingTarget {
            id: operation.target().as_inner().clone(),
            operation: operation_kind(operation),
        }
    }));
    (actions, failures)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnonymousIdentityCollisionSource {
    DesiredPlan,
    CurrentState,
    DeferredChild,
}

/// Apply-run ownership domain for IDs minted by unbound deferred loops.
pub(super) struct DeferredAnonymousIdentityGuard {
    desired: HashSet<ResourceId>,
    current: HashSet<ResourceId>,
    absorbed_current: HashSet<ResourceId>,
    materialized: HashSet<ResourceId>,
}

impl DeferredAnonymousIdentityGuard {
    pub(super) fn new(
        desired: HashSet<ResourceId>,
        current: HashSet<ResourceId>,
        absorbed_current: HashSet<ResourceId>,
    ) -> Self {
        Self {
            desired,
            current,
            absorbed_current,
            materialized: HashSet::new(),
        }
    }

    pub(super) fn admit<S: Clone>(
        &mut self,
        template: &DeferredForExpression<S>,
        admitted: &crate::replacement::AdmittedReplacementEffects<S>,
        child_offset: usize,
    ) -> Result<(), DeferredCreateFailure> {
        if !matches!(
            template.target(),
            crate::parser::DeferredForTarget::Unbound {
                template: _template
            }
        ) {
            return Ok(());
        }

        let mut batch = HashSet::new();
        for child in &admitted.effects()[child_offset..] {
            let Effect::Create(resource) = child else {
                continue;
            };
            let id = &resource.id;
            let occupied_by = if self.desired.contains(id) {
                Some(AnonymousIdentityCollisionSource::DesiredPlan)
            } else if self.current.contains(id)
                && !self.absorbed_current.contains(id)
                && !admitted.replaces_current(id)
            {
                Some(AnonymousIdentityCollisionSource::CurrentState)
            } else if self.materialized.contains(id) || !batch.insert(id.clone()) {
                Some(AnonymousIdentityCollisionSource::DeferredChild)
            } else {
                None
            };
            if let Some(occupied_by) = occupied_by {
                return Err(DeferredCreateFailure::AnonymousIdentityCollision {
                    id: id.clone(),
                    occupied_by,
                });
            }
        }
        self.materialized.extend(batch);
        Ok(())
    }

    pub(super) fn release_completed_current_delete(&mut self, id: &ResourceId) {
        self.current.remove(id);
    }
}

impl std::fmt::Display for DeferredCreateFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConflictingTakeover { id, kept, dropped } => {
                let article = match kept {
                    DeferredChildOperation::Move => "a",
                    DeferredChildOperation::Import => "an",
                };
                write!(
                    formatter,
                    "deferred-for child {id} already has {article} {kept}; conflicting {dropped} was not applied"
                )
            }
            Self::MissingTarget { id, operation } => write!(
                formatter,
                "deferred-for expansion did not produce child {id}; {operation} was not applied"
            ),
            DeferredCreateFailure::Replacement { error } => match &error.required_by {
                Some(dependents) => write!(formatter, "{}", dependents.diagnostic("")),
                None => formatter.write_str("replacement admission failed"),
            },
            DeferredCreateFailure::IterableAbsent {
                file,
                line,
                binding,
                expression,
                reference,
                empty_iterable,
                candidates: _candidates,
            } => {
                write!(
                    formatter,
                    "{}",
                    deferred_for_failure_prefix(file.as_deref(), *line, binding),
                )?;
                match reference {
                    Some(reference) => write!(
                        formatter,
                        "`{}` has no value for `{}`. If it can be missing, write `({expression} ?? {empty_iterable})` to create no resources in that case.",
                        reference.binding(),
                        reference.attribute(),
                    ),
                    None => write!(formatter, "`{expression}` has no value."),
                }
            }
            DeferredCreateFailure::ShapeMismatch {
                file,
                line,
                binding,
                expression,
                candidates: _candidates,
                mismatch,
            } => fmt_deferred_for_shape_mismatch(
                formatter,
                deferred_for_failure_prefix(file.as_deref(), *line, binding),
                expression,
                mismatch.expected_kind(),
                mismatch.got_kind(),
            ),
            DeferredCreateFailure::IterableNotCollection {
                file,
                line,
                binding,
                expression,
                expected,
                got,
            } => fmt_deferred_for_shape_mismatch(
                formatter,
                deferred_for_failure_prefix(file.as_deref(), *line, binding),
                expression,
                expected,
                got,
            ),
            DeferredCreateFailure::IterableEvaluationFailed {
                file,
                line,
                binding,
                expression,
                candidates: _candidates,
                error: _error,
            } => write!(
                formatter,
                "{}`{expression}` could not be evaluated",
                deferred_for_failure_prefix(file.as_deref(), *line, binding),
            ),
            DeferredCreateFailure::IterableUnknown {
                file,
                line,
                binding,
                expression,
                incomplete_producers,
                candidates: _candidates,
            } => {
                write!(
                    formatter,
                    "{}`{expression}` is not known yet",
                    deferred_for_failure_prefix(file.as_deref(), *line, binding),
                )?;
                if incomplete_producers.is_empty() {
                    formatter.write_str(". Run apply again to create them.")
                } else {
                    let producers = incomplete_producers
                        .iter()
                        .map(|producer| format!("`{producer}`"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let verb = if incomplete_producers.len() == 1 {
                        "was"
                    } else {
                        "were"
                    };
                    write!(
                        formatter,
                        " because {producers} {verb} only partly read. Run apply again to finish reading {producers} and create them.",
                    )
                }
            }
            DeferredCreateFailure::ValueAccess { error: _error } => {
                formatter.write_str("deferred-for value resolution failed")
            }
            DeferredCreateFailure::Directives { error: _error } => {
                formatter.write_str("deferred-for directive resolution failed")
            }
            DeferredCreateFailure::ResolveResource { error: _error } => {
                formatter.write_str("deferred-for resource resolution failed")
            }
            DeferredCreateFailure::ProviderConfig { error: _error } => {
                formatter.write_str("deferred-for provider configuration failed")
            }
            DeferredCreateFailure::EnumCanonicalization { error: _error } => {
                formatter.write_str("deferred-for enum canonicalization failed")
            }
            DeferredCreateFailure::AnonymousIdentity { error: _error } => {
                formatter.write_str("deferred-for anonymous identity failed")
            }
            DeferredCreateFailure::AnonymousIdentityCollision { id, occupied_by } => {
                let owner = match occupied_by {
                    AnonymousIdentityCollisionSource::DesiredPlan => "a desired plan resource",
                    AnonymousIdentityCollisionSource::CurrentState => {
                        "an unabsorbed current-state row"
                    }
                    AnonymousIdentityCollisionSource::DeferredChild => {
                        "another apply-time deferred child"
                    }
                };
                write!(
                    formatter,
                    "anonymous deferred-loop identity collided at `{id}`: the address is already owned by {owner}"
                )
            }
        }
    }
}

fn fmt_deferred_for_shape_mismatch(
    formatter: &mut std::fmt::Formatter<'_>,
    prefix: String,
    expression: &str,
    expected: &str,
    got: &str,
) -> std::fmt::Result {
    write!(
        formatter,
        "{prefix}expected a {expected} for `{expression}`, got {got}",
    )
}

fn deferred_for_failure_prefix(
    file: Option<&str>,
    line: usize,
    target: &DeferredForTarget,
) -> String {
    let subject = match target {
        DeferredForTarget::Bound(_) => format!("`{}`", target.display_name()),
        DeferredForTarget::Unbound { .. } => "this loop".to_owned(),
    };
    format!(
        "{}cannot create the resources of {subject}: ",
        source_location(file, line),
    )
}

fn source_location(file: Option<&str>, line: usize) -> String {
    match file {
        Some(file) => format!("{file}:{line}: "),
        None if line > 0 => format!("line {line}: "),
        None => String::new(),
    }
}

impl std::error::Error for DeferredCreateFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConflictingTakeover { .. } | Self::MissingTarget { .. } => None,
            Self::Replacement { error } => Some(error),
            Self::ValueAccess { error } => Some(error),
            Self::Directives { error } => Some(error),
            Self::ResolveResource { error } => Some(error),
            Self::ProviderConfig { error } => Some(error),
            Self::EnumCanonicalization { error } => Some(error),
            Self::AnonymousIdentity { error } => Some(error),
            Self::IterableEvaluationFailed { error, .. } => Some(error.as_ref()),
            Self::IterableAbsent {
                file: _file,
                line: _line,
                binding: _binding,
                expression: _expression,
                reference: _reference,
                empty_iterable: _empty_iterable,
                candidates: _candidates,
            } => None,
            Self::IterableUnknown {
                file: _file,
                line: _line,
                binding: _binding,
                expression: _expression,
                incomplete_producers: _incomplete_producers,
                candidates: _candidates,
            } => None,
            Self::IterableNotCollection {
                file: _file,
                line: _line,
                binding: _binding,
                expression: _expression,
                expected: _expected,
                got: _got,
            } => None,
            Self::ShapeMismatch {
                file: _file,
                line: _line,
                binding: _binding,
                expression: _expression,
                candidates: _candidates,
                mismatch: _mismatch,
            } => None,
            Self::AnonymousIdentityCollision {
                id: _id,
                occupied_by: _occupied_by,
            } => None,
        }
    }
}

fn require_deferred_iterable<'a, S, D>(
    template: &crate::parser::DeferredForExpression<
        S,
        NoPlaceholder,
        LoopSlot,
        AbsoluteBindingAddress,
        D,
    >,
    classified: crate::resource::knowledge::Classification<'a>,
    expression: &str,
    incomplete_producers: &[String],
    candidates: &[String],
) -> Result<crate::resource::knowledge::PlanIterable<'a>, DeferredCreateFailure> {
    use crate::resource::knowledge::{Classification, PlanIterable};

    let evaluation_failed = |error| DeferredCreateFailure::IterableEvaluationFailed {
        file: template.file().map(str::to_owned),
        line: template.line(),
        binding: Box::new(template.target().clone()),
        expression: expression.to_owned(),
        candidates: candidates.to_vec(),
        error: Box::new(error),
    };
    match classified {
        Classification::Known(value) => PlanIterable::from_known(value.clone()).ok_or_else(|| {
            DeferredCreateFailure::IterableNotCollection {
                file: template.file().map(str::to_owned),
                line: template.line(),
                binding: Box::new(template.target().clone()),
                expression: expression.to_owned(),
                expected: match &template.binding {
                    crate::parser::ForBinding::Map(_, _) => "map",
                    crate::parser::ForBinding::Simple(_)
                    | crate::parser::ForBinding::Indexed(_, _) => "list",
                },
                got: crate::validation::typecheck::value_kind_name(&value.to_value())
                    .to_ascii_lowercase(),
            }
        }),
        Classification::ShapeKnown(value) => {
            PlanIterable::from_shape(value).map_err(evaluation_failed)
        }
        Classification::Failed(value) => Err(evaluation_failed(value.error())),
        Classification::Pending(_) => Err(DeferredCreateFailure::IterableUnknown {
            file: template.file().map(str::to_owned),
            line: template.line(),
            binding: Box::new(template.target().clone()),
            expression: expression.to_owned(),
            incomplete_producers: incomplete_producers.to_vec(),
            candidates: candidates.to_vec(),
        }),
    }
}

/// Materialize resources for a deferred-for template using the
/// runtime values published under every binding referenced by the iterable.
/// Each resource retains its authored attribute slots through
/// anonymous identity computation and dependency materialization.
pub(super) fn materialize_deferred_create<
    S: Clone + crate::resource::AnonymousIdentityModuleSource,
>(
    template: &DeferredForExpression<S>,
    dependencies: &crate::resource::DeferredDependencyTemplate,
    bindings: &ResolvedBindings,
    identity_inputs: &DeferredIdentityInputs<'_>,
) -> Result<Vec<crate::resource::ResolvedResource<S>>, DeferredCreateFailure> {
    let expression = template.header.split_once(" in ").map_or_else(
        || crate::value::format_value(&template.iterable),
        |(_, iterable)| iterable.to_owned(),
    );
    let reference = match &template.iterable {
        Value::Deferred(DeferredValue::ResourceRef { path }) if path.segments().is_empty() => {
            // Module arguments can resolve to a reference without naming that
            // path in the authored header. Keep their wording expression-based.
            expression
                .strip_suffix(path.attribute())
                .and_then(|prefix| prefix.strip_suffix('.'))
                .filter(|binding| {
                    path.binding()
                        .strip_suffix(*binding)
                        .is_some_and(|scope| scope.is_empty() || scope.ends_with('.'))
                })
                .map(|_| path)
        }
        _ => None,
    };
    let incomplete_producers = if reference.is_some() {
        template
            .root_bindings()
            .into_iter()
            .filter(|binding| {
                matches!(
                    bindings.completeness(binding.as_str()),
                    Some(
                        BindingCompleteness::Incomplete
                            | BindingCompleteness::Unplanned
                            | BindingCompleteness::Replaced
                            | BindingCompleteness::PartialReadBack(_)
                    )
                )
            })
            .map(|binding| binding.to_string())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let candidates = template
        .reference_candidates()
        .into_iter()
        .collect::<Vec<_>>();
    let iterable = match crate::resolver::resolve_required_ref_value_status(
        &template.iterable,
        bindings,
        identity_inputs.type_checks,
    )
    .map_err(|message| DeferredCreateFailure::ValueAccess {
        error: DeferredForExpansionError::resolution(template.line(), expression.clone(), message),
    })? {
        crate::resolver::ValueResolution::Present(value) => value,
        crate::resolver::ValueResolution::Unknown(value)
            if matches!(template.target(), DeferredForTarget::Bound(_))
                && matches!(template.binding, crate::parser::ForBinding::Simple(_)) =>
        {
            value
        }
        crate::resolver::ValueResolution::Absent(_) => {
            return Err(DeferredCreateFailure::IterableAbsent {
                file: template.file().map(str::to_owned),
                line: template.line(),
                binding: Box::new(template.target().clone()),
                expression,
                reference: reference.cloned().map(Box::new),
                empty_iterable: match &template.binding {
                    crate::parser::ForBinding::Map(_, _) => "{}",
                    crate::parser::ForBinding::Simple(_)
                    | crate::parser::ForBinding::Indexed(_, _) => "[]",
                },
                candidates,
            });
        }
        crate::resolver::ValueResolution::Unknown(_) => {
            return Err(DeferredCreateFailure::IterableUnknown {
                file: template.file().map(str::to_owned),
                line: template.line(),
                binding: Box::new(template.target().clone()),
                expression,
                incomplete_producers,
                candidates,
            });
        }
    };
    let miss_policy = bindings.access_miss_policy_for_value(&template.iterable);

    let classified = iterable
        .knowledge(&crate::resource::knowledge::KnowledgeContext::apply(
            bindings,
        ))
        .map(|proof| proof.into_classification())
        .map_err(|error| DeferredCreateFailure::ValueAccess {
            error: DeferredForExpansionError::resolution(
                template.line(),
                expression.clone(),
                error.into(),
            ),
        })?;
    let require_iterable = |classified| {
        require_deferred_iterable(
            template,
            classified,
            &expression,
            &incomplete_producers,
            &candidates,
        )
    };
    let members = match template.target() {
        DeferredForTarget::Bound(bound) => {
            match crate::resource::admit_bound_for_addresses(
                &template.binding,
                bound,
                crate::resource::knowledge::ClassifiedRef::from(&classified),
                crate::resource::ForAddressMoment::Apply,
            ) {
                Ok(crate::resource::ForAddressAdmission::Admitted(members)) => {
                    Ok(crate::parser::ForChildMembers::Bound(members))
                }
                Ok(crate::resource::ForAddressAdmission::Defer(_)) => {
                    return Err(DeferredCreateFailure::IterableUnknown {
                        file: template.file().map(str::to_owned),
                        line: template.line(),
                        binding: Box::new(template.target().clone()),
                        expression: expression.clone(),
                        incomplete_producers: incomplete_producers.clone(),
                        candidates: candidates.clone(),
                    });
                }
                Ok(crate::resource::ForAddressAdmission::Reject(error)) => {
                    return Err(DeferredCreateFailure::ValueAccess {
                        error: error.into(),
                    });
                }
                Err(crate::resource::ForAdmissionFailure::Shape(mismatch)) => {
                    // Preserve the existing scalar-iterable rejection before the
                    // collection binding-pattern diagnostic.
                    require_iterable(classified)?;
                    Err(DeferredForExpansionError::ShapeMismatch(mismatch))
                }
                Err(error @ crate::resource::ForAdmissionFailure::Knowledge(_)) => {
                    return Err(DeferredCreateFailure::ValueAccess {
                        error: DeferredForExpansionError::admission_failure(
                            template.line(),
                            expression.clone(),
                            error,
                        ),
                    });
                }
            }
        }
        DeferredForTarget::Unbound { template: origin } => {
            Ok(crate::parser::ForChildMembers::Unbound {
                template: origin,
                binding: &template.binding,
                iterable: require_iterable(classified)?.for_expansion(),
            })
        }
    };
    let resources = members
        .and_then(|members| {
            crate::parser::expand_deferred_children_with_members(
                template,
                members,
                miss_policy,
                identity_inputs.type_checks,
            )
        })
        .map_err(|error| match error {
            DeferredForExpansionError::ShapeMismatch(mismatch) => {
                DeferredCreateFailure::ShapeMismatch {
                    file: template.file().map(str::to_owned),
                    line: template.line(),
                    binding: Box::new(template.target().clone()),
                    expression: expression.clone(),
                    candidates: template.reference_candidates().into_iter().collect(),
                    mismatch: Box::new(mismatch),
                }
            }
            DeferredForExpansionError::ForKey(error) => DeferredCreateFailure::ValueAccess {
                error: error.into(),
            },
            error @ (DeferredForExpansionError::UnavailableSecret(_)
            | DeferredForExpansionError::ValueAccess { .. }
            | DeferredForExpansionError::Resolution { .. }
            | DeferredForExpansionError::Knowledge { .. }
            | DeferredForExpansionError::Evaluation { .. }) => {
                DeferredCreateFailure::ValueAccess { error }
            }
            DeferredForExpansionError::Directives(error) => {
                DeferredCreateFailure::Directives { error }
            }
        })?;
    let mut resources = resources;
    if matches!(
        template.target(),
        crate::parser::DeferredForTarget::Unbound {
            template: _template
        }
    ) {
        let canonical_resources = crate::value::canonicalize_resources_with_schemas(
            &mut resources,
            identity_inputs.schemas,
        )
        .map_err(|error| DeferredCreateFailure::EnumCanonicalization { error })?;
        crate::identifier::compute_anonymous_identifiers_with_factories(
            canonical_resources,
            identity_inputs.provider_configs,
            identity_inputs.factories,
            identity_inputs.schemas,
            crate::identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived,
        )
        .map_err(|error| match error {
            crate::identifier::AnonymousIdentityComputationError::ProviderConfig(error) => {
                DeferredCreateFailure::ProviderConfig { error }
            }
            crate::identifier::AnonymousIdentityComputationError::Identity(error) => {
                DeferredCreateFailure::AnonymousIdentity { error }
            }
        })?;
    }

    resources
        .into_iter()
        .map(|resource| {
            dependencies
                .materialize(resource, identity_inputs.schemas)
                .map_err(|error| DeferredCreateFailure::ResolveResource { error })
        })
        .collect()
}

fn admit_materialized<S: Clone>(
    effect: &Effect<S>,
    children: Vec<Effect<S>>,
    schemas: &crate::schema::SchemaRegistry,
    ordinary_old: &[crate::effect::DeferredReplaceDelete],
    requirements: &crate::replacement::CreateFirstRequirements,
    existing: &crate::replacement::AdmittedReplacementEffects<S>,
) -> Result<crate::replacement::AdmittedReplacementEffects<S>, DeferredCreateFailure> {
    let mut replacements = Vec::new();
    let (absorbed_old, is_unbound) = match effect {
        Effect::DeferredReplace(payload) => (
            &payload.deletes[..],
            matches!(payload.template.target(), DeferredForTarget::Unbound { .. }),
        ),
        Effect::DeferredCreate(payload) => (
            &[][..],
            matches!(payload.template.target(), DeferredForTarget::Unbound { .. }),
        ),
        _ => unreachable!("only deferred gates materialize children"),
    };
    for child in &children {
        let Effect::Create(resource) = child else {
            continue;
        };
        let mut seen = std::collections::HashSet::new();
        let old = absorbed_old
            .iter()
            .chain(ordinary_old)
            .filter(|old| seen.insert(old.instance_key()))
            .filter(|old| {
                crate::replacement::same_state_row(&resource.resolved_id(), &old.id)
                    || (is_unbound
                        && resource.id.provider == old.id.provider
                        && resource.id.resource_type == old.id.resource_type
                        && resource.id.identity().is_some_and(|identity| {
                            resource
                                .loop_provenance
                                .legacy_candidates(identity)
                                .iter()
                                .any(|legacy| old.id.identity_str() == legacy.exact_state_name())
                        }))
            })
            .cloned()
            .collect();
        let Ok(old) = crate::effect::NonEmptyDeletes::try_new(old) else {
            continue;
        };
        let mut required_by = std::collections::BTreeSet::new();
        for id in
            std::iter::once(resource.resolved_id()).chain(old.iter().map(|old| old.id.clone()))
        {
            if let Effect::DeferredReplace(payload) = effect
                && let Some(dependents) = payload.required_by_child(&id)
            {
                required_by.extend(dependents.iter().cloned());
            }
            if let Some(dependents) = requirements.get(&id) {
                required_by.extend(dependents.iter().cloned());
            }
        }
        let mut request = crate::replacement::ReplacementRequest::new(resource.clone(), old);
        if let Ok(dependents) = crate::replacement::Dependents::try_from(required_by) {
            request = request.require_create_first(dependents);
        }
        replacements.push(request);
    }
    existing
        .with_materialized(children, replacements, schemas)
        .map_err(|error| DeferredCreateFailure::Replacement { error })
}

/// Shared inputs required to materialize deferred scheduler-meta effects.
pub(super) struct PureMetaCtx<'a, S> {
    pub(super) existing: &'a crate::replacement::AdmittedReplacementEffects<S>,
    pub(super) identity_inputs: DeferredIdentityInputs<'a>,
    pub(super) ordinary_old: &'a [crate::effect::DeferredReplaceDelete],
    pub(super) requirements: &'a crate::replacement::CreateFirstRequirements,
}

/// Pair materialized children with their owned state operations, then admit
/// only the children selected for creation. Pairing failures accompany the
/// remaining work so their failure does not discard successful sibling writes.
pub(super) fn dispatch_deferred_create<
    S: Clone + crate::resource::AnonymousIdentityModuleSource,
>(
    effect: &Effect<S>,
    template: &DeferredForExpression<S>,
    dependencies: &crate::resource::DeferredDependencyTemplate,
    bindings: &ResolvedBindings,
    ctx: &PureMetaCtx<'_, S>,
) -> Result<DeferredMaterialization<S>, DeferredCreateFailure> {
    let children =
        materialize_deferred_create(template, dependencies, bindings, &ctx.identity_inputs)?;
    let (actions, missing) = pair_deferred_children(children, effect.deferred_child_ops());
    let mut creates = Vec::new();
    let mut takeovers = Vec::new();
    for action in actions {
        match action {
            DeferredChildAction::Create(resource) => creates.push(Effect::Create(resource)),
            takeover => takeovers.push(takeover),
        }
    }
    let admitted = admit_materialized(
        effect,
        creates,
        ctx.identity_inputs.schemas,
        ctx.ordinary_old,
        ctx.requirements,
        ctx.existing,
    )?;
    Ok(DeferredMaterialization {
        admitted,
        takeovers,
        missing,
    })
}

#[cfg(test)]
mod tests {
    use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};

    use std::collections::HashMap;

    use super::*;
    use crate::binding_index::{BindingCompleteness, BindingValueSource};
    use crate::parser::{ExpandedDeferredForExpression, ForBinding};
    use crate::resource::{
        AbsoluteBindingAddress, ExpandedConcreteValue as ConcreteValue,
        ExpandedDeferredValue as DeferredValue, ExpandedValue as Value, LoopSlot, ModuleSource,
        ParsedIgnorePath, ParsedIgnorePathSegment, Resource, RootScope,
    };

    fn materialize_compiled_fixture(
        template: &ExpandedDeferredForExpression,
        bindings: &ResolvedBindings,
        identity: &DeferredIdentityInputs<'_>,
    ) -> Result<Vec<Effect>, DeferredCreateFailure> {
        let configuration = crate::parser::ExpandedParsedFile {
            upstream_states: ["up", "parent", "upstream", "primary", "fallback"]
                .into_iter()
                .map(|binding| crate::parser::UpstreamState {
                    binding: RootScope::new().resolve(binding.into()),
                    source: std::path::PathBuf::from("upstream"),
                })
                .collect(),
            ..Default::default()
        };
        let graph = crate::resolved_graph::resolve_expanded_graph(configuration.into())
            .expect("fixture upstream declarations");
        let (template, descriptor) = graph
            .compile_deferred_for(template.clone())
            .expect("fixture loop dependencies");
        materialize_deferred_create(&template, &descriptor, bindings, identity)
            .map(|resources| resources.into_iter().map(Effect::Create).collect())
    }

    fn coalesced_template() -> ExpandedDeferredForExpression {
        let scope = RootScope::new();
        let mut template_resource: Resource<ModuleSource, LoopSlot, AbsoluteBindingAddress> =
            Resource::new("test.Child", "children");
        template_resource.binding = Some(scope.resolve("children".into()));
        template_resource.set_attr(
            "name",
            crate::resource::Value::Deferred(crate::resource::DeferredValue::Placeholder(
                LoopSlot::Value,
            )),
        );
        crate::parser::DeferredForExpression::new(
            None,
            1,
            "for (_, account) in up.accounts ?? []".to_string(),
            crate::parser::DeferredForTarget::bound(
                crate::resource::absolute_binding_address_for_test("children"),
            )
            .expect("fixture binding is valid"),
            Value::Deferred(DeferredValue::Coalesce {
                value: Box::new(Value::root_resource_ref("up", "accounts", vec![])),
                default: Box::new(Value::Concrete(ConcreteValue::List(Vec::new()))),
            }),
            ForBinding::Indexed("_".into(), "account".to_string()),
            template_resource,
        )
    }

    fn materialize_for_test(
        template: &ExpandedDeferredForExpression,
        bindings: &ResolvedBindings,
    ) -> Result<Vec<Effect>, DeferredCreateFailure> {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                let schemas = crate::schema::SchemaRegistry::new();
                materialize_compiled_fixture(
                    template,
                    bindings,
                    &DeferredIdentityInputs {
                        type_checks: session,
                        provider_configs: &[],
                        factories: &[],
                        schemas: &schemas,
                    },
                )
            },
        )
    }

    #[test]
    fn issue_4418_materialization_unions_template_child_and_every_old_route() {
        use crate::effect::{
            DeferredReplaceDelete, DeferredReplacePayload, EffectGeneration, NonEmptyDeletes,
        };
        use crate::replacement::{
            AdmittedReplacementEffects, Dependent, Dependents, ReplacementLineage,
        };
        use crate::resource::{ResolvedResource, ResolvedResourceId};
        let graph = crate::resolved_graph::resolve_expanded_graph(
            crate::parser::ExpandedParsedFile {
                upstream_states: vec![crate::parser::UpstreamState {
                    binding: RootScope::new().resolve("up".into()),
                    source: "upstream".into(),
                }],
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        let (template, dependencies) = graph.compile_deferred_for(coalesced_template()).unwrap();
        let child = ResolvedResource::new(
            Resource::new("test.Child", "children[0]").with_dependency_phase(()),
        );
        let old = |route: &'static str| DeferredReplaceDelete {
            id: ResolvedResourceId::with_provider_identity(
                "",
                "test.Child",
                "children[0]",
                Some(route.into()),
            ),
            identifier: crate::provider::AppliedIdentifier::new(route).unwrap(),
            generation: EffectGeneration::Current,
            binding: Some(RootScope::new().resolve("children[0]".into())),
            directives: Default::default(),
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
            previous_attributes: Default::default(),
        };
        let first = old("old-a");
        let second = old("old-b");
        let dependent =
            |identity| Dependent::new(ResolvedResourceId::with_identity("test.Consumer", identity));
        let mut payload = DeferredReplacePayload::new(
            NonEmptyDeletes::try_new(vec![first.clone(), second.clone()]).unwrap(),
            Box::new(template),
            dependencies,
        );
        payload
            .unadmitted_request_mut()
            .require_create_first_in_place(dependent("a").into());
        payload.require_create_first_with_lineage(
            &HashMap::from([(
                child.resolved_id(),
                std::collections::BTreeSet::from([dependent("b")]),
            )]),
            &ReplacementLineage::default(),
        );
        let requirements = HashMap::from([
            (
                child.resolved_id(),
                std::collections::BTreeSet::from([dependent("c")]),
            ),
            (first.id, std::collections::BTreeSet::from([dependent("d")])),
            (
                second.id,
                std::collections::BTreeSet::from([dependent("e")]),
            ),
        ]);
        let mut schemas = crate::schema::SchemaRegistry::new();
        schemas.insert(
            "",
            PatternResourceSchema::new("test.Child")
                .with_conflicting_replacement()
                .validate()
                .unwrap(),
        );
        let old_effects = payload
            .deletes
            .iter()
            .map(DeferredReplaceDelete::to_delete_effect)
            .collect::<Vec<_>>();
        let existing = AdmittedReplacementEffects::resolve(&old_effects, &schemas, |_| {
            std::collections::BTreeMap::new()
        })
        .unwrap();
        let error = admit_materialized(
            &Effect::DeferredReplace(Box::new(payload)),
            vec![Effect::Create(child)],
            &schemas,
            &[],
            &requirements,
            &existing,
        )
        .unwrap_err();
        let DeferredCreateFailure::Replacement { error } = error else {
            panic!("expected admission error")
        };
        assert_eq!(
            error.required_by,
            Some(Dependents::try_from_iter(["a", "b", "c", "d", "e"].map(dependent)).unwrap())
        );
    }

    #[test]
    fn deferred_directive_failures_keep_their_label_and_typed_source() {
        let parsed = crate::parser::parse(
            "let up = upstream_state { source = '../upstream' }\nlet children = for flag in up.flags { mock.test.Child { name = 'child' directives { force_delete = flag } } }\n",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        ).unwrap();
        let expanded = crate::validation::deferred_types::with_session_for_test(
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                crate::module_resolver::resolve_modules_providerless(
                    crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                    &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                    session,
                    crate::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .map_err(Box::new)
            },
        )
        .map_err(|error| *error)
        .unwrap()
        .into_expanded(
            &SchemaRegistry::new(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "up",
            HashMap::from([(
                "flags".to_owned(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::String("invalid".into()),
                )])),
            )]),
            BindingValueSource::Upstream,
            BindingCompleteness::Complete,
        );
        let error =
            materialize_for_test(&expanded.deferred_for_expressions()[0], &bindings).unwrap_err();
        assert_eq!(
            error.to_string(),
            "deferred-for directive resolution failed"
        );
        let source = std::error::Error::source(&error).unwrap();
        assert!(
            source
                .downcast_ref::<crate::resource::DirectiveResolutionErrors>()
                .is_some()
        );
        assert!(
            source.to_string().contains("force_delete")
                && source.to_string().contains("got String")
        );
    }

    #[test]
    fn apply_time_coalesced_iterable_uses_present_value() {
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "up",
            HashMap::from([(
                "accounts".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    Value::Concrete(ConcreteValue::String("a".into())),
                    Value::Concrete(ConcreteValue::String("b".into())),
                ])),
            )]),
            BindingValueSource::Managed,
            BindingCompleteness::Complete,
        );

        let children = materialize_for_test(&coalesced_template(), &bindings)
            .expect("present iterable should materialize");
        assert_eq!(children.len(), 2);
    }

    #[test]
    fn deferred_create_resolves_authored_ignore_changes() {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                let mut template = coalesced_template();
                let comment = crate::resource::Value::<LoopSlot, AbsoluteBindingAddress>::Concrete(
                    crate::resource::ConcreteValue::String("managed-elsewhere".into()),
                );

                template
                    .template_attributes_mut()
                    .insert("comment".to_string(), comment);
                template.template_directives_mut().ignore_changes =
                    vec![ParsedIgnorePath::new(vec![
                        ParsedIgnorePathSegment::Attribute("comment".to_string()),
                    ])];
                let mut bindings = ResolvedBindings::default();
                bindings.set_with_completeness(
                    "up",
                    HashMap::from([(
                        "accounts".to_string(),
                        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                            ConcreteValue::String("a".into()),
                        )])),
                    )]),
                    BindingValueSource::Managed,
                    BindingCompleteness::Complete,
                );

                let mut schemas = SchemaRegistry::new();
                schemas.insert(
                    "",
                    PatternResourceSchema::new("test.Child")
                        .attribute(
                            PatternAttributeSchema::optional(
                                "comment",
                                PatternAttributeType::string(),
                            )
                            .build(),
                        )
                        .validate()
                        .expect("valid deferred child schema"),
                );
                let identity_inputs = DeferredIdentityInputs {
                    type_checks: session,
                    provider_configs: &[],
                    factories: &[],
                    schemas: &schemas,
                };
                let children = materialize_compiled_fixture(&template, &bindings, &identity_inputs)
                    .expect("deferred children must resolve authored ignore paths");

                let Effect::Create(child) = &children[0] else {
                    panic!("expected a create child");
                };
                assert_eq!(child.ignore_changes().iter().len(), 1);
            },
        );
    }

    #[test]
    fn apply_time_unbound_children_receive_anonymous_ids() {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                let parsed = crate::parser::parse(
                    "let upstream = upstream_state { source = '../upstream' }\n\
                     for value in upstream.values {\n\
                       mock.test.Child { identity_input = value }\n\
                     }\n",
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("deferred unbound loop parses");
                let parsed = crate::validation::deferred_types::with_session_for_test(
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                    |session| {
                        crate::module_resolver::resolve_modules_providerless(
                            crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                            &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                            session,
                            crate::upstream_exports::UpstreamTypeSource::Unavailable,
                        )
                        .map_err(Box::new)
                    },
                )
                .map_err(|error| *error)
                .expect("deferred fixture crosses the module-resolution seam")
                .into_expanded(
                    &crate::schema::SchemaRegistry::new(),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("deferred-loop fixture contains no parser placeholders");
                let template = &parsed.deferred_for_expressions()[0];
                let mut bindings = ResolvedBindings::default();
                bindings.set_with_completeness(
                    "upstream",
                    HashMap::from([(
                        "values".to_string(),
                        Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                            ConcreteValue::String("stable".into()),
                        )])),
                    )]),
                    BindingValueSource::Upstream,
                    BindingCompleteness::Complete,
                );
                let schema = PatternResourceSchema::new("test.Child").attribute(
                    PatternAttributeSchema::optional(
                        "identity_input",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                );
                let mut schemas = crate::schema::SchemaRegistry::new();
                schemas.insert(
                    "mock",
                    schema.validate().expect("schema fixture must be valid"),
                );
                let identity_inputs = DeferredIdentityInputs {
                    type_checks: session,
                    provider_configs: &[],
                    factories: &[],
                    schemas: &schemas,
                };

                let children = materialize_compiled_fixture(template, &bindings, &identity_inputs)
                    .expect("apply-time anonymous child materializes");

                let [Effect::Create(child)] = children.as_slice() else {
                    panic!("one concrete create child expected");
                };
                assert!(
                    child
                        .id
                        .identity_str()
                        .is_some_and(|identity| identity.starts_with("mock_test_child_"))
                );
                assert!(child.binding.is_none());
                assert!(child.loop_provenance.direct_origin().is_some());
            },
        );
    }

    #[test]
    fn apply_time_unbound_enum_identity_matches_plan_time_canonical_identity() {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                let parsed = crate::parser::parse_file(
                    "let upstream = upstream_state { source = '../upstream' }\n\
                     for value in upstream.values {\n\
                       mock.test.Child { mode = value }\n\
                     }\n",
                    std::path::Path::new("main.crn"),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("deferred unbound enum loop parses");
                let parsed = crate::validation::deferred_types::with_session_for_test(
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                    |session| {
                        crate::module_resolver::resolve_modules_providerless(
                            crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                            &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                            session,
                            crate::upstream_exports::UpstreamTypeSource::Unavailable,
                        )
                        .map_err(Box::new)
                    },
                )
                .map_err(|error| *error)
                .expect("deferred fixture crosses the module-resolution seam")
                .into_expanded(
                    &crate::schema::SchemaRegistry::new(),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("deferred-loop fixture contains no parser placeholders");
                let template = &parsed.deferred_for_expressions()[0];
                let iterable = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::enum_identifier("foo"),
                )]));
                let mut bindings = ResolvedBindings::default();
                bindings.set_with_completeness(
                    "upstream",
                    HashMap::from([("values".to_string(), iterable.clone())]),
                    BindingValueSource::Upstream,
                    BindingCompleteness::Complete,
                );
                let mode_type = PatternAttributeType::enum_(
                    crate::schema::enum_identity("Mode", Some("mock.test.Child")),
                    Some(vec!["API_A".to_string()]),
                    vec![("API_A".to_string(), "foo".to_string())],
                    None,
                    None,
                );
                let schema = PatternResourceSchema::new("test.Child").attribute(
                    PatternAttributeSchema::optional("mode", mode_type)
                        .create_only()
                        .build(),
                );
                let mut schemas = crate::schema::SchemaRegistry::new();
                schemas.insert(
                    "mock",
                    schema.validate().expect("schema fixture must be valid"),
                );
                let identity_inputs = DeferredIdentityInputs {
                    type_checks: session,
                    provider_configs: &[],
                    factories: &[],
                    schemas: &schemas,
                };

                let runtime_children =
                    materialize_compiled_fixture(template, &bindings, &identity_inputs)
                        .expect("apply-time enum child materializes");
                let [Effect::Create(runtime_child)] = runtime_children.as_slice() else {
                    panic!("one runtime child expected");
                };

                let mut plan_time_resources =
                    crate::validation::deferred_types::with_session_for_test(
                        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                        |session| {
                            crate::parser::expand_deferred_children_for_test(
                                template,
                                match iterable
                                    .knowledge(
                                        &crate::resource::knowledge::KnowledgeContext::validation(),
                                    )
                                    .map(|proof| proof.into_classification())
                                    .unwrap()
                                {
                                    crate::resource::knowledge::Classification::Known(value) => {
                                        crate::resource::knowledge::PlanIterable::from_known(value)
                                            .unwrap()
                                    }
                                    crate::resource::knowledge::Classification::ShapeKnown(
                                        value,
                                    ) => {
                                        crate::resource::knowledge::PlanIterable::from_shape(value)
                                            .unwrap()
                                    }
                                    crate::resource::knowledge::Classification::Pending(_)
                                    | crate::resource::knowledge::Classification::Failed(_) => {
                                        panic!("fixture collection has exact shape")
                                    }
                                },
                                crate::resource::AccessMissPolicy::Error,
                                session,
                            )
                        },
                    )
                    .expect("plan-time child expands");
                let canonical = crate::value::canonicalize_resources_with_schemas(
                    &mut plan_time_resources,
                    &schemas,
                )
                .expect("plan-time child canonicalizes");
                crate::identifier::compute_anonymous_identifiers_with_factories(
                    canonical,
                    &[],
                    &[],
                    &schemas,
                    crate::identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived,
                )
                .expect("plan-time anonymous identity computes");

                assert!(matches!(
                    runtime_child.get_attr("mode"),
                    Some(Value::Concrete(ConcreteValue::CanonicalEnum(value)))
                        if value.api_value() == "API_A"
                ));
                assert_eq!(
                    runtime_child.id, plan_time_resources[0].id,
                    "apply-time hashing must consume the same canonical enum representation as planning"
                );
            },
        );
    }

    #[test]
    fn apply_time_anonymous_identity_failure_preserves_the_typed_source() {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                let parsed = crate::parser::parse(
                    "let upstream = upstream_state { source = '../upstream' }\n\
                     for value in upstream.values {\n\
                       mock.test.Child { identity_input = value }\n\
                     }\n",
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("deferred unbound loop parses");
                let parsed = crate::validation::deferred_types::with_session_for_test(
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                    |session| {
                        crate::module_resolver::resolve_modules_providerless(
                            crate::config_loader::ParsedRootDirectory::from_parsed_for_test(parsed),
                            &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                            session,
                            crate::upstream_exports::UpstreamTypeSource::Unavailable,
                        )
                        .map_err(Box::new)
                    },
                )
                .map_err(|error| *error)
                .expect("deferred fixture crosses the module-resolution seam")
                .into_expanded(
                    &crate::schema::SchemaRegistry::new(),
                    &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
                )
                .expect("deferred-loop fixture contains no parser placeholders");
                let template = &parsed.deferred_for_expressions()[0];
                let mut bindings = ResolvedBindings::default();
                bindings.set_with_completeness(
                    "upstream",
                    HashMap::from([(
                        "values".to_string(),
                        Value::Concrete(ConcreteValue::List(vec![
                            Value::Concrete(ConcreteValue::String("same".into())),
                            Value::Concrete(ConcreteValue::String("same".into())),
                        ])),
                    )]),
                    BindingValueSource::Upstream,
                    BindingCompleteness::Complete,
                );
                let schema = PatternResourceSchema::new("test.Child").attribute(
                    PatternAttributeSchema::optional(
                        "identity_input",
                        PatternAttributeType::string(),
                    )
                    .create_only()
                    .build(),
                );
                let mut schemas = crate::schema::SchemaRegistry::new();
                schemas.insert(
                    "mock",
                    schema.validate().expect("schema fixture must be valid"),
                );
                let identity_inputs = DeferredIdentityInputs {
                    type_checks: session,
                    provider_configs: &[],
                    factories: &[],
                    schemas: &schemas,
                };

                let error = materialize_compiled_fixture(template, &bindings, &identity_inputs)
                    .expect_err("identical apply-time children must fail identity assignment");
                let source = std::error::Error::source(&error)
                    .expect("deferred failure must retain its typed identity source");

                assert!(
                    source
                        .downcast_ref::<crate::identifier::AnonymousIdentityError>()
                        .is_some(),
                    "unexpected source type: {source:?}",
                );
            },
        );
    }

    #[test]
    fn for_value_keys_whole_pending_collection_stays_unknown() {
        let mut template = coalesced_template();
        template.binding = ForBinding::Simple("account".to_string());
        template.header = "for account in (up.accounts ?? [])".to_string();
        template.iterable = Value::root_resource_ref("up", "accounts", vec![]);
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "parent",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Incomplete,
        );
        bindings.set_with_completeness(
            "up",
            HashMap::from([(
                "accounts".into(),
                Value::Concrete(ConcreteValue::List(vec![Value::root_resource_ref(
                    "parent",
                    "missing",
                    vec![],
                )])),
            )]),
            BindingValueSource::Upstream,
            BindingCompleteness::Complete,
        );
        let classified = template
            .iterable
            .knowledge(&crate::resource::knowledge::KnowledgeContext::apply(
                &bindings,
            ))
            .unwrap()
            .into_classification();
        assert!(
            matches!(
                classified,
                crate::resource::knowledge::Classification::Pending(_)
            ),
            "a referenced collection with unknown content supplies no member shape: {classified:?}"
        );
        let error = materialize_for_test(&template, &bindings)
            .expect_err("no child may be emitted with an unknown value key");
        assert!(
            matches!(error, DeferredCreateFailure::IterableUnknown { .. }),
            "{error}"
        );
    }

    #[test]
    fn for_value_keys_reject_apply_time_unknown_member() {
        let mut template = coalesced_template();
        template.binding = ForBinding::Simple("account".to_string());
        template.header = "for account in (up.accounts ?? [])".to_string();
        template.iterable = Value::Concrete(ConcreteValue::List(vec![Value::root_resource_ref(
            "parent",
            "missing",
            vec![],
        )]));
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "parent",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Incomplete,
        );
        let classified = template
            .iterable
            .knowledge(&crate::resource::knowledge::KnowledgeContext::apply(
                &bindings,
            ))
            .unwrap()
            .into_classification();
        assert!(
            matches!(
                classified,
                crate::resource::knowledge::Classification::ShapeKnown(_)
            ),
            "the fixture must retain collection shape: {classified:?}"
        );
        let error = materialize_for_test(&template, &bindings)
            .expect_err("an unknown member cannot be a key");
        assert!(
            matches!(
                &error,
                DeferredCreateFailure::ValueAccess {
                    error: DeferredForExpansionError::ForKey(
                        crate::resource::ForKeyError::UnknownDuringExpansion { element: 1 }
                    )
                }
            ),
            "{error:?}"
        );
        let rendered = crate::executor::render_error_chain(&error);
        assert!(
            rendered
                .contains("Element 1 is still unknown during expansion. Use `for (i, x) in ...`."),
            "{rendered}"
        );
    }

    #[test]
    fn apply_time_coalesced_iterable_uses_default_only_for_complete_miss() {
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "up",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Complete,
        );

        let children = materialize_for_test(&coalesced_template(), &bindings)
            .expect("complete missing attribute should select []");
        assert!(children.is_empty());
    }

    #[test]
    fn apply_time_coalesced_iterable_does_not_default_for_incomplete_binding() {
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "up",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Incomplete,
        );

        assert!(matches!(
            materialize_for_test(&coalesced_template(), &bindings),
            Err(DeferredCreateFailure::IterableUnknown { .. })
        ));
    }

    #[test]
    fn deferred_for_shape_failure_uses_authored_iterable() {
        let mut template = coalesced_template();
        template.binding = ForBinding::Map("key".into(), "account".into());
        template.header = "for key, account in up.accounts ?? []".into();
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "up",
            HashMap::from([(
                "accounts".into(),
                Value::Concrete(ConcreteValue::List(Vec::new())),
            )]),
            BindingValueSource::Managed,
            BindingCompleteness::Complete,
        );

        let error = materialize_for_test(&template, &bindings)
            .expect_err("a list cannot supply a map loop");
        assert!(matches!(
            &error,
            DeferredCreateFailure::ShapeMismatch { .. }
        ));
        assert_eq!(
            error.to_string(),
            "line 1: cannot create the resources of `children`: expected a map for `up.accounts ?? []`, got list",
        );
    }

    #[test]
    fn deferred_for_known_scalar_reports_its_kind_without_retry_advice() {
        use std::error::Error;

        for (scalar, got) in [
            (ConcreteValue::String("account".into()), "string"),
            (ConcreteValue::Int(7), "int"),
            (ConcreteValue::Float(crate::finite(1.5)), "float"),
            (ConcreteValue::Bool(true), "bool"),
            (
                ConcreteValue::EnumIdentifier(crate::resource::RawEnumIdentifier::parse(
                    "test.Mode.active",
                )),
                "enum",
            ),
            (
                ConcreteValue::Duration(std::time::Duration::from_secs(1)),
                "duration",
            ),
        ] {
            for (binding, expected) in [
                (ForBinding::Simple("account".into()), "list"),
                (ForBinding::Indexed("_".into(), "account".into()), "list"),
                (ForBinding::Map("key".into(), "account".into()), "map"),
            ] {
                let mut template = coalesced_template();
                template.binding = binding;
                let mut bindings = ResolvedBindings::default();
                bindings.set_with_completeness(
                    "up",
                    HashMap::from([("accounts".into(), Value::Concrete(scalar.clone()))]),
                    BindingValueSource::Managed,
                    BindingCompleteness::Complete,
                );

                let error = materialize_for_test(&template, &bindings)
                    .expect_err("a known scalar cannot supply loop members");
                assert!(
                    matches!(&error, DeferredCreateFailure::IterableNotCollection { .. }),
                    "{error:?}",
                );
                assert_eq!(
                    error.to_string(),
                    format!(
                        "line 1: cannot create the resources of `children`: expected a {expected} for `up.accounts ?? []`, got {got}",
                    ),
                );
                assert!(error.source().is_none());
            }
        }
    }

    #[test]
    fn deferred_for_failed_iterable_preserves_evaluation_source() {
        use crate::resource::knowledge::{Classification, KnowledgeContext, KnowledgeError};
        use std::error::Error;

        let failed = Value::Deferred(DeferredValue::Unavailable {
            name: crate::builtins::BuiltinFunction::env,
            args: Vec::new(),
            reason: crate::resource::UnavailableReason::from_builtin_error(
                "already attempted".into(),
            ),
            source_line: 0.into(),
        });
        for (iterable, expression, expected_classification) in [
            (failed.clone(), "env('FAILED_ITERABLE')", "failed"),
            (
                Value::Concrete(ConcreteValue::List(vec![failed])),
                "[env('FAILED_ITERABLE')]",
                "shape known",
            ),
        ] {
            let mut template = coalesced_template();
            template.header = format!("for (_, account) in {expression}");
            template.iterable = iterable;
            let bindings = ResolvedBindings::default();
            let classified = template
                .iterable
                .knowledge(&KnowledgeContext::apply(&bindings))
                .unwrap()
                .into_classification();
            let classification = match &classified {
                Classification::Failed(_) => "failed",
                Classification::ShapeKnown(_) => "shape known",
                other => panic!("expected failure evidence, got {other:?}"),
            };
            assert_eq!(classification, expected_classification);
            // The resolver rejects these failures earlier; exercise the same
            // classification consumer used by materialization directly.
            let error = require_deferred_iterable(&template, classified, expression, &[], &[])
                .err()
                .expect("failed evaluation cannot supply loop members");
            assert!(matches!(
                &error,
                DeferredCreateFailure::IterableEvaluationFailed { .. }
            ));
            let source = error
                .source()
                .expect("evaluation failure retains its typed source");
            assert!(matches!(
                source.downcast_ref::<KnowledgeError>(),
                Some(KnowledgeError::Unavailable { name, .. }) if name == "env",
            ));
            assert_eq!(
                crate::executor::render_error_chain(&error),
                format!(
                    "line 1: cannot create the resources of `children`: `{expression}` could not be evaluated\ncaused by: env(): already attempted",
                ),
            );
        }
    }

    #[test]
    fn deferred_for_missing_managed_attribute_keeps_typed_error() {
        let mut template = coalesced_template();
        template.header = "for (_, account) in up.accounts.items".into();
        template.iterable = Value::root_resource_ref("up", "accounts", vec!["items".into()]);
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "up",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Complete,
        );

        let error = materialize_for_test(&template, &bindings)
            .expect_err("the complete producer omits the iterable");
        let DeferredCreateFailure::ValueAccess {
            error: DeferredForExpansionError::Evaluation { error: source, .. },
        } = &error
        else {
            panic!("a missing managed attribute must retain its typed resolution error: {error:?}");
        };
        assert_eq!(
            source.as_ref(),
            &crate::resolver::ResolutionError::MissingManagedAttribute {
                binding: "up".into(),
                attribute: "accounts".into(),
                producer: "up".into(),
                reason: crate::binding_index::ManagedAttributeAbsenceReason::NotReturned,
            },
        );
        let message = crate::executor::render_error_chain(&error);
        assert!(message.contains("provider did not return it"), "{message}");
        assert!(
            message.contains("Set `accounts` on `up`, or remove the reference"),
            "{message}"
        );
        assert!(!message.contains("wait"), "{message}");
    }

    #[test]
    fn deferred_for_absent_nonmanaged_expression_keeps_existing_message() {
        for source in [
            BindingValueSource::DataSource,
            BindingValueSource::Composition,
        ] {
            let mut template = coalesced_template();
            template.header = "for (_, account) in up.accounts.items".into();
            template.iterable = Value::root_resource_ref("up", "accounts", vec!["items".into()]);
            let mut bindings = ResolvedBindings::default();
            bindings.set_with_completeness(
                "up",
                HashMap::new(),
                source,
                BindingCompleteness::Complete,
            );
            let error = materialize_for_test(&template, &bindings)
                .expect_err("the complete non-managed producer omits the iterable");
            assert!(matches!(
                &error,
                DeferredCreateFailure::IterableAbsent { .. }
            ));
            assert_eq!(
                error.to_string(),
                "line 1: cannot create the resources of `children`: `up.accounts.items` has no value."
            );
        }
    }

    #[test]
    fn deferred_for_unbound_failure_refers_to_this_loop() {
        let parsed = crate::parser::parse(
            "let up = upstream_state { source = '../upstream' }\nfor (_, account) in up.accounts { mock.test.Child { name = account } }\n",
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        ).unwrap();
        let DeferredForTarget::Unbound { template } =
            parsed.parsed_deferred_for_expressions()[0].target()
        else {
            panic!("expected an unbound loop");
        };
        let mut target = DeferredForTarget::Unbound {
            template: template.clone(),
        };
        target.set_loop_display_file("main.crn");
        let error = DeferredCreateFailure::IterableUnknown {
            file: Some("main.crn".into()),
            line: 2,
            binding: Box::new(target),
            expression: "up.accounts".into(),
            incomplete_producers: Vec::new(),
            candidates: vec!["up.accounts".into()],
        };
        assert_eq!(
            error.to_string(),
            "main.crn:2: cannot create the resources of this loop: `up.accounts` is not known yet. Run apply again to create them.",
        );
    }

    #[test]
    fn deferred_for_unknown_authored_binding_has_no_producer_hint() {
        let mut template = coalesced_template();
        template.header = "for (_, account) in accounts".into();
        template.iterable = Value::root_resource_ref("up", "accounts", vec![]);
        let mut bindings = ResolvedBindings::default();
        bindings.set_with_completeness(
            "up",
            HashMap::new(),
            BindingValueSource::Managed,
            BindingCompleteness::Incomplete,
        );

        let error = materialize_for_test(&template, &bindings)
            .expect_err("the resolved reference still needs a producer read");
        assert_eq!(
            error.to_string(),
            "line 1: cannot create the resources of `children`: `accounts` is not known yet. Run apply again to create them.",
        );
    }

    #[test]
    fn deferred_for_unknown_failure_names_every_incomplete_producer_in_plan_order() {
        let error = DeferredCreateFailure::IterableUnknown {
            file: Some("mod/main.crn".into()),
            line: 5,
            binding: Box::new(
                DeferredForTarget::bound(crate::resource::absolute_binding_address_for_test(
                    "r.rs",
                ))
                .unwrap(),
            ),
            expression: "producer.generated_strings".into(),
            incomplete_producers: vec!["r.producer".into(), "r.secondary".into()],
            candidates: vec![
                "r.producer.generated_strings".into(),
                "r.secondary.generated_strings".into(),
            ],
        };
        assert_eq!(
            error.to_string(),
            "mod/main.crn:5: cannot create the resources of `r.rs`: `producer.generated_strings` is not known yet because `r.producer`, `r.secondary` were only partly read. Run apply again to finish reading `r.producer`, `r.secondary` and create them.",
        );
    }

    #[test]
    fn deferred_iterable_error_reports_every_candidate_reference() {
        let mut template = coalesced_template();
        template.header = "for (_, account) in primary.items ?? fallback.items".into();
        template.iterable = Value::Deferred(DeferredValue::Coalesce {
            value: Box::new(Value::root_resource_ref("primary", "items", vec![])),
            default: Box::new(Value::root_resource_ref("fallback", "items", vec![])),
        });

        let error = materialize_for_test(&template, &ResolvedBindings::default())
            .expect_err("both unresolved candidates keep the iterable unknown");
        let DeferredCreateFailure::IterableUnknown { candidates, .. } = &error else {
            panic!("expected unknown iterable, got {error:?}");
        };
        assert_eq!(
            candidates,
            &["fallback.items".to_string(), "primary.items".to_string()],
        );
        let message = error.to_string();
        assert_eq!(
            message,
            "line 1: cannot create the resources of `children`: `primary.items ?? fallback.items` is not known yet. Run apply again to create them.",
        );
    }
}
