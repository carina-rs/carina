#[path = "support/credential_defaults.rs"]
mod credential_defaults_fixture;
#[path = "support/provider_secrets.rs"]
mod fixture;
use carina_core::paths::ResolvedPath;
use fixture::command_output;
use fixture::*;

#[path = "../../carina-core/tests/support/provider_secrets.rs"]
mod schema_fixture;

#[test]
fn provider_trace_filter_excludes_compiler_trace() {
    use log::{Level, Log, Metadata};
    let logger = env_logger::Builder::new()
        .parse_filters(fixture::TRACE_FILTER)
        .build();
    for target in [
        "carina",
        "carina_cli::wiring",
        "carina_core::provider_text",
        "carina_plugin_host::wasm_factory",
    ] {
        assert!(
            logger.enabled(
                &Metadata::builder()
                    .target(target)
                    .level(Level::Trace)
                    .build()
            ),
            "{target}"
        );
    }
    for target in [
        "cranelift",
        "cranelift_codegen::isa",
        "cranelift_frontend",
        "wasmtime::runtime",
        "wasmtime_internal_cranelift",
        "regalloc2",
        "winch_codegen",
        "gimli",
        "object",
        "wasmparser",
    ] {
        assert!(
            !logger.enabled(
                &Metadata::builder()
                    .target(target)
                    .level(Level::Trace)
                    .build()
            ),
            "{target}"
        );
    }
}

#[test]
fn validate_and_lsp_provider_secret_diagnostics_match_code_message_and_full_span() {
    use std::sync::Arc;
    use tower_lsp::lsp_types::{DiagnosticSeverity, NumberOrString};
    let snapshot = Arc::new(schema_fixture::snapshot());
    let engine =
        carina_lsp::diagnostics::DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    for &(case, code, _) in schema_fixture::CASES {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/provider_secrets")
            .join(case);
        let cli = carina_cli::commands::validate::validate_diagnostics_with_factories(
            &carina_core::paths::ResolvedPath::new(&root).unwrap(),
            carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                schema_fixture::Factory,
            )]),
            Default::default(),
        );
        let expected = cli.json["errors"].as_array().unwrap();
        assert_eq!(expected.len(), 1, "{case}: {}", cli.json);
        assert_eq!(expected[0]["code"], code, "{case}: {}", cli.json);
        let path = root.join("providers.crn");
        let doc = carina_lsp::document::Document::new_with_path(
            std::fs::read_to_string(&path).unwrap(),
            path.clone(),
            Arc::new(snapshot.provider_context().as_provider_context().clone()),
        );
        let lsp = engine.analyze(&doc, Some(&path));
        let actual: Vec<_> = lsp
            .iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert_eq!(actual.len(), 1, "{case}: {lsp:?}");
        assert_eq!(
            actual[0].code,
            Some(NumberOrString::String(code.into())),
            "{case}: {lsp:?}"
        );
        assert_eq!(
            actual[0].message,
            expected[0]["message"].as_str().unwrap(),
            "{case}"
        );
        let range = &expected[0]["location"]["range"];
        assert_eq!(
            u64::from(actual[0].range.start.line) + 1,
            range["start"]["line"].as_u64().unwrap(),
            "{case}"
        );
        assert_eq!(
            u64::from(actual[0].range.start.character) + 1,
            range["start"]["column"].as_u64().unwrap(),
            "{case}"
        );
        assert_eq!(
            u64::from(actual[0].range.end.line) + 1,
            range["end"]["line"].as_u64().unwrap(),
            "{case}"
        );
        assert_eq!(
            u64::from(actual[0].range.end.character) + 1,
            range["end"]["column"].as_u64().unwrap(),
            "{case}"
        );
    }
}

#[test]
fn public_provider_cli_lsp_diagnostics_match() {
    use std::sync::Arc;
    use tower_lsp::lsp_types::DiagnosticSeverity;
    let snapshot = Arc::new(schema_fixture::snapshot());
    let engine =
        carina_lsp::diagnostics::DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    for case in ["direct_env", "optional_absent", "public"] {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/provider_secrets")
            .join(case);
        let cli = carina_cli::commands::validate::validate_diagnostics_with_factories(
            &carina_core::paths::ResolvedPath::new(&root).unwrap(),
            carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                schema_fixture::Factory,
            )]),
            Default::default(),
        );
        let expected = cli.json["errors"].as_array().cloned().unwrap_or_default();
        assert!(expected.is_empty(), "{case}: {}", cli.json);
        for name in ["main.crn", "providers.crn", "backend.crn"] {
            let file = ResolvedPath::new(root.join(name)).unwrap();
            let path = file.source_label();
            let document = carina_lsp::document::Document::new_with_path(
                file.read_to_string().unwrap(),
                path.clone(),
                Arc::new(snapshot.provider_context().as_provider_context().clone()),
            );
            let all = engine.analyze(&document, Some(&path));
            let actual: Vec<_> = all
                .iter()
                .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert!(actual.is_empty(), "{case}/{name}: {all:?}");
        }
    }
}

