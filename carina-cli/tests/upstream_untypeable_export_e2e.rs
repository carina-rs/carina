//! Reject an uncheckable upstream export once at every authored use (#4650).

use carina_cli::{
    commands::validate::validate_diagnostics_with_factories,
    test_support::{TestCommandRuntime, run_plan_with_factories},
    wiring::LoadedProviderFactory,
};
use carina_core::paths::ResolvedPath;
use std::fs;
use std::process::{Command, Output};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[path = "support/untypeable_exports.rs"]
mod support;
use support::{Fixture, Kind, OfflineConsumer, SITES};

#[test]
fn declared_upstream_attribute_module_argument_keeps_validate_diagnostics() {
    check_declared_module_argument(
        "up.x.y",
        "upstream_state `up.x` is declared as `String` (a scalar), but `.y` reads it as a struct; scalars have no fields",
    );
}

#[test]
fn declared_upstream_subscript_module_argument_keeps_validate_diagnostics() {
    check_declared_module_argument(
        "up.x[0]",
        "upstream_state `up.x` is declared as `String`; `up.x[0]` does not fit",
    );
}

fn check_declared_module_argument(argument: &str, message: &str) {
    let fixture = Fixture::declared_module_argument(argument);
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        LoadedProviderFactory::for_test(vec![Box::new(
            carina_provider_mock::ConfiguredBuiltinMock::new(
                Default::default(),
                carina_provider_mock::MockScope::memory(),
            ),
        )]),
        Default::default(),
    );
    let json = report.json;
    eprintln!("declared upstream module argument {argument}: {json:#}");
    assert_eq!(json["status"], "error", "{json:#}");
    // Authored and expanded uses retain their ordinary shape findings at
    // the caller; discovery must not add or relocate a parser diagnostic.
    let expected = serde_json::json!({
        "code": null,
        "location": {
            "file": fixture.down.join("main.crn"),
            "range": {
                "start": { "line": 2, "column": 21 },
                "end": { "line": 2, "column": 25 },
            },
        },
        "message": message,
        "severity": "error",
    });
    assert_eq!(
        json["errors"],
        serde_json::json!([expected, expected]),
        "{json:#}"
    );
}

#[test]
fn untypeable_upstream_module_argument_has_one_validate_json_error() {
    let fixture = Fixture::new(Kind::Reexport, SITES[1].1);
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        LoadedProviderFactory::for_test(vec![Box::new(
            carina_provider_mock::ConfiguredBuiltinMock::new(
                Default::default(),
                carina_provider_mock::MockScope::memory(),
            ),
        )]),
        Default::default(),
    );
    assert_json(&fixture, &report.json, &Kind::Reexport.message("x"), "x");
}

fn prepare_plan(fixture: &Fixture, kind: Kind) {
    let backend: carina_state::BackendLock = serde_json::from_value(
        serde_json::json!({"backend_type": "local", "attributes": {"path": "carina.state.json"}}),
    )
    .unwrap();
    for name in ["base", "up", "down"] {
        let directory = fixture.root.path().join(name);
        backend
            .save(&ResolvedPath::new(&directory).unwrap())
            .unwrap();
        if name != "down" {
            let mut state = carina_state::StateFile::new();
            let value = match (name, kind) {
                ("up", Kind::MissingProvider) => serde_json::json!("n"),
                _ => serde_json::json!(5),
            };
            state
                .exports
                .insert("x".into(), serde_json::from_value(value).unwrap());
            state.exports.insert(
                "i".into(),
                serde_json::from_value(serde_json::json!(5)).unwrap(),
            );
            fs::write(
                directory.join("carina.state.json"),
                serde_json::to_vec(&state).unwrap(),
            )
            .unwrap();
        }
    }
}

fn run(fixture: &Fixture, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(&fixture.down)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn")
        .env_remove("CLICOLOR_FORCE")
        .env(
            "CARINA_MOCK_STATE_FILE",
            fixture.down.join("mock-state.json"),
        )
        .env("CARINA_MOCK_OP_LOG", fixture.down.join("operations.log"))
        .args(args)
        .output()
        .unwrap()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "status={}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn prepare_recovery(source: &str) -> Fixture {
    let fixture = Fixture::new(Kind::Reexport, source);
    prepare_plan(&fixture, Kind::Reexport);
    fs::write(
        fixture.down.join("main.crn"),
        "let r = mock.test.resource { name = 'd' comment = 'original' }\n",
    )
    .unwrap();
    assert_success(&run(&fixture, &["apply", "--auto-approve"]));
    fs::write(fixture.down.join("main.crn"), &fixture.source).unwrap();
    assert_eq!(state(&fixture)["resources"].as_array().unwrap().len(), 1);
    fixture
}

