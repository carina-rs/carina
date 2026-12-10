//! Exact inferred kinds use one admission rule across CLI validate and plan (#4655).
use carina_cli::{
    commands::validate::validate_diagnostics_with_factories,
    test_support::{TestCommandRuntime, run_plan_with_factories},
    wiring::LoadedProviderFactory,
};
use carina_core::{paths::ResolvedPath, provider::*};
use std::{
    fs,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[path = "support/conversion_factory.rs"]
mod schema;
#[path = "support/inferred_kinds.rs"]
mod support;
use support::{Case, Fixture};

struct CountingFactory(Arc<AtomicUsize>);
impl ProviderFactory for CountingFactory {
    fn name(&self) -> &str {
        "mock"
    }
    fn display_name(&self) -> &str {
        "Mock kind matrix"
    }
    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        support::extend_schemas(schema::factories()[0].schemas())
    }
    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_core::schema::ValidatedProviderSchemaWitness::new(
            self.schemas(),
            Default::default(),
            Default::default(),
            Vec::new(),
        )
        .unwrap()
    }
    fn validate_config(
        &self,
        _: &CanonicalProviderConfigAttributes,
        _: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn create_provider(
        &self,
        _: &ProviderSession,
        _: InitializeOutcomeMint,
    ) -> BoxFuture<'_, ProviderResult<ProviderInitialization>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let provider = carina_provider_mock::ConfiguredBuiltinMock::new(
            Default::default(),
            carina_provider_mock::MockScope::memory(),
        )
        .create_provider();
        Box::pin(
            async move { Ok(InitializeOutcome::unavailable().with_provider(Box::new(provider))) },
        )
    }
}

