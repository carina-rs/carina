//! Build CST from pest parse tree

use pest::iterators::Pair;

use super::cst::{Cst, CstChild, CstNode, NodeKind, Span, Token};
use super::parser::Rule;

/// Build a CST from pest parse result
pub(super) fn build_cst(
    source: &str,
    pairs: pest::iterators::Pairs<'_, Rule>,
    config: &super::FormatConfig,
) -> Cst {
    let writer = super::writer::Writer::new(source, pairs.clone(), config);
    let root = CstBuilder { source }.build(pairs);
    Cst { root, writer }
}

struct CstBuilder<'a> {
    source: &'a str,
}

impl<'a> CstBuilder<'a> {
    fn build(&self, pairs: pest::iterators::Pairs<'a, Rule>) -> CstNode {
        let mut children = Vec::new();

        for pair in pairs {
            if pair.as_rule() == Rule::file {
                for inner in pair.into_inner() {
                    if let Some(child) = self.build_child(inner) {
                        children.push(child);
                    }
                }
            }
        }

        CstNode::with_children(NodeKind::File, Span::new(0, self.source.len()), children)
    }

    fn build_child(&self, pair: Pair<'a, Rule>) -> Option<CstChild> {
        let span = self.pair_span(&pair);

        match pair.as_rule() {
            // The writer collected comments before any CST children were built.
            Rule::EOI
            | Rule::trivia
            | Rule::ws
            | Rule::newline
            | Rule::line_comment
            | Rule::block_comment => None,

            // Statements
            Rule::statement => {
                let inner = pair.into_inner().next()?;
                self.build_child(inner)
            }
            Rule::use_expr => Some(CstChild::Node(self.build_node(NodeKind::UseExpr, pair))),
            Rule::backend_block => Some(CstChild::Node(
                self.build_node(NodeKind::BackendBlock, pair),
            )),
            Rule::provider_block => Some(CstChild::Node(
                self.build_node(NodeKind::ProviderBlock, pair),
            )),
            Rule::arguments_block => Some(CstChild::Node(
                self.build_node(NodeKind::ArgumentsBlock, pair),
            )),
            Rule::attributes_block => Some(CstChild::Node(
                self.build_node(NodeKind::AttributesBlock, pair),
            )),
            Rule::exports_block => Some(CstChild::Node(
                self.build_node(NodeKind::ExportsBlock, pair),
            )),
            Rule::arguments_param => Some(CstChild::Node(
                self.build_node(NodeKind::ArgumentsParam, pair),
            )),
            Rule::arguments_param_block => Some(CstChild::Node(
                self.build_node(NodeKind::ArgumentsParamBlock, pair),
            )),
            Rule::arguments_param_block_content => None, // Silent rule
            Rule::arguments_param_attr => Some(CstChild::Node(
                self.build_node(NodeKind::ArgumentsParamAttr, pair),
            )),
            Rule::validation_block_attr => Some(CstChild::Node(
                self.build_node(NodeKind::ValidationBlockAttr, pair),
            )),
            // State blocks
            Rule::import_state_block => Some(CstChild::Node(
                self.build_node(NodeKind::ImportStateBlock, pair),
            )),
            Rule::import_state_content => None, // Silent rule
            Rule::import_to_attr => Some(CstChild::Node(
                self.build_node(NodeKind::ImportToAttr, pair),
            )),
            Rule::import_id_attr => Some(CstChild::Node(
                self.build_node(NodeKind::ImportIdAttr, pair),
            )),
            Rule::removed_block => Some(CstChild::Node(
                self.build_node(NodeKind::RemovedBlock, pair),
            )),
            Rule::removed_content => None, // Silent rule
            Rule::removed_from_attr => Some(CstChild::Node(
                self.build_node(NodeKind::RemovedFromAttr, pair),
            )),
            Rule::moved_block => Some(CstChild::Node(self.build_node(NodeKind::MovedBlock, pair))),
            Rule::require_statement => Some(CstChild::Node(
                self.build_node(NodeKind::RequireStatement, pair),
            )),
            Rule::moved_content => None, // Silent rule
            Rule::moved_from_attr => Some(CstChild::Node(
                self.build_node(NodeKind::MovedFromAttr, pair),
            )),
            Rule::moved_to_attr => {
                Some(CstChild::Node(self.build_node(NodeKind::MovedToAttr, pair)))
            }
            Rule::resource_address => Some(CstChild::Node(
                self.build_node(NodeKind::ResourceAddress, pair),
            )),
            Rule::attributes_param => Some(CstChild::Node(
                self.build_node(NodeKind::AttributesParam, pair),
            )),
            Rule::exports_param => Some(CstChild::Node(
                self.build_node(NodeKind::ExportsParam, pair),
            )),
            Rule::type_expr => Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair))),
            // `type_expr_atom` is the new wrapper introduced for
            // `'dev' | 'prod'`-style closed-set string types
            // (carina-rs/carina#2611). The CST flattens it into the
            // existing `TypeExpr` node so downstream formatters
            // continue to see an unwrapped sequence of children.
            Rule::type_expr_atom => Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair))),
            Rule::type_string_literal => {
                Some(CstChild::Token(Token::new(pair.as_str().to_string(), span)))
            }
            Rule::pipe => Some(CstChild::Token(Token::new(pair.as_str().to_string(), span))),
            Rule::type_primitive => {
                Some(CstChild::Token(Token::new(pair.as_str().to_string(), span)))
            }
            Rule::type_list => Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair))),
            Rule::type_map => Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair))),
            Rule::type_ref => Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair))),
            Rule::type_struct => Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair))),
            Rule::struct_field_list => {
                Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair)))
            }
            Rule::struct_field => Some(CstChild::Node(self.build_node(NodeKind::TypeExpr, pair))),
            Rule::let_binding => Some(CstChild::Node(self.build_node(NodeKind::LetBinding, pair))),
            Rule::local_binding => Some(CstChild::Node(
                self.build_node(NodeKind::LocalBinding, pair),
            )),
            Rule::module_call => Some(CstChild::Node(self.build_node(NodeKind::ModuleCall, pair))),
            Rule::anonymous_resource => Some(CstChild::Node(
                self.build_node(NodeKind::AnonymousResource, pair),
            )),
            Rule::resource_expr => Some(CstChild::Node(
                self.build_node(NodeKind::ResourceExpr, pair),
            )),
            Rule::read_resource_expr => Some(CstChild::Node(
                self.build_node(NodeKind::ReadResourceExpr, pair),
            )),
            Rule::upstream_state_expr => Some(CstChild::Node(
                self.build_node(NodeKind::UpstreamStateExpr, pair),
            )),
            Rule::provider_expr => Some(CstChild::Node(
                self.build_node(NodeKind::ProviderExpr, pair),
            )),
            Rule::wait_expr => Some(CstChild::Node(self.build_node(NodeKind::WaitExpr, pair))),
            Rule::wait_attr => Some(CstChild::Node(self.build_node(NodeKind::WaitAttr, pair))),
            Rule::wait_until_attr => Some(CstChild::Node(
                self.build_node(NodeKind::WaitUntilAttr, pair),
            )),
            Rule::wait_timeout_attr => Some(CstChild::Node(
                self.build_node(NodeKind::WaitTimeoutAttr, pair),
            )),
            Rule::wait_depends_on_attr => Some(CstChild::Node(
                self.build_node(NodeKind::WaitDependsOnAttr, pair),
            )),
            Rule::fn_def => Some(CstChild::Node(self.build_node(NodeKind::FnDef, pair))),
            Rule::fn_param => Some(CstChild::Node(self.build_node(NodeKind::FnParam, pair))),
            Rule::fn_local_let => Some(CstChild::Node(
                self.build_node(NodeKind::LocalBinding, pair),
            )),
            Rule::fn_body_content => None,   // Silent rule
            Rule::fn_params_content => None, // Silent rule
            Rule::for_expr => Some(CstChild::Node(self.build_node(NodeKind::ForExpr, pair))),
            Rule::if_expr => Some(CstChild::Node(self.build_node(NodeKind::IfExpr, pair))),
            Rule::else_clause => Some(CstChild::Node(self.build_node(NodeKind::ElseClause, pair))),
            Rule::if_body_content => None, // Silent rule
            Rule::if_local_binding => Some(CstChild::Node(
                self.build_node(NodeKind::LocalBinding, pair),
            )),
            Rule::for_binding => {
                let inner = pair.into_inner().next()?;
                self.build_child(inner)
            }
            Rule::for_simple_binding => {
                Some(CstChild::Node(self.build_node(NodeKind::ForBinding, pair)))
            }
            Rule::for_indexed_binding => {
                Some(CstChild::Node(self.build_node(NodeKind::ForBinding, pair)))
            }
            Rule::for_map_binding => {
                Some(CstChild::Node(self.build_node(NodeKind::ForBinding, pair)))
            }
            Rule::for_iterable => {
                Some(CstChild::Node(self.build_node(NodeKind::PostfixExpr, pair)))
            }
            Rule::for_iterable_primary => None, // Silent rule
            Rule::for_body_content => None,     // Silent rule
            Rule::for_local_binding => Some(CstChild::Node(
                self.build_node(NodeKind::LocalBinding, pair),
            )),
            Rule::field_access => {
                Some(CstChild::Node(self.build_node(NodeKind::FieldAccess, pair)))
            }
            Rule::index_access => {
                Some(CstChild::Node(self.build_node(NodeKind::IndexAccess, pair)))
            }
            Rule::attribute => Some(CstChild::Node(self.build_node(NodeKind::Attribute, pair))),
            Rule::nested_block => {
                Some(CstChild::Node(self.build_node(NodeKind::NestedBlock, pair)))
            }

            // Expressions
            Rule::expression => {
                let inner = pair.into_inner().next()?;
                self.build_child(inner)
            }
            // Coalesce uses the same flat operator-expression formatting
            // node as pipes; its token arm below supplies canonical spacing.
            Rule::coalesce_expr => Some(CstChild::Node(self.build_node(NodeKind::PipeExpr, pair))),
            Rule::pipe_expr => Some(CstChild::Node(self.build_node(NodeKind::PipeExpr, pair))),
            Rule::compose_expr => {
                Some(CstChild::Node(self.build_node(NodeKind::ComposeExpr, pair)))
            }
            Rule::additive_expr | Rule::multiplicative_expr | Rule::conversion_expr => {
                Some(CstChild::Node(self.build_node(NodeKind::ComposeExpr, pair)))
            }
            Rule::postfix_expr => {
                Some(CstChild::Node(self.build_node(NodeKind::PostfixExpr, pair)))
            }
            Rule::function_call | Rule::provider_call => Some(CstChild::Node(
                self.build_node(NodeKind::FunctionCall, pair),
            )),
            Rule::primary => Some(CstChild::Node(self.build_node(NodeKind::Primary, pair))),
            Rule::list => Some(CstChild::Node(self.build_node(NodeKind::List, pair))),
            Rule::map => Some(CstChild::Node(self.build_node(NodeKind::Map, pair))),
            Rule::map_content => None, // Silent rule
            Rule::map_entry => Some(CstChild::Node(self.build_node(NodeKind::MapEntry, pair))),
            Rule::variable_ref => {
                Some(CstChild::Node(self.build_node(NodeKind::VariableRef, pair)))
            }
            Rule::subscripted_id => Some(CstChild::Node(
                self.build_node(NodeKind::SubscriptedId, pair),
            )),

            // Atoms - these become tokens
            Rule::namespaced_id | Rule::provider_call_name => {
                Some(CstChild::Token(Token::new(pair.as_str().to_string(), span)))
            }
            Rule::identifier | Rule::discard_pattern => {
                Some(CstChild::Token(Token::new(pair.as_str().to_string(), span)))
            }
            Rule::string => Some(CstChild::Token(Token::new(pair.as_str().to_string(), span))),
            Rule::float => Some(CstChild::Token(Token::new(pair.as_str().to_string(), span))),
            Rule::number => Some(CstChild::Token(Token::new(pair.as_str().to_string(), span))),
            // Round-trip the literal verbatim — `<integer><unit>` is a
            // single atomic token. The formatter does not normalise to
            // canonical form here; that lives in `value::render_duration`,
            // which is only reached by the value-tree formatter, not the
            // source-text formatter.
            Rule::duration_literal => {
                Some(CstChild::Token(Token::new(pair.as_str().to_string(), span)))
            }
            Rule::duration_unit => None,
            Rule::boolean => Some(CstChild::Token(Token::new(pair.as_str().to_string(), span))),
            Rule::string_part
            | Rule::interpolation
            | Rule::interpolation_expr
            | Rule::inline_ws
            | Rule::string_literal
            | Rule::string_char
            | Rule::double_quoted_string
            | Rule::single_quoted_string
            | Rule::single_quoted_inner
            | Rule::single_quoted_char => None,

            // Delimiters and operators
            Rule::open_brace => Some(CstChild::Token(Token::new("{".to_string(), span))),
            Rule::close_brace => Some(CstChild::Token(Token::new("}".to_string(), span))),
            Rule::open_bracket => Some(CstChild::Token(Token::new("[".to_string(), span))),
            Rule::close_bracket => Some(CstChild::Token(Token::new("]".to_string(), span))),
            Rule::open_paren => Some(CstChild::Token(Token::new("(".to_string(), span))),
            Rule::close_paren => Some(CstChild::Token(Token::new(")".to_string(), span))),
            Rule::equals => Some(CstChild::Token(Token::new("=".to_string(), span))),
            Rule::colon => Some(CstChild::Token(Token::new(":".to_string(), span))),
            Rule::comma => Some(CstChild::Token(Token::new(",".to_string(), span))),
            Rule::pipe_op => Some(CstChild::Token(Token::new("|>".to_string(), span))),
            Rule::compose_op => Some(CstChild::Token(Token::new(">>".to_string(), span))),
            Rule::coalesce_op => Some(CstChild::Token(Token::new("??".to_string(), span))),
            Rule::add_op
            | Rule::multiplicative_op
            | Rule::as_keyword
            | Rule::conversion_type_path => {
                Some(CstChild::Token(Token::from_rule(pair.as_str().to_string(), span, pair.as_rule())))
            }
            Rule::dot => Some(CstChild::Token(Token::new(".".to_string(), span))),

            // Keywords
            Rule::kw_import => Some(CstChild::Token(Token::new("import".to_string(), span))),
            Rule::kw_use => Some(CstChild::Token(Token::new("use".to_string(), span))),
            Rule::kw_backend => Some(CstChild::Token(Token::new("backend".to_string(), span))),
            Rule::kw_provider => Some(CstChild::Token(Token::new("provider".to_string(), span))),
            Rule::kw_let => Some(CstChild::Token(Token::new("let".to_string(), span))),
            Rule::kw_arguments => Some(CstChild::Token(Token::new("arguments".to_string(), span))),
            Rule::kw_attributes => {
                Some(CstChild::Token(Token::new("attributes".to_string(), span)))
            }
            Rule::kw_exports => Some(CstChild::Token(Token::new("exports".to_string(), span))),
            Rule::kw_list => Some(CstChild::Token(Token::new("list".to_string(), span))),
            Rule::kw_map => Some(CstChild::Token(Token::new("map".to_string(), span))),
            Rule::kw_struct => Some(CstChild::Token(Token::new("struct".to_string(), span))),
            Rule::kw_for => Some(CstChild::Token(Token::new("for".to_string(), span))),
            Rule::kw_in => Some(CstChild::Token(Token::new("in".to_string(), span))),
            Rule::kw_if => Some(CstChild::Token(Token::new("if".to_string(), span))),
            Rule::kw_else => Some(CstChild::Token(Token::new("else".to_string(), span))),
            Rule::kw_read => Some(CstChild::Token(Token::new("read".to_string(), span))),
            Rule::kw_fn => Some(CstChild::Token(Token::new("fn".to_string(), span))),
            Rule::kw_removed => Some(CstChild::Token(Token::new("removed".to_string(), span))),
            Rule::kw_moved => Some(CstChild::Token(Token::new("moved".to_string(), span))),
            Rule::kw_to => Some(CstChild::Token(Token::new("to".to_string(), span))),
            Rule::kw_from => Some(CstChild::Token(Token::new("from".to_string(), span))),
            Rule::kw_id => Some(CstChild::Token(Token::new("id".to_string(), span))),
            Rule::kw_description => {
                Some(CstChild::Token(Token::new("description".to_string(), span)))
            }
            Rule::kw_default => Some(CstChild::Token(Token::new("default".to_string(), span))),
            Rule::kw_validation => {
                Some(CstChild::Token(Token::new("validation".to_string(), span)))
            }
            Rule::kw_condition => Some(CstChild::Token(Token::new("condition".to_string(), span))),
            Rule::kw_error_message => Some(CstChild::Token(Token::new(
                "error_message".to_string(),
                span,
            ))),

            Rule::kw_require => Some(CstChild::Token(Token::new("require".to_string(), span))),
            Rule::kw_upstream_state => Some(CstChild::Token(Token::new(
                "upstream_state".to_string(),
                span,
            ))),
            Rule::kw_wait => Some(CstChild::Token(Token::new("wait".to_string(), span))),
            Rule::kw_until => Some(CstChild::Token(Token::new("until".to_string(), span))),
            Rule::kw_timeout => Some(CstChild::Token(Token::new("timeout".to_string(), span))),
            Rule::kw_depends_on => {
                Some(CstChild::Token(Token::new("depends_on".to_string(), span)))
            }

            // Validation expressions use the same structured arithmetic nodes as
            // ordinary expressions. Keeping the wrappers in the CST lets the
            // formatter normalize operators without scanning raw source text (and
            // therefore without mistaking operators in strings/comments for code).
            // Keep require conditions identical to validation expressions in the CST
            // so their formatting, including trivia, stays unchanged.
            Rule::require_condition | Rule::validate_expr => Some(CstChild::Node(
                self.build_node(NodeKind::ValidateExpr, pair),
            )),
            Rule::validate_or_expr
            | Rule::validate_and_expr
            | Rule::validate_not_expr
            | Rule::validate_comparison
            | Rule::validate_primary
            | Rule::validate_function_call => Some(CstChild::Node(
                self.build_node(NodeKind::ValidateExpr, pair),
            )),
            Rule::validate_additive_expr | Rule::validate_multiplicative_expr => {
                Some(CstChild::Node(self.build_node(NodeKind::ComposeExpr, pair)))
            }
            Rule::null_literal => {
                Some(CstChild::Token(Token::new(pair.as_str().to_string(), span)))
            }
            Rule::compare_op | Rule::op_and | Rule::op_or | Rule::op_not => {
                Some(CstChild::Token(Token::new(pair.as_str().to_string(), span)))
            }

            // Skip file_content (it's a silent rule wrapper)
            Rule::file_content => None,
            Rule::block_content => None,
            Rule::arguments_block_content => None,
            Rule::attributes_block_content => None,
            Rule::exports_block_content => None,
            Rule::validation_block_content => None,

            Rule::file => None,

            // `comment` is a silent alternation; the matching `line_comment`
            // / `block_comment` branches above skip these syntax children. This
            // arm exists only so the exhaustive match compiles.
            Rule::comment => None,

            // `use_keyword` is a negative-predicate helper used inside
            // `module_call`; it never produces a child node here.
            Rule::use_keyword => None,

            // `numeric_tail` is a silent rule (`_{...}`) used inside the
            // atomic `namespaced_id`. Pest still generates the `Rule` variant
            // but suppresses its output, so this arm should be unreachable
            // in practice. Exists only so the exhaustive match compiles.
            Rule::numeric_tail => None,
            Rule::identifier_continue => None,
            Rule::plus_op
            | Rule::minus_op
            | Rule::multiply_op
            | Rule::divide_op
            | Rule::remainder_op
            // Shared syntax heads are silent; their children stay in the
            // owning statement/expression just as before factoring.
            | Rule::require_head
            | Rule::let_head
            | Rule::for_head
            | Rule::if_head => None,
        }
    }

    fn build_node(&self, kind: NodeKind, pair: Pair<'a, Rule>) -> CstNode {
        let span = self.pair_span(&pair);
        let mut children = Vec::new();

        for inner in pair.into_inner() {
            if let Some(child) = self.build_child(inner) {
                children.push(child);
            }
        }

        CstNode::with_children(kind, span, children)
    }

    fn pair_span(&self, pair: &Pair<'a, Rule>) -> Span {
        let pest_span = pair.as_span();
        Span::new(pest_span.start(), pest_span.end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formatter::parser;
    use pest::Parser;

    #[test]
    fn test_build_simple_cst() {
        let input = "provider aws {}\n";
        let pairs = parser::parse(input).unwrap();
        let cst = build_cst(input, pairs, &super::super::FormatConfig::default());

        assert_eq!(cst.root.kind, NodeKind::File);
        assert!(!cst.root.children.is_empty());
    }

    #[test]
    fn test_build_cst_with_comment() {
        let input = "# Comment\nprovider aws {}\n";
        let pairs = parser::parse(input).unwrap();
        let cst = build_cst(input, pairs, &super::super::FormatConfig::default());

        // Comments cannot be passed to a formatting rule as CST children.
        assert!(
            matches!(&cst.root.children[0], CstChild::Node(node) if node.kind == NodeKind::ProviderBlock)
        );
        assert_eq!(cst.writer.finish(), "# Comment\n");
    }

    #[test]
    fn writer_has_the_complete_comment_queue_before_syntax_is_formatted() {
        let source = "let xs = [1 /* outer /* nested */ block */, f(2 # argument\n)] // tail\nlet s = \"${xs /* inside string */}\"";
        let cst = build_cst(
            source,
            parser::parse(source).unwrap(),
            &super::super::FormatConfig::default(),
        );
        assert_eq!(
            cst.writer.finish(),
            "/* outer /* nested */ block */\n# argument\n// tail\n",
        );
    }

    #[test]
    fn comments_survive_even_when_the_builder_ignores_the_parse_root() {
        let source = "struct { a: String /* field */ }";
        let pairs = parser::CarinaFmtParser::parse(Rule::type_expr, source).unwrap();
        let cst = build_cst(source, pairs, &super::super::FormatConfig::default());
        assert!(cst.root.children.is_empty());
        assert_eq!(cst.writer.finish(), "/* field */\n");
    }
}
