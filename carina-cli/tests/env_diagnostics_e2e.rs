//! Environment strings are public unless they pass through secret() (#4409).

use std::process::Command;
use std::sync::Arc;

use carina_core::EnvironmentSnapshot;
use carina_core::provider::{ProviderFactory, loaded_provider_snapshot_from_factories};
use carina_core::schema::SchemaRegistry;
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};

#[test]
fn env_validation_directory_cli_text_json_and_lsp_preserves_secret_boundary() {
    const VARIABLE: &str = "CARINA_4409_DIAGNOSTIC_VALUE";
    const VALUE: &str = "env-diagnostic-value";
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("providers.crn"), "provider mock {}\n").unwrap();
    let path = directory.path().join("main.crn");
    let environment = EnvironmentSnapshot::new([(VARIABLE.to_string(), VALUE.into())]);
    let factories: Vec<Box<dyn ProviderFactory>> =
        vec![Box::new(carina_provider_mock::ConfiguredBuiltinMock::new(
            Default::default(),
            carina_provider_mock::MockScope::memory(),
        ))];
    let providers = loaded_provider_snapshot_from_factories(
        Arc::new(factories),
        SchemaRegistry::new(),
        environment.clone(),
    );
    let context = Arc::new(providers.provider_context().as_provider_context().clone());
    let engine = DiagnosticEngine::new(Arc::new(providers), vec!["mock".into()]);

    // Exercise the secret control before the ordinary env case, so a red run
    // also proves that all three surfaces already protect secret(env(...)).
    for (expression, hidden) in [
        (format!("secret(env('{VARIABLE}'))"), true),
        (format!("env('{VARIABLE}')"), false),
    ] {
        let source = format!("mock.test.pattern_modes {{\n  full = {expression}\n}}\n");
        std::fs::write(&path, &source).unwrap();
        let run = |json| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
            command
                .current_dir(directory.path())
                .args(["validate", "."])
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE")
                .env(VARIABLE, VALUE);
            if json {
                command.arg("--json");
            }
            command.output().unwrap()
        };
        let human = run(false);
        let json = run(true);
        assert_eq!(human.status.code(), Some(1));
        assert_eq!(json.status.code(), Some(1));
        assert!(json.stderr.is_empty(), "{json:?}");
        let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{report}");
        let message = errors[0]["message"].as_str().unwrap();
        let human = format!(
            "{}{}",
            String::from_utf8_lossy(&human.stdout),
            String::from_utf8_lossy(&human.stderr)
        );
        assert!(human.contains(message), "{human}\n{report}");

        let provider_path = directory.path().join("providers.crn");
        let provider_document = Document::new_with_path(
            std::fs::read_to_string(&provider_path).unwrap(),
            provider_path.clone(),
            context.clone(),
        );
        assert!(
            engine
                .analyze(&provider_document, Some(&provider_path))
                .is_empty()
        );
        let document = Document::new_with_path(source, path.clone(), context.clone());
        let diagnostics = engine.analyze(&document, Some(&path));
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(
            message, diagnostics[0].message,
            "CLI={report}\nLSP={diagnostics:#?}"
        );
        let expected = if hidden {
            "Invalid value (secret) for 'full': does not match required pattern /abc/ (Full)"
        } else {
            "Invalid value 'env-diagnostic-value' for 'full': does not match required pattern /abc/ (Full)"
        };
        assert_eq!(message, expected);

        for (surface, rendered) in [
            ("CLI text", human),
            ("CLI JSON", String::from_utf8(json.stdout).unwrap()),
            ("LSP", format!("{diagnostics:#?}")),
        ] {
            assert_eq!(rendered.contains(VALUE), !hidden, "{surface}: {rendered}");
            assert!(rendered.contains(expected), "{surface}: {rendered}");
        }
    }
}

