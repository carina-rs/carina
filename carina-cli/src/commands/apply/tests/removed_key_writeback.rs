//! D/E measurements through the directory loader, planner, apply, persisted state,
//! refresh, and the CLI plan formatter. All provider behavior stays in test code.
use super::*;

const TAGS: &str = "let igw = mock.ec2.InternetGateway { tags = { version = \"one\" } }\n";
const REWRITTEN_TAGS: &str =
    "let igw = mock.ec2.InternetGateway { tags = { version = \"three\" } }\n";
const EMPTY: &str = "let igw = mock.ec2.InternetGateway {}\n";
const POLICY: &str = r#"let igw = mock.ec2.InternetGateway {
  policy_document = {
    version = "2012-10-17"
    statement = [{ effect = "Allow", principal = "*", action = ["s3:GetObject"], resource = ["arn:aws:s3:::*"] }]
  }
}
"#;

fn load(fixture: &ApplyCancellationFixture) -> carina_core::config_loader::LoadedConfig {
    load_configuration_with_config(
        &carina_core::paths::ResolvedPath::new(fixture.config_path()).unwrap(),
        fixture.provider_context(),
        &SchemaRegistry::new(),
    )
    .expect("the multi-file measurement fixture must load")
}

async fn plan(fixture: &ApplyCancellationFixture, wiring: &ValidatedWiring) -> (String, bool) {
    let loaded = load(fixture);
    let state = fixture.backend_handle().read_state().await.unwrap();
    let provider_configs = resolved_provider_configs(&loaded.parsed);
    let resources =
        canonical_unresolved_for_test(wiring.context(), &loaded.parsed, &loaded.unresolved_parsed);
    let planned = crate::wiring::create_plan_from_parsed_with_upstream_with_ctx(
        wiring.validated_parser_pair_for_test(resources),
        &provider_configs,
        &carina_state::ObservedStateFile::for_test(state),
        true,
        crate::commands::shared::progress::ProgressSink::Human,
        &crate::commands::plan::LoadedUpstreamBindings::for_test(std::collections::BTreeMap::new()),
        &carina_core::identifier::StateBlockClaims::empty(),
        &crate::test_support::empty_state_block_targets(),
        crate::wiring::RowRequest::Render(carina_core::detail_rows::DetailLevel::Full),
    )
    .await
    .expect("measurement plan must succeed");
    let context = planned.resources();
    let crate::wiring::PlanOutcome::Planned(outcome) = &context.plan else {
        panic!("measurement plan has diagnostics: {:?}", context.plan);
    };
    let crate::wiring::PlannedPlan::Rendered { display, .. } = outcome else {
        panic!("measurement requested rendered plan rows");
    };
    let summary = crate::plan_summary::PlanChangeSummary::new(
        outcome.classified(),
        &[],
        &context.residual_deferred_for,
        &[],
    );
    let output = crate::display::format_prepared_plan(
        crate::output_style::ColorMode::Plain,
        display,
        &summary,
        Some(wiring.context().schemas()),
        &context.moved_origins,
        Some(&context.prev_explicit),
        Some(&context.expansion_trace),
        &context.provider,
    )
    .expect("render the actual step plan with the CLI formatter");
    (output, context.plan.has_mutations())
}

async fn apply(fixture: &ApplyCancellationFixture, wiring: &ValidatedWiring) -> Result<(), String> {
    let loaded = load(fixture);
    run_apply_locked(
        validated_apply_config_for_test(wiring, &loaded.parsed, &loaded.unresolved_parsed),
        true,
        fixture.backend_handle(),
        StateLock::disabled_for_test(),
        get_base_dir(fixture.config_path()),
        fixture.provider_context(),
        fixture.cancel_token(),
        &fixture.observer_factory(),
        NonZeroUsize::new(2).unwrap(),
    )
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())
}

struct Measurement {
    output: String,
    has_changes: bool,
    row: serde_json::Value,
    patches: Vec<Vec<PatchOp>>,
}

struct ThirdStep<'a> {
    config: &'a str,
    reject_update: bool,
}

async fn saved_row(fixture: &ApplyCancellationFixture) -> serde_json::Value {
    let saved = fixture.read_state().await;
    serde_json::to_value(
        saved
            .find_resource("mock", "ec2.InternetGateway", "igw")
            .unwrap(),
    )
    .unwrap()
}

async fn measure(
    label: &str,
    step1: &str,
    step2: &str,
    defaults: serde_json::Value,
    update_sibling: bool,
    reject_update: bool,
) -> Measurement {
    measure_with_third_step(
        label,
        step1,
        step2,
        defaults,
        update_sibling,
        reject_update,
        None,
    )
    .await
}

