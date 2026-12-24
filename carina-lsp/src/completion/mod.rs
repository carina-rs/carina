//! Completion provider for the Carina LSP.

pub(crate) mod dsl_source;
mod top_level;
mod values;

#[cfg(test)]
mod tests;

pub(crate) use dsl_source::{DslSource, DslSourceStorage};

use std::path::Path;
use std::sync::Arc;

use tower_lsp::lsp_types::{Command, CompletionItem, CompletionItemKind, Position, Range};

use crate::document::Document;
use crate::enclosing_block::{
    EnclosingBlock, SchemaSelector, StructPath, cursor_line_segment, enclosing_block,
};
use carina_core::paths::ResolvedPath;
use carina_core::resource::{EnumSpelling, EnumValueResolver, ResourceDirective};
use carina_core::schema::{
    CompiledAttributeType as AttributeType, CompletionValue, SchemaRegistry, Shape,
    ValidatedResourceSchema,
};

pub struct CompletionProvider {
    schemas: Arc<SchemaRegistry>,
    provider_names: Vec<String>,
    region_completions_data: Vec<CompletionValue>,
    /// Custom type names from provider validators (e.g., "arn", "vpc_id")
    custom_type_names: Vec<String>,
}

struct StructFieldValueTarget<'a> {
    selector: &'a SchemaSelector,
    attribute_path: &'a [String],
    field_name: &'a str,
}

struct CompletionTypeCheckSink {
    authoritative: bool,
}
impl carina_core::validation::deferred_types::ProviderTypeCheckSink for CompletionTypeCheckSink {
    fn record(
        &mut self,
        diagnostic: carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic,
    ) {
        match diagnostic {
            carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::Deferred(warning) => eprintln!("completion type check: {}", warning.message),
            carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(error) => {
                eprintln!("completion type check: {}", error.message);
                self.authoritative = false;
            }
        }
    }
}

impl CompletionProvider {
    pub fn new(
        schemas: Arc<SchemaRegistry>,
        provider_names: Vec<String>,
        region_completions_data: Vec<CompletionValue>,
        custom_type_names: Vec<String>,
    ) -> Self {
        Self {
            schemas,
            provider_names,
            region_completions_data,
            custom_type_names,
        }
    }

    pub fn complete(
        &self,
        doc: &Document,
        position: Position,
        base_path: Option<&Path>,
        catalog: &carina_core::parser::ProviderContext,
    ) -> Vec<CompletionItem> {
        let root = base_path.and_then(|path| ResolvedPath::new(path).ok());
        let terminal =
            carina_core::validation::deferred_types::TypeCheckSession::run(catalog, |session| {
                self.complete_in_session(doc, position, root.as_ref(), session)
            });
        let mut sink = CompletionTypeCheckSink {
            authoritative: true,
        };
        let items = terminal.publish(&mut sink);
        if sink.authoritative {
            items
                .into_iter()
                .map(values::format_completion_display)
                .collect()
        } else {
            Vec::new()
        }
    }

