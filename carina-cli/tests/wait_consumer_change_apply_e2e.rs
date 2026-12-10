//! Regressions for applying consumer changes through wait bindings (carina#4706).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

const INITIAL_CONFIG: &str = r#"let r = mock.test.resource {
  name = "a"
  comment = "ready"
}

let ready = wait r {
  until = r.comment == "ready"
}

let e = mock.test.resource {
  name = "e"
  comment = ready.identifier
}
"#;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
}

impl Scenario {
    fn applied(main: &str) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let project = temp.path().to_path_buf();
        let scenario = Self {
            mock_state: project.join("mock-state.json"),
            project,
            _temp: temp,
        };
        fs::write(scenario.project.join("providers.crn"), "provider mock {}\n")
            .expect("write providers.crn");
        fs::write(
            scenario.project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("write backend.crn");
        scenario.write_main(main);
        assert_success("carina init", &scenario.carina(&["init", "."]));
        assert_success("first carina apply", &scenario.apply());
        scenario
    }

    fn write_main(&self, main: &str) {
        fs::write(self.project.join("main.crn"), main).expect("write main.crn");
    }

    fn carina(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .args(args)
            .output()
            .expect("run carina")
    }

    fn apply(&self) -> Output {
        self.carina(&["apply", "--auto-approve", "."])
    }

    fn assert_no_changes(&self) {
        let plan = self.carina(&["plan", "."]);
        assert_success("carina plan after second apply", &plan);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        assert!(
            stdout.contains("No changes. Infrastructure is up-to-date."),
            "the second apply must converge; stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&plan.stderr),
        );
    }
}

fn replaced_consumer(main: &str) -> String {
    main.replace(
        "  name = \"e\"",
        "  name = \"e\"\n  replacement_key = \"x\"",
    )
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn assert_ready_wait(plan: &Output) {
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(
        stdout.lines().any(|line| line.contains("> ready (until ")),
        "the plan must retain the ready wait node; stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&plan.stderr),
    );
}

#[test]
fn wait_consumer_replacement_live_apply() {
    let scenario = Scenario::applied(INITIAL_CONFIG);
    scenario.write_main(&replaced_consumer(INITIAL_CONFIG));

    let apply = scenario.apply();
    assert_success("second carina apply with replaced consumer", &apply);
    scenario.assert_no_changes();
}

#[test]
fn wait_consumer_replacement_saved_plan_apply() {
    let scenario = Scenario::applied(INITIAL_CONFIG);
    scenario.write_main(&replaced_consumer(INITIAL_CONFIG));

    let plan = scenario.carina(&["plan", "--out", "change.plan", "."]);
    assert_success("carina plan --out with replaced consumer", &plan);
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(scenario.project.join("change.plan")).unwrap())
            .unwrap();
    let satisfied = saved["plan"]["satisfied_waits"].as_array().unwrap();
    assert_eq!(satisfied.len(), 1, "{saved}");
    assert_eq!(satisfied[0]["scheduler_id"]["identity"], "ready");
    let apply = scenario.carina(&["apply", "change.plan", "--auto-approve"]);
    assert_success("second carina apply from saved plan", &apply);
    scenario.assert_no_changes();
}

#[test]
fn wait_consumer_in_place_update() {
    let scenario = Scenario::applied(INITIAL_CONFIG);
    scenario.write_main(
        &INITIAL_CONFIG.replace("  name = \"e\"", "  name = \"e\"\n  tags = { a = \"b\" }"),
    );

    let apply = scenario.apply();
    assert_success("second carina apply with updated consumer", &apply);
    scenario.assert_no_changes();
}

#[test]
fn wait_consumer_cascaded_update_from_direct_dependency_replacement() {
    let initial = format!(
        "let x = mock.test.resource {{\n  name_prefix = \"x-\"\n}}\n\n{}",
        INITIAL_CONFIG.replace(
            "  comment = ready.identifier",
            "  comment = ready.identifier\n  tags = { up = x.identifier }",
        ),
    );
    let scenario = Scenario::applied(&initial);
    scenario.write_main(&initial.replace(
        "  name_prefix = \"x-\"",
        "  name_prefix = \"x-\"\n  replacement_key = \"x\"",
    ));

    let plan = scenario.carina(&["plan", "."]);
    assert_success("carina plan with replaced direct dependency", &plan);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(
        stdout.lines().any(|line| {
            line.contains("+/- mock.test.resource x") && line.contains("create before destroy")
        }),
        "the direct dependency must be replaced with create before destroy; stdout:\n{stdout}",
    );
    assert!(
        stdout.contains("~ mock.test.resource e"),
        "the replacement must cascade an update to the consumer; stdout:\n{stdout}",
    );

    let apply = scenario.apply();
    assert_success("second carina apply with cascaded consumer update", &apply);
    let stdout = String::from_utf8_lossy(&apply.stdout);
    assert!(
        stdout.contains("✓ Update mock.test.resource e"),
        "the cascaded consumer update must complete; stdout:\n{stdout}",
    );
    scenario.assert_no_changes();
}