async fn measure_with_third_step(
    label: &str,
    step1: &str,
    step2: &str,
    defaults: serde_json::Value,
    update_sibling: bool,
    reject_update: bool,
    step3: Option<ThirdStep<'_>>,
) -> Measurement {
    let fixture = ApplyCancellationFixture::new();
    let state_path = fixture.state_path().display().to_string();
    let fixture = fixture.with_raw_config(format!(
        "backend local {{ path = \"{state_path}\" }}\nprovider mock {{}}\n"
    ));
    let focus_path = fixture.config_path().join("focus.crn");
    let sibling_path = fixture.config_path().join("sibling.crn");
    let sibling = |version| {
        format!("let nat = mock.ec2.NatGateway {{ tags = {{ version = \"{version}\" }} }}\n")
    };
    std::fs::write(&focus_path, step1).unwrap();
    std::fs::write(&sibling_path, sibling("one")).unwrap();
    let shared = ApplyTimeReadShared::default();
    shared
        .allow_internet_gateway_updates
        .store(!reject_update, Ordering::SeqCst);
    for (key, value) in defaults.as_object().unwrap() {
        shared.update_response_defaults.lock().unwrap().insert(
            key.clone(),
            carina_core::value::json_to_dsl_value(value)
                .unwrap()
                .unwrap(),
        );
    }
    let wiring = ValidatedWiring::from_factories_for_test(
        fixture.runtime(),
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        &[],
    );
    // Exercise validation as well as the multi-file loader, before any writes.
    let loaded = load(&fixture);
    let errors = validate_with_test_factories(
        &loaded.parsed,
        get_base_dir(fixture.config_path()),
        false,
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        HashMap::new(),
        &loaded.duplicate_declarations,
    );
    assert!(errors.is_empty(), "measurement must validate: {errors:?}");
    let (step1_plan, creates) = plan(&fixture, &wiring).await;
    assert!(creates, "initial plan must create resources: {step1_plan}");
    apply(&fixture, &wiring)
        .await
        .expect("step1 apply succeeds");

    std::fs::write(&focus_path, step2).unwrap();
    if update_sibling {
        std::fs::write(&sibling_path, sibling("two")).unwrap();
    }
    let (step2_plan, updates) = plan(&fixture, &wiring).await;
    assert!(
        updates,
        "step2 must actually attempt an update: {step2_plan}"
    );
    let result = apply(&fixture, &wiring).await;
    if reject_update {
        assert!(result.is_err(), "failed-removal control must fail");
    } else {
        result.expect("step2 apply succeeds");
    }
    let step2_row = saved_row(&fixture).await;
    let patches = shared.update_patches.lock().unwrap().clone();
    let (row, step3_measurement, following_step) = if let Some(step3) = step3 {
        std::fs::write(&focus_path, step3.config).unwrap();
        shared
            .allow_internet_gateway_updates
            .store(!step3.reject_update, Ordering::SeqCst);
        let (step3_plan, updates) = plan(&fixture, &wiring).await;
        assert!(
            updates,
            "step3 must actually attempt a rewrite: {step3_plan}"
        );
        let result = apply(&fixture, &wiring).await;
        let apply_outcome = format!("{result:?}");
        if step3.reject_update {
            assert!(result.is_err(), "step3 rewrite apply must fail");
        } else {
            result.expect("step3 rewrite apply succeeds");
        }
        let row = saved_row(&fixture).await;
        let step3_patches = shared.update_patches.lock().unwrap()[patches.len()..].to_vec();
        let measurement = format!(
            "STEP3 focus.crn:\n{}STEP3 PLAN:\n{step3_plan}\
             STEP3 APPLY: {apply_outcome}\nSTEP3 SAVED ROW:\n{}\n\
             STEP3 PATCHES:\n{step3_patches:#?}\n",
            step3.config,
            serde_json::to_string_pretty(&row).unwrap(),
        );
        (row, measurement, 4)
    } else {
        (step2_row.clone(), String::new(), 3)
    };
    let (output, has_changes) = plan(&fixture, &wiring).await;
    println!(
        "\nDE_MEASUREMENT_BEGIN {label}\nfiles: main.crn (local backend + mock provider), focus.crn, sibling.crn\n\
         STEP1 focus.crn:\n{step1}STEP2 focus.crn:\n{step2}\
         STEP1 PLAN:\n{step1_plan}STEP2 PLAN:\n{step2_plan}\
         STEP2 SAVED ROW:\n{}\nSTEP2 PATCHES:\n{patches:#?}\n\
         {step3_measurement}STEP{following_step} PLAN:\n{output}\
         STEP{following_step} HAS_CHANGES: {has_changes}\nDE_MEASUREMENT_END {label}\n",
        serde_json::to_string_pretty(&step2_row).unwrap(),
    );
    Measurement {
        output,
        has_changes,
        row,
        patches,
    }
}

fn assert_removal_sent(measured: &Measurement, key: &str) {
    assert!(
        measured
            .patches
            .iter()
            .flatten()
            .any(|op| matches!(op, PatchOp::Remove { key: removed } if removed == key)),
        "step2 must send Remove({key}): {:?}",
        measured.patches
    );
}

#[tokio::test]
async fn removed_key_writeback_tags_readback_is_idempotent() {
    let measured = measure(
        "D-tags-returned-empty",
        TAGS,
        EMPTY,
        serde_json::json!({"tags": {}}),
        false,
        false,
    )
    .await;
    assert_removal_sent(&measured, "tags");
    assert_eq!(
        measured.row["current"]["attributes"]["tags"],
        serde_json::json!({})
    );
    assert!(
        !measured.has_changes,
        "successful removal must converge; measured step3:\n{}",
        measured.output
    );
}

