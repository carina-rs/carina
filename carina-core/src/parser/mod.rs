//! Parser - Parse .crn files
//!
//! Convert DSL to AST using pest

mod analysis;
pub use analysis::{
    AnalysisDependencyRef, AnalysisForRef, AnalysisItemKind, AnalysisReference,
    AnalysisResourceRef, AnalysisTree, AnalysisTreeDiagnostic, AnalysisTreeError,
    AnalysisTreeErrorKind, AnalysisValueReference, AnalysisWaitRef, AuthoredResourceInstanceKey,
    DeclarationLocation, DeclarationProvenance, DirectoryScoped, FileScoped, Located,
};
mod ast;
pub(crate) use ast::{ForChildMembers, expand_deferred_children_with_members};
#[cfg(test)]
pub(crate) use ast::{USER_FUNCTION_BINDING_MAP_COUNT, expand_deferred_children_for_test};
mod authored_text;
mod failed_file;
pub use failed_file::{
    FailedFileText, ParseFailureKind, ProtectedParseFailure, PublicFailedFileText, failed_file_text,
};
mod protected_regions;
pub(crate) use ast::{BindingTypeSource, ParserSeedMetadata, ResourcePrecheckIdentity};
pub use authored_text::{AuthoredExpressionDiagnostic, AuthoredExpressionText};
pub use grammar::{SyntaxDiagnostic, decode_attribute_key};
mod attribute_key;
pub use attribute_key::{AttributeKey, ConfigurationAttributes};
pub use protected_regions::DiagnosticFileText;
pub(crate) use protected_regions::{AdmittedLintName, LintSource};
mod blocks;
mod config;
pub mod provider_secret_inputs;
pub use provider_secret_inputs::PreReadProviderSecrets;
mod provider_config_value;
pub use provider_config_value::{
    ProviderConfigValue, ResolvedProviderConfigValue, SecretEnvMarker,
    UnresolvedProviderConfigValue,
};
mod context;
mod deferred_if;
mod dependencies;
mod diagnostics;
pub use diagnostics::{
    ParseDiagnostic, ParseDiagnosticLocation, ParseDiagnosticStyle, ParserDiagnostic,
};
#[cfg(test)]
mod element_tests;
pub(crate) mod elements;
pub use dependencies::{UnexpandedDependencies, UnexpandedDependencyOperand};
pub(crate) use elements::{AccessLocations, AccessProvenance, DeclaredProviderKinds};
pub use elements::{
    AttributeKeyLocation, ConfigurationBlock, DeclarationAnnotation, DeclarationRecord,
    ReferenceLocations, ReferenceProvenance, SyntaxInventory,
};
mod entry;
pub(crate) use entry::{AuthoredParse, scope_parse_failure};
mod error;
pub(crate) use error::ParseErrorLayer;
mod evaluation;
pub(crate) mod expressions;
pub use expressions::validate_expr::{ConstraintStringPosition, ValidateStringLiteral};
mod functions;
mod grammar;
pub(crate) use grammar::{is_wait_enum_identifier, parse_enum_identifier};
mod let_binding;
mod loading;
pub use loading::{BackendValueNotKnown, DepsConfiguration, InitConfiguration};
pub(crate) use loading::{
    DepsParseFailure, InitParseFailure, parse_deps_configuration, parse_init_loading_configuration,
};
mod resolve;
pub mod retained;
mod scalar_constraints;
mod value_type;
pub(crate) use resolve::resolve_resource_refs_in_session_unsealed;
pub use resolve::{
    AnalysisResolutionError, DEFAULT_TAGS_ATTRIBUTE, ProviderConfiguration, ProviderConfigurations,
    ReadOnlyProviderConfig, ReadOnlyProviderConfigs, check_function_body_reference_scope,
    finalize_provider_configs_for_analysis,
    resolve_expanded_provider_unresolved_attributes_for_analysis,
    resolve_provider_unresolved_attributes_for_analysis, resolve_resource_refs_from_analysis,
};

mod resource_body;
mod static_eval;
mod types;
pub(crate) mod util;

pub(crate) type ParsedValue = crate::resource::Value<
    crate::resource::ParserPlaceholder,
    crate::resource::RelativeBindingName,
