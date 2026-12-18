//! Position, argument availability and declaration judgements share retained syntax.
use super::*;

const MODULE_ARGUMENT_REASON: &str = "is a module argument, which is not known at validate";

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
    /// Resolve an authored default or alias to the schema's provider kind.
    pub fn provider_kind_for_instance(&self, instance: &str) -> Option<&str> {
        self.providers()
            .iter()
            .find(|provider| provider.binding.as_deref() == Some(instance))
            .or_else(|| {
                self.providers()
                    .iter()
                    .find(|provider| provider.binding.is_none() && provider.name == instance)
            })
            .map(|provider| provider.name.as_str())
    }

    /// Classify a name in the same authored namespace as declaration checks.
    pub fn provider_name_kind(
        &self,
        schemas: &SchemaRegistry,
        instance: &str,
        name: &str,
    ) -> crate::schema::ProviderNameKind {
        schemas.provider_name_kind(
            self.provider_kind_for_instance(instance)
                .unwrap_or(instance),
            name,
        )
    }

    /// The one declaration judgement used by CLI and editor analysis. An
    /// unavailable owner's table supplies no evidence about its names.
    pub(super) fn judge_provider_declarations(
        &self,
        types: Option<&ExpressionReport<B>>,
        schemas: &SchemaRegistry,
    ) -> Vec<SecretUseFinding> {
        let mut findings = Vec::new();
        let mut pending = self.expressions().roots().iter().collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert((node.authored_instance().clone(), node.node_id())) {
                continue;
            }
            pending.extend(node.authored_children());
            let (instance, name, call) = match node.authored_kind() {
                ExprKind::ProviderCall { instance, function } => {
                    (instance.as_str(), function.as_str(), true)
                }
                ExprKind::Resource {
                    provider,
                    resource_type,
                    read: _,
                } => (provider.as_str(), resource_type.as_str(), false),
                _ => continue,
            };
            let provider = self
                .provider_kind_for_instance(instance)
                // Resource blocks use provider type names even without an
                // authored instance. Calls still require an authored instance.
                .or_else(|| (!call).then_some(instance));
            let Some(provider) = provider else {
                continue;
            };
            let Some(functions) = schemas.functions(provider) else {
                continue;
            };
            let full_name = format!("{instance}.{name}");
            let declaration = functions.iter().find(|function| function.name == name);
            let message = if !call {
                declaration.map(|_| format!("{full_name} is a function, not a resource type; write it as secret({full_name}(...)) in an attribute value"))
            } else if let Err(message) = schemas.judge_function_name(provider, instance, name) {
                Some(message)
            } else if let Some(declaration) = declaration {
                declaration
                    .check_arity(&full_name, node.authored_children().len())
                    .err()
                    .or_else(|| {
                        let types = types?;
                        declaration
                            .params
                            .iter()
                            .zip(node.authored_children())
                            .find_map(|(parameter, argument)| {
                                let actual = types
                                    .expression_in(
                                        argument.authored_instance(),
                                        argument.location(),
                                    )
                                    .ok()?
                                    .static_type()
                                    .ok()?;
                                let expected =
                                    crate::validation::inference::attribute_type_to_type_expr(
                                        &parameter.attr_type,
                                        provider,
                                    );
                                let catalog = crate::parser::ProviderCustomTypes::default();
                                if matches!(
                                    crate::validation::typecheck::inferred_type_assignment(
                                        &expected, actual, &catalog
                                    ),
                                    crate::schema::TypeAssignability::Mismatch
                                ) {
                                    let got = if actual.is_string_shaped() {
                                        "String".into()
                                    } else {
                                        actual.to_string()
                                    };
                                    Some(format!(
                                        "{full_name}(): argument {} expects {}, got {got}",
                                        parameter.name,
                                        parameter.attr_type.type_name()
                                    ))
                                } else {
                                    None
                                }
                            })
                    })
            } else {
                None
            };
            if let Some(message) = message {
                findings.push(SecretUseFinding::provider_function(
                    node.location().clone(),
                    message,
                ));
            }
        }
        findings
    }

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
                self.provider_argument_status(node)
                    .err()
                    .map(|(reference, reason)| {
                        argument_message(&format!("{instance}.{function}"), &reference, reason)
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

    pub(crate) fn judge_provider_arguments(&self) -> super::SecretUseReport {
        let mut findings = Vec::new();
        let mut pending = self.expressions().roots().iter().collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node.node_id()) {
                continue;
            }
            pending.extend(node.authored_children());
            let ExprKind::ProviderCall { instance, function } = node.authored_kind() else {
                continue;
            };
            if !self.secret_uses().provider_calls.contains(&node.node_id()) {
                continue;
            }
            if let Err((reference, reason)) = self.provider_argument_status(node) {
                findings.push(SecretUseFinding::provider_function(
                    node.location().clone(),
                    argument_message(&format!("{instance}.{function}"), &reference, reason),
                ));
            }
        }
        super::SecretUseReport::from_findings(findings)
    }

    /// Share the directory's closed judgement with per-file semantic views.
    /// No evaluated value can create this evidence, and binding rewrites cannot
    /// change the availability of the accepted call-site syntax.
    pub(crate) fn retain_provider_argument_judgements(&mut self) {
        let mut results = HashMap::new();
        let mut pending = self.expressions().roots().iter().collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node.node_id()) {
                continue;
            }
            pending.extend(node.authored_children());
            if matches!(node.authored_kind(), ExprKind::ProviderCall { .. })
                && self.secret_uses().provider_calls.contains(&node.node_id())
            {
                results.insert(node.location().clone(), self.provider_argument_status(node));
            }
        }
        self.set_provider_argument_judgements(std::sync::Arc::new(ProviderArgumentJudgements(
            results,
        )));
    }

    fn provider_argument_status(
        &self,
        node: &ExprValue<crate::resource::ParserPlaceholder, B>,
    ) -> Result<KnownProviderArgumentSyntax, (String, &'static str)> {
        if let Some(result) = self.provider_argument_judgements().0.get(node.location()) {
            return result.clone();
        }
        let ExprKind::ProviderCall { instance, function } = node.authored_kind() else {
            return Err(("expression".into(), "is not known at validate"));
        };
        for argument in node.authored_children() {
            self.static_argument(
                argument,
                &mut HashSet::new(),
                &HashSet::new(),
                Vec::new(),
                None,
            )?;
        }
        Ok(KnownProviderArgumentSyntax {
            location: node.location().clone(),
            name: format!("{instance}.{function}"),
        })
    }

    /// A closed syntax judgement: an unrecognised form is never static evidence.
    fn static_argument(
        &self,
        node: &ExprValue<crate::resource::ParserPlaceholder, B>,
        active: &mut HashSet<NodeId>,
        parameters: &HashSet<NodeId>,
        mut suffix: Vec<PathSegment>,
        label: Option<String>,
    ) -> Result<(), (String, &'static str)> {
        let label = node.authored_lexical_name().map(str::to_owned).or(label);
        let unavailable = || {
            (
                label.clone().unwrap_or_else(|| "expression".into()),
                "is not known at validate",
            )
        };
        if !active.insert(node.node_id()) {
            return Err(unavailable());
        }
        let result = (|| {
            match node.authored_kind() {
                ExprKind::Scalar(
                    crate::parser::TypeExpr::String
                    | crate::parser::TypeExpr::Int
                    | crate::parser::TypeExpr::Float
                    | crate::parser::TypeExpr::Bool,
                ) => Ok(()),
                ExprKind::Parameter(_) | ExprKind::UntypedParameter
                    if parameters.contains(&node.node_id()) =>
                {
                    Ok(())
                }
                ExprKind::Convert { .. } => {
                    // Availability belongs to the operand. The existing Judge
                    // owns the rejection of conversion in function arguments.
                    match node.authored_children().first() {
                        Some(operand) => {
                            self.static_argument(operand, active, parameters, suffix, label.clone())
                        }
                        None => Err(unavailable()),
                    }
                }
                ExprKind::Access(segment) => {
                    suffix.insert(0, segment.clone());
                    match node.authored_children().first() {
                        Some(child) => {
                            self.static_argument(child, active, parameters, suffix, label.clone())
                        }
                        None => Err(unavailable()),
                    }
                }
                ExprKind::Reference {
                    binding,
                    authored_binding,
                    attribute,
                    segments,
                } => {
                    let path = argument_path(
                        authored_binding.as_str(),
                        std::iter::once(PathSegment::Field {
                            name: attribute.clone(),
                        })
                        .chain(segments.iter().cloned())
                        .chain(suffix),
                    );
                    let reason = if self.is_argument_binding(node, binding, authored_binding) {
                        MODULE_ARGUMENT_REASON
                    } else {
                        self.expressions()
                            .binding(binding)
                            .map(|definition| self.argument_origin(definition, &mut HashSet::new()))
                            .unwrap_or("is not known at validate")
                    };
                    Err((path, reason))
                }
                ExprKind::Binding {
                    binding,
                    authored_binding,
                } => {
                    let path = argument_path(authored_binding.as_str(), suffix.iter().cloned());
                    if self.is_argument_binding(node, binding, authored_binding) {
                        return Err((path, MODULE_ARGUMENT_REASON));
                    }
                    let Some(definition) = self.expressions().binding(binding) else {
                        return Err((path, "is not known at validate"));
                    };
                    if !suffix.is_empty() {
                        return Err((path, self.argument_origin(definition, &mut HashSet::new())));
                    }
                    self.static_argument(definition, active, parameters, Vec::new(), Some(path))
                }
                ExprKind::Definition => {
                    let Some(definition) = node.authored_children().first() else {
                        return Err(unavailable());
                    };
                    if !suffix.is_empty() {
                        return Err((
                            argument_path(label.as_deref().unwrap_or("expression"), suffix),
                            self.argument_origin(definition, &mut HashSet::new()),
                        ));
                    }
                    self.static_argument(definition, active, parameters, Vec::new(), label.clone())
                }
                ExprKind::Call(name) => {
                    // Every operand is checked at the call site. A pure function
                    // body can use its own parameters only through this binding.
                    for child in node.authored_children() {
                        self.static_argument(child, active, parameters, Vec::new(), None)?;
                    }
                    if crate::builtins::BuiltinFunction::from_name(name).is_some() {
                        return Ok(());
                    }
                    let Some(function) = self.expressions().roots().iter().rev().find(|function|
                        function.authored_instance() == node.authored_instance()
                            && matches!(function.authored_kind(), ExprKind::Function { name: declared, .. } if declared == name)) else {
                        return Err((name.clone(), "is not known at validate"));
                    };
                    let ExprKind::Function { signature, .. } = function.authored_kind() else {
                        return Err(unavailable());
                    };
                    let mut bound = parameters.clone();
                    for (index, id) in signature.parameter_nodes.iter().enumerate() {
                        if index < node.authored_children().len() {
                            bound.insert(*id);
                        } else if let Some(Some(default)) = signature.default_nodes.get(index)
                            && let Some(value) = function
                                .authored_children()
                                .iter()
                                .find(|child| child.node_id() == *default)
                        {
                            self.static_argument(value, active, parameters, Vec::new(), None)?;
                            bound.insert(*id);
                        }
                    }
                    let Some(body) = function.authored_children().first() else {
                        return Err(unavailable());
                    };
                    self.static_argument(body, active, &bound, Vec::new(), None)
                }
                ExprKind::Resource { .. } | ExprKind::For { .. } => Err((
                    label.clone().unwrap_or_else(|| "expression".into()),
                    self.argument_origin(node, &mut HashSet::new()),
                )),
                // These operators are static only when every operand is static.
                ExprKind::Alias
                | ExprKind::Parens
                | ExprKind::Interpolation { .. }
                | ExprKind::Integer { .. }
                | ExprKind::Boolean
                | ExprKind::If
                | ExprKind::Sequence
                | ExprKind::Coalesce => {
                    for child in node.authored_children() {
                        self.static_argument(child, active, parameters, Vec::new(), label.clone())?;
                    }
                    Ok(())
                }
                _ => Err(unavailable()),
            }
        })();
        active.remove(&node.node_id());
        result
    }

    fn is_argument_binding(
        &self,
        node: &ExprValue<crate::resource::ParserPlaceholder, B>,
        binding: &B,
        authored: &RelativeBindingName,
    ) -> bool {
        self.expressions().is_module_argument(binding)
            || self.declarations().iter().any(|declaration| {
                declaration.kind() == crate::config_loader::DeclarationKind::Argument
                    && declaration.name() == authored.as_str()
                    && declaration.location().file().path().parent()
                        == node.location().file().path().parent()
            })
    }

    /// Origin refines the diagnostic of an already rejected input; it cannot
    /// grant static authority. Follow let aliases without reclassifying values.
    fn argument_origin(
        &self,
        node: &ExprValue<crate::resource::ParserPlaceholder, B>,
        active: &mut HashSet<NodeId>,
    ) -> &'static str {
        if !active.insert(node.node_id()) {
            return "is not known at validate";
        }
        let reason = match node.authored_kind() {
            ExprKind::Resource { read: false, .. } => "is known only after apply",
            ExprKind::Binding { binding, .. } | ExprKind::Reference { binding, .. } => self
                .expressions()
                .binding(binding)
                .map(|value| self.argument_origin(value, active))
                .unwrap_or("is not known at validate"),
            ExprKind::Alias
            | ExprKind::Parens
            | ExprKind::Definition
            | ExprKind::Sequence
            | ExprKind::If
            | ExprKind::For { .. } => node
                .authored_children()
                .iter()
                .map(|value| self.argument_origin(value, active))
                .find(|reason| *reason == "is known only after apply")
                .unwrap_or("is not known at validate"),
            _ => "is not known at validate",
        };
        active.remove(&node.node_id());
        reason
    }

    #[cfg(test)]
    pub(crate) fn provider_arguments_for_test(
        &self,
        values: Vec<
            crate::resource::PublicValue<crate::resource::ParserPlaceholder, RelativeBindingName>,
        >,
    ) -> KnownProviderArguments {
        let mut pending = self.expressions().roots().iter().collect::<Vec<_>>();
        while let Some(node) = pending.pop() {
            if matches!(node.authored_kind(), ExprKind::ProviderCall { .. }) {
                return self
                    .provider_argument_syntax(node.location())
                    .unwrap()
                    .lower(values)
                    .unwrap();
            }
            pending.extend(node.authored_children());
        }
        panic!("provider-call test fixture")
    }

    /// Mint syntax authority before any argument expression is evaluated.
    pub(crate) fn provider_argument_syntax(
        &self,
        location: &DeclarationLocation,
    ) -> Result<KnownProviderArgumentSyntax, crate::parser::ParseError> {
        let mut pending = self.expressions().roots().iter().collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node.node_id()) {
                continue;
            }
            pending.extend(node.authored_children());
            let ExprKind::ProviderCall { instance, function } = node.authored_kind() else {
                continue;
            };
            if node.location() != location {
                continue;
            }
            if !self.secret_uses().provider_calls.contains(&node.node_id()) {
                return Err(crate::parser::ParseError::Leaf(
                    crate::parser::ParseErrorLeaf::ProtectedFile(Box::new(
                        crate::parser::ProtectedParseFailure::secret_positions(
                            self.judge_failed_parse(),
                        ),
                    )),
                ));
            }
            return self
                .provider_argument_status(node)
                .map_err(|(reference, reason)| {
                    argument_error(
                        location,
                        &format!("{instance}.{function}"),
                        reference,
                        reason,
                    )
                });
        }
        Err(crate::parser::ParseError::Leaf(
            crate::parser::ParseErrorLeaf::InternalError {
                expected: "retained provider argument judgement".into(),
                context: "provider argument lowering".into(),
            },
        ))
    }
}