#[test]
fn module_provider_cli_lsp_rejections_keep_existing_ownership() {
    use std::sync::Arc;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/provider_secrets/module");
    let cli = carina_cli::commands::validate::validate_diagnostics_with_factories(
        &carina_core::paths::ResolvedPath::new(&root).unwrap(),
        carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(
            schema_fixture::Factory,
        )]),
        Default::default(),
    );
    let errors = cli.json["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{}", cli.json);
    assert_eq!(
        errors[0]["message"],
        "child: provider blocks are not allowed inside modules. Define providers at the root configuration level."
    );
    assert!(errors[0]["code"].is_null(), "{}", cli.json);
    assert!(errors[0]["location"].is_null(), "{}", cli.json);
    let snapshot = Arc::new(schema_fixture::snapshot());
    let engine =
        carina_lsp::diagnostics::DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    let file = ResolvedPath::new(root.join("child/providers.crn")).unwrap();
    let path = file.source_label();
    let document = carina_lsp::document::Document::new_with_path(
        file.read_to_string().unwrap(),
        path.clone(),
        Arc::new(snapshot.provider_context().as_provider_context().clone()),
    );
    let all = engine.analyze(&document, Some(&path));
    let actual: Vec<_> = all
        .iter()
        .filter(|diagnostic| {
            diagnostic
                .message
                .contains("provider blocks are not allowed inside modules")
        })
        .collect();
    assert_eq!(actual.len(), 1, "{all:?}");
    assert_eq!(
        actual[0].message,
        "provider blocks are not allowed inside modules. Define providers at the root configuration level."
    );
    assert!(actual[0].code.is_none());
    assert_eq!(
        actual[0].range.start,
        tower_lsp::lsp_types::Position::new(0, 0)
    );
    assert_eq!(
        actual[0].range.end,
        tower_lsp::lsp_types::Position::new(0, "provider acme".len() as u32)
    );
}

fn validate(case: &str, message: Option<&str>) {
    let fixture = Fixture::new(case);
    validate_fixture(&fixture, case, message);
}
fn validate_cases(cases: &[&str], message: &str) {
    let fixture = Fixture::new(cases[0]);
    for case in cases {
        fixture.replace_sources(case);
        validate_fixture(&fixture, case, Some(message));
    }
}
fn validate_fixture(fixture: &Fixture, case: &str, message: Option<&str>) {
    let output = fixture.run(&["validate", ".", "--json"], None);
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", text(&output)));
    if let Some(message) = message {
        assert!(!output.status.success(), "{}", text(&output));
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{report}");
        assert_eq!(errors[0]["message"], message);
        assert_eq!(
            errors[0]["code"],
            if case == "missing" {
                "provider-secret-missing"
            } else if case.ends_with("intrinsic") {
                "secret-position"
            } else {
                "provider-secret-form"
            }
        );
        let range = &errors[0]["location"]["range"];
        assert_eq!(
            range["start"]["line"],
            if case == "missing" { 1 } else { 4 }
        );
        assert_eq!(
            range["start"]["column"],
            if case == "missing" { 1 } else { 15 }
        );
        assert!(
            errors[0]["location"]["file"]
                .as_str()
                .unwrap()
                .ends_with("providers.crn")
        );
        assert!(!text(&output).contains("lit-tok"));
    } else {
        success(&output);
    }
}
const FORM: &str =
    "api_token is a secret attribute of provider acme; write env(\"NAME\") directly.";