#[tokio::test]
async fn removed_key_writeback_replace_does_not_carry_prior_generation_authoring() {
    let fixture = ApplyCancellationFixture::new();
    let state_path = fixture.state_path().display().to_string();
    let fixture = fixture.with_raw_config(format!(
        "backend local {{ path = \"{state_path}\" }}\nprovider mock {{}}\n"
    ));
    let focus_path = fixture.config_path().join("focus.crn");
    std::fs::write(
        &focus_path,
        "let igw = mock.ec2.InternetGateway {\n\
           replacement_token = \"one\"\n\
           tags = { version = \"one\" }\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        fixture.config_path().join("sibling.crn"),
        "let nat = mock.ec2.NatGateway { tags = { version = \"one\" } }\n",
    )
    .unwrap();
    let shared = ApplyTimeReadShared::default();
    shared
        .allow_internet_gateway_deletes
        .store(true, Ordering::SeqCst);
    shared.create_response_defaults.lock().unwrap().insert(
        "tags".to_string(),
        Value::Concrete(ConcreteValue::Map(IndexMap::new())),
    );
    let wiring = ValidatedWiring::from_factories_for_test(
        fixture.runtime(),
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        &[],
    );
    let (step1_plan, creates) = plan(&fixture, &wiring).await;
    assert!(creates, "initial plan must create resources: {step1_plan}");
    apply(&fixture, &wiring)
        .await
        .expect("step1 apply succeeds");
    let initial = saved_row(&fixture).await;
    assert_eq!(initial["current"]["attributes"]["tags"]["version"], "one");
    assert!(initial["explicit"]["children"].get("tags").is_some());
    shared.operations.lock().unwrap().clear();

    std::fs::write(
        &focus_path,
        "let igw = mock.ec2.InternetGateway { replacement_token = \"two\" }\n",
    )
    .unwrap();
    let (step2_plan, replaces) = plan(&fixture, &wiring).await;
    assert!(replaces, "step2 must change the resource: {step2_plan}");
    assert!(
        step2_plan.contains("Plan: 0 to add, 0 to change, 1 to replace, 0 to destroy."),
        "removing tags and changing a create-only field must plan a replacement:\n{step2_plan}"
    );
    apply(&fixture, &wiring)
        .await
        .expect("step2 replacement apply succeeds");
    assert_eq!(
        *shared.operations.lock().unwrap(),
        ["delete:igw", "create:igw"],
        "step2 must delete the old generation and create its replacement"
    );
    let row = saved_row(&fixture).await;
    let (next, has_changes) = plan(&fixture, &wiring).await;
    assert_eq!(row["current"]["attributes"]["replacement_token"], "two");
    assert_eq!(
        row["current"]["attributes"]["tags"],
        serde_json::json!({}),
        "the new generation must return the provider's empty tags default"
    );
    assert!(
        row.get("pending_removals").is_none(),
        "replacement must not carry removals from the prior generation: {row:#}"
    );
    assert!(
        row["explicit"]["children"].get("tags").is_none(),
        "replacement must not carry prior-generation tags authoring: {row:#}"
    );
    assert!(
        !has_changes && next.contains("No changes."),
        "replacement must converge after omitting tags:\n{next}"
    );
}

#[tokio::test]
async fn removed_key_writeback_default_policy_readback_is_idempotent() {
    let measured = measure("E-policy-default-returned", POLICY, EMPTY, serde_json::json!({
        "policy_document": {"version": "2008-10-17", "statement": [{"effect": "Allow", "principal": "*", "action": ["*"], "resource": ["*"]}]}
    }), false, false).await;
    assert_removal_sent(&measured, "policy_document");
    assert_eq!(
        measured.row["current"]["attributes"]["policy_document"]["version"],
        "2008-10-17"
    );
    assert!(
        !measured.has_changes,
        "successful removal must converge; measured step3:\n{}",
        measured.output
    );
}

#[tokio::test]
async fn removed_key_writeback_absent_attribute_control() {
    let measured = measure(
        "control-policy-absent",
        POLICY,
        EMPTY,
        serde_json::json!({}),
        false,
        false,
    )
    .await;
    assert_removal_sent(&measured, "policy_document");
    assert!(
        measured.row["current"]["attributes"]
            .get("policy_document")
            .is_none()
    );
    assert!(!measured.has_changes, "{}", measured.output);
}

#[tokio::test]
async fn removed_key_writeback_original_provider_read_only_tags_control() {
    let measured = measure(
        "control-tags-only-on-later-read",
        TAGS,
        EMPTY,
        serde_json::json!({}),
        false,
        false,
    )
    .await;
    assert_removal_sent(&measured, "tags");
    assert!(measured.row["current"]["attributes"].get("tags").is_none());
    assert!(!measured.has_changes, "{}", measured.output);
}

#[tokio::test]
async fn removed_key_writeback_3918_sibling_update_control() {
    let measured = measure(
        "3918-never-authored-tags-sibling-update",
        EMPTY,
        EMPTY,
        serde_json::json!({}),
        true,
        false,
    )
    .await;
    assert_eq!(
        measured.row["current"]["attributes"]["tags"],
        serde_json::json!({})
    );
    assert_eq!(
        measured.row["explicit"],
        serde_json::json!({"kind": "struct", "children": {}})
    );
    assert!(!measured.has_changes, "{}", measured.output);
}

#[tokio::test]
async fn removed_key_writeback_changed_key_control() {
    let measured = measure(
        "control-tags-changed",
        TAGS,
        "let igw = mock.ec2.InternetGateway { tags = { version = \"two\" } }\n",
        serde_json::json!({"tags": {}}),
        false,
        false,
    )
    .await;
    assert_eq!(
        measured.row["current"]["attributes"]["tags"]["version"],
        "two"
    );
    assert!(measured.row["explicit"]["children"].get("tags").is_some());
    assert!(!measured.has_changes, "{}", measured.output);
}

