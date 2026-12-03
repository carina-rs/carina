//! The production LSP path must report the same authored-call finding as validate.

#[path = "../../carina-cli/tests/support/fn_type_promise.rs"]
#[allow(dead_code)]
mod fixture;

use std::sync::Arc;

use carina_core::{
    EnvironmentSnapshot, parser::ProviderContext, provider::*, schema::SchemaRegistry,
};
use carina_lsp::{document::Document, test_support::Diagnostics};
use fixture::{Directory, PromiseFactory, Scope};
use tower_lsp::lsp_types::DiagnosticSeverity;

fn assert_module_boundary_keeps_body_behavior(alias: bool, role: bool) {
    use tower_lsp::lsp_types::{Position, Range};
    let directory = Directory::new(Scope::Module);
    let (root_source, child_source, expected, start, end) = if role {
        (
            "let a = test.Role { role_name = 'dev' description = 'prod' }\nlet child = use { source = './child' }\nchild { role_name = lower(a.computed_name) }\ntest.Role { role_name = lower(a.computed_name) }\n".to_owned(),
            "arguments { role_name: test.RoleName }\nattributes { name: test.RoleName = role_name }\n".to_owned(),
            fixture::MODULE_ROLE_PROMISE, 20, 42,
        )
    } else {
        let body = if alias {
            "let alias = env\ntest.Sink { name = 'sink' value = pick(alias) }\n"
        } else {
            "test.Sink { name = 'sink' value = pick(env) }\n"
        };
        (
            format!(
                "{}let child = use {{ source = './child' }}\nchild {{ env = src.identifier }}\n",
                fixture::SOURCE
            ),
            format!(
                "arguments {{ env: {} }}\nfn pick(x: {}): String {{ 'accepted' }}\n{body}",
                fixture::ENVIRONMENT,
                fixture::ENVIRONMENT
            ),
            fixture::MODULE_ENV_PROMISE,
            14,
            28,
        )
    };
    std::fs::write(directory.root().join("main.crn"), root_source).unwrap();
    directory.write_source(&child_source);
    let loaded = loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(PromiseFactory) as Box<dyn ProviderFactory>]),
        SchemaRegistry::new(),
        EnvironmentSnapshot::empty(),
    );
    let engine =
        carina_lsp::diagnostics::DiagnosticEngine::new(Arc::new(loaded), vec!["test".into()]);
    let document = |file: &str| {
        let path = directory.root().join(file);
        Document::new_with_path(
            std::fs::read_to_string(&path).unwrap(),
            path,
            Arc::new(ProviderContext::new(EnvironmentSnapshot::empty())),
        )
    };
    let root = document("main.crn");
    let child = document("child/main.crn");
    let report = engine.analyze_document_set(&root, Some(root.source_file()), &[&root, &child]);
    let errors: Vec<_> = report
        .iter()
        .flat_map(|(path, diagnostics)| {
            diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                .map(move |diagnostic| (path, diagnostic))
        })
        .collect();
    assert_eq!(errors.len(), 1, "{report:#?}");
    assert_eq!(errors[0].0, root.source_file());
    assert_eq!(errors[0].1.message, expected);
    assert_eq!(
        errors[0].1.range,
        Range::new(Position::new(2, start), Position::new(2, end))
    );
}

#[test]
fn tp4_module_declared_union_still_proves_the_child_function_call() {
    assert_module_boundary_keeps_body_behavior(false, false);
}

#[test]
fn tp4_module_argument_alias_still_proves_the_child_function_call() {
    assert_module_boundary_keeps_body_behavior(true, false);
}

#[test]
fn tp6_computed_string_resource_attribute_keeps_its_admission() {
    assert_module_boundary_keeps_body_behavior(false, true);
}

#[test]
fn tp1_lsp_rule3_parameter_diagnostic_at_authored_call() {
    let directory = Directory::new(Scope::Root);
    directory.write_source(&format!(
        "{}fn promise(value: {}): String {{ 'accepted' }}\ntest.Sink {{ name = 'sink' value = promise(src.identifier) }}\n",
        fixture::SOURCE,
        fixture::ENVIRONMENT,
    ));
    let loaded = loaded_provider_snapshot_from_factories(
        Arc::new(vec![Box::new(PromiseFactory) as Box<dyn ProviderFactory>]),
        SchemaRegistry::new(),
        EnvironmentSnapshot::empty(),
    );
    let engine = Diagnostics::new(directory.root(), Arc::new(loaded), vec!["test".into()]);
    let path = directory.source_file();
    let document = Document::new_with_path(
        std::fs::read_to_string(&path).unwrap(),
        path.clone(),
        Arc::new(ProviderContext::new(EnvironmentSnapshot::empty())),
    );
    let errors: Vec<_> = engine
        .analyze(&document, Some(&path))
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(
        errors[0].message,
        "function 'promise': parameter 'value' is declared as 'dev' | 'prod', but its argument has type String, so validate cannot prove it fits. Pass a value known at validate, or declare the parameter as String and let the resource attribute that receives it check the value."
    );
    assert_eq!(errors[0].range.start.line, 2, "{errors:#?}");
}