fn state(fixture: &Fixture) -> serde_json::Value {
    serde_json::from_slice(&fs::read(fixture.down.join("carina.state.json")).unwrap()).unwrap()
}

fn check_recovery_destroy(source: &str) {
    let fixture = prepare_recovery(source);
    assert_success(&run(&fixture, &["destroy", "--auto-approve"]));
    assert_eq!(state(&fixture)["resources"], serde_json::json!([]));
    let provider: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.down.join("mock-state.json")).unwrap()).unwrap();
    assert_eq!(provider["states"], serde_json::json!({}));
}

#[test]
fn destroy_accepts_untypeable_reexport_in_recovery() {
    check_recovery_destroy("let r = mock.test.resource { name = 'd' comment = up.x }\n");
}

#[test]
fn destroy_skips_ordinary_slot_mismatch_with_upstream_in_recovery() {
    for source in [
        "let n = mock.iam.Role { role_name = 'n' max_session_duration = 3600 }\nlet r = mock.test.resource { name = 'd' comment = n.max_session_duration }\n",
        "fn number(): Int { 5 }\nlet r = mock.test.resource { name = 'd' }\nexports { ordinary: String = number() }\n",
    ] {
        check_recovery_destroy(source);
    }
}

#[test]
fn state_refresh_accepts_untypeable_reexport_in_recovery() {
    let fixture = prepare_recovery("let r = mock.test.resource { name = 'd' comment = up.x }\n");
    let before = state(&fixture);
    let provider_path = fixture.down.join("mock-state.json");
    let mut provider: serde_json::Value =
        serde_json::from_slice(&fs::read(&provider_path).unwrap()).unwrap();
    let resource = provider["states"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap();
    resource["comment"] = serde_json::json!("refreshed");
    fs::write(&provider_path, serde_json::to_vec(&provider).unwrap()).unwrap();

    assert_success(&run(&fixture, &["state", "refresh"]));
    let after = state(&fixture);
    assert!(after["serial"].as_u64().unwrap() > before["serial"].as_u64().unwrap());
    assert_eq!(after["resources"].as_array().unwrap().len(), 1);
    assert_eq!(
        after["resources"][0]["current"]["attributes"]["comment"],
        "refreshed"
    );
}

fn assert_json(fixture: &Fixture, json: &serde_json::Value, message: &str, export: &str) {
    let offset = fixture.source.find(&format!("up.{export}")).unwrap();
    let prefix = &fixture.source[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix.rsplit('\n').next().unwrap().len() + 1;
    let errors = json["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{json:#}");
    assert_eq!(errors[0]["message"], message, "{json:#}");
    assert_eq!(errors[0]["severity"], "error", "{json:#}");
    assert_eq!(
        errors[0]["location"]["range"],
        serde_json::json!({
            "start": { "line": line, "column": column },
            "end": { "line": line, "column": column + 3 + export.len() },
        }),
        "{json:#}"
    );
    assert!(
        errors[0]["location"]["file"]
            .as_str()
            .unwrap()
            .ends_with("main.crn"),
        "{json:#}"
    );
}

fn check_reexport(index: usize) {
    let (site, source) = SITES[index];
    let fixture = Fixture::new(Kind::Reexport, source);
    prepare_plan(&fixture, Kind::Reexport);
    let message = Kind::Reexport.message("x");
    // Collect all routes even on main, so a red run records validate and plan.
    let outputs = [
        ["validate"].as_slice(),
        ["validate", "--json"].as_slice(),
        ["plan"].as_slice(),
    ]
    .map(|args| (args, run(&fixture, args)));
    for (args, output) in &outputs {
        eprintln!(
            "k07 {site} {args:?}: status={}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for (args, output) in outputs {
        assert!(!output.status.success(), "k07 {site} {args:?}: {output:?}");
        if args.contains(&"--json") {
            assert_json(
                &fixture,
                &serde_json::from_slice(&output.stdout).unwrap(),
                &message,
                "x",
            );
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches(&message).count(), 1, "{stderr}");
            assert_eq!(stderr.matches("Error:").count(), 1, "{stderr}");
            let offset = fixture.source.find("up.x").unwrap();
            let prefix = &fixture.source[..offset];
            let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
            let column = prefix.rsplit('\n').next().unwrap().len() + 1;
            assert!(
                stderr.contains(&format!("main.crn:{line}:{column}:")),
                "{stderr}"
            );
            if args == ["plan"] {
                assert!(
                    !String::from_utf8_lossy(&output.stdout).contains("Using mock provider"),
                    "{output:?}"
                );
            }
            assert!(!stderr.contains("which has no declared type"), "{stderr}");
        }
        let log = fs::read_to_string(fixture.down.join("operations.log")).unwrap_or_default();
        assert!(log.is_empty(), "provider operations: {log}");
    }
}

fn check_missing_provider(index: usize) {
    let (site, source) = SITES[index];
    check_missing_provider_source(site, source, "x");
}

fn check_missing_provider_source(site: &str, source: &str, export: &str) {
    let fixture = Fixture::new(Kind::MissingProvider, source);
    prepare_plan(&fixture, Kind::MissingProvider);
    let calls = Arc::new(AtomicUsize::new(0));
    let factories =
        || LoadedProviderFactory::for_test(vec![Box::new(OfflineConsumer(calls.clone()))]);
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        factories(),
        Default::default(),
    );
    let result = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run_plan_with_factories(
            &TestCommandRuntime::new(),
            &fixture.down,
            factories(),
        ));
    eprintln!("k08 {site} validate={}\nplan={result:?}", report.json);
    let message = Kind::MissingProvider.message(export);
    assert_json(&fixture, &report.json, &message, export);
    assert_eq!(report.errors.len(), 1);
    assert!(
        report.errors[0].to_string().contains(&message),
        "{:?}",
        report.errors
    );
    let error = result.expect_err("plan must fail during reference judgement");
    assert_eq!(error.to_string().matches(&message).count(), 1, "{error:?}");
    let offset = fixture.source.find(&format!("up.{export}")).unwrap();
    let prefix = &fixture.source[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix.rsplit('\n').next().unwrap().len() + 1;
    assert!(
        error
            .to_string()
            .contains(&format!("main.crn:{line}:{column}:")),
        "{error:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "plan initialized a provider"
    );
}

macro_rules! site_tests {
    ($($k07:ident, $k08:ident, $index:expr;)*) => {$ (
        #[test] fn $k07() { check_reexport($index); }
        #[test] fn $k08() { check_missing_provider($index); }
    )*};
}

site_tests! {
    reexport_s1, missing_provider_s1, 0;
    reexport_s2, missing_provider_s2, 1;
    reexport_s3, missing_provider_s3, 2;
    reexport_s4, missing_provider_s4, 3;
    reexport_s5, missing_provider_s5, 4;
    reexport_s6, missing_provider_s6, 5;
    reexport_s7_left, missing_provider_s7_left, 6;
    reexport_s7_right, missing_provider_s7_right, 7;
    reexport_s8, missing_provider_s8, 8;
    reexport_builtin, missing_provider_builtin, 9;
}

#[test]
fn missing_provider_literal_export_stays_typable() {
    let fixture = Fixture::new(Kind::MissingProvider, "exports { y = up.i }\n");
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        LoadedProviderFactory::for_test(vec![Box::new(OfflineConsumer(Arc::default()))]),
        Default::default(),
    );
    assert!(report.errors.is_empty(), "{}", report.json);
}

