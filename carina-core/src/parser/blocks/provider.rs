//! `provider <name> { ... }` block parser.
//!
//! Extracted from `parser/mod.rs` per #2263 (part 2/2).

use crate::parser::ParseErrorLeaf;
use crate::parser::ParsedValue as Value;
use crate::parser::ParserProviderConfig as ProviderConfig;
use crate::parser::ProviderLoadingConfig;
use crate::parser::Rule;
use crate::parser::context::{ParseContext, first_inner, next_pair};
use crate::parser::error::ParseError;
use crate::parser::expressions::string_literal::parse_string_literal;
use crate::parser::grammar::{ParserBindingName, ProviderKindAttribute, ProviderSyntaxIssue};
use crate::parser::parse_expression;
use crate::parser::util::{expression_is_plain_string_literal, unwrap_to_primary};
use crate::resource::ConcreteValue;
use crate::version_constraint::VersionConstraint;
use indexmap::IndexMap;

pub(in crate::parser) fn parse_provider_loading_header(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    binding_name: Option<&ParserBindingName>,
) -> Result<ProviderLoadingConfig, ParseError> {
    let mut inner = pair.into_inner();
    let provider = ParserBindingName::from_identifier_pair(next_pair(
        &mut inner,
        "provider name",
        "provider block",
    )?);
    let name = provider.as_str().to_owned();

    let mut literals = IndexMap::new();
    for attr_pair in inner {
        if attr_pair.as_rule() == Rule::attribute {
            let (attr_line, _) = attr_pair.as_span().start_pos().line_col();
            let mut attr_inner = attr_pair.into_inner();
            let key = ctx.authored_key(next_pair(
                &mut attr_inner,
                "attribute name",
                "provider block",
            )?);
            let value_pair = next_pair(&mut attr_inner, "attribute value", "provider block")?;
            if !key.matches("source") && !key.matches("version") && !key.matches("revision") {
                continue;
            }
            if !expression_is_plain_string_literal(value_pair.clone()) {
                let location = ctx.declaration_location(&value_pair);
                let span = location.span();
                let report = ctx.secret_position_report().within(&location);
                if report.findings().iter().any(|finding| {
                    finding.position_kind()
                        == Some(crate::validation::secret_uses::SecretPositionKind::ConfigurationAttribute)
                        && span.contains(finding.location().span())
                }) {
                    return Err(ParseError::Leaf(ParseErrorLeaf::ProtectedFile(
                        Box::new(crate::parser::ProtectedParseFailure::secret_positions(report)),
                    )));
                }
                return Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                    line: attr_line,
                    message: format!("Provider '{name}': '{key}' must be a string literal"),
                }));
            }
            let primary = unwrap_to_primary(value_pair).expect("plain string literal primary");
            let string = first_inner(primary, "string literal", "provider loading attribute")?;
            literals.insert(key, (parse_string_literal(string)?, attr_line));
        }
    }

    let source = match literals.shift_remove("source") {
        Some((source, line)) => Some(source.parse().map_err(|error| {
            ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                line,
                message: format!("Provider '{name}': {error}"),
            })
        })?),
        None => None,
    };

    let version = match literals.shift_remove("version") {
        Some((version, line)) => Some(VersionConstraint::parse(&version).map_err(|error| {
            let message = format!("Provider '{name}': {error}");
            ParseError::Leaf(ParseErrorLeaf::InvalidExpression { line, message })
        })?),
        None => None,
    };

    let revision = literals
        .shift_remove("revision")
        .map(|(revision, _line)| revision);

    // Validate that version and revision are mutually exclusive
    if version.is_some() && revision.is_some() {
        return Err(ProviderSyntaxIssue::VersionAndRevision {
            provider: &provider,
        }
        .into_parse_error());
    }

    if let Some(binding) = binding_name {
        for (field, present) in [
            (ProviderKindAttribute::Source, source.is_some()),
            (ProviderKindAttribute::Version, version.is_some()),
            (ProviderKindAttribute::Revision, revision.is_some()),
        ] {
            if present {
                return Err(ProviderSyntaxIssue::NamedKindAttribute {
                    field,
                    binding,
                    provider: &provider,
                }
                .into_parse_error());
            }
        }
    }

    Ok(ProviderLoadingConfig::from_header_parts(
        name,
        binding_name.map(|binding| binding.as_str().to_owned()),
        source,
        version,
        revision,
    ))
}

pub(in crate::parser) fn parse_provider_block(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
) -> Result<ProviderConfig, ParseError> {
    parse_provider_config(pair, ctx, None)
}

