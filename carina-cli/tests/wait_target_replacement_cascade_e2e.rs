//! Replacement cascades must follow wait bindings to their managed targets (#4705).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const INITIAL_MAIN: &str = r#"let validation_record = mock.test.resource {
  name = "validation"
}

let cert = mock.test.resource {
  name_prefix     = "certa-"
  comment         = "ready"
  replacement_key = "k1"
}

let cert_issued = wait cert {
  until      = cert.comment == "ready"
  depends_on = [validation_record]
  timeout    = 75min
}
"#;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn applied(main: &str, reference: &str) -> Self {
        Self::applied_files(&[
            ("main.crn", main),
            (
                "dist.crn",
                &format!(
                    "let dist = mock.test.resource {{\n  name = \"dist\"\n  comment = {reference}.identifier\n}}\n"
                ),
            ),
        ])
    }

    fn applied_files(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
        };
        fs::write(scenario.project.join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(
            scenario.project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        for (name, contents) in files {
            let path = scenario.project.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        scenario.carina(&["init", "."]);
        scenario.carina(&["apply", "--auto-approve", "."]);
        scenario
    }

    fn replacing(reference: &str) -> Self {
        let scenario = Self::applied(INITIAL_MAIN, reference);
        let cert = scenario.attrs("cert");
        assert!(cert["identifier"].as_str().unwrap().starts_with("certa-"));
        assert_eq!(scenario.attrs("dist")["comment"], cert["identifier"]);

        fs::write(
            scenario.project.join("main.crn"),
            INITIAL_MAIN.replace("certa-", "certb-").replace("k1", "k2"),
        )
        .unwrap();
        fs::write(scenario.project.join("operations.log"), "").unwrap();
        scenario
    }

    fn carina(&self, args: &[&str]) -> Output {
        let output = self.carina_unchecked(args);
        assert!(
            output.status.success(),
            "carina {} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    fn carina_unchecked(&self, args: &[&str]) -> Output {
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
            .args(args)
            .output()
            .expect("run carina")
    }

    fn attrs(&self, identity: &str) -> Value {
        let state: Value =
            serde_json::from_slice(&fs::read(self.project.join("carina.state.json")).unwrap())
                .unwrap();
        state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == identity)
            .unwrap()["current"]["attributes"]
            .clone()
    }

    fn assert_plan_shape(&self, reference: &str) {
        let plan = self.carina(&["plan", "."]);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        assert!(
            stdout.lines().any(|line| {
                line.contains("+/- mock.test.resource cert")
                    && line.contains("create before destroy")
            }),
            "{stdout}"
        );
        assert!(
            stdout
                .lines()
                .any(|line| line.trim_end().ends_with("~ mock.test.resource dist")),
            "{stdout}"
        );
        let expected = format!(
            "comment: '{}' → {reference}.identifier",
            self.attrs("cert")["identifier"].as_str().unwrap()
        );
        assert!(
            stdout.lines().any(|line| {
                line.trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, '│' | '├' | '└' | '─')
                }) == expected
            }),
            "missing {expected:?}:\n{stdout}"
        );
        if reference == "cert_issued" {
            assert_display_child(&stdout, "> cert_issued (until", "~ mock.test.resource dist");
        }
    }

    fn assert_no_changes(&self) {
        let plan = self.carina(&["plan", "."]);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        assert!(
            stdout.contains("No changes. Infrastructure is up-to-date."),
            "{stdout}"
        );
    }

    fn assert_rotation_applied(&self, apply: &Output, old_identifier: &Value) {
        let operations = fs::read_to_string(self.project.join("operations.log")).unwrap();
        let mutations: Vec<_> = operations
            .lines()
            .filter(|line| !line.starts_with("read "))
            .collect();
        assert_eq!(
            mutations,
            [
                "create test.resource.cert",
                "update test.resource.dist",
                "delete test.resource.cert",
            ],
            "{operations}"
        );

        let stdout = String::from_utf8_lossy(&apply.stdout);
        let completed = |label| {
            stdout
                .lines()
                .position(|line| line.trim_start().starts_with(label))
                .unwrap_or_else(|| panic!("missing {label:?}:\n{stdout}"))
        };
        let create = completed("✓ Create mock.test.resource cert");
        let wait = completed("✓ Wait cert_issued");
        let update = completed("✓ Update mock.test.resource dist");
        assert!(create < wait && wait < update, "{stdout}");

        let cert = self.attrs("cert");
        assert_ne!(&cert["identifier"], old_identifier);
        assert!(cert["identifier"].as_str().unwrap().starts_with("certb-"));
        assert_eq!(self.attrs("dist")["comment"], cert["identifier"]);
        self.assert_no_changes();
    }
}