    fn complete_in_session(
        &self,
        doc: &Document,
        position: Position,
        base_path: Option<&ResolvedPath>,
        provider_ctx: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Vec<CompletionItem> {
        let text = doc.text();

        if let Some(context) = crate::backend_configuration::context(&text, position) {
            use crate::backend_configuration::Context;
            use carina_core::validation::admission::configuration::backend::BackendKind;
            match context {
                Context::Header => {
                    return BackendKind::ALL
                        .into_iter()
                        .map(|kind| CompletionItem {
                            label: kind.name().into(),
                            kind: Some(CompletionItemKind::KEYWORD),
                            insert_text: Some(crate::backend_configuration::snippet(kind)),
                            insert_text_format: Some(
                                tower_lsp::lsp_types::InsertTextFormat::SNIPPET,
                            ),
                            detail: Some(format!("Configure {} state backend", kind.name())),
                            ..Default::default()
                        })
                        .collect();
                }
                Context::Fields { kind, .. } => {
                    let line = text.lines().nth(position.line as usize).unwrap_or("");
                    let prefix = crate::position::line_prefix(line, position.character);
                    if !prefix.rsplit('{').next().unwrap_or(prefix).contains('=') {
                        return kind
                            .fields()
                            .map(|(name, ty, required)| CompletionItem {
                                label: name.into(),
                                kind: Some(CompletionItemKind::FIELD),
                                insert_text: Some(format!("{name} = ")),
                                detail: Some(format!(
                                    "{} ({})",
                                    ty.type_name(),
                                    if required { "required" } else { "optional" }
                                )),
                                ..Default::default()
                            })
                            .collect();
                    }
                }
            }
        }

        // A module resource-handle output preserves the underlying resource
        // schema for postfix access. Detect the depth-2 shape before the
        // generic value-position dispatcher, which otherwise sees only the
        // module-call binding and falls back to in-scope names.
        if let Some(completions) =
            self.module_handle_dot_completions(&text, position, base_path, provider_ctx)
        {
            return completions;
        }

        // `<binding>.<key>.<partial>` (depth-2) is checked first because
        // its prefix shape also matches the depth-1 walker's tail (which
        // would treat `<key>` as the binding and decline). #2041.
        if let Some(m) = detect_upstream_state_depth2_dot(&text, position, base_path) {
            return self.upstream_state_depth2_dot_completions(
                &m,
                position,
                base_path,
                provider_ctx,
            );
        }

        // `<binding>.<partial>` where `<binding>` is an `upstream_state` is
        // matched ahead of the block-context walk: the same prefix would
        // otherwise be interpreted as `AfterEquals` (dot-after-binding inside
        // a resource block) or fall through to `TopLevel`, neither of which
        // knows how to surface upstream exports.
        if let Some((binding, partial, source)) =
            detect_upstream_state_dot(&text, position, base_path)
        {
            return self.upstream_state_dot_completions(
                &binding,
                &source,
                &text,
                range_for_partial(position, &partial),
                base_path,
                provider_ctx,
            );
        }

        // Without this branch the surrounding string-literal context
        // suppresses completion entirely — the value-position path
        // declines once `after_eq` starts with a double quote.
        if let Some(partial) = detect_interpolation_bare_partial(&text, position) {
            return self.in_scope_binding_completions(
                &text,
                base_path,
                values::InScopeBindingMode::PartialReplace {
                    range: range_for_partial(position, &partial),
                },
            );
        }

        let context = self.get_completion_context(&text, position);

        match context {
            CompletionContext::InsideArgumentsBlock => self.arguments_member_completions(),
            CompletionContext::TopLevel => {
                self.top_level_completions(position, &text, base_path, provider_ctx.catalog())
            }
            CompletionContext::InsideResourceBlock { selector } => {
                self.attribute_completions_for_type(&selector)
            }
            CompletionContext::InsideUpstreamStateBlock => self.upstream_state_block_completions(),
            CompletionContext::InsideUseBlock => self.use_block_completions(),
            CompletionContext::InsideModuleCall { module_name } => {
                self.module_parameter_completions(&module_name, &text, base_path, provider_ctx)
            }
            CompletionContext::AfterEquals {
                target,
                current_binding,
            } => self.value_completions_for_attr(
                &target,
                &text,
                current_binding.as_deref(),
                position,
                base_path,
                provider_ctx,
            ),
            CompletionContext::AfterEqualsInExports {
                type_expr_text,
                in_nested,
            } => self.exports_value_completions(
                provider_ctx,
                &type_expr_text,
                in_nested,
                &text,
                base_path,
            ),
            CompletionContext::AfterEqualsInModuleCall {
                module_name,
                arg_name,
            } => self.module_call_arg_value_completions(
                &module_name,
                &arg_name,
                &text,
                base_path,
                provider_ctx,
            ),
            CompletionContext::InsideStructBlock {
                selector,
                attr_path,
            } => self.struct_field_completions(&selector, &attr_path),
            CompletionContext::AfterEqualsInStruct {
                selector,
                attr_path,
                field_name,
                current_binding,
            } => self.value_completions_for_struct_field(
                StructFieldValueTarget {
                    selector: &selector,
                    attribute_path: &attr_path,
                    field_name: &field_name,
                },
                &text,
                current_binding.as_deref(),
                base_path,
                provider_ctx,
            ),
            CompletionContext::InsideDirectivesBlock => self.directives_block_completions(),
            CompletionContext::InsideDirectivesDependsOnList { current_binding } => self
                .directives_depends_on_completions(
                    &text,
                    current_binding.as_deref(),
                    position,
                    base_path,
                ),
            CompletionContext::InsideDirectivesIgnoreChangesList { selector } => {
                self.directives_ignore_changes_completions(&selector)
            }
            CompletionContext::InsideDirectivesProviderValue => {
                self.directives_provider_completions(provider_ctx, base_path)
            }
            CompletionContext::InsideProviderBlock { .. } => self.provider_block_completions(),
            CompletionContext::AfterProviderRegion {
                provider_name,
                region_prefix,
            } => self.region_completions_for_provider(&provider_name, region_prefix.as_deref()),
            CompletionContext::InTypePosition => self.ref_type_completions(position, &text),
            CompletionContext::InsideImportPath { partial_path } => {
                self.import_path_completions(&partial_path, base_path)
            }
            CompletionContext::InsideUpstreamStateSource { partial_path } => {
                self.upstream_state_source_completions(&partial_path, position, base_path)
            }
            CompletionContext::ForIterable { partial } => self.in_scope_binding_completions(
                &text,
                base_path,
                values::InScopeBindingMode::PartialReplace {
                    range: range_for_partial(position, &partial),
                },
            ),
            CompletionContext::None => vec![],
        }
    }

    fn get_completion_context(&self, text: &str, position: Position) -> CompletionContext {
        let lines: Vec<&str> = text.lines().collect();
        let line_idx = position.line as usize;

        if line_idx >= lines.len() {
            return CompletionContext::TopLevel;
        }

        let current_line = lines[line_idx];
        let prefix = crate::position::line_prefix(current_line, position.character);
        let block_context = enclosing_block(text, position);

        // `for <pat> in <HERE>`: offer in-scope bindings. Detected before the
        // block-context walk because a `for` header sits at brace_depth 0 and
        // would otherwise fall through to `TopLevel`.
        if let Some(partial) = extract_for_iterable_partial(prefix) {
            return CompletionContext::ForIterable { partial };
        }

        // Backend fields use their own declarations rather than provider members.
        if crate::backend_configuration::context(text, position).is_none() {
            // Derive provider namespaces and context markers from the supplied values.
            let region_context = self
                .region_completions_data
                .iter()
                .filter_map(|completion| {
                    let (namespace, _) = completion.value.rsplit_once('.')?;
                    // A marker needs both a provider and a type namespace.
                    let (provider_name, _) = namespace.split_once('.')?;
                    if !self.provider_names.iter().any(|name| name == provider_name) {
                        return None;
                    }
                    let region_prefix = &completion.value[..=namespace.len()];
                    (prefix.contains(region_prefix) || prefix.ends_with(namespace))
                        .then_some((provider_name, region_prefix))
                })
                .max_by_key(|(_, region_prefix)| region_prefix.len());
            if let Some((provider_name, region_prefix)) = region_context {
                return CompletionContext::AfterProviderRegion {
                    provider_name: provider_name.to_string(),
                    region_prefix: Some(region_prefix.to_string()),
                };
            }
        }

        // Check if we're in a type position after ":" in arguments/attributes blocks.
        // e.g., "vpc: aws." or "vpc: " — detect by checking if the line has a colon
        // but no equals sign, and we're inside arguments/attributes blocks.
        // This is checked later after determining block context.

        // Track the block kinds that are outside the shared resource/module
        // walker (provider, interface, state, and import blocks).
        let mut brace_depth: i32 = 0;
        let mut provider_block_name: Option<String> = None;
        let mut in_args_or_attrs_block = false;
        let mut in_exports_block = false;
        let mut in_upstream_state_block = false;
        let mut in_use_block = false;
        // Type annotation of the most recent `<name>: <type> = ...` entry
        // inside an `exports { ... }` block. Recorded at brace_depth 1 and
        // consulted when the cursor lands inside that entry's value
        // position (depth 1 for top-level, depth 2+ for nested map/list).
        // Cleared when the entry closes or a new one starts.
        let mut exports_entry_type: Option<String> = None;
        for (i, line) in lines.iter().enumerate() {
            if i > line_idx {
                break;
            }
            let trimmed = line.trim();

            if brace_depth == 0 && trimmed.starts_with("provider ") && trimmed.ends_with('{') {
                // Detect "provider <name> {"
                let name = trimmed
                    .strip_prefix("provider ")
                    .unwrap()
                    .trim_end_matches('{')
                    .trim();
                if !name.is_empty() {
                    provider_block_name = Some(name.to_string());
                }
            } else if brace_depth == 0
                && (trimmed.starts_with("arguments")
                    || trimmed.starts_with("attributes")
                    || trimmed.starts_with("exports"))
                && trimmed.ends_with('{')
            {
                in_args_or_attrs_block = true;
                if trimmed.starts_with("exports") {
                    in_exports_block = true;
                }
            } else if brace_depth == 0 && is_let_upstream_state_line(trimmed) {
                in_upstream_state_block = true;
            } else if brace_depth == 0 && is_let_use_line(trimmed) {
                in_use_block = true;
            }

            // Inside an `exports` block, capture the type annotation of
            // the current entry: `<name>: <type> = ...`. Recorded at
            // depth 1 (the exports block body itself). Used by value-
            // position completion to filter candidates by the declared
            // type.
            if in_exports_block
                && brace_depth == 1
                && let Some(ty) = extract_exports_entry_type(trimmed)
            {
                exports_entry_type = Some(ty);
            }

            for c in line.chars() {
                if c == '{' {
                    brace_depth += 1;
                } else if c == '}' {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        provider_block_name = None;
                        in_args_or_attrs_block = false;
                        in_exports_block = false;
                        in_upstream_state_block = false;
                        in_use_block = false;
                        exports_entry_type = None;
                    } else if brace_depth == 1 && in_exports_block {
                        // Closing a nested `{ ... }` inside an exports
                        // map/list value — the next entry starts fresh.
                        exports_entry_type = None;
                    }
                }
            }
        }

        // Check if we're in a type position inside arguments/attributes block
        // e.g., "vpc: " or "vpc: aws." — after colon, before any equals sign
        if in_args_or_attrs_block && brace_depth > 0 && prefix.contains(':') {
            // Check we're after the colon part, not after an equals sign
            let after_colon = prefix.rsplit(':').next().unwrap_or("").trim();
            let has_equals_after_colon = after_colon.contains('=');
            if !has_equals_after_colon {
                return CompletionContext::InTypePosition;
            }
        }

        // Check if we're in a type position inside a fn definition (at top level)
        // e.g., "fn greet(name: " or "fn greet(name: String): "
        if brace_depth == 0 {
            let trimmed_prefix = prefix.trim_start();
            if trimmed_prefix.starts_with("fn ") && prefix.contains(':') {
                let after_colon = prefix.rsplit(':').next().unwrap_or("").trim();
                // Not after an equals sign or opening brace
                if !after_colon.contains('=') && !after_colon.contains('{') {
                    return CompletionContext::InTypePosition;
                }
            }
        }

        let resource_block = match &block_context {
            EnclosingBlock::Resource {
                selector,
                struct_path,
                binding,
            } => Some((selector, struct_path, binding.as_ref())),
            EnclosingBlock::ModuleCall { .. } => None,
            EnclosingBlock::Arguments | EnclosingBlock::Other => None,
        };

        // `directives { ... }` is the meta-arg block, not a struct
        // attribute — short-circuit before the struct router runs (#2873).
        let directives_context = match resource_block {
            Some((selector, StructPath::Known(struct_path), binding))
                if struct_path.len() == 1
                    && struct_path.first().map(String::as_str) == Some("directives") =>
            {
                Some((selector, binding))
            }
            Some((_, StructPath::Known(_), _)) | Some((_, StructPath::Unresolvable, _)) | None => {
                None
            }
        };
        if let Some((selector, directives_binding)) = directives_context {
            // Cursor inside `depends_on = [...]` → list-element completion.
            if let Some(after_eq) = prefix.split('=').next_back()
                && let Some(open) = after_eq.rfind('[')
                && !after_eq[open..].contains(']')
            {
                let attr_name = self.extract_attr_name(prefix);
                match ResourceDirective::from_name(&attr_name) {
                    Some(ResourceDirective::DependsOn) => {
                        return CompletionContext::InsideDirectivesDependsOnList {
                            current_binding: directives_binding.cloned(),
                        };
                    }
                    Some(ResourceDirective::IgnoreChanges) => {
                        return CompletionContext::InsideDirectivesIgnoreChangesList {
                            selector: selector.clone(),
                        };
                    }
                    _ => {}
                }
            }
            // Cursor inside `directives { provider = | }` (#2191 Phase 5).
            // The value position takes a bare binding identifier — the name
            // of a `let <name> = provider <kind> { ... }` instance.
            if prefix.contains('=') {
                let attr_name = self.extract_attr_name(prefix);
                if ResourceDirective::from_name(&attr_name) == Some(ResourceDirective::Provider) {
                    return CompletionContext::InsideDirectivesProviderValue;
                }
            }
            // Cursor at attribute-name position inside `directives { | }`.
            if !prefix.contains('=') || prefix.trim_end().ends_with('{') {
                return CompletionContext::InsideDirectivesBlock;
            }
        }

        match resource_block {
            Some((selector, StructPath::Known(struct_path), current_binding))
                if !struct_path.is_empty() =>
            {
                let current_segment = cursor_line_segment(text, position);
                if current_segment.contains('=') {
                    let after_eq = current_segment.split('=').next_back().unwrap_or("").trim();
                    if !after_eq.starts_with('"') || after_eq == "\"" {
                        let field_name = self.extract_attr_name(&current_segment);
                        return CompletionContext::AfterEqualsInStruct {
                            selector: selector.clone(),
                            attr_path: struct_path.to_vec(),
                            field_name,
                            current_binding: current_binding.cloned(),
                        };
                    }
                }
                return CompletionContext::InsideStructBlock {
                    selector: selector.clone(),
                    attr_path: struct_path.to_vec(),
                };
            }
            Some((_, StructPath::Known(_), _)) | Some((_, StructPath::Unresolvable, _)) | None => {}
        }

        // Check if we're inside a provider block
        if brace_depth > 0
            && let Some(ref pname) = provider_block_name
        {
            if prefix.contains('=') {
                // After "region = " inside provider block -> show region completions
                return CompletionContext::AfterProviderRegion {
                    provider_name: pname.clone(),
                    region_prefix: None,
                };
            }
            return CompletionContext::InsideProviderBlock {
                provider_name: pname.clone(),
            };
        }

        // Check if cursor is inside `source = '...'` within an upstream_state block
        if in_upstream_state_block
            && brace_depth > 0
            && let Some(partial) = extract_upstream_source_partial(prefix)
        {
            return CompletionContext::InsideUpstreamStateSource {
                partial_path: partial,
            };
        }

        // Check if cursor is inside `source = '...'` within a `use` block.
        // Unlike `upstream_state` (where `source = '...'` almost always sits
        // on its own line), a `use` block is frequently written in-line as
        // `let x = use { source = '<cursor>` — so we have to search the full
        // prefix, not just its trimmed start, for the attribute.
        if in_use_block
            && brace_depth > 0
            && let Some(partial) = extract_source_partial_anywhere(prefix)
        {
            return CompletionContext::InsideImportPath {
                partial_path: partial,
            };
        }

        // Attribute-name position inside a `use { ... }` block. The sole
        // valid attribute is `source`. Handled before the generic
        // `contains('=')` fallback so the in-line shape
        // `let x = use { <cursor>` — whose prefix still contains the
        // binding's own `=` — doesn't get routed to value-position
        // builtins. The `source = '...'` value position is already caught
        // by the `InsideImportPath` branch above.
        if in_use_block && brace_depth > 0 {
            return CompletionContext::InsideUseBlock;
        }

        // Exports are not schema blocks, but their declared type still drives
        // value-position completion.
        if brace_depth > 0 && prefix.contains('=') && in_exports_block {
            let after_eq = prefix.split('=').next_back().unwrap_or("").trim();
            if !after_eq.starts_with('"') || after_eq == "\"" {
                if let Some(entry_type) = exports_entry_type.as_deref() {
                    // `brace_depth == 1` means the value sits directly
                    // after `= `; `>= 2` means it is inside the entry's
                    // map/list body, so unwrap one level.
                    let in_nested = brace_depth >= 2;
                    return CompletionContext::AfterEqualsInExports {
                        type_expr_text: entry_type.to_string(),
                        in_nested,
                    };
                }
                return CompletionContext::None;
            }
        }

        // Resource and module identity comes exclusively from the shared,
        // lexer-aware enclosing-block walk.
        let current_segment = cursor_line_segment(text, position);
        match &block_context {
            EnclosingBlock::Arguments => {
                if current_segment
                    .trim()
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                {
                    return CompletionContext::InsideArgumentsBlock;
                }
            }
            EnclosingBlock::Resource {
                selector,
                struct_path,
                binding,
            } => match struct_path {
                StructPath::Known(_) => {
                    if current_segment.contains('=') {
                        let after_eq = current_segment.split('=').next_back().unwrap_or("").trim();
                        if !after_eq.starts_with('"') || after_eq == "\"" {
                            return CompletionContext::AfterEquals {
                                target: AttributeValueTarget::SchemaAttribute {
                                    selector: selector.clone(),
                                    attr_name: self.extract_attr_name(&current_segment),
                                },
                                current_binding: binding.clone(),
                            };
                        }
                    }
                    return CompletionContext::InsideResourceBlock {
                        selector: selector.clone(),
                    };
                }
                StructPath::Unresolvable => {
                    if current_segment.contains('=') {
                        let after_eq = current_segment.split('=').next_back().unwrap_or("").trim();
                        if !after_eq.starts_with('"') || after_eq == "\"" {
                            return CompletionContext::AfterEquals {
                                target: AttributeValueTarget::Unresolvable,
                                current_binding: binding.clone(),
                            };
                        }
                    }
                    return CompletionContext::None;
                }
            },
            EnclosingBlock::ModuleCall {
                module_name,
                arg_path: _arg_path,
            } => {
                if current_segment.contains('=') {
                    let after_eq = current_segment.split('=').next_back().unwrap_or("").trim();
                    let arg_name = self.extract_attr_name(&current_segment);
                    if (!after_eq.starts_with('"') || after_eq == "\"") && !arg_name.is_empty() {
                        return CompletionContext::AfterEqualsInModuleCall {
                            module_name: module_name.clone(),
                            arg_name,
                        };
                    }
                }
                return CompletionContext::InsideModuleCall {
                    module_name: module_name.clone(),
                };
            }
            EnclosingBlock::Other => {}
        }

        // Preserve value completion in non-schema blocks and expression
        // objects without inventing a resource or module identity.
        if brace_depth > 0 && prefix.contains('=') {
            let after_eq = prefix.split('=').next_back().unwrap_or("").trim();
            if !after_eq.starts_with('"') || after_eq == "\"" {
                return CompletionContext::AfterEquals {
                    target: AttributeValueTarget::Unresolvable,
                    current_binding: None,
                };
            }
        }

        if brace_depth > 0 {
            if in_upstream_state_block {
                return CompletionContext::InsideUpstreamStateBlock;
            }
            if crate::enclosing_block::in_control_flow_body(&crate::lex::lex(text), position) {
                return CompletionContext::TopLevel;
            }
            return CompletionContext::None;
        }

        CompletionContext::TopLevel
    }

