//! Module-call expansion, argument substitution, and intra-module
//! reference rewriting.

use crate::parser::ParseErrorLeaf;
use crate::resource::SameContent;
use crate::resource::ValueKind;
use crate::validation::secret_uses::SecretUses;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;

use crate::binding_index::BindingIndex;
use crate::eval_value::{BareStructuralHandle, UnexpandedStructuralHandleKind};
use crate::identifier::SimHash;
use crate::parser::{
    ArgumentOrigin, BareBindingSource, DeferredForBody, DeferredIfBody, DeferredIfCondition,
    DeferredStructuralIf, ModuleArgument, ModuleCall, ParseError, ParsedBindingUses,
    ParsedDeferredForExpression, ParsedDeferredForIterableState, ParsedFile, RelativeBindingName,
    WaitBinding,
};
use crate::resource::{
    AbsoluteBindingAddress, AccessMissPolicy, AuthoredDataSource as DataSource,
    AuthoredDeferredValue as DeferredValue, AuthoredResource as Resource, AuthoredValue as Value,
    BindingAddress, ConcreteValue, LegacyLoopAddress, LoopSlot, ModuleInstanceScope, ModuleSource,
    ParserPlaceholder, PathSegment, PlaceholderKind, ResolvedResourceId, ResourceId,
    ResourceIdentity, ResourceIdentityState, StructuralOperandRef, ValuePathSegmentResult,
    apply_value_path_segment,
};

use super::error::ModuleError;
use super::resolver::{
    ModuleCallConstraintReport, ModuleResolver, ResolvedModuleConstraintOrigin,
    ResolvedModuleConstraintOutcome, ResolvedModuleConstraintStatus, TypeResolutionPolicy,
};
use super::validation::{
    ConstraintEvaluation, EvaluatedModuleConstraint, ModuleConstraintKind, ModuleConstraints,
    collect_constraint_declarations, evaluate_module_constraints,
};

type ModuleResolvedValue = crate::resource::Value<ParserPlaceholder, AbsoluteBindingAddress>;
type ModuleResolvedResource =
    crate::resource::Resource<ModuleSource, ParserPlaceholder, AbsoluteBindingAddress>;
type ModuleResolvedDataSource =
    crate::resource::DataSource<ModuleSource, ParserPlaceholder, AbsoluteBindingAddress>;
type ModuleResolvedLiveComposition =
    crate::resource::LiveComposition<ParserPlaceholder, AbsoluteBindingAddress>;

fn intra_module_binding_names(module: &ParsedFile) -> HashSet<RelativeBindingName> {
    module
        .resources
        .iter()
        .filter_map(|resource| resource.binding.clone())
        .chain(
            module
                .data_sources
                .iter()
                .filter_map(|data_source| data_source.binding.clone()),
        )
        .chain(module.wait_bindings.iter().map(|wait| wait.binding.clone()))
        .chain(
            module
                .parser_binding_metadata
                .structural_handles()
                .iter()
                .filter(|(_, handle)| handle.is_for_binding())
                .map(|(binding, _)| binding.clone()),
        )
        .chain(
            module
                .module_calls
                .iter()
                .filter_map(|call| call.binding_name.clone()),
        )
        // Nested compositions may already carry a multi-segment binding
        // (`middle.inner`). The outer expansion owns the final scope lift.
        .chain(
            module
                .compositions
                .iter()
                .filter_map(|composition| composition.binding.clone()),
        )
        .chain(
            module
                .parsed_deferred_for_expressions()
                .iter()
                .filter_map(|deferred| match deferred.target() {
                    crate::parser::DeferredForTarget::Bound(bound) => {
                        Some(bound.binding_address().clone())
                    }
                    crate::parser::DeferredForTarget::Unbound { template: _ } => None,
                }),
        )
        .chain(
            module
                .parsed_deferred_for_expressions()
                .iter()
                .filter_map(|deferred| match &deferred.body {
                    DeferredForBody::Resource(resource) => resource.binding_address().cloned(),
                    DeferredForBody::Read(data_source) => data_source.binding.clone(),
                    DeferredForBody::ModuleCall(call) => call.binding_name.clone(),
                }),
        )
        .chain(
            module
                .deferred_module_ifs
                .iter()
                .flat_map(DeferredStructuralIf::branches)
                .filter_map(DeferredIfBody::binding_address)
                .cloned(),
        )
        .collect()
}
struct ModuleExpansionSource<'a> {
    module: Option<&'a ParsedFile>,
    source: Option<&'a str>,
    directory: Option<&'a crate::paths::ResolvedPath>,
    scope: Option<&'a ModuleInstanceScope>,
    parent_call_path: Option<&'a crate::resource::ExpandedCompositionCallPath>,
    caller_judgements:
        &'a HashMap<crate::parser::DeclarationLocation, crate::parser::retained::JudgedExpr>,
    caller_secret_uses: Arc<SecretUses<AbsoluteBindingAddress>>,
}

impl<'a> ModuleExpansionSource<'a> {
    fn imported(
        caller_judgements: &'a HashMap<
            crate::parser::DeclarationLocation,
            crate::parser::retained::JudgedExpr,
        >,
        caller_secret_uses: &SecretUses<AbsoluteBindingAddress>,
    ) -> Self {
        Self {
            module: None,
            source: None,
            directory: None,
            scope: None,
            parent_call_path: None,
            caller_judgements,
            caller_secret_uses: Arc::new(caller_secret_uses.clone()),
        }
    }
}

type CallerJudgements =
    HashMap<crate::parser::DeclarationLocation, crate::parser::retained::JudgedExpr>;

enum ExpansionBindings<'a> {
    Borrowed(&'a BindingIndex<'a>),
    Shared(Arc<BindingIndex<'a>>),
}
impl<'a> ExpansionBindings<'a> {
    fn get(&self) -> &BindingIndex<'a> {
        match self {
            Self::Borrowed(index) => index,
            Self::Shared(index) => index,
        }
    }
}

enum ExpansionJudgements<'a> {
    Borrowed(&'a CallerJudgements),
    Shared(Arc<CallerJudgements>),
}
impl ExpansionJudgements<'_> {
    fn get(&self) -> &CallerJudgements {
        match self {
            Self::Borrowed(judgements) => judgements,
            Self::Shared(judgements) => judgements,
        }
    }
}

/// All addresses borrowed by a frame refer to the resolver's template cache,
/// never to another frame on the Vec. The instance state itself is owned.
struct ExpansionInput<'a> {
    authored_call: ModuleCall,
    call: crate::parser::ModuleCall<ParserPlaceholder, AbsoluteBindingAddress>,
    instance_prefix: String,
    module: &'a ParsedFile,
    source: Option<String>,
    directory: Option<crate::paths::ResolvedPath>,
    scope: ModuleInstanceScope,
    parent_call_path: Option<crate::resource::ExpandedCompositionCallPath>,
    caller_judgements: ExpansionJudgements<'a>,
    caller_secret_uses: Arc<SecretUses<AbsoluteBindingAddress>>,
    binding_index: Option<ExpansionBindings<'a>>,
}

struct PreparedExpansion<'a> {
    resolved_arguments: HashMap<String, ResolvedArgument>,
    argument_values: HashMap<String, ModuleResolvedValue>,
    pending_constraints: Vec<crate::resource::PendingModuleConstraint<ParserPlaceholder>>,
    module_source: Option<String>,
    module_directory: Option<crate::paths::ResolvedPath>,
    expanded_call: crate::resource::ExpandedCompositionCall,
    expanded_call_path: crate::resource::ExpandedCompositionCallPath,
    intra_module_bindings: HashSet<RelativeBindingName>,
    argument_placeholders: HashMap<String, ResolvedArgument<RelativeBindingName>>,
    condition_selections: crate::parser::retained::ConditionRecorder,
    selected_module_ifs: SelectedDeferredIfs,
    argument_loops: BTreeMap<usize, PreparedModuleForIterable>,
    instance: crate::parser::RootBindingResolvedParsedFile,
    instance_judgements: Arc<CallerJudgements>,
    nested_binding_index: Arc<BindingIndex<'a>>,
}

struct PreparedModuleForIterable {
    iterable: crate::resource::Substituted<ModuleResolvedValue>,
    members:
        Option<Vec<crate::resource::AdmittedForMember<ParserPlaceholder, AbsoluteBindingAddress>>>,
}

struct ExpansionFrame<'a> {
    input: ExpansionInput<'a>,
    prepared: PreparedExpansion<'a>,
    next_child: usize,
    contributions: Vec<crate::parser::RootBindingResolvedParsedFile>,
    #[cfg(feature = "test-utils")]
    _recording_module: crate::identity_recording::ContextGuard,
}

