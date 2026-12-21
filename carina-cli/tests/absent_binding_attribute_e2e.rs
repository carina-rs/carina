//! Process-level regressions for definitively absent local attributes (carina#4601).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let project = temp.path().to_path_buf();
        fs::write(
            project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("backend fixture");
        fs::write(project.join("providers.crn"), "provider mock { }\n").expect("provider fixture");
        Self {
            _temp: temp,
            project,
        }
    }

    fn write_source(&self, comment: bool) {
        let comment = if comment { "comment = \"plain0\"" } else { "" };
        fs::write(
            self.project.join("main.crn"),
            format!("let src = mock.test.resource {{ name = \"src\" {comment} }}\n"),
        )
        .expect("source fixture");
    }

    fn write_reference(&self, fallback: bool) {
        let reference = if fallback {
            "src.comment ?? \"fallback\""
        } else {
            "src.comment"
        };
        fs::write(
            self.project.join("main.crn"),
            format!(
                "let src = mock.test.resource {{ name = \"src\" }}\n\
                 mock.test.resource {{ name = \"dst\" comment = {reference} }}\n"
            ),
        )
        .expect("reference fixture");
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-state.json"),
            )
            .env_remove("CLICOLOR_FORCE")
            .args(args)
            .output()
            .expect("carina command")
    }

    fn init(&self) {
        assert_success("init", &self.run(&["init", "."]));
    }

    fn apply(&self) -> Output {
        self.run(&["apply", ".", "--auto-approve"])
    }

    fn apply_source(&self, comment: bool) {
        self.write_source(comment);
        self.init();
        assert_success("initial apply", &self.apply());
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.project.join("carina.state.json")).expect("persisted state"),
        )
        .expect("state JSON")
    }

    fn remove_source_output(&self, attribute: &str) {
        let mut state = self.state();
        let source = state["resources"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|resource| resource["binding"] == "src")
            .expect("source row");
        let identifier = source["current"]["identifier"].as_str().unwrap().to_owned();
        assert!(
            source["current"]["attributes"]
                .as_object_mut()
                .unwrap()
                .remove(attribute)
                .is_some()
        );
        fs::write(
            self.project.join("carina.state.json"),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();

        // Keep refresh from restoring the output removed from the local row.
        let path = self.project.join("mock-state.json");
        let mut provider: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(
            provider["states"][&identifier]
                .as_object_mut()
                .unwrap()
                .remove(attribute)
                .is_some()
        );
        fs::write(path, serde_json::to_vec_pretty(&provider).unwrap()).unwrap();
    }

    fn write_mixed_exports(&self) {
        fs::write(
            self.project.join("exports.crn"),
            "exports { a: String = src.name x: String = src.comment }\n",
        )
        .unwrap();
    }

    fn drift_source_tags(&self) {
        let state = self.state();
        let source = state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|resource| resource["binding"] == "src")
            .expect("source row");
        let identifier = source["current"]["identifier"].as_str().unwrap();
        let path = self.project.join("mock-state.json");
        let mut provider: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        provider["states"][identifier]["tags"] = serde_json::json!({ "drift": "observed" });
        fs::write(path, serde_json::to_vec_pretty(&provider).unwrap()).unwrap();
    }

    fn write_module(&self, extra: &str, output_attribute: &str) {
        let module = self.project.join("mod");
        fs::create_dir_all(&module).unwrap();
        fs::write(
            module.join("main.crn"),
            format!(
                "let child = mock.test.resource {{ name = \"child\" {extra} }}\n\
                 attributes {{ out: String = child.{output_attribute} }}\n"
            ),
        )
        .unwrap();
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed:\n{}",
        output_text(output),
    );
}

fn assert_no_wait_hint(text: &str) {
    assert!(
        !text.to_ascii_lowercase().contains("add a `wait"),
        "misleading wait hint:\n{text}"
    );
}

fn assert_absent_attribute_error(output: &Output, removed: bool) {
    assert_absent_attribute_reference_error(output, removed, "src.comment");
    let text = output_text(output);
    assert_no_wait_hint(&text);
}

fn assert_absent_attribute_reference_error(output: &Output, removed: bool, reference: &str) {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    for expected in [
        "dst",
        "comment",
        reference,
        "Set `comment` on `src`",
        "remove the reference",
    ] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    let reason = if removed {
        "removed by this plan"
    } else {
        "provider did not return it"
    };
    assert!(text.contains(reason), "missing {reason:?}:\n{text}");
    let diagnostic = text
        .lines()
        .find(|line| line.contains("refers to an attribute"))
        .expect("missing-attribute diagnostic");
    assert!(
        !diagnostic.contains("wait"),
        "misleading wait hint:\n{text}"
    );
    assert!(!text.contains("plain0"), "source value leaked:\n{text}");
}

