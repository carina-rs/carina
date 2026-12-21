//! Attribute evaluation owns the literal spine. Ordinary evaluation never
//! constructs an intrinsic, including when the syntax inventory cannot see it.

use crate::parser::ParseErrorLeaf;
use indexmap::IndexMap;
use pest::iterators::Pair;

use crate::eval_value::ParsedSinkValue;
use crate::parser::context::{ExpressionMode, ParseContext, next_pair};
use crate::parser::{ParseError, ParsedValue as Value, Rule};
use crate::resource::{
    AuthoredConcreteValue as ConcreteValue, AuthoredDeferredValue as DeferredValue, PublicValue,
};

fn literal_root(mut pair: Pair<'_, Rule>) -> Pair<'_, Rule> {
    loop {
        if !matches!(
            pair.as_rule(),
            Rule::expression
                | Rule::coalesce_expr
                | Rule::pipe_expr
                | Rule::compose_expr
                | Rule::additive_expr
                | Rule::multiplicative_expr
                | Rule::postfix_expr
                | Rule::primary
        ) {
            return pair;
        }
        let mut children = pair.clone().into_inner();
        let Some(child) = children.next() else {
            return pair;
        };
        if children.next().is_some() {
            return pair;
        }
        pair = child;
    }
}

pub(crate) fn evaluate(
    pair: Pair<'_, Rule>,
    ctx: &ParseContext,
    mode: &ExpressionMode<'_>,
) -> Result<ParsedSinkValue, ParseError> {
    let line = pair.line_col().0;
    let root = literal_root(pair.clone());
    let permitted = if root.as_rule() == Rule::function_call {
        let location = ctx.declaration_location(&root);
        ctx.allowed_secret_positions
            .iter()
            .find(|position| position.location() == &location)
            .map(|position| (position, location, root.clone(), false))
    } else if root.as_rule() == Rule::pipe_expr {
        let last = root.clone().into_inner().next_back();
        last.and_then(|call| {
            let expression_location = ctx.declaration_location(&root);
            let call_location = ctx.declaration_location(&call);
            ctx.allowed_secret_positions
                .iter()
                .find(|position| {
                    position.location() == &expression_location
                        || position.location() == &call_location
                })
                .map(|position| (position, position.location().clone(), call, true))
        })
    } else {
        None
    };
    if let Some((position, location, call, piped)) = permitted {
        let threaded = if piped {
            Some(
                super::pipe::parse_public_pipe_prefix(root.clone(), ctx)?
                    .0
                    .into_public_value()
                    .map_err(|error| ParseError::from_eval_value(error, line))?,
            )
        } else {
            None
        };
        let mut parts = call.into_inner();
        let _name = next_pair(&mut parts, "intrinsic name", "attribute intrinsic")?;
        let arguments = parts.collect::<Vec<_>>();
        if !piped && arguments.len() == 1 {
            let payload = literal_root(arguments[0].clone());
            if payload.as_rule() == Rule::provider_call {
                let call_location = ctx.declaration_location(&payload);
                let arguments_authority = ctx.provider_argument_syntax(&call_location)?;
                if ctx.defer_provisional_static_conditions {
                    return Ok(ParsedSinkValue::AwaitingProviderArguments);
                }
                let mut call = payload.into_inner();
                let name = next_pair(&mut call, "provider function name", "secret payload")?;
                let (instance, function) = name
                    .as_str()
                    .split_once('.')
                    .expect("qualified provider call");
                let args = call
                    .map(|argument| public_argument(argument, ctx, line))
                    .collect::<Result<Vec<_>, _>>()?;
                let args = arguments_authority.lower(args)?;
                return Ok(ParsedSinkValue::Ready(Value::Deferred(
                    DeferredValue::ProviderFunction(position.provider_call(
                        instance.to_owned(),
                        function.to_owned(),
                        args,
                        mode.provider_function_site(),
                    )),
                )));
            }
        }
        let parts = arguments.into_iter();
        let mut args = parts
            .map(|arg| {
                let expression = crate::parser::parse_expression(arg, ctx)?;
                let value = expression
                    .projection()
                    .ok_or_else(|| {
                        ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                            line,
                            message: "expected a public value for the secret payload".into(),
                        })
                    })?
                    .clone();
                // Keep unresolved/unavailable payloads for the normal demand phase.
                let value =
                    crate::parser::functions::try_evaluate_fn_value(value.clone(), ctx, line)
                        .unwrap_or(value);
                PublicValue::admit(value)
                    .map_err(|error| ParseError::from_resolution(error.into(), line))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.inside_secret_at(line))?;
        if let Some(value) = threaded {
            let original = value.into_value();
            let value =
                crate::parser::functions::try_evaluate_fn_value(original.clone(), ctx, line)
                    .unwrap_or(original);
            args.push(
                PublicValue::admit(value)
                    .map_err(|error| ParseError::from_resolution(error.into(), line))?,
            );
        }
        if args.len() != 1 {
            return Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                line,
                message: "secret() expects one argument".into(),
            })
            .at(&location));
        }
        let payload = position
            .prepare(args.into_iter().next().expect("one argument"))
            .map_err(|error| ParseError::from_resolution(error.into(), line).at(&location))?;
        return Ok(ParsedSinkValue::Ready(Value::Deferred(
            DeferredValue::Secret(payload),
        )));
    }
    match root.as_rule() {
        Rule::list => {
            let mut values = Vec::new();
            let mut pending = None;
            let mut awaiting_arguments = false;
            for (index, item) in root.into_inner().enumerate() {
                match evaluate(item, ctx, &mode.at_list_index(index))? {
                    ParsedSinkValue::Ready(value) => values.push(value),
                    ParsedSinkValue::AwaitingProviderArguments => {
                        awaiting_arguments = true;
                    }
                    ParsedSinkValue::Pending(slot) => {
                        pending.get_or_insert(slot);
                    }
                }
            }
            if awaiting_arguments {
                return Ok(ParsedSinkValue::AwaitingProviderArguments);
            }
            if let Some(slot) = pending {
                return Ok(ParsedSinkValue::Pending(slot));
            }
            Ok(ParsedSinkValue::Ready(Value::Concrete(
                ConcreteValue::List(values),
            )))
        }
        Rule::map => {
            let mut values = IndexMap::new();
            let mut blocks: IndexMap<String, Vec<Value>> = IndexMap::new();
            let mut authored_blocks: IndexMap<String, usize> = IndexMap::new();
            let mut pending = None;
            let mut awaiting_arguments = false;
            for entry in root.into_inner() {
                let rule = entry.as_rule();
                let mut parts = entry.into_inner();
                let key_pair = next_pair(&mut parts, "field name", "attribute literal")?;
                let key = match ctx.key_string(key_pair.clone())? {
                    crate::parser::context::ParsedKey::Literal(key) => key,
                    crate::parser::context::ParsedKey::Rejected => continue,
                };
                let child_mode = if rule == Rule::nested_block {
                    mode.at_struct_field(key.clone(), &key_pair)
                } else {
                    mode.at_key(key.clone(), &key_pair)
                };
                if rule == Rule::nested_block {
                    let count = authored_blocks.entry(key.clone()).or_default();
                    let index = *count;
                    *count += 1;
                    let value = crate::parser::parse_block_contents_with_mode(
                        parts,
                        ctx,
                        &child_mode.at_list_index(index),
                    )?;
                    let Some(value) = value else {
                        pending.get_or_insert_with(|| mode.pending_slot().expect("attribute sink"));
                        continue;
                    };
                    blocks
                        .entry(key)
                        .or_default()
                        .push(Value::Concrete(ConcreteValue::Map(value)));
                } else {
                    let value = next_pair(&mut parts, "field value", "attribute literal")?;
                    match evaluate(value, ctx, &child_mode)? {
                        ParsedSinkValue::Ready(value) => {
                            values.insert(key, value);
                        }
                        ParsedSinkValue::AwaitingProviderArguments => {
                            awaiting_arguments = true;
                        }
                        ParsedSinkValue::Pending(slot) => {
                            pending.get_or_insert(slot);
                        }
                    }
                }
            }
            if awaiting_arguments {
                return Ok(ParsedSinkValue::AwaitingProviderArguments);
            }
            if let Some(slot) = pending {
                return Ok(ParsedSinkValue::Pending(slot));
            }
            for (key, value) in blocks {
                values.insert(key, Value::Concrete(ConcreteValue::List(value)));
            }
            Ok(ParsedSinkValue::Ready(Value::Concrete(ConcreteValue::Map(
                values,
            ))))
        }
        _ => crate::parser::parse_expression_eval_with_mode(pair, ctx, mode)?
            .into_sink_value()
            .map_err(|error| ParseError::from_eval_value(error, line)),
    }
}