fn parse_provider_config(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    binding_name: Option<&ParserBindingName>,
) -> Result<ProviderConfig, ParseError> {
    use crate::validation::provider_secrets::{CheckedProviderAttribute, ProviderDeclarationScope};
    let declaration = ctx.provider_declaration(
        pair.clone(),
        binding_name.map(|name| name.as_str().to_owned()),
    );
    let checked = crate::validation::provider_secrets::judge_declaration(
        &declaration,
        ctx.config,
        &ctx.secret_position_report(),
    )?;
    if checked.scope() == ProviderDeclarationScope::Module {
        return Ok(ProviderConfig {
            name: declaration.name.clone(),
            binding: declaration.binding.clone(),
            attributes: declaration
                .attributes
                .iter()
                .filter(|attr| {
                    !attr.key.matches("source")
                        && !attr.key.matches("version")
                        && !attr.key.matches("revision")
                })
                .map(|attr| {
                    (
                        attr.key.clone(),
                        crate::parser::ProviderConfigValue::Unjudged,
                    )
                })
                .collect(),
            source: None,
            version: None,
            revision: None,
            default_tags: Default::default(),
            unresolved_attributes: Default::default(),
        });
    }
    let loading = parse_provider_loading_header(pair.clone(), ctx, binding_name)?;
    let mut inner = pair.into_inner();
    next_pair(&mut inner, "provider name", "provider block")?;
    let mut attributes = crate::parser::ConfigurationAttributes::new();
    for attr_pair in inner {
        if attr_pair.as_rule() == Rule::attribute {
            let mut attr_inner = attr_pair.into_inner();
            let key = ctx.authored_key(next_pair(
                &mut attr_inner,
                "attribute name",
                "provider block",
            )?);
            if key.matches("source") || key.matches("version") || key.matches("revision") {
                continue;
            }
            let expression = next_pair(&mut attr_inner, "attribute value", "provider block")?;
            match checked.attribute(&key) {
                CheckedProviderAttribute::Authored(recipe) => {
                    attributes.insert(
                        key,
                        crate::parser::ProviderConfigValue::authored(recipe.clone()),
                    );
                }
                CheckedProviderAttribute::Unjudged => {
                    attributes.insert(key, crate::parser::ProviderConfigValue::Unjudged);
                }
                CheckedProviderAttribute::Public => {
                    let value = parse_expression(expression, ctx)?
                        .projection()
                        .expect("materialized parser expression")
                        .clone();
                    attributes.insert(
                        key,
                        crate::parser::ProviderConfigValue::public(
                            crate::resource::PublicValue::admit(value)?,
                        ),
                    );
                }
            }
        }
    }

    let mut unresolved_attributes = crate::parser::ConfigurationAttributes::new();
    let default_tags = match attributes.shift_remove("default_tags") {
        Some(crate::parser::ProviderConfigValue::Resolved(value)) => {
            match value.into_scoped_value() {
                Value::Concrete(ConcreteValue::Map(tags)) => {
                    crate::parser::ConfigurationAttributes::from_literal_map(tags)
                }
                other => {
                    unresolved_attributes.insert("default_tags".to_string(), other);
                    crate::parser::ConfigurationAttributes::new()
                }
            }
        }
        Some(crate::parser::ProviderConfigValue::Unjudged) => {
            crate::parser::ConfigurationAttributes::new()
        }
        Some(
            crate::parser::ProviderConfigValue::Authored(_)
            | crate::parser::ProviderConfigValue::Saved(_),
        ) => return Err(crate::resource::SecretInPublicPosition.into()),
        None => crate::parser::ConfigurationAttributes::new(),
    };

    Ok(ProviderConfig {
        name: loading.name().to_owned(),
        binding: loading.binding().map(str::to_owned),
        source: loading.source().cloned(),
        version: loading.version().cloned(),
        revision: loading.revision().map(str::to_owned),
        attributes,
        default_tags: default_tags.into_try_map(crate::resource::PublicValue::admit)?,
        unresolved_attributes: unresolved_attributes
            .into_try_map(crate::resource::PublicValue::admit)?,
    })
}

/// Parse a `provider <kind> { ... }` expression used as the RHS of a
/// `let` binding. `source` / `version` / `revision` describe **how to
/// load** the provider plugin and are properties of the kind, not of
/// an individual instance — declaring them on a named instance would
/// invite divergent plugin versions per instance, so they are rejected
/// here in favour of the single top-level `provider <kind>` block.
pub(in crate::parser) fn parse_provider_expr(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    binding_name: &ParserBindingName,
) -> Result<ProviderConfig, ParseError> {
    parse_provider_config(pair, ctx, Some(binding_name))
}
