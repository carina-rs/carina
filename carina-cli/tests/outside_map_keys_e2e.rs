//! Outside map keys are reported only when an update replaces their map.

#[path = "support/mock_scenario.rs"]
mod mock_scenario;

use mock_scenario::{Scenario, success};
use serde_json::{Value, json};

const OUTSIDE: &str = "- outside: '1'  # not managed by Carina";

fn resource(body: &str) -> String {
    format!("let e = mock.test.resource {{ name = 'e' {body} }}\n")
}

fn with_outside_tag(body: &str) -> Scenario {
    let scenario = Scenario::with_main(&resource(body));
    scenario.apply();
    scenario.add_outside_tag();
    scenario
}

fn assert_outside(text: &str) {
    assert_eq!(text.matches(OUTSIDE).count(), 1, "{text}");
}

fn assert_tags_update(scenario: &Scenario, tags: Option<Value>, expected_row: &str) -> String {
    let plan = scenario.plan(&[]);
    assert_outside(&plan);
    assert!(plan.contains(expected_row), "{plan}");
    let apply = scenario.apply_output();
    assert_outside(&apply);
    assert!(apply.contains(expected_row), "{apply}");
    let attributes = scenario.provider_attributes("e");
    assert_eq!(attributes.get("tags"), tags.as_ref(), "{attributes:#}");
    assert!(attributes.pointer("/tags/outside").is_none());
    let ops = scenario.update_ops("e");
    assert_eq!(ops.len(), 1, "{ops:#?}");
    assert_eq!(ops[0]["key"], "tags", "{ops:#?}");
    if let Some(tags) = tags {
        assert_eq!(ops[0]["value"], tags, "{ops:#?}");
        assert_eq!(ops[0]["op"], "replace", "{ops:#?}");
    } else {
        assert_eq!(ops[0]["op"], "remove", "{ops:#?}");
    }
    plan
}

#[test]
fn literal_change_reports_outside_keys_at_both_detail_levels() {
    let scenario = with_outside_tag("tags = { a = '1' z = '1' }");
    scenario.write("main.crn", &resource("tags = { a = '2' z = '2' }"));
    for detail in ["full", "explicit"] {
        assert_outside(&scenario.plan(&["--detail", detail]));
    }
    let names = scenario.plan(&["--detail", "none"]);
    assert!(!names.contains("tags:"), "{names}");
    assert!(!names.contains("outside:"), "{names}");
    let json = scenario.plan(&["--json"]);
    serde_json::from_str::<Value>(&json).expect("JSON plan");
    assert!(!json.contains("not managed by Carina"), "{json}");

    let plan = assert_tags_update(
        &scenario,
        Some(json!({"a": "2", "z": "2"})),
        "~ a: '1' → '2'",
    );
    assert!(plan.find("~ a:").unwrap() < plan.find("- outside:").unwrap());
    assert!(plan.find("- outside:").unwrap() < plan.find("~ z:").unwrap());
}

#[test]
fn changed_reference_to_replaced_resource_reports_outside_keys() {
    let before = "let r = mock.test.resource { name = 'r1' comment = '1' }\n\
        let e = mock.test.resource { name = 'e' tags = { a = r.comment } }\n";
    let scenario = Scenario::with_main(before);
    scenario.apply();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &before.replace("r1", "r2").replace("'1'", "'2'"),
    );
    let plan = scenario.plan(&[]);
    assert_outside(&plan);
    assert!(plan.contains("~ a:"), "{plan}");
    let apply = scenario.apply_output();
    assert_outside(&apply);
    assert_eq!(scenario.provider_attributes("e")["tags"], json!({"a": "2"}));
    let ops = scenario.update_ops("e");
    assert_eq!(ops.len(), 1, "{ops:#?}");
    assert_eq!(ops[0]["value"], json!({"a": "2"}), "{ops:#?}");
}

#[test]
fn removing_a_managed_key_reports_outside_keys() {
    let scenario = with_outside_tag("tags = { a = '1' b = '1' }");
    scenario.write("main.crn", &resource("tags = { a = '1' }"));
    assert_tags_update(&scenario, Some(json!({"a": "1"})), "- b: '1'");
}