impl<P: TypeResolutionPolicy> ModuleResolver<'_, P> {
    /// Expand a module call into resources.
    ///
    /// Every module call creates a [`crate::resource::LiveComposition`]. Bound calls expose module
    /// outputs through it; all calls retain their typed argument boundary for
    /// one post-expansion validation pass. Virtual resources are skipped by
    /// the differ.
    ///
    /// Returns the contribution as a concrete `ParsedFile` — module
    /// expansion is a parser-phase operation (it reads parser-phase
    /// module data from `imported_modules`), so the honest return type
    /// is `ParsedFile`, not a phantom `File<E>`.
    ///
    /// carina#3126 root fix: the caller folds this in via the *one*
    /// shared [`merge_parsed_file`](crate::config_loader) — there is no
    /// second hand-maintained field list that can silently diverge
    /// from `File<E>` (the carina#3061 / carina#3126 bug class: a
    /// module-internal `wait` / `for` dropped because the expansion
    /// path forgot a field). The contribution is built below with an
    /// **exhaustive struct literal**, so a new `File<E>` field cannot
    /// compile until it is classified as "populated from the module
    /// (instance-prefixed)" or "consumed during expansion, not
    /// propagated". The generic-`File<E>` caller
    /// (`resolve_modules_with_config<E>`) routes the contribution
    /// through [`relabel_export_phase`](crate::config_loader) before
    /// the merge so it stays phase-agnostic (today every caller is
    /// `E = ParsedExportParam`, making that a same-phase no-op;
    /// module loading rejects `export_params` before expansion, so the
    /// empty contribution and its relabel are enforced by the module
    /// boundary). Nested calls use the same merger when their heap frames
    /// finish, preserving child-before-parent order.
    pub(super) fn expand_module_call_checked(
        &self,
        authored_call: &ModuleCall,
        call: &crate::parser::ModuleCall<ParserPlaceholder, AbsoluteBindingAddress>,
        instance_prefix: &str,
        ref_check: &super::resolver::RefCheckWitness,
        binding_index: Option<&BindingIndex<'_>>,
        resolved_bindings: Option<&crate::binding_index::ResolvedBindings<ParserPlaceholder>>,
    ) -> Result<crate::parser::RootBindingResolvedParsedFile, ModuleError> {
        let expanded = self
            .expand_module_call_inner(
                authored_call,
                call,
                instance_prefix,
                binding_index,
                resolved_bindings,
                ModuleExpansionSource::imported(&ref_check.judgements, &ref_check.secret_uses),
            )
            .map_err(|error| error.with_failing_call(call.id().clone()))?;
        if let Some(error) =
            ModuleError::from_errors(super::resolver::deferred_for_body_errors(&expanded))
        {
            return Err(error.with_failing_call(call.id().clone()));
        }
        Ok(expanded)
    }

    pub(super) fn expand_module_call_checked_collecting(
        &self,
        authored_call: &ModuleCall,
        call: &crate::parser::ModuleCall<ParserPlaceholder, AbsoluteBindingAddress>,
        instance_prefix: &str,
        ref_check: &super::resolver::RefCheckWitness,
        binding_index: Option<&BindingIndex<'_>>,
        resolved_bindings: Option<&crate::binding_index::ResolvedBindings<ParserPlaceholder>>,
    ) -> Result<crate::parser::RootBindingResolvedParsedFile, Vec<ModuleError>> {
        let expanded = self
            .expand_module_call_inner(
                authored_call,
                call,
                instance_prefix,
                binding_index,
                resolved_bindings,
                ModuleExpansionSource::imported(&ref_check.judgements, &ref_check.secret_uses),
            )
            .map_err(|error| vec![error.with_failing_call(call.id().clone())])?;
        let errors = super::resolver::deferred_for_body_errors(&expanded)
            .into_iter()
            .map(|error| error.with_failing_call(call.id().clone()))
            .collect::<Vec<_>>();
        if errors.is_empty() {
            Ok(expanded)
        } else {
            Err(errors)
        }
    }

    fn expand_module_call_inner<'a>(
        &'a self,
        authored_call: &ModuleCall,
        call: &crate::parser::ModuleCall<ParserPlaceholder, AbsoluteBindingAddress>,
        instance_prefix: &str,
        binding_index: Option<&'a BindingIndex<'a>>,
        resolved_bindings: Option<&crate::binding_index::ResolvedBindings<ParserPlaceholder>>,
        expansion_source: ModuleExpansionSource<'a>,
    ) -> Result<crate::parser::RootBindingResolvedParsedFile, ModuleError> {
        let module = match expansion_source.module {
            Some(module) => module,
            None => self
                .imported_modules
                .get(&call.module_name)
                .ok_or_else(|| ModuleError::UnknownModule(call.module_name.clone()))?,
        };
        let scope = expansion_source.scope.cloned().unwrap_or_else(|| {
            ModuleInstanceScope::for_call(
                &call.module_name,
                call.binding_name
                    .as_ref()
                    .map(AbsoluteBindingAddress::as_str),
                instance_prefix,
            )
        });
        let input = ExpansionInput {
            authored_call: authored_call.clone(),
            call: call.clone(),
            instance_prefix: instance_prefix.to_string(),
            module,
            source: expansion_source.source.map(str::to_string),
            directory: expansion_source.directory.cloned(),
            scope,
            parent_call_path: expansion_source.parent_call_path.cloned(),
            caller_judgements: ExpansionJudgements::Borrowed(expansion_source.caller_judgements),
            caller_secret_uses: expansion_source.caller_secret_uses,
            binding_index: binding_index.map(ExpansionBindings::Borrowed),
        };
        #[cfg(feature = "test-utils")]
        let _recording_module = crate::identity_recording::enter_module(input.call.id());
        let prepared = self.prepare_module_expansion(&input, resolved_bindings)?;
        let mut frames = vec![ExpansionFrame {
            input,
            prepared,
            next_child: 0,
            contributions: Vec::new(),
            #[cfg(feature = "test-utils")]
            _recording_module,
        }];
        let mut failing_calls = Vec::new();
        let result: Result<crate::parser::RootBindingResolvedParsedFile, ModuleError> = (|| {
            loop {
                let frame = frames.last_mut().expect("active module expansion");
                let child_count = frame.input.module.module_calls.len()
                    + frame
                        .prepared
                        .selected_module_ifs
                        .contribution
                        .module_calls
                        .len();
                if frame.next_child < child_count {
                    let input = self.nested_expansion_input(
                        &frame.input,
                        &frame.prepared,
                        frame.next_child,
                    )?;
                    frame.next_child += 1;
                    failing_calls.push(input.authored_call.id().clone());
                    #[cfg(feature = "test-utils")]
                    let _recording_module =
                        crate::identity_recording::enter_module(input.call.id());
                    let prepared = self.prepare_module_expansion(&input, resolved_bindings)?;
                    frames.push(ExpansionFrame {
                        input,
                        prepared,
                        next_child: 0,
                        contributions: Vec::new(),
                        #[cfg(feature = "test-utils")]
                        _recording_module,
                    });
                    continue;
                }
                let frame = frames.pop().expect("completed module expansion");
                let expanded = self.finish_module_expansion(
                    &frame.input,
                    frame.prepared,
                    frame.contributions,
                )?;
                if let Some(parent) = frames.last_mut() {
                    failing_calls.pop();
                    parent.contributions.push(expanded);
                } else {
                    return Ok(expanded);
                }
            }
        })(
        );
        result.map_err(|mut error| {
            for call in failing_calls.into_iter().rev() {
                error = error.with_failing_call(call);
            }
            error
        })
    }

    fn expansion_access_error(
        &self,
        call: &crate::parser::ModuleCall<ParserPlaceholder, AbsoluteBindingAddress>,
        call_source_path: &str,
        error: ArgumentSubstitutionError,
    ) -> ModuleError {
        let (
            location,
            ArgumentSubstitutionDetails {
                source_file,
                line,
                message,
                parse_error,
            },
        ) = error
            .into_diagnostic(call.id().module_name_location())
            .into_parts();
        if let Some(error) = parse_error {
            return ModuleError::Parse(*error);
        }
        ModuleError::ArgumentValueAccess {
            module: call.module_name.clone(),
            source_path: source_file
                .map(|path| {
                    crate::utils::normalize_source_path(&path)
                        .display()
                        .to_string()
                })
                .or_else(|| {
                    self.module_paths.get(&call.module_name).map(|path| {
                        crate::utils::normalize_source_path(std::path::Path::new(path))
                            .display()
                            .to_string()
                    })
                })
                .unwrap_or_else(|| call_source_path.to_string()),
            line,
            diagnostic: Box::new(crate::parser::Located::new(location, message)),
        }
    }

    fn prepare_module_expansion<'a>(
        &'a self,
        input: &ExpansionInput<'a>,
        resolved_bindings: Option<&crate::binding_index::ResolvedBindings<ParserPlaceholder>>,
    ) -> Result<PreparedExpansion<'a>, ModuleError> {
        let authored_call = &input.authored_call;
        let call = &input.call;
        let module = input.module;
        let instance_prefix = input.instance_prefix.as_str();
        let binding_index = input.binding_index.as_ref().map(ExpansionBindings::get);
        let module_instance_scope = input.scope.clone();
        let expansion_source = ModuleExpansionSource {
            module: Some(module),
            source: input.source.as_deref(),
            directory: input.directory.as_ref(),
            scope: Some(&input.scope),
            parent_call_path: input.parent_call_path.as_ref(),
            caller_judgements: input.caller_judgements.get(),
            caller_secret_uses: Arc::clone(&input.caller_secret_uses),
        };
        let call_source_file = call.source_file();
        let call_source_path = crate::utils::normalize_source_path(call_source_file)
            .display()
            .to_string();
        let contextualize_access_error =
            |error| self.expansion_access_error(call, &call_source_path, error);

        // Validate required arguments
        for arg in &module.arguments {
            if arg.default.is_none() && !call.contains_argument(&arg.name) {
                return Err(ModuleError::MissingArgument {
                    module: call.module_name.clone(),
                    argument: arg.name.clone(),
                });
            }
        }

        // Validate no unknown arguments
        let declared_arg_names: HashSet<&str> =
            module.arguments.iter().map(|a| a.name.as_str()).collect();
        for (arg_name, _) in call.arguments() {
            if !declared_arg_names.contains(arg_name) {
                return Err(ModuleError::UnknownArgument {
                    module: call.module_name.clone(),
                    argument: arg_name.to_string(),
                });
            }
        }

        // Build argument value map.
        //
        // Defaults may interpolate other arguments (#2393), e.g.
        // `subject_patterns: list(String) = ["repo:${github_repo}:*"]`.
        // The parser registers each argument as a typed module-argument
        // placeholder, so defaults retain lexical references without
        // confusing value parameters with structural resource addresses.
        //
        // **Initial pass** seeds each entry with either the caller-
        // supplied value or the raw default. **Fix-point loop** then
        // re-substitutes every entry against the current map until an
        // iteration produces no change — this lets a forward-ref
        // default like `prefix: String = later` (where `later` is
        // declared after `prefix`) resolve to `later`'s value once
        // `later` itself is resolved. A hard iteration cap (one round
        // per argument plus one) bounds genuinely cyclic shapes
        // (`a = b`, `b = a`); leftover unresolved refs surface to the
        // post-merge scope check as undefined identifiers. #2817.
        let module_source = expansion_source
            .source
            .map(str::to_string)
            .or_else(|| self.module_paths.get(&call.module_name).cloned());
        let authored_argument_references = authored_call
            .arguments()
            .filter_map(|(name, argument)| {
                authored_argument_reference_path(argument)
                    .map(|reference| (name.to_string(), reference))
            })
            .collect::<HashMap<_, _>>();
        let mut resolved_arguments: HashMap<String, ResolvedArgument> = HashMap::new();
        let call_line = call.source_span().start_line();
        for arg in &module.arguments {
            let forwarded_from_enclosing_parameter = authored_call
                .authored_argument(&arg.name)
                .is_some_and(|authored| {
                    crate::parser::contains_module_argument_matching(
                        authored.argument().walker_value(),
                        &mut |_| true,
                    )
                });
            let argument = match call.authored_argument(&arg.name) {
                Some(authored) => ResolvedArgument {
                    argument: authored.argument().clone(),
                    origin: ArgumentOrigin::Authored {
                        key_span: authored.key_span(),
                        value_span: authored.value_span(),
                    },
                    caller_reference: authored_argument_references.get(&arg.name).cloned(),
                    forwarded_from_enclosing_parameter,
                },
                None => ResolvedArgument {
                    argument: ModuleArgument::new(
                        arg.default
                            .clone()
                            .expect("required arguments were checked above")
                            .resolve_module(&module_instance_scope),
                    )
                    .combine_origin(
                        crate::resource::ArgumentValueOrigin::defaulted(
                            arg.name.clone(),
                            module_source
                                .clone()
                                .unwrap_or_else(|| call.module_name.clone()),
                            crate::resource::DiagnosticSourceSpan::from_declaration(
                                call.id().declaration_location().clone(),
                            ),
                            &arg.static_type,
                        ),
                    ),
                    origin: ArgumentOrigin::Defaulted,
                    caller_reference: None,
                    forwarded_from_enclosing_parameter: false,
                },
            };
            resolved_arguments.insert(arg.name.clone(), argument);
        }
        let caller_supplied_arguments: HashSet<&str> =
            call.arguments().map(|(name, _)| name).collect();
        let max_iterations = module.arguments.len() + 1;
        for _ in 0..max_iterations {
            let mut changed = false;
            // Snapshot the current map so each entry resolves against
            // the same generation — without this, the order in which
            // we iterate `module.arguments` would silently re-introduce
            // declaration-order coupling.
            let snapshot = resolved_arguments.clone();
            let substitutions = ArgumentSubstitutions {
                arguments: &snapshot,
                default_line: call_line,
                caller_source_file: call_source_file,
                binding_index,
                config: self.session,
            };
            for arg in &module.arguments {
                // Call-site expressions are evaluated in the caller's scope,
                // not against the callee's parameter namespace. In particular,
                // `peer = peer.identifier` must never substitute the argument
                // into itself on each fixed-point round.
                if caller_supplied_arguments.contains(arg.name.as_str()) {
                    continue;
                }
                let current = resolved_arguments.get(&arg.name).expect("seeded above");
                if current.handle().is_some() {
                    continue;
                }
                let next = substitute_argument_value(
                    current.walker_value(),
                    substitutions,
                    ArgumentSubstitutionPosition::Value,
                )
                .map_err(contextualize_access_error)?;
                let next = next.map(|mut value| {
                    value.canonicalize_in_place();
                    value
                });
                // A pending parameter's traversal value is its placeholder,
                // not an independently authored access projection. Keeping it
                // as `access_base = Some(..)` would prevent `from_parts` from
                // reclassifying an unresolved default as pending for the next
                // fixed-point round.
                let next_access = if current.pending_parameter().is_some() {
                    None
                } else {
                    current
                        .access_base()
                        .map(|access_base| {
                            let access_base = substitute_argument_value(
                                access_base,
                                substitutions,
                                ArgumentSubstitutionPosition::AccessBase,
                            )?;
                            Ok::<_, ArgumentSubstitutionError>(access_base.map(|mut value| {
                                value.canonicalize_in_place();
                                value
                            }))
                        })
                        .transpose()
                        .map_err(contextualize_access_error)?
                };
                let next = ModuleArgument::from_substituted(next, next_access)
                    .map_err(ArgumentSubstitutionError::from)
                    .map_err(contextualize_access_error)?
                    .combine_origin(current.argument.value_origin.clone());
                let caller_reference = current.caller_reference.clone().or_else(|| {
                    module_parameter_postfix(current.walker_value(), &snapshot).and_then(
                        |(source, postfix)| {
                            snapshot.get(&source).and_then(|source_argument| {
                                source_argument
                                    .caller_reference
                                    .clone()
                                    .map(|reference| append_reference_path(reference, &postfix))
                            })
                        },
                    )
                });
                let forwarded_from_enclosing_parameter = current.forwarded_from_enclosing_parameter
                    || crate::parser::contains_module_argument_matching(
                        current.walker_value(),
                        &mut |name| {
                            snapshot
                                .get(name)
                                .is_some_and(|argument| argument.forwarded_from_enclosing_parameter)
                        },
                    );
                if !next.same_content(&current.argument)
                    || caller_reference != current.caller_reference
                    || forwarded_from_enclosing_parameter
                        != current.forwarded_from_enclosing_parameter
                {
                    resolved_arguments.insert(
                        arg.name.clone(),
                        ResolvedArgument {
                            argument: next,
                            origin: current.origin,
                            caller_reference,
                            forwarded_from_enclosing_parameter,
                        },
                    );
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let argument_substitutions = ArgumentSubstitutions {
            arguments: &resolved_arguments,
            default_line: call_line,
            caller_source_file: call_source_file,
            binding_index,
            config: self.session,
        };
        let argument_values: HashMap<String, ModuleResolvedValue> = resolved_arguments
            .iter()
            .map(|(name, argument)| {
                let value = argument.walker_value();
                (name.clone(), value.clone())
            })
            .collect();

        let module_report = module.expression_report();
        let argument_judgements: HashMap<_, _> = module
            .arguments
            .iter()
            .map(|argument| {
                let evidence =
                    if let Some(location) = call.id().argument_value_location(&argument.name) {
                        expansion_source
                            .caller_judgements
                            .get(location)
                            .ok_or_else(|| {
                                crate::parser::retained::MissingEvidence::new(format!(
                                    "call argument {}",
                                    argument.name
                                ))
                            })
                    } else if let Some(location) = module
                        .parser_binding_metadata
                        .syntax()
                        .declarations()
                        .iter()
                        .find(|declaration| {
                            declaration.detail().kind()
                                == crate::config_loader::DeclarationKind::Argument
                                && declaration.detail().name() == argument.name
                        })
                        .and_then(|declaration| declaration.detail().value_location())
                    {
                        module_report.expression(location)
                    } else {
                        module_report.parameter(&argument.name)
                    };
                evidence
                    .cloned()
                    .map(|judged| (argument.name.clone(), judged))
            })
            .collect::<Result<_, _>>()
            .map_err(|error: crate::parser::retained::MissingEvidence| {
                ModuleError::Parse(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                    line: call_line,
                    message: error.to_string(),
                }))
            })?;

        // Type-check argument values against declared types
        for arg in &module.arguments {
            let argument = resolved_arguments.get(&arg.name).unwrap();
            let line = match argument.origin {
                ArgumentOrigin::Authored {
                    key_span: _,
                    value_span,
                } => value_span.start_line(),
                ArgumentOrigin::Defaulted => call_line,
            };
            let static_type = P::resolve_static_type(&arg.static_type, self.config());
            let Some(type_expr) = static_type.known() else {
                continue;
            };
            let Some(resolved_parameter) =
                crate::validation::resolve_parameter_type_for_check(type_expr, self.config())
                    .map_err(|error| {
                        ModuleError::Parse(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                            line,
                            message: error.to_string(),
                        }))
                    })?
            else {
                continue;
            };
            match argument.value_ref() {
                StructuralOperandRef::Handle {
                    handle,
                    access_base: _,
                } => {
                    if let Err(error) =
                        crate::validation::check_handle_sink(handle, &resolved_parameter)
                    {
                        return Err(ModuleError::BareStructuralHandleArgument {
                            module: call.module_name.clone(),
                            argument: arg.name.clone(),
                            source_path: call_source_path.clone(),
                            line,
                            message: error.to_string(),
                        });
                    }
                    continue;
                }
                StructuralOperandRef::Parameter {
                    name: _,
                    access_base: _,
                } => continue,
                StructuralOperandRef::Value(_) => {}
            }
            let value = argument
                .value()
                .expect("value-shaped module argument was matched above");
            if let crate::validation::ResolvedParameterType::Handle(expected) = &resolved_parameter
            {
                match crate::validation::check_value_for_handle_sink(
                    value,
                    expected,
                    argument.caller_reference.as_ref().and_then(|reference| {
                        binding_index.map(|bindings| {
                            crate::validation::check_reference_for_handle_sink(
                                bindings,
                                reference.into(),
                                expected,
                            )
                        })
                    }),
                    || crate::validation::typecheck::value_kind_name(value).to_string(),
                ) {
                    Ok(_) => continue,
                    Err(error) => {
                        return Err(ModuleError::BareStructuralHandleArgument {
                            module: call.module_name.clone(),
                            argument: arg.name.clone(),
                            source_path: call_source_path.clone(),
                            line,
                            message: format!("module argument '{}': {error}", arg.name),
                        });
                    }
                }
            }
            let resolved_type = resolved_parameter.as_type_expr();
            if let (Some(path), Some(bindings)) = (&argument.caller_reference, binding_index)
                && let Some(error) = crate::validation::module_argument_reference_error(
                    call,
                    &arg.name,
                    path,
                    &resolved_type,
                    bindings,
                )
            {
                return Err(ModuleError::ReferenceType(error));
            }
            // This expansion query cannot project a carried argument. Its
            // caller-side boundary is judged by the owning validation parse.
            let source = match argument_judgements[&arg.name].type_projection() {
                crate::parser::retained::TypeProjection::Available(source) => source,
                crate::parser::retained::TypeProjection::NoProjection(_) => continue,
            };
            self.typecheck_context()
                .check(&resolved_type, value, source)
                .map_err(|mismatch| ModuleError::InvalidArgumentType {
                    module: call.module_name.clone(),
                    argument: arg.name.clone(),
                    mismatch: Box::new(super::error::ModuleArgumentTypeError::at_call(
                        call, &arg.name, mismatch,
                    )),
                })?;
        }

        // Collect and evaluate argument-local validations and module-level
        // requirements through the single constraint seam shared by the LSP,
        // planning, and apply.
        let evaluated_constraints = evaluate_call_constraints(
            module,
            argument_substitutions,
            &argument_values,
            resolved_bindings,
        )
        .map_err(contextualize_access_error)?
        .into_iter()
        .map(|located| located.into_parts().1)
        .collect::<Vec<_>>();
        if self.records_constraint_reports() {
            let source = call.diagnostic_source();
            let outcomes = evaluated_constraints
                .iter()
                .map(|evaluated| {
                    let status = match evaluated.evaluation() {
                        ConstraintEvaluation::Satisfied => {
                            ResolvedModuleConstraintStatus::Satisfied
                        }
                        ConstraintEvaluation::Pending => ResolvedModuleConstraintStatus::Pending,
                        ConstraintEvaluation::Violated(_) | ConstraintEvaluation::EvalError(_) => {
                            let origin = match evaluated.kind() {
                                ModuleConstraintKind::ArgumentValidation { argument } => {
                                    ResolvedModuleConstraintOrigin::Argument(
                                        resolved_arguments
                                            .get(argument)
                                            .expect("validated argument was resolved")
                                            .origin,
                                    )
                                }
                                ModuleConstraintKind::Require => {
                                    ResolvedModuleConstraintOrigin::Call
                                }
                            };
                            ResolvedModuleConstraintStatus::Failed {
                                diagnostic: Box::new(
                                    evaluated
                                        .module_diagnostic(
                                            &call.module_name,
                                            instance_prefix,
                                            call.binding_name
                                                .as_ref()
                                                .map(AbsoluteBindingAddress::as_str),
                                            Some(call.id()),
                                        )
                                        .expect("concrete outcome has a diagnostic"),
                                ),
                                origin,
                            }
                        }
                    };
                    ResolvedModuleConstraintOutcome {
                        id: evaluated.constraint().id().clone(),
                        status,
                    }
                })
                .collect();
            let report =
                ModuleCallConstraintReport::new(source, instance_prefix.to_string(), outcomes);
            self.record_constraint_report(report);
        }

        let mut pending_constraints = Vec::new();
        for evaluated in evaluated_constraints {
            match evaluated.evaluation() {
                ConstraintEvaluation::Satisfied => {}
                ConstraintEvaluation::Pending => {
                    pending_constraints.push(evaluated.into_constraint());
                }
                ConstraintEvaluation::Violated(_) | ConstraintEvaluation::EvalError(_)
                    if self.records_constraint_reports() => {}
                ConstraintEvaluation::Violated(_) | ConstraintEvaluation::EvalError(_) => {
                    return Err(evaluated
                        .module_error(
                            &call.module_name,
                            instance_prefix,
                            call.binding_name
                                .as_ref()
                                .map(AbsoluteBindingAddress::as_str),
                            Some(call.id()),
                        )
                        .expect("concrete constraint failure has a resolver error"));
                }
            }
        }

        // Collect every binding declared by this module. The shared scope
        // resolver accepts exactly these locals, substitutes declared
        // arguments with caller-expanded values, and rejects every other
        // relative name.
        let intra_module_bindings = intra_module_binding_names(module);
        let module_directory = match (expansion_source.directory, module_source.as_deref()) {
            (Some(directory), _) => Some(directory.clone()),
            (None, Some(source)) => Some(self.io_base_dir.join(source)?),
            (None, None) => None,
        };
        let expanded_call = crate::resource::ExpandedCompositionCall {
            id: call.id().clone(),
            module_name: call.module_name.clone(),
            binding: call.binding_name.clone(),
            instance: instance_prefix.to_string(),
            module_source: module_source.clone(),
            module_directory: module_directory.clone(),
            loop_origin: call.loop_origin().cloned().map(Box::new),
        };
        let expanded_call_path = match expansion_source.parent_call_path {
            Some(parent) => parent.clone().append(expanded_call.clone()),
            None => crate::resource::CompositionCallPath::direct(expanded_call.clone()),
        };
        let mut module_scope_resolver = ModuleScopeResolver {
            condition_selections: Default::default(),
            scope: &module_instance_scope,
            local_bindings: &intra_module_bindings,
            arguments: argument_substitutions,
            call_path: &expanded_call_path,
            argument_placeholders: argument_substitutions
                .arguments
                .keys()
                .map(|name| {
                    let placeholder = Value::Deferred(DeferredValue::Placeholder(
                        ParserPlaceholder::ModuleArgument {
                            name: name.clone(),
                            diagnostic: Box::default(),
                        },
                    ));
                    (
                        name.clone(),
                        ResolvedArgument::<RelativeBindingName> {
                            argument: ModuleArgument::new(
                                crate::resource::PublicValue::admit(placeholder)
                                    .expect("neutral parameter placeholder is public"),
                            ),
                            origin: ArgumentOrigin::Defaulted,
                            caller_reference: None,
                            forwarded_from_enclosing_parameter: false,
                        },
                    )
                })
                .collect(),
        };

        let argument_loops = admit_module_argument_loops(module, &module_scope_resolver)
            .map_err(contextualize_access_error)?;
        let scope_prefix = format!("{}.", module_instance_scope.key());
        let mut expanded_intra_module_bindings = intra_module_bindings.clone();
        expanded_intra_module_bindings.extend(
            argument_loops
                .values()
                .flat_map(|prepared| prepared.members.iter().flatten())
                .map(|member| {
                    RelativeBindingName::new(
                        member
                            .address()
                            .binding_address()
                            .as_str()
                            .strip_prefix(&scope_prefix)
                            .expect("admitted child belongs to this module instance"),
                    )
                }),
        );
        module_scope_resolver.local_bindings = &expanded_intra_module_bindings;

        // A module-argument condition is decided only after the call-site
        // values have crossed the typed module scope. Selected bodies remain
        // authored/relative until the normal expansion routines below resolve
        // them through `ModuleInstanceScope`.
        let selected_module_ifs =
            select_deferred_module_ifs(module, &expanded_call, &module_scope_resolver)
                .map_err(contextualize_access_error)?;

        let mut instance = module
            .clone()
            .resolve_bindings(&mut |binding| module_instance_scope.resolve(binding));
        instance
            .parser_binding_metadata
            .syntax
            .instantiate_secret_outputs(module_instance_scope.binding_identity());
        instance
            .parser_binding_metadata
            .syntax
            .instantiate_secret_arguments(
                &input.caller_secret_uses,
                authored_call.id(),
                module_instance_scope.binding_identity(),
                module.arguments.iter().map(|argument| {
                    (
                        argument.name.clone(),
                        module_instance_scope
                            .resolve(RelativeBindingName::new(argument.name.as_str())),
                    )
                }),
            );
        instance
            .parser_binding_metadata
            .syntax
            .expressions_mut()
            .bind_arguments(
                &module_instance_scope,
                module.arguments.iter().map(|argument| {
                    (
                        module_instance_scope
                            .resolve(RelativeBindingName::new(argument.name.as_str())),
                        argument.static_type.clone(),
                    )
                }),
            );
        instance
            .parser_binding_metadata
            .syntax
            .expressions_mut()
            .substitute_projections(module_scope_resolver.arguments);
        crate::parser::retained::judge_configuration(
            &mut instance,
            self.schemas,
            self.config(),
            crate::upstream_exports::UpstreamTypeSource::Unavailable,
        );

        let ModuleScopeResolver {
            argument_placeholders,
            condition_selections,
            ..
        } = module_scope_resolver;
        static NESTED_SIGNATURES: std::sync::LazyLock<
            crate::module_resolver::ResolvedModuleSignatures,
        > = std::sync::LazyLock::new(crate::module_resolver::ResolvedModuleSignatures::default);
        let nested_binding_index = Arc::new(
            BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(
                module,
                self.schemas,
                None,
                &NESTED_SIGNATURES,
                self.session,
            ),
        );
        Ok(PreparedExpansion {
            instance_judgements: Arc::new(instance.expression_report().locations()),
            resolved_arguments,
            argument_values,
            pending_constraints,
            module_source,
            module_directory,
            expanded_call,
            expanded_call_path,
            intra_module_bindings: expanded_intra_module_bindings,
            argument_placeholders,
            condition_selections,
            selected_module_ifs,
            argument_loops,
            instance,
            nested_binding_index,
        })
    }

    fn nested_expansion_input<'a>(
        &'a self,
        input: &ExpansionInput<'_>,
        prepared: &PreparedExpansion<'a>,
        index: usize,
    ) -> Result<ExpansionInput<'a>, ModuleError> {
        let module = input.module;
        let call = &input.call;
        let nested_call = if index < module.module_calls.len() {
            &module.module_calls[index]
        } else {
            &prepared.selected_module_ifs.contribution.module_calls
                [index - module.module_calls.len()]
        };
        let local_prefix = instance_prefix_for_call(nested_call);
        let local_scope = ModuleInstanceScope::for_call(
            &nested_call.module_name,
            nested_call
                .binding_name
                .as_ref()
                .map(RelativeBindingName::as_str),
            &local_prefix,
        );
        let child_scope = input.scope.with_child(&local_scope);
        let scope_resolver = ModuleScopeResolver {
            scope: &input.scope,
            local_bindings: &prepared.intra_module_bindings,
            arguments: ArgumentSubstitutions {
                arguments: &prepared.resolved_arguments,
                default_line: call.source_span().start_line(),
                caller_source_file: call.source_file(),
                binding_index: input.binding_index.as_ref().map(ExpansionBindings::get),
                config: self.session,
            },
            call_path: &prepared.expanded_call_path,
            argument_placeholders: prepared.argument_placeholders.clone(),
            condition_selections: prepared.condition_selections.clone(),
        };
        let expanded_nested_call = resolve_nested_module_call(nested_call, &scope_resolver)
            .map_err(|error| {
                self.expansion_access_error(
                    call,
                    &crate::utils::normalize_source_path(call.source_file())
                        .display()
                        .to_string(),
                    error,
                )
            })?;
        let (child_module, child_source, child_directory) =
            self.nested_module_definition(module, prepared.module_directory.as_ref(), nested_call)?;
        Ok(ExpansionInput {
            authored_call: nested_call.clone(),
            call: expanded_nested_call,
            instance_prefix: child_scope.key().to_string(),
            module: child_module,
            source: Some(child_source),
            directory: Some(child_directory),
            scope: child_scope,
            parent_call_path: Some(prepared.expanded_call_path.clone()),
            caller_judgements: ExpansionJudgements::Shared(prepared.instance_judgements.clone()),
            caller_secret_uses: Arc::new(
                prepared
                    .instance
                    .parser_binding_metadata
                    .syntax()
                    .secret_uses()
                    .clone(),
            ),
            binding_index: Some(ExpansionBindings::Shared(
                prepared.nested_binding_index.clone(),
            )),
        })
    }

    fn finish_module_expansion(
        &self,
        input: &ExpansionInput<'_>,
        prepared: PreparedExpansion<'_>,
        nested_contributions: Vec<crate::parser::RootBindingResolvedParsedFile>,
    ) -> Result<crate::parser::RootBindingResolvedParsedFile, ModuleError> {
        let PreparedExpansion {
            resolved_arguments,
            argument_values,
            pending_constraints,
            module_source,
            module_directory: _,
            expanded_call,
            expanded_call_path,
            intra_module_bindings,
            argument_placeholders,
            condition_selections,
            selected_module_ifs,
            mut argument_loops,
            instance,
            instance_judgements: _,
            nested_binding_index: _,
        } = prepared;
        let module = input.module;
        let call = &input.call;
        let instance_prefix = input.instance_prefix.as_str();
        let module_instance_scope = &input.scope;
        let call_source_file = call.source_file();
        let call_source_path = crate::utils::normalize_source_path(call_source_file)
            .display()
            .to_string();
        let contextualize_access_error =
            |error| self.expansion_access_error(call, &call_source_path, error);
        let module_scope_resolver = ModuleScopeResolver {
            scope: module_instance_scope,
            local_bindings: &intra_module_bindings,
            arguments: ArgumentSubstitutions {
                arguments: &resolved_arguments,
                default_line: call.source_span().start_line(),
                caller_source_file: call_source_file,
                binding_index: input.binding_index.as_ref().map(ExpansionBindings::get),
                config: self.session,
            },
            call_path: &expanded_call_path,
            argument_placeholders,
            condition_selections,
        };
        let selected = &selected_module_ifs.contribution;
        // Expand managed resources with substituted values.
        let mut resources: Vec<ModuleResolvedResource> = Vec::new();
        let mut expanded_parser_metadata: crate::parser::ParserBindingMetadata<
            AbsoluteBindingAddress,
        > = crate::parser::ParserBindingMetadata::default();
        *expanded_parser_metadata.syntax = instance.parser_binding_metadata.syntax().clone();
        expanded_parser_metadata.directive_findings =
            instance.parser_binding_metadata.directive_findings.clone();
        for (binding, handle) in module
            .parser_binding_metadata
            .structural_handles()
            .iter()
            .chain(selected.parser_binding_metadata.structural_handles())
            .filter(|(_, handle)| handle.is_for_binding())
        {
            expanded_parser_metadata.insert_for_handle(
                module_scope_resolver.scope.resolve(binding.clone()),
                handle
                    .clone()
                    .resolve_bindings(&mut |binding| module_scope_resolver.scope.resolve(binding)),
            );
        }
        let mut expanded_binding_uses =
            resolve_module_binding_uses::<P>(module, &module_scope_resolver)
                .map_err(contextualize_access_error)?;
        expanded_binding_uses.in_instance(module_instance_scope);
        for resource in module.resources.iter().chain(&selected.resources) {
            let source_file = module
                .parser_binding_metadata
                .resource_source_file(&resource.id);
            let expanded = expand_module_resource(
                resource,
                module
                    .parser_binding_metadata
                    .template_dependency_values(&resource.id),
                &expanded_call,
                &module_scope_resolver,
            )
            .map_err(|error| {
                contextualize_access_error(error.with_optional_source_file(source_file))
            })?;
            if let Some(source_file) = source_file {
                expanded_parser_metadata
                    .insert_resource_source_file(expanded.id.clone(), source_file.to_path_buf());
            }
            expanded_binding_uses.remap_resource_owner(&resource.id, &expanded.id);
            resources.push(expanded);
        }

        // Expand data sources with substituted values.
        let mut data_sources: Vec<ModuleResolvedDataSource> = Vec::new();
        for data_source in module.data_sources.iter().chain(&selected.data_sources) {
            let source_file = module
                .parser_binding_metadata
                .resource_source_file(&data_source.id);
            let expanded = expand_module_data_source(
                data_source,
                module
                    .parser_binding_metadata
                    .template_dependency_values(&data_source.id),
                &module_scope_resolver,
            )
            .map_err(|error| {
                contextualize_access_error(error.with_optional_source_file(source_file))
            })?;
            if let Some(source_file) = source_file {
                expanded_parser_metadata
                    .insert_resource_source_file(expanded.id.clone(), source_file.to_path_buf());
            }
            expanded_binding_uses.remap_resource_owner(&data_source.id, &expanded.id);
            data_sources.push(expanded);
        }

        let mut compositions: Vec<ModuleResolvedLiveComposition> = module
            .compositions
            .iter()
            .map(|composition| {
                expand_module_composition(
                    composition,
                    &expanded_call,
                    &module_scope_resolver,
                    self.typecheck_context(),
                    instance.expression_report(),
                )
            })
            .collect::<Result<_, _>>()
            .map_err(contextualize_access_error)?;
        for composition in &mut compositions {
            if let Some(report) = settle_prefixed_composition_constraints(
                composition,
                self.records_constraint_reports(),
            )? {
                self.record_constraint_report(report);
            }
        }

        // Every call becomes a composition, including calls with no outputs
        // and anonymous calls. Besides exposing outputs for bound calls, the
        // node is the post-expansion record of the call boundary itself.
        {
            let composition_id =
                crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
                    "_virtual",
                    crate::resource::ResourceIdentity::new(instance_prefix.to_string()),
                ));
            let composition_binding = call
                .binding_name
                .clone()
                .unwrap_or_else(|| composition_id.binding_address());
            let mut composition_attrs: IndexMap<
                String,
                crate::resource::LiveCompositionAttribute<
                    ParserPlaceholder,
                    AbsoluteBindingAddress,
                >,
            > = IndexMap::new();

            // Copy attribute values from the module definition.
            // Each value is classified into `Forwarded` (single-hop
            // alias) vs `Derived` (multi-source expression) via
            // `LiveCompositionAttribute::from_value` (#3294).
            for attr_param in &module.attribute_params {
                if let Some(crate::parser::BoundaryExpression::Handle(handle)) = &attr_param.value {
                    let handle = module_scope_resolver
                        .resolve_structural_handle(handle.structural())
                        .map_err(contextualize_access_error)?
                        .resource_handle()
                        .expect("resource handle retains its type");
                    let source_argument = module
                        .arguments
                        .iter()
                        .find(|argument| {
                            argument.name
                                == attr_param
                                    .value
                                    .as_ref()
                                    .and_then(crate::parser::BoundaryExpression::handle)
                                    .unwrap()
                                    .canonical_binding_name()
                        })
                        .map(|argument| argument.name.clone());
                    let declared_type = attr_param
                        .static_type
                        .as_ref()
                        .map(|ty| P::resolve_static_type(ty, self.config()))
                        .or_else(|| {
                            Some(crate::static_type::StaticType::Known(
                                crate::static_type::ConsumerResolvedType::new(
                                    crate::parser::TypeExpr::Ref(handle.resource_type().clone()),
                                ),
                            ))
                        });
                    expanded_parser_metadata
                        .unexpanded_composition_attributes
                        .push(crate::parser::UnexpandedCompositionAttribute {
                            composition_binding: composition_binding.clone(),
                            name: attr_param.name.clone(),
                            handle,
                            declared_type,
                            source_argument,
                            source_file: attr_param.source_file().to_path_buf(),
                            source_span: attr_param.source_span(),
                        });
                }
                if let Some(crate::parser::BoundaryExpression::Value(value)) = &attr_param.value {
                    let source_argument = source_argument_name(value, &argument_values);
                    let declared_type = attr_param
                        .static_type
                        .as_ref()
                        .map(|type_expr| P::resolve_static_type(type_expr, self.config()))
                        .or_else(|| {
                            source_argument.as_deref().and_then(|source_argument| {
                                module
                                    .arguments
                                    .iter()
                                    .find(|argument| argument.name == source_argument)
                                    .map(|argument| {
                                        P::resolve_static_type(&argument.static_type, self.config())
                                    })
                            })
                        });
                    let substituted = resolve_plain_module_value(value, &module_scope_resolver)
                        .map_err(|error| {
                            contextualize_access_error(
                                error.with_source_file(attr_param.source_file()),
                            )
                        })?;
                    composition_attrs.insert(
                        attr_param.name.clone(),
                        crate::resource::LiveCompositionAttribute::from_value_with_static_type(
                            crate::resource::PublicValue::admit(substituted)?,
                            declared_type,
                        )
                        .with_source_argument(source_argument),
                    );
                }
            }

            // Preserve the resolved call-site arguments on the
            // expanded composition itself (#3292). We record them on the
            // composition in `module.arguments` declaration order so
            // the trace is stable across runs, preserving whether each
            // call-site argument was a value or a structural handle.
            let mut signature_arguments: IndexMap<
                String,
                crate::resource::LiveCompositionArgument<ParserPlaceholder, AbsoluteBindingAddress>,
            > = IndexMap::new();
            for arg in &module.arguments {
                if let Some(argument) = resolved_arguments.get(&arg.name) {
                    let static_type = P::resolve_static_type(&arg.static_type, self.config());
                    let recorded = match argument.value_ref() {
                        StructuralOperandRef::Value(value) => {
                            crate::resource::LiveCompositionArgument::from_value_with_static_type(
                                crate::resource::PublicValue::admit(value.clone())?,
                                static_type.clone(),
                                argument.origin,
                            )
                        }
                        StructuralOperandRef::Handle {
                            handle,
                            access_base,
                        } => {
                            crate::resource::LiveCompositionArgument::from_handle_with_static_type(
                                crate::resource::PublicValue::admit(access_base.clone())?,
                                static_type.clone(),
                                handle.clone(),
                                argument.origin,
                            )
                        }
                        StructuralOperandRef::Parameter {
                            name: _,
                            access_base,
                        } => crate::resource::LiveCompositionArgument::from_value_with_static_type(
                            crate::resource::PublicValue::admit(access_base.clone())?,
                            static_type.clone(),
                            argument.origin,
                        ),
                    };
                    signature_arguments.insert(arg.name.clone(), recorded);
                }
            }

            let composition = crate::resource::LiveComposition {
                id: composition_id,
                signature: crate::resource::LiveCompositionSignature {
                    arguments: signature_arguments,
                    attributes: composition_attrs,
                    pending_constraints,
                },
                binding: call.binding_name.clone(),
                dependency_bindings: BTreeSet::new(),
                module_name: call.module_name.clone(),
                instance: instance_prefix.to_string(),
                call_path: expanded_call_path.clone(),
                quoted_string_attrs: HashSet::new(),
                declaration: crate::parser::DeclarationProvenance::for_composition(
                    call.id().declaration_location().clone(),
                    module.parser_binding_metadata.syntax().declarations(),
                ),
            };
            compositions.push(composition);
        }

        // Propagate the module's `wait` declarations through the same typed
        // module-scope conversion so a module-internal wait reaches the
        // caller's plan (carina#3061).
        let expanded_wait_bindings: Vec<crate::parser::WaitBinding<AbsoluteBindingAddress>> =
            module
                .wait_bindings
                .iter()
                .filter_map(|wait| resolve_wait_binding(wait, &module_scope_resolver).transpose())
                .collect::<Result<_, _>>()
                .map_err(contextualize_access_error)?;

        // carina#3126: propagate the module's deferred for-expressions
        // (previously dropped at this boundary). Each entry is
        // instance-prefixed the same way `module.resources` are, so
        // the loop resolves against the prefixed module bindings and
        // its generated resources are isolated per module instance
        // (carina#3126 PR-B).
        let expanded_parsed_deferred_for_expressions: Vec<
            ParsedDeferredForExpression<ParserPlaceholder, AbsoluteBindingAddress>,
        > = module
            .parsed_deferred_for_expressions()
            .iter()
            .enumerate()
            .map(|(index, deferred)| {
                let (source_file, dependency_values) = match &deferred.body {
                    DeferredForBody::Resource(resource) => (
                        module
                            .parser_binding_metadata
                            .resource_source_file(resource.id()),
                        module
                            .parser_binding_metadata
                            .template_dependency_values(resource.id()),
                    ),
                    DeferredForBody::Read(data_source) => (
                        module
                            .parser_binding_metadata
                            .resource_source_file(&data_source.id),
                        module
                            .parser_binding_metadata
                            .template_dependency_values(&data_source.id),
                    ),
                    DeferredForBody::ModuleCall(_) => (None, None),
                };
                let (iterable, members) = match argument_loops.remove(&index) {
                    Some(prepared) => (Some(prepared.iterable), prepared.members),
                    None => (None, None),
                };
                let expanded = expand_parsed_deferred_for_expression(
                    deferred,
                    iterable,
                    dependency_values,
                    &expanded_call,
                    &module_scope_resolver,
                )
                .map_err(|error| error.with_optional_source_file(source_file))?;
                if let Some(members) = members {
                    resources.extend(expanded.expand_admitted_children(members));
                    Ok(None)
                } else {
                    Ok(Some(expanded))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(contextualize_access_error)?
            .into_iter()
            .flatten()
            .collect();

        // carina#3181: managed resources, data sources, and composition
        // resources are collected into separate typed `Vec`s above —
        // `resources` from `module.resources`, `data_sources`
        // from `module.data_sources`, and `compositions` from
        // `module.compositions` plus the `_virtual` attribute
        // resource built above.

        // #3306: build the expansion trace from this call's leaves +
        // nested-expansion traces inherited from `module`, *before*
        // the struct literal moves `resources` / `data_sources`.
        // carina#3322: stamp the call site with the DSL `use` path
        // so plan rendering can label the group with a DSL-visible
        // name (`module "<binding>" (<source_path>)`). `None` falls
        // back to a path-less header — only relevant in test harnesses
        // that bypass `process_imports`; real expansions always have
        // a recorded path.
        let source_path = module_source.as_deref();
        let mut nested_trace = crate::resource::ExpansionTrace::new();
        for nested in &nested_contributions {
            for (leaf, call_sites) in nested.expansion_trace.iter() {
                nested_trace.record(leaf.clone(), call_sites.clone());
            }
        }
        let expansion_trace = build_expansion_trace(
            instance_prefix,
            source_path,
            &nested_trace,
            &resources,
            &data_sources,
        );

        // A module instance contributes only its instance-prefixed runtime
        // graph. Module-local declarations and boundary inputs remain empty
        // on `ParsedFile::default()` because they were consumed above or are
        // rejected while loading the module.
        let mut contribution =
            crate::parser::RootBindingResolvedParsedFile::empty_with_parsed_binding_uses(
                expanded_binding_uses,
            );
        contribution.resources = resources;
        contribution.data_sources = data_sources;
        contribution.compositions = compositions;
        contribution.wait_bindings = expanded_wait_bindings;
        *contribution.parsed_deferred_for_expressions_mut() =
            expanded_parsed_deferred_for_expressions;
        contribution.parser_binding_metadata = expanded_parser_metadata;
        contribution.deferred_module_ifs = selected_module_ifs.forwarded.clone();
        contribution.warnings = module.warnings.clone();
        let mut instance_report = instance.expression_report().clone();
        instance_report.record_instance(&contribution, call.binding_name.as_ref());
        crate::parser::retained::attach_report(&mut contribution, instance_report);
        // The worklist materializes child contributions separately.
        // Prefix them in authored order so the flattened runtime graph keeps
        // origin/main's child-before-parent traversal order. Reversing here is
        // only an assembly detail: each `merge_from` appends its source.
        for mut nested in nested_contributions.into_iter().rev() {
            nested.merge_from(contribution);
            contribution = nested;
        }
        contribution.expansion_trace = expansion_trace;
        reject_dropped_conditional_references(&selected_module_ifs, &contribution)?;
        Ok(contribution)
    }

    fn nested_module_definition<'a>(
        &'a self,
        owner: &ParsedFile,
        owner_directory: Option<&crate::paths::ResolvedPath>,
        call: &ModuleCall,
    ) -> Result<(&'a ParsedFile, String, crate::paths::ResolvedPath), ModuleError> {
        let import = owner
            .uses
            .iter()
            .find(|import| import.alias == call.module_name)
            .ok_or_else(|| ModuleError::UnknownModule(call.module_name.clone()))?;
        let location = super::resolver::ModuleLocationKey::new(
            owner_directory.unwrap_or(&self.io_base_dir),
            &import.path,
        )?;
        let directory = self
            .module_locations
            .get(&location)
            .ok_or_else(|| ModuleError::UnknownModule(call.module_name.clone()))?;
        let module = self
            .module_cache
            .get(&directory.identity())
            .ok_or_else(|| ModuleError::UnknownModule(call.module_name.clone()))?;
        Ok((module, import.path.clone(), directory.clone()))
    }

    /// Unit tests exercise isolated expansion mechanics with synthetic module
    /// maps. Production has no witness-free entry point.
    #[cfg(test)]
    pub(super) fn expand_module_call(
        &self,
        call: &crate::parser::ModuleCall,
        instance_prefix: &str,
    ) -> Result<crate::parser::RootBindingResolvedParsedFile, ModuleError> {
        let root = crate::resource::RootScope::new();
        let expanded_call = call
            .clone()
            .resolve_bindings(&mut |binding| root.resolve(binding));
        self.expand_module_call_checked(
            call,
            &expanded_call,
            instance_prefix,
            &super::resolver::RefCheckWitness {
                judgements: call
                    .arguments()
                    .filter_map(|(name, _)| {
                        call.id().argument_value_location(name).map(|location| {
                            (
                                location.clone(),
                                crate::parser::retained::value_dependent_judgement_for_test(),
                            )
                        })
                    })
                    .collect(),
                secret_uses: SecretUses::default(),
            },
            None,
            None,
        )
    }
}