fn assert_missing_export_is_skipped(output: &Output) {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    for expected in [
        "export x not written:",
        "src.comment",
        "provider did not return it",
        "Set `comment` on `src`",
        "remove the reference",
        "1 export not written",
    ] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    assert_no_wait_hint(&text);
}

#[test]
fn absent_binding_export_failure_keeps_other_exports_after_apply() {
    let scenario = Scenario::new();
    scenario.write_source(false);
    scenario.write_mixed_exports();
    scenario.init();

    let apply = scenario.apply();
    assert_eq!(
        scenario.state()["exports"],
        serde_json::json!({ "a": "src" }),
        "{}",
        output_text(&apply),
    );
    assert_missing_export_is_skipped(&apply);
}

#[test]
fn absent_binding_export_failure_keeps_drift_and_other_exports_after_refresh() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    scenario.write_mixed_exports();
    scenario.drift_source_tags();

    let refresh = scenario.run(&["state", "refresh", "."]);
    let state = scenario.state();
    let source = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["binding"] == "src")
        .unwrap();
    assert_eq!(
        source["current"]["attributes"]["tags"],
        serde_json::json!({ "drift": "observed" }),
        "drift was not saved:\n{}",
        output_text(&refresh),
    );
    assert_eq!(state["exports"], serde_json::json!({ "a": "src" }));
    assert_missing_export_is_skipped(&refresh);
}

#[test]
fn absent_binding_replacement_coalesce_stays_pending_during_plan() {
    let scenario = Scenario::new();
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" replacement_key = \"before\" }\n",
    )
    .unwrap();
    scenario.init();
    assert_success("initial source apply", &scenario.apply());
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src-after\" replacement_key = \"after\" }\n\
         mock.test.resource { name = \"dst2\" comment = src.comment ?? \"fb\" }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("replacement coalesce plan", &plan);
    let text = output_text(&plan);
    assert!(text.contains("must be replaced"), "{text}");
    assert!(text.contains("comment: src.comment ?? 'fb'"), "{text}");
}

#[test]
fn absent_binding_loop_iterable_keeps_existing_apply_diagnostic() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" }\n\
         for k, v in src.tags { mock.test.resource { name = \"x-${k}\" comment = v } }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("missing loop iterable plan", &plan);
    assert!(output_text(&plan).contains("records after src resolves"));
    let apply = scenario.apply();
    let text = output_text(&apply);
    assert_eq!(apply.status.code(), Some(1), "{text}");
    let diagnostic = text
        .lines()
        .find_map(|line| {
            line.find("cannot create the resources of this loop:")
                .map(|start| line[start..].trim())
        })
        .unwrap_or_else(|| panic!("missing loop-iterable diagnostic:\n{text}"));
    assert_eq!(
        diagnostic,
        "cannot create the resources of this loop: `src` has no value for `tags`. If it can be missing, write `(src.tags ?? {})` to create no resources in that case."
    );
    assert!(!text.contains("refers to an attribute"), "{text}");
}

#[test]
fn absent_binding_loop_body_attribute_still_fails_at_plan() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" }\n\
         let rows = mock.test.resource { name = \"rows\" tags = { a = \"value\" } }\n\
         for k, v in rows.tags { mock.test.resource { name = \"x-${k}\" comment = src.comment } }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    let text = output_text(&plan);
    assert_eq!(plan.status.code(), Some(1), "{text}");
    assert!(text.contains("src.comment"), "{text}");
    assert!(text.contains("provider did not return it"), "{text}");
    assert_no_wait_hint(&text);
}

