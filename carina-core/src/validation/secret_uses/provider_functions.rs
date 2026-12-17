//! Provider calls are judged from their retained syntax, before provider loading.
use super::*;

impl SecretUseFinding {
    pub(super) fn provider_function(location: DeclarationLocation, message: String) -> Self {
        Self {
            location,
            kind: SecretUseKind::ProviderFunction,
            detail: Some(message),
        }
    }
}

impl<B: BindingAddress> crate::parser::SyntaxInventory<B> {
    pub(super) fn judge_provider_functions(&self) -> Vec<SecretUseFinding> {
        let mut findings = Vec::new();
        let mut pending = self.expressions().roots().iter().collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert((node.authored_instance().clone(), node.node_id())) {
                continue;
            }
            pending.extend(node.authored_children());
            let ExprKind::ProviderCall { instance, function } = node.authored_kind() else {
                continue;
            };
            if !self.secret_uses().provider_calls.contains(&node.node_id()) {
                continue;
            }
            let provider = self
                .providers()
                .iter()
                .find(|provider| provider.binding.as_ref().unwrap_or(&provider.name) == instance);
            // Module templates inherit their caller's instances, just as resources
            // do. Instance checks run after their inventory joins the root graph.
            let reason = if !self.inherits_provider_instances() && provider.is_none() {
                Some(format!(
                    "{instance} is not a provider instance; provider functions are called as <instance>.<function>(...)"
                ))
            } else if provider.is_some_and(|provider| provider.binding.is_none())
                && self.declarations().iter().any(|binding| {
                    binding.kind() == crate::config_loader::DeclarationKind::Binding
                        && binding.name() == instance
                        && binding.location().file().path().parent()
                            == node.location().file().path().parent()
                })
                && !self
                    .providers()
                    .iter()
                    .any(|provider| provider.binding.as_ref() == Some(instance))
            {
                Some(format!(
                    "{instance} is both a let binding and a provider instance; rename the let binding"
                ))
            } else {
                node.authored_children().iter().find_map(|argument| {
                    self.argument_unavailability(argument, &mut HashSet::new(), Vec::new())
                        .map(|(reference, reason)| {
                        format!("{instance}.{function}(): arguments must be known at plan time; {reference} {reason}")
                    })
                })
            };
            if let Some(reason) = reason {
                findings.push(SecretUseFinding::provider_function(
                    node.location().clone(),
                    reason,
                ));
            }
        }
        findings
    }

    // Known lowered values do not retain whether they came from a data source
    // or upstream state. This retained walk owns the validate-time dependency
    // policy, including after those references have acquired concrete values.
    fn argument_unavailability(
        &self,
        node: &ExprValue<crate::resource::ParserPlaceholder, B>,
        seen: &mut HashSet<NodeId>,
        mut suffix: Vec<PathSegment>,
    ) -> Option<(String, &'static str)> {
        if !seen.insert(node.node_id()) {
            return None;
        }
        match node.authored_kind() {
            ExprKind::Access(segment) => {
                suffix.insert(0, segment.clone());
                return node
                    .authored_children()
                    .first()
                    .and_then(|child| self.argument_unavailability(child, seen, suffix));
            }
            ExprKind::Reference {
                binding,
                authored_binding,
                attribute,
                segments,
            } => {
                let mut path = format!("{}.{}", authored_binding.as_str(), attribute);
                for segment in segments.iter().chain(&suffix) {
                    use crate::resource::Subscript;
                    match segment {
                        PathSegment::Field { name } => {
                            path.push('.');
                            path.push_str(name);
                        }
                        PathSegment::Subscript {
                            index: Subscript::Int { index },
                        } => path.push_str(&format!("[{index}]")),
                        PathSegment::Subscript {
                            index: Subscript::Str { key },
                        } => path.push_str(&format!("[\"{}\"]", key.expose_plaintext())),
                    }
                }
                if self
                    .upstream_sources()
                    .iter()
                    .any(|source| source.detail() == binding)
                {
                    return Some((path, "is not known at validate"));
                }
                if let Some(definition) = self.expressions().binding(binding) {
                    let mut root = definition;
                    while matches!(
                        root.authored_kind(),
                        ExprKind::Alias | ExprKind::Parens | ExprKind::Definition
                    ) && let Some(child) = root.authored_children().first()
                    {
                        root = child;
                    }
                    if let ExprKind::Resource { read, .. } = root.authored_kind() {
                        return Some((
                            path,
                            if *read {
                                "is not known at validate"
                            } else {
                                "is known only after apply"
                            },
                        ));
                    }
                    return self.argument_unavailability(definition, seen, suffix);
                }
            }
            ExprKind::Binding {
                binding,
                authored_binding,
            } => {
                if let Some(definition) = self.expressions().binding(binding) {
                    let mut root = definition;
                    while matches!(
                        root.authored_kind(),
                        ExprKind::Alias | ExprKind::Parens | ExprKind::Definition
                    ) && let Some(child) = root.authored_children().first()
                    {
                        root = child;
                    }
                    if let ExprKind::Resource { read, .. } = root.authored_kind() {
                        return Some((
                            authored_binding.as_str().into(),
                            if *read {
                                "is not known at validate"
                            } else {
                                "is known only after apply"
                            },
                        ));
                    }
                    return self.argument_unavailability(definition, seen, suffix);
                }
            }
            ExprKind::Call(name) => {
                // Public user functions can capture resource/upstream values
                // even when their argument list contains only literals.
                if let Some(function) = self.expressions().roots().iter().find(|function|
                    function.authored_instance() == node.authored_instance()
                        && matches!(function.authored_kind(), ExprKind::Function { name: declared, .. } if declared == name))
                    && let Some(late) = self.argument_unavailability(function, seen, Vec::new()) {
                    return Some(late);
                }
            }
            _ => {}
        }
        node.authored_children()
            .iter()
            .find_map(|child| self.argument_unavailability(child, seen, suffix.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_read_resolution_preserves_the_authored_reference_finding() {
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let mut file = crate::parser::parse_file(
            "let src = mock.Resource { name = 'src' value = secret('private') } let dst = mock.Resource { name = 'dst' value = src.value }",
            std::path::Path::new("reference.crn"), &config,
        ).unwrap();
        let error =
            crate::parser::resolve_resource_refs_with_config(&mut file, &config).unwrap_err();
        assert_eq!(
            error.secret_position_report().unwrap().findings()[0].message(),
            SecretUseCode::SecretReference.message()
        );
        assert!(!format!("{error:?} {error}").contains("private"));
    }

    #[test]
    fn misplaced_provider_calls_never_evaluate_their_arguments() {
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for expression in [
            "mock.kms.decrypt(secret('F12_PRIVATE_CIPHERTEXT'))",
            "mock.kms.decrypt('public-ciphertext', secret('F12_PRIVATE_KEY'))",
            "mock.kms.decrypt(env('F12_PRIVATE_UNSET'))",
        ] {
            let error = crate::parser::parse_file(
                &format!("provider mock {{}} let value = {expression}"),
                std::path::Path::new("misplaced.crn"),
                &config,
            )
            .unwrap_err();
            let report = error
                .secret_position_report()
                .expect("the authored judgement precedes argument evaluation");
            assert!(report.findings().iter().any(|finding| finding.message() == "mock.kms.decrypt() returns a secret value; write it as secret(mock.kms.decrypt(...))"));
            assert!(!format!("{error:?} {error}").contains("F12_PRIVATE"));
        }
    }

    #[test]
    fn provider_argument_captured_resource_is_late_but_pure_user_function_is_static() {
        for (body, expected) in [("src.identifier", true), ("upper(c)", false)] {
            let source = format!(
                "provider mock {{}} let src = mock.Resource {{ name = 'src' }} fn ciphertext(c: String): String {{ {body} }} let dst = mock.Resource {{ name = 'dst' value = secret(mock.kms.decrypt(ciphertext('AQID'))) }}"
            );
            let inventory =
                crate::parser::parse_syntax_inventory(&source, std::path::Path::new("capture.crn"))
                    .unwrap();
            let report = inventory
                .syntax()
                .judge_with_schemas(None, SecretUseSchemaSource::Unavailable);
            assert_eq!(!report.findings().is_empty(), expected, "{report:?}");
            if expected {
                assert_eq!(
                    report.findings()[0].message(),
                    "mock.kms.decrypt(): arguments must be known at plan time; src.identifier is known only after apply"
                );
            }
        }
    }
}