#[test]
fn adding_a_managed_key_reports_outside_keys() {
    let scenario = with_outside_tag("tags = { a = '1' }");
    scenario.write("main.crn", &resource("tags = { a = '1' b = '2' }"));
    assert_tags_update(&scenario, Some(json!({"a": "1", "b": "2"})), "+ b: '2'");
}

#[test]
fn empty_map_reports_outside_keys() {
    let scenario = with_outside_tag("tags = { a = '1' }");
    scenario.write("main.crn", &resource("tags = {}"));
    assert_tags_update(&scenario, Some(json!({})), "- a: '1'");
}

#[test]
fn removed_map_attribute_reports_outside_keys() {
    let scenario = with_outside_tag("tags = { a = '1' }");
    scenario.write("main.crn", &resource(""));
    assert_tags_update(&scenario, None, "- a: '1'");
}

#[test]
fn ignored_key_with_changed_sibling_still_reports_outside_keys() {
    let before = "tags = { k = '1' a = '1' } directives { ignore_changes = [tags['k']] }";
    let scenario = with_outside_tag(before);
    scenario.edit_provider_attributes("e", |attributes| {
        attributes["tags"]["k"] = json!("external");
    });
    scenario.write("main.crn", &resource(&before.replace("a = '1'", "a = '2'")));
    let plan = assert_tags_update(
        &scenario,
        Some(json!({"a": "2", "k": "external"})),
        "~ a: '1' → '2'",
    );
    assert!(!plan.contains("- k:"), "{plan}");
}

fn default_tags_change(authored: bool) {
    let scenario = Scenario::with_main(&resource(if authored { "tags = { a = '1' }" } else { "" }));
    scenario.write(
        "providers.crn",
        "provider mock { default_tags = { Team = '1' } }\n",
    );
    scenario.apply();
    scenario.add_outside_tag();
    scenario.write(
        "providers.crn",
        "provider mock { default_tags = { Team = '2' } }\n",
    );
    let tags = if authored {
        json!({"a": "1", "Team": "2"})
    } else {
        json!({"Team": "2"})
    };
    assert_tags_update(&scenario, Some(tags), "~ Team: '1' → '2'  # default_tags");
}

#[test]
fn default_tags_change_with_authored_tags_reports_outside_keys() {
    default_tags_change(true);
}

#[test]
fn default_tags_change_without_authored_tags_reports_outside_keys() {
    default_tags_change(false);
}

const NESTED: &str = "let e = mock.test.nested_map {\n\
    name = 'e' comment = '1'\n\
    config = { label = '1' labels = { a = '1' } token = 'token' }\n\
}\n";

fn with_nested_outside() -> Scenario {
    let scenario = Scenario::with_main(NESTED);
    scenario.apply();
    scenario.edit_provider_attributes("e", |attributes| {
        attributes["config"]["labels"]["outside"] = json!("1");
    });
    scenario
}

fn assert_nested_update(scenario: &Scenario, expected_row: Option<&str>, kind: &str) {
    let plan = scenario.plan(&[]);
    assert_outside(&plan);
    assert!(
        plan.contains("config:") && plan.contains("labels:"),
        "{plan}"
    );
    let apply = scenario.apply_output();
    assert_outside(&apply);
    if let Some(row) = expected_row {
        assert!(plan.contains(row), "{plan}");
        assert!(apply.contains(row), "{apply}");
    } else {
        assert!(!plan.contains("~ label:"), "{plan}");
        assert!(!plan.contains("~ a:"), "{plan}");
        assert!(!plan.contains("token:"), "{plan}");
        assert!(plan.contains("# (1 unchanged attribute hidden)"), "{plan}");
    }
    let attributes = scenario.provider_attributes("e");
    assert!(
        attributes.pointer("/config/labels/outside").is_none(),
        "{attributes:#}"
    );
    let ops = scenario.update_ops_for("test.nested_map", "e");
    let config = ops
        .iter()
        .find(|op| op["key"] == "config")
        .expect("config is sent");
    assert_eq!(config["op"], kind, "{ops:#?}");
    assert!(
        config["value"]["labels"].get("outside").is_none(),
        "{ops:#?}"
    );
}