    /// Extract attribute name from a line prefix like "    enable_dns_hostnames = "
    fn extract_attr_name(&self, prefix: &str) -> String {
        let before_eq = prefix.split('=').next().unwrap_or("").trim();
        carina_core::parser::decode_attribute_key(before_eq)
            .unwrap_or_else(|| before_eq.to_string())
    }

    fn struct_field_completions(
        &self,
        selector: &SchemaSelector,
        attr_path: &[String],
    ) -> Vec<CompletionItem> {
        let trigger_suggest = Command {
            title: "Trigger Suggest".to_string(),
            command: "editor.action.triggerSuggest".to_string(),
            arguments: None,
        };

        if let Some(schema) = selector.lookup(&self.schemas) {
            // Try struct field completions first
            if let Some(resolved) = schema.effective_node_at_authored_path(attr_path)
                && !resolved.is_read_only()
            {
                let fields = resolved.field_candidates();
                if !fields.is_empty() {
                    return fields
                        .iter()
                        .filter(|field| !field.is_read_only())
                        .map(|field| {
                            let required_marker = if field.is_required() {
                                " (required)"
                            } else {
                                ""
                            };
                            CompletionItem {
                                label: field.name().to_string(),
                                kind: Some(CompletionItemKind::FIELD),
                                detail: field
                                    .description()
                                    .map(|d| format!("{}{}", d, required_marker))
                                    .or_else(|| {
                                        if field.is_required() {
                                            Some("(required)".to_string())
                                        } else {
                                            None
                                        }
                                    }),
                                insert_text: Some(format!("{} = ", field.name())),
                                command: Some(trigger_suggest.clone()),
                                ..Default::default()
                            }
                        })
                        .collect();
                }
            }

            // Try map key completions: if the attribute type at attr_path is a Map
            // with a Enum key, provide key name completions
            if let Some(key_type) = self.resolve_map_key_type(schema.schema(), attr_path) {
                return self.map_key_completions_from_type(key_type, &trigger_suggest);
            }
        }

        vec![]
    }