#[test]
fn unused_uncheckable_exports_are_accepted() {
    for kind in [Kind::Reexport, Kind::MissingProvider] {
        let fixture = Fixture::new(kind, "exports { y = 1 }\n");
        match kind {
            Kind::Reexport => {
                let output = run(&fixture, &["validate", "--json"]);
                assert!(output.status.success(), "{output:?}");
            }
            Kind::MissingProvider => {
                let report = validate_diagnostics_with_factories(
                    &ResolvedPath::new(&fixture.down).unwrap(),
                    LoadedProviderFactory::for_test(vec![Box::new(
                        OfflineConsumer(Arc::default()),
                    )]),
                    Default::default(),
                );
                assert!(report.errors.is_empty(), "{}", report.json);
            }
        }
    }
}

#[test]
fn annotated_reexport_retains_main_fit_and_misfit() {
    for (source, expected) in [
        (
            "mock.iam.Role { role_name = 'd' max_session_duration = up.x }\n",
            None,
        ),
        (
            "mock.example.consumer { plain = up.x }\n",
            Some("Type mismatch: expected String, got Int (from up.x)"),
        ),
    ] {
        let fixture = Fixture::new(Kind::Reexport, source);
        fs::write(
            fixture.root.path().join("up/exports.crn"),
            "exports { x: Int = base.x }\n",
        )
        .unwrap();
        let output = run(&fixture, &["validate", "--json"]);
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.success(), expected.is_none(), "{json}");
        if let Some(message) = expected {
            assert_eq!(json["errors"].as_array().unwrap().len(), 1, "{json}");
            assert_eq!(json["errors"][0]["message"], message, "{json}");
        }
    }
}

