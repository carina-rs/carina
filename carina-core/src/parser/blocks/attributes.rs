//! `arguments { }`, `attributes { }`, `exports { }` block parsers and the
//! `directives { }` meta-argument extractor.
//!
//! Extracted from `parser/mod.rs` per #2263 (part 2/2).

use crate::parser::ParsedValue as Value;
use crate::parser::ParserValidationBlock as ValidationBlock;
use crate::parser::Rule;
use crate::parser::ast::{
    ArgumentParameter, AttributeParameter, BoundaryExpression, ExportParameter, SourceSpan,
};
use crate::parser::context::{ParseContext, first_inner, next_pair};
use crate::parser::error::{ParseError, ParseWarning};
use crate::parser::expressions::string_literal::parse_string_value;
use crate::parser::expressions::validate_expr::{
    ConstraintStringPosition, parse_constraint_string, parse_validate_expr,
};
use crate::parser::grammar::PreprocessedFile;
use crate::parser::types::parse_type_expr;
use crate::parser::{ParserRequireBlock as RequireBlock, ProviderContext};
use crate::parser::{parse_expression, parse_expression_eval};
use crate::resource::{ConcreteValue, DeferredValue};

fn parse_boundary_expression(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
) -> Result<BoundaryExpression, ParseError> {
    let line = pair.line_col().0;
    let eval = parse_expression_eval(pair, ctx)?;
    if let Some(handle) = eval.structural_handle_ref() {
        let Some(handle) = handle.resource_handle() else {
            return Err(ParseError::from_eval_value(
                crate::eval_value::EvalValueError::BareStructuralHandle(handle.bare_error()),
                line,
            ));
        };
        return Ok(BoundaryExpression::Handle(handle));
    }
    eval.into_public_value()
        .map(BoundaryExpression::Value)
        .map_err(|error| ParseError::from_eval_value(error, line))
}

pub(in crate::parser) struct ParsedArgumentsBlock {
    pub arguments: Vec<ArgumentParameter>,
    pub requires: Vec<RequireBlock>,
}

