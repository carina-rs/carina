use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use pest::iterators::Pair;

use crate::EnvironmentSnapshot;
use crate::binding_index::ResolvedBindings;
use crate::config_loader::{DeclarationKind, DeclarationOccurrence, DuplicateDeclaration};
use crate::resource::{NoPlaceholder, ParserPlaceholder, PublicValue, RelativeBindingName};
use crate::utils::NamespacedId;
use crate::validation::deferred_types::TypeCheckSession;
use crate::validation::secret_uses::judge_init_secret_positions;

use super::{LoadingSyntaxFile, parse_loading_syntax, preprocess_loading_sources};
use crate::parser::blocks::backend::parse_backend_block;
use crate::parser::blocks::provider::parse_provider_loading_header;
use crate::parser::context::{FunctionBodyLoopHeaders, ParseContext};
use crate::parser::entry::{FunctionSyntaxDeclaration, resolve_user_function_declarations};
use crate::parser::grammar::ParserBindingName;
use crate::parser::util::unwrap_to_primary;
use crate::parser::{
    AttributeKey, BackendConfig, DeclarationLocation, ParseError, ParseErrorLeaf, ProviderContext,
    ProviderLoadingConfig, Rule, SyntaxInventory, parse_expression_eval,
};

/// Init's only value input is a known, public backend. Only this reader can
/// construct it; it cannot be projected from a whole evaluated configuration.
#[derive(Debug)]
pub struct InitConfiguration {
    providers: Vec<ProviderLoadingConfig>,
    backend: Option<BackendConfig<NoPlaceholder, RelativeBindingName>>,
}

impl InitConfiguration {
    pub fn providers(&self) -> &[ProviderLoadingConfig] {
        &self.providers
    }

    pub fn backend(&self) -> Option<&BackendConfig<NoPlaceholder, RelativeBindingName>> {
        self.backend.as_ref()
    }

    pub fn into_parts(
        self,
    ) -> (
        Vec<ProviderLoadingConfig>,
        Option<BackendConfig<NoPlaceholder, RelativeBindingName>>,
    ) {
        (self.providers, self.backend)
    }
}

/// Authored reference evidence, minted only by the backend closure checker.
/// No evaluated value or intrinsic payload enters this diagnostic.
#[derive(Debug, thiserror::Error)]
#[error(
    "backend {backend_type} attribute '{attribute}': reference '{reference}' cannot be used; the backend value must be known before apply"
)]
pub struct BackendValueNotKnown {
    backend_type: String,
    attribute: AttributeKey,
    reference: String,
    location: DeclarationLocation,
}

impl BackendValueNotKnown {
    pub fn location(&self) -> &DeclarationLocation {
        &self.location
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }
}

#[derive(Debug)]
pub(crate) enum InitParseFailure {
    Configuration(Box<ParseError>),
    Backend(Box<ParseError>),
    Duplicate(DuplicateDeclaration),
    MultipleBackends(PathBuf),
}

impl InitParseFailure {
    fn backend(error: ParseError) -> Self {
        Self::Backend(Box::new(error))
    }
}

impl From<ParseError> for InitParseFailure {
    fn from(error: ParseError) -> Self {
        Self::Configuration(Box::new(error))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct DeclarationId(usize);

enum DeclarationForm<'a> {
    Value(Pair<'a, Rule>),
    Function(Pair<'a, Rule>),
    AfterApply,
    Argument,
}

struct LoadingDeclaration<'a> {
    name: String,
    file: usize,
    location: DeclarationLocation,
    form: DeclarationForm<'a>,
    kind: DeclarationKind,
}

struct BackendSyntaxDeclaration<'a> {
    file: usize,
    backend_type: String,
    pair: Pair<'a, Rule>,
}

struct LoadingInventory<'a> {
    files: &'a [LoadingSyntaxFile<'a>],
    syntax: Vec<SyntaxInventory>,
    declarations: Vec<LoadingDeclaration<'a>>,
    bindings: BTreeMap<String, Vec<DeclarationId>>,
    functions: BTreeMap<String, Vec<DeclarationId>>,
    configuration: Vec<DeclarationLocation>,
}