>;
pub(crate) type ParsedResource = crate::resource::Resource<
    crate::resource::ModuleSource,
    crate::resource::ParserPlaceholder,
    crate::resource::RelativeBindingName,
>;
pub(crate) type ParsedDataSource = crate::resource::DataSource<
    crate::resource::ModuleSource,
    crate::resource::ParserPlaceholder,
    crate::resource::RelativeBindingName,
>;
pub(crate) type ParsedFunctionArgument = crate::resource::FunctionArgument<
    crate::resource::ParserPlaceholder,
    crate::resource::RelativeBindingName,
>;
pub(crate) type ParserProviderConfig =
    ast::ProviderConfig<crate::resource::ParserPlaceholder, crate::resource::RelativeBindingName>;
pub(crate) type ParserBackendConfig =
    ast::BackendConfig<crate::resource::ParserPlaceholder, crate::resource::RelativeBindingName>;
pub(crate) type ParserStateBlock =
    ast::StateBlock<crate::resource::ParserPlaceholder, crate::resource::RelativeBindingName>;
pub(crate) type ParserWaitBinding = ast::WaitBinding<crate::resource::RelativeBindingName>;
pub(crate) type ParserUntilPredicate = ast::UntilPredicateAst<crate::resource::RelativeBindingName>;
pub(crate) type ParserValidateExpr =
    ast::ValidateExpr<crate::resource::ParserPlaceholder, crate::resource::RelativeBindingName>;
pub(crate) type ParserValidationBlock =
    ast::ValidationBlock<crate::resource::ParserPlaceholder, crate::resource::RelativeBindingName>;
pub(crate) type ParserRequireBlock =
    ast::RequireBlock<crate::resource::ParserPlaceholder, crate::resource::RelativeBindingName>;

