//! Inferred kind admission has identical CLI/LSP diagnostics (#4655).
use super::*;
use carina_cli::{
    commands::validate::validate_diagnostics_with_factories, wiring::LoadedProviderFactory,
};
use carina_core::{paths::ResolvedPath, provider::*};
struct Factory;
impl ProviderFactory for Factory {
    fn name(&self) -> &str {
        "mock"
    }
    fn display_name(&self) -> &str {
        "Kind fixture"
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
        unreachable!("diagnostics never initializes providers")
    }
}
fn factories() -> Vec<Box<dyn ProviderFactory>> {
    vec![Box::new(Factory)]
}
use super::inferred_upstream_export_types::enum_schema as schema;
use tower_lsp::lsp_types::DiagnosticSeverity;
#[path = "../../../../carina-cli/tests/support/inferred_kinds.rs"]
mod support;

fn check(id: &str) {
    let case = support::cases()
        .into_iter()
        .find(|case| case.id == id)
        .unwrap();
    let fixture = support::Fixture::new(&case);
    let path = fixture.down.join("main.crn");
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(factories()),
        vec!["mock".into()],
    );
    let diagnostics = engine.analyze(&create_document_at(&case.source, path.clone()), Some(&path));
    let cli = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        LoadedProviderFactory::for_test(factories()),
        Default::default(),
    )
    .json;
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    match case.expected {
        Some(ref message) => {
            let location = case.location(path);
            // This pre-existing CLI export-value rejection is not published by
            // LSP. Union admission still defers; #4655 must not change it.
            if id == "literal_union_s4" {
                assert!(diagnostics.is_empty(), "{id}: {diagnostics:#?}");
            } else {
                assert_eq!(errors.len(), 1, "{id}: {diagnostics:#?}");
                assert_eq!(errors[0].message, *message, "{id}");
                let range = errors[0].range;
                assert_eq!(
                    location["range"],
                    serde_json::json!({ "start": {"line": range.start.line + 1, "column": range.start.character + 1}, "end": {"line": range.end.line + 1, "column": range.end.character + 1} })
                );
            }
            assert_eq!(cli["errors"].as_array().unwrap().len(), 1, "{id}: {cli}");
            assert_eq!(cli["errors"][0]["message"], *message);
            assert_eq!(cli["errors"][0]["location"], location);
        }
        None => {
            assert!(errors.is_empty(), "{id}: {diagnostics:#?}");
            assert_eq!(cli["status"], "ok", "{id}: {cli}");
        }
    }
    assert!(fixture.root.path().join("up/main.crn").exists());
    assert!(!case.custom || fixture.down.join("providers.crn").exists());
}
macro_rules! matrix_tests { ($($id:ident;)*) => { $(#[test] fn $id() { check(stringify!($id)); })* }; }

#[test]
fn r2_declared_coalesced_access_keeps_diagnostics() {
    let case = support::declared_coalesced_access_case();
    let fixture = support::Fixture::new(&case);
    let path = fixture.down.join("main.crn");
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(factories()),
        vec!["mock".into()],
    );
    let diagnostics = engine.analyze(&create_document_at(&case.source, path.clone()), Some(&path));
    // Main leaves this value-dependent export-value check to CLI validation.
    assert!(
        diagnostics
            .iter()
            .all(|d| d.severity != Some(DiagnosticSeverity::ERROR)),
        "{diagnostics:#?}"
    );
    let cli = validate_diagnostics_with_factories(
        &ResolvedPath::new(&fixture.down).unwrap(),
        LoadedProviderFactory::for_test(factories()),
        Default::default(),
    )
    .json;
    assert_eq!(cli["errors"].as_array().unwrap().len(), 1, "{cli}");
    assert_eq!(cli["errors"][0]["message"], case.expected.unwrap());
}

matrix_tests! {
    r6_let_coalesce_fitting_kind_bad_default;
    r6_let_coalesce_int_string_resource;
    r6_let_coalesce_string_int_resource;
    r6_let_coalesce_two_references_resource;
    r6_let_coalesce_int_int_resource;
    r6_let_coalesce_made_string_reference;
    r6_let_coalesce_module_argument;
    r6_let_coalesce_function_parameter;
    r6_let_coalesce_annotated_export;
    r6_let_coalesce_attribute;
    r6_binding_conversion_receipt;
    r5_upstream_list_named_sink;
    r5_upstream_list_fits;
    r5_upstream_map_named_sink;
    r5_upstream_map_fits;
    r5_single_member_module_argument_mismatch;
    r5_single_member_module_argument_fits;
    r5_single_member_function_parameter_mismatch;
    r5_single_member_function_parameter_fits;
    r4_single_member_upstream_loop_keeps_kind_check;
    r3_multi_member_upstream_loop_defers_kind_checks;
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
    let case = support::unresolved_sink_case();
    let fixture = support::Fixture::new(&case);
    let path = fixture.down.join("main.crn");
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(factories()),
        vec!["mock".into()],
    );
    let diagnostics = engine.analyze(&create_document_at(&case.source, path.clone()), Some(&path));
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    assert_eq!(errors.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        errors[0].message,
        "export 'y': unknown custom type 'bad.Type'"
    );
    assert_eq!(
        errors[0].range,
        tower_lsp::lsp_types::Range::new(
            tower_lsp::lsp_types::Position::new(0, 13),
            tower_lsp::lsp_types::Position::new(0, 21),
        )
    );
}

#[test]
fn split_consumer_misfits_have_one_error_per_reference() {
    let down = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../carina-cli/tests/fixtures/inferred_upstream_export_types/inferred_consumer_misfits/down");
    let path = down.join("main.crn");
    let engine = DiagnosticEngine::new(
        loaded_providers_from_factories(factories()),
        vec!["mock".into()],
    );
    let source = std::fs::read_to_string(&path).unwrap();
    let diagnostics = engine.analyze(&create_document_at(&source, path.clone()), Some(&path));
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .collect();
    let expected = support::split_misfit_expectations(&path);
    assert_eq!(errors.len(), expected.len(), "{diagnostics:#?}");
    for (error, expected) in errors.into_iter().zip(expected) {
        assert_eq!(error.message, expected["message"]);
        assert_eq!(
            error.range.start.line + 1,
            expected["location"]["range"]["start"]["line"]
                .as_u64()
                .unwrap() as u32
        );
        assert_eq!(
            error.range.start.character + 1,
            expected["location"]["range"]["start"]["column"]
                .as_u64()
                .unwrap() as u32
        );
    }
}