impl<'a> LoadingInventory<'a> {
    fn new(files: &'a [LoadingSyntaxFile<'a>]) -> Self {
        Self {
            files,
            syntax: files
                .iter()
                .map(|file| SyntaxInventory::from_pairs(file.pairs.clone(), file.file, file.path).0)
                .collect(),
            declarations: Vec::new(),
            bindings: BTreeMap::new(),
            functions: BTreeMap::new(),
            configuration: Vec::new(),
        }
    }

    fn insert(
        &mut self,
        file: usize,
        name: Pair<'a, Rule>,
        form: DeclarationForm<'a>,
        kind: DeclarationKind,
    ) {
        let id = DeclarationId(self.declarations.len());
        let declaration = LoadingDeclaration {
            name: name.as_str().to_owned(),
            file,
            location: DeclarationLocation::from_pair(
                &name,
                self.files[file].file,
                self.files[file].path,
            ),
            form,
            kind,
        };
        let namespace = match kind {
            DeclarationKind::UserFunction => &mut self.functions,
            DeclarationKind::Argument | DeclarationKind::Binding => &mut self.bindings,
            _ => unreachable!("only lexical declarations enter the init index"),
        };
        namespace
            .entry(declaration.name.clone())
            .or_default()
            .push(id);
        self.declarations.push(declaration);
    }

    fn duplicate(&self, name: &str, ids: &[DeclarationId]) -> Option<InitParseFailure> {
        DuplicateDeclaration::new(
            name.to_owned(),
            ids.iter()
                .map(|id| {
                    let declaration = &self.declarations[id.0];
                    let path = self.files[declaration.file].path;
                    DeclarationOccurrence::for_loading(
                        declaration.kind,
                        path.file_name().map_or(path, std::path::Path::new),
                        declaration.location.clone(),
                    )
                })
                .collect(),
        )
        .map(InitParseFailure::Duplicate)
    }

    fn secret_positions(&self, closure: &[DeclarationLocation]) -> Result<(), ParseError> {
        let report = judge_init_secret_positions(&self.syntax, &self.configuration, closure);
        if report.findings().is_empty() {
            Ok(())
        } else {
            Err(ParseError::Leaf(ParseErrorLeaf::ProtectedFile(Box::new(
                crate::parser::ProtectedParseFailure::secret_positions(report),
            ))))
        }
    }
}

#[derive(Default)]
struct DeclarationDependencyGraph {
    /// Dependencies precede consumers, regardless of sibling file order.
    order: Vec<DeclarationId>,
    edges: BTreeMap<DeclarationId, Vec<DeclarationId>>,
}

/// Only successful closure checking constructs an evaluation slice.
struct BackendEvaluationSlice<'a> {
    backend: BackendSyntaxDeclaration<'a>,
    value_declarations: Vec<DeclarationId>,
    function_declarations: Vec<DeclarationId>,
    dependencies: DeclarationDependencyGraph,
}

struct BackendClosureChecker<'a, 'b> {
    inventory: &'b LoadingInventory<'a>,
    backend_type: String,
    attribute: AttributeKey,
    visiting: Vec<DeclarationId>,
    checked: HashSet<DeclarationId>,
    dependencies: DeclarationDependencyGraph,
}

impl<'a, 'b> BackendClosureChecker<'a, 'b> {
    fn in_function(&self) -> bool {
        self.visiting.last().is_some_and(|id| {
            matches!(
                self.inventory.declarations[id.0].form,
                DeclarationForm::Function(_)
            )
        })
    }

    fn reject(&self, file: usize, pair: &Pair<'_, Rule>, reference: String) -> InitParseFailure {
        let source = &self.inventory.files[file];
        // Structural syntax and unrecognized rules also reach this path.
        let location = DeclarationLocation::expression_node(pair, source.file, source.path);
        let error = BackendValueNotKnown {
            backend_type: self.backend_type.to_owned(),
            attribute: self.attribute.clone(),
            reference,
            location: location.clone(),
        };
        InitParseFailure::backend(
            ParseError::Leaf(ParseErrorLeaf::BackendValueNotKnown(Box::new(error))).at(&location),
        )
    }