#[test]
fn struct_sibling_change_reports_nested_outside_map_keys() {
    let scenario = with_nested_outside();
    scenario.write("main.crn", &NESTED.replace("label = '1'", "label = '2'"));
    assert_nested_update(&scenario, Some("~ label: '1' → '2'"), "replace");
    assert_eq!(scenario.provider_attributes("e")["config"]["label"], "2");
}

#[test]
fn nested_map_key_change_reports_outside_keys() {
    let scenario = with_nested_outside();
    scenario.write("main.crn", &NESTED.replace("a = '1'", "a = '2'"));
    assert_nested_update(&scenario, Some("~ a: '1' → '2'"), "replace");
    assert_eq!(
        scenario.provider_attributes("e")["config"]["labels"]["a"],
        "2"
    );
}

#[test]
fn write_only_reassert_reports_nested_outside_map_keys() {
    let scenario = with_nested_outside();
    scenario.write(
        "main.crn",
        &NESTED.replace("comment = '1'", "comment = '2'"),
    );
    assert_nested_update(&scenario, None, "reassert");
    assert_eq!(scenario.provider_attributes("e")["comment"], "2");
}

#[test]
fn outside_key_alone_does_not_plan_or_apply_an_update() {
    let scenario = with_outside_tag("tags = { a = '1' }");
    let plan = scenario.plan(&[]);
    assert!(
        !plan.contains("tags:") && !plan.contains("outside:"),
        "{plan}"
    );
    assert!(!plan.contains("~ mock.test.resource"), "{plan}");
    let apply = scenario.apply_output();
    assert!(!apply.contains("outside:"), "{apply}");
    assert!(scenario.mutations().is_empty());
    assert_eq!(scenario.provider_attributes("e")["tags"]["outside"], "1");
}

#[test]
fn comment_only_update_does_not_send_or_report_tags() {
    let before = "comment = '1' tags = { a = '1' }";
    let scenario = with_outside_tag(before);
    scenario.write(
        "main.crn",
        &resource(&before.replace("comment = '1'", "comment = '2'")),
    );
    let plan = scenario.plan(&[]);
    let apply = scenario.apply_output();
    for text in [&plan, &apply] {
        assert!(
            !text.contains("tags:") && !text.contains("outside:"),
            "{text}"
        );
    }
    assert_eq!(scenario.provider_attributes("e")["tags"]["outside"], "1");
    let ops = scenario.update_ops("e");
    assert_eq!(ops.len(), 1, "{ops:#?}");
    assert_eq!(ops[0]["key"], "comment", "{ops:#?}");
}

#[test]
fn unauthored_struct_map_field_stays_hidden() {
    let before = "let e = mock.test.nested_map { name = 'e' config = { label = '1' } }\n";
    let scenario = Scenario::with_main(before);
    scenario.apply();
    scenario.edit_provider_attributes("e", |attributes| {
        attributes["config"]["labels"] = json!({"outside": "1"});
    });
    scenario.write("main.crn", &before.replace("label = '1'", "label = '2'"));
    let plan = scenario.plan(&[]);
    let apply = scenario.apply_output();
    for text in [&plan, &apply] {
        assert!(
            !text.contains("labels:") && !text.contains("outside:"),
            "{text}"
        );
    }
    assert!(
        scenario.provider_attributes("e")["config"]
            .get("labels")
            .is_none()
    );
}

#[test]
fn whole_map_ignored_does_not_send_or_report_tags() {
    let before = "comment = '1' tags = { a = '1' } directives { ignore_changes = [tags] }";
    let scenario = with_outside_tag(before);
    scenario.write(
        "main.crn",
        &resource(&before.replace("comment = '1'", "comment = '2'")),
    );
    let plan = scenario.plan(&[]);
    let apply = scenario.apply_output();
    for text in [&plan, &apply] {
        assert!(
            !text.contains("tags:") && !text.contains("outside:"),
            "{text}"
        );
    }
    assert_eq!(scenario.provider_attributes("e")["tags"]["outside"], "1");
    assert!(
        scenario
            .update_ops("e")
            .iter()
            .all(|op| op["key"] != "tags")
    );
}