fn display_line(stdout: &str, label: &str) -> (usize, usize) {
    stdout
        .lines()
        .enumerate()
        .find_map(|(index, line)| {
            line.split_once(label)
                .map(|(prefix, _)| (index, prefix.chars().count()))
        })
        .unwrap_or_else(|| panic!("missing {label:?}:\n{stdout}"))
}

fn assert_display_child(stdout: &str, parent: &str, child: &str) {
    let (parent_line, parent_indent) = display_line(stdout, parent);
    let (child_line, child_indent) = display_line(stdout, child);
    assert!(
        parent_line < child_line && parent_indent < child_indent,
        "{child:?} must be drawn under {parent:?}:\n{stdout}"
    );
}

#[test]
fn wait_target_replacement_plain_plan_cascades_to_consumer() {
    Scenario::replacing("cert_issued").assert_plan_shape("cert_issued");
}

#[test]
fn wait_target_replacement_json_plan_cascades_to_consumer() {
    let scenario = Scenario::replacing("cert_issued");
    let output = scenario.carina(&["plan", "--json", "."]);
    let json: Value = serde_json::from_slice(&output.stdout).expect("parse plan JSON");
    let plan = &json["plan"];
    let effects = plan["effects"].as_array().expect("plan effects");
    let replacement = plan["replace_display"]
        .as_array()
        .expect("replacement metadata")
        .iter()
        .find(|replacement| {
            let create = replacement["create_idx"].as_u64().unwrap() as usize;
            effects[create]["Create"]["id"]["identity"] == "cert"
        })
        .expect("cert replacement");
    assert_eq!(replacement["create_before_destroy"], true, "{json:#}");
    let delete = replacement["delete_idx"].as_u64().unwrap() as usize;
    assert_eq!(effects[delete]["Delete"]["id"]["identity"], "cert");
    let update = effects
        .iter()
        .filter_map(|effect| effect.get("Update"))
        .find(|update| update["to"]["id"]["identity"] == "dist")
        .unwrap_or_else(|| panic!("dist must update in the same plan:\n{json:#}"));
    assert_eq!(update["changed_attributes"], serde_json::json!(["comment"]));
}

#[test]
fn wait_target_replacement_saved_plan_apply_updates_consumer_before_delete() {
    let scenario = Scenario::replacing("cert_issued");
    let old_identifier = scenario.attrs("cert")["identifier"].clone();
    scenario.carina(&["plan", "--out", "change.plan", "."]);
    let apply = scenario.carina(&["apply", "change.plan", "--auto-approve"]);
    assert_display_child(
        &String::from_utf8_lossy(&apply.stdout),
        "> cert_issued (until",
        "~ mock.test.resource dist",
    );
    scenario.assert_rotation_applied(&apply, &old_identifier);
}

#[test]
fn wait_target_replacement_draws_replaced_consumer_under_wait_and_converges() {
    const MAIN: &str = r#"let cert = mock.test.resource {
  name_prefix     = "certa-"
  comment         = "ready"
  replacement_key = "k1"
}