    fn reference(
        &mut self,
        file: usize,
        pair: &Pair<'a, Rule>,
        name: &str,
        locals: &HashSet<String>,
    ) -> Result<(), InitParseFailure> {
        if locals.contains(name) {
            return Ok(());
        }
        let in_function = self.in_function();
        let ids = if in_function {
            None
        } else {
            self.inventory.bindings.get(name)
        };
        let Some(ids) = ids else {
            // Isolated functions classify an unbound bare name as an enum
            // identifier. Leave its value to ordinary backend validation.
            if in_function
                && pair.as_rule() == Rule::variable_ref
                && pair.clone().into_inner().count() == 1
            {
                return Ok(());
            }
            // Match the evaluator's enum classification only after lexical
            // bindings have had precedence. Subscripted names remain binding
            // reads, even when their dotted prefix resembles an enum literal.
            if pair.as_rule() == Rule::namespaced_id && NamespacedId::parse(pair.as_str()).is_some()
            {
                return Ok(());
            }
            // Root expressions still require a checked binding.
            return Err(self.reject(file, pair, authored_reference(pair)));
        };
        if let Some(error) = self.inventory.duplicate(name, ids) {
            return Err(error);
        }
        let id = ids[0];
        match self.inventory.declarations[id.0].form {
            DeclarationForm::AfterApply | DeclarationForm::Argument => {
                Err(self.reject(file, pair, authored_reference(pair)))
            }
            DeclarationForm::Value(_) => self.declaration(id, file, pair),
            DeclarationForm::Function(_) => unreachable!("separate function namespace"),
        }
    }

    fn call(
        &mut self,
        file: usize,
        pair: Pair<'a, Rule>,
        locals: &HashSet<String>,
    ) -> Result<(), InitParseFailure> {
        let mut inner = pair.clone().into_inner();
        let name_pair = inner.next().expect("call name");
        let name = name_pair.as_str();
        // The shared syntax judgement handles secret positions and the retired
        // decrypt spelling before loading. Neither enters callable resolution.
        if matches!(name, "secret" | "decrypt") {
            return Ok(());
        }
        // Calls resolve declared functions before ordinary value bindings.
        if let Some(ids) = self.inventory.functions.get(name) {
            if let Some(error) = self.inventory.duplicate(name, ids) {
                return Err(error);
            }
            if crate::builtins::is_known_builtin(name) {
                return Err(InitParseFailure::backend(
                    ParseError::Leaf(ParseErrorLeaf::UserFunctionError(format!(
                        "function '{name}' shadows a built-in function"
                    )))
                    .in_file(self.inventory.files[file].path),
                ));
            }
            self.declaration(ids[0], file, &name_pair)?;
        } else {
            // Root callable values can depend on partial application. Keep
            // rejecting them when no declared function owns the call.
            if !self.in_function() {
                if locals.contains(name) {
                    return Err(self.reject(file, &name_pair, name.to_owned()));
                }
                if let Some(ids) = self.inventory.bindings.get(name) {
                    if let Some(error) = self.inventory.duplicate(name, ids) {
                        return Err(error);
                    }
                    return Err(self.reject(file, &name_pair, name.to_owned()));
                }
            }
            // The isolated parser reports UnknownFunction for calls through
            // function parameters and local values.
            if !crate::builtins::is_known_builtin(name) && !locals.contains(name) {
                return Err(self.reject(file, &name_pair, name.to_owned()));
            }
        }
        for argument in inner {
            self.walk(file, argument, locals)?;
        }
        Ok(())
    }