#[test]
fn absent_binding_module_consumer_and_producer_labels_are_qualified() {
    let scenario = Scenario::new();
    scenario.write_module("", "name");
    fs::write(
        scenario.project.join("main.crn"),
        "let m = use { source = \"./mod\" }\nlet inst = m {}\n",
    )
    .unwrap();
    scenario.init();
    assert_success("initial module apply", &scenario.apply());
    fs::write(
        scenario.project.join("mod/main.crn"),
        "let child = mock.test.resource { name = \"child\" }\n\
         mock.test.resource { name = \"d\" comment = child.comment }\n\
         attributes { out: String = child.name }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    let text = output_text(&plan);
    assert_eq!(plan.status.code(), Some(1), "{text}");
    assert!(
        text.contains("resource `inst.d`, attribute `comment`"),
        "{text}"
    );
    assert!(text.contains("Set `comment` on `inst.child`"), "{text}");
}

#[test]
fn absent_binding_module_argument_in_resource_attribute_still_fails_at_plan() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    fs::create_dir(scenario.project.join("mod")).unwrap();
    fs::write(
        scenario.project.join("mod/main.crn"),
        "arguments { c: String }\nmock.test.resource { name = \"inner\" comment = c }\n",
    )
    .unwrap();
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" }\n\
         let m = use { source = \"./mod\" }\n\
         let inst = m { c = src.comment }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    let text = output_text(&plan);
    assert_eq!(plan.status.code(), Some(1), "{text}");
    assert!(text.contains("src.comment"), "{text}");
    assert!(text.contains("provider did not return it"), "{text}");
    assert_no_wait_hint(&text);
}

#[test]
fn absent_binding_replacement_query_input_stays_pending_during_plan() {
    let scenario = Scenario::new();
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" replacement_key = \"before\" }\n",
    )
    .unwrap();
    scenario.init();
    assert_success("initial source apply", &scenario.apply());
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src-after\" replacement_key = \"after\" }\n\
         let q = read mock.iam.Roles { name_regex = src.comment }\n\
         mock.test.resource { name = \"dst\" comment = q.names[0] }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("replacement query plan", &plan);
    let text = output_text(&plan);
    assert!(text.contains("must be replaced"), "{text}");
    assert!(text.contains("name_regex: src.comment"), "{text}");
}

#[test]
fn absent_binding_module_output_survives_initial_and_changing_apply() {
    let scenario = Scenario::new();
    scenario.write_module("", "comment");
    fs::write(
        scenario.project.join("main.crn"),
        "let m = use { source = \"./mod\" }\nlet inst = m {}\n",
    )
    .unwrap();
    scenario.init();
    assert_success("initial module apply", &scenario.apply());
    scenario.write_module("tags = { revision = \"after\" }", "comment");
    assert_success("changing module apply", &scenario.apply());
    assert!(
        scenario.state()["resources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|resource| resource["current"]["attributes"]["tags"]["revision"] == "after")
    );
}

fn assert_module_output_consumer_stays_deferred(fallback: bool) {
    let scenario = Scenario::new();
    scenario.write_module("", "name");
    let root = "let m = use { source = \"./mod\" }\nlet inst = m {}\n";
    fs::write(scenario.project.join("main.crn"), root).unwrap();
    scenario.init();
    assert_success("initial module with present output", &scenario.apply());
    scenario.write_module("", "comment");
    let reference = if fallback {
        "inst.out ?? \"fb\""
    } else {
        "inst.out"
    };
    fs::write(
        scenario.project.join("main.crn"),
        format!("{root}mock.test.resource {{ name = \"dst2\" comment = {reference} }}\n"),
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("deferred module output plan", &plan);
    let text = output_text(&plan);
    let expected = if fallback {
        "comment: inst.out ?? 'fb'"
    } else {
        "comment: inst.child.comment"
    };
    assert!(text.contains(expected), "{text}");
    let apply = scenario.apply();
    let text = output_text(&apply);
    assert_eq!(apply.status.code(), Some(1), "{text}");
    if fallback {
        assert!(text.contains("unresolved coalesce expression"), "{text}");
    } else {
        assert!(text.contains("inst.child.comment"), "{text}");
        assert!(text.contains("has not been published yet"), "{text}");
    }
    assert!(!text.contains("refers to an attribute"), "{text}");
}

#[test]
fn absent_binding_module_output_coalesce_consumer_stays_deferred() {
    assert_module_output_consumer_stays_deferred(true);
}

#[test]
fn absent_binding_module_output_plain_consumer_stays_deferred() {
    assert_module_output_consumer_stays_deferred(false);
}

#[test]
fn absent_binding_removed_attribute_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(true);
    scenario.write_reference(false);

    assert_success("validate", &scenario.run(&["validate", "."]));
    assert_absent_attribute_error(&scenario.run(&["plan", "."]), true);
    assert_absent_attribute_error(&scenario.apply(), true);
}

#[test]
fn absent_binding_removed_attribute_json_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(true);
    scenario.write_reference(false);

    assert_absent_attribute_error(&scenario.run(&["plan", ".", "--json"]), true);
}

