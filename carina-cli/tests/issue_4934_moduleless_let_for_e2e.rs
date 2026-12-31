//! Anonymous module argument edits must remap deferred loops and retained read inputs.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

const STAY: &str = "let stay = mock.test.resource { name = 's' comment = c }\n";

struct Scenario {
    project: TempDir,
    mock_state: PathBuf,
    operation_log: PathBuf,
}

impl Scenario {
    fn new(files: &[(&str, &str)]) -> Self {
        let project = tempfile::tempdir().expect("create temporary project");
        let scenario = Self {
            mock_state: project.path().join("mock-provider-state.json"),
            operation_log: project.path().join("mock-operations.log"),
            project,
        };
        for (path, contents) in [
            ("providers.crn", "provider mock {}\n"),
            (
                "backend.crn",
                "backend local { path = 'carina.state.json' }\n",
            ),
        ]
        .into_iter()
        .chain(files.iter().copied())
        {
            scenario.write(path, contents);
        }
        scenario.carina(&["init", "."]);
        scenario
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.project.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).expect("create fixture directory");
        fs::write(path, contents).expect("write project file");
    }

    fn carina(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.project.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env("CARINA_MOCK_GENERATED_STRINGS", r#"["g1"]"#)
            .args(args)
            .output()
            .expect("run carina");
        assert!(
            output.status.success(),
            "carina {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout).expect("UTF-8 CLI output")
    }

    fn apply(&self) {
        self.carina(&["apply", ".", "--auto-approve", "--lock=false"]);
    }

    fn edit_c(&self, from: &str, to: &str) {
        let path = self.project.path().join("main.crn");
        let source = fs::read_to_string(&path).expect("read main configuration");
        let before = format!("c = '{from}'");
        assert!(source.contains(&before), "missing fixture edit: {before}");
        fs::write(path, source.replace(&before, &format!("c = '{to}'")))
            .expect("edit module argument");
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.project.path().join("carina.state.json")).expect("read Carina state"),
        )
        .expect("parse Carina state")
    }

    fn identities(&self) -> BTreeSet<String> {
        let state = self.state();
        let resources = state["resources"].as_array().expect("state resources");
        let identities: BTreeSet<_> = resources
            .iter()
            .map(|row| row["identity"].as_str().expect("state identity").to_owned())
            .collect();
        assert_eq!(
            resources.len(),
            identities.len(),
            "duplicate identities: {state:#}"
        );
        identities
    }
}

#[derive(Clone, Copy, Debug)]
enum LoopCase {
    List,
    Nested,
    SiblingReference,
    Map,
}

fn loop_scenario(case: LoopCase) -> Scenario {
    let (argument_type, values, binding) = if matches!(case, LoopCase::Map) {
        ("map(String)", "{ a = 'g1', b = 'g2' }", "_, x")
    } else {
        ("list(String)", "['g1', 'g2']", "x")
    };
    let arguments = format!("arguments {{\n  c: String\n  l: {argument_type}\n}}\n");
    let comment = if matches!(case, LoopCase::SiblingReference) {
        "stay.identifier"
    } else {
        "c"
    };
    let body = format!(
        "for {binding} in l {{\n  mock.test.resource {{\n    name = x\n    comment = {comment}\n  }}\n}}\n"
    );
    let main = format!("let m = use {{ source = './m' }}\nm {{\n  c = 'x'\n  l = {values}\n}}\n");
    let module = if matches!(case, LoopCase::Nested) {
        format!(
            "{arguments}let inner = use {{ source = './inner' }}\nlet i = inner {{ c = c l = l }}\n{STAY}"
        )
    } else {
        format!("{arguments}{body}{STAY}")
    };
    let inner = format!("{arguments}{body}");
    let mut files = vec![("main.crn", main.as_str()), ("m/main.crn", module.as_str())];
    if matches!(case, LoopCase::Nested) {
        files.push(("m/inner/main.crn", inner.as_str()));
    }
    Scenario::new(&files)
}

fn assert_no_moves(plan: &str) {
    assert!(!plan.contains("to move"), "{plan}");
    assert!(!plan.contains("moved from"), "{plan}");
}

#[test]
fn anonymous_module_argument_edit_preserves_loop_state_identities() {
    for case in [
        LoopCase::List,
        LoopCase::Nested,
        LoopCase::SiblingReference,
        LoopCase::Map,
    ] {
        let scenario = loop_scenario(case);
        scenario.apply();
        let original = scenario.identities();
        assert_eq!(original.len(), 3, "{case:?}: {original:?}");
        let instance = original
            .iter()
            .find_map(|identity| identity.strip_suffix(".stay"))
            .expect("recorded module instance");

        scenario.edit_c("x", "y");
        let plan = scenario.carina(&["plan", "."]);
        assert_no_moves(&plan);
        assert!(
            plan.contains(&format!("module \"{instance}\"")),
            "{case:?}: missing module {instance}:\n{plan}"
        );
        for expected in ["0 to add", "0 to destroy"] {
            assert!(
                plan.contains(expected),
                "{case:?}: missing {expected}:\n{plan}"
            );
        }
        scenario.apply();
        assert_eq!(scenario.identities(), original, "{case:?}");

        let plan = scenario.carina(&["plan", "."]);
        assert!(plan.contains("No changes."), "{case:?}: {plan}");
    }
}