    fn declaration(
        &mut self,
        id: DeclarationId,
        file: usize,
        reference: &Pair<'a, Rule>,
    ) -> Result<(), InitParseFailure> {
        if let Some(owner) = self.visiting.last().copied() {
            self.dependencies.edges.entry(owner).or_default().push(id);
        }
        if self.checked.contains(&id) {
            return Ok(());
        }
        let declaration = &self.inventory.declarations[id.0];
        if let Some(start) = self.visiting.iter().position(|other| *other == id) {
            let error = match &declaration.form {
                DeclarationForm::Function(_) => {
                    ParseErrorLeaf::RecursiveFunction(declaration.name.clone())
                }
                _ => {
                    let cycle = self.visiting[start..]
                        .iter()
                        .copied()
                        .chain(std::iter::once(id));
                    let chain = cycle
                        .map(|id| {
                            crate::resource::DiagnosticScope::Public.path(
                                crate::resource::ReferencePath::Binding(RelativeBindingName::new(
                                    self.inventory.declarations[id.0].name.as_str(),
                                )),
                            )
                        })
                        .collect();
                    ParseErrorLeaf::CyclicLetBinding { chain }
                }
            };
            return Err(InitParseFailure::backend(ParseError::Leaf(error).at(
                &DeclarationLocation::from_pair(
                    reference,
                    self.inventory.files[file].file,
                    self.inventory.files[file].path,
                ),
            )));
        }
        self.visiting.push(id);
        let declaration_file = declaration.file;
        match &declaration.form {
            DeclarationForm::Value(expression) => {
                self.walk(declaration_file, expression.clone(), &HashSet::new())?
            }
            DeclarationForm::Function(definition) => {
                self.function(declaration_file, definition.clone())?
            }
            DeclarationForm::AfterApply | DeclarationForm::Argument => {
                unreachable!("checked reference kind")
            }
        }
        self.visiting.pop();
        self.checked.insert(id);
        self.dependencies.order.push(id);
        Ok(())
    }

    fn function(
        &mut self,
        file: usize,
        definition: Pair<'a, Rule>,
    ) -> Result<(), InitParseFailure> {
        let mut locals = HashSet::new();
        for part in definition.into_inner().skip(1) {
            match part.as_rule() {
                Rule::fn_params => {
                    for parameter in part.into_inner() {
                        let mut parts = parameter.into_inner();
                        let name = parts.next().expect("parameter name");
                        // Defaults are isolated from root values and earlier
                        // parameters. Check them even when an argument is supplied.
                        for default in parts.filter(|part| part.as_rule() == Rule::expression) {
                            self.walk(file, default, &HashSet::new())?;
                        }
                        locals.insert(name.as_str().to_owned());
                    }
                }
                Rule::fn_body => self.sequence(file, part, &locals)?,
                Rule::type_expr => {}
                _ => return Err(self.reject(file, &part, format!("{:?}", part.as_rule()))),
            }
        }
        Ok(())
    }

    fn sequence(
        &mut self,
        file: usize,
        body: Pair<'a, Rule>,
        locals: &HashSet<String>,
    ) -> Result<(), InitParseFailure> {
        self.sequence_parts(file, body.into_inner(), locals)
    }

    fn sequence_parts(
        &mut self,
        file: usize,
        parts: impl Iterator<Item = Pair<'a, Rule>>,
        locals: &HashSet<String>,
    ) -> Result<(), InitParseFailure> {
        let mut locals = locals.clone();
        for part in parts {
            let part = if part.as_rule() == Rule::block_content {
                part.into_inner().next().expect("block content")
            } else {
                part
            };
            match part.as_rule() {
                Rule::fn_local_let | Rule::if_local_binding | Rule::local_binding => {
                    let mut parts = part.into_inner();
                    let name = parts.next().expect("local name");
                    self.walk(file, parts.next().expect("local value"), &locals)?;
                    locals.insert(name.as_str().to_owned());
                }
                _ => self.walk(file, part, &locals)?,
            }
        }
        Ok(())
    }

