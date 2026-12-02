//! Pipe (`|>`), function-composition (`>>`), and null-coalescing (`??`)
//! expression parsers.
//!
//! Together with [`super::primary::parse_primary_eval`] these form the
//! `EvalValue`-returning expression chain. They can carry a closure
//! through the chain (partial application); upstream callers lower the
//! final `EvalValue` to a `Value` at the type boundary.

use crate::eval_value::EvalValue;
use crate::parser::ParseErrorLeaf;
use crate::parser::ParsedValue as Value;
use crate::parser::context::ExpressionMode;
use crate::parser::expressions::integer_arithmetic::parse_additive_expr_with_mode;
use crate::parser::functions::{
    apply_parser_closure, evaluate_user_function_eval, lower_function_arguments,
    record_deferred_function_type_check, reject_builtin_handle_arguments,
};
use crate::parser::{
    ParseContext, ParseError, Rule, eval_type_name, is_static_eval, next_pair,
    parse_expression_eval,
};
use crate::resource::DeferredValue;

/// Apply one `|> function(extra_args...)` step.
///
/// Both ordinary expressions and the extended top-level `let` parser use
/// this exact desugaring path so closure handling, Ref-typed user-function
/// arguments, and deferred calls cannot drift.
pub(crate) fn apply_pipe_step(
    value: EvalValue,
    func_name: String,
    extra_args: Vec<EvalValue>,
    ctx: &ParseContext,
    line: usize,
    column: usize,
    location: crate::parser::DeclarationLocation,
) -> Result<EvalValue, ParseError> {
    let evaluation = ctx.resume_evaluation(&ctx.evaluation_site_at(&location));
    evaluation
        .evaluate(|| {
            let mut eval_args = extra_args;
            eval_args.push(value);
            if let Some(EvalValue::Closure {
                name: fn_name,
                captured_args,
                remaining_arity,
            }) = ctx.get_variable(&func_name)
            {
                return apply_parser_closure(
                    fn_name,
                    captured_args,
                    *remaining_arity,
                    eval_args,
                    ctx,
                    line,
                );
            }

            if crate::builtins::builtin_arity(&func_name).is_some() {
                reject_builtin_handle_arguments(&eval_args, line)?;
            }

            if let Some(user_fn) = ctx.resolved_user_function(&func_name) {
                if !ctx.config.custom_types_loaded() {
                    let arguments = lower_function_arguments(eval_args.clone(), line)?;
                    record_deferred_function_type_check(
                        &user_fn,
                        &arguments,
                        ctx,
                        line,
                        Some(column),
                        location.clone(),
                    );
                }
                if !ctx.seeded_user_functions.contains(&func_name)
                    && eval_args.iter().all(is_static_eval)
                {
                    return evaluate_user_function_eval(&user_fn, eval_args, ctx, line)
                        .map(EvalValue::from_value);
                }
                let args = lower_function_arguments(eval_args, line)?;
                record_deferred_function_type_check(
                    &user_fn,
                    &args,
                    ctx,
                    line,
                    Some(column),
                    location,
                );
                return Ok(EvalValue::from_value(Value::Deferred(
                    DeferredValue::ResolvedFunctionCall {
                        function: user_fn,
                        functions: ctx.shared_user_function_scope(),
                        args,
                        source_line: (line).into(),
                    },
                )));
            }

            let builtin = crate::builtins::Builtin::from_name(&func_name).ok_or_else(|| {
                ParseError::Leaf(ParseErrorLeaf::UnknownFunction {
                    name: func_name.clone(),
                    line,
                    column,
                })
            })?;

            if let Some(arity) = crate::builtins::builtin_arity(&func_name)
                && eval_args.len() < arity
                && eval_args.iter().all(is_static_eval)
            {
                return crate::builtins::evaluate_builtin_with_config(
                    &func_name,
                    &eval_args,
                    ctx.config,
                    line.into(),
                )
                .map_err(|message| {
                    ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                        line,
                        message: format!("{func_name}(): {message}"),
                    })
                });
            }
            crate::parser::functions::construct_builtin_call(builtin, eval_args, ctx, line)
        })
        .map_err(Into::into)
}

pub(crate) fn parse_coalesce_expr(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
) -> Result<EvalValue, ParseError> {
    parse_coalesce_expr_with_mode(pair, ctx, &ExpressionMode::untyped())
}