#[tokio::test]
async fn removed_key_writeback_failed_removal_control() {
    let measured = measure(
        "control-failed-removal",
        TAGS,
        EMPTY,
        serde_json::json!({}),
        false,
        true,
    )
    .await;
    assert_removal_sent(&measured, "tags");
    assert!(measured.has_changes, "failed removal must remain pending");
    assert_eq!(
        measured.row["pending_removals"],
        serde_json::json!([["tags"]]),
        "failed removal must record tags in pending_removals"
    );
    assert!(
        measured.row["explicit"]["children"].get("tags").is_none(),
        "failed removal must drop tags from explicit: {}",
        measured.row
    );
}

async fn assert_adopted_equal_value_is_authored_and_removal_is_planned(
    label: &str,
    step1: &str,
    step2: &str,
    provider_tags: serde_json::Value,
    adopted_key: &str,
) {
    const SIBLING_ONE: &str = "let nat = mock.ec2.NatGateway { tags = { version = \"one\" } }\n";
    const SIBLING_TWO: &str = "let nat = mock.ec2.NatGateway { tags = { version = \"two\" } }\n";

    let fixture = ApplyCancellationFixture::new();
    let state_path = fixture.state_path().display().to_string();
    let fixture = fixture.with_raw_config(format!(
        "backend local {{ path = \"{state_path}\" }}\nprovider mock {{}}\n"
    ));
    let focus_path = fixture.config_path().join("focus.crn");
    let sibling_path = fixture.config_path().join("sibling.crn");
    std::fs::write(&focus_path, step1).unwrap();
    std::fs::write(&sibling_path, SIBLING_ONE).unwrap();
    let shared = ApplyTimeReadShared::default();
    let read_tags = carina_core::value::json_to_dsl_value(&provider_tags)
        .unwrap()
        .unwrap();
    shared
        .create_response_defaults
        .lock()
        .unwrap()
        .insert("tags".to_string(), read_tags.clone());
    let wiring = ValidatedWiring::from_factories_for_test(
        fixture.runtime(),
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        &[],
    );
    let (step1_plan, creates) = plan(&fixture, &wiring).await;
    assert!(creates, "initial plan must create resources: {step1_plan}");
    apply(&fixture, &wiring)
        .await
        .expect("step1 apply succeeds");
    let initial = saved_row(&fixture).await;
    assert!(
        initial["explicit"]["children"]["tags"]["children"]
            .get(adopted_key)
            .is_none(),
        "step1 must not author the provider-only tag: {initial:#}"
    );
    // Create defaults fill absent attributes, not entries in an authored map.
    // For the nested case, add the provider-only entry before the next read.
    if initial["current"]["attributes"]["tags"] != provider_tags {
        shared
            .created_roles
            .lock()
            .unwrap()
            .get_mut("igw")
            .unwrap()
            .insert("tags".to_string(), read_tags);
    }
    shared.operations.lock().unwrap().clear();

    std::fs::write(&focus_path, step2).unwrap();
    // Reach resource writeback by updating only the independent sibling.
    std::fs::write(&sibling_path, SIBLING_TWO).unwrap();
    let (step2_plan, step2_has_changes) = plan(&fixture, &wiring).await;
    assert!(
        step2_has_changes
            && step2_plan.contains("ec2.NatGateway nat")
            && !step2_plan.contains("ec2.InternetGateway igw")
            && step2_plan.contains("Plan: 0 to add, 1 to change, 0 to destroy."),
        "step2 must update only the sibling, with no change for igw:\n{step2_plan}"
    );
    // InternetGateway updates are disabled, so an accidental send would fail apply.
    apply(&fixture, &wiring)
        .await
        .expect("step2 apply succeeds without sending a write for igw");
    assert!(
        shared.operations.lock().unwrap().is_empty(),
        "step2 must not send a create or delete"
    );
    assert_eq!(
        shared.update_patches.lock().unwrap().len(),
        1,
        "step2 must send only the sibling update"
    );
    let step2_row = saved_row(&fixture).await;

    std::fs::write(&focus_path, step1).unwrap();
    let (step3_plan, step3_has_changes) = plan(&fixture, &wiring).await;
    // Print before the regression assertions so a red run still emits both actual plans.
    println!(
        "\nDE_MEASUREMENT_BEGIN {label}\n\
         files: main.crn (local backend + mock provider), focus.crn, sibling.crn\n\
         STEP1 focus.crn:\n{step1}STEP2 focus.crn:\n{step2}STEP3 focus.crn:\n{step1}\
         STEP1 sibling.crn:\n{SIBLING_ONE}STEP2/3 sibling.crn:\n{SIBLING_TWO}\
         STEP2 PLAN:\n{step2_plan}STEP2 SAVED ROW:\n{}\n\
         STEP3 PLAN:\n{step3_plan}STEP3 HAS_CHANGES: {step3_has_changes}\n\
         DE_MEASUREMENT_END {label}\n",
        serde_json::to_string_pretty(&step2_row).unwrap(),
    );
    assert_eq!(
        step2_row["explicit"]["children"]["tags"]["children"][adopted_key],
        serde_json::json!({"kind": "leaf"}),
        "a carried write must author an equal configured tag: {step2_row:#}"
    );
    assert_eq!(step2_row["current"]["attributes"]["tags"], provider_tags);
    assert!(
        step3_has_changes
            && step3_plan.contains("tags")
            && step3_plan.contains(&format!("- {adopted_key}:"))
            && step3_plan.contains("Plan: 0 to add, 1 to change, 0 to destroy."),
        "removing the adopted tag must plan a tags update:\n{step3_plan}"
    );
}