#[test]
fn absent_binding_removed_attribute_saved_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(true);
    scenario.write_reference(false);

    assert_absent_attribute_error(
        &scenario.run(&["plan", ".", "--out", "saved-plan.json"]),
        true,
    );
    assert!(!scenario.project.join("saved-plan.json").exists());
}

#[test]
fn absent_binding_new_source_plans_then_apply_reports_missing_attribute() {
    let scenario = Scenario::new();
    scenario.write_reference(false);
    scenario.init();

    assert_success("validate", &scenario.run(&["validate", "."]));
    for args in [
        vec!["plan", "."],
        vec!["plan", ".", "--json"],
        vec!["plan", ".", "--out", "saved-plan.json"],
    ] {
        assert_success("new source plan", &scenario.run(&args));
    }
    assert_absent_attribute_error(&scenario.apply(), false);
    assert_eq!(scenario.state()["resources"].as_array().unwrap().len(), 1);
}

#[test]
fn absent_binding_applied_source_without_attribute_plan_fails() {
    let scenario = Scenario::new();
    scenario.write_reference(false);
    scenario.init();
    let apply = scenario.apply();
    assert_eq!(apply.status.code(), Some(1), "{}", output_text(&apply));
    assert_eq!(scenario.state()["resources"].as_array().unwrap().len(), 1);

    assert_success("validate after apply", &scenario.run(&["validate", "."]));
    for args in [
        vec!["plan", "."],
        vec!["plan", ".", "--json"],
        vec!["plan", ".", "--out", "saved-plan.json"],
    ] {
        assert_absent_attribute_error(&scenario.run(&args), false);
    }
}

#[test]
fn absent_binding_replaced_source_plans_then_apply_reports_not_returned() {
    let scenario = Scenario::new();
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" replacement_key = \"before\" }\n",
    )
    .unwrap();
    scenario.init();
    assert_success("initial source apply", &scenario.apply());
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src-after\" replacement_key = \"after\" }\n\
         mock.test.resource { name = \"dst\" comment = src.comment }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("replacement source plan", &plan);
    assert!(
        output_text(&plan).contains("src.comment"),
        "{}",
        output_text(&plan)
    );
    assert_absent_attribute_error(&scenario.apply(), false);
}

#[test]
fn absent_binding_updating_source_unset_attribute_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" tags = { revision = \"after\" } }\n\
         mock.test.resource { name = \"dst\" comment = src.comment }\n",
    )
    .unwrap();

    assert_absent_attribute_error(&scenario.run(&["plan", "."]), false);
}

#[test]
fn absent_binding_updating_refreshable_output_coalesce_stays_pending() {
    let scenario = Scenario::new();
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" comment = \"a\" }\n",
    )
    .unwrap();
    scenario.init();
    assert_success("initial source apply", &scenario.apply());
    scenario.remove_source_output("identifier");
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" comment = \"b\" }\n\
         mock.test.resource { name = \"dst2\" comment = src.identifier ?? \"fb\" }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("refreshable output coalesce plan", &plan);
    let text = output_text(&plan);
    assert!(text.contains("comment: src.identifier ?? 'fb'"), "{text}");
}

#[test]
fn absent_binding_settable_attribute_keeps_configuration_guidance() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    scenario.write_reference(false);
    let plan = scenario.run(&["plan", "."]);
    assert_eq!(plan.status.code(), Some(1), "{}", output_text(&plan));
    assert!(output_text(&plan).contains(
        "`src.comment` refers to an attribute that `src` does not have: it is not set in the configuration and the provider did not return it. Set `comment` on `src`, or remove the reference."
    ));
}

fn assert_provider_output_guidance(output: &Output) {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("`src.identifier` refers to an attribute that `src` does not have: the provider did not return it. Remove the reference, or use `src.identifier ?? <default>`."),
        "{text}"
    );
    assert!(!text.contains("Set `identifier`"), "{text}");
    assert!(!text.contains("not set in the configuration"), "{text}");
    assert_no_wait_hint(&text);
}