    fn walk(
        &mut self,
        file: usize,
        pair: Pair<'a, Rule>,
        locals: &HashSet<String>,
    ) -> Result<(), InitParseFailure> {
        match pair.as_rule() {
            Rule::variable_ref | Rule::namespaced_id | Rule::subscripted_id => {
                let name = reference_root(&pair);
                self.reference(file, &pair, name, locals)?;
                // Keys in a dynamic subscript are expressions too. Field names
                // and the dotted reference prefix are tokens, not binding reads.
                for index in pair
                    .into_inner()
                    .filter(|part| part.as_rule() == Rule::index_access)
                {
                    self.walk(file, index, locals)?;
                }
            }
            Rule::function_call => self.call(file, pair, locals)?,
            Rule::fn_body | Rule::if_body => self.sequence(file, pair, locals)?,
            Rule::nested_block => {
                self.sequence_parts(file, pair.into_inner().skip(1), locals)?;
            }
            Rule::map_entry => {
                // Attribute/map keys never select declarations, including keys
                // spelled like a root let or function.
                for value in pair.into_inner().skip(1) {
                    self.walk(file, value, locals)?;
                }
            }
            Rule::block_content => {
                for part in pair.into_inner() {
                    self.walk(file, part, locals)?;
                }
            }
            Rule::attribute => {
                for value in pair.into_inner().skip(1) {
                    self.walk(file, value, locals)?;
                }
            }
            Rule::interpolation => {
                let mut children = pair.clone().into_inner();
                let Some(expression) = children.next() else {
                    return Err(self.reject(file, &pair, "${}".to_owned()));
                };
                self.walk(file, expression, locals)?;
            }
            Rule::resource_expr
            | Rule::read_resource_expr
            | Rule::module_call
            | Rule::provider_expr
            | Rule::upstream_state_expr
            | Rule::use_expr
            | Rule::wait_expr
            | Rule::for_expr => {
                let reference = structural_reference(&pair);
                return Err(self.reject(file, &pair, reference));
            }
            Rule::expression
            | Rule::coalesce_expr
            | Rule::pipe_expr
            | Rule::compose_expr
            | Rule::additive_expr
            | Rule::multiplicative_expr
            | Rule::postfix_expr
            | Rule::primary
            | Rule::list
            | Rule::map
            | Rule::if_expr
            | Rule::else_clause
            | Rule::index_access
            | Rule::string
            | Rule::double_quoted_string
            | Rule::string_part
            | Rule::interpolation_expr => {
                for child in pair.into_inner() {
                    self.walk(file, child, locals)?;
                }
            }
            Rule::boolean
            | Rule::float
            | Rule::number
            | Rule::duration_literal
            | Rule::single_quoted_string
            | Rule::string_literal
            | Rule::field_access
            | Rule::add_op
            | Rule::multiplicative_op
            | Rule::as_keyword
            | Rule::conversion_type_path => {}
            // A future grammar production cannot silently pass as init-known.
            rule => return Err(self.reject(file, &pair, format!("{rule:?}"))),
        }
        Ok(())
    }

    fn check(
        inventory: &'b LoadingInventory<'a>,
        backend: BackendSyntaxDeclaration<'a>,
    ) -> Result<BackendEvaluationSlice<'a>, InitParseFailure> {
        let mut checker = BackendClosureChecker {
            inventory,
            backend_type: backend.backend_type.clone(),
            attribute: AttributeKey::literal(String::new()),
            visiting: Vec::new(),
            checked: HashSet::new(),
            dependencies: DeclarationDependencyGraph::default(),
        };
        for attribute in backend.pair.clone().into_inner().skip(1) {
            let mut parts = attribute.into_inner();
            let key = parts.next().expect("backend key");
            checker.attribute =
                AttributeKey::authored_in_file(key, inventory.files[backend.file].file);
            checker.walk(
                backend.file,
                parts.next().expect("backend expression"),
                &HashSet::new(),
            )?;
        }
        let mut value_declarations = Vec::new();
        let mut function_declarations = Vec::new();
        for id in &checker.dependencies.order {
            match inventory.declarations[id.0].form {
                DeclarationForm::Value(_) => value_declarations.push(*id),
                DeclarationForm::Function(_) => function_declarations.push(*id),
                DeclarationForm::AfterApply | DeclarationForm::Argument => {
                    unreachable!("checked closure contains only values and functions")
                }
            }
        }
        let locations = checker
            .dependencies
            .order
            .iter()
            .map(|id| inventory.declarations[id.0].location.clone())
            .collect::<Vec<_>>();
        // Secret checks need full block and definition spans, including their
        // bodies; declaration names and block headers do not enclose them.
        let mut closure = locations;
        closure.push(DeclarationLocation::expression_node(
            &backend.pair,
            inventory.files[backend.file].file,
            inventory.files[backend.file].path,
        ));
        for id in &checker.dependencies.order {
            let declaration = &inventory.declarations[id.0];
            let pair = match &declaration.form {
                DeclarationForm::Value(pair) | DeclarationForm::Function(pair) => pair,
                DeclarationForm::AfterApply | DeclarationForm::Argument => {
                    unreachable!("checked value scope")
                }
            };
            let file = &inventory.files[declaration.file];
            closure.push(DeclarationLocation::expression_node(
                pair, file.file, file.path,
            ));
        }
        inventory
            .secret_positions(&closure)
            .map_err(InitParseFailure::backend)?;
        let dependencies = checker.dependencies;
        Ok(BackendEvaluationSlice {
            backend,
            value_declarations,
            function_declarations,
            dependencies,
        })
    }
}