#[test]
fn direct_literal_env_is_accepted_without_reading_environment() {
    validate("direct_env", None);
}
#[test]
fn required_secret_without_default_is_missing() {
    validate(
        "missing",
        Some("provider acme requires secret attribute api_token; write api_token = env(\"NAME\")."),
    );
}
#[test]
fn optional_secret_without_default_is_absent() {
    validate("optional_absent", None);
}
#[test]
fn secret_literal_is_rejected_without_echo() {
    validate("literal", Some(FORM));
}
#[test]
fn secret_interpolation_is_rejected() {
    validate("interpolation", Some(FORM));
}
#[test]
fn secret_binding_reference_is_rejected_syntactically() {
    validate("binding", Some(FORM));
}
#[test]
fn secret_upstream_reference_is_rejected_syntactically() {
    validate("upstream", Some(FORM));
}
#[test]
fn secret_builtin_and_user_function_calls_are_rejected() {
    validate_cases(&["builtin", "user_function"], FORM);
}
#[test]
fn secret_env_argument_requires_plain_literal() {
    validate_cases(
        &["env_binding", "env_interpolation"],
        "api_token is a secret attribute of provider acme; the argument of env() must be a string literal.",
    );
}
#[test]
fn secret_coalesce_and_other_forms_are_rejected() {
    validate("coalesce", Some(FORM));
}
#[test]
fn secret_intrinsics_keep_only_secret_position_error() {
    validate_cases(
        &["secret_intrinsic", "decrypt_intrinsic"],
        "secret() and decrypt() cannot be used in provider or backend configuration.",
    );
}
#[test]
fn authored_secret_reaches_initialize_as_string_without_guest_env() {
    let fixture = Fixture::new("direct_env");
    let output = fixture.run(&["apply", ".", "--auto-approve"], Some(TOKEN));
    success(&output);
    redacted(&output);
    let state = String::from_utf8(fixture.state().unwrap()).unwrap();
    let wire: serde_json::Value = serde_json::from_str(&state).unwrap();
    let receipt = &wire["resources"][0]["current"]["attributes"];
    assert_eq!(receipt["received"], true, "{state}");
    assert_eq!(receipt["guest_env_absent"], true, "{state}");
    assert!(!state.contains(TOKEN));
}
fn missing(value: Option<&str>, suffix: &str) {
    let fixture = Fixture::new("direct_env");
    for optional in [false, true] {
        if optional {
            fixture.providers("provider acme { source = \"file://acme.wasm\" api_token = env(\"OTHER_TOKEN\") opt_token = env(\"FOO_TOKEN\") }\n");
        }
        let output = fixture.run_with(&["plan", "."], value, Some(TOKEN));
        assert!(!output.status.success(), "{}", text(&output));
        let attr = if optional { "opt_token" } else { "api_token" };
        assert!(text(&output).contains(&format!("provider acme: secret attribute {attr} reads environment variable FOO_TOKEN, which is {suffix}")), "{}", text(&output));
        assert!(fixture.state().is_none());
    }
}
#[test]
fn authored_secret_unset_errors_for_required_and_optional() {
    missing(None, "not set");
}
#[test]
fn authored_secret_empty_errors_for_required_and_optional() {
    missing(Some(""), "empty");
}
#[test]
fn human_plan_omits_provider_configuration() {
    let fixture = Fixture::new("direct_env");
    let output = fixture.run(&["plan", "."], Some(TOKEN));
    success(&output);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("api_token"));
    assert!(!text(&output).contains(TOKEN));
}
#[test]
fn provider_configuration_is_absent_from_state() {
    let fixture = Fixture::new("direct_env");
    success(&fixture.run(&["apply", ".", "--auto-approve"], Some(TOKEN)));
    let bytes = fixture.state().unwrap();
    let state = String::from_utf8(bytes).unwrap();
    assert!(!state.contains("api_token"));
    assert!(!state.contains(TOKEN));
    assert!(!state.contains("FOO_TOKEN"));
}
fn read_only(command: &[&str]) {
    let fixture = Fixture::new("direct_env");
    for optional in [false, true] {
        if optional {
            fixture.providers("provider acme { source = \"file://acme.wasm\" api_token = env(\"OTHER_TOKEN\") opt_token = env(\"FOO_TOKEN\") }\n");
        }
        for value in [Some(TOKEN), None, Some("")] {
            success(&fixture.run_with(&["apply", ".", "--auto-approve"], Some(TOKEN), Some(TOKEN)));
            let before = fixture.state();
            let output = fixture.run_with(command, value, Some(TOKEN));
            if value == Some(TOKEN) {
                success(&output);
                redacted(&output);
            } else {
                assert!(!output.status.success(), "{}", text(&output));
                let attribute = if optional { "opt_token" } else { "api_token" };
                let reason = if value.is_none() { "not set" } else { "empty" };
                assert!(text(&output).contains(&format!("provider acme: secret attribute {attribute} reads environment variable FOO_TOKEN, which is {reason}")), "{}", text(&output));
                assert_eq!(fixture.state(), before);
            }
        }
    }
}
#[test]
fn destroy_resolves_provider_secrets() {
    read_only(&["destroy", ".", "--auto-approve"]);
}
#[test]
fn state_refresh_resolves_provider_secrets() {
    read_only(&["state", "refresh", "."]);
}
#[test]
fn public_provider_forms_and_json_are_unchanged() {
    let fixture = Fixture::new("public");
    for form in ["\"ap-northeast-1\"", "region", "lower(\"AP-NORTHEAST-1\")"] {
        fixture.providers(&format!("provider acme {{ source = \"file://acme.wasm\" region = {form} api_token = env(\"FOO_TOKEN\") }}\n"));
        let output = fixture.run(&["plan", ".", "--json"], Some(TOKEN));
        success(&output);
        let wire: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            wire["provider_configs"][0]["attributes"]["region"],
            serde_json::json!({"String":"ap-northeast-1"})
        );
    }
}
#[test]
fn module_provider_rejection_is_unchanged() {
    let fixture = Fixture::new("module");
    let output = fixture.run(&["validate", "."], None);
    assert!(!output.status.success());
    assert!(text(&output).contains("provider blocks are not allowed inside modules. Define providers at the root configuration level."), "{}", text(&output));
}