/// Return the module parameter directly forwarded by an output expression.
///
/// Current parser output uses the typed `ModuleArgument` placeholder; the
/// BindingRef/ResourceRef arms keep constructed and pre-expansion values on
/// the same metadata path. One helper owns the classification so declared
/// output types and duplicate-diagnostic suppression cannot drift by shape.
fn source_argument_name<B: BindingAddress, C: BindingAddress>(
    value: &crate::resource::Value<ParserPlaceholder, B>,
    argument_values: &HashMap<String, crate::resource::Value<ParserPlaceholder, C>>,
) -> Option<String> {
    use crate::resource::{DeferredValue, Value};

    let candidate = crate::resource::module_argument_reference_path(value)
        .map(|path| path.as_ref().binding().to_string())
        .or_else(|| match value {
            Value::Deferred(DeferredValue::BindingRef { binding }) => Some(binding.to_string()),
            Value::Deferred(DeferredValue::ResourceRef { path }) => {
                Some(path.binding().to_string())
            }
            Value::Concrete(
                crate::resource::ConcreteValue::String(_)
                | crate::resource::ConcreteValue::EnumIdentifier(_)
                | crate::resource::ConcreteValue::CanonicalEnum(_)
                | crate::resource::ConcreteValue::Int(_)
                | crate::resource::ConcreteValue::Float(_)
                | crate::resource::ConcreteValue::Bool(_)
                | crate::resource::ConcreteValue::Duration(_)
                | crate::resource::ConcreteValue::List(_)
                | crate::resource::ConcreteValue::StringList(_)
                | crate::resource::ConcreteValue::Map(_),
            )
            | Value::Deferred(
                DeferredValue::ModuleIf(_)
                | DeferredValue::Coalesce {
                    value: _,
                    default: _,
                }
                | DeferredValue::IntegerArithmetic(_)
                | DeferredValue::Interpolation(_)
                | DeferredValue::FunctionCall {
                    name: _,
                    args: _,
                    source_line: _,
                }
                | DeferredValue::ResolvedFunctionCall {
                    function: _,
                    functions: _,
                    args: _,
                    source_line: _,
                }
                | DeferredValue::Unavailable {
                    name: _,
                    args: _,
                    reason: _,
                    source_line: _,
                }
                | DeferredValue::Access(_)
                | DeferredValue::Secret(_)
                | DeferredValue::ProviderFunction(_)
                | DeferredValue::Unknown(_)
                | DeferredValue::Placeholder(
                    ParserPlaceholder::FnParam { name: _ }
                    | ParserPlaceholder::ModuleArgument {
                        name: _,
                        diagnostic: _,
                    }
                    | ParserPlaceholder::FnLocal { name: _ }
                    | ParserPlaceholder::Loop(LoopSlot::Key)
                    | ParserPlaceholder::Loop(LoopSlot::Index)
                    | ParserPlaceholder::Loop(LoopSlot::Value)
                    | ParserPlaceholder::EmptyInterpolation { source: _ },
                ),
            ) => None,
            crate::resource::Value::Reference(never)
            | crate::resource::Value::Conversion(never) => match *never {},
        })?;
    argument_values
        .contains_key(&candidate)
        .then_some(candidate)
}