let ready = wait cert {
  until   = cert.comment == "ready"
  timeout = 5min
}
"#;
    let scenario = Scenario::applied_files(&[
        ("main.crn", MAIN),
        (
            "dist.crn",
            "let dist = mock.test.resource {\n  name = \"dist\"\n  replacement_key = ready.identifier\n}\n",
        ),
    ]);
    let old_identifier = scenario.attrs("cert")["identifier"].clone();
    assert_eq!(scenario.attrs("dist")["replacement_key"], old_identifier);
    fs::write(
        scenario.project.join("main.crn"),
        MAIN.replace("certa-", "certb-").replace("k1", "k2"),
    )
    .unwrap();
    fs::write(scenario.project.join("operations.log"), "").unwrap();

    let plan = scenario.carina(&["plan", "."]);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert_display_child(&stdout, "+/- mock.test.resource cert", "> ready (until");
    assert_display_child(
        &stdout,
        "> ready (until",
        "-/+ mock.test.resource dist (must be replaced)",
    );

    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    let stdout = String::from_utf8_lossy(&apply.stdout);
    assert_display_child(
        &stdout,
        "> ready (until",
        "-/+ mock.test.resource dist (must be replaced)",
    );
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    let mutations: Vec<_> = operations
        .lines()
        .filter(|line| !line.starts_with("read "))
        .collect();
    assert_eq!(
        mutations,
        [
            "create test.resource.cert",
            "delete test.resource.dist",
            "create test.resource.dist",
            "delete test.resource.cert",
        ],
        "{operations}"
    );
    let completed: Vec<_> = [
        "✓ Create mock.test.resource cert",
        "✓ Wait ready",
        "✓ Delete mock.test.resource dist",
        "✓ Create mock.test.resource dist",
        "✓ Delete mock.test.resource cert",
    ]
    .into_iter()
    .map(|label| {
        stdout
            .lines()
            .position(|line| line.trim_start().starts_with(label))
            .unwrap_or_else(|| panic!("missing {label:?}:\n{stdout}"))
    })
    .collect();
    assert!(
        completed.windows(2).all(|pair| pair[0] < pair[1]),
        "{stdout}"
    );
    let identifier = scenario.attrs("cert")["identifier"].clone();
    assert_ne!(identifier, old_identifier);
    assert!(identifier.as_str().unwrap().starts_with("certb-"));
    assert_eq!(scenario.attrs("dist")["replacement_key"], identifier);
    scenario.assert_no_changes();
}

#[test]
fn wait_target_in_place_update_draws_consumer_under_wait() {
    // `parent` is a readable, updatable string; the predicate reads only `comment`.
    let initial = INITIAL_MAIN.replace(
        "  comment         = \"ready\"",
        "  comment         = \"ready\"\n  parent          = \"before\"",
    );
    let scenario = Scenario::applied_files(&[
        ("main.crn", &initial),
        (
            "dist.crn",
            "let dist = mock.test.resource {\n  name = \"dist\"\n  comment = cert_issued.parent\n}\n",
        ),
    ]);
    fs::write(
        scenario.project.join("main.crn"),
        initial
            .replace("\"before\"", "\"after\"")
            // Keep the wait visible even though its predicate attribute is unchanged.
            .replace("cert.comment == \"ready\"", "cert.comment == \"not-ready\""),
    )
    .unwrap();
    let plan = scenario.carina(&["plan", "."]);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert_display_child(&stdout, "~ mock.test.resource cert", "> cert_issued (until");
    assert_display_child(&stdout, "> cert_issued (until", "~ mock.test.resource dist");
    assert!(!stdout.contains("+/- mock.test.resource cert"), "{stdout}");
}

#[test]
fn wait_and_direct_target_references_draw_consumer_under_target() {
    let scenario = Scenario::applied_files(&[
        ("main.crn", INITIAL_MAIN),
        (
            "dist.crn",
            "let dist = mock.test.resource {\n  name = \"dist\"\n  comment = cert_issued.identifier\n  parent = cert.comment\n}\n",
        ),
    ]);
    fs::write(
        scenario.project.join("main.crn"),
        INITIAL_MAIN.replace("certa-", "certb-").replace("k1", "k2"),
    )
    .unwrap();
    let plan = scenario.carina(&["plan", "."]);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert_display_child(
        &stdout,
        "+/- mock.test.resource cert",
        "~ mock.test.resource dist",
    );
    assert_display_child(
        &stdout,
        "+/- mock.test.resource cert",
        "> cert_issued (until",
    );
    assert_eq!(
        display_line(&stdout, "> cert_issued (until").1,
        display_line(&stdout, "~ mock.test.resource dist").1,
        "{stdout}"
    );
}

