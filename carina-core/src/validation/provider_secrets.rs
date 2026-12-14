//! Syntax-only provider secret admission and value-free resolution errors.
use crate::parser::{DeclarationLocation, Located, Rule};
use crate::resource::{AbsoluteBindingAddress, NoPlaceholder, ProviderEnvSecret, SecretPayload};
use pest::iterators::Pair;

/// Permission to resolve only the direct literal env call checked at its slot.
///
/// cannot_forge_authored_provider_secret_recipe:
/// ```compile_fail,E0451
/// use carina_core::validation::provider_secrets::AuthoredProviderSecret;
/// let _ = AuthoredProviderSecret { variable: "TOKEN".into() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthoredProviderSecret {
    variable: String,
}
impl AuthoredProviderSecret {
    pub fn variable(&self) -> &str {
        &self.variable
    }
    pub(crate) fn resolve(
        &self,
        provider: &str,
        attribute: &str,
        environment: &crate::EnvironmentSnapshot,
    ) -> Result<
        ProviderEnvSecret<NoPlaceholder, AbsoluteBindingAddress>,
        ProviderSecretResolutionError,
    > {
        let value = environment
            .get(&self.variable)
            .and_then(|value| value.to_str())
            .ok_or_else(|| ProviderSecretResolutionError::Unset {
                provider: provider.into(),
                attribute: attribute.into(),
                variable: self.variable.clone(),
            })?;
        if value.is_empty() {
            return Err(ProviderSecretResolutionError::Empty {
                provider: provider.into(),
                attribute: attribute.into(),
                variable: self.variable.clone(),
            });
        }
        Ok(SecretPayload::from_provider_env(
            self.variable.clone(),
            value.to_owned(),
        ))
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSecretDiagnostic {
    Form {
        provider: String,
        attribute: String,
        defaults: Vec<String>,
    },
    EnvArgument {
        provider: String,
        attribute: String,
    },
    Missing {
        provider: String,
        attribute: String,
    },
}
impl ProviderSecretDiagnostic {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Form { .. } | Self::EnvArgument { .. } => "provider-secret-form",
            Self::Missing { .. } => "provider-secret-missing",
        }
    }
    pub fn message(&self) -> String {
        use crate::provider_text::DiagnosticText;
        match self {
            Self::Form {
                provider,
                attribute,
                defaults,
            } => {
                if defaults.is_empty() {
                    format!(
                        "{} is a secret attribute of provider {}; write env(\"NAME\") directly.",
                        DiagnosticText::new(attribute),
                        DiagnosticText::new(provider)
                    )
                } else {
                    format!(
                        "{} is a secret attribute of provider {}; write env(\"NAME\") directly, or omit it to read {}.",
                        DiagnosticText::new(attribute),
                        DiagnosticText::new(provider),
                        candidate_names(defaults)
                    )
                }
            }
            Self::EnvArgument {
                provider,
                attribute,
            } => format!(
                "{} is a secret attribute of provider {}; the argument of env() must be a string literal.",
                DiagnosticText::new(attribute),
                DiagnosticText::new(provider)
            ),
            Self::Missing {
                provider,
                attribute,
            } => format!(
                "provider {} requires secret attribute {}; write {} = env(\"NAME\").",
                DiagnosticText::new(provider),
                DiagnosticText::new(attribute),
                DiagnosticText::new(attribute)
            ),
        }
    }
}
impl std::fmt::Display for ProviderSecretDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code(), self.message())
    }
}
impl std::error::Error for ProviderSecretDiagnostic {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSecretFinding {
    reason: ProviderSecretDiagnostic,
    message: String,
    location: DeclarationLocation,
}
impl ProviderSecretFinding {
    pub fn new(location: DeclarationLocation, reason: ProviderSecretDiagnostic) -> Self {
        Self {
            message: reason.message(),
            reason,
            location,
        }
    }
    pub fn code(&self) -> &'static str {
        self.reason.code()
    }
    pub fn message(&self) -> &str {
        &self.message
    }
    pub fn location(&self) -> &DeclarationLocation {
        &self.location
    }
}
impl std::fmt::Display for ProviderSecretFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Located::new(self.location.clone(), &self.reason).fmt(f)
    }
}
impl std::error::Error for ProviderSecretFinding {}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderSecretResolutionError {
    #[error(
        "provider {provider}: secret attribute {attribute} reads environment variable {variable}, which is not set"
    )]
    Unset {
        provider: String,
        attribute: String,
        variable: String,
    },
    #[error(
        "provider {provider}: secret attribute {attribute} reads environment variable {variable}, which is empty"
    )]
    Empty {
        provider: String,
        attribute: String,
        variable: String,
    },
    #[error(
        "saved plan provider {provider}: secret attribute {attribute} changed since the plan was created; run {plan} again",
        plan = crate::hint::ProjectCommand::new("plan", std::path::Path::new("."))
    )]
    Changed { provider: String, attribute: String },
    #[error("provider {provider}: secret attribute {attribute} is required; set {names}, or write {attribute} = env(\"NAME\") in the provider block", names = candidate_names(candidates))]
    RequiredDefault {
        provider: String,
        attribute: String,
        candidates: Vec<String>,
    },
}