fn resolve_nested_module_call(
    call: &ModuleCall,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<
    crate::parser::ModuleCall<ParserPlaceholder, AbsoluteBindingAddress>,
    ArgumentSubstitutionError,
> {
    let mut resolve_binding =
        |binding: RelativeBindingName| resolver.resolve_declared_binding(&binding);
    let mut resolve_argument = |argument: ModuleArgument| match argument.value_ref() {
        StructuralOperandRef::Value(value) => {
            let value = resolve_module_value(value, resolver)?
                .combine_origin(argument.value_origin.clone());
            let access_base = argument
                .access_base()
                .map(|base| resolver.resolve_value(base, ArgumentSubstitutionPosition::AccessBase))
                .transpose()?;
            ModuleArgument::from_substituted(value, access_base).map_err(Into::into)
        }

        StructuralOperandRef::Handle {
            handle,
            access_base: _,
        } => Ok(resolver
            .resolve_structural_argument(handle)?
            .into_module_argument()
            .combine_origin(argument.value_origin.clone())),

        StructuralOperandRef::Parameter {
            name,
            access_base: _,
        } => {
            let forwarded = resolver
                .arguments
                .arguments
                .get(name)
                .ok_or_else(|| resolver.unknown_binding(name))?;
            match forwarded.value_ref() {
                StructuralOperandRef::Handle {
                    handle,
                    access_base: _,
                } => Ok(ModuleArgument::from_handle(handle.clone().with_alias(name))
                    .combine_origin(forwarded.argument.value_origin.clone())
                    .combine_origin(argument.value_origin.clone())),
                StructuralOperandRef::Value(_)
                | StructuralOperandRef::Parameter {
                    name: _,
                    access_base: _,
                } => Ok(forwarded
                    .argument
                    .clone()
                    .combine_origin(argument.value_origin.clone())),
            }
        }
    };
    call.clone()
        .try_resolve_bindings(&mut resolve_binding, &mut resolve_argument)
}

/// Build an [`ExpansionTrace`](crate::resource::ExpansionTrace) for one
/// `expand_module_call` invocation.
///
/// Records the call site (derived from `instance_prefix`) against
/// every leaf produced at this level, and prepends the same call site
/// to every chain inherited from the module's own
/// `expansion_trace` (so nested expansions surface a full outermost-
/// first chain in the merged plan).
pub(crate) fn build_expansion_trace(
    instance_prefix: &str,
    source_path: Option<&str>,
    inner_trace: &crate::resource::ExpansionTrace,
    leaf_resources: &[ModuleResolvedResource],
    leaf_data_sources: &[ModuleResolvedDataSource],
) -> crate::resource::ExpansionTrace {
    let id = crate::resource::EphemeralId::new(crate::resource::ResolvedResourceId::new(
        crate::resource::ResourceId::with_identity(
            "_virtual",
            crate::resource::ResourceIdentity::new(instance_prefix.to_string()),
        ),
    ));
    let this_call_site = match source_path {
        Some(p) => crate::resource::CallSite::new(id, p),
        None => crate::resource::CallSite::without_source(id),
    };

    let mut out = crate::resource::ExpansionTrace::new();

    // Direct leaves at this expansion level: chain is `[this_call_site]`.
    for r in leaf_resources {
        out.record(
            crate::resource::PersistentId::new(r.id.clone()),
            vec![this_call_site.clone()],
        );
    }
    for d in leaf_data_sources {
        out.record(
            crate::resource::PersistentId::new(d.id.clone()),
            vec![this_call_site.clone()],
        );
    }

    // Leaves from nested expansions inside `module` already have an
    // inner chain; prepend the current call site to mark this level as
    // their outer-most container.
    for (leaf, inner_chain) in inner_trace.iter() {
        let mut chain = Vec::with_capacity(inner_chain.len() + 1);
        chain.push(this_call_site.clone());
        chain.extend(inner_chain.iter().cloned());
        out.record(leaf.clone(), chain);
    }

    out
}

/// Join a module-instance path to a system-assigned resource identity.
/// Binding addresses never use this string helper; they cross the phase
/// boundary only through [`ModuleInstanceScope`].
fn prefix_resource_identity(instance_prefix: &str, name: &str) -> String {
    format!("{instance_prefix}.{name}")
}

fn resolve_dependency_bindings(
    dependency_bindings: &BTreeSet<RelativeBindingName>,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<BTreeSet<AbsoluteBindingAddress>, ArgumentSubstitutionError> {
    let mut resolved = BTreeSet::new();
    for binding in dependency_bindings {
        if let Some(argument) = resolver.arguments.arguments.get(binding.as_str()) {
            match argument.value_ref() {
                StructuralOperandRef::Handle {
                    handle,
                    access_base: _,
                } => {
                    resolved.insert(handle.canonical_binding().clone());
                }
                StructuralOperandRef::Value(value) => {
                    let mut dependencies = HashSet::new();
                    crate::deps::collect_dependencies(value, &mut dependencies);
                    resolved.extend(dependencies);
                }
                StructuralOperandRef::Parameter {
                    name: _,
                    access_base: _,
                } => {
                    // A standalone module has no concrete caller operand yet.
                    // It therefore contributes no concrete dependency edge;
                    // a real outer call will substitute the handle before
                    // this expansion boundary is crossed.
                }
            }
        } else {
            resolved.insert(resolver.resolve_declared_binding(binding)?);
        }
    }
    Ok(resolved)
}

fn resolve_dependency_values<'a>(
    values: impl IntoIterator<Item = &'a Value>,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<BTreeSet<AbsoluteBindingAddress>, ArgumentSubstitutionError> {
    let mut resolved = BTreeSet::new();
    for value in values {
        let value = resolve_plain_module_value(value, resolver)?;
        let mut dependencies = HashSet::new();
        crate::deps::collect_dependencies(&value, &mut dependencies);
        resolved.extend(dependencies);
    }
    Ok(resolved)
}

fn resolve_directive_dependencies(
    dependencies: &crate::parser::UnexpandedDependencies<RelativeBindingName>,
    diagnostic_sources: &crate::resource::DiagnosticSourceLocations,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<crate::parser::UnexpandedDependencies<AbsoluteBindingAddress>, ArgumentSubstitutionError>
{
    use crate::parser::UnexpandedDependencyOperand as Operand;
    let mut resolved = dependencies.try_filter_map(|index, operand| {
        (|| {
            let operand = match operand.detail() {
                Operand::Handle(handle) => {
                    match resolver.resolve_structural_argument(handle.structural())? {
                        ScopedStructuralArgument::Handle(handle) => {
                            Operand::Handle(handle.resource_handle().expect(
                                "resource capability retains its type across scope resolution",
                            ))
                        }
                        ScopedStructuralArgument::Forwarded(_) => return Ok(None),
                    }
                }
                Operand::BareBinding(binding) => {
                    let Some(binding) = resolver.resolve_dependency_binding_at(
                        binding,
                        "depends_on",
                        diagnostic_sources.get_owned(index),
                    )?
                    else {
                        return Ok(None);
                    };
                    Operand::BareBinding(binding)
                }
                Operand::AttributeSelection { binding, attribute } => Operand::AttributeSelection {
                    binding: resolver.resolve_declared_binding_at(
                        binding,
                        diagnostic_sources.get_owned(index),
                    )?,
                    attribute: attribute.clone(),
                },
            };
            Ok(Some(operand))
        })()
        .map_err(|error| {
            ArgumentSubstitutionError::Authored(crate::parser::Located::new(
                operand.location().clone(),
                Box::new(error),
            ))
        })
    })?;
    let mut origins = Vec::new();
    for origin in dependencies.reference_origins() {
        origins.extend(origin.resolve(|path| {
            resolve_plain_module_value(
                &Value::Deferred(DeferredValue::ResourceRef { path: path.clone() }),
                resolver,
            )
        })?);
    }
    resolved.set_reference_origins(origins);
    let mut binding_origins = Vec::new();
    for origin in dependencies.binding_reference_origins() {
        let bindings =
            resolve_dependency_bindings(&BTreeSet::from([origin.detail().clone()]), resolver)?;
        binding_origins.extend(
            bindings
                .into_iter()
                .map(|binding| crate::parser::Located::new(origin.location().clone(), binding)),
        );
    }
    resolved.set_binding_reference_origins(binding_origins);
    Ok(resolved)
}

fn resolve_wait_binding(
    wb: &WaitBinding,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<Option<crate::parser::WaitBinding<AbsoluteBindingAddress>>, ArgumentSubstitutionError> {
    let WaitBinding {
        binding,
        target,
        until_raw,
        until_predicate,
        timeout_secs,
        depends_on,
        line,
        declaration,
    } = wb;
    let diagnostic_source = Some((None, *line));
    let Some(target) =
        resolver.resolve_dependency_binding_at(target, "wait", diagnostic_source.clone())?
    else {
        return Ok(None);
    };
    let Some(predicate_root) = resolver.resolve_dependency_binding_at(
        &until_predicate.root,
        "wait predicate root",
        diagnostic_source.clone(),
    )?
    else {
        return Ok(None);
    };
    Ok(Some(crate::parser::WaitBinding {
        binding: resolver.resolve_declared_binding(binding)?,
        target,
        until_raw: until_raw.clone(),
        until_predicate: crate::parser::UntilPredicateAst {
            root: predicate_root,
            attribute_segments: until_predicate.attribute_segments.clone(),
            rhs: until_predicate.rhs.clone().rebind(),
        },
        timeout_secs: *timeout_secs,
        depends_on: resolve_directive_dependencies(depends_on, &Default::default(), resolver)?,
        line: *line,
        declaration: declaration.clone(),
    }))
}

fn authored_value_reference_path(value: &Value) -> Option<crate::resource::AuthoredReferencePath> {
    match value {
        Value::Deferred(DeferredValue::ResourceRef { path }) => {
            Some(crate::resource::ReferencePath::Access(path.clone()))
        }
        Value::Deferred(DeferredValue::BindingRef { binding }) => {
            Some(crate::resource::ReferencePath::Binding(binding.clone()))
        }
        Value::Concrete(
            crate::resource::ConcreteValue::String(_)
            | crate::resource::ConcreteValue::EnumIdentifier(_)
            | crate::resource::ConcreteValue::CanonicalEnum(_)
            | crate::resource::ConcreteValue::Int(_)
            | crate::resource::ConcreteValue::Float(_)
            | crate::resource::ConcreteValue::Bool(_)
            | crate::resource::ConcreteValue::Duration(_)
            | crate::resource::ConcreteValue::List(_)
            | crate::resource::ConcreteValue::StringList(_)
            | crate::resource::ConcreteValue::Map(_),
        )
        | Value::Deferred(
            DeferredValue::ModuleIf(_)
            | DeferredValue::Coalesce {
                value: _,
                default: _,
            }
            | DeferredValue::IntegerArithmetic(_)
            | DeferredValue::Interpolation(_)
            | DeferredValue::FunctionCall {
                name: _,
                args: _,
                source_line: _,
            }
            | DeferredValue::ResolvedFunctionCall {
                function: _,
                functions: _,
                args: _,
                source_line: _,
            }
            | DeferredValue::Unavailable {
                name: _,
                args: _,
                reason: _,
                source_line: _,
            }
            | DeferredValue::Access(_)
            | DeferredValue::Secret(_)
            | DeferredValue::ProviderFunction(_)
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(
                ParserPlaceholder::FnParam { name: _ }
                | ParserPlaceholder::ModuleArgument {
                    name: _,
                    diagnostic: _,
                }
                | ParserPlaceholder::FnLocal { name: _ }
                | ParserPlaceholder::Loop(LoopSlot::Key)
                | ParserPlaceholder::Loop(LoopSlot::Index)
                | ParserPlaceholder::Loop(LoopSlot::Value)
                | ParserPlaceholder::EmptyInterpolation { source: _ },
            ),
        ) => crate::resource::module_argument_reference_path(value),
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

fn authored_argument_reference_path(
    argument: &ModuleArgument,
) -> Option<crate::resource::AuthoredReferencePath> {
    match argument.value_ref() {
        StructuralOperandRef::Value(value) => authored_value_reference_path(value),
        StructuralOperandRef::Handle {
            handle,
            access_base: _,
        } => Some(crate::resource::ReferencePath::Binding(
            handle.canonical_binding().clone(),
        )),
        StructuralOperandRef::Parameter {
            name: _,
            access_base,
        } => authored_value_reference_path(access_base),
    }
}

pub(crate) fn append_reference_path(
    reference: crate::resource::AuthoredReferencePath,
    postfix: &[PathSegment],
) -> crate::resource::AuthoredReferencePath {
    match reference {
        crate::resource::ReferencePath::Access(path) => crate::resource::ReferencePath::Access(
            postfix
                .iter()
                .cloned()
                .fold(path, crate::resource::AccessPath::with_appended_segment),
        ),
        crate::resource::ReferencePath::Binding(binding) => {
            crate::resource::ReferencePath::BindingAccess {
                binding,
                segments: postfix.to_vec(),
            }
        }
        crate::resource::ReferencePath::BindingAccess {
            binding,
            mut segments,
        } => {
            segments.extend_from_slice(postfix);
            crate::resource::ReferencePath::BindingAccess { binding, segments }
        }
    }
}

pub(crate) fn module_parameter_postfix<B: BindingAddress>(
    value: &crate::resource::Value<ParserPlaceholder, B>,
    arguments: &HashMap<String, ResolvedArgument<B>>,
) -> Option<(String, Vec<PathSegment>)> {
    use crate::resource::{DeferredValue, Value};

    fn collect<B: BindingAddress>(
        value: &crate::resource::Value<ParserPlaceholder, B>,
        arguments: &HashMap<String, ResolvedArgument<B>>,
    ) -> Option<(String, Vec<PathSegment>)> {
        match value {
            Value::Deferred(DeferredValue::Placeholder(ParserPlaceholder::ModuleArgument {
                name,
                diagnostic: _,
            })) if arguments.contains_key(name) => Some((name.clone(), Vec::new())),
            Value::Deferred(DeferredValue::Access(access)) => {
                let (argument, mut postfix) = collect(access.base(), arguments)?;
                postfix.push(access.step().clone());
                Some((argument, postfix))
            }
            Value::Deferred(DeferredValue::ResourceRef { path })
                if arguments.contains_key(path.binding()) =>
            {
                let mut postfix = Vec::with_capacity(path.segments().len() + 1);
                postfix.push(PathSegment::Field {
                    name: path.attribute().to_string(),
                });
                postfix.extend_from_slice(path.segments());
                Some((path.binding().to_string(), postfix))
            }
            Value::Deferred(DeferredValue::BindingRef { binding })
                if arguments.contains_key(binding.as_str()) =>
            {
                Some((binding.as_str().to_string(), Vec::new()))
            }
            Value::Concrete(
                crate::resource::ConcreteValue::String(_)
                | crate::resource::ConcreteValue::EnumIdentifier(_)
                | crate::resource::ConcreteValue::CanonicalEnum(_)
                | crate::resource::ConcreteValue::Int(_)
                | crate::resource::ConcreteValue::Float(_)
                | crate::resource::ConcreteValue::Bool(_)
                | crate::resource::ConcreteValue::Duration(_)
                | crate::resource::ConcreteValue::List(_)
                | crate::resource::ConcreteValue::StringList(_)
                | crate::resource::ConcreteValue::Map(_),
            )
            | Value::Deferred(
                DeferredValue::ModuleIf(_)
                | DeferredValue::ResourceRef { path: _ }
                | DeferredValue::BindingRef { binding: _ }
                | DeferredValue::Coalesce {
                    value: _,
                    default: _,
                }
                | DeferredValue::IntegerArithmetic(_)
                | DeferredValue::Interpolation(_)
                | DeferredValue::FunctionCall {
                    name: _,
                    args: _,
                    source_line: _,
                }
                | DeferredValue::ResolvedFunctionCall {
                    function: _,
                    functions: _,
                    args: _,
                    source_line: _,
                }
                | DeferredValue::Unavailable {
                    name: _,
                    args: _,
                    reason: _,
                    source_line: _,
                }
                | DeferredValue::Secret(_)
                | DeferredValue::ProviderFunction(_)
                | DeferredValue::Unknown(_)
                | DeferredValue::Placeholder(
                    ParserPlaceholder::FnParam { name: _ }
                    | ParserPlaceholder::ModuleArgument {
                        name: _,
                        diagnostic: _,
                    }
                    | ParserPlaceholder::FnLocal { name: _ }
                    | ParserPlaceholder::Loop(LoopSlot::Key)
                    | ParserPlaceholder::Loop(LoopSlot::Index)
                    | ParserPlaceholder::Loop(LoopSlot::Value)
                    | ParserPlaceholder::EmptyInterpolation { source: _ },
                ),
            ) => None,
            crate::resource::Value::Reference(never)
            | crate::resource::Value::Conversion(never) => match *never {},
        }
    }

    collect(value, arguments)
}

#[derive(Clone)]
pub(crate) struct ResolvedArgument<B: BindingAddress = AbsoluteBindingAddress> {
    argument: ModuleArgument<ParserPlaceholder, B>,
    origin: ArgumentOrigin,
    pub(crate) caller_reference: Option<crate::resource::AuthoredReferencePath>,
    forwarded_from_enclosing_parameter: bool,
}

impl<B: BindingAddress> std::ops::Deref for ResolvedArgument<B> {
    type Target = ModuleArgument<ParserPlaceholder, B>;

    fn deref(&self) -> &Self::Target {
        &self.argument
    }
}

impl<B: BindingAddress> ResolvedArgument<B> {
    pub(crate) fn source_line(&self, default_line: usize) -> usize {
        match self.origin {
            ArgumentOrigin::Authored {
                key_span: _,
                value_span,
            } => value_span.start_line(),
            ArgumentOrigin::Defaulted => default_line,
        }
    }

    pub(crate) fn substitution(
        &self,
        name: &str,
        position: ArgumentSubstitutionPosition,
    ) -> Result<StructuralOperandRef<'_, ParserPlaceholder, B>, String> {
        match (position, self.value_ref()) {
            (ArgumentSubstitutionPosition::Value, StructuralOperandRef::Value(value)) => {
                Ok(StructuralOperandRef::Value(value))
            }
            (
                ArgumentSubstitutionPosition::Value,
                StructuralOperandRef::Handle {
                    handle: _,
                    access_base: _,
                },
            ) => Err(BareStructuralHandle {
                binding: name.to_string(),
                kind: UnexpandedStructuralHandleKind::ModuleParameter,
            }
            .to_string()),
            (
                ArgumentSubstitutionPosition::Value,
                operand @ StructuralOperandRef::Parameter {
                    name: _,
                    access_base: _,
                },
            ) => Ok(operand),
            (ArgumentSubstitutionPosition::AccessBase, StructuralOperandRef::Value(value)) => {
                Ok(StructuralOperandRef::Value(value))
            }
            (
                ArgumentSubstitutionPosition::AccessBase,
                StructuralOperandRef::Handle {
                    handle,
                    access_base,
                },
            ) => Ok(StructuralOperandRef::Handle {
                handle,
                access_base,
            }),
            (
                ArgumentSubstitutionPosition::AccessBase,
                StructuralOperandRef::Parameter { name, access_base },
            ) => Ok(StructuralOperandRef::Parameter { name, access_base }),
        }
    }
}

pub(crate) struct ArgumentSubstitutions<'a, B: BindingAddress = AbsoluteBindingAddress> {
    pub(crate) arguments: &'a HashMap<String, ResolvedArgument<B>>,
    pub(crate) default_line: usize,
    caller_source_file: &'a std::path::Path,
    pub(crate) binding_index: Option<&'a BindingIndex<'a>>,
    config: &'a dyn crate::validation::deferred_types::ProviderTypeCheckContext,
}

impl<B: BindingAddress> Copy for ArgumentSubstitutions<'_, B> {}

impl<B: BindingAddress> Clone for ArgumentSubstitutions<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}

enum ScopedStructuralArgument {
    Handle(crate::eval_value::UnexpandedStructuralHandle<AbsoluteBindingAddress>),
    Forwarded(ModuleArgument<ParserPlaceholder, AbsoluteBindingAddress>),
}
impl ScopedStructuralArgument {
    fn into_module_argument(self) -> ModuleArgument<ParserPlaceholder, AbsoluteBindingAddress> {
        match self {
            Self::Handle(handle) => ModuleArgument::from_handle(handle),
            Self::Forwarded(argument) => argument,
        }
    }
}

struct ModuleScopeResolver<'a> {
    scope: &'a ModuleInstanceScope,
    local_bindings: &'a HashSet<RelativeBindingName>,
    arguments: ArgumentSubstitutions<'a>,
    call_path: &'a crate::resource::ExpandedCompositionCallPath,
    argument_placeholders: HashMap<String, ResolvedArgument<RelativeBindingName>>,
    condition_selections: crate::parser::retained::ConditionRecorder,
}

impl ModuleScopeResolver<'_> {
    fn resolve_declared_binding(
        &self,
        binding: &RelativeBindingName,
    ) -> Result<AbsoluteBindingAddress, ArgumentSubstitutionError> {
        self.resolve_declared_binding_at(binding, None)
    }

    fn resolve_declared_binding_at(
        &self,
        binding: &RelativeBindingName,
        diagnostic_source: Option<(Option<std::path::PathBuf>, usize)>,
    ) -> Result<AbsoluteBindingAddress, ArgumentSubstitutionError> {
        if self.local_bindings.contains(binding) {
            Ok(self.scope.resolve(binding.clone()))
        } else {
            Err(self.unknown_binding_at(binding.as_str(), diagnostic_source))
        }
    }

    fn resolve_dependency_binding_at(
        &self,
        binding: &RelativeBindingName,
        context: &str,
        diagnostic_source: Option<(Option<std::path::PathBuf>, usize)>,
    ) -> Result<Option<AbsoluteBindingAddress>, ArgumentSubstitutionError> {
        if let Some(argument) = self.arguments.arguments.get(binding.as_str()) {
            return match argument.value_ref() {
                StructuralOperandRef::Handle {
                    handle,
                    access_base: _,
                } if handle.kind().is_dependency_target() => {
                    Ok(Some(handle.canonical_binding().clone()))
                }
                StructuralOperandRef::Handle {
                    handle,
                    access_base: _,
                } => Err(ArgumentSubstitutionError::Evaluation {
                    source_file: Some(self.arguments.caller_source_file.to_path_buf()),
                    line: argument.source_line(self.arguments.default_line),
                    message: format!(
                        "{context}: '{}' is {} and cannot be used as a dependency target",
                        handle
                            .alias_name()
                            .unwrap_or_else(|| handle.canonical_binding_name()),
                        handle.kind().description(),
                    )
                    .into(),
                    parse_error: None,
                }),
                StructuralOperandRef::Value(_) => Err(ArgumentSubstitutionError::Evaluation {
                    source_file: Some(self.arguments.caller_source_file.to_path_buf()),
                    line: argument.source_line(self.arguments.default_line),
                    message: format!(
                        "{context} '{binding}': expected resource handle; got {}",
                        crate::validation::typecheck::value_kind_name(
                            argument.value().expect("matched a value operand")
                        )
                    )
                    .into(),
                    parse_error: None,
                }),
                StructuralOperandRef::Parameter {
                    name: _,
                    access_base: _,
                } => Ok(None),
            };
        }
        self.resolve_declared_binding_at(binding, diagnostic_source)
            .map(Some)
    }

    fn resolve_value(
        &self,
        value: &Value,
        position: ArgumentSubstitutionPosition,
    ) -> Result<crate::resource::Substituted<ModuleResolvedValue>, ArgumentSubstitutionError> {
        substitute_module_value(value, self.arguments.arguments, |value| {
            self.resolve_plain_value(value, position)
        })
    }

    fn resolve_plain_value(
        &self,
        value: &Value,
        position: ArgumentSubstitutionPosition,
    ) -> Result<ModuleResolvedValue, ArgumentSubstitutionError> {
        let normalized = substitute_arguments_with_position(
            value,
            ArgumentSubstitutions {
                arguments: &self.argument_placeholders,
                default_line: self.arguments.default_line,
                caller_source_file: self.arguments.caller_source_file,
                binding_index: None,
                config: self.arguments.config,
            },
            position,
        )?;
        for binding in normalized.root_bindings() {
            if !self.local_bindings.contains(&binding) {
                let diagnostic_source = normalized.diagnostic_source_for_root_binding(&binding);
                return Err(self.unknown_binding_at(binding.as_str(), diagnostic_source));
            }
        }
        let expanded = normalized.resolve_module(self.scope);
        let substituted = substitute_arguments_with_position(&expanded, self.arguments, position)?;
        let evaluated = evaluate_expanded_module_functions(&substituted, self.arguments.config)?;
        let (value, conditions) =
            crate::value_walk::select_expanded_module_ifs_with_conditions(&evaluated)?;
        self.condition_selections.extend(conditions);
        Ok(value)
    }

    fn resolve_structural_argument(
        &self,
        handle: &crate::eval_value::UnexpandedStructuralHandle<RelativeBindingName>,
    ) -> Result<ScopedStructuralArgument, ArgumentSubstitutionError> {
        let binding = handle.root_binding();
        if let Some(argument) = self.arguments.arguments.get(binding.as_str()) {
            return match argument.value_ref() {
                StructuralOperandRef::Handle {
                    handle,
                    access_base: _,
                } => Ok(ScopedStructuralArgument::Handle(handle.clone())),
                StructuralOperandRef::Value(_) => Err(ArgumentSubstitutionError::Evaluation {
                    source_file: Some(self.arguments.caller_source_file.to_path_buf()),
                    line: argument.source_line(self.arguments.default_line),
                    message: format!(
                        "structural parameter '{binding}' received a value, not a handle"
                    )
                    .into(),
                    parse_error: None,
                }),
                StructuralOperandRef::Parameter {
                    name: _,
                    access_base: _,
                } => Ok(ScopedStructuralArgument::Forwarded(
                    argument.argument.clone(),
                )),
            };
        }
        self.resolve_declared_binding(binding)?;
        Ok(ScopedStructuralArgument::Handle(
            handle
                .clone()
                .resolve_bindings(&mut |binding| self.scope.resolve(binding)),
        ))
    }

    fn resolve_structural_handle(
        &self,
        handle: &crate::eval_value::UnexpandedStructuralHandle<RelativeBindingName>,
    ) -> Result<
        crate::eval_value::UnexpandedStructuralHandle<AbsoluteBindingAddress>,
        ArgumentSubstitutionError,
    > {
        match self.resolve_structural_argument(handle)? {
            ScopedStructuralArgument::Handle(handle) => Ok(handle),
            ScopedStructuralArgument::Forwarded(argument) => {
                Err(ArgumentSubstitutionError::Evaluation {
                    source_file: Some(self.arguments.caller_source_file.to_path_buf()),
                    line: self.arguments.default_line,
                    message: format!(
                        "unresolved forwarded module parameter '{}'",
                        argument
                            .pending_parameter()
                            .expect("forwarded argument retains its parameter")
                    )
                    .into(),
                    parse_error: None,
                })
            }
        }
    }

    fn unknown_binding(&self, binding: &str) -> ArgumentSubstitutionError {
        self.unknown_binding_at(binding, None)
    }

    fn unknown_binding_at(
        &self,
        binding: &str,
        diagnostic_source: Option<(Option<std::path::PathBuf>, usize)>,
    ) -> ArgumentSubstitutionError {
        let (source_file, line) = diagnostic_source.unwrap_or((None, self.arguments.default_line));
        ArgumentSubstitutionError::Evaluation {
            source_file,
            line,
            message: format!(
                "unknown binding '{binding}' in {}",
                self.scope.description()
            )
            .into(),
            parse_error: None,
        }
    }
}

#[derive(Debug, Clone)]
struct ConditionalBindingOrigin {
    condition: String,
    source_file: std::path::PathBuf,
    source_line: usize,
}

#[derive(Debug)]
struct SelectedDeferredIfs {
    contribution: ParsedFile,
    forwarded: Vec<DeferredStructuralIf<ParserPlaceholder, AbsoluteBindingAddress>>,
    dropped: HashMap<AbsoluteBindingAddress, (RelativeBindingName, ConditionalBindingOrigin)>,
}