/// Immutable syntax evidence survives per-file views and module binding maps.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProviderArgumentJudgements(
    HashMap<DeclarationLocation, Result<KnownProviderArgumentSyntax, (String, &'static str)>>,
);
impl ProviderArgumentJudgements {
    pub(crate) fn extend(&mut self, other: &Self) {
        self.0.extend(
            other
                .0
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
}

fn argument_error(
    location: &DeclarationLocation,
    callee: &str,
    reference: String,
    reason: &str,
) -> crate::parser::ParseError {
    crate::parser::ParseError::Leaf(crate::parser::ParseErrorLeaf::ProtectedFile(Box::new(
        crate::parser::ProtectedParseFailure::provider_arguments(
            super::SecretUseReport::from_findings(vec![SecretUseFinding::provider_function(
                location.clone(),
                argument_message(callee, &reference, reason),
            )]),
        ),
    )))
}

fn argument_message(callee: &str, reference: &str, reason: &str) -> String {
    format!("{callee}(): arguments must be known at plan time; {reference} {reason}")
}

fn argument_path(root: &str, segments: impl IntoIterator<Item = PathSegment>) -> String {
    use crate::resource::Subscript;
    let mut path = root.to_owned();
    for segment in segments {
        match segment {
            PathSegment::Field { name } => {
                path.push('.');
                path.push_str(&name);
            }
            PathSegment::Subscript {
                index: Subscript::Int { index },
            } => path.push_str(&format!("[{index}]")),
            PathSegment::Subscript {
                index: Subscript::Str { key },
            } => path.push_str(&format!("[\"{}\"]", key.expose_plaintext())),
        }
    }
    path
}

/// Only the closed syntax judgement can create this lowering authority.
#[derive(Debug, Clone)]
pub(crate) struct KnownProviderArgumentSyntax {
    location: DeclarationLocation,
    name: String,
}
impl KnownProviderArgumentSyntax {
    fn rejected(&self, reference: String, reason: &str) -> crate::parser::ParseError {
        argument_error(&self.location, &self.name, reference, reason)
    }
    pub(crate) fn lower(
        self,
        values: Vec<
            crate::resource::PublicValue<crate::resource::ParserPlaceholder, RelativeBindingName>,
        >,
    ) -> Result<KnownProviderArguments, crate::parser::ParseError> {
        values
            .into_iter()
            .map(|value| KnownArgument::lower(value.into_value()))
            .collect::<Option<Vec<_>>>()
            .map(KnownProviderArguments)
            .ok_or_else(|| self.rejected("argument".into(), "is not known at validate"))
    }
}

/// Owned, public and concrete by construction. No variant can carry a deferred
/// expression, reference, unknown, placeholder, or secret result.
#[derive(Clone, Default)]
pub(crate) struct KnownProviderArguments(Vec<KnownArgument>);
#[derive(Clone)]
enum KnownArgument {
    String(crate::resource::ValueString),
    Int(i64),
    Float(crate::FiniteF64),
    Bool(bool),
    Duration(std::time::Duration),
    Enum(crate::resource::RawEnumIdentifier),
    CanonicalEnum(crate::resource::CanonicalEnumValue),
    List(Vec<Self>),
    StringList(Vec<crate::resource::ValueString>),
    Map(indexmap::IndexMap<String, Self>),
}
impl KnownArgument {
    fn lower(value: crate::resource::AuthoredValue) -> Option<Self> {
        use crate::resource::{ConcreteValue as C, Value};
        match value {
            Value::Concrete(C::String(value)) => Some(Self::String(value)),
            Value::Concrete(C::Int(value)) => Some(Self::Int(value)),
            Value::Concrete(C::Float(value)) => Some(Self::Float(value)),
            Value::Concrete(C::Bool(value)) => Some(Self::Bool(value)),
            Value::Concrete(C::Duration(value)) => Some(Self::Duration(value)),
            Value::Concrete(C::EnumIdentifier(value)) => Some(Self::Enum(value)),
            Value::Concrete(C::CanonicalEnum(value)) => Some(Self::CanonicalEnum(value)),
            Value::Concrete(C::StringList(values)) => Some(Self::StringList(values)),
            Value::Concrete(C::List(values)) => values
                .into_iter()
                .map(Self::lower)
                .collect::<Option<Vec<_>>>()
                .map(Self::List),
            Value::Concrete(C::Map(values)) => values
                .into_iter()
                .map(|(key, value)| Some((key, Self::lower(value)?)))
                .collect::<Option<indexmap::IndexMap<_, _>>>()
                .map(Self::Map),
            Value::Deferred(_) => None,
            Value::Reference(never) => match never {},
            Value::Conversion(never) => match never {},
        }
    }
    fn value(&self) -> crate::resource::Value {
        use crate::resource::{ConcreteValue as C, Value};
        Value::Concrete(match self {
            Self::String(value) => C::String(value.clone()),
            Self::Int(value) => C::Int(*value),
            Self::Float(value) => C::Float(*value),
            Self::Bool(value) => C::Bool(*value),
            Self::Duration(value) => C::Duration(*value),
            Self::Enum(value) => C::EnumIdentifier(value.clone()),
            Self::CanonicalEnum(value) => C::CanonicalEnum(value.clone()),
            Self::StringList(values) => C::StringList(values.clone()),
            Self::List(values) => C::List(values.iter().map(Self::value).collect()),
            Self::Map(values) => C::Map(
                values
                    .iter()
                    .map(|(key, value)| (key.clone(), value.value()))
                    .collect(),
            ),
        })
    }
}
impl KnownProviderArguments {
    pub(crate) fn same_content(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(&other.0)
                .all(|(a, b)| crate::resource::DifferEq::differ_eq(&a.value(), &b.value()))
    }
    pub(crate) fn values(&self) -> impl Iterator<Item = crate::resource::Value> {
        self.0.iter().map(KnownArgument::value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concrete_provider_arguments_cannot_carry_deferred_inputs() {
        use crate::resource::{
            AuthoredValue, ConcreteValue, DeferredValue, ParserPlaceholder, PublicValue, Value,
        };
        let inventory = crate::parser::parse_syntax_inventory(
            "provider mock {} mock.Resource { value = secret(mock.kms.decrypt('ciphertext')) }",
            std::path::Path::new("known-arguments.crn"),
        )
        .unwrap();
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
        let resource: AuthoredValue = Value::Deferred(DeferredValue::ResourceRef {
            path: serde_json::from_value(
                serde_json::json!({"binding":"src", "attribute":"identifier"}),
            )
            .unwrap(),
        });
        let placeholder: AuthoredValue =
            Value::Deferred(DeferredValue::Placeholder(ParserPlaceholder::FnParam {
                name: "p".into(),
            }));
        for value in [
            resource.clone(),
            placeholder.clone(),
            Value::Deferred(DeferredValue::Unknown(
                crate::resource::ApplyTimeUnknown::PendingReRead(
                    crate::resource::PendingReRead::not_found(),
                ),
            )),
            Value::Concrete(ConcreteValue::List(vec![placeholder])),
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([(
                "key".into(),
                resource,
            )]))),
        ] {
            let authority = inventory
                .syntax()
                .provider_argument_syntax(location)
                .unwrap();
            assert!(
                authority
                    .lower(vec![PublicValue::admit(value).unwrap()])
                    .is_err()
            );
        }
        let arguments = inventory
            .syntax()
            .provider_argument_syntax(location)
            .unwrap()
            .lower(vec![
                PublicValue::admit(Value::Concrete(ConcreteValue::String("ciphertext".into())))
                    .unwrap(),
            ])
            .unwrap();
        assert!(matches!(
            arguments.values().next(),
            Some(Value::Concrete(ConcreteValue::String(_)))
        ));
    }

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