    /// Resolve the Map key type for an attribute path.
    /// Returns the key AttributeType if the attribute at the path is a Map.
    fn resolve_map_key_type<'a>(
        &self,
        schema: &'a ValidatedResourceSchema,
        attr_path: &[String],
    ) -> Option<&'a AttributeType> {
        let resolved = schema.effective_node_at_authored_path(attr_path)?;
        if resolved.is_read_only() {
            return None;
        }
        let attr_type = resolved.field_type();
        if let Shape::Map { key, .. } = schema.as_schema().shape_of(attr_type) {
            Some(key)
        } else {
            None
        }
    }

    /// Generate completions from a Map key type (e.g., Enum values).
    fn map_key_completions_from_type(
        &self,
        key_type: &AttributeType,
        trigger_suggest: &Command,
    ) -> Vec<CompletionItem> {
        match key_type.shape_ref_free() {
            Ok(Shape::Enum {
                values: Some(values),
                ..
            }) => values
                .iter()
                .filter_map(|api_value| {
                    let EnumSpelling::Writable(spelling) =
                        EnumValueResolver::new(key_type).spelling_for(api_value)
                    else {
                        return None;
                    };
                    let key = if carina_core::utils::is_identifier_safe(spelling.value()) {
                        spelling.value().to_owned()
                    } else {
                        format!("'{}'", spelling.value())
                    };
                    Some(CompletionItem {
                        label: key.clone(),
                        kind: Some(CompletionItemKind::ENUM_MEMBER),
                        insert_text: Some(format!("{key} = ")),
                        command: Some(trigger_suggest.clone()),
                        ..Default::default()
                    })
                })
                .collect(),
            Ok(_) | Err(_) => vec![],
        }
    }

    /// Provide value completions for a specific struct field — both
    /// type-driven candidates from the field's `AttributeType` and
    /// in-scope identifiers (arguments, `let` bindings) reachable at
    /// this cursor. The in-scope half closes #2624 — without it a
    /// deeply-nested struct value position offered nothing beyond the
    /// type's literal values.
    fn value_completions_for_struct_field(
        &self,
        target: StructFieldValueTarget<'_>,
        text: &str,
        current_binding: Option<&str>,
        base_path: Option<&carina_core::paths::ResolvedPath>,
        provider_ctx: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Vec<CompletionItem> {
        let StructFieldValueTarget {
            selector,
            attribute_path: attr_path,
            field_name,
        } = target;
        let mut completions = Vec::new();
        let mut field_is_enum = false;
        if let Some(schema) = selector.lookup(&self.schemas)
            && let Some(resolved) = schema.effective_node_at_authored_path(attr_path)
            && !resolved.is_read_only()
        {
            let fields = resolved.field_candidates();
            if let Some(field) = fields.iter().find(|field| field.name() == field_name) {
                if field.is_read_only() {
                    return vec![];
                }
                field_is_enum = carina_core::resource::EnumValueResolver::with_defs(
                    field.field_type(),
                    schema.as_schema().defs(),
                )
                .enum_identity()
                .is_some();
                completions.extend(
                    self.completions_for_type(
                        field.field_type(),
                        Some(&selector.path().to_string()),
                    ),
                );
                completions.extend(
                    self.resource_ref_completions_for_type(
                        schema.assignment_sink(
                            field.field_type(),
                            &provider_ctx.catalog().custom_types,
                        ),
                        text,
                        base_path,
                    )
                    .into_iter()
                    .filter(|item| {
                        !current_binding
                            .is_some_and(|binding| item.label.starts_with(&format!("{binding}.")))
                    }),
                );
            }
        }
        let mut in_scope = self.in_scope_binding_completions(
            text,
            base_path,
            values::InScopeBindingMode::ValuePosition { current_binding },
        );
        if field_is_enum {
            self.remove_structural_resource_bindings(&mut in_scope, text, base_path);
        }
        completions.extend(in_scope);
        completions
    }
}