#[test]
fn secret_builtin_failures_use_payload_boundary_in_cli_and_lsp() {
    let factories: Vec<Box<dyn ProviderFactory>> =
        vec![Box::new(carina_provider_mock::ConfiguredBuiltinMock::new(
            Default::default(),
            carina_provider_mock::MockScope::memory(),
        ))];
    let providers = loaded_provider_snapshot_from_factories(
        Arc::new(factories),
        SchemaRegistry::new(),
        EnvironmentSnapshot::empty(),
    );
    let context = Arc::new(providers.provider_context().as_provider_context().clone());
    let engine = DiagnosticEngine::new(Arc::new(providers), vec!["mock".into()]);

    for (builtin, expression, private_literal) in [
        (
            "env",
            "secret(env('F12_ENV_NAME_NOT_SET'))",
            "F12_ENV_NAME_NOT_SET",
        ),
        (
            "map",
            "secret(map('.F12_MAP_PRIVATE_KEY', [{}]))",
            "F12_MAP_PRIVATE_KEY",
        ),
        (
            "cidr_subnet",
            "secret(cidr_subnet('F12_CIDR_PRIVATE_PREFIX', 1, 0))",
            "F12_CIDR_PRIVATE_PREFIX",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let provider_path = directory.path().join("providers.crn");
        std::fs::write(&provider_path, "provider mock {}\n").unwrap();
        let path = directory.path().join("main.crn");
        let source =
            format!("mock.test.resource {{ name = \"boundary\" comment = {expression} }}\n");
        std::fs::write(&path, &source).unwrap();
        let expected = "invalid value inside secret(...)".to_owned();

        for json in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
            command
                .current_dir(directory.path())
                .args(["validate", "."])
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE")
                .env_remove("F12_ENV_NAME_NOT_SET");
            if json {
                command.arg("--json");
            }
            let output = command.output().unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            for rendered in [&stdout, &stderr] {
                assert!(
                    !rendered
                        .to_ascii_lowercase()
                        .contains(&private_literal.to_ascii_lowercase()),
                    "{builtin}, json={json}: {rendered}"
                );
            }
            assert_eq!(output.status.code(), Some(1), "{builtin}: {stdout}{stderr}");
            if json {
                assert_eq!(stderr, "", "{builtin}");
                let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
                let messages = report["errors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|error| {
                        let message = error["message"].as_str().unwrap();
                        if message.contains(&expected) {
                            expected.as_str()
                        } else {
                            message
                        }
                    })
                    .collect::<Vec<_>>();
                assert_eq!(messages, [expected.as_str()], "{builtin}: {report}");
            } else {
                assert!(
                    stderr.contains(&expected),
                    "{builtin}: CLI error lost its cause"
                );
                assert_eq!(stderr.matches(&expected).count(), 1);
            }
        }

        let provider_document = Document::new_with_path(
            std::fs::read_to_string(&provider_path).unwrap(),
            provider_path.clone(),
            context.clone(),
        );
        let provider_diagnostics = engine.analyze(&provider_document, Some(&provider_path));
        assert!(provider_diagnostics.is_empty(), "{provider_diagnostics:#?}");
        let document = Document::new_with_path(source, path.clone(), context.clone());
        let diagnostics = engine.analyze(&document, Some(&path));
        assert!(
            !format!("{diagnostics:#?}")
                .to_ascii_lowercase()
                .contains(&private_literal.to_ascii_lowercase()),
            "{builtin}: {diagnostics:#?}"
        );
        let mut expected_lsp = vec![
            expected.clone(),
            format!("Invalid expression at line 1: {expected}"),
        ];
        if builtin == "map" {
            expected_lsp.push("Consider using pipe form for 'map': data |> map(...)".into());
        }
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| {
                    if diagnostic.message.contains(&expected) {
                        if diagnostic
                            .message
                            .starts_with("Invalid expression at line 1:")
                        {
                            format!("Invalid expression at line 1: {expected}")
                        } else {
                            expected.clone()
                        }
                    } else {
                        diagnostic.message.clone()
                    }
                })
                .collect::<Vec<_>>(),
            expected_lsp,
            "{builtin}"
        );
    }
}