fn reference_root<'a>(pair: &Pair<'a, Rule>) -> &'a str {
    let mut name = pair.clone();
    while name.as_rule() != Rule::identifier {
        name = name.into_inner().next().expect("reference head");
    }
    name.as_str()
}

fn authored_reference(pair: &Pair<'_, Rule>) -> String {
    crate::parser::AuthoredExpressionText::redact_reference(pair.clone())
        .as_str()
        .to_owned()
}

fn structural_reference(pair: &Pair<'_, Rule>) -> String {
    match pair.as_rule() {
        Rule::resource_expr | Rule::module_call => pair
            .clone()
            .into_inner()
            .next()
            .expect("structural name")
            .as_str()
            .to_owned(),
        Rule::read_resource_expr => format!(
            "read {}",
            pair.clone()
                .into_inner()
                .next()
                .expect("read type")
                .as_str()
        ),
        Rule::provider_expr => format!(
            "provider {}",
            pair.clone()
                .into_inner()
                .next()
                .expect("provider kind")
                .as_str()
        ),
        Rule::upstream_state_expr => "upstream_state".to_owned(),
        Rule::use_expr => "use".to_owned(),
        Rule::wait_expr => "wait".to_owned(),
        Rule::for_expr => "for".to_owned(),
        _ => unreachable!("classified structural syntax"),
    }
}

fn is_after_apply(pair: Pair<'_, Rule>) -> bool {
    if pair.as_rule() == Rule::use_expr {
        return true;
    }
    let Some(primary) = unwrap_to_primary(pair) else {
        return false;
    };
    let value = primary.into_inner().next().expect("primary value");
    match value.as_rule() {
        Rule::resource_expr
        | Rule::read_resource_expr
        | Rule::module_call
        | Rule::provider_expr
        | Rule::upstream_state_expr
        | Rule::wait_expr
        | Rule::for_expr => true,
        Rule::if_expr => value.into_inner().any(|part| match part.as_rule() {
            Rule::if_body => part
                .into_inner()
                .next_back()
                .is_some_and(is_after_apply_body),
            Rule::else_clause => part.into_inner().any(|body| {
                body.into_inner()
                    .next_back()
                    .is_some_and(is_after_apply_body)
            }),
            _ => false,
        }),
        _ => false,
    }
}

fn is_after_apply_body(pair: Pair<'_, Rule>) -> bool {
    match pair.as_rule() {
        Rule::resource_expr | Rule::read_resource_expr | Rule::module_call => true,
        Rule::expression => is_after_apply(pair),
        _ => false,
    }
}