#[test]
fn missing_authoring_record_keeps_unannotated_removal() {
    let scenario = with_outside_tag("tags = { a = '1' }");
    let mut state = scenario.json("carina.state.json");
    for row in state["resources"].as_array_mut().unwrap() {
        let row = row.as_object_mut().unwrap();
        row.remove("explicit");
        row.remove("pending_removals");
    }
    scenario.write(
        "carina.state.json",
        &serde_json::to_string_pretty(&state).unwrap(),
    );
    scenario.write("main.crn", &resource("tags = { a = '2' }"));
    let plan = scenario.plan(&[]);
    let apply = scenario.apply_output();
    for text in [&plan, &apply] {
        assert!(
            text.lines().any(|line| line.trim() == "- outside: '1'"),
            "{text}"
        );
        assert!(!text.contains("not managed by Carina"), "{text}");
    }
    assert_eq!(scenario.provider_attributes("e")["tags"], json!({"a": "2"}));
}

fn resource_block(text: &str, header: &str) -> String {
    let mut lines = text
        .lines()
        .skip_while(|line| !line.trim_start().starts_with(header));
    let first = lines
        .next()
        .unwrap_or_else(|| panic!("missing {header}:\n{text}"));
    std::iter::once(first)
        .chain(lines.take_while(|line| !line.trim().is_empty()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn saved_plan_display(moved: bool) {
    let before = "let e = mock.test.nested_map { name = 'e' config = { labels = { a = '1' } } }\n";
    let scenario = Scenario::with_main(before);
    scenario.apply();
    scenario.edit_provider_attributes("e", |attributes| {
        attributes["config"]["labels"]["outside"] = json!("1");
        attributes["config"]["label"] = json!("SERVER_DEFAULT");
    });
    let mut after = before.replace("a = '1'", "a = '2'");
    let binding = if moved { "renamed_e" } else { "e" };
    if moved {
        after = after.replace("let e =", "let renamed_e =");
        scenario.write(
            "moved.crn",
            "moved { from = mock.test.nested_map 'e' to = mock.test.nested_map 'renamed_e' }\n",
        );
    }
    scenario.write("main.crn", &after);
    let plan = scenario.plan(&["--out", "saved.plan.json"]);
    assert_outside(&plan);
    assert!(!plan.contains("SERVER_DEFAULT"), "{plan}");
    assert!(
        !scenario
            .json("saved.plan.json")
            .to_string()
            .contains("not managed by Carina")
    );
    scenario.clear_logs();
    let output = scenario.carina(&["apply", "--auto-approve", "--lock=false", "saved.plan.json"]);
    success("apply saved plan", &output);
    let apply = String::from_utf8_lossy(&output.stdout);
    assert_outside(&apply);
    assert!(!apply.contains("SERVER_DEFAULT"), "{apply}");
    let header = format!("~ mock.test.nested_map {binding}");
    assert_eq!(
        resource_block(&plan, &header),
        resource_block(&apply, &header)
    );
    if moved {
        assert!(apply.contains("renamed_e (moved from: e)"), "{apply}");
    }
    assert_eq!(
        scenario.provider_attributes(binding)["config"]["labels"],
        json!({"a": "2"})
    );
}

#[test]
fn saved_plan_apply_matches_original_resource_block_and_hides_struct_defaults() {
    saved_plan_display(false);
}

#[test]
fn moved_saved_plan_apply_matches_original_resource_block() {
    saved_plan_display(true);
}

#[test]
fn saved_plan_reassert_matches_original_resource_block() {
    let scenario = with_nested_outside();
    scenario.write(
        "main.crn",
        &NESTED.replace("comment = '1'", "comment = '2'"),
    );
    let plan = scenario.plan(&["--out", "saved.plan.json"]);
    assert_outside(&plan);
    scenario.clear_logs();
    let output = scenario.carina(&["apply", "--auto-approve", "--lock=false", "saved.plan.json"]);
    success("apply saved reassert", &output);
    let apply = String::from_utf8_lossy(&output.stdout);
    assert_outside(&apply);
    assert_eq!(
        resource_block(&plan, "~ mock.test.nested_map e"),
        resource_block(&apply, "~ mock.test.nested_map e"),
    );
    assert!(
        scenario
            .provider_attributes("e")
            .pointer("/config/labels/outside")
            .is_none()
    );
    let ops = scenario.update_ops_for("test.nested_map", "e");
    assert!(
        ops.iter()
            .any(|op| op["key"] == "config" && op["op"] == "reassert"),
        "{ops:#?}"
    );
}

fn captured(scenario: &Scenario, args: &[&str]) -> String {
    let output = scenario.carina(args);
    success("secret scenario", &output);
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn secret_managed_tag_is_never_printed_when_a_sibling_changes() {
    let scenario = with_outside_tag("tags = { a = '1' s = secret('SEKRET') }");
    scenario.write(
        "main.crn",
        &resource("tags = { a = '2' s = secret('SEKRET') }"),
    );
    for args in [
        vec!["plan", "."],
        vec!["apply", "--auto-approve", "--lock=false", "."],
    ] {
        let text = captured(&scenario, &args);
        assert_outside(&text);
        assert!(!text.contains("SEKRET"), "{text}");
    }
    let tags = scenario.provider_attributes("e")["tags"].clone();
    assert!(tags.get("outside").is_none());
    assert_eq!(tags["s"], "SEKRET");
}

#[test]
fn removed_secret_tag_stays_protected_alongside_outside_removal() {
    let scenario = with_outside_tag("tags = { a = '1' s = secret('SEKRET') }");
    scenario.write("main.crn", &resource("tags = { a = '1' }"));
    for args in [
        vec!["plan", "."],
        vec!["apply", "--auto-approve", "--lock=false", "."],
    ] {
        let text = captured(&scenario, &args);
        assert_outside(&text);
        assert!(text.contains("- s: (secret)"), "{text}");
        assert!(!text.contains("SEKRET"), "{text}");
    }
    assert_eq!(scenario.provider_attributes("e")["tags"], json!({"a": "1"}));
}

#[test]
fn outside_value_equal_to_secret_text_is_printed_as_an_ordinary_value() {
    let scenario = with_outside_tag("tags = { a = '1' s = secret('SEKRET') }");
    scenario.edit_provider_attributes("e", |attributes| {
        attributes["tags"]["outside"] = json!("SEKRET")
    });
    scenario.write(
        "main.crn",
        &resource("tags = { a = '2' s = secret('SEKRET') }"),
    );
    for args in [
        vec!["plan", "."],
        vec!["apply", "--auto-approve", "--lock=false", "."],
    ] {
        let text = captured(&scenario, &args);
        assert!(
            text.contains("- outside: 'SEKRET'  # not managed by Carina"),
            "{text}"
        );
        assert_eq!(text.matches("SEKRET").count(), 1, "{text}");
    }
    assert!(
        scenario.provider_attributes("e")["tags"]
            .get("outside")
            .is_none()
    );
}

#[test]
fn replacements_keep_outside_keys_hidden_in_both_orders() {
    for create_first in [false, true] {
        let before =
            format!("tags = {{ a = '1' }} directives {{ create_before_destroy = {create_first} }}");
        let scenario = with_outside_tag(&before);
        scenario.write(
            "main.crn",
            &resource(&before).replace("name = 'e'", "name = 'new'"),
        );
        let plan = scenario.plan(&[]);
        let apply = scenario.apply_output();
        for text in [&plan, &apply] {
            assert!(!text.contains("outside:"), "{text}");
            assert!(!text.contains("not managed by Carina"), "{text}");
        }
        assert_eq!(scenario.provider_attributes("e")["tags"], json!({"a": "1"}));
    }
}