#[test]
fn anonymous_module_argument_edit_preserves_identities_of_loops_expanded_at_apply() {
    let arguments = "arguments {\n  c: String\n  l: list(String)\n}\n";
    let module = format!(
        "{arguments}{STAY}let early = mock.test.deferred_source {{ name = 'early' }}\nfor x in early.generated_strings {{\n  mock.test.resource {{ name = 'child' comment = c }}\n}}\n"
    );
    for saved_plan in [false, true] {
        let scenario = Scenario::new(&[
            (
                "main.crn",
                "let m = use { source = './m' }\nm { c = 'x' l = ['g1'] }\n",
            ),
            ("m/main.crn", &module),
        ]);
        scenario.apply();
        let original = scenario.identities();
        let instance = original
            .iter()
            .find_map(|identity| identity.strip_suffix(".stay"))
            .expect("recorded module instance");

        // A new producer keeps the loop iterable unknown until apply.
        scenario.write("m/main.crn", &module.replace("early", "late"));
        scenario.edit_c("x", "y");
        if saved_plan {
            scenario.carina(&["plan", ".", "--out", "plan.json"]);
            scenario.carina(&["apply", "plan.json", "--auto-approve"]);
        } else {
            scenario.apply();
        }

        let identities = scenario.identities();
        assert_eq!(
            identities.len(),
            3,
            "saved_plan={saved_plan}: {identities:?}"
        );
        let prefix = format!("{instance}.");
        assert!(
            identities
                .iter()
                .all(|identity| identity.starts_with(&prefix)),
            "saved_plan={saved_plan}: expected prefix {prefix}: {identities:?}"
        );
        let plan = scenario.carina(&["plan", "."]);
        assert!(
            plan.contains("No changes."),
            "saved_plan={saved_plan}: {plan}"
        );
    }
}

#[test]
fn anonymous_module_argument_edit_destroy_deletes_each_resource_once() {
    for apply_edit in [false, true] {
        let scenario = loop_scenario(LoopCase::List);
        scenario.apply();
        scenario.edit_c("x", "y");
        if apply_edit {
            scenario.apply();
        }
        fs::write(&scenario.operation_log, "").expect("clear mock operation log");

        scenario.carina(&["destroy", ".", "--auto-approve"]);

        let operations = fs::read_to_string(&scenario.operation_log).expect("read operations");
        let deletes: Vec<_> = operations
            .lines()
            .filter(|line| line.starts_with("delete "))
            .collect();
        assert_eq!(deletes.len(), 3, "apply_edit={apply_edit}:\n{operations}");
        assert_eq!(
            deletes.iter().collect::<BTreeSet<_>>().len(),
            3,
            "{operations}"
        );
        assert!(scenario.state()["resources"].as_array().unwrap().is_empty());
    }
}

#[test]
fn anonymous_module_argument_edit_keeps_read_inputs_resolved() {
    let arguments = "arguments {\n  c: String\n  l: list(String)\n}\n";
    let scenario = Scenario::new(&[
        (
            "main.crn",
            "let m = use { source = './m' }\nm { c = 'x' l = ['g1', 'g2'] }\n",
        ),
        ("m/main.crn", &format!("{arguments}{STAY}")),
    ]);

    // Discover both authored prefixes before state can reconcile either one.
    let mut prefixes = BTreeSet::new();
    for (from, to) in [("x", "y"), ("y", "x")] {
        let plan: Value = serde_json::from_str(&scenario.carina(&["plan", ".", "--json"]))
            .expect("parse discovery plan");
        let identity = plan["plan"]["effects"]
            .as_array()
            .expect("discovery effects")
            .iter()
            .find_map(|effect| effect["Create"]["id"]["identity"].as_str())
            .expect("ordinary sibling creation");
        prefixes.insert(
            identity
                .strip_suffix(".stay")
                .expect("module prefix")
                .to_owned(),
        );
        scenario.edit_c(from, to);
    }
    assert_eq!(
        prefixes.len(),
        2,
        "argument edit must change the authored prefix"
    );
    let data_sources: serde_json::Map<String, Value> = prefixes
        .iter()
        .map(|prefix| {
            (
                format!("iam.Roles.{prefix}.q"),
                json!({"names_from_name_regex": true}),
            )
        })
        .collect();
    fs::write(
        &scenario.mock_state,
        serde_json::to_vec_pretty(
            &json!({"version": 3, "states": {}, "data_sources": data_sources}),
        )
        .expect("serialize mock seed"),
    )
    .expect("write mock seed");
    scenario.write(
        "m/main.crn",
        &format!(
            "{arguments}{STAY}let q = read mock.iam.Roles {{ name_regex = stay.name }}\nlet out = mock.test.resource {{ name = 'out' comment = q.names[0] }}\n"
        ),
    );
    scenario.apply();
    scenario.edit_c("x", "y");

    let plan = scenario.carina(&["plan", "."]);
    assert_no_moves(&plan);
    assert!(
        plan.contains("Plan: 0 to add, 1 to change, 0 to destroy."),
        "{plan}"
    );
    assert!(!plan.contains("to read"), "{plan}");
}