#[test]
fn real_secret_directory_reachability_preserves_diagnostic_boundaries() {
    #[derive(serde::Deserialize)]
    struct ExpectedCase {
        validation_codes: Vec<Option<i32>>,
        errors: Vec<String>,
        lsp: Vec<String>,
        runtime: Option<[i32; 2]>,
        plan_errors: Vec<String>,
        apply_errors: Vec<String>,
    }
    let mut expected: std::collections::BTreeMap<String, ExpectedCase> = serde_json::from_str(r#"{
  "literal": {
    "validation_codes": [
      1,
      1
    ],
    "errors": [
      "Invalid value (secret) for 'full': does not match required pattern /abc/ (Full)"
    ],
    "lsp": [
      "Invalid value (secret) for 'full': does not match required pattern /abc/ (Full)"
    ],
    "runtime": null,
    "plan_errors": [],
    "apply_errors": []
  },
  "deferred_subscript": {
    "validation_codes": [
      1,
      1
    ],
    "errors": [
      "Undefined identifier `(secret)`. In-scope names: identity (let / upstream_state / read / module / function / for / fn / arguments)"
    ],
    "lsp": [
      "invalid value inside secret(...)"
    ],
    "runtime": null,
    "plan_errors": [],
    "apply_errors": []
  },
  "deferred_binding": {
    "validation_codes": [
      1,
      1
    ],
    "errors": [
      "Invalid expression"
    ],
    "lsp": [
      "Invalid expression"
    ],
    "runtime": null,
    "plan_errors": [],
    "apply_errors": []
  },
  "deferred_missing_map_key": {
    "validation_codes": [
      0,
      0
    ],
    "errors": [],
    "lsp": [],
    "runtime": [
      0,
      1
    ],
    "plan_errors": [],
    "apply_errors": [
      "\u2192 Attribute 'comment': invalid value inside secret(...)",
      "caused by: invalid value inside secret(...)",
      "Error: Apply failed. 1 succeeded, 1 failed.",
      "Error:   create mock.test.resource.mock_test_resource_e2fb2255: execution error"
    ]
  },
  "runtime_secret_attribute": {
    "validation_codes": [
      0,
      0
    ],
    "errors": [],
    "lsp": [],
    "runtime": [
      0,
      0
    ],
    "plan_errors": [],
    "apply_errors": []
  }
}"#).unwrap();
    const CANARY: &str = "CANARY_4409_SECRET";
    let environment = EnvironmentSnapshot::empty();
    let factories: Vec<Box<dyn ProviderFactory>> =
        vec![Box::new(carina_provider_mock::ConfiguredBuiltinMock::new(
            Default::default(),
            carina_provider_mock::MockScope::memory(),
        ))];
    let providers = loaded_provider_snapshot_from_factories(
        Arc::new(factories),
        SchemaRegistry::new(),
        environment,
    );
    let context = Arc::new(providers.provider_context().as_provider_context().clone());
    let engine = DiagnosticEngine::new(Arc::new(providers), vec!["mock".into()]);
    let mut cases = Vec::new();
    for (label, expression) in [
        ("literal", "secret('CANARY_4409_SECRET')"),
        ("interpolation", "\"${secret('CANARY_4409_SECRET')}\""),
        ("upper", "upper(secret('CANARY_4409_SECRET'))"),
        ("join", "join('', [secret('CANARY_4409_SECRET')])"),
        ("concat", "concat([secret('CANARY_4409_SECRET')], [])[0]"),
        ("list", "[secret('CANARY_4409_SECRET')][0]"),
        ("map", "{ k = secret('CANARY_4409_SECRET') }.k"),
        ("secret_map", "secret({ k = 'CANARY_4409_SECRET' }).k"),
        ("secret_subscript", "missing[secret('CANARY_4409_SECRET')]"),
        (
            "deferred_subscript",
            "secret(missing.value['CANARY_4409_SECRET'])",
        ),
        (
            "deferred_binding",
            "secret(identity(missing)['CANARY_4409_SECRET'])",
        ),
    ] {
        cases.push((
            label,
            format!("fn identity(x) {{ x }}\nmock.test.pattern_modes {{ full = {expression} }}\n"),
            "provider mock {}\n",
        ));
    }
    cases.extend([
        ("for_list", "for value in secret(['CANARY_4409_SECRET']) { mock.test.pattern_modes { full = value } }\n".into(), "provider mock {}\n"),
        ("for_map", "for key, value in secret({ CANARY_4409_SECRET = 'public' }) { mock.test.pattern_modes { full = key } }\n".into(), "provider mock {}\n"),
        ("for_bound_list", "let rows = for (_, value) in secret(['CANARY_4409_SECRET']) { mock.test.pattern_modes { full = value } }\n".into(), "provider mock {}\n"),
        ("for_bound_map", "let rows = for key, value in secret({ CANARY_4409_SECRET = 'public' }) { mock.test.pattern_modes { full = key } }\n".into(), "provider mock {}\n"),
        ("module_argument", "let m = use { source = './m' }\nm { value = secret('CANARY_4409_SECRET') }\n".into(), "provider mock {}\n"),
        ("export", "exports { value: String = secret('CANARY_4409_SECRET') }\n".into(), "provider mock {}\n"),
        ("provider_attribute", "let value = 'public'\n".into(), "provider mock { token = secret('CANARY_4409_SECRET') }\n"),
        ("default_tags", "let value = 'public'\n".into(), "provider mock { default_tags = secret({ Key = 'CANARY_4409_SECRET' }) }\n"),
        ("backend_attribute", "backend local { path = secret('CANARY_4409_SECRET') }\n".into(), "provider mock {}\n"),
        ("argument_default", "let m = use { source = './m' }\nm {}\n".into(), "provider mock {}\n"),
        ("provider_deferred_subscript", "let value = 'public'\n".into(), "provider mock { reference_table = secret(missing.value['CANARY_4409_SECRET']) }\n"),
        ("default_tag_value", "mock.test.resource { name = 'tags' }\n".into(), "provider mock { default_tags = { Key = secret('CANARY_4409_SECRET') } }\n"),
        ("deferred_missing_map_key", "let producer = mock.test.resource { name = 'producer' tags = { available = 'public' } }\nmock.test.resource { name = 'consumer' comment = secret(producer.tags['CANARY_4409_SECRET']) }\n".into(), "provider mock {}\n"),
        ("runtime_secret_reference_for", "let producer = mock.test.resource { name = 'producer' comment = secret('CANARY_4409_SECRET') }\nfor value in producer.comment { mock.test.pattern_modes { full = value } }\n".into(), "provider mock {}\n"),
        ("runtime_secret_attribute", "mock.test.resource { name = 'private-input' comment = secret('CANARY_4409_SECRET') }\n".into(), "provider mock {}\n"),
    ]);
    for (label, source, provider_source) in cases {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("main.crn"), &source).unwrap();
        std::fs::write(directory.path().join("providers.crn"), provider_source).unwrap();
        if label.starts_with("for_")
            || (label == "deferred_missing_map_key" || label.starts_with("runtime_"))
        {
            std::fs::write(
                directory.path().join("backend.crn"),
                "backend local { path = 'state.json' }\n",
            )
            .unwrap();
        }
        std::fs::create_dir(directory.path().join("m")).unwrap();
        let module_source = if label == "argument_default" {
            "arguments { value: String = secret('CANARY_4409_SECRET') }\nmock.test.pattern_modes { full = value }\n"
        } else {
            "arguments { value: String }\n"
        };
        std::fs::write(directory.path().join("m/main.crn"), module_source).unwrap();
        if matches!(
            label,
            "interpolation"
                | "upper"
                | "join"
                | "concat"
                | "list"
                | "map"
                | "secret_map"
                | "secret_subscript"
                | "for_list"
                | "for_map"
                | "for_bound_list"
                | "for_bound_map"
                | "module_argument"
                | "export"
                | "provider_attribute"
                | "default_tags"
                | "backend_attribute"
                | "argument_default"
                | "provider_deferred_subscript"
                | "default_tag_value"
                | "runtime_secret_reference_for"
        ) {
            let code = if label == "runtime_secret_reference_for" {
                "secret-reference"
            } else {
                "secret-position"
            };
            // These syntax guards run before an authored expression can be judged.
            let early_rejection = match label {
                "secret_subscript" => {
                    Some("index access key must be an integer or string, got secret")
                }
                "backend_attribute" => Some("must be a plain string or other non-secret value"),
                _ => None,
            };
            let originals = std::fs::read_dir(directory.path())
                .unwrap()
                .map(Result::unwrap)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "crn"))
                .map(|path| {
                    let text = std::fs::read_to_string(&path).unwrap();
                    (path, text)
                })
                .collect::<Vec<_>>();
            for (path, _) in &originals {
                std::fs::write(path, "").unwrap();
            }
            std::fs::write(directory.path().join("providers.crn"), "provider mock {}\n").unwrap();
            let initialized = Command::new(env!("CARGO_BIN_EXE_carina"))
                .current_dir(directory.path())
                .args(["init", "."])
                .env("NO_COLOR", "1")
                .output()
                .unwrap();
            for (path, text) in &originals {
                std::fs::write(path, text).unwrap();
            }
            assert!(
                initialized.status.success(),
                "public mock configuration initializes"
            );
            let state_before = std::fs::read(directory.path().join("carina.state.json")).ok();
            for args in [
                &["validate", ".", "--json"][..],
                &["plan", ".", "--out", "rejected-plan.json"],
                &["apply", ".", "--auto-approve", "--lock=false"],
            ] {
                let output = Command::new(env!("CARGO_BIN_EXE_carina"))
                    .current_dir(directory.path())
                    .args(args)
                    .env("NO_COLOR", "1")
                    .env_remove("CLICOLOR_FORCE")
                    .output()
                    .unwrap();
                assert!(
                    !output.status.success(),
                    "{label}: illegal authoring must be rejected"
                );
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    !text
                        .to_ascii_lowercase()
                        .contains(&CANARY.to_ascii_lowercase()),
                    "{label}: rejected payload must stay hidden"
                );
                let expected = early_rejection.unwrap_or_else(|| {
                    if code == "secret-reference" {
                        carina_core::validation::secret_uses::SecretUseCode::SecretReference
                            .message()
                    } else {
                        carina_core::validation::secret_uses::SecretUseCode::SecretPosition
                            .message()
                    }
                });
                assert!(
                    text.contains(expected),
                    "{label}: expected rejection category is missing"
                );
                if args[0] == "validate" {
                    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert!(
                        report["errors"].as_array().unwrap().iter().any(|error| {
                            if let Some(message) = early_rejection {
                                error["code"].is_null()
                                    && error["message"]
                                        .as_str()
                                        .is_some_and(|text| text.contains(message))
                            } else {
                                error["code"] == code
                            }
                        }),
                        "{label}: typed rejection code required"
                    );
                }
            }
            fn collect_sources(path: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
                for entry in std::fs::read_dir(path).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_dir() {
                        collect_sources(&entry.path(), files);
                    } else if entry.path().extension().is_some_and(|ext| ext == "crn") {
                        files.push(entry.path());
                    }
                }
            }
            let mut paths = Vec::new();
            collect_sources(directory.path(), &mut paths);
            let mut findings = Vec::new();
            for path in paths {
                let doc = Document::new_with_path(
                    std::fs::read_to_string(&path).unwrap(),
                    path.clone(),
                    context.clone(),
                );
                findings.extend(engine.analyze(&doc, Some(&path)));
            }
            assert!(
                findings.iter().any(|finding| {
                    let expected = early_rejection
                        .is_some_and(|message| finding.message.contains(message))
                        || finding.code
                            == Some(tower_lsp::lsp_types::NumberOrString::String(code.into()));
                    expected
                        && finding.severity == Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)
                }),
                "{label}: authored Error required in LSP"
            );
            assert!(
                !serde_json::to_string(&findings)
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains(&CANARY.to_ascii_lowercase())
            );
            assert!(!directory.path().join("rejected-plan.json").exists());
            assert_eq!(
                std::fs::read(directory.path().join("carina.state.json")).ok(),
                state_before
            );
            continue;
        }
        let expected_case = expected
            .remove(label)
            .expect("every source case has exact expectations");
        let mut messages = Vec::new();
        let mut statuses = Vec::new();
        for json in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
            command
                .current_dir(directory.path())
                .args(["validate", "."])
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE");
            if json {
                command.arg("--json");
            }
            let output = command.output().unwrap();
            let rendered = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !rendered
                    .to_ascii_lowercase()
                    .contains(&CANARY.to_ascii_lowercase()),
                "masked value was shown: {label}, json={json}: {rendered}"
            );
            statuses.push(output.status.code());
            if json {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                if let Some(errors) = report["errors"].as_array() {
                    messages.extend(
                        errors
                            .iter()
                            .map(|error| error["message"].as_str().unwrap().to_string()),
                    );
                } else {
                    assert!(
                        output.status.success(),
                        "{label}: unexpected report {report}"
                    );
                }
            }
        }
        let mut lsp_messages = Vec::new();
        if label.starts_with("for_")
            || (label == "deferred_missing_map_key" || label.starts_with("runtime_"))
        {
            let initialized = Command::new(env!("CARGO_BIN_EXE_carina"))
                .current_dir(directory.path())
                .args(["init", "."])
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE")
                .output()
                .unwrap();
            let initialized_text = format!(
                "{}{}",
                String::from_utf8_lossy(&initialized.stdout),
                String::from_utf8_lossy(&initialized.stderr)
            );
            assert!(
                !initialized_text
                    .to_ascii_lowercase()
                    .contains(&CANARY.to_ascii_lowercase()),
                "masked value was shown: {label}, init: {initialized_text}"
            );
            assert!(initialized.status.success(), "{label}: {initialized_text}");
            let output = Command::new(env!("CARGO_BIN_EXE_carina"))
                .current_dir(directory.path())
                .args(["plan", ".", "--refresh=false", "--out", "plan.json"])
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE")
                .output()
                .unwrap();
            let rendered = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                !rendered
                    .to_ascii_lowercase()
                    .contains(&CANARY.to_ascii_lowercase()),
                "masked value was shown: {label}, plan: {rendered}"
            );
            let runtime = expected_case
                .runtime
                .expect("runtime case has exit status expectations");
            assert_eq!(
                output.status.code(),
                Some(runtime[0]),
                "{label}: {rendered}"
            );
            let plan_errors = rendered
                .lines()
                .map(str::trim_start)
                .filter(|line| {
                    line.starts_with("Error:")
                        || line.starts_with("→ Attribute")
                        || line.starts_with("caused by:")
                })
                .collect::<Vec<_>>();
            assert_eq!(
                plan_errors, expected_case.plan_errors,
                "{label}: {rendered}"
            );
            if label.starts_with("for_") {
                assert!(
                    rendered.contains("N records after (secret) resolves"),
                    "{label}: {rendered}"
                );
            }
            let plan_path = directory.path().join("plan.json");
            if runtime[0] == 0 {
                let plan = std::fs::read_to_string(plan_path).unwrap();
                assert!(
                    !plan
                        .to_ascii_lowercase()
                        .contains(&CANARY.to_ascii_lowercase()),
                    "masked value was shown in plan file: {label}: {plan}"
                );
            }
            let applied = Command::new(env!("CARGO_BIN_EXE_carina"))
                .current_dir(directory.path())
                .args(["apply", ".", "--auto-approve"])
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE")
                .output()
                .unwrap();
            let applied_text = format!(
                "{}{}",
                String::from_utf8_lossy(&applied.stdout),
                String::from_utf8_lossy(&applied.stderr)
            );
            assert!(
                !applied_text
                    .to_ascii_lowercase()
                    .contains(&CANARY.to_ascii_lowercase()),
                "masked value was shown: {label}, apply: {applied_text}"
            );
            assert_eq!(
                applied.status.code(),
                Some(runtime[1]),
                "{label}: {applied_text}"
            );
            let apply_errors = applied_text
                .lines()
                .map(str::trim_start)
                .filter(|line| {
                    line.starts_with("Error:")
                        || line.starts_with("→ Attribute")
                        || line.starts_with("caused by:")
                })
                .collect::<Vec<_>>();
            assert_eq!(
                apply_errors, expected_case.apply_errors,
                "{label}: {applied_text}"
            );
            if label.starts_with("for_") {
                assert!(
                    applied_text.contains("No changes needed."),
                    "{label}: {applied_text}"
                );
            }
            let state_path = directory.path().join("state.json");
            if state_path.exists() {
                let state = std::fs::read_to_string(&state_path).unwrap();
                assert!(
                    !state
                        .to_ascii_lowercase()
                        .contains(&CANARY.to_ascii_lowercase()),
                    "masked value was shown in state file: {label}: {state}"
                );
            }
        }
        for filename in ["providers.crn", "main.crn"] {
            let path = directory.path().join(filename);
            let document = Document::new_with_path(
                std::fs::read_to_string(&path).unwrap(),
                path.clone(),
                context.clone(),
            );
            let diagnostics = engine.analyze(&document, Some(&path));
            let rendered = format!("{diagnostics:#?}");
            assert!(
                !rendered
                    .to_ascii_lowercase()
                    .contains(&CANARY.to_ascii_lowercase()),
                "masked value was shown: {label}, LSP {filename}: {rendered}"
            );
            lsp_messages.extend(diagnostics.into_iter().map(|diagnostic| diagnostic.message));
        }
        assert_eq!(statuses, expected_case.validation_codes, "{label}");
        assert_eq!(messages, expected_case.errors, "CLI JSON: {label}");
        // The `backend_attribute` case pins the same finding four times at one
        // range: the editor publishes it from four passes (carina#4492). When that
        // is fixed, the pinned list shrinks to one entry.
        assert_eq!(lsp_messages, expected_case.lsp, "LSP: {label}");
    }
    assert!(expected.is_empty(), "every expected case must run");
}