#[tokio::test]
async fn removed_key_writeback_adopted_equal_value_is_authored_and_removal_is_planned() {
    assert_adopted_equal_value_is_authored_and_removal_is_planned(
        "B-adopted-equal-tags",
        "let igw = mock.ec2.InternetGateway { name = \"x\" }\n",
        r#"let igw = mock.ec2.InternetGateway {
  name = "x"
  tags = { Owner = "a" }
}
"#,
        serde_json::json!({"Owner": "a"}),
        "Owner",
    )
    .await;
}

#[tokio::test]
async fn removed_key_writeback_adopted_equal_nested_map_value_is_authored_and_removal_is_planned() {
    assert_adopted_equal_value_is_authored_and_removal_is_planned(
        "B-adopted-equal-nested-tag",
        r#"let igw = mock.ec2.InternetGateway {
  name = "x"
  tags = { Name = "x" }
}
"#,
        r#"let igw = mock.ec2.InternetGateway {
  name = "x"
  tags = { Name = "x", team = "t" }
}
"#,
        serde_json::json!({"Name": "x", "team": "t"}),
        "team",
    )
    .await;
}

async fn assert_carried_write_does_not_author_unapplied_attribute(refresh: bool) {
    const AUTHORED: &str = "let igw = mock.ec2.InternetGateway { name = \"x\" }\n";
    const UNAPPLIED: &str = r#"let igw = mock.ec2.InternetGateway {
  name = "x"
  description = "x"
}
"#;

    let fixture = ApplyCancellationFixture::new();
    let state_path = fixture.state_path().display().to_string();
    let fixture = fixture.with_raw_config(format!(
        "backend local {{ path = \"{state_path}\" }}\nprovider mock {{}}\n"
    ));
    let focus_path = fixture.config_path().join("focus.crn");
    std::fs::write(&focus_path, AUTHORED).unwrap();
    std::fs::write(
        fixture.config_path().join("sibling.crn"),
        "let nat = mock.ec2.NatGateway { tags = { version = \"one\" } }\n",
    )
    .unwrap();
    let shared = ApplyTimeReadShared::default();
    shared
        .include_internet_gateway_description
        .store(true, Ordering::SeqCst);
    let wiring = ValidatedWiring::from_factories_for_test(
        fixture.runtime(),
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        &[],
    );
    apply(&fixture, &wiring)
        .await
        .expect("step1 apply succeeds");
    let initial = saved_row(&fixture).await;
    assert_eq!(
        initial["explicit"],
        serde_json::json!({"kind": "struct", "children": {"name": {"kind": "leaf"}}})
    );

    std::fs::write(&focus_path, UNAPPLIED).unwrap();
    let loaded = load(&fixture);
    let errors = validate_with_test_factories(
        &loaded.parsed,
        get_base_dir(fixture.config_path()),
        false,
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        HashMap::new(),
        &loaded.duplicate_declarations,
    );
    assert!(errors.is_empty(), "step2 must validate: {errors:?}");
    let (step2_plan, updates) = plan(&fixture, &wiring).await;
    assert!(
        updates && step2_plan.contains("description"),
        "step2 must plan the unapplied attribute: {step2_plan}"
    );
    if refresh {
        let config =
            validated_apply_config_for_test(&wiring, &loaded.parsed, &loaded.unresolved_parsed);
        let refresh_config =
            ValidatedConfig::from_wiring_ref_for_test(&wiring, config.resources().parsed().clone());
        let base_dir = carina_core::paths::ResolvedPath::new(fixture.config_path()).unwrap();
        crate::commands::state::run_state_refresh_locked(
            refresh_config,
            fixture.backend_handle().as_ref(),
            StateLock::disabled_for_test().as_ref(),
            &base_dir,
            fixture.provider_context(),
            fixture.cancel_token(),
        )
        .await
        .expect("step2 state refresh succeeds without applying description");
        assert!(shared.update_patches.lock().unwrap().is_empty());
    } else {
        shared
            .allow_internet_gateway_updates
            .store(false, Ordering::SeqCst);
        apply(&fixture, &wiring)
            .await
            .expect_err("step2 update must be rejected");
        assert!(
            shared
                .update_patches
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .any(|op| matches!(op, PatchOp::Add { key, .. } if key == "description")),
            "the rejected update must attempt to add description"
        );
    }
    let row = saved_row(&fixture).await;
    assert!(row["current"]["attributes"].get("description").is_none());

    // A later provider read may return a default for the never-applied field.
    std::fs::write(&focus_path, AUTHORED).unwrap();
    shared.read_response_defaults.lock().unwrap().insert(
        "description".to_string(),
        Value::Concrete(ConcreteValue::String("".into())),
    );
    let (output, has_changes) = plan(&fixture, &wiring).await;
    assert!(
        row["explicit"]["children"].get("description").is_none(),
        "carried write must not author an unapplied attribute (refresh={refresh}): {row:#}\n{output}"
    );
    assert_eq!(row["explicit"], initial["explicit"]);
    assert!(
        row.get("pending_removals").is_none(),
        "the never-applied description must not create pending removals: {row:#}"
    );
    assert!(
        !has_changes && output.contains("No changes."),
        "omitting the never-applied description must converge (refresh={refresh}):\n{output}"
    );
}