#[test]
fn satisfied_wait_is_omitted_when_depends_on_target_is_replaced() {
    let initial = format!(
        "let v = mock.test.resource {{\n  name = \"v\"\n}}\n\n{}",
        INITIAL_CONFIG.replace(
            "  until = r.comment == \"ready\"",
            "  until = r.comment == \"ready\"\n  depends_on = [v]",
        ),
    );
    let scenario = Scenario::applied(&initial);
    scenario.write_main(
        &initial
            .replace(
                "  name = \"v\"",
                "  name = \"v\"\n  replacement_key = \"x\"",
            )
            .replace("  name = \"e\"", "  name = \"e\"\n  tags = { a = \"b\" }"),
    );

    let plan = scenario.carina(&["plan", "."]);
    assert_success("carina plan with replaced wait depends_on target", &plan);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    // carina#4708 tracks whether changing depends_on should rerun a satisfied wait.
    assert!(
        !stdout.contains("> ready"),
        "the satisfied wait with an unchanged target must be omitted; stdout:\n{stdout}",
    );

    let apply = scenario.apply();
    assert_success(
        "second carina apply with replaced wait depends_on target",
        &apply,
    );
    let stdout = String::from_utf8_lossy(&apply.stdout);
    assert!(
        stdout.contains("✓ Update mock.test.resource e"),
        "the consumer update must complete; stdout:\n{stdout}",
    );
    assert!(
        !stdout.contains("✓ Wait ready"),
        "the omitted wait must not execute; stdout:\n{stdout}",
    );
    scenario.assert_no_changes();
}

#[test]
fn wait_consumer_replacement_with_wait_depends_on() {
    let initial = format!(
        "let v = mock.test.resource {{ name = \"v\" }}\n\n{}",
        INITIAL_CONFIG.replace(
            "let ready = wait r {",
            "let ready = wait r {\n  depends_on = [v]",
        ),
    );
    let scenario = Scenario::applied(&initial);
    scenario.write_main(&replaced_consumer(&initial));

    let apply = scenario.apply();
    assert_success("second carina apply with wait depends_on", &apply);
    scenario.assert_no_changes();
}

#[test]
fn wait_target_and_consumer_replacement_preserves_wait_and_order() {
    let scenario = Scenario::applied(INITIAL_CONFIG);
    scenario.write_main(&replaced_consumer(INITIAL_CONFIG).replace(
        "  name = \"a\"",
        "  name = \"a\"\n  replacement_key = \"x\"",
    ));

    let plan = scenario.carina(&["plan", "."]);
    assert_success("carina plan with replaced target and consumer", &plan);
    assert_ready_wait(&plan);

    let apply = scenario.apply();
    assert_success(
        "second carina apply with replaced target and consumer",
        &apply,
    );
    let stdout = String::from_utf8_lossy(&apply.stdout);
    let target_create = stdout
        .find("✓ Create mock.test.resource r")
        .unwrap_or_else(|| panic!("target create must complete; stdout:\n{stdout}"));
    let wait_complete = stdout
        .find("✓ Wait ready")
        .unwrap_or_else(|| panic!("ready wait must complete; stdout:\n{stdout}"));
    let consumer_create = stdout
        .find("✓ Create mock.test.resource e")
        .unwrap_or_else(|| panic!("consumer create must complete; stdout:\n{stdout}"));
    assert!(
        target_create < wait_complete && wait_complete < consumer_create,
        "target create, ready wait, and consumer create must complete in order; stdout:\n{stdout}"
    );
    scenario.assert_no_changes();
}

#[test]
fn wait_consumer_replacement_retains_unsatisfied_wait_in_plan() {
    let scenario = Scenario::applied(INITIAL_CONFIG);
    scenario.write_main(&replaced_consumer(INITIAL_CONFIG).replace(
        "until = r.comment == \"ready\"",
        "until = r.comment == \"nope\"",
    ));

    let plan = scenario.carina(&["plan", "."]);
    assert_success(
        "carina plan with unsatisfied wait and replaced consumer",
        &plan,
    );
    assert_ready_wait(&plan);
}