#[derive(Debug)]
enum AttributeValueTarget {
    SchemaAttribute {
        selector: SchemaSelector,
        attr_name: String,
    },
    Unresolvable,
}

#[derive(Debug)]
#[allow(dead_code)]
enum CompletionContext {
    TopLevel,
    InsideArgumentsBlock,
    InsideResourceBlock {
        selector: SchemaSelector,
    },
    InsideUpstreamStateBlock,
    InsideUseBlock,
    InsideModuleCall {
        module_name: String,
    },
    AfterEquals {
        target: AttributeValueTarget,
        current_binding: Option<String>,
    },
    /// Cursor is at a value position inside an `exports { ... }` block
    /// for an entry that carries a type annotation. `type_expr_text` is
    /// the raw annotation text (`string`, `map(aws_account_id)`, etc.);
    /// `in_nested` is true when the cursor is inside that entry's
    /// `{ ... }` map or list body, meaning the effective type is the
    /// annotation unwrapped by one level.
    AfterEqualsInExports {
        type_expr_text: String,
        in_nested: bool,
    },
    /// Cursor is at a value position inside a `let X = <module> { ... }`
    /// block for one of the module's declared `arguments {}` parameters.
    /// The handler resolves `module_name` → its source directory →
    /// `arguments` declaration to look up `arg_name`'s `TypeExpr`, then
    /// emits candidates derived from that type (e.g. literal members of
    /// a `'dev' | 'prod'` union). See #2621.
    AfterEqualsInModuleCall {
        module_name: String,
        arg_name: String,
    },
    InsideStructBlock {
        selector: SchemaSelector,
        attr_path: Vec<String>,
    },
    AfterEqualsInStruct {
        selector: SchemaSelector,
        attr_path: Vec<String>,
        field_name: String,
        /// Name of the enclosing `let <binding> = <resource> { ... }` if any.
        /// Used to skip self-references when offering in-scope identifiers
        /// at value position inside a nested struct body (#2624).
        current_binding: Option<String>,
    },
    InsideProviderBlock {
        provider_name: String,
    },
    AfterProviderRegion {
        provider_name: String,
        region_prefix: Option<String>,
    },
    InTypePosition,
    /// Cursor is at attribute-name position inside `directives { | }`
    /// (#2873). Suggests the four directive keys: `force_delete`,
    /// `create_before_destroy`, `prevent_destroy`, `depends_on`.
    InsideDirectivesBlock,
    /// Cursor is inside `directives { depends_on = [|] }` (#2873).
    /// Suggests sibling resource / wait / module bindings, excluding
    /// the enclosing binding name and any names already in the list.
    InsideDirectivesDependsOnList {
        current_binding: Option<String>,
    },
    /// Cursor is inside `directives { ignore_changes = [|] }`.
    InsideDirectivesIgnoreChangesList {
        selector: SchemaSelector,
    },
    /// Cursor is inside `directives { provider = | }` (carina#2191
    /// Phase 5). Suggests every named provider instance binding
    /// (`let <name> = provider <kind> { ... }`) declared anywhere in
    /// the directory.
    InsideDirectivesProviderValue,
    InsideImportPath {
        partial_path: String,
    },
    InsideUpstreamStateSource {
        partial_path: String,
    },
    /// Cursor is at the iterable position of a `for ... in <HERE>` header
    /// (after the `in` keyword, before any `.` field access). The partial is
    /// whatever the user has typed so far, used by the handler to compute
    /// the replace range.
    ForIterable {
        partial: String,
    },
    None,
}

/// Detect a `let <binding> = upstream_state {` opening line, where `<binding>`
/// is a bare identifier. Used to enter the upstream_state block context.
/// Extract the type annotation from a line that opens an `exports`
/// entry, e.g. `accounts: map(aws_account_id) = { ...` returns
/// `Some("map(AwsAccountId)")`. Returns `None` when the line doesn't
/// match the `<name>: <type> =` shape — either because there's no
/// colon, no equals, or the type portion is empty.
fn extract_exports_entry_type(line: &str) -> Option<String> {
    let (before_eq, _) = line.split_once('=')?;
    let (_name, after_colon) = before_eq.split_once(':')?;
    let type_text = after_colon.trim();
    if type_text.is_empty() {
        return None;
    }
    Some(type_text.to_string())
}

fn is_let_upstream_state_line(trimmed: &str) -> bool {
    let Some((_, rhs)) = crate::let_parse::parse_let_header(trimmed) else {
        return false;
    };
    let Some(rest) = rhs.strip_prefix("upstream_state") else {
        return false;
    };
    // Must be followed by whitespace or `{` to ensure it's the keyword, not a
    // longer identifier like `upstream_states`.
    let next = rest.trim_start();
    next.starts_with('{') || next.is_empty()
}

