//! Unfixed prefix names use the existing apply-time unknown path (#4677 phase 3).
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use carina_cli::commands::plan::PlanFile;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

fn copy_fixture(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_fixture(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

impl Scenario {
    fn new(case: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_owned();
        copy_fixture(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/issue_4677_pending_prefix")
                .join(case),
            &project,
        );
        let s = Self {
            _temp: temp,
            project,
        };
        success(&s.run(&["init", "."]));
        s
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-provider-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn read(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.project.join(file)).unwrap()).unwrap()
    }
    fn attrs(&self, identity: &str) -> Value {
        self.read("carina.state.json")["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["identity"] == identity)
            .unwrap()["current"]["attributes"]
            .clone()
    }
    fn seed(&self) {
        success(&self.run(&["apply", "--auto-approve", "."]));
        fs::copy(
            self.project.join("main.crn.v2"),
            self.project.join("main.crn"),
        )
        .unwrap();
        self.clear_operations();
    }
    // A stable value-keyed loop can only be introduced once its key is fixed.
    fn seed_value_key_loop(&self) {
        let main = fs::read_to_string(self.project.join("main.crn")).unwrap();
        fs::write(
            self.project.join("main.crn"),
            main.split("let cs").next().unwrap(),
        )
        .unwrap();
        success(&self.run(&["apply", "--auto-approve", "."]));
        fs::write(self.project.join("main.crn"), main).unwrap();
        success(&self.run(&["apply", "--auto-approve", "."]));
        fs::copy(
            self.project.join("main.crn.v2"),
            self.project.join("main.crn"),
        )
        .unwrap();
        self.clear_operations();
    }
    fn clear_operations(&self) {
        fs::write(self.project.join("operations.log"), "").unwrap();
    }
    fn operations(&self) -> String {
        fs::read_to_string(self.project.join("operations.log")).unwrap_or_default()
    }
    fn apply(&self, saved: bool) -> Output {
        self.run(&[
            "apply",
            "--auto-approve",
            if saved { "change.plan.json" } else { "." },
        ])
    }
    fn save(&self) -> (Output, Value) {
        let out = self.run(&["plan", "--out", "change.plan.json", "."]);
        success(&out);
        (out, self.read("change.plan.json"))
    }
    fn assert_clean(&self, reads: bool) {
        let out = self.run(&["plan", "--json", "."]);
        success(&out);
        let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
        let effects = plan["plan"]["effects"].as_array().unwrap();
        if reads {
            assert!(!effects.is_empty(), "{plan:#}");
            assert!(effects.iter().all(|e| e.get("Read").is_some()), "{plan:#}");
        } else {
            assert!(effects.is_empty(), "{plan:#}");
            let text = self.run(&["plan", "."]);
            success(&text);
            assert!(render(&text).contains("No changes."), "{}", render(&text));
        }
        let state = self.read("carina.state.json");
        assert_eq!(state["version"], 21);
        assert!(!state.to_string().contains("Unknown"), "{state:#}");
        for row in state["resources"].as_array().unwrap() {
            assert!(row.get("name_overrides").is_none(), "{row:#}");
        }
        let provider = self.read("mock-provider-state.json");
        assert!(!provider.to_string().contains("Unknown"), "{provider:#}");
    }
}

fn render(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}
fn success(out: &Output) {
    assert!(out.status.success(), "{}\n{}", out.status, render(out));
}
fn pending(prefix: &str) -> Value {
    json!({"Unknown":{"PendingPrefixName":{"prefix":prefix}}})
}
fn create<'a>(plan: &'a Value, identity: &str) -> &'a Value {
    &plan["plan"]["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| e.get("Create").filter(|r| r["id"]["identity"] == identity))
        .unwrap_or_else(|| panic!("missing create {identity}: {plan:#}"))["attributes"]
}
fn mutations(ops: &str) -> Vec<&str> {
    ops.lines()
        .filter(|s| {
            ["create ", "update ", "delete "]
                .iter()
                .any(|p| s.starts_with(p))
        })
        .collect()
}

#[derive(Default)]
struct Checks(Vec<String>);
impl Checks {
    fn check(&mut self, condition: bool, message: impl FnOnce() -> String) {
        if !condition {
            self.0.push(message());
        }
    }
    fn finish(self) {
        assert!(self.0.is_empty(), "{}", self.0.join("\n\n"));
    }
}

// Every row uses independent processes and independent state for live/saved apply.
fn successful_case(case: &str) {
    let mut checks = Checks::default();
    for saved in [false, true] {
        let s = Scenario::new(case);
        let replacement = s.project.join("main.crn.v2").exists();
        if replacement {
            s.seed();
        }
        let old = replacement.then(|| s.attrs("r"));
        let unchanged = case.starts_with("d2_");
        let delete_first = case.starts_with("d8_");
        let fixed = unchanged || delete_first;
        let prefix = if case.starts_with("d9_") || case == "d10_indexed_prefix_change" {
            "a2-"
        } else {
            "a-"
        };
        let (preview, plan) = s.save();
        let text = render(&preview);
        eprintln!("MEASURE {case} saved={saved} PLAN\n{text}");
        let json_out = s.run(&["plan", "--json", "."]);
        success(&json_out);
        let json_plan: Value = serde_json::from_slice(&json_out.stdout).unwrap();
        if unchanged {
            checks.check(text.contains("No changes."), || text.clone());
        } else {
            let name = &create(&plan, "r")["name"];
            let json_name = &create(&json_plan, "r")["name"];
            if fixed {
                checks.check(
                    name == &json!({"String":old.as_ref().unwrap()["name"]}),
                    || format!("{case} fixed name: {name}"),
                );
                checks.check(!text.contains("name: (known after apply)"), || text.clone());
            } else {
                checks.check(name == &pending(prefix) && json_name == &pending(prefix), || format!("{case} pending structural name required, saved={saved}: saved={name}, json={json_name}"));
                checks.check(
                    text.lines().any(|line| {
                        line.trim_start().starts_with("name:")
                            && line.contains("(known after apply)")
                    }),
                    || format!("{case} pending display:\n{text}"),
                );
            }
        }
        if [
            "d3_",
            "d4_",
            "d9_changed_prefix_updateable",
            "m1_",
            "p4_",
            "only_unique_",
        ]
        .iter()
        .any(|p| case.starts_with(p))
        {
            checks.check(
                text.lines().any(|l| {
                    l.contains("comment:")
                        && l.contains(if case.starts_with("p4_") {
                            "m.name"
                        } else {
                            "r.name"
                        })
                }),
                || format!("{case} consumer reference:\n{text}"),
            );
        }
        if case.contains("create_only_consumer") {
            checks.check(text.contains("\"d-${r.name}\""), || {
                format!("{case} interpolation:\n{text}")
            });
        }
        if case.starts_with("d6_") {
            checks.check(text.contains("name_regex: r.name"), || {
                format!("{case} deferred read input:\n{text}")
            });
        }
        if case == "only_unique_prefix_rotates_on_create_first" {
            checks.check(
                create(&plan, "r")["comment"] == json!({"String":old.as_ref().unwrap()["comment"]}),
                || format!("only unique attribute rotates: {plan:#}"),
            );
        }
        if case.starts_with("d3_") {
            assert_eq!(
                create(&plan, "d")["comment"],
                json!({
                    "ResourceRef": { "path": { "binding": "r", "attribute": "name" } }
                }),
                "consumer must retain its authored reference: {plan:#}"
            );
        }
        // Saving and decoding must retain exactly the same marker, without allocation.
        let decoded: PlanFile = serde_json::from_value(plan.clone()).unwrap();
        let encoded = serde_json::to_value(decoded).unwrap();
        checks.check(encoded["plan"] == plan["plan"], || {
            format!("saved decode changed effect intent: {encoded:#}")
        });
        s.clear_operations();
        let apply = s.apply(saved);
        success(&apply);
        let applied = render(&apply);
        eprintln!("MEASURE {case} saved={saved} APPLY\n{applied}");
        if !fixed {
            checks.check(
                applied.lines().any(|line| {
                    line.trim_start().starts_with("name:") && line.contains("(known after apply)")
                }),
                || format!("{case} apply preview must be pending:\n{applied}"),
            );
        }
        let name = s.attrs("r")["name"].as_str().unwrap().to_owned();
        assert!(
            name.starts_with(prefix) && name.len() == prefix.len() + 8,
            "{name}"
        );
        let provider = s.read("mock-provider-state.json");
        let identifier = s.read("carina.state.json")["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["identity"] == "r")
            .unwrap()["current"]["identifier"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            provider["states"][identifier]["name"], name,
            "provider and state disagree"
        );
        if let Some(old) = &old {
            if fixed {
                assert_eq!(json!(name), old["name"]);
            } else {
                checks.check(json!(name) != old["name"], || {
                    format!("{case} reused old unique name: {old:#}")
                });
            }
        }
        let ops = s.operations();
        let lines: Vec<_> = ops.lines().collect();
        if replacement && !unchanged {
            let c = lines
                .iter()
                .position(|s| *s == "create test.resource.r")
                .unwrap();
            let d = lines
                .iter()
                .position(|s| *s == "delete test.resource.r")
                .unwrap();
            assert_eq!(c < d, !delete_first, "{case}\n{ops}");
            assert_eq!(
                lines
                    .iter()
                    .filter(|s| **s == "create test.resource.r")
                    .count(),
                1,
                "{ops}"
            );
        }
        if case.starts_with("d7_") {
            assert_eq!(s.attrs("d")["comment"], s.attrs("r")["identifier"]);
        } else if case.contains("create_only_consumer") {
            assert_eq!(
                s.attrs("d")["name"],
                format!("d-{name}"),
                "{case}: consumer must receive fresh name"
            );
            assert!(
                lines.contains(&"create test.resource.d")
                    && lines.contains(&"delete test.resource.d"),
                "{ops}"
            );
        } else if case.starts_with("d10_") {
            let row = s.read("carina.state.json")["resources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["identity"] != "r")
                .unwrap()
                .clone();
            assert_eq!(row["current"]["attributes"]["name"], format!("c-{name}"));
            assert_eq!(row["current"]["attributes"]["comment"], name);
            checks.check(text.contains("cs[0]"), || {
                format!("indexed address missing:\n{text}")
            });
        } else if !matches!(
            case,
            "d1_first_create_pending"
                | "d2_existing_prefix_unchanged"
                | "d8_delete_first_keeps_prefix_name"
        ) {
            assert_eq!(
                s.attrs("d")["comment"],
                name,
                "{case}: consumer/read must receive fresh name"
            );
        }
        if case.starts_with("d6_") {
            let c = lines
                .iter()
                .position(|s| *s == "create test.resource.r")
                .unwrap();
            let read = lines
                .iter()
                .rposition(|s| *s == "read iam.Roles.q")
                .unwrap();
            let consumer = lines
                .iter()
                .position(|s| {
                    *s == if replacement {
                        "update test.resource.d"
                    } else {
                        "create test.resource.d"
                    }
                })
                .unwrap();
            assert!(c < read && read < consumer, "{ops}");
        }
        if case == "only_unique_prefix_rotates_on_create_first" {
            assert_eq!(s.attrs("r")["comment"], old.as_ref().unwrap()["comment"]);
        }
        eprintln!(
            "MEASURE {case} saved={saved} RESULT producer={}\n{ops}",
            s.attrs("r")
        );
        s.assert_clean(case.starts_with("d6_"));
    }
    checks.finish();
}

macro_rules! success_cases {
    ($($case:ident),+ $(,)?) => { $(#[test] fn $case() { successful_case(stringify!($case)); })+ };
}
success_cases!(
    d1_first_create_pending,
    d2_existing_prefix_unchanged,
    d3_first_create_name_consumer,
    d4_create_first_updateable_consumer,
    d5_create_first_create_only_consumer,
    d6_name_input_read_first_create,
    d6_name_input_read_replacement,
    d7_identifier_consumer_fresh_unique_name,
    d8_delete_first_keeps_prefix_name,
    d9_changed_prefix_updateable_consumer,
    d9_changed_prefix_create_only_consumer,
    d10_indexed_first_create,
    d10_indexed_prefix_change,
    d10_indexed_late_promotion,
    m1_plain_name_to_prefix,
    p4_prefix_module_consumer,
    only_unique_prefix_rotates_on_create_first,
);

fn reject_value_key(case: &str, seed: bool) {
    let s = Scenario::new(case);
    if seed {
        s.seed_value_key_loop();
    }
    let state = fs::read(s.project.join("carina.state.json")).ok();
    for args in [
        vec!["plan", "."],
        vec!["plan", "--json", "."],
        vec!["plan", "--out", "rejected.plan.json", "."],
        vec!["apply", "--auto-approve", "."],
    ] {
        s.clear_operations();
        let out = s.run(&args);
        let text = render(&out);
        eprintln!("MEASURE {case} {args:?}\n{text}");
        assert!(!out.status.success(), "{text}");
        assert!(
            text.contains("Element 1 is not known before apply. Use `for (i, x) in ...`."),
            "{text}"
        );
        assert!(!s.project.join("rejected.plan.json").exists());
        assert!(mutations(&s.operations()).is_empty());
        assert_eq!(fs::read(s.project.join("carina.state.json")).ok(), state);
    }
}
#[test]
fn d10_value_key_first_create() {
    reject_value_key("d10_value_key_first_create", false);
}
#[test]
fn d10_value_key_prefix_change() {
    reject_value_key("d10_value_key_prefix_change", true);
}
#[test]
fn d10_value_key_existing_stable() {
    for saved in [false, true] {
        let s = Scenario::new("d10_value_key_existing_stable");
        s.seed_value_key_loop();
        let (out, plan) = s.save();
        assert!(render(&out).contains("No changes."), "{}", render(&out));
        assert_eq!(plan["plan"]["effects"], json!([]));
        success(&s.apply(saved));
        s.assert_clean(false);
    }
}
#[test]
fn d10_value_key_late_promotion_known_limitation() {
    // Q3(ii): the existing plan-time key survives late create-first promotion.
    // Do not add a promotion/evaluation feedback loop to change this address.
    for saved in [false, true] {
        let s = Scenario::new("d10_value_key_late_promotion_known_limitation");
        s.seed_value_key_loop();
        let old = s.attrs("r")["name"].as_str().unwrap().to_owned();
        let (preview, plan) = s.save();
        eprintln!(
            "MEASURE d10_value_key_late_promotion_known_limitation saved={saved} PLAN\n{}",
            render(&preview)
        );
        let raw = plan["plan"].to_string();
        assert!(
            raw.contains(&old),
            "late promotion must retain the pre-promotion value key: {plan:#}"
        );
        let applied = s.apply(saved);
        success(&applied);
        eprintln!(
            "MEASURE d10_value_key_late_promotion_known_limitation saved={saved} APPLY\n{}",
            render(&applied)
        );
        assert_ne!(s.attrs("r")["name"], old, "producer still rotates");
        let next = s.run(&["plan", "--json", "."]);
        success(&next);
        let next: Value = serde_json::from_slice(&next.stdout).unwrap();
        assert!(
            !next["plan"]["effects"].as_array().unwrap().is_empty(),
            "known limitation: the next plan moves to the fresh value key"
        );
        let following = s.run(&["plan", "."]);
        success(&following);
        eprintln!(
            "MEASURE d10_value_key_late_promotion_known_limitation saved={saved} NEXT PLAN\n{}",
            render(&following)
        );
    }
}
#[test]
fn saved_apply_allocates_pending_name() {
    let s = Scenario::new("d1_first_create_pending");
    let (_, plan) = s.save();
    assert_eq!(create(&plan, "r")["name"], pending("a-"));
    assert!(!s.project.join("carina.state.json").exists());
    assert!(mutations(&s.operations()).is_empty());
    let decoded: PlanFile = serde_json::from_value(plan.clone()).unwrap();
    assert_eq!(
        create(&serde_json::to_value(decoded).unwrap(), "r")["name"],
        pending("a-")
    );
    let raw = fs::read(s.project.join("change.plan.json")).unwrap();
    success(&s.apply(true));
    assert_eq!(fs::read(s.project.join("change.plan.json")).unwrap(), raw);
    assert_eq!(mutations(&s.operations()), ["create test.resource.r"]);
    s.assert_clean(false);
}
#[test]
fn independent_plan_and_live_apply_remain_pending() {
    successful_case("d1_first_create_pending");
}
#[test]
fn pending_display_all_surfaces() {
    successful_case("d3_first_create_name_consumer");
}
#[test]
fn prefix_name_cross_process_resend_materializes_once_known_limitation() {
    // An ID-less in-flight create retains no public request attributes today.
    // A fresh process therefore prepares a new name; no durable record is added.
    for saved in [false, true] {
        let s = Scenario::new("prefix_name_cross_process_resend_known_limitation");
        s.save();
        let failed = s
            .command(&[
                "apply",
                "--auto-approve",
                if saved { "change.plan.json" } else { "." },
            ])
            .env("CARINA_MOCK_CREATE_MODE", "pending")
            .output()
            .unwrap();
        assert!(!failed.status.success(), "{}", render(&failed));
        let state = s.read("carina.state.json");
        let producer = state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == "r")
            .unwrap();
        assert_eq!(producer["current"]["kind"], "create_in_flight");
        assert!(producer["current"]["envelope"]["identifier"].is_null());
        assert!(
            !state.to_string().contains("PendingPrefixName"),
            "{state:#}"
        );
        assert!(producer["current"].get("attributes").is_none(), "{state:#}");
        s.clear_operations();
        let out = s
            .command(&["apply", "--auto-approve", "."])
            .env("CARINA_MOCK_RESUME_MODE", "resend")
            .output()
            .unwrap();
        success(&out);
        eprintln!(
            "MEASURE cross-process resend saved={saved}\n{}",
            render(&out)
        );
        assert!(
            render(&out).contains("name: (known after apply)"),
            "{}",
            render(&out)
        );
        let attrs = s.attrs("r");
        let name = attrs["name"].as_str().unwrap();
        assert!(name.starts_with("a-") && name.len() == 10, "{attrs:#}");
        assert_eq!(s.attrs("d")["comment"], name);
        let provider = s.read("mock-provider-state.json");
        assert!(
            provider["states"]
                .as_object()
                .unwrap()
                .values()
                .any(|attrs| attrs["name"] == name),
            "{provider:#}"
        );
        let ops = s.operations();
        // Built-in resume_create persists the resend without a create log row.
        // Exactly one producer object and one consumer exist after that apply.
        assert_eq!(
            provider["states"].as_object().unwrap().len(),
            2,
            "{provider:#}"
        );
        assert_eq!(
            provider["states"]
                .as_object()
                .unwrap()
                .values()
                .filter(|attrs| attrs["name"] == name)
                .count(),
            1,
            "{provider:#}"
        );
        assert_eq!(mutations(&ops), ["create test.resource.d"]);
        assert_eq!(
            render(&out)
                .matches("✓ Resume create mock.test.resource r")
                .count(),
            1
        );
        s.assert_clean(false);
    }
}

#[test]
fn non_unique_changed_prefix_remains_update() {
    for saved in [false, true] {
        let s = Scenario::new("non_unique_changed_prefix_remains_update");
        s.seed();
        let old = s.attrs("r");
        let (_, plan) = s.save();
        let effects = plan["plan"]["effects"].as_array().unwrap();
        assert_eq!(effects.len(), 1, "{plan:#}");
        let update = &effects[0]["Update"]["to"]["attributes"];
        assert_eq!(update["name"], json!({"String":old["name"]}));
        assert_eq!(update["comment"], pending("other2-"));
        s.clear_operations();
        success(&s.apply(saved));
        assert_eq!(s.attrs("r")["name"], old["name"]);
        let comment = s.attrs("r")["comment"].as_str().unwrap().to_owned();
        assert!(comment.starts_with("other2-") && comment.len() == "other2-".len() + 8);
        assert_eq!(mutations(&s.operations()), ["update test.resource.r"]);
        s.assert_clean(false);
    }
}

#[test]
fn fix1_cli_validate_and_plan_reject_invalid_pending_prefix() {
    let s = Scenario::new("d1_first_create_pending");
    fs::write(
        s.project.join("main.crn"),
        format!(
            "mock.test.pattern_modes {{ full_prefix = '{}' }}\n",
            "a".repeat(30)
        ),
    )
    .unwrap();
    let mut failures = Vec::new();
    for args in [vec!["validate", "."], vec!["plan", "."]] {
        let output = s.run(&args);
        if output.status.success() || !render(&output).contains("pattern") {
            failures.push(format!(
                "{args:?}: expected the name length error: {}",
                render(&output)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