pub use crate::eval_value::{UnexpandedResourceHandle, UnexpandedStructuralHandleKind};
pub use crate::resource::RelativeBindingName;
pub use ast::{
    ArgumentOrigin, ArgumentParameter, AttributeParameter, AttributePath, AttributePathSegment,
    AuthoredArgumentRef, BackendConfig, BareBindingKind, BareBindingUse, BindingScopeId,
    BindingUseOwner, BoundDeferredTarget, BoundDeferredTargetError, BoundaryExpression,
    CallExpansion, CompiledDeferredForExpression, ConsumerArgumentParameter,
    ConsumerAttributeParameter, DeferredForBody, DeferredForExpansionError, DeferredForExpression,
    DeferredForPhaseTraversal, DeferredForSite, DeferredForTarget, DeferredForTemplateAddress,
    DeferredForTemplateResource, ExpandedBackendConfig, ExpandedDeferredForExpression,
    ExpandedFile, ExpandedInferredExportParam, ExpandedInferredFile, ExpandedParsedExportParam,
    ExpandedParsedFile, ExpandedProviderConfig, ExpandedStateBlock, ExpandedUpstreamState,
    ExpansionKey, ExportParamLike, ExportParameter, File, FnParam, InferredExportParam,
    InferredFile, IntoExpandedExportParam, ModuleArgument, ModuleCall, ModuleCallDiagnosticSource,
    ModuleCallId, ModuleResolvedFile, ModuleResolvedInferredExportParam,
    ModuleResolvedInferredFile, ModuleResolvedParsedFile, MovedAddresses, ParsedBindingUses,
    ParsedDeferredForExpression, ParsedDeferredForPhase, ParsedExportParam, ParsedFile,
    ParserBindingMetadata, ParserDeferredForPhaseAudit, ParserPlaceholderBoundary,
    PendingValueSlot, ProtectedPathKind, ProviderConfig, ProviderLoadingConfig, RequireBlock,
    ResolveExportBindingPhase, ResolvedDeferredForExpressions, ResolvedDeferredForPhase,
    ResourceAddress, ResourceContext, ResourceMut, ResourceRef, ResourceTypePath,
    RootBindingResolvedFile, RootBindingResolvedInferredFile, RootBindingResolvedParsedFile,
    SavedDeferredForExpression, SchemaUnresolvedDeferredForExpression,
    SchemaUnresolvedDependencies, ShapeMismatch, SourceFileId, SourceSpan, StateBlock,
    StateBlockAddress, TopLevelResourceRef, TypeExpr, UntilPredicateAst, UpstreamState,
    UseStatement, UserFunction, UserFunctionBody, ValidateExpr, ValidationBlock, WaitBinding,
};
pub(crate) use ast::{
    BareBindingSource, DeclarationSource, DeferredForResourceExpressionError, ParsedBareBindingUse,
    ParsedDeferredForIterableState, ParsedDeferredForParts, UnexpandedCompositionAttribute,
};
pub(crate) use config::ProviderCustomTypeSource;
pub use config::{
    CredentialDefaultsError, CustomTypeResolver, CustomTypeValidationError,
    CustomTypeValidationTarget, CustomTypeValidatorFn, IdentifiedCustomTypeDeclaration,
    LoadedProviderContext, NonEmptySchemaTypeOwners, OwnedTypeIdentity, ProviderConfigDeclaration,
    ProviderContext, ProviderCustomTypes, ResolvedSchemaType, SchemaTypeOwner,
    unavailable_provider_kinds, validate_custom_type_value,
};
#[cfg(test)]
pub(crate) use config::{fixture_custom_type_rejection, fixture_invalid_custom_type_value};
pub use deferred_if::{DeferredIfBody, DeferredIfCondition, DeferredStructuralIf, DeferredValueIf};
pub use entry::{
    AnonymousResourceSourceSpan, AttributeValueSourceSpans, LetBindingSourceSpans, SourceSpanIndex,
    TopLevelBlockSourceSpan, attribute_value_source_span, attribute_value_source_spans, parse_file,
    parse_file_and_resolve, parse_file_scoped, parse_provider_factory_declarations,
    parse_provider_loading_declarations, parse_syntax_inventory,
    top_level_anonymous_resource_spans, top_level_backend_block_spans,
    top_level_exports_block_spans, top_level_let_binding_spans, top_level_state_block_spans,
    top_level_upstream_state_spans,
};
pub(crate) use entry::{
    BindingSeed, FunctionParseScope, parse_buffer, parse_with_directory_context,
    top_level_argument_names, top_level_let_binding_names, top_level_user_functions_in_files,
};
#[cfg(test)]
pub(crate) use entry::{parse, parse_and_resolve, parse_with_seeded_bindings};
pub(crate) use entry::{
    parse_expression, parse_expression_eval, parse_expression_eval_with_mode,
    parse_expression_in_sink,
};
pub use error::{
    DeferredForBodyKind, DeferredForBodyUnsupportedError, DeferredForIterableResolution,
    FloatLiteralError, ForKeyDiagnostic, ParseError, ParseErrorLeaf, ParseWarning,
    ParseWarningSpan, SINGLE_QUOTED_INTERPOLATION_WARNING_MESSAGE, UnresolvedTypeToken,
    WarningKind,
};
pub(crate) use expressions::string_literal::{
    display_double_quoted_literal_part, escape_double_quoted_character, unescape_string,
};
pub use expressions::string_literal::{display_string_literal, encode_string_literal};
#[cfg(test)]
pub(crate) use functions::custom_type_lookup_for_schema;
pub(crate) use functions::{
    DeclaredScalarError, canonicalize_declared_scalar_value, contains_module_argument_matching,
    custom_type_lookup_for_owner, function_argument_as_eval, schema_enum_declaration,
    validate_builtin_custom_type, validate_schema_custom_type_with_context,
};
pub use functions::{
    contains_function_call, custom_type_lookup_for_factory, validate_custom_type,
    validate_schema_custom_type,
};
#[cfg(test)]
pub(crate) use resolve::resolve_resource_refs_defer_unknown_functions;
pub use resolve::{
    ProviderConfigInvariantError, ProviderConfigResolutionError, ResolvedProviderConfig,
    ResolvedProviderConfigs, SavedProviderConfigs, check_identifier_scope,
    check_provider_instance_routing, collect_known_bindings_merged, finalize_provider_configs,
    resolve_expanded_provider_unresolved_attributes, resolve_provider_attributes_with_remote,
    resolve_provider_unresolved_attributes, resolve_resource_refs,
    resolve_resource_refs_in_session, resolve_resource_refs_with_config,
};
pub(crate) use resolve::{
    ProviderInputPreview, ProviderInputStatus, RootInputFailure, collect_seed_bindings_from_parts,
    preview_expanded_provider_inputs, reject_cyclic_let_bindings_in_variables,
    resolve_resource_refs_for_diagnostics, resolve_resource_refs_in_context,
    resolve_resource_refs_with_backend_failure, resolve_snapshot_function_calls_in_context,
};
pub use static_eval::{
    evaluate_expanded_value_for_validation, evaluate_static_value_for_validation,
};
pub use types::{
    BuiltinTypeName, UnloadedSchemaType, builtin_bare_custom_types, parse_type_expr_str,
    resolve_type_expr_from_schemas,
};
pub(crate) use types::{resolve_custom_type_identity, unknown_custom_type_error};
pub(crate) use util::eval_type_name;
pub use util::{pascal_to_snake, snake_to_pascal};