fn is_let_use_line(trimmed: &str) -> bool {
    let Some((_, rhs)) = crate::let_parse::parse_let_header(trimmed) else {
        return false;
    };
    let Some(rest) = rhs.strip_prefix("use") else {
        return false;
    };
    // Must be followed by whitespace or `{` to ensure it's the keyword, not a
    // longer identifier starting with `use` (e.g. `user_data`). For such
    // identifiers the continuation after stripping `use` starts with an
    // identifier character (`r` for `user_data`), so `trim_start` preserves
    // it and neither `starts_with('{')` nor `is_empty()` matches.
    let next = rest.trim_start();
    next.starts_with('{') || next.is_empty()
}

/// If the cursor sits at the iterable position of a `for <pat> in <partial>`
/// header — i.e. after the `in` keyword and inside (possibly empty) identifier
/// characters — return the partial identifier typed so far. A `.` in the
/// partial means the user has moved past the root binding into field access,
/// which is a separate completion context (see #1996).
fn extract_for_iterable_partial(prefix: &str) -> Option<String> {
    let rest = prefix.trim_start().strip_prefix("for ")?;
    // A real `in` token has whitespace on the left (so `information` can't
    // masquerade) and either whitespace or end-of-prefix on the right (so
    // the moment the cursor lands just past `in` — with no trailing space
    // yet — still fires).
    let after_in = rest.match_indices(" in").find_map(|(idx, _)| {
        let after = &rest[idx + 3..];
        let right_ok = after.is_empty() || after.starts_with(|c: char| c.is_whitespace());
        right_ok.then_some(after.trim_start())
    })?;
    // Anything non-identifier (`.`, `[`, whitespace, `{`, etc.) means the
    // user has moved past the root-binding position — into field access,
    // indexing, or the loop body — all of which are other contexts.
    if !after_in
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(after_in.to_string())
}

/// If the prefix up to `position` ends with `<binding>.<partial>` where
/// `<binding>` matches a `let <binding> = upstream_state { ... }` declared
/// anywhere in `base_path`, return `(binding, partial, source_path)`. The
/// source is returned alongside so the handler doesn't have to re-scan
/// sibling files. Bare `<binding>` (no dot yet) is the ForIterable / value
/// completion surface, not this one.
fn detect_upstream_state_dot(
    text: &str,
    position: Position,
    base_path: Option<&carina_core::paths::ResolvedPath>,
) -> Option<(String, String, String)> {
    let line_idx = position.line as usize;
    let current_line = text.lines().nth(line_idx)?;
    let prefix = crate::position::line_prefix(current_line, position.character);
    let segs = parse_trailing_dotted_segments(prefix, 2)?;
    let [binding, partial] = segs.as_slice() else {
        unreachable!("parse_trailing_dotted_segments returns exactly the requested count");
    };
    let source = resolve_upstream_state_source(text, base_path, binding)?;
    Some((binding.to_string(), partial.to_string(), source))
}

/// Match on `<binding>.<key>.<partial>` (depth-2), where `<binding>` is
/// an `upstream_state` and `<key>` is one of its declared exports. The
/// caller uses the export's `TypeExpr` to descend (struct fields,
/// future map-key recursion, etc.). See #2041.
///
/// Returns `None` when the prefix isn't depth-2 shape or when
/// `<binding>` isn't a known upstream-state — in which case the
/// dispatcher falls through to the depth-1 detector or further down.
fn detect_upstream_state_depth2_dot(
    text: &str,
    position: Position,
    base_path: Option<&carina_core::paths::ResolvedPath>,
) -> Option<UpstreamDepth2Match> {
    let line_idx = position.line as usize;
    let current_line = text.lines().nth(line_idx)?;
    let prefix = crate::position::line_prefix(current_line, position.character);
    let segs = parse_trailing_dotted_segments(prefix, 3)?;
    let [binding, key, partial] = segs.as_slice() else {
        unreachable!("parse_trailing_dotted_segments returns exactly the requested count");
    };
    let source = resolve_upstream_state_source(text, base_path, binding)?;
    Some(UpstreamDepth2Match {
        binding: binding.to_string(),
        key: key.to_string(),
        partial: partial.to_string(),
        source,
    })
}

/// Result of [`detect_upstream_state_depth2_dot`]. Named fields keep
/// the four positional `String`s from being reordered at call sites.
struct UpstreamDepth2Match {
    binding: String,
    key: String,
    partial: String,
    source: String,
}

/// Returns a bare identifier partial after interpolation-expression trivia.
/// The partial may follow `${`, `(`, `,`, or an arithmetic operator; spaces, tabs, and physical
/// newlines between that delimiter and the partial are accepted. Returns
/// `None` past a dot (the depth-1/depth-2 detectors cover those), outside an
/// interpolation, or inside a nested string/comment.
fn detect_interpolation_bare_partial(text: &str, position: Position) -> Option<String> {
    let line_idx = position.line as usize;
    let lines: Vec<&str> = text.split('\n').collect();
    let current_line = *lines.get(line_idx)?;
    if !lines[..=line_idx]
        .iter()
        .any(|line| line.as_bytes().contains(&b'$'))
    {
        return None;
    }

    let line_prefix = crate::position::line_prefix(current_line, position.character);

    let mut tail_start = line_prefix.len();
    for (idx, ch) in line_prefix.char_indices().rev() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            tail_start = idx;
        } else {
            break;
        }
    }
    let partial = &line_prefix[tail_start..];

    let mut cursor_prefix = lines[..line_idx].join("\n");
    if line_idx > 0 {
        cursor_prefix.push('\n');
    }
    cursor_prefix.push_str(line_prefix);
    let lexed = crate::lex::lex(&cursor_prefix);
    if !lexed.at_end_inside_interpolation_code() {
        return None;
    }
    let boundary = lexed.last_significant_interpolation_code_token(partial.chars().count())?;
    if !matches!(
        boundary,
        crate::lex::InterpolationCodeToken::Start
            | crate::lex::InterpolationCodeToken::Character(
                '(' | ',' | '+' | '-' | '*' | '/' | '%'
            )
    ) {
        return None;
    }

    Some(partial.to_string())
}