/// Only public arguments are evaluated. The provider call itself has no
/// ordinary-expression evaluation arm and never produces a PublicValue.
fn public_argument(
    pair: Pair<'_, Rule>,
    ctx: &ParseContext,
    line: usize,
) -> Result<
    PublicValue<crate::resource::ParserPlaceholder, crate::resource::RelativeBindingName>,
    ParseError,
> {
    let expression = crate::parser::parse_expression(pair, ctx)?;
    let value = expression
        .projection()
        .ok_or_else(|| {
            ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                line,
                message: "expected a public provider function argument".into(),
            })
        })?
        .clone();
    let value = crate::parser::functions::try_evaluate_fn_value(value, ctx, line)?.canonicalize();
    // Syntax authority has already excluded every non-static input. Finish
    // ordinary public reductions (e.g. literal if/coalesce), never a secret call.
    let value = match crate::resolver::project_deferred_ref_value_status(
        &value,
        &crate::binding_index::ResolvedBindings::default(),
        ctx.config,
    )
    .map_err(|error| ParseError::from_resolution(error, line))?
    {
        crate::resolver::ValueResolution::Present(value) => value,
        crate::resolver::ValueResolution::Unknown(value) => value,
        crate::resolver::ValueResolution::Absent(_) => value,
    };
    PublicValue::admit(value).map_err(|error| ParseError::from_resolution(error.into(), line))
}
