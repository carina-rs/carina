//! `ParseContext` (per-parse mutable scope) and the small pest helper
//! functions (`next_pair`, `first_inner`, `extract_key_string`) every
//! block parser needs.
//!
//! Extracted from `parser/mod.rs` per #2263 (part 2/2).

use super::DeferredStructuralIf;
use super::ast::{
    AttributePath, AttributePathSegment, BareBindingKind, BareBindingSource, BareBindingUse,
    BindingScopeId, BindingUseOwner, ModuleCallId, ParsedBindingUses, ParsedDeferredForExpression,
    PendingFunctionTypeCheck, PendingValueSlot, ResourceAddress, SourceFileId, SourceSpan,
    TypeExpr, UpstreamState, UserFunction,
};
use super::error::{ParseError, ParseWarning};
use super::{ParserProviderConfig as ProviderConfig, ParserWaitBinding as WaitBinding};
use super::{ProviderContext, Rule};
use crate::eval_value::{EvalValue, UnexpandedStructuralHandle, UnexpandedStructuralHandleKind};
use crate::parser::ParseErrorLeaf;
use crate::resource::SameContent;
use crate::resource::{
    DiagnosticSourceSpan, ModuleSource, ParserPlaceholder, RelativeBindingName,
    Resource as GenericResource, ResourceId, Value as GenericValue,
};
use indexmap::IndexMap;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

type Value = GenericValue<ParserPlaceholder, RelativeBindingName>;
type Resource = GenericResource<ModuleSource, ParserPlaceholder, RelativeBindingName>;
#[derive(Clone)]
pub(crate) struct AuthoredDiagnosticSource {
    path: std::path::PathBuf,
    file: Arc<super::PreprocessedFile>,
    syntax: Option<Arc<super::SyntaxInventory>>,
    secret_positions: Arc<std::sync::OnceLock<crate::validation::secret_uses::SecretUseReport>>,
    preflight_positions: Arc<std::sync::OnceLock<crate::validation::secret_uses::SecretUseReport>>,
}

impl AuthoredDiagnosticSource {
    fn new(path: std::path::PathBuf, file: Arc<super::PreprocessedFile>) -> Self {
        Self {
            path,
            file,
            syntax: None,
            secret_positions: Arc::default(),
            preflight_positions: Arc::default(),
        }
    }
}

#[derive(Clone)]
pub(super) struct EvaluationOnly;

pub(crate) trait EvaluationSource: Clone {
    fn evaluation_site_at(
        &self,
        location: &super::DeclarationLocation,
    ) -> super::evaluation::EvaluationSite;
}
impl EvaluationSource for AuthoredDiagnosticSource {
    fn evaluation_site_at(
        &self,
        location: &super::DeclarationLocation,
    ) -> super::evaluation::EvaluationSite {
        if location.file().path() == self.path {
            super::evaluation::EvaluationSite::from_location(location, &self.file)
        } else {
            Default::default()
        }
    }
}
impl EvaluationSource for EvaluationOnly {
    fn evaluation_site_at(
        &self,
        _location: &super::DeclarationLocation,
    ) -> super::evaluation::EvaluationSite {
        Default::default()
    }
}

pub(super) enum ParsedKey {
    Literal(String),
    Rejected,
}

/// Parser-local lexical binding kind.
///
/// Structural bindings (resources, module calls, `for` results, waits,
/// upstream state, and imports) are distinct from ordinary values. Their
/// parser-only handle records reference behavior without entering the public
/// value model, preventing access parsing from mistaking a structural address
/// such as `roles[0]` for value indexing.
#[derive(Clone)]
pub(super) enum ParseBinding {
    Value {
        value: Box<EvalValue>,
        shared_value: OnceCell<
            Arc<
                crate::resource::PublicValue<
                    crate::resource::ParserPlaceholder,
                    RelativeBindingName,
                >,
            >,
        >,
        source_line: usize,
        declaration: crate::schema::BindingKind,
        declared_type: Option<Arc<TypeExpr>>,
        scope: BindingScopeId,
    },
    Structural {
        handle: UnexpandedStructuralHandle,
        scope: BindingScopeId,
    },
}

#[derive(Clone, Copy)]
pub(super) enum ParseBindingRef<'a> {
    Value {
        value: &'a EvalValue,
        declaration: crate::schema::BindingKind,
        declared_type: Option<&'a Arc<TypeExpr>>,
    },
    Structural(&'a UnexpandedStructuralHandle),
    Unbound,
}

/// Captured dot authority can only be minted by a function-body loop head.
/// It records a handle, never a precomputed rejection or diagnostic.
#[derive(Debug, Clone)]
pub(super) struct FunctionBodyLoopHandle<B: crate::resource::BindingAddress = RelativeBindingName> {
    handle: UnexpandedStructuralHandle<B>,
}

impl<B: crate::resource::BindingAddress> FunctionBodyLoopHandle<B> {
    pub(super) fn handle(&self) -> &UnexpandedStructuralHandle<B> {
        &self.handle
    }

    pub(super) fn map_bindings<C: crate::resource::BindingAddress>(
        self,
        map: &mut impl FnMut(B) -> C,
    ) -> FunctionBodyLoopHandle<C> {
        FunctionBodyLoopHandle {
            handle: self.handle.map_bindings(map),
        }
    }
}

pub(super) enum DottedBindingRef<'a> {
    Lexical(ParseBindingRef<'a>),
    FunctionBodyLoop(FunctionBodyLoopHead<'a>),
}

/// A body head exposes selection without exposing an ordinary structural handle.
pub(super) struct FunctionBodyLoopHead<'a> {
    header: &'a crate::eval_value::ForExprHeader,
}

/// Only an accepted child can enter child-reference lowering. A rejected dot
/// keeps main's ordinary recovery value; its loop authority lives in captured
/// syntax, and the expression judge owns its selector diagnostic.
pub(super) struct SelectedBodyLoopChild {
    child: crate::eval_value::SelectedLoopChild<RelativeBindingName>,
    locations: super::ReferenceLocations,
}
impl FunctionBodyLoopHead<'_> {
    pub(super) fn select(
        self,
        field: &str,
        pair: &pest::iterators::Pair<'_, Rule>,
        ctx: &ParseContext<'_>,
    ) -> Option<SelectedBodyLoopChild> {
        ctx.authored_nodes.record_function_body_loop_handle(
            pair,
            FunctionBodyLoopHandle {
                handle: self.header.clone().into_handle(),
            },
        );
        crate::eval_value::select_dot(self.header.loop_group(), field)
            .ok()
            .map(|child| SelectedBodyLoopChild {
                child,
                locations: ctx.reference_locations(pair),
            })
    }
}
impl SelectedBodyLoopChild {
    pub(super) fn map_value(
        self,
        lower: impl FnOnce(Value) -> Result<EvalValue, ParseError>,
    ) -> Result<EvalValue, ParseError> {
        let value = lower(self.child.into_lookup().reference())?;
        Ok(match value {
            EvalValue::User(value) => {
                EvalValue::from_value(value.into_value().with_reference_locations(&self.locations))
            }
            other => other,
        })
    }
}