#[test]
fn repeated_references_each_have_one_diagnostic() {
    let fixture = Fixture::new(Kind::Reexport, "exports { y = \"${up.x}-${up.x}\" }\n");
    let output = run(&fixture, &["validate", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{json}");
    for error in errors {
        assert_eq!(error["message"], Kind::Reexport.message("x"), "{json}");
    }
    assert_ne!(errors[0]["location"], errors[1]["location"], "{json}");
}

#[test]
fn exact_inferred_export_fits_function_parameter() {
    let fixture = Fixture::new(Kind::Reexport, SITES[2].1);
    fs::write(
        fixture.root.path().join("up/exports.crn"),
        "exports { x = 5 }\n",
    )
    .unwrap();
    let output = run(&fixture, &["validate", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{json}");
    assert!(
        json["errors"].as_array().is_none_or(Vec::is_empty),
        "{json}"
    );
}

#[test]
fn inexact_inferred_export_retains_main_function_promise() {
    let fixture = Fixture::new(Kind::Reexport, SITES[2].1);
    fs::write(
        fixture.root.path().join("up/main.crn"),
        "let selected = mock.actions.OidcSubject.ClaimKey.repo\n",
    )
    .unwrap();
    fs::write(
        fixture.root.path().join("up/exports.crn"),
        "exports { x = selected }\n",
    )
    .unwrap();
    let output = run(&fixture, &["validate", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["errors"],
        serde_json::json!([{
            "code": null, "severity": "error",
            "message": "function 'f': parameter 'v' is declared as Int, but its argument comes from upstream export 'up.x', which has no declared type, so validate cannot prove it fits. Pass a value known at validate, or declare the export's type.",
            "location": { "file": "main.crn", "range": { "start": { "line": 2, "column": 15 }, "end": { "line": 2, "column": 22 } } }
        }])
    );
}

#[test]
fn forwarded_type_unavailable_advice_does_not_invent_a_type() {
    let fixture = Fixture::new(Kind::Reexport, SITES[0].1);
    fs::write(
        fixture.root.path().join("base/exports.crn"),
        "exports { x = another.x }\n",
    )
    .unwrap();
    fs::write(
        fixture.root.path().join("base/main.crn"),
        "let another = upstream_state { source = '../another' }\n",
    )
    .unwrap();
    // A missing farther source supplies no consumer type for the example.
    let output = run(&fixture, &["validate", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json(
        &fixture,
        &json,
        "upstream_state 'up': export 'x' forwards 'base.x' from another upstream_state, so its type cannot be checked here. Declare its type in the upstream by adding a type annotation to 'x = base.x'.",
        "x",
    );
}

#[test]
fn uncheckable_reference_inside_a_function_argument_is_reported_once() {
    let fixture = Fixture::new(
        Kind::Reexport,
        "fn f(v: String): String { v }\nexports { y = f(\"v-${up.x}\") }\n",
    );
    let output = run(&fixture, &["validate", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_json(&fixture, &json, &Kind::Reexport.message("x"), "x");
}

#[test]
fn projected_reexport_advice_uses_the_selected_type() {
    for (exports, expression) in [
        ("exports { x = [5] }\n", "base.x[0]"),
        ("exports { x = { a = 5 } }\n", "base.x.a"),
        ("exports { x = [[5]] }\n", "base.x[0][0]"),
    ] {
        let fixture = Fixture::new(Kind::Reexport, SITES[0].1);
        fs::write(fixture.root.path().join("base/exports.crn"), exports).unwrap();
        fs::write(
            fixture.root.path().join("up/exports.crn"),
            format!("exports {{ x = {expression} }}\n"),
        )
        .unwrap();
        let output = run(&fixture, &["validate", "--json"]);
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let message = format!(
            "upstream_state 'up': export 'x' forwards '{expression}' from another upstream_state, so its type cannot be checked here. Declare its type in the upstream, for example 'x: Int = {expression}'."
        );
        assert_json(&fixture, &json, &message, "x");
    }
}