pub(crate) fn parse_coalesce_expr_with_mode(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    mode: &ExpressionMode<'_>,
) -> Result<EvalValue, ParseError> {
    let evaluation = ctx.evaluation_site(&pair);
    evaluation
        .evaluate(|| {
            if let Some(postfix) = forwarded_postfix(&pair) {
                let value = super::primary::parse_postfix_eval_with_mode(postfix, ctx, mode)?;
                ctx.record_retained_eval(&pair, &value);
                return Ok(value);
            }

            let line = pair.line_col().0;
            let mut values = pair
                .into_inner()
                .map(|pair| {
                    let syntax = pair.clone();
                    let value = parse_pipe_expr_with_mode(pair, ctx, mode)?;
                    ctx.record_retained_eval(&syntax, &value);
                    Ok::<_, ParseError>(value)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut result = values
                .pop()
                .expect("coalesce_expr grammar requires at least one pipe_expr");

            // `??` is right-associative: `a ?? b ?? c` is `a ?? (b ?? c)`.
            // Parse every operand before folding so syntax and diagnostics in later
            // defaults are retained even when an earlier concrete value wins.
            while let Some(value) = values.pop() {
                result = combine_coalesce_operands(value, result, line)?;
            }
            Ok(result)
        })
        .map_err(Into::into)
}

// Precedence layers with one operand have no evaluation policy. Peel them
// without keeping a recursive frame per layer for nested branch expressions.
fn forwarded_postfix<'i>(
    pair: &pest::iterators::Pair<'i, Rule>,
) -> Option<pest::iterators::Pair<'i, Rule>> {
    let mut pair = pair.clone();
    loop {
        use super::EvaluationForm;
        match super::evaluation_form(pair.as_rule()) {
            EvaluationForm::Forwarding => {
                let mut children = pair.into_inner();
                let child = children.next()?;
                if children.next().is_some() {
                    return None;
                }
                pair = child;
            }
            EvaluationForm::Postfix => return Some(pair),
            EvaluationForm::List
            | EvaluationForm::Map
            | EvaluationForm::If
            | EvaluationForm::Expression
            | EvaluationForm::Other => return None,
        }
    }
}

pub(crate) fn combine_coalesce_operands(
    value: EvalValue,
    default: EvalValue,
    line: usize,
) -> Result<EvalValue, ParseError> {
    if matches!(value, EvalValue::PendingValue(_)) {
        return Ok(value);
    }
    if matches!(default, EvalValue::PendingValue(_)) {
        return Ok(default);
    }
    match value {
        // A concrete user value is present by construction. Do not fold a
        // computed structural value merely because its payload currently
        // looks concrete: doing so would discard its parser metadata.
        EvalValue::User(value) => {
            let present = match value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
            {
                Ok(crate::resource::knowledge::Classification::Known(known)) => !known.is_secret(),
                Ok(crate::resource::knowledge::Classification::ShapeKnown(_)) => true,
                Ok(
                    crate::resource::knowledge::Classification::Pending(_)
                    | crate::resource::knowledge::Classification::Failed(_),
                )
                | Err(_) => false,
            };
            if present {
                return Ok(EvalValue::User(value));
            }
            let default = default
                .into_value()
                .map_err(|error| ParseError::from_eval_value(error, line))?;
            Ok(EvalValue::from_value(Value::Deferred(
                DeferredValue::Coalesce {
                    value: Box::new(value.into_value()),
                    default: Box::new(default),
                },
            )))
        }
        EvalValue::ComputedWithUnexpandedStructuralHandles { value, metadata } => {
            let default = default
                .into_value()
                .map_err(|error| ParseError::from_eval_value(error, line))?;
            Ok(EvalValue::computed(
                Value::Deferred(DeferredValue::Coalesce {
                    value: Box::new(value.into_value()),
                    default: Box::new(default),
                }),
                Some(metadata),
            ))
        }
        other => {
            let value = other
                .into_value()
                .map_err(|error| ParseError::from_eval_value(error, line))?;
            let default = default
                .into_value()
                .map_err(|error| ParseError::from_eval_value(error, line))?;
            Ok(EvalValue::from_value(Value::Deferred(
                DeferredValue::Coalesce {
                    value: Box::new(value),
                    default: Box::new(default),
                },
            )))
        }
    }
}