/// Directory-local loop declarations available only to function-body dots.
/// The private table cannot be used as ordinary binding seeds or defaults.
#[derive(Clone, Default)]
pub(super) struct FunctionBodyLoopHeaders {
    handles: Arc<IndexMap<String, crate::eval_value::ForExprHeader>>,
}

impl FunctionBodyLoopHeaders {
    pub(super) fn collect(pairs: pest::iterators::Pairs<'_, Rule>) -> Result<Self, ParseError> {
        let mut handles = IndexMap::new();
        for statement in pairs
            .filter(|pair| pair.as_rule() == Rule::file)
            .flat_map(|file| file.into_inner())
            .filter(|pair| pair.as_rule() == Rule::statement)
            .flat_map(|statement| statement.into_inner())
            .filter(|pair| pair.as_rule() == Rule::let_binding)
        {
            let mut inner = statement.into_inner();
            let name = next_pair(&mut inner, "binding name", "let binding")?;
            let rhs = next_pair(&mut inner, "expression", "let binding")?;
            if let Some(header) = super::let_binding::descend_let_rhs(name.as_str(), rhs)?
                .and_then(super::let_binding::LetRhs::into_body_loop_header)
            {
                handles.insert(name.as_str().to_owned(), header);
            }
        }
        Ok(Self {
            handles: Arc::new(handles),
        })
    }

    pub(super) fn extend(&mut self, other: Self) {
        Arc::make_mut(&mut self.handles).extend(Arc::unwrap_or_clone(other.handles));
    }
}

/// Parse context (variable scope)
#[derive(Clone)]
pub(crate) struct ParseContext<'cfg, Source = AuthoredDiagnosticSource> {
    /// All lexical bindings, with value and structural bindings represented
    /// as disjoint variants. Value bindings carry `EvalValue` because partial
    /// applications can live until a later pipe finishes the application.
    pub(super) bindings: IndexMap<String, ParseBinding>,
    pub(super) allowed_secret_positions:
        Arc<Vec<crate::validation::secret_uses::AllowedSecretPosition>>,
    provider_argument_scope: Option<Arc<super::SyntaxInventory>>,
    /// Dot addressing authority for function bodies; bare names and
    /// subscripts retain their existing isolated-function interpretation.
    function_body_loops: FunctionBodyLoopHeaders,
    /// Inherited resources are immutable in a lexical child. Sharing the table
    /// avoids copying every earlier resource and its judged slots per block.
    pub(super) resource_bindings: Arc<HashMap<String, Resource>>,
    /// Imported modules (alias -> path)
    pub(super) imported_modules: HashMap<String, String>,
    /// User-defined functions
    pub(super) user_functions: Arc<IndexMap<String, UserFunction>>,
    /// Structural definition results shared across rewrites and fresh contexts
    /// for captured lexical calls. They do not depend on substitutions.
    pub(super) function_definitions: crate::value_walk::DefinitionMemo<RelativeBindingName>,
    /// Interned user-function definitions used by deferred call nodes.
    /// Invalidated together with `user_function_scope` whenever the mutable
    /// parser table changes.
    resolved_user_functions: RefCell<HashMap<String, Arc<UserFunction>>>,
    /// Function names injected from sibling files for this directory parse.
    /// A local definition may replace its seed once; a second local
    /// definition remains a duplicate.
    pub(super) seeded_user_functions: HashSet<String>,
    /// Functions currently being evaluated (for recursion detection)
    pub(super) evaluating_functions: Vec<String>,
    /// Parser configuration (environment and custom validators)
    pub(super) config: &'cfg ProviderContext,
    pub(super) session:
        Option<&'cfg dyn crate::validation::deferred_types::ProviderTypeCheckContext>,
    /// Binding names from structurally-required expressions (if/for/read)
    pub(super) structural_bindings: HashSet<String>,
    /// Upstream state bindings (binding_name -> UpstreamState)
    pub(super) upstream_states: HashMap<String, UpstreamState>,
    /// `wait` bindings declared via `let <name> = wait <target> { ... }`
    /// (binding_name -> WaitBinding).
    pub(super) wait_bindings: HashMap<String, WaitBinding>,
    /// Named provider instances declared via
    /// `let <name> = provider <kind> { ... }`. Drained into
    /// `ParsedFile.providers` by the top-level parse loop.
    pub(super) named_provider_instances: Vec<ProviderConfig>,
    /// Non-fatal warnings collected during parsing
    warnings: Rc<RefCell<Vec<ParseWarning>>>,
    /// Deferred for-expressions collected during parsing.
    ///
    /// The resource-only resolved representation is produced later by the
    /// module-resolution seam; parser output has exactly one deferred-loop
    /// source of truth.
    pub(super) parsed_deferred_for_expressions: Vec<ParsedDeferredForExpression>,
    /// Module-argument-dependent structural `if` templates.
    pub(super) deferred_module_ifs: Vec<DeferredStructuralIf>,
    /// Names pre-registered via the directory-aware seed pass
    /// (`parse_with_seeded_bindings`). Excluded from local duplicate-
    /// binding checks, so a `let role = ...` in this file does not
    /// collide with the seed installed because the same name is
    /// declared in a sibling `.crn`. See #2817.
    pub(super) seeded_bindings: HashSet<String>,
    /// Bootstrap-evaluated calls whose provider-backed annotations must be
    /// checked once schemas are available. Shared by cloned lexical contexts
    /// so calls evaluated inside function bodies and loops reach the file.
    pub(super) pending_function_type_checks: Rc<RefCell<Vec<PendingFunctionTypeCheck>>>,
    /// Directory bootstrap parses may encounter a sibling name before the
    /// fixed point has classified it as a value or structural binding. Static
    /// control-flow expressions defer only that provisional case; the final
    /// parse runs with this disabled and reports the classified error.
    pub(super) defer_provisional_static_conditions: bool,
    /// Shared parser-side provenance recorder. Real lexical child contexts
    /// share it; expression parsing never clones the context merely to change
    /// sink behavior.
    pub(super) parsed_binding_uses: Rc<RefCell<ParsedBindingUses>>,
    pub(super) binding_scope: BindingScopeId,
    binding_scope_source_file: std::path::PathBuf,
    diagnostic_source: Source,
    authored_nodes: Arc<super::retained::CapturedNodes>,
    next_binding_scope: Rc<Cell<u64>>,
    /// The exact preprocessing map for the file whose pest pairs are being
    /// lowered. Shared ownership lets nested parser contexts preserve authored
    /// positions without exposing a raw line/column constructor.
    source_position_map: Option<Arc<crate::heredoc::PreprocessResult>>,
    evaluation_scopes: super::evaluation::EvaluationScopes,
}