/// Walk back from the end of `prefix` collecting the trailing run of
/// `<id>(.<id>)*<.partial>` (where `partial` may be empty after a
/// trailing `.`). Returns exactly `n` segments — earliest first — or
/// `None` if the run is too short, contains non-identifier characters,
/// or any non-trailing segment is empty / starts with a digit. The
/// trailing segment (`partial`) is allowed to be empty so completion
/// fires the moment the user types the dot.
fn parse_trailing_dotted_segments(prefix: &str, n: usize) -> Option<Vec<&str>> {
    debug_assert!(n >= 2, "trailing-dot parse needs at least one dot");
    // Walk back across `n - 1` dots, validating identifier chars between
    // them. The trailing segment is allowed to be empty.
    let last_dot = prefix.rfind('.')?;
    let trailing = &prefix[last_dot + 1..];
    if !trailing
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let mut segments_rev: Vec<&str> = vec![trailing];
    let mut cursor = &prefix[..last_dot];
    while segments_rev.len() < n - 1 {
        let dot = cursor.rfind('.')?;
        let seg = &cursor[dot + 1..];
        if !is_identifier(seg) {
            return None;
        }
        segments_rev.push(seg);
        cursor = &cursor[..dot];
    }
    // The first segment is whatever non-identifier-bounded run sits at
    // the tail of `cursor` — the binding name. Its leading char must
    // start an identifier; any non-identifier before it is fine.
    let first_start = cursor
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map(|i| i + 1)
        .unwrap_or(0);
    let first = &cursor[first_start..];
    if !is_identifier(first) {
        return None;
    }
    segments_rev.push(first);
    segments_rev.reverse();
    Some(segments_rev)
}

fn is_identifier(s: &str) -> bool {
    carina_core::utils::is_identifier_safe(s)
}

/// Range covering the trailing `partial` characters at `position` —
/// what `text_edit` should replace when the editor accepts a candidate.
fn range_for_partial(position: Position, partial: &str) -> Range {
    let partial_chars = crate::position::char_len(partial);
    Range {
        start: Position {
            line: position.line,
            character: position.character.saturating_sub(partial_chars),
        },
        end: position,
    }
}

/// Look up the `source = '...'` path for `binding` declared in any
/// sibling `.crn` file under `base_path`. Returns `None` when the
/// binding isn't declared as an `upstream_state` anywhere visible.
fn resolve_upstream_state_source(
    text: &str,
    base_path: Option<&carina_core::paths::ResolvedPath>,
    binding: &str,
) -> Option<String> {
    let mut src_buf = DslSourceStorage::default();
    let src = DslSource::resolve_directory(text, base_path, &mut src_buf);
    collect_upstream_state_bindings(src).get(binding).cloned()
}

/// Return every `let <name> = upstream_state { source = '...' }` declared
/// in `src` as a map from binding name to source path (relative, as written).
///
/// Intentionally does a text scan rather than going through `parse_directory`:
/// completion runs on partial, often syntactically invalid buffers. We only
/// need binding → source to feed `resolve_upstream_exports`, which then
/// parses the *upstream* directory (separate from the downstream buffer).
fn collect_upstream_state_bindings(src: DslSource<'_>) -> indexmap::IndexMap<String, String> {
    let mut out = indexmap::IndexMap::new();
    scan_upstream_state_let(src.merged_text(), &mut out);
    out
}

/// Line-by-line state machine that captures `let <name> = upstream_state { ... }`
/// and the first `source = '...'` inside its body. Handles both the common
/// multi-line form and the single-line
/// `let x = upstream_state { source = '...' }`.
///
/// A bare `find("let ")` walk would match `let ` embedded in comments or
/// string literals; requiring `let` at the start of a trimmed line dodges
/// those false positives.
fn scan_upstream_state_let(text: &str, out: &mut indexmap::IndexMap<String, String>) {
    let mut pending: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some((name, rhs)) = crate::let_parse::parse_let_header(line) {
            // Any new `let` ends a previous `upstream_state` search window,
            // preventing a sibling block's `source` from being misattributed.
            pending = None;
            let rhs_after = rhs.strip_prefix("upstream_state").map(str::trim_start);
            if let Some(after_keyword) = rhs_after {
                if let Some(body) = after_keyword.strip_prefix('{')
                    && let Some(src) = find_source_in_line(body)
                {
                    out.insert(name.to_string(), src);
                    continue;
                }
                pending = Some(name.to_string());
            }
            continue;
        }
        if let Some(binding) = &pending {
            if let Some(src) = find_source_in_line(trimmed) {
                out.insert(binding.clone(), src);
                pending = None;
                continue;
            }
            if trimmed.starts_with('}') {
                pending = None;
            }
        }
    }
}