#[tokio::test]
async fn removed_key_writeback_carried_write_does_not_author_unapplied_attribute() {
    assert_carried_write_does_not_author_unapplied_attribute(false).await;
}

#[tokio::test]
async fn removed_key_writeback_state_refresh_does_not_author_unapplied_attribute() {
    assert_carried_write_does_not_author_unapplied_attribute(true).await;
}

async fn assert_carried_leaf_refresh_narrows_to_config(v21_whole_value: bool) {
    let fixture = ApplyCancellationFixture::new().with_raw_config(
        r#"let igw = mock.ec2.InternetGateway {
  policy_document = {
    version = "2012-10-17"
    statement = [{ effect = "Allow" }]
  }
}
"#,
    );
    std::fs::write(
        fixture.config_path().join("providers.crn"),
        "provider mock {}\n",
    )
    .unwrap();
    std::fs::write(
        fixture.config_path().join("backend.crn"),
        format!(
            "backend local {{ path = \"{}\" }}\n",
            fixture.state_path().display()
        ),
    )
    .unwrap();

    let mut resource = ResourceState::try_applied("ec2.InternetGateway", "igw", "mock", "mock-id")
        .unwrap()
        .with_attribute(
            "policy_document",
            serde_json::json!({
                "version": "2012-10-17",
                "statement": [{"effect": "Allow", "principal": "old-principal"}]
            }),
        );
    resource.binding = Some(absolute_binding("igw"));
    let mut state = carina_state::StateFile::new();
    state.upsert_resource(resource).unwrap();
    let mut document = serde_json::to_value(state).unwrap();
    if v21_whole_value {
        document["version"] = serde_json::json!(21);
        document["resources"][0]["explicit"] = serde_json::json!({
            "kind": "struct", "children": {
                "policy_document": {"kind": "struct", "children": {
                    "version": {"kind": "leaf"},
                    "statement": {"kind": "whole-value", "pending": [["principal"]]}
                }}
            }
        });
    } else {
        document["resources"][0]
            .as_object_mut()
            .unwrap()
            .remove("explicit");
    }
    // Write the legacy wire form directly so the backend performs conversion
    // on read, before the real carried state-refresh writeback.
    std::fs::write(
        fixture.state_path(),
        serde_json::to_vec_pretty(&document).unwrap(),
    )
    .unwrap();
    let prior_state = fixture
        .backend_handle()
        .read_state()
        .await
        .unwrap()
        .expect("fixture state must exist before carried refresh");
    let prior = prior_state
        .find_resource("mock", "ec2.InternetGateway", "igw")
        .unwrap();
    if v21_whole_value {
        let prior = serde_json::to_value(prior).unwrap();
        assert_eq!(
            prior["explicit"]["children"]["policy_document"]["children"]["statement"],
            serde_json::json!({"kind": "leaf"}),
            "v21 whole-value must reach writeback as Leaf"
        );
        assert_eq!(
            prior["pending_removals"],
            serde_json::json!([["policy_document", "statement", "principal"]])
        );
    } else {
        // Root Leaf is the default authoring record and is omitted on the wire.
        let prior = prior.stored_explicit_for_test();
        assert!(
            prior.has_default_authoring(),
            "missing explicit must decode to root Leaf before writeback"
        );
        assert!(prior.is_empty(), "root Leaf must have no pending removals");
    }

    // The provider has already removed principal. The resource field is a
    // server-populated value that the config has never authored.
    let fresh_policy = serde_json::json!({
        "version": "2012-10-17",
        "statement": [{"effect": "Allow", "resource": ["arn:aws:s3:::server-default/*"]}]
    });
    let shared = ApplyTimeReadShared::default();
    shared
        .created_roles
        .lock()
        .unwrap()
        .insert("igw".to_string(), HashMap::new());
    shared.read_response_defaults.lock().unwrap().insert(
        "policy_document".to_string(),
        carina_core::value::json_to_dsl_value(&fresh_policy)
            .unwrap()
            .unwrap(),
    );
    let wiring = ValidatedWiring::from_factories_for_test(
        fixture.runtime(),
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        &[],
    );
    let loaded = load(&fixture);
    let errors = validate_with_test_factories(
        &loaded.parsed,
        get_base_dir(fixture.config_path()),
        false,
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        HashMap::new(),
        &loaded.duplicate_declarations,
    );
    assert!(
        errors.is_empty(),
        "carried Leaf fixture must validate: {errors:?}"
    );
    let config =
        validated_apply_config_for_test(&wiring, &loaded.parsed, &loaded.unresolved_parsed);
    let refresh_config =
        ValidatedConfig::from_wiring_ref_for_test(&wiring, config.resources().parsed().clone());
    let base_dir = carina_core::paths::ResolvedPath::new(fixture.config_path()).unwrap();
    crate::commands::state::run_state_refresh_locked(
        refresh_config,
        fixture.backend_handle().as_ref(),
        StateLock::disabled_for_test().as_ref(),
        &base_dir,
        fixture.provider_context(),
        fixture.cancel_token(),
    )
    .await
    .expect("carried refresh must succeed without sending policy_document");

    let row = saved_row(&fixture).await;
    let (output, has_changes) = plan(&fixture, &wiring).await;
    assert!(shared.operations.lock().unwrap().is_empty());
    assert!(shared.update_patches.lock().unwrap().is_empty());
    assert_eq!(
        row["current"]["attributes"]["policy_document"],
        fresh_policy
    );
    assert!(
        row.get("pending_removals").is_none(),
        "the removed principal is absent from the read, so pending must clear: {row:#}"
    );
    assert!(
        !has_changes && output.contains("No changes."),
        "carried Leaf must narrow to config so provider-populated resource is projected away (v21_whole_value={v21_whole_value}):\n{output}\nSAVED ROW:\n{row:#}"
    );
    assert_eq!(
        row["explicit"],
        serde_json::json!({
            "kind": "struct", "children": {
                "policy_document": {"kind": "struct", "children": {
                    "version": {"kind": "leaf"},
                    "statement": {"kind": "list-elements", "elements": [
                        {"kind": "struct", "children": {"effect": {"kind": "leaf"}}}
                    ]}
                }}
            }
        }),
        "carried write must persist the config tree, with no opaque Leaf at policy_document or statement"
    );
}