impl<'cfg> ParseContext<'cfg, AuthoredDiagnosticSource> {
    pub(super) fn evaluation_site(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> super::evaluation::ScopedEvaluation {
        self.evaluation_scopes
            .attach(super::evaluation::EvaluationSite::from_pair(
                pair,
                &self.diagnostic_source.file,
            ))
    }

    pub(super) fn authored_key(
        &self,
        pair: pest::iterators::Pair<'_, Rule>,
    ) -> super::AttributeKey {
        super::AttributeKey::authored_in_file(pair, &self.diagnostic_source.file)
    }

    pub(super) fn diagnostic_source_text(
        &self,
        pair: pest::iterators::Pair<'_, Rule>,
    ) -> super::retained::DiagnosticSourceText {
        super::retained::diagnostic_source_text(
            pair,
            &self.diagnostic_source.file,
            &self.diagnostic_source.path,
        )
    }

    pub(super) fn new(
        config: &'cfg ProviderContext,
        source_file: &std::path::Path,
        preprocessed_file: Arc<super::PreprocessedFile>,
    ) -> Self {
        Self::with_source(
            config,
            source_file.to_path_buf(),
            AuthoredDiagnosticSource::new(source_file.to_path_buf(), preprocessed_file),
        )
    }

    pub(super) fn set_source_scope(
        &mut self,
        source_file: &std::path::Path,
        preprocessed_file: Arc<super::PreprocessedFile>,
    ) {
        self.binding_scope = BindingScopeId::root(source_file);
        self.binding_scope_source_file = source_file.to_path_buf();
        self.diagnostic_source =
            AuthoredDiagnosticSource::new(source_file.to_path_buf(), preprocessed_file);
    }

    pub(super) fn set_syntax_inventory(&mut self, syntax: super::SyntaxInventory) {
        self.set_authored_nodes(syntax.expressions().captured_nodes());
        self.allowed_secret_positions = Arc::new(syntax.secret_uses().allowed_positions().to_vec());
        self.diagnostic_source.syntax = Some(Arc::new(syntax));
    }

    pub(super) fn take_syntax_inventory(&mut self) -> super::SyntaxInventory {
        Arc::unwrap_or_clone(
            self.diagnostic_source
                .syntax
                .take()
                .expect("file lowering retains its syntax inventory"),
        )
    }

    pub(super) fn provider_declaration(
        &self,
        pair: pest::iterators::Pair<'_, super::Rule>,
        binding: Option<String>,
    ) -> super::Located<super::elements::ProviderDeclaration> {
        let source = &self.diagnostic_source;
        let mut declaration =
            super::elements::provider_declaration(pair, binding, &source.file, &source.path);
        if let Some(retained) = source.syntax.as_ref().and_then(|syntax| {
            syntax
                .provider_declarations()
                .iter()
                .find(|retained| retained.secret_location == declaration.secret_location)
        }) {
            declaration.detail_mut().scope = retained.scope;
        }
        declaration
    }

    pub(super) fn set_provider_argument_scope(&mut self, syntax: Arc<super::SyntaxInventory>) {
        if let Some(local) = self.diagnostic_source.syntax.as_mut() {
            Arc::make_mut(local).set_provider_argument_judgements(Arc::clone(
                syntax.provider_argument_judgements(),
            ));
        }
        self.allowed_secret_positions = Arc::new(syntax.secret_uses().allowed_positions().to_vec());
        self.provider_argument_scope = Some(syntax);
    }

    pub(super) fn provider_argument_syntax(
        &self,
        location: &super::DeclarationLocation,
    ) -> Result<crate::validation::secret_uses::KnownProviderArgumentSyntax, super::ParseError>
    {
        self.provider_argument_scope
            .as_ref()
            .or(self.diagnostic_source.syntax.as_ref())
            .ok_or_else(|| {
                super::ParseError::Leaf(super::ParseErrorLeaf::InternalError {
                    expected: "retained syntax".into(),
                    context: "provider arguments".into(),
                })
            })?
            .provider_argument_syntax(location)
    }

    pub(super) fn secret_position_report(&self) -> crate::validation::secret_uses::SecretUseReport {
        self.authored_secret_report(
            &self.diagnostic_source.secret_positions,
            super::SyntaxInventory::judge_failed_parse,
        )
    }

    pub(super) fn preflight_secret_positions(
        &self,
    ) -> crate::validation::secret_uses::SecretUseReport {
        self.authored_secret_report(
            &self.diagnostic_source.preflight_positions,
            super::SyntaxInventory::judge_before_evaluation,
        )
    }

    fn authored_secret_report(
        &self,
        cache: &std::sync::OnceLock<crate::validation::secret_uses::SecretUseReport>,
        judge: impl FnOnce(&super::SyntaxInventory) -> crate::validation::secret_uses::SecretUseReport,
    ) -> crate::validation::secret_uses::SecretUseReport {
        let source = &self.diagnostic_source;
        cache
            .get_or_init(|| {
                if let Some(syntax) = &source.syntax {
                    return judge(syntax);
                }
                // Declaration prepasses recover syntax from the same in-memory source.
                let pairs = source
                    .file
                    .parse()
                    .expect("semantic lowering has valid syntax");
                let (syntax, _) =
                    super::SyntaxInventory::from_pairs(pairs, &source.file, &source.path);
                judge(&syntax)
            })
            .clone()
    }

    pub(super) fn for_function_body(
        &self,
        body: &super::functions::FunctionBodyContext<'_>,
    ) -> Self {
        let mut context = self.isolated();
        context.function_body_loops = body.loop_headers().clone();
        context
    }

    pub(super) fn isolated(&self) -> Self {
        let mut context = Self::with_source(
            self.config,
            self.binding_scope_source_file.clone(),
            self.diagnostic_source.clone(),
        );
        context.session = self.session;
        context.authored_nodes = self.authored_nodes.clone();
        context.allowed_secret_positions = Arc::clone(&self.allowed_secret_positions);
        context.provider_argument_scope = self.provider_argument_scope.clone();
        context.evaluation_scopes = self.evaluation_scopes.clone();
        context
    }

    pub(super) fn set_preprocessed_file(&mut self, file: &super::PreprocessedFile) {
        self.source_position_map = Some(file.shared_position_map());
    }

    pub(super) fn original_position(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> Result<crate::heredoc::OriginalPosition, ParseError> {
        let byte = pair.as_span().start();
        Ok(self.source_position_map.as_ref().map_or_else(
            || self.diagnostic_source.file.original_position(byte),
            |map| map.original_position(byte),
        ))
    }

    pub(super) fn source_file(&self) -> &std::path::Path {
        &self.diagnostic_source.path
    }

    pub(super) fn authored_resource_declaration(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> Option<super::retained::SlotDeclarationId> {
        self.authored_nodes.resource_declaration(pair)
    }
    pub(super) fn conversion_type_source(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> super::BindingTypeSource {
        match self.authored_nodes.node_id(pair) {
            Some(node) => super::BindingTypeSource::Conversion(node),
            None => super::BindingTypeSource::MissingConversion,
        }
    }
    pub(super) fn authored_resource_slots(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
        sinks: &HashMap<String, super::retained::SinkExpression>,
        values: &IndexMap<String, Value>,
        kind: crate::schema::SchemaKind,
    ) -> Result<super::retained::AuthoredSlots, ParseError> {
        super::retained::resource_slots(pair, &self.authored_nodes, sinks, values, kind)
    }

    pub(super) fn record_retained_eval(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
        value: &crate::eval_value::EvalValue,
    ) {
        if let Ok(value) = value.clone().into_value() {
            self.authored_nodes.record(pair, value);
        }
    }

    pub(super) fn record_selected_condition(
        &self,
        token: &pest::iterators::Pair<'_, Rule>,
        selected: bool,
    ) {
        self.authored_nodes
            .record_selected_condition(token, selected);
    }

    pub(super) fn set_authored_nodes(&mut self, nodes: Arc<super::retained::CapturedNodes>) {
        self.authored_nodes = nodes;
    }

    pub(super) fn evaluate_retained_expression(
        &self,
        pair: pest::iterators::Pair<'_, Rule>,
        reduce: impl FnOnce() -> Result<Value, ParseError>,
    ) -> Result<super::retained::ExprValue, ParseError> {
        super::retained::evaluate(
            pair,
            &self.diagnostic_source.file,
            &self.diagnostic_source.path,
            &self.authored_nodes,
            reduce,
        )
    }

    pub(super) fn evaluate_retained_sink(
        &self,
        pair: pest::iterators::Pair<'_, Rule>,
        reduce: impl FnOnce() -> Result<crate::eval_value::ParsedSinkValue, ParseError>,
    ) -> Result<super::retained::SinkExpression, ParseError> {
        super::retained::evaluate_sink(
            pair,
            &self.diagnostic_source.file,
            &self.diagnostic_source.path,
            &self.authored_nodes,
            reduce,
        )
    }

    pub(super) fn reject_conversion_boundary(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> bool {
        self.authored_nodes.reject_boundary(pair)
    }
    pub(super) fn recover_converted_evaluation(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
        value: Result<crate::eval_value::EvalValue, ParseError>,
    ) -> Result<crate::eval_value::EvalValue, ParseError> {
        self.authored_nodes.recover_evaluation(pair, value)
    }
    pub(super) fn key_string(
        &self,
        pair: pest::iterators::Pair<'_, Rule>,
    ) -> Result<ParsedKey, ParseError> {
        match extract_key_string(pair.clone()) {
            Ok(key) => Ok(ParsedKey::Literal(key)),
            Err(error) => {
                if self.reject_conversion_boundary(&pair) {
                    Ok(ParsedKey::Rejected)
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(super) fn authored_node_id(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> Option<super::retained::NodeId> {
        self.authored_nodes.node_id(pair)
    }

    pub(super) fn access_locations(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> super::AccessLocations {
        super::AccessLocations::from_pair(
            pair,
            &self.diagnostic_source.file,
            &self.diagnostic_source.path,
        )
        .with_node(self.authored_nodes.node_id(pair))
    }

    pub(super) fn reference_locations(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> super::ReferenceLocations {
        super::ReferenceLocations::from_pair(
            pair,
            &self.diagnostic_source.file,
            &self.diagnostic_source.path,
        )
    }

    pub(super) fn declaration_location(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> super::DeclarationLocation {
        super::DeclarationLocation::from_pair(
            pair,
            &self.diagnostic_source.file,
            &self.diagnostic_source.path,
        )
    }

    pub(super) fn literal_string_location(
        &self,
        pair: &pest::iterators::Pair<'_, Rule>,
        interpolation: Option<std::ops::Range<usize>>,
    ) -> super::DeclarationLocation {
        super::DeclarationLocation::literal_string(
            pair,
            interpolation,
            &self.diagnostic_source.file,
            &self.diagnostic_source.path,
        )
    }

    pub(super) fn diagnostic_source_span(
        &self,
        pair: &pest::iterators::Pair<'_, super::Rule>,
    ) -> DiagnosticSourceSpan {
        DiagnosticSourceSpan::from_declaration(self.declaration_location(pair))
    }

    /// Only directive values exclude trailing trivia consumed by pest's
    /// expression wrappers; other diagnostics retain their original pair span.
    pub(super) fn directive_value_source_span(
        &self,
        pair: &pest::iterators::Pair<'_, super::Rule>,
    ) -> DiagnosticSourceSpan {
        DiagnosticSourceSpan::from_declaration(self.declaration_location(pair))
    }
}

impl<'cfg> ParseContext<'cfg, EvaluationOnly> {
    pub(super) fn for_evaluation_in_session(
        session: &'cfg dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Self {
        let mut context = Self::for_evaluation(session.catalog());
        context.session = Some(session);
        context
    }

    pub(super) fn for_evaluation(config: &'cfg ProviderContext) -> Self {
        Self::with_source(config, std::path::PathBuf::new(), EvaluationOnly)
    }
}

impl<'cfg, Source: EvaluationSource> ParseContext<'cfg, Source> {
    pub(super) fn evaluation_site_at(
        &self,
        location: &super::DeclarationLocation,
    ) -> super::evaluation::EvaluationSite {
        self.evaluation_scopes
            .capture(self.diagnostic_source.evaluation_site_at(location))
    }

    pub(super) fn resume_evaluation(
        &self,
        site: &super::evaluation::EvaluationSite,
    ) -> super::evaluation::ScopedEvaluation {
        self.evaluation_scopes.attach(site.clone())
    }

    pub(super) fn typecheck_provider_context(
        &self,
    ) -> crate::validation::typecheck::TypecheckProviderContext<'cfg> {
        match self.session {
            Some(session) => {
                crate::validation::typecheck::TypecheckProviderContext::for_session(session)
            }
            None => crate::validation::typecheck::TypecheckProviderContext::for_parser(self.config),
        }
    }

    fn with_source(
        config: &'cfg ProviderContext,
        source_file: std::path::PathBuf,
        diagnostic_source: Source,
    ) -> Self {
        Self {
            bindings: IndexMap::new(),
            allowed_secret_positions: Arc::default(),
            provider_argument_scope: None,
            function_body_loops: FunctionBodyLoopHeaders::default(),
            resource_bindings: Arc::default(),
            imported_modules: HashMap::new(),
            user_functions: Arc::new(IndexMap::new()),
            resolved_user_functions: RefCell::new(HashMap::new()),
            function_definitions: Default::default(),
            seeded_user_functions: HashSet::new(),
            evaluating_functions: Vec::new(),
            config,
            session: None,
            structural_bindings: HashSet::new(),
            upstream_states: HashMap::new(),
            wait_bindings: HashMap::new(),
            named_provider_instances: Vec::new(),
            warnings: Rc::new(RefCell::new(Vec::new())),
            parsed_deferred_for_expressions: Vec::new(),
            deferred_module_ifs: Vec::new(),
            seeded_bindings: HashSet::new(),
            pending_function_type_checks: Rc::new(RefCell::new(Vec::new())),
            defer_provisional_static_conditions: false,
            parsed_binding_uses: Rc::new(RefCell::new(ParsedBindingUses::default())),
            binding_scope: BindingScopeId::root(&source_file),
            binding_scope_source_file: source_file,
            diagnostic_source,
            authored_nodes: Arc::default(),
            next_binding_scope: Rc::new(Cell::new(1)),
            source_position_map: None,
            evaluation_scopes: Default::default(),
        }
    }

    pub(super) fn child_scope(&self) -> Self {
        let ordinal = self.next_binding_scope.get();
        self.next_binding_scope.set(ordinal + 1);
        let mut child = self.clone();
        child.binding_scope = self
            .binding_scope
            .child(&self.binding_scope_source_file, ordinal);
        child
    }

    pub(super) fn take_parsed_binding_uses(&self) -> ParsedBindingUses {
        std::mem::take(&mut *self.parsed_binding_uses.borrow_mut())
    }

    pub(super) fn push_warning(&self, warning: ParseWarning) {
        self.warnings.borrow_mut().push(warning);
    }

    pub(super) fn extend_warnings(&self, warnings: impl IntoIterator<Item = ParseWarning>) {
        self.warnings.borrow_mut().extend(warnings);
    }

    pub(super) fn take_warnings(&self) -> Vec<ParseWarning> {
        let warnings = std::mem::take(&mut *self.warnings.borrow_mut());
        let mut deduplicated = Vec::with_capacity(warnings.len());
        for warning in warnings {
            if !deduplicated.contains(&warning) {
                deduplicated.push(warning);
            }
        }
        deduplicated
    }

    pub(super) fn restore_warnings(&self, mut warnings: Vec<ParseWarning>) {
        warnings.append(&mut self.take_warnings());
        *self.warnings.borrow_mut() = warnings;
    }

    pub(super) fn remap_binding_use_resource(&self, from: &ResourceId, to: &ResourceId) {
        self.parsed_binding_uses
            .borrow_mut()
            .remap_resource_owner(from, to);
    }

    pub(super) fn remap_binding_use_module_call(&self, from: &ModuleCallId, to: &ModuleCallId) {
        self.parsed_binding_uses
            .borrow_mut()
            .remap_module_call_owner(from, to);
    }

    pub(super) fn record_pending_function_type_check(&self, mut check: PendingFunctionTypeCheck) {
        check.evaluation = self.evaluation_scopes.capture(check.evaluation);
        let mut checks = self.pending_function_type_checks.borrow_mut();
        if !checks.iter().any(|c| c.same_content(&check)) {
            checks.push(check);
        }
    }

    fn invalidate_user_function_cache(&self) {
        self.resolved_user_functions.borrow_mut().clear();
    }

    pub(super) fn replace_user_functions(&mut self, functions: IndexMap<String, UserFunction>) {
        self.user_functions = Arc::new(functions);
        self.invalidate_user_function_cache();
    }

    pub(super) fn replace_shared_user_functions(
        &mut self,
        functions: Arc<IndexMap<String, UserFunction>>,
    ) {
        self.user_functions = functions;
        self.invalidate_user_function_cache();
    }

    pub(super) fn extend_user_functions(&mut self, functions: IndexMap<String, UserFunction>) {
        Arc::make_mut(&mut self.user_functions).extend(functions);
        self.invalidate_user_function_cache();
    }

    pub(super) fn insert_user_function(&mut self, name: String, function: UserFunction) {
        Arc::make_mut(&mut self.user_functions).insert(name, function);
        self.invalidate_user_function_cache();
    }

    pub(super) fn user_functions_mut(&mut self) -> &mut IndexMap<String, UserFunction> {
        self.invalidate_user_function_cache();
        Arc::make_mut(&mut self.user_functions)
    }

    pub(super) fn resolved_user_function(&self, name: &str) -> Option<Arc<UserFunction>> {
        if let Some(function) = self.resolved_user_functions.borrow().get(name) {
            return Some(Arc::clone(function));
        }
        let function = Arc::new(self.user_functions.get(name)?.clone());
        self.resolved_user_functions
            .borrow_mut()
            .insert(name.to_string(), Arc::clone(&function));
        Some(function)
    }

    pub(super) fn shared_user_function_scope(&self) -> Arc<IndexMap<String, UserFunction>> {
        Arc::clone(&self.user_functions)
    }

    /// True if `name` was pre-registered via the directory-aware seed
    /// pass and not yet shadowed by a local declaration. Used by entry
    /// points that perform duplicate-binding checks (`let`, `arguments`)
    /// to allow a local declaration to overwrite the seeded placeholder
    /// without falsely flagging a duplicate. See #2817.
    pub(in crate::parser) fn is_seeded_binding(&self, name: &str) -> bool {
        self.seeded_bindings.contains(name)
    }

    /// Drop `name` from the seeded set. Called as soon as a local
    /// declaration overwrites the seeded placeholder, so subsequent
    /// `let foo = ...` redeclarations within the same file *are* still
    /// flagged as duplicates.
    pub(in crate::parser) fn unmark_seeded(&mut self, name: &str) {
        self.seeded_bindings.remove(name);
    }

    pub(super) fn set_variable(&mut self, name: String, value: impl Into<EvalValue>) {
        self.set_variable_at_line(name, value, 0);
    }

    pub(super) fn set_variable_at_line(
        &mut self,
        name: String,
        value: impl Into<EvalValue>,
        source_line: usize,
    ) {
        self.bindings.insert(
            name,
            ParseBinding::Value {
                value: Box::new(value.into()),
                shared_value: OnceCell::new(),
                source_line,
                declaration: crate::schema::BindingKind::Let,
                declared_type: None,
                scope: self.binding_scope.clone(),
            },
        );
    }

    pub(super) fn set_argument_variable(
        &mut self,
        name: String,
        value: impl Into<EvalValue>,
        declared_type: Option<TypeExpr>,
    ) {
        self.bindings.insert(
            name,
            ParseBinding::Value {
                value: Box::new(value.into()),
                shared_value: OnceCell::new(),
                source_line: 0,
                declaration: crate::schema::BindingKind::Argument,
                declared_type: declared_type.map(Arc::new),
                scope: self.binding_scope.clone(),
            },
        );
    }

    pub(super) fn set_structural_binding(
        &mut self,
        name: String,
        handle: UnexpandedStructuralHandle,
    ) {
        self.bindings.insert(
            name,
            ParseBinding::Structural {
                handle,
                scope: self.binding_scope.clone(),
            },
        );
    }

    pub(super) fn set_structural_alias(
        &mut self,
        name: String,
        handle: UnexpandedStructuralHandle,
    ) {
        self.bindings.insert(
            name.clone(),
            ParseBinding::Structural {
                handle: handle.with_alias(name),
                scope: self.binding_scope.clone(),
            },
        );
    }

    pub(super) fn get_variable(&self, name: &str) -> Option<&EvalValue> {
        match self.bindings.get(name) {
            Some(ParseBinding::Value { value, .. }) => Some(value.as_ref()),
            Some(ParseBinding::Structural { .. }) | None => None,
        }
    }

    pub(super) fn lookup_binding(&self, name: &str) -> ParseBindingRef<'_> {
        match self.bindings.get(name) {
            Some(ParseBinding::Value {
                value,
                declaration,
                declared_type,
                ..
            }) => ParseBindingRef::Value {
                value: value.as_ref(),
                declaration: *declaration,
                declared_type: declared_type.as_ref(),
            },
            Some(ParseBinding::Structural { handle, .. }) => ParseBindingRef::Structural(handle),
            None => ParseBindingRef::Unbound,
        }
    }

    pub(super) fn lookup_dotted_binding(&self, name: &str) -> DottedBindingRef<'_> {
        match self.lookup_binding(name) {
            ParseBindingRef::Unbound => self.function_body_loops.handles.get(name).map_or(
                DottedBindingRef::Lexical(ParseBindingRef::Unbound),
                |header| DottedBindingRef::FunctionBodyLoop(FunctionBodyLoopHead { header }),
            ),
            binding => DottedBindingRef::Lexical(binding),
        }
    }

    fn binding_scope(&self, name: &str) -> Option<&BindingScopeId> {
        match self.bindings.get(name) {
            Some(ParseBinding::Value { scope, .. } | ParseBinding::Structural { scope, .. }) => {
                Some(scope)
            }
            None => None,
        }
    }

    fn shared_binding_value(
        &self,
        name: &str,
    ) -> Option<
        Arc<crate::resource::PublicValue<crate::resource::ParserPlaceholder, RelativeBindingName>>,
    > {
        let ParseBinding::Value {
            value,
            shared_value,
            ..
        } = self.bindings.get(name)?
        else {
            return None;
        };
        if let Some(value) = shared_value.get() {
            return Some(Arc::clone(value));
        }
        let value = Arc::new(value.as_ref().clone().into_public_value().ok()?);
        let _ = shared_value.set(Arc::clone(&value));
        Some(value)
    }

    pub(super) fn contains_binding(&self, name: &str) -> bool {
        self.bindings.contains_key(name)
    }

    pub(super) fn set_resource_binding(&mut self, name: String, resource: Resource) {
        if !matches!(
            self.bindings.get(&name),
            Some(ParseBinding::Structural { .. })
        ) {
            self.set_structural_binding(
                name.clone(),
                UnexpandedStructuralHandle::new(
                    UnexpandedStructuralHandleKind::Resource(super::ast::ResourceTypePath::new(
                        resource.id.provider.clone(),
                        resource.id.resource_type.clone(),
                    )),
                    name.clone(),
                ),
            );
        }
        Arc::make_mut(&mut self.resource_bindings).insert(name, resource);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StructuralSinkMode {
    Pending,
    DirectHandle,
}

#[derive(Clone)]
enum BindingUseRecording {
    Ordinary,
    ConversionOperand(super::BindingTypeSource),
}

#[derive(Clone)]
pub(crate) struct ExpressionMode<'a> {
    sink: Option<ExpressionSink<'a>>,
    source: Option<IntegerOperandContext<'a>>,
    is_integer_operand: bool,
    binding_uses: BindingUseRecording,
}

#[derive(Clone, Copy)]
pub(crate) struct IntegerOperandContext<'a> {
    pub(crate) source_file: &'a std::path::Path,
    pub(crate) preprocessed_file: &'a super::PreprocessedFile,
}

#[derive(Clone)]
struct ExpressionSink<'a> {
    owner: BindingUseOwner,
    root_path: AttributePath,
    path: AttributePath,
    source_file: &'a std::path::Path,
    preprocessed_file: &'a super::PreprocessedFile,
    structural: StructuralSinkMode,
}

impl ExpressionMode<'_> {
    pub(super) fn provider_function_site(&self) -> Option<crate::resource::ProviderFunctionSite> {
        let sink = self.sink.as_ref()?;
        match &sink.owner {
            BindingUseOwner::Resource(address) => Some(crate::resource::ProviderFunctionSite::new(
                address.resource_id().clone(),
                sink.root_path.root_name(),
            )),
            BindingUseOwner::ModuleArgument { .. } => None,
        }
    }
    pub(super) fn is_resource_input(&self) -> bool {
        self.sink
            .as_ref()
            .is_some_and(|sink| matches!(sink.owner, BindingUseOwner::Resource(_)))
    }

    pub(super) const fn untyped() -> Self {
        Self {
            sink: None,
            source: None,
            is_integer_operand: false,
            binding_uses: BindingUseRecording::Ordinary,
        }
    }
}

impl<'a> ExpressionMode<'a> {
    /// Conversion owns the type judgement. Structural uses and pending slots
    /// still belong to the ordinary bare-handle gate, even for an operand.
    pub(super) fn conversion_operand(&self, source: super::BindingTypeSource) -> Self {
        Self {
            binding_uses: BindingUseRecording::ConversionOperand(source),
            is_integer_operand: false,
            ..self.clone()
        }
    }

    pub(super) fn resource_input_origin(&self) -> Option<super::retained::SlotDeclarationId> {
        self.sink.as_ref().and_then(|sink| match &sink.owner {
            BindingUseOwner::Resource(address) => address.input_origin(),
            BindingUseOwner::ModuleArgument { .. } => None,
        })
    }
    pub(super) fn resource(
        id: ResourceId,
        source_file: &'a std::path::Path,
        preprocessed_file: &'a super::PreprocessedFile,
        origin: Option<super::retained::SlotDeclarationId>,
    ) -> Self {
        Self {
            sink: Some(ExpressionSink {
                owner: BindingUseOwner::Resource(ResourceAddress::new(id, origin)),
                root_path: AttributePath::root("<resource>"),
                path: AttributePath::root("<resource>"),
                source_file,
                preprocessed_file,
                structural: StructuralSinkMode::Pending,
            }),
            source: Some(IntegerOperandContext {
                source_file,
                preprocessed_file,
            }),
            is_integer_operand: false,
            binding_uses: BindingUseRecording::Ordinary,
        }
    }

    pub(super) fn module_argument(
        call: super::ModuleCallId,
        argument: String,
        value_span: super::SourceSpan,
        source_file: &'a std::path::Path,
        preprocessed_file: &'a super::PreprocessedFile,
        structural: StructuralSinkMode,
    ) -> Self {
        let path = AttributePath::root(argument.clone());
        Self {
            sink: Some(ExpressionSink {
                owner: BindingUseOwner::ModuleArgument {
                    call,
                    argument,
                    value_span,
                },
                root_path: path.clone(),
                path,
                source_file,
                preprocessed_file,
                structural,
            }),
            source: Some(IntegerOperandContext {
                source_file,
                preprocessed_file,
            }),
            is_integer_operand: false,
            binding_uses: BindingUseRecording::Ordinary,
        }
    }

    pub(super) const fn with_source(
        source_file: &'a std::path::Path,
        preprocessed_file: &'a super::PreprocessedFile,
    ) -> Self {
        Self {
            sink: None,
            source: Some(IntegerOperandContext {
                source_file,
                preprocessed_file,
            }),
            is_integer_operand: false,
            binding_uses: BindingUseRecording::Ordinary,
        }
    }

    pub(super) fn for_integer_operand(&self) -> Self {
        let source = self.source.or_else(|| {
            self.sink.as_ref().map(|sink| IntegerOperandContext {
                source_file: sink.source_file,
                preprocessed_file: sink.preprocessed_file,
            })
        });
        Self {
            sink: None,
            source,
            is_integer_operand: true,
            binding_uses: self.binding_uses.clone(),
        }
    }

    pub(super) const fn integer_operand_context(&self) -> Option<IntegerOperandContext<'a>> {
        if self.is_integer_operand {
            self.source
        } else {
            None
        }
    }

    fn authored_segment(
        &self,
        name: String,
        pair: &pest::iterators::Pair<'_, Rule>,
        kind: super::ProtectedPathKind,
    ) -> AttributePathSegment {
        let file = self
            .source
            .map(|source| source.preprocessed_file)
            .or_else(|| self.sink.as_ref().map(|sink| sink.preprocessed_file));
        let key = match file {
            Some(file) => super::AttributeKey::provenance(name, pair, file),
            None => super::AttributeKey::literal(name),
        };
        key.into_provenance_segment(kind)
    }
    pub(super) fn at_named_child(
        &self,
        name: String,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> Self {
        match self.sink.as_ref() {
            Some(sink) if sink.root_path.root_name() == "<resource>" => {
                let segment =
                    self.authored_segment(name, pair, super::ProtectedPathKind::Attribute);
                let path = AttributePath::root_segment(segment);
                let mut mode = self.clone();
                if let Some(sink) = &mut mode.sink {
                    sink.root_path = path.clone();
                    sink.path = path;
                }
                mode
            }
            Some(_) => self.at_struct_field(name, pair),
            None => self.clone(),
        }
    }
    pub(super) fn at_list_index(&self, index: usize) -> Self {
        self.with_segment(AttributePathSegment::ListIndex(index))
    }
    pub(super) fn at_key(&self, key: String, pair: &pest::iterators::Pair<'_, Rule>) -> Self {
        self.with_segment(self.authored_segment(key, pair, super::ProtectedPathKind::Key))
    }
    pub(super) fn at_struct_field(
        &self,
        name: String,
        pair: &pest::iterators::Pair<'_, Rule>,
    ) -> Self {
        self.with_segment(self.authored_segment(name, pair, super::ProtectedPathKind::StructField))
    }

    fn with_segment(&self, segment: AttributePathSegment) -> Self {
        let Some(sink) = &self.sink else {
            return self.clone();
        };
        Self {
            sink: Some(ExpressionSink {
                path: sink.path.with_segment(segment),
                // A structural handle is directly transportable only when it
                // is the complete module argument. Once parsing descends into
                // a list/map/struct leaf there is no runtime Value placeholder
                // to manufacture, so reserve the owning argument instead.
                structural: StructuralSinkMode::Pending,
                ..sink.clone()
            }),
            source: self.source,
            is_integer_operand: self.is_integer_operand,
            binding_uses: self.binding_uses.clone(),
        }
    }

    pub(super) fn pending_slot(&self) -> Option<PendingValueSlot> {
        self.sink.as_ref().map(|sink| PendingValueSlot {
            owner: sink.owner.clone(),
            path: sink.root_path.clone(),
        })
    }

    pub(super) fn record_bare_binding(
        &self,
        ctx: &ParseContext<'_>,
        name: &str,
        token: &pest::iterators::Pair<'_, Rule>,
    ) -> Option<PendingValueSlot> {
        let sink = self.sink.as_ref()?;
        self.record_bare_binding_at(
            ctx,
            name,
            token,
            super::DeclarationLocation::from_pair(token, sink.preprocessed_file, sink.source_file),
        )
    }

    pub(super) fn record_bare_binding_at(
        &self,
        ctx: &ParseContext<'_>,
        name: &str,
        token: &pest::iterators::Pair<'_, Rule>,
        location: super::DeclarationLocation,
    ) -> Option<PendingValueSlot> {
        let sink = self.sink.as_ref()?;
        let (binding, source) = match ctx.lookup_binding(name) {
            ParseBindingRef::Value {
                value: EvalValue::DeferredForValue { .. },
                ..
            } => return None,
            ParseBindingRef::Value {
                declaration,
                declared_type,
                ..
            } => (
                BareBindingKind::Value { declaration },
                BareBindingSource::Value {
                    value: ctx.shared_binding_value(name)?,
                    declared_type: declared_type.cloned(),
                },
            ),
            ParseBindingRef::Structural(handle) => {
                let resource_type = match handle.kind() {
                    UnexpandedStructuralHandleKind::Resource(resource_type) => {
                        Some(resource_type.clone())
                    }
                    UnexpandedStructuralHandleKind::For(_)
                    | UnexpandedStructuralHandleKind::If
                    | UnexpandedStructuralHandleKind::Use
                    | UnexpandedStructuralHandleKind::Module
                    | UnexpandedStructuralHandleKind::Wait
                    | UnexpandedStructuralHandleKind::UpstreamState
                    | UnexpandedStructuralHandleKind::Provider
                    | UnexpandedStructuralHandleKind::ModuleParameter
                    | UnexpandedStructuralHandleKind::FunctionParameter => None,
                };
                (
                    BareBindingKind::Structural {
                        kind: handle.kind().clone(),
                        resource_type,
                    },
                    BareBindingSource::Structural(handle.clone()),
                )
            }
            ParseBindingRef::Unbound => return None,
        };
        let type_source = match &self.binding_uses {
            BindingUseRecording::Ordinary => super::BindingTypeSource::Binding,
            BindingUseRecording::ConversionOperand(source) => source.clone(),
        };
        let authored = BareBindingUse {
            type_source,
            expression_instance: super::retained::ExpressionInstance::Root,
            location,
            source_file: SourceFileId::new(sink.source_file.to_path_buf()),
            scope: ctx
                .binding_scope(name)
                .expect("a recorded binding use has a declaration scope")
                .clone(),
            owner: sink.owner.clone(),
            path: sink.path.clone(),
            name: name.to_string(),
            span: SourceSpan::from_pest(token, sink.preprocessed_file),
            binding,
        };
        let pending_slot = (matches!(&source, BareBindingSource::Structural(_))
            && sink.structural == StructuralSinkMode::Pending)
            .then(|| PendingValueSlot {
                owner: sink.owner.clone(),
                path: sink.root_path.clone(),
            });
        ctx.parsed_binding_uses
            .borrow_mut()
            .record(authored, source, pending_slot.clone());
        pending_slot
    }
}

/// Helper to get the next element from a pest iterator, returning a ParseError on failure
pub(crate) fn next_pair<'a>(
    iter: &mut pest::iterators::Pairs<'a, Rule>,
    expected: &str,
    context: &str,
) -> Result<pest::iterators::Pair<'a, Rule>, ParseError> {
    iter.next().ok_or_else(|| {
        ParseError::Leaf(ParseErrorLeaf::InternalError {
            expected: expected.to_string(),
            context: context.to_string(),
        })
    })
}

/// Extract a key string from an identifier, declared name, or quoted string pair.
/// For names, returns the raw text. For strings, extracts the content
/// without quotes (supports both single-quoted and double-quoted strings).
/// This legacy value-model projection accepts only literal keys. Authored
/// configuration keys and diagnostic consumers retain `AttributeKey` instead.
pub(crate) fn extract_key_string(
    pair: pest::iterators::Pair<'_, Rule>,
) -> Result<String, ParseError> {
    match pair.as_rule() {
        Rule::identifier | Rule::declared_name => Ok(pair.as_str().to_string()),
        Rule::string => super::expressions::validate_expr::parse_literal_string_pair(pair)
            .map(|literal| literal.as_str().to_owned())
            .map_err(|_| {
                ParseError::Leaf(ParseErrorLeaf::InternalError {
                    expected: "literal string".to_string(),
                    context: "interpolation not supported in map keys".to_string(),
                })
            }),
        _ => Err(ParseError::Leaf(ParseErrorLeaf::InternalError {
            expected: "identifier or literal string".to_string(),
            context: "map/attribute key".to_string(),
        })),
    }
}

/// Helper to get the first inner pair from a pest pair
pub(crate) fn first_inner<'a>(
    pair: pest::iterators::Pair<'a, Rule>,
    expected: &str,
    context: &str,
) -> Result<pest::iterators::Pair<'a, Rule>, ParseError> {
    pair.into_inner().next().ok_or_else(|| {
        ParseError::Leaf(ParseErrorLeaf::InternalError {
            expected: expected.to_string(),
            context: context.to_string(),
        })
    })
}

#[cfg(test)]
mod sharing_tests {
    use super::*;

    #[test]
    fn lexical_children_share_inherited_resources_without_cloning_judged_slots() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let source = Arc::new(crate::parser::preprocess_file("").unwrap());
        let mut context = ParseContext::new(&config, std::path::Path::new("scope.crn"), source);
        for index in 0..1000 {
            context.set_resource_binding(
                format!("r{index}"),
                Resource::new(
                    "mock.test.resource",
                    crate::resource::ResourceIdentity::new(format!("r{index}")),
                ),
            );
        }
        let table = Arc::as_ptr(&context.resource_bindings);
        for _ in 0..1000 {
            let child = context.child_scope();
            assert!(Arc::ptr_eq(
                &context.resource_bindings,
                &child.resource_bindings
            ));
            assert_eq!(child.resource_bindings.len(), 1000);
        }
        context.set_resource_binding(
            "next".into(),
            Resource::new(
                "mock.test.resource",
                crate::resource::ResourceIdentity::new("next"),
            ),
        );
        assert_eq!(
            Arc::as_ptr(&context.resource_bindings),
            table,
            "discarded child scopes must not force a copy on the next root insertion"
        );
        let mut child = context.child_scope();
        child.set_resource_binding(
            "local".into(),
            Resource::new(
                "mock.test.resource",
                crate::resource::ResourceIdentity::new("local"),
            ),
        );
        assert!(child.resource_bindings.contains_key("local"));
        assert!(!context.resource_bindings.contains_key("local"));
    }
}
