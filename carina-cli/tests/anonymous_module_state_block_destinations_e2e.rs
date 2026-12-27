use std::fs;

#[path = "support/state_ops.rs"]
mod state_ops;
use state_ops::*;

fn module_fixture() -> (Scenario, String) {
    let scenario = Scenario::new();
    scenario.write("main.crn", "let m = use { source = './mod' }\n");
    scenario.write("call.crn", "m { n = 'a' c = 'x' }\n");
    scenario.write("mod/arguments.crn", "arguments { n: String\n c: String }\n");
    module_resource(&scenario, "new");
    assert_success(
        "seed anonymous module",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    let state = scenario.state();
    let name = rows(&state)[0]["identity"].as_str().unwrap();
    let prefix = name.strip_suffix(".new").unwrap().to_owned();
    (scenario, prefix)
}

fn module_resource(scenario: &Scenario, binding: &str) {
    scenario.write(
        "mod/main.crn",
        &format!("let {binding} = mock.test.resource {{ name = n comment = c }}\n"),
    );
}

fn edited_call(scenario: &Scenario) {
    scenario.write("call.crn", "m { n = 'a' c = 'y' }\n");
}

fn validated_address(scenario: &Scenario, binding: &str) -> String {
    let text = assert_success(
        "validate anonymous module",
        &scenario.carina(&["validate", "."]),
    );
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("• mock.test.resource."))
        .find(|name| name.ends_with(&format!(".{binding}")))
        .unwrap_or_else(|| panic!("missing declared module child {binding}:\n{text}"))
        .to_owned()
}

fn moved(scenario: &Scenario, from: &str, to: &str) {
    scenario.write(
        "moved.crn",
        &format!(
            "moved {{\n  from = mock.test.resource '{from}'\n  to = mock.test.resource '{to}'\n}}\n"
        ),
    );
}

#[test]
fn edited_anonymous_module_import_uses_reconciled_state_prefix() {
    let (scenario, prefix) = module_fixture();
    let external = scenario.prepare_external_object("e");
    module_resource(&scenario, "new");
    scenario.write(
        "mod/extra.crn",
        "let extra = mock.test.resource { name = 'e' }\n",
    );
    edited_call(&scenario);
    let destination = format!("{prefix}.extra");
    assert_ne!(validated_address(&scenario, "extra"), destination);
    scenario.state_op(Operation::Import, &destination, &external);
    assert_success(
        "validate old module prefix import",
        &scenario.carina(&["validate", "."]),
    );
    let plan = assert_success(
        "plan old module prefix import",
        &scenario.carina(&["plan", "."]),
    );
    assert!(plan.contains("1 to import"), "{plan}");
    assert!(plan.contains("0 to destroy"), "{plan}");
    assert_success(
        "apply old module prefix import",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    assert_eq!(identifier(row(&scenario.state(), &destination)), external);
}

#[test]
fn edited_anonymous_module_rename_requires_the_current_prefix_when_not_reconciled() {
    let (scenario, prefix) = module_fixture();
    module_resource(&scenario, "ren");
    edited_call(&scenario);
    let current = validated_address(&scenario, "ren");
    let previous = format!("{prefix}.ren");
    assert_ne!(current, previous);
    moved(&scenario, &format!("{prefix}.new"), &previous);
    assert_success(
        "validate previous module prefix move",
        &scenario.carina(&["validate", "."]),
    );
    let before = fs::read(scenario.project.join("carina.state.json")).unwrap();
    for args in [
        ["plan", "."].as_slice(),
        ["apply", ".", "--auto-approve"].as_slice(),
    ] {
        let output = scenario.carina(args);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        for fragment in [
            "module instance is now addressed as",
            &current,
            "as the destination",
        ] {
            assert!(text.contains(fragment), "missing {fragment:?}:\n{text}");
        }
        assert!(!text.contains("cannot be confirmed before apply"), "{text}");
        assert_eq!(
            fs::read(scenario.project.join("carina.state.json")).unwrap(),
            before
        );
    }
    moved(&scenario, &format!("{prefix}.new"), &current);
    let plan = assert_success(
        "plan current module prefix move",
        &scenario.carina(&["plan", "."]),
    );
    assert!(plan.contains("1 to move"), "{plan}");
    assert!(plan.contains("0 to destroy"), "{plan}");
}

#[test]
fn applied_anonymous_module_move_survives_an_argument_edit() {
    let (scenario, prefix) = module_fixture();
    module_resource(&scenario, "ren");
    let destination = format!("{prefix}.ren");
    moved(&scenario, &format!("{prefix}.new"), &destination);
    assert_success(
        "apply module child rename",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    let original = identifier(row(&scenario.state(), &destination)).to_owned();
    edited_call(&scenario);
    assert_ne!(validated_address(&scenario, "ren"), destination);
    let plan = assert_success(
        "plan applied module move after edit",
        &scenario.carina(&["plan", "."]),
    );
    assert!(plan.contains("1 to change"), "{plan}");
    assert!(plan.contains("0 to destroy"), "{plan}");
    assert_success(
        "apply edited module after move",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    assert_eq!(identifier(row(&scenario.state(), &destination)), original);
}

#[test]
fn edited_anonymous_module_does_not_defer_an_unknown_child() {
    let (scenario, prefix) = module_fixture();
    edited_call(&scenario);
    moved(
        &scenario,
        &format!("{prefix}.new"),
        &format!("{prefix}.typo"),
    );
    let output = scenario.carina(&["validate", "."]);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("Undeclared `moved.to`"), "{text}");
    assert!(text.contains(&format!("{prefix}.typo")), "{text}");
}