fn candidate_names(names: &[String]) -> String {
    let names = names
        .iter()
        .map(|name| crate::provider_text::DiagnosticText::new(name).to_string())
        .collect::<Vec<_>>();
    match names.as_slice() {
        [name] => name.clone(),
        _ => format!("one of {}", names.join(", ")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderSecretForm {
    Form,
    EnvArgument,
}
impl ProviderSecretForm {
    fn diagnostic(
        self,
        provider: &str,
        attribute: &str,
        defaults: &[String],
    ) -> ProviderSecretDiagnostic {
        match self {
            Self::Form => ProviderSecretDiagnostic::Form {
                provider: provider.into(),
                attribute: attribute.into(),
                defaults: defaults.to_vec(),
            },
            Self::EnvArgument => ProviderSecretDiagnostic::EnvArgument {
                provider: provider.into(),
                attribute: attribute.into(),
            },
        }
    }
}

pub(crate) fn classify(
    expression: Pair<'_, Rule>,
) -> Result<AuthoredProviderSecret, ProviderSecretForm> {
    let primary =
        crate::parser::util::unwrap_to_primary(expression).ok_or(ProviderSecretForm::Form)?;
    let call = primary
        .into_inner()
        .next()
        .filter(|pair| pair.as_rule() == Rule::function_call)
        .ok_or(ProviderSecretForm::Form)?;
    let mut parts = call.into_inner();
    let name = parts.next().ok_or(ProviderSecretForm::Form)?;
    if name.as_str() != "env" {
        return Err(ProviderSecretForm::Form);
    }
    let args: Vec<_> = parts
        .filter(|pair| pair.as_rule() == Rule::expression)
        .collect();
    if args.len() != 1 || !crate::parser::util::expression_is_plain_string_literal(args[0].clone())
    {
        return Err(ProviderSecretForm::EnvArgument);
    }
    let primary = crate::parser::util::unwrap_to_primary(args[0].clone()).expect("plain literal");
    let string = primary.into_inner().next().expect("literal string");
    let variable = crate::parser::expressions::string_literal::parse_string_literal(string)
        .map_err(|_| ProviderSecretForm::EnvArgument)?;
    Ok(AuthoredProviderSecret { variable })
}

/// Ownership is established from a complete directory before provider values are lowered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderDeclarationScope {
    Root,
    Module,
    Unclassified,
}
impl ProviderDeclarationScope {
    pub(crate) fn for_syntax<B: crate::resource::BindingAddress>(
        syntax: &crate::parser::SyntaxInventory<B>,
    ) -> Self {
        if syntax.declarations().iter().any(|declaration| {
            matches!(
                declaration.kind(),
                crate::config_loader::DeclarationKind::Argument
                    | crate::config_loader::DeclarationKind::ModuleAttribute
            )
        }) {
            Self::Module
        } else {
            Self::Root
        }
    }
}

pub(crate) enum CheckedProviderAttribute<'a> {
    Public,
    Authored(&'a AuthoredProviderSecret),
    Unjudged,
}

pub(crate) struct CheckedProviderDeclaration {
    name: String,
    binding: Option<String>,
    scope: ProviderDeclarationScope,
    secrets: Vec<(crate::parser::AttributeKey, Option<AuthoredProviderSecret>)>,
}
impl CheckedProviderDeclaration {
    pub(crate) fn attribute(
        &self,
        key: &crate::parser::AttributeKey,
    ) -> CheckedProviderAttribute<'_> {
        match self.secrets.iter().find(|(name, _)| name == key) {
            Some((_, Some(recipe))) => CheckedProviderAttribute::Authored(recipe),
            Some((_, None)) => CheckedProviderAttribute::Unjudged,
            None => CheckedProviderAttribute::Public,
        }
    }
}

/// The sole schema/form/requiredness judgement. It never follows a value.
pub(crate) fn judge_declaration(
    declaration: &crate::parser::Located<crate::parser::elements::ProviderDeclaration>,
    context: &crate::parser::ProviderContext,
    positions: &crate::validation::secret_uses::SecretUseReport,
) -> Result<CheckedProviderDeclaration, crate::parser::ParseError> {
    use crate::parser::{ParseError, ParseErrorLeaf};
    use crate::schema::{ConfigSecrecy, SecretRequirement};
    let mut checked = CheckedProviderDeclaration {
        name: declaration.name.clone(),
        binding: declaration.binding.clone(),
        scope: declaration.scope,
        secrets: Vec::new(),
    };
    let Some(schema) = context.provider_config_schemas.get(&declaration.name) else {
        return Ok(checked);
    };
    for (name, attribute) in schema.parts() {
        let ConfigSecrecy::Secret(requirement) = attribute.secrecy() else {
            continue;
        };
        let defaults = schema
            .credential_defaults()
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let authored = declaration
            .attributes
            .iter()
            .find(|attribute| attribute.key.matches(name));
        match declaration.scope {
            ProviderDeclarationScope::Unclassified | ProviderDeclarationScope::Module => {
                if let Some(authored) = authored {
                    checked.secrets.push((authored.key.clone(), None));
                }
            }
            ProviderDeclarationScope::Root => {
                if let Some(authored) = authored {
                    let position = positions.within(&authored.value_location);
                    if !position.findings().is_empty() {
                        return Err(ParseError::Leaf(ParseErrorLeaf::ProtectedFile(Box::new(
                            crate::parser::ProtectedParseFailure::secret_positions(position),
                        ))));
                    }
                    let recipe = authored.secret_recipe.as_ref().map_err(|reason| {
                        ParseError::Leaf(ParseErrorLeaf::ProviderSecret(Box::new(
                            ProviderSecretFinding::new(
                                authored.value_location.clone(),
                                reason.diagnostic(&declaration.name, name, defaults),
                            ),
                        )))
                    })?;
                    checked
                        .secrets
                        .push((authored.key.clone(), Some(recipe.clone())));
                } else if requirement == SecretRequirement::Required && defaults.is_empty() {
                    return Err(ParseError::Leaf(ParseErrorLeaf::ProviderSecret(Box::new(
                        ProviderSecretFinding::new(
                            declaration.secret_location.clone(),
                            ProviderSecretDiagnostic::Missing {
                                provider: declaration.name.clone(),
                                attribute: name.clone(),
                            },
                        ),
                    ))));
                }
            }
        }
    }
    Ok(checked)
}

fn judge_inventory<B: crate::resource::BindingAddress>(
    syntax: &crate::parser::SyntaxInventory<B>,
    context: &crate::parser::ProviderContext,
) -> Result<Vec<CheckedProviderDeclaration>, crate::parser::ParseError> {
    let positions = syntax.judge_failed_parse();
    syntax
        .provider_declarations()
        .iter()
        .map(|declaration| judge_declaration(declaration, context, &positions))
        .collect()
}

pub(crate) fn check_inventory<B: crate::resource::BindingAddress>(
    syntax: &crate::parser::SyntaxInventory<B>,
    context: &crate::parser::ProviderContext,
) -> Result<(), crate::parser::ParseError> {
    judge_inventory(syntax, context).map(|_| ())
}

pub(crate) fn admit_sources<P: crate::resource::ValueKind, B: crate::resource::BindingAddress>(
    providers: &mut [crate::parser::ProviderConfig<P, B>],
    syntax: &crate::parser::SyntaxInventory<B>,
    context: &crate::parser::ProviderContext,
) -> Result<(), crate::parser::ParseError> {
    let checked = judge_inventory(syntax, context)?;
    for declaration in &checked {
        if declaration.scope == ProviderDeclarationScope::Unclassified {
            return Err(crate::parser::ParseError::Leaf(
                crate::parser::ParseErrorLeaf::InvalidExpression {
                    line: 1,
                    message:
                        "provider configuration requires directory ownership before resolution"
                            .into(),
                },
            ));
        }
    }
    for provider in providers {
        if let Some(declaration) = checked.iter().find(|declaration| {
            declaration.name == provider.name && declaration.binding == provider.binding
        }) {
            for (key, recipe) in &declaration.secrets {
                if let Some(recipe) = recipe {
                    provider.attributes.insert(
                        key.clone(),
                        crate::parser::ProviderConfigValue::authored(recipe.clone()),
                    );
                }
            }
        }
    }
    Ok(())
}