fn assert_json(case: &Case, fixture: &Fixture, json: &serde_json::Value) {
    let errors = json["errors"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    match &case.expected {
        Some(message) => {
            assert_eq!(json["status"], "error", "{}: {json:#}", case.id);
            assert_eq!(
                errors,
                &[
                    serde_json::json!({ "code": null, "location": case.location(fixture.down.join("main.crn")), "message": message, "severity": "error" })
                ],
                "{}: {json:#}",
                case.id
            );
        }
        None => {
            assert_eq!(json["status"], "ok", "{}: {json:#}", case.id);
            assert!(errors.is_empty(), "{}: {json:#}", case.id);
        }
    }
}

fn check(id: &str) {
    let case = support::cases()
        .into_iter()
        .find(|case| case.id == id)
        .unwrap();
    let fixture = Fixture::new(&case);
    let calls = Arc::new(AtomicUsize::new(0));
    let factories =
        || LoadedProviderFactory::for_test(vec![Box::new(CountingFactory(calls.clone()))]);
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        factories(),
        Default::default(),
    );
    eprintln!("MATRIX {} JSON {}", case.id, report.json);
    // CLI subprocesses also pin the actual text/JSON presenters. The two native
    // fixture-only schema types use the same in-process diagnostic presenter.
    let run = |args: &[&str]| {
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
    };
    let outputs = if case.custom {
        Vec::new()
    } else {
        vec![
            ("json", run(&["validate", "--json"])),
            ("text", run(&["validate"])),
        ]
    };
    for (format, output) in &outputs {
        eprintln!(
            "MATRIX {} {format} exit={} stdout={} stderr={}",
            case.id,
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let backend: carina_state::BackendLock = serde_json::from_value(
        serde_json::json!({"backend_type": "local", "attributes": {"path": "carina.state.json"}}),
    )
    .unwrap();
    for directory in [fixture.root.path().join("up"), fixture.down.clone()] {
        backend
            .save(&ResolvedPath::new(directory).unwrap())
            .unwrap();
    }
    let mut state = carina_state::StateFile::new();
    let upstream_value = if case.id.starts_with("k02") {
        serde_json::json!(5)
    } else if case.id.starts_with("k03") {
        serde_json::json!(["a", "b"])
    } else if case.id.starts_with("k04") {
        serde_json::json!({"a": "b"})
    } else if case.id == "recursive_list_misfit" {
        serde_json::json!([5])
    } else if case.id == "nested_list_misfit" {
        serde_json::json!([[5]])
    } else if case.id == "bool_misfit" {
        serde_json::json!(true)
    } else if case.id == "float_misfit" {
        serde_json::json!(1.5)
    } else {
        serde_json::json!("text")
    };
    state
        .exports
        .insert("x".into(), serde_json::from_value(upstream_value).unwrap());
    fs::write(
        fixture.root.path().join("up/carina.state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    let plan = case.expected.as_ref().map(|_| {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_plan_with_factories(
                &TestCommandRuntime::new(),
                &fixture.down,
                factories(),
            ))
            .map_err(Box::new)
    });
    if let Some(plan) = &plan {
        eprintln!(
            "MATRIX {} PLAN {plan:?} calls={}",
            case.id,
            calls.load(Ordering::SeqCst)
        );
    }
    if let Ok(directory) = std::env::var("CARINA_KIND_EVIDENCE_DIR") {
        fs::create_dir_all(&directory).unwrap();
        fs::write(std::path::Path::new(&directory).join(format!("{}.json", case.id)), serde_json::to_vec_pretty(&serde_json::json!({ "id": case.id, "source": case.source, "upstream": case.upstream, "expected": case.expected, "validate": report.json, "plan": plan.as_ref().map(|r| format!("{r:?}")),
            "plan_text": plan.as_ref().map(|result| match result {
                Ok(changes) => format!("ok (changes={changes})"),
                Err(error) => carina_cli::error::format_error_with_source_chain(error.as_ref()),
            }),
            "provider_initializations": calls.load(Ordering::SeqCst),
            "validate_text": report.errors.iter().map(|error| carina_cli::error::format_error_with_source_chain(error)).collect::<Vec<_>>(),
            "subprocess_outputs": outputs.iter().map(|(format, output)| serde_json::json!({ "format": format, "exit": output.status.code(), "stdout": String::from_utf8_lossy(&output.stdout), "stderr": String::from_utf8_lossy(&output.stderr) })).collect::<Vec<_>>() })).unwrap()).unwrap();
    }
    assert_json(&case, &fixture, &report.json);
    for (format, output) in outputs {
        assert_eq!(
            output.status.success(),
            case.expected.is_none(),
            "{}: {output:?}",
            case.id
        );
        if format == "json" {
            let mut json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if case.expected.is_some() {
                assert_eq!(json["errors"][0]["location"]["file"], "main.crn");
                json["errors"][0]["location"]["file"] =
                    serde_json::json!(fixture.down.join("main.crn"));
            }
            assert_json(&case, &fixture, &json);
        } else if let Some(message) = &case.expected {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let location = case.location(fixture.down.join("main.crn"));
            let start = &location["range"]["start"];
            let expected = match case.id.as_str() {
                "literal_union_s2" => format!("Error: main.crn at line 2\nError: {message}\n"),
                "literal_union_s4" => format!("Error: {message}\n"),
                _ => format!(
                    "Error: ./main.crn:{}:{}: {message}\n",
                    start["line"], start["column"]
                ),
            };
            assert_eq!(stderr, expected);
        }
    }
    if let Some(message) = &case.expected {
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(
            carina_cli::error::format_error_with_source_chain(&report.errors[0])
                .matches(message)
                .count(),
            1,
            "{:?}",
            report.errors
        );
        let plan_error = plan
            .unwrap()
            .expect_err("plan must reject before provider initialization");
        let rendered = carina_cli::error::format_error_with_source_chain(plan_error.as_ref());
        assert_eq!(rendered.matches(message).count(), 1, "{rendered}");
        if !case.id.starts_with("literal_union_") {
            assert_eq!(rendered.matches("main.crn:").count(), 1, "{rendered}");
        }
        let location = case.location(fixture.down.join("main.crn"));
        let start = &location["range"]["start"];
        if !case.id.starts_with("literal_union_") {
            assert!(
                rendered.contains(&format!("main.crn:{}:{}:", start["line"], start["column"])),
                "{rendered}"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{rendered}");
        assert!(
            fs::read_to_string(fixture.down.join("operations.log"))
                .unwrap_or_default()
                .is_empty()
        );
    }
    assert!(fixture.root.path().join("up/carina.state.json").exists());
}

macro_rules! matrix_tests { ($($id:ident;)*) => { $(#[test] fn $id() { check(stringify!($id)); })* }; }

#[test]
fn r2_declared_coalesced_access_keeps_diagnostics() {
    let case = support::declared_coalesced_access_case();
    let fixture = Fixture::new(&case);
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        LoadedProviderFactory::for_test(vec![Box::new(CountingFactory(Arc::default()))]),
        Default::default(),
    );
    assert_eq!(
        report.json["errors"],
        serde_json::json!([{
            "message": case.expected.unwrap(), "severity": "error", "code": null,
            "location": { "file": fixture.down.join("main.crn"), "range": {
                "start": { "line": 2, "column": 14 },
                "end": { "line": 2, "column": 17 }
            } }
        }]),
        "{}",
        report.json
    );
}

matrix_tests! {
    r2_lower_schema_reference_not_made;
    r2_upper_schema_reference_not_made;
    r2_trim_schema_reference_not_made;
    r2_replace_schema_reference_not_made;
    r2_split_schema_reference_not_made;
    r2_lower_still_has_string_kind;
    r2_loop_selected_schema_string_not_made;
    r2_conversion_drops_operand_reference;
    r1_selected_field_keeps_child_kind;
    r1_selected_subscript_keeps_child_kind;
    r1_access_coalesced_field_no_kind;
    r1_access_coalesced_string_subscript_no_kind;
    r1_access_coalesced_list_subscript_no_kind;
    r1_single_reference_identity_passthrough;
    r1_single_reference_schema_string_not_made;
    r1_single_reference_inexact_no_kind;
    r1_multiple_reference_interpolation_made;
    r1_schema_struct_enum_is_object;
    r1_schema_map_enum_is_object;
    r1_module_declared_identity;
    r1_module_declared_reference;
    r1_module_unannotated_made_string;
    k01_s1_misfit;
    k01_s2_misfit;
    k01_s3_misfit;
    k01_s4_misfit;
    k01_s7_left_misfit;
    k01_s7_right_misfit;
    k01_s1_fit;
    k01_s2_fit;
    k01_s3_fit;
    k01_s4_fit;
    k01_s7_left_fit;
    k01_s7_right_fit;
    k01_s8_fit;
    k01_s5;
    k01_s6;
    k02_s1_misfit;
    k02_s2_misfit;
    k02_s3_misfit;
    k02_s4_misfit;
    k02_s7_left_misfit;
    k02_s7_right_misfit;

    k02_s1_fit;
    k02_s2_fit;
    k02_s3_fit;
    k02_s4_fit;
    k02_s7_left_fit;
    k02_s7_right_fit;
    k02_s8_fit;
    k02_s5;
    k02_s6;
    k03_s1_misfit;
    k03_s2_misfit;
    k03_s3_misfit;
    k03_s4_misfit;
    k03_s7_left_misfit;
    k03_s7_right_misfit;
    k03_s1_fit;
    k03_s2_fit;
    k03_s3_fit;
    k03_s4_fit;
    k03_s7_left_fit;
    k03_s7_right_fit;
    k03_s8_fit;
    k03_s5;
    k03_s6;
    k04_s1_misfit;
    k04_s2_misfit;
    k04_s3_misfit;
    k04_s4_misfit;
    k04_s7_left_misfit;
    k04_s7_right_misfit;
    k04_s1_fit;
    k04_s2_fit;
    k04_s3_fit;
    k04_s4_fit;
    k04_s7_left_fit;
    k04_s7_right_fit;
    k04_s8_fit;
    k04_s5;
    k04_s6;
    k05_s1_misfit;
    k05_s2_misfit;
    k05_s3_misfit;
    k05_s4_misfit;
    k05_s7_left_misfit;
    k05_s7_right_misfit;
    k05_s1_fit;
    k05_s2_fit;
    k05_s3_fit;
    k05_s4_fit;
    k05_s7_left_fit;
    k05_s7_right_fit;
    k05_s8_fit;
    k05_s5;
    k05_s6;
    k06_s1_misfit;
    k06_s2_misfit;
    k06_s3_misfit;
    k06_s4_misfit;
    k06_s7_left_misfit;
    k06_s7_right_misfit;
    k06_s1_fit;
    k06_s2_fit;
    k06_s3_fit;
    k06_s4_fit;
    k06_s7_left_fit;
    k06_s7_right_fit;
    k06_s8_fit;
    k06_s5;
    k06_s6;
    k10_s1_misfit;
    k10_s2_misfit;
    k10_s3_misfit;
    k10_s4_misfit;
    k10_s7_left_misfit;
    k10_s7_right_misfit;
    k10_s1_fit;
    k10_s2_fit;
    k10_s3_fit;
    k10_s4_fit;
    k10_s7_left_fit;
    k10_s7_right_fit;
    k10_s8_fit;
    k10_s5;
    k10_s6;
    made_literal_reference_s1;
    made_literal_reference_s2;
    made_literal_reference_s4;
    made_literal_reference_s7_left;
    made_literal_reference_s7_right;
    made_literal_refinement_s1;
    made_literal_refinement_s2;
    made_literal_refinement_s4;
    made_literal_refinement_s7_left;
    made_literal_refinement_s7_right;
    made_quoted_reference_s1;
    made_quoted_reference_s2;
    made_quoted_reference_s4;
    made_quoted_reference_s7_left;
    made_quoted_reference_s7_right;
    made_quoted_refinement_s1;
    made_quoted_refinement_s2;
    made_quoted_refinement_s4;
    made_quoted_refinement_s7_left;
    made_quoted_refinement_s7_right;
    made_interpolation_reference_s1;
    made_interpolation_reference_s2;
    made_interpolation_reference_s4;
    made_interpolation_reference_s7_left;
    made_interpolation_reference_s7_right;
    made_interpolation_refinement_s1;
    made_interpolation_refinement_s2;
    made_interpolation_refinement_s4;
    made_interpolation_refinement_s7_left;
    made_interpolation_refinement_s7_right;
    made_join_reference_s1;
    made_join_reference_s2;
    made_join_reference_s4;
    made_join_reference_s7_left;
    made_join_reference_s7_right;
    made_join_refinement_s1;
    made_join_refinement_s2;
    made_join_refinement_s4;
    made_join_refinement_s7_left;
    made_join_refinement_s7_right;
    made_cidr_reference_s1;
    made_cidr_reference_s2;
    made_cidr_reference_s4;
    made_cidr_reference_s7_left;
    made_cidr_reference_s7_right;
    made_cidr_refinement_s1;
    made_cidr_refinement_s2;
    made_cidr_refinement_s4;
    made_cidr_refinement_s7_left;
    made_cidr_refinement_s7_right;
    schema_string_into_reference;
    schema_string_into_refinement;
    map_key_value_for;
    map_into_struct;
    list_map_into_list_struct;
    map_into_module_struct;
    list_map_into_module_list_struct;
    schema_union_passthrough;
    schema_ref_passthrough;
    schema_enum_passthrough;
    int_widens_float;
    recursive_list_misfit;
    nested_list_misfit;
    bool_misfit;
    float_misfit;
    inexact_coalesce_no_kind;
    inexact_builtin_no_kind;
    literal_union_s2;
    literal_union_s4;
    schema_string_reference_s2;
    schema_string_reference_s4;
    schema_string_reference_s7_left;
    schema_string_reference_s7_right;
    schema_string_refinement_s2;
    schema_string_refinement_s4;
    schema_string_refinement_s7_left;
    schema_string_refinement_s7_right;
    enum_identifier_has_no_kind;
    schema_ref_has_no_kind;
    schema_struct_with_union_field_is_object;
    list_of_enum_has_no_kind;
    map_of_enum_has_no_kind;
    sole_enum_reference_interpolation_has_no_kind;
    function_result_exact;
    function_inexact_child;
    k01_s7_left_fit_resource;
    k01_s7_left_misfit_resource;
    k01_s7_right_fit_resource;
    k01_s7_right_misfit_resource;
    k02_s7_left_fit_resource;
    k02_s7_left_misfit_resource;
    k02_s7_right_fit_resource;
    k02_s7_right_misfit_resource;
    k03_s7_left_fit_resource;
    k03_s7_left_misfit_resource;
    k03_s7_right_fit_resource;
    k03_s7_right_misfit_resource;
    k04_s7_left_fit_resource;
    k04_s7_left_misfit_resource;
    k04_s7_right_fit_resource;
    k04_s7_right_misfit_resource;
    k05_s7_left_fit_resource;
    k05_s7_left_misfit_resource;
    k05_s7_right_fit_resource;
    k05_s7_right_misfit_resource;
    k06_s7_left_fit_resource;
    k06_s7_left_misfit_resource;
    k06_s7_right_fit_resource;
    k06_s7_right_misfit_resource;
    k10_s7_left_fit_resource;
    k10_s7_left_misfit_resource;
    k10_s7_right_fit_resource;
    k10_s7_right_misfit_resource;
    made_literal_reference_s7_left_resource;
    made_literal_reference_s7_right_resource;
    made_literal_refinement_s7_left_resource;
    made_literal_refinement_s7_right_resource;
    made_quoted_reference_s7_left_resource;
    made_quoted_reference_s7_right_resource;
    made_quoted_refinement_s7_left_resource;
    made_quoted_refinement_s7_right_resource;
    made_interpolation_reference_s7_left_resource;
    made_interpolation_reference_s7_right_resource;
    made_interpolation_refinement_s7_left_resource;
    made_interpolation_refinement_s7_right_resource;
    made_join_reference_s7_left_resource;
    made_join_reference_s7_right_resource;
    made_join_refinement_s7_left_resource;
    made_join_refinement_s7_right_resource;
    made_cidr_reference_s7_left_resource;
    made_cidr_reference_s7_right_resource;
    made_cidr_refinement_s7_left_resource;
    made_cidr_refinement_s7_right_resource;
    schema_string_reference_s7_left_resource;
    schema_string_reference_s7_right_resource;
    schema_string_refinement_s7_left_resource;
    schema_string_refinement_s7_right_resource;
    bool_fit;
    float_fit;
    inexact_list_no_kind;
    inexact_map_no_kind;
    no_exact_function_promise;
    coalesce_mixed_string_provenance;
    if_mixed_string_provenance;
}

#[test]
fn r1_unresolved_sink_annotation_is_reported_once() {
    let fixture = Fixture::new(&support::unresolved_sink_case());
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        LoadedProviderFactory::for_test(schema::factories()),
        Default::default(),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(&fixture.down)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .args(["validate", "--json"])
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for json in [&report.json, &json] {
        assert_eq!(json["status"], "error", "{json:#}");
        let errors = json["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{json:#}");
        assert_eq!(
            errors[0]["message"], "export 'y': unknown custom type 'bad.Type'",
            "{json:#}"
        );
        assert_eq!(
            errors[0]["location"]["range"],
            serde_json::json!({
                "start": { "line": 1, "column": 14 },
                "end": { "line": 1, "column": 22 },
            }),
            "{json:#}"
        );
    }
    assert!(!output.status.success());
}

#[test]
fn split_consumer_misfits_have_one_error_per_reference() {
    let down = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/inferred_upstream_export_types/inferred_consumer_misfits/down");
    let report = validate_diagnostics_with_factories(
        &ResolvedPath::new(&down).unwrap(),
        LoadedProviderFactory::for_test(schema::factories()),
        Default::default(),
    );
    assert_eq!(
        report.json["errors"],
        serde_json::json!(support::split_misfit_expectations(&down.join("main.crn"))),
        "{}",
        report.json
    );
    let text = Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(&down)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .arg("validate")
        .output()
        .unwrap();
    assert!(!text.status.success());
    assert_eq!(
        String::from_utf8_lossy(&text.stderr),
        fs::read_to_string(down.parent().unwrap().join("expected.stderr")).unwrap()
    );
}