/// If `segment` (a single line or the tail of one) contains `source = '...'`
/// or `source = "..."`, return the inner string.
fn find_source_in_line(segment: &str) -> Option<String> {
    let trimmed = segment.trim_start();
    let rest = trimmed.strip_prefix("source")?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let inner = &rest[quote.len_utf8()..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

/// If `prefix` ends with `source = '<partial>` or `source = "<partial>`
/// (unclosed quote of either kind), return `<partial>`. Otherwise return
/// `None`.
fn extract_upstream_source_partial(prefix: &str) -> Option<String> {
    let trimmed = prefix.trim_start();
    parse_source_partial_from(trimmed)
}

/// Same as `extract_upstream_source_partial`, but searches for the last
/// occurrence of `source = '…` / `source = "…` anywhere within `prefix`
/// (not just at its trimmed start). Needed for single-line shapes like
/// `let x = use { source = '<cursor>` where the prefix carries the full
/// let header, not just the attribute.
fn extract_source_partial_anywhere(prefix: &str) -> Option<String> {
    let mut search_from = prefix.len();
    while let Some(idx) = prefix[..search_from].rfind("source") {
        // Treat only the source keyword as a standalone identifier — reject
        // matches where it's a suffix of a longer identifier like `my_source`.
        let boundary_ok = idx == 0
            || !prefix[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if boundary_ok && let Some(partial) = parse_source_partial_from(&prefix[idx..]) {
            return Some(partial);
        }
        if idx == 0 {
            break;
        }
        search_from = idx;
    }
    None
}

/// Parse `source = '<partial>` (or with `"`) starting exactly at `s`.
/// Used by both [`extract_upstream_source_partial`] and
/// [`extract_source_partial_anywhere`].
fn parse_source_partial_from(s: &str) -> Option<String> {
    let rest = s.strip_prefix("source")?;
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let (quote, rest) = if let Some(r) = rest.strip_prefix('\'') {
        ('\'', r)
    } else {
        ('"', rest.strip_prefix('"')?)
    };
    if rest.contains(quote) {
        return None;
    }
    Some(rest.to_string())
}

#[cfg(test)]
mod helper_tests {
    use super::{
        detect_interpolation_bare_partial, extract_source_partial_anywhere,
        extract_upstream_source_partial, is_let_use_line,
    };
    use tower_lsp::lsp_types::Position;

    fn pos_at_end(text: &str) -> Position {
        let last = text.lines().last().unwrap_or("");
        Position {
            line: text.lines().count().saturating_sub(1) as u32,
            character: crate::position::char_len(last),
        }
    }

    #[test]
    fn interpolation_bare_partial_after_open_brace() {
        let text = "policy = \"arn:${";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)).as_deref(),
            Some("")
        );
    }

    #[test]
    fn interpolation_bare_partial_with_typed_chars() {
        let text = "policy = \"arn:${o";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)).as_deref(),
            Some("o")
        );
    }

    #[test]
    fn interpolation_bare_partial_after_inline_whitespace() {
        let text = "policy = \"arn:${ \t ab";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)).as_deref(),
            Some("ab")
        );
    }

    #[test]
    fn interpolation_bare_partial_after_newline() {
        let text = "policy = \"arn:${\n  ab";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)).as_deref(),
            Some("ab")
        );

        for text in ["p = \"${\n", "p = \"${join('-',\n"] {
            assert_eq!(
                detect_interpolation_bare_partial(text, Position::new(1, 0)).as_deref(),
                Some(""),
                "completion must fire at column zero inside {text:?}"
            );
        }
    }

    #[test]
    fn heredoc_interpolation_bare_partial_does_not_cross_physical_line() {
        for text in ["v = <<EOT\n${\nab", "v = <<EOT\n${join(\nab"] {
            assert_eq!(
                detect_interpolation_bare_partial(text, pos_at_end(text)),
                None,
                "heredoc interpolation state must end at the physical newline in {text:?}"
            );
        }

        let text = "v = <<EOT\n${join(\n";
        assert_eq!(
            detect_interpolation_bare_partial(text, Position::new(2, 0)),
            None,
            "heredoc interpolation state must be closed before the empty next line"
        );
    }

    #[test]
    fn heredoc_interpolation_bare_partial_on_same_physical_line() {
        for (text, expected) in [
            ("v = <<EOT\n${ab", "ab"),
            ("v = <<EOT\n${join(", ""),
            ("v = <<EOT\n${join(a, b", "b"),
        ] {
            assert_eq!(
                detect_interpolation_bare_partial(text, pos_at_end(text)).as_deref(),
                Some(expected),
                "completion must use the heredoc state before its line is finalized in {text:?}"
            );
        }
    }

    #[test]
    fn interpolation_bare_partial_after_argument_delimiter() {
        for text in ["policy = \"${join( ab", "policy = \"${join('-', ab"] {
            assert_eq!(
                detect_interpolation_bare_partial(text, pos_at_end(text)).as_deref(),
                Some("ab"),
                "completion must fire after an expression delimiter in {text:?}"
            );
        }
    }

    #[test]
    fn interpolation_bare_partial_after_each_integer_operator() {
        for operator in ["+", "-", "*", "/", "%"] {
            let text = format!("value = \"${{count {operator} par");
            assert_eq!(
                detect_interpolation_bare_partial(&text, pos_at_end(&text)).as_deref(),
                Some("par"),
                "operator {operator}",
            );
        }
    }

    #[test]
    fn interpolation_bare_partial_after_comment_trivia() {
        let text = "p = \"${f( // note\n";
        assert_eq!(
            detect_interpolation_bare_partial(text, Position::new(1, 0)).as_deref(),
            Some("")
        );

        let text = "p = \"${f(/*c*/ ab";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)).as_deref(),
            Some("ab")
        );
    }

    #[test]
    fn interpolation_bare_partial_rejected_after_dot() {
        // After a dot, depth-1/depth-2 detectors take over — the bare
        // detector must decline.
        let text = "policy = \"arn:${orgs.";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)),
            None
        );
    }

    #[test]
    fn interpolation_bare_partial_rejected_outside_string() {
        // `${` outside a double-quoted string isn't an interpolation.
        let text = "policy = ${";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)),
            None
        );
    }

    #[test]
    fn interpolation_bare_partial_rejected_in_single_quoted_string() {
        // Single-quoted strings are literal-only — `${` is not an
        // interpolation there.
        let text = "policy = '${";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)),
            None
        );
    }

    #[test]
    fn interpolation_bare_partial_rejected_when_dollar_is_escaped() {
        // `\${` is a literal `${`, not an interpolation opener.
        let text = "policy = \"arn:\\${";
        assert_eq!(
            detect_interpolation_bare_partial(text, pos_at_end(text)),
            None
        );
    }

    #[test]
    fn interpolation_bare_partial_rejected_inside_line_comment() {
        for text in ["policy = \"${x // (ab", "policy = \"${x # ,ab"] {
            assert_eq!(
                detect_interpolation_bare_partial(text, pos_at_end(text)),
                None,
                "completion must not inspect interpolation comment text in {text:?}"
            );
        }
    }

    #[test]
    fn single_quote_unclosed_returns_partial() {
        assert_eq!(
            extract_upstream_source_partial("source = '"),
            Some(String::new())
        );
        assert_eq!(
            extract_upstream_source_partial("source = '../ot"),
            Some("../ot".to_string())
        );
    }

    #[test]
    fn double_quote_unclosed_returns_partial() {
        assert_eq!(
            extract_upstream_source_partial("source = \""),
            Some(String::new())
        );
        assert_eq!(
            extract_upstream_source_partial("source = \"../ot"),
            Some("../ot".to_string())
        );
    }

    #[test]
    fn closed_quotes_return_none() {
        assert_eq!(extract_upstream_source_partial("source = '../x'"), None);
        assert_eq!(extract_upstream_source_partial("source = \"../x\""), None);
    }

    #[test]
    fn missing_pieces_return_none() {
        assert_eq!(extract_upstream_source_partial(""), None);
        assert_eq!(extract_upstream_source_partial("source"), None);
        assert_eq!(extract_upstream_source_partial("source ="), None);
        assert_eq!(extract_upstream_source_partial("source = ../x"), None);
    }

    #[test]
    fn anywhere_finds_partial_after_let_header() {
        // Single-line `let x = use { source = '../x` shape: the attribute
        // sits after the `let` / `use` / `{` tokens on the same line.
        assert_eq!(
            extract_source_partial_anywhere("let x = use { source = './modules/"),
            Some("./modules/".to_string())
        );
        assert_eq!(
            extract_source_partial_anywhere("let x = use { source = \"./modules/"),
            Some("./modules/".to_string())
        );
    }

    #[test]
    fn anywhere_respects_identifier_boundary() {
        // `my_source` ends in `source` but is a different identifier — must
        // not be matched.
        assert_eq!(
            extract_source_partial_anywhere("let x = use { my_source = './m/"),
            None
        );
    }

    #[test]
    fn anywhere_returns_none_when_quote_is_closed() {
        assert_eq!(
            extract_source_partial_anywhere("let x = use { source = './m' }"),
            None
        );
    }

    #[test]
    fn is_let_use_accepts_common_shapes() {
        assert!(is_let_use_line("let x = use { source = './m' }"));
        assert!(is_let_use_line("let x = use {"));
        assert!(is_let_use_line("let x = use{"));
    }

    #[test]
    fn is_let_use_rejects_near_misses() {
        // A longer identifier starting with `use` must not be mistaken for
        // the keyword.
        assert!(!is_let_use_line("let x = user_data"));
        // `read`, `upstream_state`, etc. live on other let RHS shapes.
        assert!(!is_let_use_line("let x = read awscc.ec2.Vpc { }"));
        assert!(!is_let_use_line("let x = upstream_state { source = '..' }"));
    }
}