impl BackendEvaluationSlice<'_> {
    fn evaluate(
        self,
        inventory: &LoadingInventory<'_>,
        context: &ProviderContext,
    ) -> Result<BackendConfig<NoPlaceholder, RelativeBindingName>, ParseError> {
        let source = &inventory.files[self.backend.file];
        let mut ctx = ParseContext::new(context, source.path, Arc::clone(source.file));
        for id in &self.dependencies.order {
            let declaration = &inventory.declarations[id.0];
            let file = &inventory.files[declaration.file];
            ctx.set_source_scope(file.path, Arc::clone(file.file));
            ctx.set_preprocessed_file(file.file);
            ctx.set_syntax_inventory(inventory.syntax[declaration.file].clone());
            match &declaration.form {
                DeclarationForm::Value(expression) => {
                    debug_assert!(self.value_declarations.contains(id));
                    let value =
                        parse_expression_eval(expression.clone(), &ctx).map_err(|error| {
                            if error.source_file().is_some() {
                                error
                            } else {
                                error.at(&declaration.location)
                            }
                        })?;
                    ctx.set_variable_at_line(
                        declaration.name.clone(),
                        value,
                        declaration.location.span().start_line(),
                    );
                }
                DeclarationForm::Function(pair) => {
                    debug_assert!(self.function_declarations.contains(id));
                    resolve_user_function_declarations(
                        &[FunctionSyntaxDeclaration {
                            name: declaration.name.clone(),
                            path: file.path,
                            file: Arc::clone(file.file),
                            pair: pair.clone(),
                        }],
                        &mut ctx,
                        &FunctionBodyLoopHeaders::default(),
                    )?;
                }
                DeclarationForm::AfterApply | DeclarationForm::Argument => {
                    unreachable!("checked slice")
                }
            }
        }
        ctx.set_source_scope(source.path, Arc::clone(source.file));
        ctx.set_preprocessed_file(source.file);
        ctx.set_syntax_inventory(inventory.syntax[self.backend.file].clone());
        let mut backend = parse_backend_block(self.backend.pair, &ctx, source.file)
            .map_err(|error| error.in_file(source.path))?;
        let mut diagnostics = Vec::new();
        let resolved = TypeCheckSession::run(context, |session| -> Result<(), ParseError> {
            for (key, value) in &mut backend.attributes {
                let location = inventory.syntax[self.backend.file]
                    .backend_keys()
                    .iter()
                    .rev()
                    .find(|record| record.detail() == key)
                    .expect("backend key inventory")
                    .location();
                let evaluated;
                let input = if crate::parser::functions::contains_deferred_user_function_call(value)
                {
                    evaluated =
                        crate::parser::resolve::resolve_backend_user_function_calls(value, session)
                            .map_err(|error| error.at(location))?;
                    &evaluated
                } else {
                    value.as_value()
                };
                let resolved = crate::resolver::resolve_ref_value_with_config(
                    input,
                    &ResolvedBindings::<ParserPlaceholder, RelativeBindingName>::default(),
                    session,
                )
                .map_err(|error| {
                    ParseError::from_resolution(error, location.span().start_line()).at(location)
                })?;
                let known_public = resolved
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                    .is_ok_and(|classification| {
                        classification
                            .into_known()
                            .is_ok_and(|known| !known.is_secret())
                    });
                if !known_public {
                    return Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                        line: location.span().start_line(),
                        message: format!(
                            "backend {} attribute '{key}': the backend value must be known and public before init",
                            backend.backend_type,
                        ),
                    })
                    .at(location));
                }
                *value = PublicValue::admit(resolved).map_err(|error| {
                    ParseError::from_resolution(error.into(), location.span().start_line())
                        .at(location)
                })?;
            }
            Ok(())
        });
        resolved.publish(&mut diagnostics)?;
        backend.into_expanded().map_err(|error| {
            ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                line: 0,
                message: error.to_string(),
            })
            .in_file(source.path)
        })
    }
}