/// Parse arguments block. See `register_argument_binding` for the
/// incremental scoping discipline that lets a later argument's default
/// expression reference earlier arguments (#2393).
pub(in crate::parser) fn parse_arguments_block(
    pair: pest::iterators::Pair<Rule>,
    config: &ProviderContext,
    ctx: &mut ParseContext,
    preprocessed_file: &PreprocessedFile,
    _source_file: &std::path::Path,
    warnings: &mut Vec<ParseWarning>,
) -> Result<ParsedArgumentsBlock, ParseError> {
    let mut arguments = Vec::new();
    let mut requires = Vec::new();

    for param in pair.into_inner() {
        match param.as_rule() {
            Rule::require_statement => {
                requires.push(parse_require_statement(param, ctx, preprocessed_file)?)
            }
            Rule::arguments_param => {
                let mut param_inner = param.into_inner();
                let name = next_pair(&mut param_inner, "parameter name", "arguments block")?
                    .as_str()
                    .to_string();
                let type_pair =
                    next_pair(&mut param_inner, "type expression", "arguments parameter")?;
                let type_expr =
                    parse_type_expr(type_pair, config, warnings, Some(preprocessed_file))?;

                let mut description = None;
                let mut default = None;
                let mut validations = Vec::new();

                if let Some(next) = param_inner.next() {
                    if next.as_rule() == Rule::arguments_param_block {
                        for attr in next.into_inner() {
                            if attr.as_rule() == Rule::arguments_param_attr {
                                let inner_attr =
                                    first_inner(attr, "attribute", "arguments_param_attr")?;
                                match inner_attr.as_rule() {
                                    Rule::arg_description_attr => {
                                        let string_pair = first_inner(
                                            inner_attr,
                                            "string",
                                            "arg_description_attr",
                                        )?;
                                        let value = parse_string_value(string_pair, ctx)?;
                                        if let Value::Concrete(ConcreteValue::String(s)) = value {
                                            description = Some(s.into_plaintext());
                                        }
                                    }
                                    Rule::arg_default_attr => {
                                        let expr_pair = first_inner(
                                            inner_attr,
                                            "expression",
                                            "arg_default_attr",
                                        )?;
                                        default = Some(
                                            parse_expression(expr_pair, ctx)?
                                                .projection()
                                                .expect("materialized parser expression")
                                                .clone(),
                                        );
                                    }
                                    Rule::arg_validation_block => {
                                        let mut rule = None;
                                        let mut error_msg = None;
                                        for vattr in inner_attr.into_inner() {
                                            if vattr.as_rule() == Rule::validation_block_attr {
                                                let inner_vattr = first_inner(
                                                    vattr,
                                                    "validation_block_attr",
                                                    "validation_block_attr",
                                                )?;
                                                match inner_vattr.as_rule() {
                                                    Rule::validation_condition_attr => {
                                                        let validate_pair = first_inner(
                                                            inner_vattr,
                                                            "validate_expr",
                                                            "validation_condition_attr",
                                                        )?;
                                                        let source_span = SourceSpan::from_pest(
                                                            &validate_pair,
                                                            preprocessed_file,
                                                        );
                                                        let location = ctx
                                                            .declaration_location(&validate_pair);
                                                        rule = Some((
                                                        parse_validate_expr(validate_pair, ctx, crate::parser::ConstraintStringPosition::ValidationCondition)?,
                                                        source_span,
                                                        location,
                                                    ));
                                                    }
                                                    Rule::validation_error_message_attr => {
                                                        let string_pair = first_inner(
                                                            inner_vattr,
                                                            "string",
                                                            "validation_error_message_attr",
                                                        )?;
                                                        let value =
                                                            parse_string_value(string_pair, ctx)?;
                                                        if let Value::Concrete(
                                                            ConcreteValue::String(s),
                                                        ) = value
                                                        {
                                                            error_msg = Some(s.into_plaintext());
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }
                                        if let Some((condition, source_span, location)) = rule {
                                            validations.push(ValidationBlock::new_in_source(
                                                condition,
                                                error_msg,
                                                source_span,
                                                location,
                                            ));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    } else {
                        // Simple form: the next element is the default expression itself.
                        default = Some(
                            parse_expression(next, ctx)?
                                .projection()
                                .expect("materialized parser expression")
                                .clone(),
                        );
                    }
                }

                register_argument_binding(ctx, &name, &type_expr);
                arguments.push(ArgumentParameter {
                    name,
                    static_type: type_expr,
                    default: default
                        .map(crate::resource::PublicValue::admit)
                        .transpose()?,
                    description,
                    validations,
                });
            }
            rule => unreachable!(
                "arguments_block contains only require_statement or arguments_param, got {rule:?}"
            ),
        }
    }

    Ok(ParsedArgumentsBlock {
        arguments,
        requires,
    })
}

/// Register an argument name as a lexical binding so subsequent expressions
/// (later argument defaults, resource bodies, etc.) resolve it as a
/// module-argument placeholder rather than a literal string. Without this
/// incremental registration, `${other_arg}` inside a default would have no
/// in-scope binding and degrade to the literal string `"other_arg"` (#2393).
///
/// The caller's argument shape, not the annotation, decides whether this
/// placeholder is substituted as a value or a structural handle. Keeping the
/// body representation neutral avoids guessing before provider schemas are
/// available; expansion later applies access to a value or a canonical handle
/// base according to the typed call-site argument.
fn register_argument_binding(
    ctx: &mut ParseContext,
    name: &str,
    type_expr: &crate::parser::TypeExpr,
) {
    let resource_type = match type_expr {
        crate::parser::TypeExpr::Ref(resource_type) => Some(resource_type),
        crate::parser::TypeExpr::DottedUnresolved(resource_type)
            if ctx.config.resource_types.contains(&(
                resource_type.provider.clone(),
                resource_type.resource_type.clone(),
            )) =>
        {
            Some(resource_type)
        }
        crate::parser::TypeExpr::String
        | crate::parser::TypeExpr::Bool
        | crate::parser::TypeExpr::Int
        | crate::parser::TypeExpr::Float
        | crate::parser::TypeExpr::Duration
        | crate::parser::TypeExpr::Simple(_)
        | crate::parser::TypeExpr::UnloadedSchemaType(_)
        | crate::parser::TypeExpr::List(_)
        | crate::parser::TypeExpr::Map(_)
        | crate::parser::TypeExpr::DottedUnresolved(_)
        | crate::parser::TypeExpr::SchemaType { .. }
        | crate::parser::TypeExpr::Struct { .. }
        | crate::parser::TypeExpr::StringLiteral(_)
        | crate::parser::TypeExpr::Union(_) => None,
    };
    if let Some(resource_type) = resource_type {
        ctx.set_structural_binding(
            name.to_string(),
            crate::eval_value::UnexpandedStructuralHandle::module_parameter(
                name,
                resource_type.clone(),
            ),
        );
        ctx.unmark_seeded(name);
        return;
    }
    if let crate::parser::TypeExpr::Ref(resource_type) = type_expr {
        ctx.set_structural_binding(
            name.to_owned(),
            crate::eval_value::UnexpandedStructuralHandle::module_parameter(
                name,
                resource_type.clone(),
            ),
        );
        ctx.unmark_seeded(name);
        return;
    }
    ctx.set_argument_variable(
        name.to_string(),
        Value::Deferred(DeferredValue::Placeholder(
            crate::resource::ParserPlaceholder::ModuleArgument {
                name: name.to_string(),
                diagnostic: Default::default(),
            },
        )),
        Some(type_expr.clone()),
    );
    // The local declaration is the real one for this file; drop the
    // seed mark (if any) so a later real duplicate (`let <name> = ...`
    // in the same file) is still flagged. #2817.
    ctx.unmark_seeded(name);
}

/// Parse attributes block
pub(in crate::parser) fn parse_attributes_block(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    preprocessed_file: &PreprocessedFile,
    source_file: &std::path::Path,
    warnings: &mut Vec<ParseWarning>,
) -> Result<Vec<AttributeParameter>, ParseError> {
    let mut attribute_params = Vec::new();

    for param in pair.into_inner() {
        if param.as_rule() == Rule::attributes_param {
            let source_span = SourceSpan::from_pest(&param, preprocessed_file);
            let mut source_location = super::super::DeclarationLocation::from_pair(
                &param,
                preprocessed_file,
                source_file,
            );
            let mut param_inner = param.into_inner();
            let name_pair = next_pair(&mut param_inner, "parameter name", "attributes block")?;
            let name_location = ctx.declaration_location(&name_pair);
            let name = name_pair.as_str().to_string();

            // Check whether the next inner pair is a type_expr or an expression
            let next = next_pair(
                &mut param_inner,
                "type or expression",
                "attributes parameter",
            )?;
            let value_location;
            let (type_expr, value) = if next.as_rule() == Rule::type_expr {
                // Has explicit type annotation: name: type = expr
                source_location = ctx.declaration_location(&next);
                let type_expr = Some(parse_type_expr(
                    next,
                    ctx.config,
                    warnings,
                    Some(preprocessed_file),
                )?);
                let expr = next_pair(&mut param_inner, "value expression", "attributes parameter")?;
                value_location = ctx.declaration_location(&expr);
                let value = Some(parse_boundary_expression(expr, ctx)?);
                (type_expr, value)
            } else {
                // No type annotation: name = expr
                value_location = ctx.declaration_location(&next);
                let value = Some(parse_boundary_expression(next, ctx)?);
                (None, value)
            };

            attribute_params.push(
                AttributeParameter::new_in_source(
                    name,
                    type_expr,
                    value,
                    source_span,
                    source_location,
                )
                .with_value_location(value_location)
                .with_name_location(name_location),
            );
        }
    }

    Ok(attribute_params)
}

pub(in crate::parser) fn parse_exports_block(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    preprocessed_file: &PreprocessedFile,
    source_file: &std::path::Path,
    warnings: &mut Vec<ParseWarning>,
) -> Result<Vec<ExportParameter>, ParseError> {
    let mut export_params = Vec::new();

    for param in pair.into_inner() {
        if param.as_rule() == Rule::exports_param {
            let source_span = SourceSpan::from_pest(&param, preprocessed_file);
            let mut source_location = super::super::DeclarationLocation::from_pair(
                &param,
                preprocessed_file,
                source_file,
            );
            let mut param_inner = param.into_inner();
            let name_pair = next_pair(&mut param_inner, "parameter name", "exports block")?;
            let name_location = ctx.declaration_location(&name_pair);
            let name = name_pair.as_str().to_string();

            let next = next_pair(&mut param_inner, "type or expression", "exports parameter")?;
            let value_location;
            let (type_expr, value) = if next.as_rule() == Rule::type_expr {
                source_location = ctx.declaration_location(&next);
                let type_expr = Some(parse_type_expr(
                    next,
                    ctx.config,
                    warnings,
                    Some(preprocessed_file),
                )?);
                let expr = next_pair(&mut param_inner, "value expression", "exports parameter")?;
                value_location = ctx.declaration_location(&expr);
                let value = Some(parse_boundary_expression(expr, ctx)?);
                (type_expr, value)
            } else {
                value_location = ctx.declaration_location(&next);
                let value = Some(parse_boundary_expression(next, ctx)?);
                (None, value)
            };

            export_params.push(
                ExportParameter::new_in_source(
                    name,
                    type_expr,
                    value,
                    source_span,
                    source_location,
                )
                .with_value_location(value_location)
                .with_name_location(name_location),
            );
        }
    }

    Ok(export_params)
}

/// Parse a require statement: `require <validate_expr>, "error message"`
fn parse_require_statement(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    preprocessed_file: &PreprocessedFile,
) -> Result<RequireBlock, ParseError> {
    let mut inner = pair.into_inner();
    let _keyword = inner.next().expect("require_statement keyword");
    let condition_pair = next_pair(&mut inner, "validate_expr", "require statement")?;
    // Constraint diagnostics belong to the offending expression, not to the
    // beginning of a potentially multi-line `require` statement.
    let source_span = SourceSpan::from_pest(&condition_pair, preprocessed_file);
    let location = ctx.declaration_location(&condition_pair);
    let condition = parse_validate_expr(
        condition_pair,
        ctx,
        ConstraintStringPosition::RequireCondition,
    )?;
    let message_pair = next_pair(&mut inner, "string", "require statement")?;
    let error_message =
        parse_constraint_string(message_pair, ctx, ConstraintStringPosition::RequireMessage)?;
    Ok(RequireBlock::new_in_source(
        condition,
        error_message,
        source_span,
        location,
    ))
}
