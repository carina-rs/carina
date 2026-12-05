//! Reference diagnostics for authored computations use the canonical binding index.
use crate::binding_index::{BindingIndex, BindingTarget, RefType, RefTypeError};
use crate::parser::retained::{ExprKind, ExprValue, ExpressionReport};
use crate::parser::{DeclarationLocation, Located};
use crate::resource::{
    AccessPath, BindingAddress, DiagnosticScope, InsideSecret, ParserPlaceholder,
};
use crate::static_type::{InferenceError, InferenceIssue};
use std::collections::HashSet;

/// Only the reference validator constructs a reference diagnostic for a source.
pub(crate) struct ReferenceSourceFinding(Located<InferenceError>);
impl ReferenceSourceFinding {
    pub(crate) fn into_finding(self) -> Located<InferenceError> {
        self.0
    }
}

pub(crate) fn collect<E, D, B: BindingAddress>(
    file: &crate::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
    bindings: &BindingIndex<'_, B>,
    report: &ExpressionReport<B>,
) -> Vec<ReferenceSourceFinding>
where
    D: crate::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    let roots = file
        .parser_binding_metadata
        .syntax()
        .expressions()
        .reference_roots()
        .cloned()
        .collect::<Vec<_>>();
    let mut demanded = HashSet::new();
    let mut pending = roots.clone();
    while let Some(node) = pending.pop() {
        if !demanded.insert((node.secrecy_instance().clone(), node.node_id())) {
            continue;
        }
        if let ExprKind::Call(name) = node.secrecy_kind()
            && let Some(function) = report.secrecy_function(node.secrecy_instance(), name)
            && let Some(body) = function.secrecy_function_body()
        {
            pending.push(body.clone());
        }
        let dormant_body = node.secrecy_function_body().map(ExprValue::node_id);
        pending.extend(
            node.secrecy_children()
                .iter()
                .filter(|child| Some(child.node_id()) != dormant_body)
                .cloned(),
        );
    }
    struct ReferenceWalk<'a, 'schema, B: BindingAddress> {
        bindings: &'a BindingIndex<'schema, B>,
        report: &'a ExpressionReport<B>,
        demanded: HashSet<(
            crate::parser::retained::ExpressionInstance,
            crate::parser::retained::NodeId,
        )>,
        visited: HashSet<(
            crate::parser::retained::ExpressionInstance,
            crate::parser::retained::NodeId,
            Option<DeclarationLocation>,
        )>,
        findings: Vec<ReferenceSourceFinding>,
    }
    impl<B: BindingAddress> ReferenceWalk<'_, '_, B> {
        fn visit(
            &mut self,
            node: &ExprValue<ParserPlaceholder, B>,
            anchor: Option<&DeclarationLocation>,
            scope: DiagnosticScope,
            function_result: Option<&DeclarationLocation>,
        ) {
            let bindings = self.bindings;
            let report = self.report;
            if let ExprKind::Reference { binding, .. } = node.secrecy_kind()
                && bindings
                    .get(binding.as_str())
                    .is_some_and(|entry| matches!(entry.target, BindingTarget::UpstreamState(_)))
            {
                return;
            }
            if !self.visited.insert((
                node.secrecy_instance().clone(),
                node.node_id(),
                anchor.cloned(),
            )) {
                return;
            }
            let scope = if scope.is_secret() || matches!(node.secrecy_kind(), ExprKind::Secret) {
                DiagnosticScope::Secret
            } else {
                scope
            };
            let anchor = match node.secrecy_kind() {
                ExprKind::Interpolation {
                    single_reference: false,
                }
                | ExprKind::Call(_)
                | ExprKind::Integer { .. }
                | ExprKind::Boolean => anchor.or(Some(node.location())),
                ExprKind::Coalesce => {
                    let failed_access = report.reference_judgement(node).is_ok_and(|judged| {
                        matches!(
                            judged.static_type(),
                            Err(InferenceIssue::Failed(InferenceError::InvalidAccess { .. }))
                        )
                    });
                    if failed_access {
                        anchor.or_else(|| node.secrecy_children().last().map(ExprValue::location))
                    } else {
                        anchor
                    }
                }
                ExprKind::Interpolation {
                    single_reference: true,
                }
                | ExprKind::Scalar(_)
                | ExprKind::Parameter(_)
                | ExprKind::LoopSlot(_)
                | ExprKind::UntypedParameter
                | ExprKind::EmptyInterpolation
                | ExprKind::Alias
                | ExprKind::Parens
                | ExprKind::Binding { .. }
                | ExprKind::Reference { .. }
                | ExprKind::Definition
                | ExprKind::Element { .. }
                | ExprKind::Convert { .. }
                | ExprKind::If
                | ExprKind::For { .. }
                | ExprKind::Iterable(_)
                | ExprKind::List
                | ExprKind::Map(_)
                | ExprKind::NestedBlock { .. }
                | ExprKind::Sequence
                | ExprKind::Access(_)
                | ExprKind::DynamicAccess
                | ExprKind::Secret
                | ExprKind::Sink { .. }
                | ExprKind::RequireCondition
                | ExprKind::Wait
                | ExprKind::Compose
                | ExprKind::ModuleCall
                | ExprKind::Resource { .. }
                | ExprKind::Function { .. }
                | ExprKind::TypeBoundary(_)
                | ExprKind::Export
                | ExprKind::Declaration
                | ExprKind::ProviderDeclaration
                | ExprKind::Unsupported(_) => anchor,
            };
            if let ExprKind::Binding { binding, .. } = node.secrecy_kind()
                && bindings.get(binding.as_str()).is_none()
                && let Some(definition) = report.secrecy_definition(binding)
            {
                let normalized_use = node.location().normalized_source();
                self.visit(
                    definition,
                    anchor.or(Some(&normalized_use)),
                    scope,
                    function_result,
                );
            }
            let before = self.findings.len();
            for child in node.secrecy_children() {
                let mut value = child;
                while matches!(
                    value.secrecy_kind(),
                    ExprKind::Alias | ExprKind::Parens | ExprKind::Definition
                ) && value.secrecy_children().len() == 1
                {
                    value = &value.secrecy_children()[0];
                }
                if matches!(node.secrecy_kind(), ExprKind::Export)
                    && matches!(value.secrecy_kind(), ExprKind::Reference { .. })
                {
                    continue;
                }
                let result_location = node
                    .secrecy_function_body()
                    .filter(|body| body.node_id() == child.node_id())
                    .map(|body| body.secrecy_children().last().unwrap_or(body).location())
                    .or(function_result);
                self.visit(child, anchor, scope, result_location);
                if self.findings.len() > before
                    && (matches!(
                        node.secrecy_kind(),
                        ExprKind::Interpolation { .. }
                            | ExprKind::Call(_)
                            | ExprKind::Integer { .. }
                            | ExprKind::Boolean
                    ) || report
                        .reference_judgement(node)
                        .ok()
                        .and_then(|judged| judged.selector_error())
                        .is_some())
                {
                    break;
                }
            }
            if report
                .reference_judgement(node)
                .ok()
                .and_then(|judged| judged.selector_error())
                .is_some()
                && !self
                    .demanded
                    .contains(&(node.secrecy_instance().clone(), node.node_id()))
            {
                return;
            }
            if matches!(
                node.secrecy_kind(),
                ExprKind::Reference { .. } | ExprKind::Access(_)
            ) && !node.secrecy_children().iter().any(|child| {
                report
                    .reference_judgement(child)
                    .ok()
                    .and_then(|judged| judged.selector_error())
                    .is_some()
            }) && let Ok(judged) = report.reference_judgement(node)
                && let Some(error) = judged.selector_error()
                && !matches!(error, InferenceError::FunctionBodyLoopScope(_))
            {
                let finding = Located::new(
                    function_result
                        .map_or_else(|| node.location(), |result| anchor.unwrap_or(result))
                        .clone(),
                    if scope.is_secret() {
                        error.clone().inside_secret()
                    } else {
                        error.clone()
                    },
                );
                if !self.findings.iter().any(|existing| existing.0 == finding) {
                    self.findings.push(ReferenceSourceFinding(finding));
                }
                return;
            }
            let Some(anchor) = anchor else {
                return;
            };
            let error = match node.secrecy_kind() {
                ExprKind::Reference {
                    binding,
                    authored_binding,
                    attribute,
                    segments,
                } => {
                    let path = AccessPath::from_binding(
                        binding.clone(),
                        attribute.clone(),
                        segments.clone(),
                    );
                    match bindings.postfix_ref_type(&path) {
                        RefType::UnknownAttribute(RefTypeError::UnknownAttribute {
                            attribute,
                            ..
                        }) => Some(InferenceError::UnknownAttribute {
                            binding: authored_binding.to_string(),
                            attribute,
                        }),
                        RefType::UnknownAttribute(RefTypeError::InvalidAccess {
                            step,
                            actual,
                            ..
                        }) => Some(InferenceError::InvalidAccess {
                            base_type: actual,
                            step,
                        }),
                        RefType::UnknownAttribute(RefTypeError::UnknownStructField { .. }) => {
                            report.reference_judgement(node).ok().and_then(|judged| {
                                match judged.static_type() {
                                    Err(InferenceIssue::Failed(error)) => Some(error),
                                    Ok(_) | Err(InferenceIssue::NotInferable(_)) => None,
                                }
                            })
                        }
                        RefType::UnknownAttribute(
                            RefTypeError::UnknownUpstreamExport { .. }
                            | RefTypeError::UpstreamLookup { .. },
                        ) => None,
                        RefType::UnknownBinding { .. }
                            if report.secrecy_definition(binding).is_none() =>
                        {
                            None
                        }
                        RefType::Typed(_) | RefType::Unchecked | RefType::UnknownBinding { .. } => {
                            report.reference_judgement(node).ok().and_then(|judged| {
                                match judged.static_type() {
                                    Err(InferenceIssue::Failed(
                                        error @ InferenceError::InvalidAccess { .. },
                                    )) => Some(error),
                                    Ok(_)
                                    | Err(InferenceIssue::NotInferable(_))
                                    | Err(InferenceIssue::Failed(_)) => None,
                                }
                            })
                        }
                    }
                }
                ExprKind::Access(_) if self.findings.len() == before => report
                    .reference_judgement(node)
                    .ok()
                    .and_then(|judged| match judged.static_type() {
                        Err(InferenceIssue::Failed(
                            error @ (InferenceError::InvalidAccess { .. }
                            | InferenceError::InsideSecret { .. }),
                        )) => Some(error),
                        Ok(_)
                        | Err(InferenceIssue::NotInferable(_))
                        | Err(InferenceIssue::Failed(_)) => None,
                    }),
                ExprKind::Access(_)
                | ExprKind::Scalar(_)
                | ExprKind::Parameter(_)
                | ExprKind::LoopSlot(_)
                | ExprKind::UntypedParameter
                | ExprKind::EmptyInterpolation
                | ExprKind::Alias
                | ExprKind::Parens
                | ExprKind::Binding { .. }
                | ExprKind::Definition
                | ExprKind::Element { .. }
                | ExprKind::Convert { .. }
                | ExprKind::Coalesce
                | ExprKind::If
                | ExprKind::For { .. }
                | ExprKind::Iterable(_)
                | ExprKind::List
                | ExprKind::Map(_)
                | ExprKind::NestedBlock { .. }
                | ExprKind::Sequence
                | ExprKind::DynamicAccess
                | ExprKind::Secret
                | ExprKind::Sink { .. }
                | ExprKind::RequireCondition
                | ExprKind::Wait
                | ExprKind::Compose
                | ExprKind::ModuleCall
                | ExprKind::Resource { .. }
                | ExprKind::Function { .. }
                | ExprKind::TypeBoundary(_)
                | ExprKind::Export
                | ExprKind::Declaration
                | ExprKind::ProviderDeclaration
                | ExprKind::Unsupported(_)
                | ExprKind::Call(_)
                | ExprKind::Integer { .. }
                | ExprKind::Boolean
                | ExprKind::Interpolation { .. } => None,
            };
            if let Some(error) = error {
                let error = if scope.is_secret() {
                    error.inside_secret()
                } else {
                    error
                };
                self.findings
                    .push(ReferenceSourceFinding(Located::new(anchor.clone(), error)));
            }
        }
    }
    let mut walk = ReferenceWalk {
        bindings,
        report,
        demanded,
        visited: HashSet::new(),
        findings: Vec::new(),
    };
    for root in &roots {
        walk.visit(root, None, DiagnosticScope::Public, None);
    }
    walk.findings
}