fn select_deferred_module_ifs(
    module: &ParsedFile,
    module_call: &crate::resource::ExpandedCompositionCall,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<SelectedDeferredIfs, ArgumentSubstitutionError> {
    let mut origins = HashMap::<RelativeBindingName, ConditionalBindingOrigin>::new();
    for deferred in &module.deferred_module_ifs {
        let origin = ConditionalBindingOrigin {
            condition: deferred.condition().source_expression().to_string(),
            source_file: deferred.condition().source_file().to_path_buf(),
            source_line: deferred.condition().source_line(),
        };
        for branch in deferred.branches() {
            if let Some(binding) = branch.binding_address() {
                origins.insert(binding.clone(), origin.clone());
            }
        }
    }

    let mut contribution = ParsedFile::default();
    let mut forwarded = Vec::new();
    let mut selected_bindings = HashSet::new();
    for deferred in &module.deferred_module_ifs {
        let condition = resolve_plain_module_value(deferred.condition().value(), resolver)
            .map_err(|error| error.with_source_file(deferred.condition().source_file()))?;
        let decision = decide_expanded_if_condition(&condition).map_err(|message| {
            ArgumentSubstitutionError::Evaluation {
                source_file: Some(deferred.condition().source_file().to_path_buf()),
                line: deferred.condition().source_line(),
                message,
                parse_error: None,
            }
        })?;

        let selected = match decision {
            Some(true) => Some(deferred.then_branch()),
            Some(false) => deferred.else_branch(),
            None => {
                selected_bindings.extend(
                    deferred
                        .branches()
                        .filter_map(DeferredIfBody::binding_address)
                        .cloned(),
                );
                let condition = DeferredIfCondition::new_with_source_expression(
                    condition,
                    deferred.condition().source_file().to_path_buf(),
                    deferred.condition().source_line(),
                    deferred.condition().source_expression.clone(),
                );
                let then_branch =
                    expand_forwarded_if_body(deferred.then_branch(), module_call, resolver)?;
                let else_branch = deferred
                    .else_branch()
                    .map(|branch| expand_forwarded_if_body(branch, module_call, resolver))
                    .transpose()?;
                forwarded.push(DeferredStructuralIf::new(
                    condition,
                    then_branch,
                    else_branch,
                ));
                None
            }
        };

        let Some(selected) = selected else {
            continue;
        };
        if let Some(binding) = selected.binding_address() {
            selected_bindings.insert(binding.clone());
        }
        match selected.clone() {
            DeferredIfBody::Resource(resource) => contribution.resources.push(*resource),
            DeferredIfBody::DataSource(source) => contribution.data_sources.push(*source),
            DeferredIfBody::ModuleCall(call) => contribution.module_calls.push(call),
        }
    }

    let dropped = origins
        .into_iter()
        .filter(|(binding, _origin)| !selected_bindings.contains(binding))
        .map(|(binding, origin)| {
            let absolute = resolver.scope.resolve(binding.clone());
            (absolute, (binding, origin))
        })
        .collect::<HashMap<_, _>>();
    Ok(SelectedDeferredIfs {
        contribution,
        forwarded,
        dropped,
    })
}

fn expand_forwarded_if_body(
    body: &DeferredIfBody,
    module_call: &crate::resource::ExpandedCompositionCall,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<DeferredIfBody<ParserPlaceholder, AbsoluteBindingAddress>, ArgumentSubstitutionError> {
    match body {
        DeferredIfBody::Resource(resource) => Ok(DeferredIfBody::Resource(Box::new(
            expand_module_resource(resource, None, module_call, resolver)?,
        ))),
        DeferredIfBody::DataSource(data_source) => Ok(DeferredIfBody::DataSource(Box::new(
            expand_module_data_source(data_source, None, resolver)?,
        ))),
        DeferredIfBody::ModuleCall(call) => Ok(DeferredIfBody::ModuleCall(
            resolve_nested_module_call(call, resolver)?,
        )),
    }
}

fn reject_dropped_conditional_references(
    selected: &SelectedDeferredIfs,
    expanded: &crate::parser::RootBindingResolvedParsedFile,
) -> Result<(), ModuleError> {
    if selected.dropped.is_empty() {
        return Ok(());
    }

    let dropped_value = |value: &ModuleResolvedValue| {
        value
            .root_bindings()
            .into_iter()
            .find_map(|binding| selected.dropped.get(&binding))
    };
    let dropped_binding = |binding: &AbsoluteBindingAddress| selected.dropped.get(binding);
    let mut found = None;

    for resource in &expanded.resources {
        found = resource
            .attributes
            .values()
            .find_map(&dropped_value)
            .or_else(|| {
                resource
                    .dependencies
                    .value_bindings
                    .iter()
                    .find_map(&dropped_binding)
            })
            .or_else(|| {
                resource
                    .dependencies
                    .depends_on
                    .iter()
                    .map(|operand| operand.binding_reference())
                    .find_map(|binding| selected.dropped.get(&binding))
            });
        if found.is_some() {
            break;
        }
    }
    if found.is_none() {
        for data_source in &expanded.data_sources {
            found = data_source
                .attributes
                .values()
                .find_map(&dropped_value)
                .or_else(|| {
                    data_source
                        .dependencies
                        .value_bindings
                        .iter()
                        .find_map(&dropped_binding)
                })
                .or_else(|| {
                    data_source
                        .dependencies
                        .depends_on
                        .iter()
                        .map(|operand| operand.binding_reference())
                        .find_map(|binding| selected.dropped.get(&binding))
                });
            if found.is_some() {
                break;
            }
        }
    }
    if found.is_none() {
        for composition in &expanded.compositions {
            found = composition
                .signature
                .arguments
                .values()
                .find_map(|argument| dropped_value(argument.value()))
                .or_else(|| {
                    composition
                        .signature
                        .attributes
                        .values()
                        .filter_map(|attribute| attribute.value())
                        .find_map(|value| dropped_value(&value))
                })
                .or_else(|| {
                    composition
                        .dependency_bindings
                        .iter()
                        .find_map(&dropped_binding)
                });
            if found.is_some() {
                break;
            }
        }
    }
    if found.is_none() {
        for wait in &expanded.wait_bindings {
            found = dropped_binding(&wait.target)
                .or_else(|| dropped_binding(&wait.until_predicate.root))
                .or_else(|| {
                    wait.depends_on
                        .iter()
                        .map(|operand| operand.binding_reference())
                        .find_map(|binding| selected.dropped.get(&binding))
                });
            if found.is_some() {
                break;
            }
        }
    }
    if found.is_none() {
        for deferred in expanded.parsed_deferred_for_expressions() {
            found = dropped_value(&deferred.iterable);
            if found.is_none() {
                found = match &deferred.body {
                    DeferredForBody::Resource(resource) => {
                        resource.attributes().values().find_map(&dropped_value)
                    }
                    DeferredForBody::Read(data_source) => {
                        data_source.attributes.values().find_map(&dropped_value)
                    }
                    DeferredForBody::ModuleCall(call) => {
                        let mut referenced = None;
                        let _ = call.try_visit_values_for_module_if_audit(&mut |value| {
                            if let Some(binding) = dropped_value(value) {
                                referenced = Some(binding);
                                Err(())
                            } else {
                                Ok(())
                            }
                        });
                        referenced
                    }
                };
            }
            if found.is_some() {
                break;
            }
        }
    }
    if found.is_none() {
        let _ = expanded
            .parser_binding_metadata
            .try_visit_values(&mut |value| {
                if let Some(binding) = dropped_value(value) {
                    found = Some(binding);
                    Err(())
                } else {
                    Ok(())
                }
            });
    }
    if found.is_none() {
        let _ = expanded.try_visit_bare_binding_values(&mut |value| {
            if let Some(binding) = dropped_value(value) {
                found = Some(binding);
                Err(())
            } else {
                Ok(())
            }
        });
    }

    let Some((binding, origin)) = found else {
        return Ok(());
    };
    Err(ModuleError::DroppedConditionalBinding {
        binding: binding.to_string(),
        condition: origin.condition.clone(),
        source_path: origin.source_file.clone(),
        line: origin.source_line,
    })
}

fn resolve_module_binding_uses<P: TypeResolutionPolicy>(
    module: &ParsedFile,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<ParsedBindingUses<AbsoluteBindingAddress>, ArgumentSubstitutionError> {
    let mut resolved = ParsedBindingUses::default();
    for record in module.bare_binding_uses().records() {
        let source = match &record.source {
            BareBindingSource::Value {
                value,
                declared_type,
            } => {
                let parameter_name = if let Value::Deferred(DeferredValue::Placeholder(
                    ParserPlaceholder::ModuleArgument {
                        name,
                        diagnostic: _,
                    },
                )) = value.as_ref().as_value()
                {
                    Some(name)
                } else {
                    None
                };
                // The caller's value crosses the binding phase here, but a
                // module-body use is checked against the parameter's declared
                // type. Re-inferring that use from the substituted value would
                // blame the module body before the expanded call boundary can
                // diagnose an unannotated composition output in the caller.
                let declared_type = declared_type
                    .as_deref()
                    .or_else(|| {
                        let name = parameter_name?;
                        let parameter = module.arguments.iter().find(|arg| &arg.name == name)?;
                        Some(&parameter.static_type)
                    })
                    // Parser provenance may already carry a declaration, but
                    // dotted types still need consumer-side resolution before
                    // they can describe the module body's lexical source.
                    .and_then(|declaration| {
                        P::resolve_static_type(declaration, resolver.arguments.config.catalog())
                            .known()
                            .cloned()
                            .map(std::sync::Arc::new)
                    });
                let parameter =
                    parameter_name.and_then(|name| resolver.arguments.arguments.get(name));
                match parameter.map(|argument| argument.value_ref()) {
                    Some(StructuralOperandRef::Value(value)) => BareBindingSource::Value {
                        value: std::sync::Arc::new(crate::resource::PublicValue::admit(
                            value.clone(),
                        )?),
                        declared_type: declared_type.clone(),
                    },
                    Some(StructuralOperandRef::Handle {
                        handle,
                        access_base: _,
                    }) => BareBindingSource::Structural(
                        handle.clone().with_alias(record.authored.name.clone()),
                    ),
                    Some(StructuralOperandRef::Parameter {
                        name: _,
                        access_base,
                    }) => BareBindingSource::Value {
                        value: std::sync::Arc::new(crate::resource::PublicValue::admit(
                            access_base.clone(),
                        )?),
                        declared_type: declared_type.clone(),
                    },
                    None => BareBindingSource::Value {
                        value: std::sync::Arc::new(crate::resource::PublicValue::admit(
                            resolve_plain_module_value(value, resolver)?,
                        )?),
                        declared_type: declared_type.clone(),
                    },
                }
            }
            BareBindingSource::Structural(handle) => match resolver
                .arguments
                .arguments
                .get(handle.canonical_binding().as_str())
                .map(|argument| argument.value_ref())
            {
                Some(StructuralOperandRef::Parameter {
                    name: _,
                    access_base,
                }) => BareBindingSource::Value {
                    value: std::sync::Arc::new(crate::resource::PublicValue::admit(
                        access_base.clone(),
                    )?),
                    declared_type: None,
                },
                Some(
                    StructuralOperandRef::Value(_)
                    | StructuralOperandRef::Handle {
                        handle: _,
                        access_base: _,
                    },
                )
                | None => {
                    BareBindingSource::Structural(resolver.resolve_structural_handle(handle)?)
                }
            },
        };
        resolved.record(record.authored.clone(), source, record.pending_slot.clone());
    }
    Ok(resolved)
}

type ArgumentSubstitutionPosition = crate::value_walk::RewritePosition;

fn evaluate_call_constraints(
    module: &ParsedFile,
    arguments: ArgumentSubstitutions<'_>,
    argument_values: &HashMap<String, ModuleResolvedValue>,
    resolved_bindings: Option<&crate::binding_index::ResolvedBindings<ParserPlaceholder>>,
) -> Result<
    Vec<crate::parser::Located<EvaluatedModuleConstraint<ParserPlaceholder>>>,
    ArgumentSubstitutionError,
> {
    let declarations = collect_constraint_declarations(&module.arguments, &module.requires);
    let constraints = declarations
        .iter()
        .map(|declaration| {
            bind_constraint_expression(
                declaration.constraint.expression(),
                arguments,
                resolved_bindings,
                declaration.location.span().start_line(),
                declaration.location.file().path(),
            )
            .map(|expression| declaration.constraint.with_expression(expression))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(
        evaluate_module_constraints(ModuleConstraints::pending(&constraints), argument_values)
            .into_iter()
            .zip(declarations)
            .map(|(evaluated, declaration)| {
                crate::parser::Located::new(declaration.location, evaluated)
            })
            .collect(),
    )
}

fn bind_constraint_expression(
    expression: &crate::parser::ValidateExpr<ParserPlaceholder, RelativeBindingName>,
    arguments: ArgumentSubstitutions<'_>,
    resolved_bindings: Option<&crate::binding_index::ResolvedBindings<ParserPlaceholder>>,
    line: usize,
    source_file: &std::path::Path,
) -> Result<
    crate::parser::ValidateExpr<ParserPlaceholder, AbsoluteBindingAddress>,
    ArgumentSubstitutionError,
> {
    use crate::parser::ValidateExpr;

    let bind_value = |argument: &str,
                      position: ArgumentSubstitutionPosition,
                      path: &[PathSegment]|
     -> Result<
        ValidateExpr<ParserPlaceholder, AbsoluteBindingAddress>,
        ArgumentSubstitutionError,
    > {
        let Some(resolved_argument) = arguments.arguments.get(argument) else {
            return Err(ArgumentSubstitutionError::Evaluation {
                source_file: Some(source_file.to_path_buf()),
                line,
                message: format!("unknown module argument '{argument}'").into(),
                parse_error: None,
            });
        };
        let substitution =
            resolved_argument
                .substitution(argument, position)
                .map_err(|message| ArgumentSubstitutionError::Evaluation {
                    source_file: Some(source_file.to_path_buf()),
                    line,
                    message: message.into(),
                    parse_error: None,
                })?;
        let mut value = substitution.value().clone();
        for step in path {
            value = apply_value_path_segment(value, step.clone(), line, AccessMissPolicy::Error)
                .and_then(ValuePathSegmentResult::into_value)
                .map_err(|error| ArgumentSubstitutionError::Evaluation {
                    source_file: Some(source_file.to_path_buf()),
                    line,
                    message: error.to_string().into(),
                    parse_error: None,
                })?;
        }
        if let Some(bindings) = resolved_bindings
            && let Ok(resolved) =
                crate::resolver::resolve_deferred_ref_value(&value, bindings, arguments.config)
        {
            value = resolved;
        }
        Ok(ValidateExpr::BoundArgument {
            argument: argument.to_string(),
            operand: path.iter().fold(argument.to_string(), |mut operand, step| {
                operand.push_str(&step.to_dot_string());
                operand
            }),
            value,
        })
    };

    Ok(match expression {
        ValidateExpr::Var(argument) => match arguments.arguments.contains_key(argument) {
            true => return bind_value(argument, ArgumentSubstitutionPosition::Value, &[]),
            false => ValidateExpr::Var(argument.clone()),
        },
        ValidateExpr::Access { argument, path } => {
            match arguments.arguments.contains_key(argument) {
                true => {
                    return bind_value(argument, ArgumentSubstitutionPosition::AccessBase, path);
                }
                false => ValidateExpr::Access {
                    argument: argument.clone(),
                    path: path.clone(),
                },
            }
        }
        ValidateExpr::BoundArgument { argument, .. } => {
            return Err(ArgumentSubstitutionError::Evaluation {
                source_file: Some(source_file.to_path_buf()),
                line,
                message: format!(
                    "module constraint for '{argument}' crossed its expansion boundary twice"
                )
                .into(),
                parse_error: None,
            });
        }
        ValidateExpr::Bool(value) => ValidateExpr::Bool(*value),
        ValidateExpr::Int(value) => ValidateExpr::Int(*value),
        ValidateExpr::Float(value) => ValidateExpr::Float(*value),
        ValidateExpr::Duration(value) => ValidateExpr::Duration(*value),
        ValidateExpr::String(value) => ValidateExpr::String(value.clone()),
        ValidateExpr::Null => ValidateExpr::Null,
        ValidateExpr::Compare { lhs, op, rhs } => ValidateExpr::Compare {
            lhs: Box::new(bind_constraint_expression(
                lhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
            op: op.clone(),
            rhs: Box::new(bind_constraint_expression(
                rhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
        },
        ValidateExpr::IntegerArithmetic {
            lhs,
            op,
            rhs,
            operator_span,
        } => ValidateExpr::IntegerArithmetic {
            lhs: Box::new(bind_constraint_expression(
                lhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
            op: *op,
            rhs: Box::new(bind_constraint_expression(
                rhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
            operator_span: operator_span.clone(),
        },
        ValidateExpr::And(lhs, rhs) => ValidateExpr::And(
            Box::new(bind_constraint_expression(
                lhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
            Box::new(bind_constraint_expression(
                rhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
        ),
        ValidateExpr::Or(lhs, rhs) => ValidateExpr::Or(
            Box::new(bind_constraint_expression(
                lhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
            Box::new(bind_constraint_expression(
                rhs,
                arguments,
                resolved_bindings,
                line,
                source_file,
            )?),
        ),
        ValidateExpr::Not(inner) => ValidateExpr::Not(Box::new(bind_constraint_expression(
            inner,
            arguments,
            resolved_bindings,
            line,
            source_file,
        )?)),
        ValidateExpr::FunctionCall { name, args } => ValidateExpr::FunctionCall {
            name: name.clone(),
            args: args
                .iter()
                .map(|argument| {
                    bind_constraint_expression(
                        argument,
                        arguments,
                        resolved_bindings,
                        line,
                        source_file,
                    )
                })
                .collect::<Result<_, _>>()?,
        },
    })
}

fn resolve_module_value(
    value: &Value,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<crate::resource::Substituted<ModuleResolvedValue>, ArgumentSubstitutionError> {
    Ok(resolver
        .resolve_value(value, ArgumentSubstitutionPosition::Value)?
        .map(|mut value| {
            value.canonicalize_in_place();
            value
        }))
}

fn resolve_plain_module_value(
    value: &Value,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<ModuleResolvedValue, ArgumentSubstitutionError> {
    let mut value = resolver.resolve_plain_value(value, ArgumentSubstitutionPosition::Value)?;
    value.canonicalize_in_place();
    Ok(value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpandedIfDependency {
    Static,
    ModuleArgument,
    Runtime,
}

impl crate::resource::SealedSecretReadResult for ExpandedIfDependency {}
impl crate::resource::SecretReadResult for ExpandedIfDependency {}

impl ExpandedIfDependency {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Runtime, _) | (_, Self::Runtime) => Self::Runtime,
            (Self::ModuleArgument, _) | (_, Self::ModuleArgument) => Self::ModuleArgument,
            (Self::Static, Self::Static) => Self::Static,
        }
    }
}

fn expanded_if_dependency(
    value: &crate::resource::knowledge::Classification<
        '_,
        ParserPlaceholder,
        AbsoluteBindingAddress,
    >,
) -> ExpandedIfDependency {
    use crate::resource::knowledge::PendingReason;
    value
        .sites()
        .fold(ExpandedIfDependency::Static, |dependency, site| {
            dependency.combine(match site.reason() {
                PendingReason::Evaluation(_) => ExpandedIfDependency::Static,
                PendingReason::ModuleArgument => ExpandedIfDependency::ModuleArgument,
                PendingReason::ResourceSelection
                | PendingReason::BindingSelection
                | PendingReason::ReadBack
                | PendingReason::FunctionParameter
                | PendingReason::FunctionLocal
                | PendingReason::LoopKey
                | PendingReason::LoopIndex
                | PendingReason::LoopValue
                | PendingReason::IncompleteExpression => ExpandedIfDependency::Runtime,
            })
        })
}

pub(crate) fn decide_expanded_if_condition(
    value: &ModuleResolvedValue,
) -> Result<Option<bool>, crate::resolver::ResolutionError> {
    let mut value = value.clone();
    value.canonicalize_in_place();
    let knowledge = value
        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
        .map(|proof| proof.into_classification())
        .map_err(crate::resolver::ResolutionError::from)?;
    if let crate::resource::knowledge::Classification::Known(value) = &knowledge
        && let Some(value) = crate::resource::knowledge::known_bool(value)
    {
        return Ok(Some(value));
    }
    match expanded_if_dependency(&knowledge) {
        ExpandedIfDependency::ModuleArgument => Ok(None),
        ExpandedIfDependency::Runtime => {
            Err("if condition depends on a runtime value; condition must be statically known at parse time".into())
        }
        ExpandedIfDependency::Static => Err(format!(
            "if condition must be a Bool value, got: {}",
            crate::ValueDescription::of(&value)
        ).into()),
    }
}

fn evaluate_expanded_module_functions(
    value: &ModuleResolvedValue,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<ModuleResolvedValue, ArgumentSubstitutionError> {
    crate::value_walk::evaluate_expanded_module_functions(value, config)
}

pub(crate) fn function_substitution_error(
    error: crate::parser::ParseError,
    fallback_line: usize,
) -> ArgumentSubstitutionError {
    ArgumentSubstitutionError::Evaluation {
        source_file: error.source_file().map(std::path::Path::to_path_buf),
        line: fallback_line,
        message: error.to_string().into(),
        parse_error: Some(Box::new(error)),
    }
}

fn module_value_origin<B: BindingAddress, C: BindingAddress>(
    value: &crate::resource::Value<ParserPlaceholder, B>,
    arguments: &HashMap<String, ResolvedArgument<C>>,
) -> crate::resource::ArgumentValueOrigin {
    let mut names = BTreeSet::new();
    value.visit_placeholders(&mut |placeholder, _| {
        if let Some(name) = placeholder.module_argument_name()
            && !names.contains(name)
        {
            names.insert(name.to_owned());
        }
    });
    let mut origin = crate::resource::ArgumentValueOrigin::default();
    for name in names {
        if let Some(argument) = arguments.get(&name) {
            origin = std::mem::take(&mut origin).combine(argument.argument.value_origin.clone());
        }
    }
    origin
}

fn substitute_module_value<B: BindingAddress, C: BindingAddress, D: BindingAddress>(
    value: &crate::resource::Value<ParserPlaceholder, B>,
    arguments: &HashMap<String, ResolvedArgument<D>>,
    substitute: impl FnOnce(
        &crate::resource::Value<ParserPlaceholder, B>,
    ) -> Result<
        crate::resource::Value<ParserPlaceholder, C>,
        ArgumentSubstitutionError,
    >,
) -> Result<
    crate::resource::Substituted<crate::resource::Value<ParserPlaceholder, C>>,
    ArgumentSubstitutionError,
> {
    let origin = module_value_origin(value, arguments);
    Ok(crate::resource::Substituted::new(
        substitute(value)?,
        origin,
    ))
}

fn substitute_argument_value<B: BindingAddress>(
    value: &crate::resource::Value<ParserPlaceholder, B>,
    substitutions: ArgumentSubstitutions<'_, B>,
    position: ArgumentSubstitutionPosition,
) -> Result<
    crate::resource::Substituted<crate::resource::Value<ParserPlaceholder, B>>,
    ArgumentSubstitutionError,
> {
    substitute_module_value(value, substitutions.arguments, |value| {
        substitute_arguments_with_position(value, substitutions, position)
    })
}

fn resolve_module_directives(
    directives: crate::resource::AuthoredDirectives,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<crate::resource::AuthoredDirectives<AbsoluteBindingAddress>, ArgumentSubstitutionError>
{
    directives.try_map_expressions(|_, expression| {
        let mut sources = Vec::new();
        expression
            .value()
            .visit_placeholders(&mut |placeholder, _| {
                if let ParserPlaceholder::ModuleArgument { name, .. } = placeholder
                    && let Some(argument) = resolver.arguments.arguments.get(name)
                    && let ArgumentOrigin::Authored { .. } = argument.origin
                {
                    let location = resolver
                        .call_path
                        .immediate()
                        .id
                        .argument_value_location(name)
                        .expect("authored argument provenance");
                    sources.push(crate::resource::DiagnosticSourceSpan::from_declaration(
                        location.clone(),
                    ));
                }
            });
        // Substitution and loop expansion may erase the original argument
        // slots. Every instantiated expression retains its caller anchors.
        for call in resolver.call_path.calls() {
            sources.push(crate::resource::DiagnosticSourceSpan::from_declaration(
                call.id.declaration_location().clone(),
            ));
        }
        expression
            .with_argument_sources(sources)
            .try_substitute(|value| resolve_module_value(&value, resolver))
    })
}

fn expand_module_resource(
    resource: &Resource,
    dependency_values: Option<&IndexMap<String, Value>>,
    module_call: &crate::resource::ExpandedCompositionCall,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<ModuleResolvedResource, ArgumentSubstitutionError> {
    let instance_identity = ResourceIdentity::try_from(resolver.scope.key().to_string())
        .expect("module instance prefix is non-empty");
    expand_module_resource_with_identity(
        resource,
        dependency_values,
        &instance_identity,
        module_call,
        resolver,
    )
    .map_err(|error| error.with_declaration(&resource.declaration))
}

fn expand_module_resource_with_identity(
    resource: &Resource,
    dependency_values: Option<&IndexMap<String, Value>>,
    instance_identity: &ResourceIdentity,
    module_call: &crate::resource::ExpandedCompositionCall,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<ModuleResolvedResource, ArgumentSubstitutionError> {
    let instance_prefix = resolver.scope.key();
    let mut new_resource = match resource.id.identity_state() {
        ResourceIdentityState::Pending(_) => resource.instantiate(),
        ResourceIdentityState::Resolved(identity) => resource.instantiate_with_identity(
            ResourceIdentity::new(prefix_resource_identity(instance_prefix, identity.as_str())),
        ),
    };

    let legacy_parent = module_call
        .loop_origin()
        .map(|origin| origin.legacy_address().clone())
        .unwrap_or_else(|| LegacyLoopAddress::new(instance_identity.as_str()));
    new_resource
        .loop_provenance
        .prefix_for_module(instance_identity, &legacy_parent);
    if let Some(origin) = module_call.loop_origin() {
        new_resource.loop_provenance.push_module_prefix(
            crate::resource::LoopModulePrefixOrigin::new(origin.clone(), instance_identity.clone()),
        );
    }

    let crate::resource::Resource {
        id,
        attributes,
        directives,
        resolved_ignore_changes,
        prefixes,
        binding,
        dependencies,
        module_source: _,
        default_tag_keys,
        loop_provenance,
        quoted_string_attrs,
        authored_slots,
        declaration,
    } = new_resource;
    let resolved_depends_on = resolve_directive_dependencies(
        &dependencies.depends_on,
        &directives.depends_on_diagnostic_sources,
        resolver,
    )?;
    let directives = resolve_module_directives(directives, resolver)?;

    let (attributes, authored_slots) =
        expand_module_attributes(attributes, authored_slots, resolver)?;
    Ok(crate::resource::Resource {
        id,
        attributes,
        directives,
        resolved_ignore_changes,
        prefixes,
        binding: binding
            .as_ref()
            .map(|binding| resolver.resolve_declared_binding(binding))
            .transpose()?,
        dependencies: crate::resource::UnexpandedDependencyFields {
            value_bindings: match dependency_values {
                Some(values) => resolve_dependency_values(values.values(), resolver)?,
                None => resolve_dependency_bindings(&dependencies.value_bindings, resolver)?,
            },
            depends_on: resolved_depends_on,
        },
        module_source: Some(ModuleSource::expanded_module(
            &resolver.call_path.root().module_name,
            &resolver.call_path.root().instance,
            resolver.scope.clone(),
            resolver.call_path.clone(),
        )),
        default_tag_keys,
        loop_provenance,
        quoted_string_attrs,
        authored_slots,
        declaration,
    })
}

fn expand_module_attributes(
    attributes: IndexMap<String, Value>,
    authored_slots: crate::parser::retained::AuthoredSlots,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<
    (
        IndexMap<String, ModuleResolvedValue>,
        crate::parser::retained::AuthoredSlots<AbsoluteBindingAddress>,
    ),
    ArgumentSubstitutionError,
> {
    let attributes = attributes
        .into_iter()
        .map(|(name, value)| Ok((name, resolve_plain_module_value(&value, resolver)?)))
        .collect::<Result<IndexMap<_, _>, ArgumentSubstitutionError>>()?;
    let mut authored_slots =
        authored_slots.map_bindings(&mut |binding| resolver.scope.resolve(binding));
    for (_, slot) in authored_slots.iter_mut() {
        slot.invalidate_judgement();
    }
    authored_slots.record_condition_selections(&resolver.condition_selections);
    authored_slots.replace_projections(&attributes);
    Ok((attributes, authored_slots))
}

fn expand_module_data_source(
    data_source: &DataSource,
    dependency_values: Option<&IndexMap<String, Value>>,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<ModuleResolvedDataSource, ArgumentSubstitutionError> {
    let instance_prefix = resolver.scope.key();
    let new_data_source = match data_source.id.identity_state() {
        ResourceIdentityState::Pending(_) => data_source.instantiate(),
        ResourceIdentityState::Resolved(identity) => data_source.instantiate_with_identity(
            ResourceIdentity::new(prefix_resource_identity(instance_prefix, identity.as_str())),
        ),
    };
    let crate::resource::DataSource {
        id,
        attributes,
        directives,
        binding,
        dependencies,
        module_source: _,
        quoted_string_attrs,
        authored_slots,
        declaration,
    } = new_data_source;
    let resolved_depends_on = resolve_directive_dependencies(
        &dependencies.depends_on,
        &directives.depends_on_diagnostic_sources,
        resolver,
    )?;
    let directives = resolve_module_directives(directives, resolver)?;
    let (attributes, mut authored_slots) =
        expand_module_attributes(attributes, authored_slots, resolver)?;
    // Reuse the expressions already expanded for dependency collection. This
    // substitutes parameters in retained read inputs without evaluating the
    // module expressions an additional time or adding a provenance layer.
    let dependency_values = dependency_values
        .map(|values| {
            values
                .iter()
                .map(|(name, value)| {
                    Ok((name.clone(), resolve_plain_module_value(value, resolver)?))
                })
                .collect::<Result<IndexMap<_, _>, ArgumentSubstitutionError>>()
        })
        .transpose()?;
    match &dependency_values {
        Some(values) => authored_slots.preserve_read_inputs_before_folding(values),
        // A module-local capture can still contain unsubstituted arguments.
        // All module read paths share this boundary, including forwarded ifs.
        None => authored_slots.discard_read_inputs_before_folding(),
    }
    Ok(crate::resource::DataSource {
        id,
        attributes,
        directives,
        binding: binding
            .as_ref()
            .map(|binding| resolver.resolve_declared_binding(binding))
            .transpose()?,
        dependencies: crate::resource::UnexpandedDependencyFields {
            value_bindings: match &dependency_values {
                Some(values) => {
                    let mut bindings = HashSet::new();
                    for value in values.values() {
                        crate::deps::collect_dependencies(value, &mut bindings);
                    }
                    bindings.into_iter().collect()
                }
                None => resolve_dependency_bindings(&dependencies.value_bindings, resolver)?,
            },
            depends_on: resolved_depends_on,
        },
        module_source: Some(ModuleSource::expanded_module(
            &resolver.call_path.root().module_name,
            &resolver.call_path.root().instance,
            resolver.scope.clone(),
            resolver.call_path.clone(),
        )),
        quoted_string_attrs,
        authored_slots,
        declaration,
    })
}

fn expand_module_composition(
    composition: &crate::resource::AuthoredLiveComposition,
    root_call: &crate::resource::ExpandedCompositionCall,
    resolver: &ModuleScopeResolver<'_>,
    provider_context: crate::validation::typecheck::TypecheckProviderContext<'_>,
    judgements: &crate::parser::retained::ExpressionReport<AbsoluteBindingAddress>,
) -> Result<ModuleResolvedLiveComposition, ArgumentSubstitutionError> {
    let crate::resource::LiveComposition {
        id,
        signature,
        binding,
        dependency_bindings,
        module_name,
        instance,
        call_path,
        quoted_string_attrs,
        declaration,
    } = composition;
    let crate::resource::LiveCompositionSignature {
        arguments,
        attributes,
        pending_constraints,
    } = signature;

    let arguments = arguments
        .iter()
        .map(|(name, argument)| {
            let (declared_type, origin) = argument.metadata();
            let resolved = match argument.operand_ref() {
                StructuralOperandRef::Value(value) => {
                    let parameter = match value {
                        Value::Deferred(DeferredValue::Placeholder(
                            ParserPlaceholder::ModuleArgument {
                                name,
                                diagnostic: _,
                            },
                        )) => Some(name.as_str()),
                        Value::Deferred(DeferredValue::BindingRef { binding }) => {
                            Some(binding.as_str())
                        }
                        Value::Concrete(
                            ConcreteValue::String(_)
                            | ConcreteValue::EnumIdentifier(_)
                            | ConcreteValue::CanonicalEnum(_)
                            | ConcreteValue::Int(_)
                            | ConcreteValue::Float(_)
                            | ConcreteValue::Bool(_)
                            | ConcreteValue::Duration(_)
                            | ConcreteValue::List(_)
                            | ConcreteValue::StringList(_)
                            | ConcreteValue::Map(_),
                        )
                        | Value::Deferred(
                            DeferredValue::ModuleIf(_)
                            | DeferredValue::ResourceRef { path: _ }
                            | DeferredValue::Coalesce {
                                value: _,
                                default: _,
                            }
                            | DeferredValue::IntegerArithmetic(_)
                            | DeferredValue::Interpolation(_)
                            | DeferredValue::FunctionCall {
                                name: _,
                                args: _,
                                source_line: _,
                            }
                            | DeferredValue::ResolvedFunctionCall {
                                function: _,
                                functions: _,
                                args: _,
                                source_line: _,
                            }
                            | DeferredValue::Unavailable {
                                name: _,
                                args: _,
                                reason: _,
                                source_line: _,
                            }
                            | DeferredValue::Access(_)
                            | DeferredValue::Secret(_)
                            | DeferredValue::ProviderFunction(_)
                            | DeferredValue::Unknown(_)
                            | DeferredValue::Placeholder(
                                ParserPlaceholder::FnParam { name: _ }
                                | ParserPlaceholder::FnLocal { name: _ }
                                | ParserPlaceholder::Loop(LoopSlot::Key)
                                | ParserPlaceholder::Loop(LoopSlot::Index)
                                | ParserPlaceholder::Loop(LoopSlot::Value)
                                | ParserPlaceholder::EmptyInterpolation { source: _ },
                            ),
                        ) => None,
                        crate::resource::Value::Reference(never)
                        | crate::resource::Value::Conversion(never) => match *never {},
                    };
                    let forwarded_handle = parameter
                        .and_then(|parameter| {
                            resolver
                                .arguments
                                .arguments
                                .get(parameter)
                                .map(|argument| (parameter, argument))
                        })
                        .and_then(|(parameter, argument)| match argument.value_ref() {
                            StructuralOperandRef::Handle {
                                handle,
                                access_base,
                            } => Some((parameter, handle, access_base)),
                            StructuralOperandRef::Value(_)
                            | StructuralOperandRef::Parameter {
                                name: _,
                                access_base: _,
                            } => None,
                        });
                    match forwarded_handle {
                        Some((parameter, handle, access_base)) => {
                            crate::resource::LiveCompositionArgument::from_handle_with_static_type(
                                crate::resource::PublicValue::admit(access_base.clone())?,
                                declared_type.clone(),
                                handle.clone().with_alias(parameter),
                                origin,
                            )
                        }
                        None => crate::resource::LiveCompositionArgument::from_value(
                            crate::resource::PublicValue::admit(resolve_plain_module_value(
                                value, resolver,
                            )?)?,
                            declared_type.clone(),
                            origin,
                        ),
                    }
                }
                StructuralOperandRef::Handle {
                    handle,
                    access_base,
                } => crate::resource::LiveCompositionArgument::from_handle_with_static_type(
                    crate::resource::PublicValue::admit(resolver.resolve_plain_value(
                        access_base,
                        ArgumentSubstitutionPosition::AccessBase,
                    )?)?,
                    declared_type.clone(),
                    resolver.resolve_structural_handle(handle)?,
                    origin,
                ),
                StructuralOperandRef::Parameter {
                    name: parameter, ..
                } => {
                    let substituted = resolver
                        .arguments
                        .arguments
                        .get(parameter)
                        .ok_or_else(|| resolver.unknown_binding(parameter))?;
                    match substituted.value_ref() {
                        StructuralOperandRef::Value(value) => {
                            crate::resource::LiveCompositionArgument::from_value(
                                crate::resource::PublicValue::admit(value.clone())?,
                                declared_type.clone(),
                                origin,
                            )
                        }
                        StructuralOperandRef::Handle {
                            handle,
                            access_base,
                        } => {
                            crate::resource::LiveCompositionArgument::from_handle_with_static_type(
                                crate::resource::PublicValue::admit(access_base.clone())?,
                                declared_type.clone(),
                                handle.clone().with_alias(parameter),
                                origin,
                            )
                        }
                        StructuralOperandRef::Parameter {
                            access_base: forwarded_access_base,
                            ..
                        } => crate::resource::LiveCompositionArgument::from_value(
                            crate::resource::PublicValue::admit(forwarded_access_base.clone())?,
                            declared_type.clone(),
                            origin,
                        ),
                    }
                }
            };
            let parameter = argument
                .forwarded_parameter()
                .or_else(|| match argument.value() {
                    Value::Deferred(DeferredValue::BindingRef { binding }) => {
                        Some(binding.as_str())
                    }
                    _ => None,
                });
            let evidence =
                if let Some(location) = call_path.immediate().id.argument_value_location(name) {
                    judgements.expression(location)
                } else if let Some(parameter) = parameter {
                    judgements.parameter(parameter)
                } else {
                    Err(crate::parser::retained::MissingEvidence::new(format!(
                        "composition argument {name}",
                    )))
                }
                .map_err(|error| ArgumentSubstitutionError::Evaluation {
                    source_file: None,
                    line: resolver.arguments.default_line,
                    message: error.to_string().into(),
                    parse_error: None,
                })?;
            check_composition_argument_type(
                name,
                &resolved,
                evidence,
                provider_context,
                resolver.arguments.default_line,
            )?;
            Ok((name.clone(), resolved))
        })
        .collect::<Result<IndexMap<_, _>, ArgumentSubstitutionError>>()?;

    let attributes = attributes
        .iter()
        .map(|(name, attribute)| {
            Ok((
                name.clone(),
                attribute.try_map_value(|value| resolve_plain_module_value(value, resolver))?,
            ))
        })
        .collect::<Result<IndexMap<_, _>, ArgumentSubstitutionError>>()?;

    let pending_constraints = pending_constraints
        .iter()
        .map(|constraint| {
            Ok(
                constraint.with_expression(resolve_module_constraint_expression(
                    &constraint.expression,
                    resolver,
                )?),
            )
        })
        .collect::<Result<Vec<_>, ArgumentSubstitutionError>>()?;

    for call in call_path.calls() {
        if let Some(binding) = &call.binding {
            resolver.resolve_declared_binding(binding)?;
        }
    }
    let mut call_path = call_path
        .clone()
        .resolve_bindings(&mut |binding| resolver.scope.resolve(binding));
    for call in call_path.calls_mut() {
        call.instance = prefix_resource_identity(resolver.scope.key(), &call.instance);
    }
    call_path = call_path.prepend(root_call.clone());

    Ok(crate::resource::LiveComposition {
        id: id.instantiate_with_identity(ResourceIdentity::new(prefix_resource_identity(
            resolver.scope.key(),
            id.identity_str(),
        ))),
        signature: crate::resource::LiveCompositionSignature {
            arguments,
            attributes,
            pending_constraints,
        },
        binding: binding
            .as_ref()
            .map(|binding| resolver.resolve_declared_binding(binding))
            .transpose()?,
        dependency_bindings: resolve_dependency_bindings(dependency_bindings, resolver)?,
        module_name: module_name.clone(),
        instance: prefix_resource_identity(resolver.scope.key(), instance),
        call_path,
        quoted_string_attrs: quoted_string_attrs.clone(),
        declaration: declaration.clone(),
    })
}

/// Re-evaluate a nested composition after its outer caller has supplied the
/// arguments that were unavailable during the nested module's first
/// expansion.
fn settle_prefixed_composition_constraints(
    composition: &mut ModuleResolvedLiveComposition,
    record_outcomes: bool,
) -> Result<Option<ModuleCallConstraintReport>, ModuleError> {
    if composition.signature.pending_constraints.is_empty() {
        return Ok(None);
    }

    let argument_values = composition
        .signature
        .arguments
        .iter()
        .map(|(name, argument)| (name.clone(), argument.value().clone()))
        .collect::<HashMap<_, _>>();
    let constraints = std::mem::take(&mut composition.signature.pending_constraints);
    let evaluated =
        evaluate_module_constraints(ModuleConstraints::pending(&constraints), &argument_values);
    let mut pending = Vec::new();
    let mut outcomes = Vec::new();
    for evaluated in evaluated {
        let id = evaluated.constraint().id().clone();
        match evaluated.evaluation() {
            ConstraintEvaluation::Satisfied => outcomes.push(ResolvedModuleConstraintOutcome {
                id,
                status: ResolvedModuleConstraintStatus::Satisfied,
            }),
            ConstraintEvaluation::Pending => {
                outcomes.push(ResolvedModuleConstraintOutcome {
                    id,
                    status: ResolvedModuleConstraintStatus::Pending,
                });
                pending.push(evaluated.into_constraint());
            }
            ConstraintEvaluation::Violated(_) | ConstraintEvaluation::EvalError(_) => {
                let binding = composition.binding.as_ref().map(BindingAddress::as_str);
                if record_outcomes {
                    let diagnostic = evaluated
                        .module_diagnostic(
                            &composition.module_name,
                            &composition.instance,
                            binding,
                            Some(&composition.call_path.immediate().id),
                        )
                        .expect("concrete nested constraint outcome has a diagnostic");
                    outcomes.push(ResolvedModuleConstraintOutcome {
                        id,
                        status: ResolvedModuleConstraintStatus::Failed {
                            diagnostic: Box::new(diagnostic),
                            origin: ResolvedModuleConstraintOrigin::Call,
                        },
                    });
                } else {
                    return Err(evaluated
                        .module_error(
                            &composition.module_name,
                            &composition.instance,
                            binding,
                            Some(&composition.call_path.immediate().id),
                        )
                        .expect("concrete nested constraint outcome has a diagnostic"));
                }
            }
        }
    }
    composition.signature.pending_constraints = pending;
    if record_outcomes {
        Ok(Some(ModuleCallConstraintReport::new(
            crate::parser::ModuleCallDiagnosticSource {
                id: composition.call_path.immediate().id.clone(),
            },
            composition.instance.clone(),
            outcomes,
        )))
    } else {
        Ok(None)
    }
}

fn check_composition_argument_type<P: crate::resource::PlaceholderKind, B: BindingAddress>(
    parameter: &str,
    argument: &crate::resource::LiveCompositionArgument<P, B>,
    expression: &crate::parser::retained::JudgedExpr,
    config: crate::validation::typecheck::TypecheckProviderContext<'_>,
    line: usize,
) -> Result<(), ArgumentSubstitutionError> {
    let Some(declared_type) = argument.declared_type().known() else {
        return Ok(());
    };
    let Some(resolved_parameter) = crate::validation::resolve_parameter_type_for_check(
        declared_type,
        config.as_provider_context(),
    )
    .map_err(|error| ArgumentSubstitutionError::Evaluation {
        source_file: None,
        line,
        message: error.to_string().into(),
        parse_error: None,
    })?
    else {
        return Ok(());
    };

    if let StructuralOperandRef::Handle { handle, .. } = argument.operand_ref() {
        if let Err(error) = crate::validation::check_handle_sink(handle, &resolved_parameter) {
            return Err(ArgumentSubstitutionError::Evaluation {
                source_file: None,
                line,
                message: format!("parameter '{parameter}': {error}").into(),
                parse_error: None,
            });
        }
        return Ok(());
    }

    let source = match expression.type_projection() {
        crate::parser::retained::TypeProjection::Available(source) => source,
        crate::parser::retained::TypeProjection::NoProjection(_) => return Ok(()),
    };
    config
        .check(&resolved_parameter.as_type_expr(), argument.value(), source)
        .map_err(|mismatch| ArgumentSubstitutionError::Evaluation {
            source_file: None,
            line,
            message: format!("parameter '{parameter}': {mismatch}").into(),
            parse_error: None,
        })
}

fn resolve_module_constraint_expression(
    expression: &crate::parser::ValidateExpr<ParserPlaceholder, RelativeBindingName>,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<
    crate::parser::ValidateExpr<ParserPlaceholder, AbsoluteBindingAddress>,
    ArgumentSubstitutionError,
> {
    use crate::parser::ValidateExpr;

    Ok(match expression {
        ValidateExpr::Var(argument) => ValidateExpr::Var(argument.clone()),
        ValidateExpr::Access { argument, path } => ValidateExpr::Access {
            argument: argument.clone(),
            path: path.clone(),
        },
        ValidateExpr::BoundArgument {
            argument,
            operand,
            value,
        } => ValidateExpr::BoundArgument {
            argument: argument.clone(),
            operand: operand.clone(),
            value: resolve_plain_module_value(value, resolver)?,
        },
        ValidateExpr::Bool(value) => ValidateExpr::Bool(*value),
        ValidateExpr::Int(value) => ValidateExpr::Int(*value),
        ValidateExpr::Float(value) => ValidateExpr::Float(*value),
        ValidateExpr::Duration(value) => ValidateExpr::Duration(*value),
        ValidateExpr::String(value) => ValidateExpr::String(value.clone()),
        ValidateExpr::Null => ValidateExpr::Null,
        ValidateExpr::IntegerArithmetic {
            lhs,
            op,
            rhs,
            operator_span,
        } => ValidateExpr::IntegerArithmetic {
            lhs: Box::new(resolve_module_constraint_expression(lhs, resolver)?),
            op: *op,
            rhs: Box::new(resolve_module_constraint_expression(rhs, resolver)?),
            operator_span: operator_span.clone(),
        },
        ValidateExpr::Compare { lhs, op, rhs } => ValidateExpr::Compare {
            lhs: Box::new(resolve_module_constraint_expression(lhs, resolver)?),
            op: op.clone(),
            rhs: Box::new(resolve_module_constraint_expression(rhs, resolver)?),
        },
        ValidateExpr::And(lhs, rhs) => ValidateExpr::And(
            Box::new(resolve_module_constraint_expression(lhs, resolver)?),
            Box::new(resolve_module_constraint_expression(rhs, resolver)?),
        ),
        ValidateExpr::Or(lhs, rhs) => ValidateExpr::Or(
            Box::new(resolve_module_constraint_expression(lhs, resolver)?),
            Box::new(resolve_module_constraint_expression(rhs, resolver)?),
        ),
        ValidateExpr::Not(inner) => ValidateExpr::Not(Box::new(
            resolve_module_constraint_expression(inner, resolver)?,
        )),
        ValidateExpr::FunctionCall { name, args } => ValidateExpr::FunctionCall {
            name: name.clone(),
            args: args
                .iter()
                .map(|argument| resolve_module_constraint_expression(argument, resolver))
                .collect::<Result<_, _>>()?,
        },
    })
}

/// Resolve module argument values through the ordinary caller-aware scope,
/// then retain the admission result for the shared child expander.
fn admit_module_argument_loops(
    module: &ParsedFile,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<BTreeMap<usize, PreparedModuleForIterable>, ArgumentSubstitutionError> {
    let mut admitted = BTreeMap::new();
    for (index, deferred) in module.parsed_deferred_for_expressions().iter().enumerate() {
        let crate::parser::DeferredForTarget::Bound(target) = deferred.target() else {
            continue;
        };
        if !matches!(&deferred.body, DeferredForBody::Resource(_))
            || !matches!(&deferred.binding, crate::parser::ForBinding::Simple(_))
        {
            continue;
        }
        let (iterable, origin) = resolve_module_for_iterable(deferred, resolver)?.into_parts();
        let location = deferred
            .site()
            .iterable_location
            .expect("authored iterable");
        let classification = iterable
            .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
            .map_err(|error| {
                function_substitution_error(
                    ParseError::from_resolution(error.into(), deferred.line()),
                    deferred.line(),
                )
            })?
            .into_classification();
        let target = target
            .clone()
            .map_bindings(&mut |binding| resolver.scope.resolve(binding));
        let members = match crate::resource::admit_bound_for_addresses(
            &deferred.binding,
            &target,
            crate::resource::knowledge::ClassifiedRef::from(&classification),
            crate::resource::ForAddressMoment::Validation,
        ) {
            Ok(crate::resource::ForAddressAdmission::Admitted(members)) => Some(members),
            Ok(crate::resource::ForAddressAdmission::Defer(_))
            | Err(crate::resource::ForAdmissionFailure::Shape(_)) => None,
            Ok(crate::resource::ForAddressAdmission::Reject(error)) => {
                return Err(function_substitution_error(
                    ParseError::for_key(error, location),
                    deferred.line(),
                ));
            }
            Err(error @ crate::resource::ForAdmissionFailure::Knowledge(_)) => {
                return Err(function_substitution_error(
                    ParseError::for_admission_failure(error, location),
                    deferred.line(),
                ));
            }
        };
        admitted.insert(
            index,
            PreparedModuleForIterable {
                iterable: crate::resource::Substituted::new(iterable, origin),
                members,
            },
        );
    }
    Ok(admitted)
}

fn resolve_module_for_iterable(
    deferred: &ParsedDeferredForExpression<ParserPlaceholder, RelativeBindingName>,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<crate::resource::Substituted<ModuleResolvedValue>, ArgumentSubstitutionError> {
    // Retain undefined bare iterables for the source-owned finalization
    // diagnostic, which collects all such errors in the module.
    if matches!(
        deferred.parts().iterable_state,
        ParsedDeferredForIterableState::UndefinedIdentifier { name: _ }
    ) {
        substitute_module_value(&deferred.iterable, resolver.arguments.arguments, |value| {
            Ok(value.clone().resolve_module(resolver.scope))
        })
    } else {
        resolve_module_value(&deferred.iterable, resolver)
    }
}

fn expand_parsed_deferred_for_expression(
    deferred: &ParsedDeferredForExpression<ParserPlaceholder, RelativeBindingName>,
    resolved_iterable: Option<crate::resource::Substituted<ModuleResolvedValue>>,
    dependency_values: Option<&IndexMap<String, Value>>,
    module_call: &crate::resource::ExpandedCompositionCall,
    resolver: &ModuleScopeResolver<'_>,
) -> Result<
    ParsedDeferredForExpression<ParserPlaceholder, AbsoluteBindingAddress>,
    ArgumentSubstitutionError,
> {
    let crate::parser::ParsedDeferredForParts {
        location,
        span,
        header,
        target,
        iterable,
        iterable_state,
        binding,
        body,
    } = deferred.parts();
    let instance_identity = ResourceIdentity::try_from(resolver.scope.key().to_string())
        .expect("module instance prefix is non-empty");
    let legacy_parent = module_call
        .loop_origin()
        .map(|origin| origin.legacy_address().clone())
        .unwrap_or_else(|| LegacyLoopAddress::new(instance_identity.as_str()));
    let target = match target {
        crate::parser::DeferredForTarget::Bound(bound) => {
            let binding = resolver.resolve_declared_binding(bound.binding_address())?;
            crate::parser::DeferredForTarget::Bound(
                bound.clone().map_bindings(&mut |_relative| binding.clone()),
            )
        }
        crate::parser::DeferredForTarget::Unbound { template } => {
            let mut template = template.clone();
            template.prefix_for_module(&instance_identity, &legacy_parent);
            crate::parser::DeferredForTarget::Unbound { template }
        }
    };
    let iterable_state = if iterable_state.checks_scope()
        && crate::parser::contains_module_argument_matching(iterable, &mut |name| {
            resolver
                .arguments
                .arguments
                .get(name)
                .is_some_and(|argument| argument.forwarded_from_enclosing_parameter)
        }) {
        ParsedDeferredForIterableState::DependsOnEnclosingModuleArgument {
            value_keys_pending: iterable_state.value_keys_pending(),
        }
    } else {
        iterable_state.clone()
    };

    let iterable = match resolved_iterable {
        Some(iterable) => iterable,
        None => resolve_module_for_iterable(deferred, resolver)?,
    };
    let (iterable, iterable_origin) = iterable.into_parts();
    let mut body = match body {
        DeferredForBody::Resource(resource) => DeferredForBody::resource(
            expand_module_resource_with_identity(
                resource.as_resource(),
                dependency_values,
                &instance_identity,
                module_call,
                resolver,
            )
            .map_err(|error| error.with_declaration(&resource.as_resource().declaration))?,
        ),
        DeferredForBody::Read(data_source) => DeferredForBody::Read(Box::new(
            expand_module_data_source(data_source, dependency_values, resolver)?,
        )),
        DeferredForBody::ModuleCall(call) => {
            DeferredForBody::ModuleCall(resolve_nested_module_call(call, resolver)?)
        }
    };

    match &mut body {
        DeferredForBody::Resource(resource) => resource
            .directives_mut()
            .combine_loop_origin(&iterable_origin),
        DeferredForBody::Read(source) => source.directives.combine_loop_origin(&iterable_origin),
        DeferredForBody::ModuleCall(call) => call.combine_loop_argument_origin(&iterable_origin),
    }

    Ok(ParsedDeferredForExpression::from_location(
        (location.clone(), span, header.to_owned()),
        target,
        iterable,
        iterable_state,
        binding.clone(),
        body,
    ))
}

#[derive(Debug)]
pub(crate) enum ArgumentSubstitutionError {
    InsideSecret {
        source_file: Option<std::path::PathBuf>,
        line: usize,
    },
    Evaluation {
        source_file: Option<std::path::PathBuf>,
        line: usize,
        message: crate::resolver::ResolutionError,
        parse_error: Option<Box<ParseError>>,
    },
    Authored(crate::parser::Located<Box<ArgumentSubstitutionError>>),
}

#[derive(Debug)]
struct ArgumentSubstitutionDetails {
    source_file: Option<std::path::PathBuf>,
    line: usize,
    message: crate::resolver::ResolutionError,
    parse_error: Option<Box<ParseError>>,
}

impl crate::resource::InsideSecret for ArgumentSubstitutionError {
    fn inside_secret(self) -> Self {
        match self {
            Self::Evaluation {
                source_file,
                line,
                parse_error,
                ..
            } => match parse_error {
                Some(error) => Self::Evaluation {
                    source_file,
                    line,
                    message: crate::resolver::ResolutionError::InsideSecret {},
                    parse_error: Some(Box::new(error.inside_secret_at(line))),
                },
                None => Self::InsideSecret { source_file, line },
            },
            Self::Authored(finding) => {
                let (location, error) = finding.into_parts();
                Self::Authored(crate::parser::Located::new(
                    location,
                    Box::new((*error).inside_secret()),
                ))
            }
            error @ Self::InsideSecret { .. } => error,
        }
    }
}

impl ArgumentSubstitutionError {
    // Evaluation errors become analysis diagnostics after their owning syntax
    // is known. An operand's authored location takes precedence over an
    // enclosing call; locations never come from legacy file/line metadata.
    fn into_diagnostic(
        self,
        owner: &crate::parser::DeclarationLocation,
    ) -> crate::parser::Located<ArgumentSubstitutionDetails> {
        match self {
            Self::InsideSecret { source_file, line } => crate::parser::Located::new(
                owner.clone(),
                ArgumentSubstitutionDetails {
                    source_file,
                    line,
                    message: crate::resolver::ResolutionError::InsideSecret {},
                    parse_error: None,
                },
            ),
            Self::Evaluation {
                source_file,
                line,
                message,
                parse_error,
            } => crate::parser::Located::new(
                owner.clone(),
                ArgumentSubstitutionDetails {
                    source_file,
                    line,
                    message,
                    parse_error,
                },
            ),
            Self::Authored(finding) => {
                let (location, error) = finding.into_parts();
                error.into_diagnostic(&location)
            }
        }
    }

    fn with_declaration(self, declaration: &crate::parser::DeclarationProvenance) -> Self {
        match (self, declaration.location()) {
            (Self::InsideSecret { source_file, line }, Some(location)) => Self::Evaluation {
                source_file,
                line,
                message: crate::resolver::ResolutionError::InsideSecret {},
                parse_error: Some(Box::new(ParseError::AtElement(Box::new(
                    crate::parser::Located::new(
                        location.clone(),
                        ParseError::Leaf(ParseErrorLeaf::InsideSecret { line }),
                    ),
                )))),
            },
            (error, _) => error,
        }
    }

    fn with_optional_source_file(self, source_file: Option<&std::path::Path>) -> Self {
        match source_file {
            Some(source_file) => self.with_source_file(source_file),
            None => self,
        }
    }

    pub(crate) fn with_source_file(self, file: &std::path::Path) -> Self {
        match self {
            Self::InsideSecret { source_file, line } => Self::InsideSecret {
                source_file: source_file.or_else(|| Some(file.to_path_buf())),
                line,
            },
            Self::Evaluation {
                source_file,
                line,
                message,
                parse_error,
            } => Self::Evaluation {
                source_file: source_file.or_else(|| Some(file.to_path_buf())),
                line,
                message,
                parse_error: parse_error.map(|error| {
                    Box::new(if error.source_file().is_some() {
                        *error
                    } else {
                        error.in_file(file.to_path_buf())
                    })
                }),
            },
            Self::Authored(finding) => {
                let (location, error) = finding.into_parts();
                Self::Authored(crate::parser::Located::new(
                    location,
                    Box::new(error.with_source_file(file)),
                ))
            }
        }
    }
}

/// Substitute arguments references with actual values.
///
/// Argument parameter names are registered as typed `ModuleArgument`
/// placeholders in the parser. Postfix access stays an
/// [`Value::Deferred(DeferredValue::Access)`] rooted at that placeholder until
/// caller values are substituted. BindingRef/ResourceRef substitution remains
/// for pre-expanded or hand-constructed AST values.
#[cfg(test)]
pub(super) fn substitute_arguments(
    value: &Value,
    arguments: &HashMap<String, Value>,
) -> Result<Value, ArgumentSubstitutionError> {
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |config| {
            let arguments = arguments
                .iter()
                .map(|(name, value)| {
                    (
                        name.clone(),
                        ResolvedArgument {
                            argument: ModuleArgument::new(
                                crate::resource::PublicValue::admit(value.clone()).unwrap(),
                            ),
                            origin: ArgumentOrigin::Defaulted,
                            caller_reference: None,
                            forwarded_from_enclosing_parameter: false,
                        },
                    )
                })
                .collect::<HashMap<_, _>>();
            let substituted = substitute_arguments_with_position(
                value,
                ArgumentSubstitutions {
                    arguments: &arguments,
                    default_line: 1,
                    caller_source_file: std::path::Path::new("test.crn"),
                    binding_index: None,
                    config,
                },
                ArgumentSubstitutionPosition::Value,
            )?;
            select_authored_module_ifs_for_test(&substituted, config)
        },
    )
}

#[cfg(test)]
fn select_authored_module_ifs_for_test(
    value: &Value,
    config: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
) -> Result<Value, ArgumentSubstitutionError> {
    crate::value_walk::select_authored_module_ifs(value, config)
}

fn substitute_arguments_with_position<B: BindingAddress>(
    value: &crate::resource::Value<ParserPlaceholder, B>,
    arguments: ArgumentSubstitutions<'_, B>,
    position: ArgumentSubstitutionPosition,
) -> Result<crate::resource::Value<ParserPlaceholder, B>, ArgumentSubstitutionError> {
    crate::value_walk::substitute_module_arguments(value, arguments, position)
}

/// Compute the instance prefix for a module call. Named calls use the
/// binding name; anonymous calls get `<module>_<16hex>` where the hex is a
/// SimHash of the call's module name + flattened arguments.
///
/// SimHash is locality-sensitive, so editing one argument flips only a few
/// bits — `reconcile_anonymous_module_instances` can then find the matching
/// state entry by Hamming distance and preserve the resource address across
/// argument edits.
pub fn instance_prefix_for_call(call: &ModuleCall) -> String {
    use std::collections::BTreeMap;

    if let Some(name) = &call.binding_name {
        return name.to_string();
    }

    #[cfg(feature = "test-utils")]
    let _recording_context = crate::identity_recording::module_context(call.id());
    let mut features: BTreeMap<String, String> = BTreeMap::new();
    features.insert("_module".to_string(), call.module_name.clone());
    for (k, v) in call.arguments() {
        crate::identifier::flatten_value_for_simhash(k, v.walker_value(), &mut features);
    }
    let simhash = crate::identifier::compute_simhash(&features);
    format!("{}_{:016x}", call.module_name, simhash)
}

/// Split a module-instance prefix into `(module_name, simhash)` when the
/// tail looks like a 16-hex SimHash. Returns `None` for non-synthetic prefixes
/// (user-written binding names, pre-SimHash state formats, etc.).
pub(crate) fn parse_synthetic_instance_prefix(prefix: &str) -> Option<(&str, SimHash)> {
    let (module, hex) = prefix.rsplit_once('_')?;
    let simhash = SimHash::parse_16_hex(hex)?;
    if module.is_empty() {
        return None;
    }
    Some((module, simhash))
}

/// Split a resource name into `(instance_prefix, rest)` at the first `.`, or
/// return `None` if it has no dot (no module instance prefix at all).
pub(crate) fn split_instance_prefix(name: &str) -> Option<(&str, &str)> {
    name.split_once('.')
}

/// Resource types whose state-block claims were visible to the reconciler.
/// Created only by the reconciler. Callers need this scope because loops over
/// module arguments are still unexpanded, so claims on types found only in
/// those loops do not end the rematch.
#[derive(Debug)]
pub struct ModuleRematchScope {
    claim_visible_types: HashSet<(String, String)>,
}

impl ModuleRematchScope {
    pub(crate) fn claim_from_ends_rematch(&self, row: &ResolvedResourceId) -> bool {
        self.claim_visible_types
            .contains(&(row.provider().to_owned(), row.resource_type().to_owned()))
    }
}

/// Reconcile anonymous module-instance prefixes with existing state.
///
/// When a user edits an argument of an anonymous module call, its SimHash
/// prefix shifts a few bits. The expanded resources therefore live under a
/// new address (e.g. `thing_ab12….role` → `thing_cd34….role`) and would
/// otherwise look like destroy + create to the differ. This pass detects the
/// case by Hamming-distance matching: for each current DSL instance prefix
/// whose address is absent from state, find a state-only prefix for the same
/// module within `SIMHASH_HAMMING_THRESHOLD` bits; if exactly one candidate
/// qualifies, rewrite managed state identities and then traverse the complete
/// finalized file to move composition identities and every absolute binding
/// slot together to the same state-backed address.
///
/// `find_state_names_by_type` returns every state resource name for a given
/// `(provider, resource_type)` — the reconciler uses them to discover which
/// instance prefixes already exist in state.
pub fn reconcile_anonymous_module_instances<E, P, T>(
    file: &mut crate::parser::File<
        E,
        P,
        T,
        crate::parser::ResolvedDeferredForPhase<P, T, AbsoluteBindingAddress>,
        AbsoluteBindingAddress,
    >,
    find_state_names_by_type: &dyn Fn(&str, &str) -> Vec<String>,
    claims: &crate::identifier::StateBlockClaims,
) -> ModuleRematchScope
where
    P: PlaceholderKind,
    T: PlaceholderKind,
    E: crate::parser::ExportParamLike<P, AbsoluteBindingAddress>,
{
    use std::collections::{HashMap, HashSet};

    // Collect current (provider, resource_type) pairs that appear in the
    // expanded DSL — we'll query state for matching entries.
    let mut scope = ModuleRematchScope {
        claim_visible_types: HashSet::new(),
    };
    for r in &file.resources {
        let Some(identity) = r.id.identity_str() else {
            continue;
        };
        if split_instance_prefix(identity).is_none() {
            continue;
        }
        scope
            .claim_visible_types
            .insert((r.id.provider.clone(), r.id.resource_type.clone()));
    }

    if scope.claim_visible_types.is_empty() {
        return scope;
    }

    // Current DSL synthetic prefixes per module — only one entry per
    // distinct prefix (a multi-resource module instance shares one prefix
    // across all of its resources).
    let mut current_synthetic_by_module: HashMap<String, HashSet<SimHash>> = HashMap::new();
    let mut claimed_current_by_module: HashMap<String, HashSet<SimHash>> = HashMap::new();
    for r in &file.resources {
        let Some(identity) = r.id.identity_str() else {
            continue;
        };
        let Some((prefix, _)) = split_instance_prefix(identity) else {
            continue;
        };
        let Some((module, simhash)) = parse_synthetic_instance_prefix(prefix) else {
            continue;
        };
        current_synthetic_by_module
            .entry(module.to_string())
            .or_default()
            .insert(simhash);
        if claims.claims_to(&r.id) {
            claimed_current_by_module
                .entry(module.to_string())
                .or_default()
                .insert(simhash);
        }
    }

    // State synthetic prefixes per module. Use a set so a multi-resource
    // module instance — which contributes one state entry per resource
    // type, all under the same prefix — collapses to one candidate. With a
    // Vec the same hash would appear N times and the Hamming-distance
    // search below would mistake duplicates for ambiguous candidates and
    // refuse to remap (#2211).
    let mut state_synthetic_by_module: HashMap<String, HashSet<SimHash>> = HashMap::new();
    let mut claimed_state_by_module: HashMap<String, HashSet<SimHash>> = HashMap::new();

    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: state prefixes are unioned into keyed sets
    for (provider, resource_type) in &scope.claim_visible_types {
        let state_names = claims.screen_entries(
            provider,
            resource_type,
            find_state_names_by_type(provider, resource_type),
            |name| name,
        );
        for name in state_names.all() {
            let Some((prefix, _)) = split_instance_prefix(name) else {
                continue;
            };
            let Some((module, simhash)) = parse_synthetic_instance_prefix(prefix) else {
                continue;
            };
            state_synthetic_by_module
                .entry(module.to_string())
                .or_default()
                .insert(simhash);
        }
        for name in state_names.claimed() {
            let Some((prefix, _)) = split_instance_prefix(name) else {
                continue;
            };
            let Some((module, simhash)) = parse_synthetic_instance_prefix(prefix) else {
                continue;
            };
            claimed_state_by_module
                .entry(module.to_string())
                .or_default()
                .insert(simhash);
        }
    }

    // For each current DSL prefix that has no matching state prefix, find the
    // closest orphan state prefix for the same module. Candidate state hashes
    // exclude any prefix already used by a current DSL instance — without
    // that filter, two distinct anonymous calls could collapse onto the same
    // state entry when only one of them existed before.
    let mut prefix_remap: HashMap<(String, SimHash), SimHash> = HashMap::new();
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: each module produces independent prefix-remap keys
    for (module, current_hashes) in &current_synthetic_by_module {
        let Some(state_hashes) = state_synthetic_by_module.get(module) else {
            continue;
        };
        let orphan_state_hashes: Vec<SimHash> = state_hashes
            .iter()
            .copied()
            .filter(|h| !current_hashes.contains(h))
            .filter(|h| {
                !claimed_state_by_module
                    .get(module)
                    .is_some_and(|hashes| hashes.contains(h))
            })
            .collect();
        if orphan_state_hashes.is_empty() {
            continue;
        }
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: distinct current hashes produce distinct keys; equal-distance candidates are rejected
        for current_hash in current_hashes {
            if state_hashes.contains(current_hash) {
                continue;
            }
            if claimed_current_by_module
                .get(module)
                .is_some_and(|hashes| hashes.contains(current_hash))
            {
                continue;
            }
            if let Some(state_hash) = crate::identifier::closest_unique_simhash_match(
                *current_hash,
                orphan_state_hashes.iter().copied(),
                |h| h,
            ) {
                prefix_remap.insert((module.clone(), *current_hash), state_hash);
            }
        }
    }

    if prefix_remap.is_empty() {
        return scope;
    }

    // State-row identities retain their existing provenance transition.
    // Composition identities and references move together in the exhaustive
    // file traversal below, through the same binding mapper.
    for r in &mut file.resources {
        let Some(identity) = r.id.identity_str() else {
            continue;
        };
        let Some((prefix, rest)) = split_instance_prefix(identity) else {
            continue;
        };
        let Some((module, simhash)) = parse_synthetic_instance_prefix(prefix) else {
            continue;
        };
        if let Some(&target) = prefix_remap.get(&(module.to_string(), simhash)) {
            let old_prefix = prefix.to_string();
            let new_prefix = format!("{}_{:016x}", module, target);
            let new_name = format!("{}.{}", new_prefix, rest);
            r.id.set_identity(ResourceIdentity::new(new_name));
            r.loop_provenance.remap_identity_prefix(
                &ResourceIdentity::new(old_prefix.clone()),
                &ResourceIdentity::new(new_prefix.clone()),
            );
            if let Some(crate::resource::ModuleSource::Module(module)) = &r.module_source {
                r.module_source = Some(crate::resource::ModuleSource::expanded_module(
                    module.name(),
                    new_prefix.clone(),
                    module
                        .identity_scope()
                        .remap_prefix(&old_prefix, &new_prefix),
                    module.module_call_path().clone(),
                ));
            }
        }
    }

    for data_source in &mut file.data_sources {
        let Some(identity) = data_source.id.identity_str() else {
            continue;
        };
        let Some((prefix, rest)) = split_instance_prefix(identity) else {
            continue;
        };
        let Some((module_name, simhash)) = parse_synthetic_instance_prefix(prefix) else {
            continue;
        };
        if let Some(&target) = prefix_remap.get(&(module_name.to_string(), simhash)) {
            let old_prefix = prefix.to_string();
            let new_prefix = format!("{}_{:016x}", module_name, target);
            data_source
                .id
                .set_identity(ResourceIdentity::new(format!("{}.{}", new_prefix, rest)));
            if let Some(crate::resource::ModuleSource::Module(module)) = &data_source.module_source
            {
                data_source.module_source = Some(crate::resource::ModuleSource::expanded_module(
                    module.name(),
                    new_prefix.clone(),
                    module
                        .identity_scope()
                        .remap_prefix(&old_prefix, &new_prefix),
                    module.module_call_path().clone(),
                ));
            }
        }
    }

    let mut remap_binding = |binding: &AbsoluteBindingAddress| {
        rewrite_binding_prefix(binding, &prefix_remap).unwrap_or_else(|| binding.clone())
    };
    file.map_absolute_bindings(&mut remap_binding);
    scope
}

fn rewrite_binding_prefix(
    binding: &crate::resource::AbsoluteBindingAddress,
    remap: &std::collections::HashMap<(String, SimHash), SimHash>,
) -> Option<crate::resource::AbsoluteBindingAddress> {
    let prefix = split_instance_prefix(binding.as_str())
        .map_or(binding.as_str(), |(prefix, _suffix)| prefix);
    let (module, simhash) = parse_synthetic_instance_prefix(prefix)?;
    let target = remap.get(&(module.to_string(), simhash))?;
    let new_prefix = format!("{}_{:016x}", module, target);
    binding.remap_instance_prefix(prefix, &new_prefix)
}

impl From<crate::resource::SecretInPublicPosition> for ArgumentSubstitutionError {
    fn from(error: crate::resource::SecretInPublicPosition) -> Self {
        Self::Evaluation {
            source_file: None,
            line: 0,
            message: error.into(),
            parse_error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_module_prefix_reconciliation_accepts_non_identifier_tail() {
        let old = crate::identifier::compute_simhash(&std::collections::BTreeMap::from([(
            "argument",
            "old".to_string(),
        )]));
        let new = old.with_flipped_mask_for_test(1);
        let prefix = format!("child_{old:016x}");
        let binding = crate::resource::RootScope::new()
            .resolve(RelativeBindingName::new(format!("{prefix}.my-name")));
        assert_eq!(
            split_instance_prefix(binding.as_str()),
            Some((prefix.as_str(), "my-name"))
        );
        let remap = HashMap::from([(("child".to_string(), old), new)]);
        assert_eq!(
            rewrite_binding_prefix(&binding, &remap).unwrap().as_str(),
            format!("child_{new:016x}.my-name")
        );
    }

    #[test]
    fn r5_selected_if_canonicalizes_enclosing_interpolation() {
        let value = Value::Deferred(crate::resource::DeferredValue::Interpolation(vec![
            crate::resource::InterpolationPart::Literal("prefix-".into()),
            crate::resource::InterpolationPart::Expr(Value::Deferred(
                crate::resource::DeferredValue::ModuleIf(Box::new(
                    crate::parser::DeferredValueIf::new(
                        DeferredIfCondition::new(
                            Value::Concrete(ConcreteValue::Bool(true)),
                            "module.crn".into(),
                            1,
                        ),
                        Value::Concrete(ConcreteValue::String("a".into())),
                        Value::Concrete(ConcreteValue::String("b".into())),
                    ),
                )),
            )),
        ]));
        let value = value.resolve_root(&crate::resource::RootScope::new());
        crate::assert_differ_eq!(
            crate::value_walk::select_expanded_module_ifs_with_conditions(&value)
                .unwrap()
                .0,
            ModuleResolvedValue::Concrete(ConcreteValue::String("prefix-a".into()))
        );
    }

    #[test]
    fn r5_module_if_access_branches_inherit_handle_position() {
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        crate::validation::deferred_types::with_session_for_test(&config, |session| {
            let parameter = Value::Deferred(DeferredValue::Placeholder(
                ParserPlaceholder::ModuleArgument {
                    name: "p".into(),
                    diagnostic: Default::default(),
                },
            ));
            let value = crate::resource::apply_postfix_access(
                Value::Deferred(DeferredValue::ModuleIf(Box::new(
                    crate::parser::DeferredValueIf::new(
                        DeferredIfCondition::new(
                            Value::Concrete(ConcreteValue::Bool(true)),
                            "module.crn".into(),
                            7,
                        ),
                        parameter,
                        Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                            "field".into(),
                            Value::Concrete(ConcreteValue::String("other".into())),
                        )]))),
                    ),
                ))),
                PathSegment::Field {
                    name: "field".into(),
                },
                7,
                AccessMissPolicy::Error,
            )
            .unwrap();
            let arguments = HashMap::from([(
                "p".into(),
                ResolvedArgument {
                    argument: ModuleArgument::from_handle(
                        crate::eval_value::UnexpandedStructuralHandle::new(
                            crate::eval_value::UnexpandedStructuralHandleKind::Resource(
                                crate::parser::ResourceTypePath::new("mock", "test.resource"),
                            ),
                            "source",
                        ),
                    ),
                    origin: ArgumentOrigin::Defaulted,
                    caller_reference: None,
                    forwarded_from_enclosing_parameter: false,
                },
            )]);
            let substituted = substitute_arguments_with_position(
                &value,
                ArgumentSubstitutions {
                    arguments: &arguments,
                    default_line: 7,
                    caller_source_file: std::path::Path::new("caller.crn"),
                    binding_index: None,
                    config: session,
                },
                ArgumentSubstitutionPosition::Value,
            )
            .unwrap();
            let selected = crate::value_walk::select_expanded_module_ifs_with_conditions(
                &substituted.resolve_root(&crate::resource::RootScope::new()),
            )
            .unwrap()
            .0;
            assert!(
                matches!(&selected, crate::resource::Value::Deferred(crate::resource::DeferredValue::ResourceRef { path }) if path.binding() == "source" && path.attribute() == "field"),
                "{selected:?}"
            );
        });
    }

    #[test]
    fn secret_origin_4275_module_walkers_normalize_secret_depth() {
        use crate::resource::{DeferredValue, Value};
        let value: ModuleResolvedValue =
            crate::resource::Value::Deferred(crate::resource::DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(crate::resource::Value::Deferred(
                    DeferredValue::Secret(crate::resource::SecretPayload::from_observation(
                        Value::Concrete(ConcreteValue::String("private-depth".into())),
                    )),
                )),
            ));
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for result in [
            crate::value_walk::select_expanded_module_ifs_with_conditions(&value)
                .unwrap()
                .0,
            crate::validation::deferred_types::with_session_for_test(&config, |session| {
                evaluate_expanded_module_functions(&value, session)
            })
            .unwrap(),
        ] {
            let Value::Deferred(DeferredValue::Secret(inner)) = result else {
                panic!("expected secret")
            };
            assert!(matches!(
                inner.value().expose_plaintext(),
                Value::Concrete(ConcreteValue::String(_))
            ));
        }
    }

    #[test]
    fn composition_substitution_checks_deferred_interpolation() {
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::parse_and_resolve(
            "let src = mock.test.Source {}\nlet result = \"${src.name}\"",
        )
        .unwrap();
        let argument = crate::resource::AuthoredLiveCompositionArgument::from_value(
            crate::resource::PublicValue::admit(parsed.variables["result"].as_value().clone())
                .unwrap(),
            crate::validation::resolve_consumer_static_type_for_signature(
                &crate::parser::TypeExpr::Int,
                &config,
            ),
            crate::parser::ArgumentOrigin::Defaulted,
        );
        let evidence = parsed
            .expression_report()
            .binding(&RelativeBindingName::new("result"))
            .unwrap();
        let result = check_composition_argument_type(
            "n",
            &argument,
            evidence,
            crate::validation::typecheck::TypecheckProviderContext::for_parser(&config),
            1,
        );
        assert!(
            result.is_err(),
            "substitution admitted deferred interpolation to Int"
        );
    }

    #[test]
    fn default_iterable_origin_is_retained_by_loop_module_call_arguments() {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                let config =
                    crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
                let module = crate::parser::parse_file(
                    "arguments { flags: list(Bool) = [false] }\nlet inner = use { source = '../inner' }\nlet children = for (_, flag) in flags { inner { protect = flag literal = false } }\n",
                    std::path::Path::new("outer/main.crn"),
                    &config,
                ).unwrap();
                let caller = crate::parser::parse_file(
                    "let instance = outer {}\n",
                    std::path::Path::new("call.crn"),
                    &config,
                )
                .unwrap();
                let call = &caller.module_calls[0];
                let expanded_call = call.clone().resolve_bindings(&mut |binding| {
                    crate::resource::RootScope::new().resolve(binding)
                });
                let mut resolver = ModuleResolver::new(
                    &crate::paths::ResolvedPath::new(std::path::Path::new(".")).unwrap(),
                    session,
                    crate::config_loader::ParsedRootDirectory::from_parsed_for_test(
                        crate::parser::ParsedFile::default(),
                    )
                    .module_resolution_context(),
                );
                resolver.insert_module_for_test("outer".to_string(), module);
                resolver
                    .module_paths
                    .insert("outer".to_string(), "./outer".to_string());
                // Inspect the typed contribution before finalization rejects replaying
                // a deferred ModuleCall body. Its argument must already retain origin.
                let expanded = resolver
                    .expand_module_call_inner(
                        call,
                        &expanded_call,
                        "instance",
                        None,
                        None,
                        ModuleExpansionSource::imported(&HashMap::new(), &SecretUses::default()),
                    )
                    .unwrap();
                let DeferredForBody::ModuleCall(call) =
                    expanded.parsed_deferred_for_expressions()[0].body()
                else {
                    panic!("expected module-call loop body");
                };
                assert!(
                    matches!(
                        call.argument("protect").unwrap().value_origin,
                        crate::resource::ArgumentValueOrigin::Defaulted(_)
                    ),
                    "loop argument must retain the iterable default"
                );
                assert!(
                    matches!(
                        call.argument("literal").unwrap().value_origin,
                        crate::resource::ArgumentValueOrigin::Explicit
                    ),
                    "a literal argument must not inherit the iterable origin"
                );
            },
        );
    }

    #[test]
    fn bound_deferred_target_prefix_matches_instance_prefix_spelling() {
        let target = crate::parser::BoundDeferredTarget::new(RelativeBindingName::new("children"))
            .expect("fixture target is valid");
        for prefix in ["root", "root.branch[0].leaf"] {
            let scope = ModuleInstanceScope::for_call("module", Some(prefix), prefix);
            let resolved = target
                .clone()
                .map_bindings(&mut |binding| scope.resolve(binding));
            assert_eq!(resolved.binding(), format!("{prefix}.children"));
            assert_eq!(
                resolved.template_address().to_string(),
                format!("{prefix}.children[?]")
            );
        }
    }

    #[test]
    fn anonymous_module_reconcile_remaps_loop_current_prefix_only() {
        let seed = crate::parser::parse_file(
            "for value in ['one'] {\n  mock.test.Leaf { value = value }\n}\n",
            std::path::Path::new("root.crn"),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("loop fixture parses")
        .resources
        .remove(0);
        let origin = seed
            .loop_provenance
            .direct_origin()
            .expect("loop origin")
            .clone();
        let current_hash =
            crate::identifier::compute_simhash(&std::collections::BTreeMap::from([(
                "argument",
                "current".to_string(),
            )]));
        let state_hash = current_hash.with_flipped_mask_for_test(1);
        let current_prefix = format!("web_{current_hash:016x}");
        let state_prefix = format!("web_{state_hash:016x}");
        let mut resource: crate::resource::Resource<
            ModuleSource,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        > = crate::resource::Resource::with_provider(
            "mock",
            "test.Leaf",
            ResourceIdentity::new(format!("{current_prefix}.leaf")),
            None,
        );
        let mut provenance = crate::resource::LoopProvenance::default();
        provenance.push_module_prefix(crate::resource::LoopModulePrefixOrigin::new(
            origin,
            ResourceIdentity::new(current_prefix.clone()),
        ));
        resource.loop_provenance = provenance;
        let mut file = crate::parser::ModuleResolvedParsedFile {
            resources: vec![resource],
            ..Default::default()
        };

        reconcile_anonymous_module_instances(
            &mut file,
            &|_, _| vec![format!("{state_prefix}.leaf")],
            &crate::identifier::StateBlockClaims::empty(),
        );

        let expected_name = format!("{state_prefix}.leaf");
        assert_eq!(
            file.resources[0].id.identity_str(),
            Some(expected_name.as_str())
        );
        let [module_prefix] = file.resources[0].loop_provenance.module_prefixes() else {
            panic!("module prefix provenance retained");
        };
        assert_eq!(module_prefix.current_prefix().as_str(), state_prefix);
        assert_eq!(
            module_prefix.legacy_prefix().exact_state_name(),
            "_for0[0]",
            "legacy migration oracle must not follow current SimHash reconciliation",
        );
    }

    #[test]
    fn anonymous_module_reconcile_remaps_current_prefixed_direct_legacy_address() {
        let seed = crate::parser::parse_file(
            "for value in ['one'] {\n  mock.test.Leaf { value = value }\n}\n",
            std::path::Path::new("module/loop.crn"),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("loop fixture parses")
        .resources
        .remove(0);
        let mut direct = seed
            .loop_provenance
            .direct_origin()
            .expect("loop origin")
            .clone();
        let current_hash =
            crate::identifier::compute_simhash(&std::collections::BTreeMap::from([(
                "argument",
                "current".to_string(),
            )]));
        let state_hash = current_hash.with_flipped_mask_for_test(1);
        let current_prefix = format!("web_{current_hash:016x}");
        let state_prefix = format!("web_{state_hash:016x}");
        direct.prefix_legacy(&ResourceIdentity::new(current_prefix.clone()));

        let mut resource: crate::resource::Resource<
            ModuleSource,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        > = crate::resource::Resource::with_provider(
            "mock",
            "test.Leaf",
            ResourceIdentity::new(format!("{current_prefix}.leaf")),
            None,
        );
        resource.loop_provenance = crate::resource::LoopProvenance::direct(direct);
        let mut file = crate::parser::ModuleResolvedParsedFile {
            resources: vec![resource],
            ..Default::default()
        };

        reconcile_anonymous_module_instances(
            &mut file,
            &|_, _| vec![format!("{state_prefix}.leaf")],
            &crate::identifier::StateBlockClaims::empty(),
        );

        let expected_name = format!("{state_prefix}.leaf");
        assert_eq!(
            file.resources[0].id.identity_str(),
            Some(expected_name.as_str())
        );
        assert_eq!(
            file.resources[0]
                .loop_provenance
                .direct_origin()
                .expect("direct origin retained")
                .legacy_address()
                .exact_state_name(),
            format!("{state_prefix}._for0[0]"),
            "legacy migration candidates derived from an anonymous module prefix must move with reconciliation",
        );
    }
    fn dependency_scope_fixture<T>(run: impl FnOnce(&ModuleScopeResolver<'_>) -> T) -> T {
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                use crate::resource::{CompositionCall, CompositionCallPath, RootScope};
                let scope = ModuleInstanceScope::for_call(
                    "registry",
                    Some("registry_publish"),
                    "registry_publish",
                );
                let local_bindings = ["consumer", "target", "roles", "caller"]
                    .into_iter()
                    .map(RelativeBindingName::new)
                    .collect();
                let root = RootScope::new();
                let arguments = ["module_argument", "outer_binding"]
                    .into_iter()
                    .map(|name| {
                        (
                            name.to_owned(),
                            ResolvedArgument {
                                argument: ModuleArgument::new(
                                    crate::resource::PublicValue::admit(
                                        Value::resource_ref(name, "id", vec![]).resolve_root(&root),
                                    )
                                    .unwrap(),
                                ),
                                origin: ArgumentOrigin::Defaulted,
                                caller_reference: None,
                                forwarded_from_enclosing_parameter: false,
                            },
                        )
                    })
                    .collect();

                let call = CompositionCall {
                    id: crate::parser::ModuleCallId::test_dummy_in("test.crn"),
                    module_name: "registry".to_owned(),
                    binding: Some(root.resolve(RelativeBindingName::new("registry_publish"))),
                    instance: "registry_publish".to_owned(),
                    module_source: Some("./registry".to_owned()),
                    module_directory: None,
                    loop_origin: None,
                };
                let path = CompositionCallPath::direct(call);
                let resolver = ModuleScopeResolver {
                    condition_selections: Default::default(),
                    scope: &scope,
                    local_bindings: &local_bindings,
                    arguments: ArgumentSubstitutions {
                        arguments: &arguments,
                        default_line: 1,
                        caller_source_file: std::path::Path::new("test.crn"),
                        binding_index: None,
                        config: session,
                    },
                    call_path: &path,
                    argument_placeholders: HashMap::new(),
                };
                run(&resolver)
            },
        )
    }

    #[test]
    fn module_scope_resource_qualifies_only_local_dependency_bindings() {
        dependency_scope_fixture(|resolver| {
            let mut resource = Resource::with_provider("aws", "iam.Role", "consumer", None)
                .with_binding("consumer");
            resource.dependencies.value_bindings = ["target", "module_argument", "outer_binding"]
                .into_iter()
                .map(RelativeBindingName::new)
                .collect();
            let expanded =
                expand_module_resource(&resource, None, resolver.call_path.root(), resolver)
                    .expect("dependency expansion");
            assert_eq!(
                expanded
                    .dependencies
                    .value_bindings
                    .iter()
                    .map(|binding| binding.as_str())
                    .collect::<Vec<_>>(),
                [
                    "module_argument",
                    "outer_binding",
                    "registry_publish.target"
                ]
            );
        });
    }
    #[test]
    fn module_scope_data_source_without_dependency_values_discards_unsubstituted_capture() {
        dependency_scope_fixture(|resolver| {
            let mut parsed = crate::parser::parse_and_resolve(
                "arguments { module_argument: String }\nlet roles = read mock.iam.Roles { name_regex = module_argument }",
            )
            .unwrap();
            let mut source = parsed.data_sources.remove(0);
            source
                .authored_slots
                .preserve_read_inputs_before_folding(&source.attributes);
            for forwarded in [false, true] {
                let expanded = if forwarded {
                    let body = DeferredIfBody::DataSource(Box::new(source.clone()));
                    let DeferredIfBody::DataSource(expanded) =
                        expand_forwarded_if_body(&body, resolver.call_path.root(), resolver)
                            .unwrap()
                    else {
                        panic!("expected a forwarded data source");
                    };
                    *expanded
                } else {
                    expand_module_data_source(&source, None, resolver).unwrap()
                };
                assert!(
                    matches!(
                        expanded.authored_slots.read_inputs_before_folding(),
                        crate::parser::retained::ReadInputs::NotCaptured
                    ),
                    "module arguments must not survive in a captured input (forwarded: {forwarded})"
                );
            }
        });
    }

    #[test]
    fn module_scope_data_source_substitutes_captured_dependency_values() {
        dependency_scope_fixture(|resolver| {
            let mut parsed = crate::parser::parse_and_resolve(
                "arguments { module_argument: String }\nlet roles = read mock.iam.Roles { name_regex = module_argument }",
            )
            .unwrap();
            let source = parsed.data_sources.remove(0);
            let expanded =
                expand_module_data_source(&source, Some(&source.attributes), resolver).unwrap();
            crate::assert_differ_eq!(
                expanded
                    .authored_slots
                    .read_input_before_folding("name_regex")
                    .unwrap(),
                &Value::resource_ref("module_argument", "id", vec![])
                    .resolve_root(&crate::resource::RootScope::new())
            );
        });
    }

    #[test]
    fn module_scope_data_source_qualifies_identity_binding_and_dependencies() {
        dependency_scope_fixture(|resolver| {
            let mut data_source =
                DataSource::with_provider("aws", "sts.CallerIdentity", "caller", None)
                    .with_binding("caller");
            data_source.dependencies.value_bindings = ["target", "module_argument"]
                .into_iter()
                .map(RelativeBindingName::new)
                .collect();
            let expanded = expand_module_data_source(&data_source, None, resolver)
                .expect("data source expansion");
            assert_eq!(expanded.id.identity_str(), Some("registry_publish.caller"));
            assert_eq!(
                expanded.binding.as_ref().map(|binding| binding.as_str()),
                Some("registry_publish.caller")
            );
            assert_eq!(
                expanded
                    .dependencies
                    .value_bindings
                    .iter()
                    .map(|binding| binding.as_str())
                    .collect::<Vec<_>>(),
                ["module_argument", "registry_publish.target"]
            );
        });
    }
    #[test]
    fn module_scope_data_source_qualifies_managed_dependency_and_call_provenance() {
        dependency_scope_fixture(|resolver| {
            let mut source =
                DataSource::with_provider("mock", "iam.Roles", "roles", None).with_binding("roles");
            source
                .dependencies
                .value_bindings
                .insert(RelativeBindingName::new("target"));
            let expanded =
                expand_module_data_source(&source, None, resolver).expect("data source expansion");
            assert_eq!(
                expanded
                    .dependencies
                    .value_bindings
                    .iter()
                    .map(|binding| binding.as_str())
                    .collect::<Vec<_>>(),
                ["registry_publish.target"]
            );
            assert_eq!(
                expanded
                    .module_source
                    .as_ref()
                    .and_then(ModuleSource::module_call)
                    .map(|source| source.module_call_path()),
                Some(resolver.call_path)
            );
        });
    }
}