pub use grammar::Rule;
#[cfg(test)]
pub(crate) use grammar::parse_rule_for_test;
pub(crate) use grammar::{PreprocessedFile, indexed_bound_loop_rewrite, preprocess_file};

pub(crate) use blocks::module_call::parse_module_call;
pub(crate) use blocks::resource::{
    ResourceParseTarget, parse_block_contents_with_mode, parse_read_resource_expr,
    parse_resource_for_target,
};
pub(crate) use context::{ParseContext, extract_key_string, first_inner, next_pair};
pub use expressions::for_expr::ForBinding;
pub use expressions::validate_expr::CompareOp;
pub(crate) use let_binding::{LetBindingKind, LetBindingRhs, if_structural_handle};
pub(crate) use static_eval::{decide_if_condition, evaluate_static_value, is_static_eval};

#[cfg(test)]
mod tests;

pub(crate) use ast::resolve_loop_directive_value;
#[cfg(test)]
pub(crate) use types::bare_type_for_test;

#[cfg(feature = "test-utils")]
pub(crate) use resolve::{RESOLUTION_EVENTS, STORAGE_EVENTS};

/// Native observation fixtures may contain protected collections and elements;
/// authored expressions cannot use those as ordinary values.
#[cfg(test)]
pub(crate) fn observed_expression_for_test(expression: &str) -> crate::resource::ExpandedValue {
    use crate::resource::{
        ExpandedConcreteValue as ConcreteValue, ExpandedDeferredValue as DeferredValue,
        ExpandedValue as Value, SecretPayload,
    };
    let mut root = grammar::parse_rule_for_test(Rule::expression, expression)
        .unwrap()
        .next()
        .unwrap();
    loop {
        if !matches!(
            root.as_rule(),
            Rule::expression
                | Rule::coalesce_expr
                | Rule::pipe_expr
                | Rule::compose_expr
                | Rule::additive_expr
                | Rule::multiplicative_expr
                | Rule::postfix_expr
                | Rule::primary
        ) {
            break;
        }
        let mut children = root.clone().into_inner();
        let Some(child) = children.next() else {
            break;
        };
        if children.next().is_some() {
            break;
        }
        root = child;
    }
    if root.as_rule() == Rule::list {
        return Value::Concrete(ConcreteValue::List(
            root.into_inner()
                .map(|item| observed_expression_for_test(item.as_str()))
                .collect(),
        ));
    }
    if root.as_rule() == Rule::function_call {
        let mut children = root.clone().into_inner();
        if children.next().unwrap().as_str() == "secret" {
            let payload = children.next().unwrap();
            assert!(children.next().is_none());
            return Value::Deferred(DeferredValue::Secret(SecretPayload::from_observation(
                observed_expression_for_test(payload.as_str()),
            )));
        }
    }
    let mut file = crate::parser::parse_and_resolve(&format!("let value = {expression}")).unwrap();
    file.variables
        .shift_remove("value")
        .unwrap()
        .into_value()
        .resolve_root(&crate::resource::RootScope::new())
        .into_expanded()
        .unwrap()
}

pub use crate::resource::ProviderFunctionFailure;