#[tokio::test]
async fn removed_key_writeback_v21_whole_value_refresh_narrows_leaf_to_config() {
    assert_carried_leaf_refresh_narrows_to_config(true).await;
}

#[tokio::test]
async fn removed_key_writeback_v21_deferred_list_refresh_keeps_pending_until_concrete() {
    const DEFERRED: &str = "let igw = mock.ec2.InternetGateway { rules = producer.rules }\n";
    const CONCRETE: &str = "let igw = mock.ec2.InternetGateway { rules = [{ port = 80 }] }\n";
    let fixture = ApplyCancellationFixture::new();
    let state_path = fixture.state_path().display().to_string();
    let fixture = fixture.with_raw_config(format!(
        "backend local {{ path = \"{state_path}\" }}\nprovider mock {{}}\n"
    ));
    let focus_path = fixture.config_path().join("focus.crn");
    let producer_path = fixture.config_path().join("producer.crn");
    std::fs::write(&focus_path, DEFERRED).unwrap();
    std::fs::write(
        &producer_path,
        "let producer = mock.ec2.InternetGateway {}\n",
    )
    .unwrap();

    let fresh_rules = serde_json::json!([{ "port": 80, "description": "old" }]);
    let mut row = ResourceState::try_applied("ec2.InternetGateway", "igw", "mock", "mock-id")
        .unwrap()
        .with_attribute("rules", fresh_rules.clone());
    row.binding = Some(absolute_binding("igw"));
    let mut state = carina_state::StateFile::new();
    state.upsert_resource(row).unwrap();
    let mut document = serde_json::to_value(state).unwrap();
    document["version"] = serde_json::json!(21);
    document["resources"][0]["explicit"] = serde_json::json!({
        "kind": "struct", "children": {
            "rules": {"kind": "whole-value", "pending": [["description"]]}
        }
    });
    std::fs::write(
        fixture.state_path(),
        serde_json::to_vec_pretty(&document).unwrap(),
    )
    .unwrap();
    let pending = serde_json::json!([["rules", "description"]]);
    let prior = saved_row(&fixture).await;
    assert_eq!(prior["pending_removals"], pending);
    assert_eq!(
        prior["explicit"]["children"]["rules"],
        serde_json::json!({"kind": "leaf"})
    );

    let shared = ApplyTimeReadShared::default();
    shared.created_roles.lock().unwrap().insert(
        "igw".to_string(),
        HashMap::from([(
            "rules".to_string(),
            carina_core::value::json_to_dsl_value(&fresh_rules)
                .unwrap()
                .unwrap(),
        )]),
    );
    let wiring = ValidatedWiring::from_factories_for_test(
        fixture.runtime(),
        vec![Box::new(ApplyTimeReadFactory {
            shared: shared.clone(),
        })],
        &[],
    );
    for deferred in [true, false] {
        if !deferred {
            std::fs::write(&focus_path, CONCRETE).unwrap();
            // The producer was never created; replace its apply-time output
            // with concrete config for the second carried write.
            std::fs::write(&producer_path, "").unwrap();
        }
        let loaded = load(&fixture);
        let errors = validate_with_test_factories(
            &loaded.parsed,
            get_base_dir(fixture.config_path()),
            false,
            vec![Box::new(ApplyTimeReadFactory {
                shared: shared.clone(),
            })],
            HashMap::new(),
            &loaded.duplicate_declarations,
        );
        assert!(
            errors.is_empty(),
            "fixture must validate (deferred={deferred}): {errors:?}"
        );
        if deferred {
            let focus = loaded
                .parsed
                .resources
                .iter()
                .find(|resource| resource.id.identity_str() == Some("igw"))
                .unwrap();
            assert!(
                matches!(
                    &focus.attributes["rules"],
                    Value::Deferred(DeferredValue::ResourceRef { .. })
                ),
                "the list config must still be an apply-time reference"
            );
            assert!(
                !shared
                    .created_roles
                    .lock()
                    .unwrap()
                    .contains_key("producer")
            );
        }
        let config =
            validated_apply_config_for_test(&wiring, &loaded.parsed, &loaded.unresolved_parsed);
        let refresh_config =
            ValidatedConfig::from_wiring_ref_for_test(&wiring, config.resources().parsed().clone());
        let base_dir = carina_core::paths::ResolvedPath::new(fixture.config_path()).unwrap();
        crate::commands::state::run_state_refresh_locked(
            refresh_config,
            fixture.backend_handle().as_ref(),
            StateLock::disabled_for_test().as_ref(),
            &base_dir,
            fixture.provider_context(),
            fixture.cancel_token(),
        )
        .await
        .expect("refresh must carry the list without sending it");
        let row = saved_row(&fixture).await;
        assert_eq!(row["current"]["attributes"]["rules"], fresh_rules);
        assert_eq!(
            row["pending_removals"], pending,
            "the read still has description (deferred={deferred}): {row:#}"
        );
        if deferred {
            assert_eq!(
                row["explicit"], prior["explicit"],
                "deferred config must grant no new authoring"
            );
        } else {
            assert_eq!(
                row["explicit"]["children"]["rules"],
                serde_json::json!({
                    "kind": "list-elements", "elements": [
                        {"kind": "struct", "children": {"port": {"kind": "leaf"}}}
                    ]
                })
            );
        }
    }
    assert!(shared.operations.lock().unwrap().is_empty());
    assert!(shared.update_patches.lock().unwrap().is_empty());
    let (output, has_changes) = plan(&fixture, &wiring).await;
    assert!(
        has_changes
            && output.contains("rules")
            && output.contains("description")
            && output.contains("old"),
        "after both carried writes the plan must still show the list removal:\n{output}"
    );
}