#[test]
fn absent_binding_provider_output_uses_output_guidance_at_plan_and_apply() {
    for route in ["plan", "live-apply", "saved-apply"] {
        let scenario = Scenario::new();
        scenario.apply_source(false);
        scenario.remove_source_output("identifier");
        let update = if route == "plan" {
            ""
        } else {
            "comment = \"updated\""
        };
        fs::write(
            scenario.project.join("main.crn"),
            format!(
                "let src = mock.test.resource {{ name = \"src\" {update} }}\n\
                 mock.test.resource {{ name = \"dst2\" comment = src.identifier }}\n"
            ),
        )
        .unwrap();
        match route {
            "plan" => assert_provider_output_guidance(&scenario.run(&["plan", "."])),
            "live-apply" => assert_provider_output_guidance(&scenario.apply()),
            "saved-apply" => {
                assert_success(
                    "refreshable output saved plan",
                    &scenario.run(&["plan", ".", "--out", "saved-plan.json"]),
                );
                assert_provider_output_guidance(&scenario.run(&[
                    "apply",
                    "saved-plan.json",
                    "--auto-approve",
                ]));
            }
            _ => unreachable!("the fixture enumerates its routes"),
        }
    }
}

#[test]
fn absent_binding_provider_output_export_reuses_output_guidance() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    scenario.remove_source_output("identifier");
    fs::write(
        scenario.project.join("exports.crn"),
        "exports { a: String = src.name x: String = src.identifier }\n",
    )
    .unwrap();

    let refresh = scenario.run(&["state", "refresh", "."]);
    assert_provider_output_guidance(&refresh);
    assert!(output_text(&refresh).contains("export x not written:"));
    assert_eq!(
        scenario.state()["exports"],
        serde_json::json!({ "a": "src" })
    );
}

#[test]
fn absent_binding_updating_source_missing_refreshable_output_plans() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    scenario.remove_source_output("identifier");
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" tags = { revision = \"after\" } }\n\
         mock.test.resource { name = \"dst\" comment = src.identifier }\n",
    )
    .unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("updating source refreshable output plan", &plan);
    assert!(
        output_text(&plan).contains("src.identifier"),
        "{}",
        output_text(&plan)
    );
}

#[test]
fn absent_binding_new_source_saved_apply_reports_not_returned() {
    let scenario = Scenario::new();
    scenario.write_reference(false);
    scenario.init();
    assert_success(
        "new source saved plan",
        &scenario.run(&["plan", ".", "--out", "saved-plan.json"]),
    );

    assert_absent_attribute_error(
        &scenario.run(&["apply", "saved-plan.json", "--auto-approve"]),
        false,
    );
}

#[test]
fn absent_binding_removed_attribute_interpolation_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(true);
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" }\n\
         mock.test.resource { name = \"dst\" comment = \"${src.comment}\" }\n",
    )
    .unwrap();

    assert_absent_attribute_error(&scenario.run(&["plan", "."]), true);
}

fn assert_fallback(comment: bool) {
    let scenario = Scenario::new();
    scenario.apply_source(comment);
    scenario.write_reference(true);

    let plan = scenario.run(&["plan", "."]);
    assert_success("coalesce plan", &plan);
    assert!(output_text(&plan).contains("fallback"));
    assert_success("coalesce apply", &scenario.apply());
    let state = scenario.state();
    let destination = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["current"]["attributes"]["name"] == "dst")
        .expect("destination state");
    assert_eq!(destination["current"]["attributes"]["comment"], "fallback");
}

#[test]
fn absent_binding_removed_attribute_coalesce_uses_fallback() {
    assert_fallback(true);
}

#[test]
fn absent_binding_applied_source_coalesce_uses_fallback() {
    assert_fallback(false);
}

#[test]
fn absent_binding_does_not_block_destroy_or_state_refresh() {
    for comment in [true, false] {
        let scenario = Scenario::new();
        scenario.apply_source(comment);
        scenario.write_reference(false);

        assert_success("state refresh", &scenario.run(&["state", "refresh", "."]));
        assert_success(
            "destroy",
            &scenario.run(&["destroy", ".", "--auto-approve"]),
        );
        assert!(scenario.state()["resources"].as_array().unwrap().is_empty());
    }
}