fn module_secret_form_keeps_module_error(case: &str, args: &[&str]) {
    let fixture = Fixture::new(case);
    let output = fixture.run(args, Some(TOKEN));
    let text = text(&output);
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("provider blocks are not allowed inside modules. Define providers at the root configuration level."), "{text}");
    assert!(!text.contains("provider-secret-missing"), "{text}");
    assert!(!text.contains("provider-secret-form"), "{text}");
}

#[test]
fn module_missing_secret_plan_keeps_module_error() {
    module_secret_form_keeps_module_error("module_missing_secret", &["plan", "."]);
}
#[test]
fn module_literal_secret_plan_keeps_module_error() {
    module_secret_form_keeps_module_error("module_literal_secret", &["plan", "."]);
}
#[test]
fn module_missing_secret_destroy_keeps_module_error() {
    module_secret_form_keeps_module_error(
        "module_missing_secret",
        &["destroy", ".", "--auto-approve"],
    );
}
#[test]
fn module_literal_secret_destroy_keeps_module_error() {
    module_secret_form_keeps_module_error(
        "module_literal_secret",
        &["destroy", ".", "--auto-approve"],
    );
}
#[test]
fn module_missing_secret_refresh_keeps_module_error() {
    module_secret_form_keeps_module_error("module_missing_secret", &["state", "refresh", "."]);
}
#[test]
fn module_literal_secret_refresh_keeps_module_error() {
    module_secret_form_keeps_module_error("module_literal_secret", &["state", "refresh", "."]);
}

#[test]
fn module_missing_secret_validate_keeps_module_error() {
    module_secret_form_keeps_module_error("module_missing_secret", &["validate", "."]);
}
#[test]
fn module_literal_secret_validate_keeps_module_error() {
    module_secret_form_keeps_module_error("module_literal_secret", &["validate", "."]);
}
#[test]
fn module_missing_secret_apply_keeps_module_error() {
    module_secret_form_keeps_module_error(
        "module_missing_secret",
        &["apply", ".", "--auto-approve"],
    );
}
#[test]
fn module_literal_secret_apply_keeps_module_error() {
    module_secret_form_keeps_module_error(
        "module_literal_secret",
        &["apply", ".", "--auto-approve"],
    );
}