#[test]
fn module_wait_target_replacement_updates_root_consumer_and_converges() {
    const ROOT: &str = "let certificate = use { source = './modules/certificate' }\nlet m = certificate {\n  prefix = \"certa-\"\n  key = \"k1\"\n}\n";
    let scenario = Scenario::applied_files(&[
        ("main.crn", ROOT),
        (
            "dist.crn",
            "let dist = mock.test.resource {\n  name = \"dist\"\n  comment = m.rid\n}\n",
        ),
        (
            "modules/certificate/arguments.crn",
            "arguments {\n  prefix: String\n  key: String\n}\n",
        ),
        (
            "modules/certificate/cert.crn",
            "let cert = mock.test.resource {\n  name_prefix = prefix\n  comment = \"ready\"\n  replacement_key = key\n}\n",
        ),
        (
            "modules/certificate/wait.crn",
            "let cert_issued = wait cert {\n  until = cert.comment == \"ready\"\n}\n",
        ),
        (
            "modules/certificate/attributes.crn",
            "attributes {\n  rid = cert_issued.identifier\n}\n",
        ),
    ]);
    let old_identifier = scenario.attrs("m.cert")["identifier"].clone();
    assert_eq!(scenario.attrs("dist")["comment"], old_identifier);
    fs::write(
        scenario.project.join("main.crn"),
        ROOT.replace("certa-", "certb-").replace("k1", "k2"),
    )
    .unwrap();
    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let plan = scenario.carina(&["plan", "."]);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert_display_child(
        &stdout,
        "> m.cert_issued (until",
        "~ mock.test.resource dist",
    );
    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    assert_display_child(
        &String::from_utf8_lossy(&apply.stdout),
        "> m.cert_issued (until",
        "~ mock.test.resource dist",
    );
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    let mutations: Vec<_> = operations
        .lines()
        .filter(|line| !line.starts_with("read "))
        .collect();
    assert_eq!(
        mutations,
        [
            "create test.resource.m.cert",
            "update test.resource.dist",
            "delete test.resource.m.cert"
        ],
        "{operations}"
    );
    let identifier = scenario.attrs("m.cert")["identifier"].clone();
    assert_ne!(identifier, old_identifier);
    assert!(identifier.as_str().unwrap().starts_with("certb-"));
    assert_eq!(scenario.attrs("dist")["comment"], identifier);
    scenario.assert_no_changes();
}

#[test]
fn wait_target_replacement_live_apply_updates_consumer_before_delete() {
    let scenario = Scenario::replacing("cert_issued");
    let old_identifier = scenario.attrs("cert")["identifier"].clone();
    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    scenario.assert_rotation_applied(&apply, &old_identifier);
}

#[test]
fn direct_target_replacement_plan_cascades_to_consumer_control() {
    Scenario::replacing("cert").assert_plan_shape("cert");
}

#[test]
fn wait_and_direct_target_replacement_reject_unchanged_fixed_name() {
    let initial =
        INITIAL_MAIN.replace("name_prefix     = \"certa-\"", "name            = \"cert\"");
    for reference in ["cert_issued", "cert"] {
        let scenario = Scenario::applied(&initial, reference);
        fs::write(
            scenario.project.join("main.crn"),
            initial.replace("k1", "k2"),
        )
        .unwrap();

        let plan = scenario.carina_unchecked(&["plan", "."]);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        let stderr = String::from_utf8_lossy(&plan.stderr);
        assert!(
            !plan.status.success(),
            "plan with {reference}.identifier must reject the fixed-name replacement\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        for expected in [
            "must be replaced before it is deleted (create before destroy)",
            "refers to it",
        ] {
            assert!(
                stderr.contains(expected),
                "plan with {reference}.identifier is missing {expected:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
        }
    }
}