pub(crate) fn parse_init_loading_configuration(
    sources: &[(PathBuf, String)],
    environment: &EnvironmentSnapshot,
) -> Result<InitConfiguration, InitParseFailure> {
    let files = preprocess_loading_sources(sources)?;
    let syntax = parse_loading_syntax(&files)?;
    let mut inventory = LoadingInventory::new(&syntax);
    let context = ProviderContext::new(environment.clone());
    let mut providers = Vec::new();
    let mut backends: Vec<BackendSyntaxDeclaration<'_>> = Vec::new();
    let mut backend_configuration = Vec::new();
    for (file_index, file) in syntax.iter().enumerate() {
        let mut ctx = ParseContext::new(&context, file.path, Arc::clone(file.file));
        ctx.set_syntax_inventory(inventory.syntax[file_index].clone());
        for declaration in file
            .pairs
            .clone()
            .flat_map(|pair| pair.into_inner())
            .filter(|pair| pair.as_rule() == Rule::statement)
            .flat_map(|pair| pair.into_inner())
        {
            match declaration.as_rule() {
                Rule::provider_block => {
                    let loading = parse_provider_loading_header(declaration.clone(), &ctx, None)
                        .map_err(|error| error.in_file(file.path))?;
                    let location =
                        DeclarationLocation::expression_node(&declaration, file.file, file.path);
                    inventory.configuration.push(location);
                    providers.push(loading);
                }
                Rule::backend_block => {
                    let backend_type = declaration
                        .clone()
                        .into_inner()
                        .next()
                        .expect("backend type")
                        .as_str()
                        .to_owned();
                    backend_configuration.push(DeclarationLocation::expression_node(
                        &declaration,
                        file.file,
                        file.path,
                    ));
                    // The existing per-file parser keeps the last block;
                    // directory merging rejects backends in different files.
                    if backends
                        .last()
                        .is_some_and(|backend| backend.file == file_index)
                    {
                        backends.pop();
                    }
                    backends.push(BackendSyntaxDeclaration {
                        file: file_index,
                        backend_type,
                        pair: declaration,
                    });
                }
                Rule::fn_def => {
                    let name = declaration
                        .clone()
                        .into_inner()
                        .next()
                        .expect("function name");
                    inventory.insert(
                        file_index,
                        name,
                        DeclarationForm::Function(declaration),
                        DeclarationKind::UserFunction,
                    );
                }
                Rule::let_binding => {
                    let mut parts = declaration.into_inner();
                    let name = parts.next().expect("let name");
                    let expression = parts.next().expect("let expression");
                    if let Some(primary) = unwrap_to_primary(expression.clone()) {
                        let value = primary.into_inner().next().expect("primary value");
                        if value.as_rule() == Rule::provider_expr {
                            let binding = ParserBindingName::from_let_binding_pair(name.clone());
                            providers.push(
                                parse_provider_loading_header(value.clone(), &ctx, Some(&binding))
                                    .map_err(|error| error.in_file(file.path))?,
                            );
                            inventory
                                .configuration
                                .push(DeclarationLocation::expression_node(
                                    &value, file.file, file.path,
                                ));
                        }
                    }
                    if name.as_str() != "_" {
                        let form = if is_after_apply(expression.clone()) {
                            DeclarationForm::AfterApply
                        } else {
                            DeclarationForm::Value(expression)
                        };
                        inventory.insert(file_index, name, form, DeclarationKind::Binding);
                    }
                }
                Rule::arguments_block => {
                    for parameter in declaration
                        .into_inner()
                        .filter(|part| part.as_rule() == Rule::arguments_param)
                    {
                        let name = parameter.into_inner().next().expect("argument name");
                        inventory.insert(
                            file_index,
                            name,
                            DeclarationForm::Argument,
                            DeclarationKind::Argument,
                        );
                    }
                }
                _ => {}
            }
        }
    }
    // Header literal failures above precede provider-position and backend checks.
    // Preserve every default header, including repeated provider kinds, just
    // as the former init caller passed them to provider resolution.
    // Provider positions precede backend checks, even when there is no backend.
    // Keep the whole file's unrelated secret findings outside this query.
    inventory.secret_positions(&[])?;
    if backends.len() > 1 {
        let file = &syntax[backends[1].file];
        return Err(InitParseFailure::MultipleBackends(file.path.to_path_buf()));
    }
    // Backend positions are checked only after rejecting multiple backends.
    inventory
        .secret_positions(&backend_configuration)
        .map_err(InitParseFailure::backend)?;
    let backend = backends
        .pop()
        .map(|backend| {
            BackendClosureChecker::check(&inventory, backend)?
                .evaluate(&inventory, &context)
                .map_err(InitParseFailure::backend)
        })
        .transpose()?;
    Ok(InitConfiguration { providers, backend })
}