#[test]
fn module_secret_forms_keep_cli_lsp_module_diagnostics() {
    use std::sync::Arc;
    use tower_lsp::lsp_types::DiagnosticSeverity;
    for case in ["module_missing_secret", "module_literal_secret"] {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/provider_secrets")
            .join(case);
        let cli = carina_cli::commands::validate::validate_diagnostics_with_factories(
            &ResolvedPath::new(&root).unwrap(),
            carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                schema_fixture::Factory,
            )]),
            Default::default(),
        );
        let errors = cli.json["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{case}: {}", cli.json);
        assert_eq!(
            errors[0]["message"],
            "child: provider blocks are not allowed inside modules. Define providers at the root configuration level."
        );
        assert!(errors[0]["code"].is_null(), "{case}: {}", cli.json);
        let snapshot = Arc::new(schema_fixture::snapshot());
        let engine = carina_lsp::diagnostics::DiagnosticEngine::new(
            Arc::clone(&snapshot),
            vec!["acme".into()],
        );
        let file = ResolvedPath::new(root.join("child/providers.crn")).unwrap();
        let path = file.source_label();
        let document = carina_lsp::document::Document::new_with_path(
            file.read_to_string().unwrap(),
            path.clone(),
            Arc::new(snapshot.provider_context().as_provider_context().clone()),
        );
        let all = engine.analyze(&document, Some(&path));
        let errors: Vec<_> = all
            .iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert_eq!(errors.len(), 1, "{case}: {all:?}");
        assert_eq!(
            errors[0].message,
            "provider blocks are not allowed inside modules. Define providers at the root configuration level."
        );
        assert!(errors[0].code.is_none(), "{case}: {all:?}");
        assert_eq!(
            errors[0].range.start,
            tower_lsp::lsp_types::Position::new(0, 0)
        );
        assert_eq!(
            errors[0].range.end,
            tower_lsp::lsp_types::Position::new(0, "provider acme".len() as u32)
        );
    }
}

#[test]
fn required_default_validation_never_reads_environment_or_passes_secret_to_validate_config() {
    use std::sync::Arc;
    use tower_lsp::lsp_types::{DiagnosticSeverity, NumberOrString};
    let snapshot = Arc::new(schema_fixture::default_snapshot());
    let engine =
        carina_lsp::diagnostics::DiagnosticEngine::new(Arc::clone(&snapshot), vec!["acme".into()]);
    for case in ["defaults", "defaults_literal"] {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/provider_secrets")
            .join(case);
        let cli = carina_cli::commands::validate::validate_diagnostics_with_factories(
            &ResolvedPath::new(&root).unwrap(),
            carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                schema_fixture::DefaultFactory,
            )]),
            Default::default(),
        );
        let errors = cli.json["errors"].as_array().cloned().unwrap_or_default();
        for name in ["main.crn", "providers.crn", "backend.crn"] {
            let path = root.join(name);
            let doc = carina_lsp::document::Document::new_with_path(
                std::fs::read_to_string(&path).unwrap(),
                path.clone(),
                Arc::new(snapshot.provider_context().as_provider_context().clone()),
            );
            let all = engine.analyze(&doc, Some(&path));
            let actual: Vec<_> = all
                .iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            if case == "defaults_literal" && name == "providers.crn" {
                assert_eq!(errors.len(), 1, "{}", cli.json);
                assert_eq!(actual.len(), 1, "{all:?}");
                assert_eq!(
                    actual[0].code,
                    Some(NumberOrString::String("provider-secret-form".into()))
                );
                assert_eq!(actual[0].message, errors[0]["message"].as_str().unwrap());
                let range = &errors[0]["location"]["range"];
                assert_eq!(
                    u64::from(actual[0].range.start.line) + 1,
                    range["start"]["line"].as_u64().unwrap()
                );
                assert_eq!(
                    u64::from(actual[0].range.start.character) + 1,
                    range["start"]["column"].as_u64().unwrap()
                );
                assert_eq!(
                    u64::from(actual[0].range.end.line) + 1,
                    range["end"]["line"].as_u64().unwrap()
                );
                assert_eq!(
                    u64::from(actual[0].range.end.character) + 1,
                    range["end"]["column"].as_u64().unwrap()
                );
            } else {
                assert!(actual.is_empty(), "{case}/{name}: {all:?}");
            }
        }
        if case == "defaults" {
            assert!(errors.is_empty(), "{}", cli.json);
        }
    }

    // Exercise the actual guest with populated child environment values too.
    // The fixture emits "validate_config saw ..." whenever a secret is passed.
    let fixture = crate::credential_defaults_fixture::Fixture::new("defaults", true);
    fixture.init();
    let output = fixture.run(
        &["validate", ".", "--json"],
        &[
            ("ACME_TOKEN", TOKEN),
            ("OPT_TOKEN", "private-validation-optional-token"),
        ],
    );
    crate::credential_defaults_fixture::success(&output);
    let output = crate::credential_defaults_fixture::text(&output);
    assert!(!output.contains(TOKEN), "{output}");
    assert!(
        !output.contains("private-validation-optional-token"),
        "{output}"
    );
    assert!(!output.contains("validate_config saw"), "{output}");
}