fn parse_compose_expr_with_mode(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    mode: &ExpressionMode<'_>,
) -> Result<EvalValue, ParseError> {
    let evaluation = ctx.evaluation_site(&pair);
    evaluation
        .evaluate(|| {
            let mut inner = pair.into_inner();
            let has_composition = inner.clone().count() > 1;
            let first = next_pair(&mut inner, "additive expression", "compose expression")?;
            let operand_mode = has_composition.then(ExpressionMode::untyped);
            let operand_mode = operand_mode.as_ref().unwrap_or(mode);
            let mut value = parse_additive_expr_with_mode(first, ctx, operand_mode)?;

            // Collect remaining primaries for >> composition
            for rhs_pair in inner {
                let rhs = parse_additive_expr_with_mode(rhs_pair, ctx, operand_mode)?;

                value = combine_compose_operands(value, rhs, &evaluation)?;
            }

            Ok(value)
        })
        .map_err(Into::into)
}

pub(crate) fn combine_compose_operands(
    value: EvalValue,
    rhs: EvalValue,
    evaluation: &crate::parser::evaluation::ScopedEvaluation,
) -> Result<EvalValue, ParseError> {
    evaluation
        .evaluate(|| combine_compose_operands_inner(value, rhs))
        .map_err(Into::into)
}

fn combine_compose_operands_inner(
    value: EvalValue,
    rhs: EvalValue,
) -> Result<EvalValue, ParseError> {
    if !value.is_closure() {
        return Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: format!(
                "left side of >> must be a Closure (partially applied function), got {}",
                eval_type_name(&value)
            ),
        }));
    }
    if !rhs.is_closure() {
        return Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: format!(
                "right side of >> must be a Closure (partially applied function), got {}",
                eval_type_name(&rhs)
            ),
        }));
    }

    let functions = if let EvalValue::Closure {
        name,
        captured_args,
        ..
    } = &value
        && name == "__compose__"
    {
        let mut functions = captured_args.clone();
        functions.push(rhs);
        functions
    } else {
        vec![value, rhs]
    };

    Ok(EvalValue::closure("__compose__", functions, 1))
}

fn parse_pipe_call(
    value: EvalValue,
    call: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
) -> Result<EvalValue, ParseError> {
    let location = ctx.declaration_location(&call);
    let (line, column) = call.line_col();
    let mut parts = call.into_inner();
    let name = next_pair(&mut parts, "function name", "pipe function call")?
        .as_str()
        .to_string();
    let args = parts
        .map(|arg| parse_expression_eval(arg, ctx))
        .collect::<Result<Vec<_>, _>>()?;
    apply_pipe_step(value, name, args, ctx, line, column, location)
}

/// Lower only the public prefix. The attribute evaluator owns an authorized
/// final intrinsic; this ordinary evaluator has no intrinsic execution arm.
pub(super) fn parse_public_pipe_prefix<'i>(
    pair: pest::iterators::Pair<'i, Rule>,
    ctx: &ParseContext,
) -> Result<(EvalValue, pest::iterators::Pair<'i, Rule>), ParseError> {
    let evaluation = ctx.evaluation_site(&pair);
    evaluation
        .evaluate(|| {
            let line = pair.line_col().0;
            let mut inner = pair.into_inner();
            let compose = next_pair(&mut inner, "compose expression", "pipe expression")?;
            let mut calls = inner.collect::<Vec<_>>();
            let last = calls.pop().ok_or_else(|| {
                ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                    line,
                    message: "expected a final pipe call".into(),
                })
            })?;
            let mut value = parse_compose_expr_with_mode(compose, ctx, &ExpressionMode::untyped())?;
            for call in calls {
                value = parse_pipe_call(value, call, ctx)?;
            }
            Ok((value, last))
        })
        .map_err(Into::into)
}

pub(crate) fn parse_pipe_expr_with_mode(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    mode: &ExpressionMode<'_>,
) -> Result<EvalValue, ParseError> {
    let evaluation = ctx.evaluation_site(&pair);
    evaluation
        .evaluate(|| {
            let mut inner = pair.into_inner();
            let has_pipe = inner.clone().count() > 1;
            let compose = next_pair(&mut inner, "compose expression", "pipe expression")?;
            let operand_mode = has_pipe.then(ExpressionMode::untyped);
            let mut value =
                parse_compose_expr_with_mode(compose, ctx, operand_mode.as_ref().unwrap_or(mode))?;

            // Desugar pipe: `x |> f(args)` becomes `f(x, args)`
            for func_call_pair in inner {
                value = parse_pipe_call(value, func_call_pair, ctx)?;
            }

            Ok(value)
        })
        .map_err(Into::into)
}