#[tokio::test]
async fn removed_key_writeback_missing_explicit_refresh_narrows_root_leaf_to_config() {
    assert_carried_leaf_refresh_narrows_to_config(false).await;
}

#[tokio::test]
async fn removed_key_writeback_nested_default_after_success_converges() {
    let measured = measure(
        "nested-default-after-success",
        r#"let igw = mock.ec2.InternetGateway {
  name = "x"
  settings = { enabled = true, description = "web" }
}
"#,
        r#"let igw = mock.ec2.InternetGateway {
  name = "x"
  settings = { enabled = true }
}
"#,
        serde_json::json!({"settings": {"description": ""}}),
        false,
        false,
    )
    .await;
    assert!(
        measured
            .patches
            .iter()
            .flatten()
            .any(|op| matches!(op, PatchOp::Replace { key, .. } if key == "settings")),
        "step2 must send Replace(settings): {:?}",
        measured.patches
    );
    assert_eq!(
        measured.row["current"]["attributes"]["settings"]["description"],
        serde_json::json!(""),
        "the saved read model must contain the provider's nested default"
    );
    assert!(
        !measured.has_changes,
        "successful nested removal must converge; measured step3:\n{}",
        measured.output
    );
    assert!(
        measured.output.contains("No changes."),
        "{}",
        measured.output
    );
    assert_eq!(
        measured.row["explicit"]["children"]["settings"],
        serde_json::json!({"kind": "struct", "children": {"enabled": {"kind": "leaf"}}}),
        "nested explicit must contain only the authored enabled field"
    );
    assert!(
        measured.row.get("pending_removals").is_none(),
        "successful nested removal must omit pending_removals: {}",
        measured.row
    );
}

#[tokio::test]
async fn removed_key_writeback_rewrite_after_failed_removal_succeeds() {
    let measured = measure_with_third_step(
        "rewrite-after-failed-removal-succeeds",
        TAGS,
        EMPTY,
        serde_json::json!({}),
        false,
        true,
        Some(ThirdStep {
            config: REWRITTEN_TAGS,
            reject_update: false,
        }),
    )
    .await;
    assert_removal_sent(&measured, "tags");
    assert_eq!(
        measured.row["current"]["attributes"]["tags"]["version"],
        "three"
    );
    assert!(
        measured.row.get("pending_removals").is_none(),
        "successful rewrite must omit pending_removals: {}",
        measured.row
    );
    assert!(
        measured.row["explicit"]["children"].get("tags").is_some(),
        "successful rewrite must author tags: {}",
        measured.row
    );
    assert!(
        !measured.has_changes,
        "successful rewrite must converge:\n{}",
        measured.output
    );
    assert!(
        measured.output.contains("No changes."),
        "{}",
        measured.output
    );
}

#[tokio::test]
async fn removed_key_writeback_rewrite_after_failed_removal_fails() {
    let measured = measure_with_third_step(
        "rewrite-after-failed-removal-fails",
        TAGS,
        EMPTY,
        serde_json::json!({}),
        false,
        true,
        Some(ThirdStep {
            config: REWRITTEN_TAGS,
            reject_update: true,
        }),
    )
    .await;
    assert_removal_sent(&measured, "tags");
    assert_eq!(
        measured.row["current"]["attributes"]["tags"]["version"], "one",
        "failed rewrite must leave the provider value unchanged"
    );
    assert!(
        measured.row.get("pending_removals").is_none(),
        "rewritten tags must clear pending_removals even when the update fails: {}",
        measured.row
    );
    assert!(measured.has_changes, "failed rewrite must remain an update");
    assert!(
        measured.output.contains("tags") && measured.output.contains("three"),
        "following plan must update tags to version three:\n{}",
        measured.output
    );
    assert!(
        !measured.output.contains("(removed)"),
        "rewritten tags must be planned as an update, not a removal:\n{}",
        measured.output
    );
}