#[test]
fn absent_binding_wait_observation_names_waited_resource_at_apply() {
    for saved in [false, true] {
        let scenario = Scenario::new();
        fs::write(
            scenario.project.join("main.crn"),
            "let src = mock.test.resource { name = \"src\" }\n\
             let ready = wait src { until = src.name == \"src\" }\n\
             mock.test.resource { name = \"dst\" comment = ready.comment }\n",
        )
        .unwrap();
        scenario.init();
        let apply = if saved {
            assert_success(
                "new source and wait saved plan",
                &scenario.run(&["plan", ".", "--out", "saved-plan.json"]),
            );
            scenario.run(&["apply", "saved-plan.json", "--auto-approve"])
        } else {
            assert_success("new source and wait plan", &scenario.run(&["plan", "."]));
            scenario.apply()
        };

        assert_absent_attribute_reference_error(&apply, false, "ready.comment");
        let text = output_text(&apply);
        assert!(
            text.contains("attribute that `src` does not have"),
            "{text}"
        );
        assert!(!text.contains("Set `comment` on `ready`"), "{text}");
        assert!(!text.contains("add a `wait`"), "{text}");
    }
}

#[test]
fn absent_binding_wait_alias_preserves_managed_source() {
    for initial_comment in [Some(true), Some(false), None] {
        let scenario = Scenario::new();
        if let Some(comment) = initial_comment {
            scenario.apply_source(comment);
        }
        fs::write(
            scenario.project.join("main.crn"),
            "let src = mock.test.resource { name = \"src\" }\n\
             let ready = wait src { until = src.name == \"src\" }\n\
             mock.test.resource { name = \"dst\" comment = ready.comment }\n",
        )
        .unwrap();
        if initial_comment.is_none() {
            scenario.init();
            assert_success("new source with wait plan", &scenario.run(&["plan", "."]));
        } else {
            assert_absent_attribute_reference_error(
                &scenario.run(&["plan", "."]),
                initial_comment == Some(true),
                "ready.comment",
            );
        }
        assert_absent_attribute_reference_error(
            &scenario.apply(),
            initial_comment == Some(true),
            "ready.comment",
        );
    }
}

#[test]
fn absent_binding_observed_export_coalesce_survives_apply_and_refresh() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    fs::write(
        scenario.project.join("exports.crn"),
        "exports { c = src.comment ?? \"fb\" }\n",
    )
    .unwrap();
    assert_success("export fallback plan", &scenario.run(&["plan", "."]));
    assert_success("export fallback apply", &scenario.apply());
    assert_eq!(
        scenario.state()["exports"],
        serde_json::json!({ "c": "fb" })
    );
    assert_success(
        "export fallback state refresh",
        &scenario.run(&["state", "refresh", "."]),
    );
    assert_eq!(
        scenario.state()["exports"],
        serde_json::json!({ "c": "fb" })
    );
}

#[test]
fn absent_binding_data_source_input_coalesce_uses_observed_absence() {
    let scenario = Scenario::new();
    scenario.apply_source(false);
    fs::write(
        scenario.project.join("main.crn"),
        "let src = mock.test.resource { name = \"src\" }\n\
         let q = read mock.iam.Roles { name_regex = src.comment ?? \"x\" }\n\
         mock.test.resource { name = \"dst\" comment = q.names[0] }\n",
    )
    .unwrap();
    let path = scenario.project.join("mock-state.json");
    let mut provider: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    provider["data_sources"]["iam.Roles.q"] = serde_json::json!({
        "names_from_name_regex": true,
        "names": ["unresolved-input"],
    });
    fs::write(path, serde_json::to_vec_pretty(&provider).unwrap()).unwrap();

    let plan = scenario.run(&["plan", "."]);
    assert_success("observed data-source input fallback plan", &plan);
    let text = output_text(&plan);
    assert!(
        text.contains("comment: 'x'"),
        "fallback input was not read during plan:\n{text}"
    );
}

#[test]
fn absent_binding_data_source_missing_output_stays_deferred() {
    for deferred_read in [false, true] {
        let scenario = Scenario::new();
        let input = if deferred_read {
            "producer.identifier"
        } else {
            "\"none\""
        };
        fs::write(
            scenario.project.join("main.crn"),
            format!(
                "let producer = mock.test.resource {{ name = \"producer\" }}\n\
                 let src = read mock.test.PlanOutputs {{ name_regex = {input} }}\n\
                 mock.test.resource {{ name = \"dst\" comment = src.public_result }}\n"
            ),
        )
        .unwrap();
        scenario.init();
        assert_success("data-source plan", &scenario.run(&["plan", "."]));
        let apply = scenario.apply();
        let text = output_text(&apply);
        assert_eq!(apply.status.code(), Some(1), "{text}");
        assert!(text.contains("src.public_result"), "{text}");
        assert!(text.contains("has not been published yet"), "{text}");
        assert!(!text.contains("refers to an attribute"), "{text}");
    }
}
