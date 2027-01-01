//! Imports must publish state before their scheduled readers (#4979, #4809).

use std::fs;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

const MAIN: &str = "let n = mock.test.resource { name = 'n' }\n";
const IMPORT: &str = "import {\n  to = mock.test.resource 'n'\n  id = 'ext-n'\n}\n";
const WAIT: &str = "let w = wait n { until = n.name == 'n' timeout = 2s }\n";
const SEED: &str =
    r#"{"version":3,"states":{},"data_sources":{"iam.Roles.q":{"names_from_name_regex":true}}}"#;
const READ_N: &str = "read test.resource.n";
const NO_CHANGES: &str = "No changes. Infrastructure is up-to-date.";

#[derive(Clone, Copy)]
enum Reader {
    Created,
    Updated,
    Replaced,
    DataSource,
    WaitCreated,
    WaitReplaced,
    Chain,
}

impl Reader {
    fn replaced(self) -> bool {
        matches!(self, Self::Replaced | Self::WaitReplaced)
    }

    fn waited(self) -> bool {
        matches!(self, Self::WaitCreated | Self::WaitReplaced)
    }
}

struct Scenario {
    project: TempDir,
}

impl Scenario {
    fn fresh(reader: Reader) -> Self {
        let s = Self {
            project: tempfile::tempdir().unwrap(),
        };
        for (file, source) in [
            ("providers.crn", "provider mock {}\n"),
            (
                "backend.crn",
                "backend local { path = 'carina.state.json' }\n",
            ),
            ("main.crn", ""),
        ] {
            s.write(file, source);
        }
        s.write("mock-state.json", SEED);
        s.carina(&["init", "."]);
        let (old_key, key) = if reader.replaced() {
            (" replacement_key = 'k1'", " replacement_key = 'k2'")
        } else {
            ("", "")
        };
        if matches!(reader, Reader::Updated) || reader.replaced() {
            s.write(
                "readers.crn",
                format!("let d = mock.test.resource {{ name = 'd' comment = 'x'{old_key} }}\n"),
            );
            s.carina(&["validate", "."]);
            s.carina(&["apply", "--auto-approve", "."]);
        }
        // Add the external object after the initial apply, preserving d and data sources.
        let mut mock = s.json("mock-state.json");
        mock["states"]["ext-n"] = json!({ "name": "n", "identifier": "ext-n" });
        s.write("mock-state.json", mock.to_string());
        s.write("main.crn", MAIN);
        s.write("imports.crn", IMPORT);
        let reference = if reader.waited() { "w" } else { "n" };
        let mut readers = if matches!(reader, Reader::DataSource) {
            "let q = read mock.iam.Roles { name_regex = n.identifier }\n".to_owned()
        } else {
            format!(
                "let d = mock.test.resource {{ name = 'd' comment = {reference}.identifier{key} }}\n"
            )
        };
        if reader.waited() {
            readers = format!("{WAIT}{readers}");
        }
        if matches!(reader, Reader::Chain) {
            readers.push_str("let e = mock.test.resource { name = 'e' comment = d.identifier }\n");
        }
        s.write("readers.crn", readers);
        s.carina(&["validate", "."]);
        s
    }

    fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.project.path().join(file), contents).unwrap();
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.project.path().join(file)).unwrap()).unwrap()
    }

    fn operations(&self) -> String {
        fs::read_to_string(self.project.path().join("operations.log")).unwrap()
    }

    fn mock_attrs(&self, name: &str) -> Value {
        let mock = self.json("mock-state.json");
        mock["states"]
            .as_object()
            .unwrap()
            .values()
            .find(|attrs| attrs["name"] == name)
            .unwrap_or_else(|| panic!("missing mock object {name}: {mock:#}"))
            .clone()
    }

    fn run(&self, args: &[&str], fail_import: bool) -> String {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        if fail_import {
            command.env("CARINA_MOCK_READ_FAIL_FOR", "test.resource.n");
        }
        let project = self.project.path();
        let output = command
            .current_dir(project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", project.join("mock-state.json"))
            .env("CARINA_MOCK_OP_LOG", project.join("operations.log"))
            .args(args)
            .output()
            .expect("run carina");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let text = format!("{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(output.status.success(), !fail_import, "{args:?}:\n{text}");
        if fail_import {
            text
        } else {
            stdout.into_owned()
        }
    }

    fn carina(&self, args: &[&str]) -> String {
        self.run(args, false)
    }

    fn apply_target(&self, saved: bool) -> &'static str {
        let plan = self.carina(if saved {
            &["plan", "--out", "p.plan", "."]
        } else {
            &["plan", "."]
        });
        assert!(plan.contains("<- mock.test.resource n"), "{plan}");
        self.write("operations.log", "");
        if saved { "p.plan" } else { "." }
    }

    fn assert_no_changes(&self) {
        let plan = self.carina(&["plan", "."]);
        assert!(plan.contains(NO_CHANGES), "{plan}");
    }
}

fn assert_before(log: &str, first: &str, second: &str) {
    let position = |needle: &str| log.find(needle).unwrap_or_else(|| panic!("{log}"));
    assert!(position(first) < position(second), "{log}");
}

fn check(reader: Reader, saved: bool) {
    let s = Scenario::fresh(reader);
    let target = s.apply_target(saved);
    let applied = s.carina(&["apply", "--auto-approve", target]);
    let log = s.operations();
    let operation = match reader {
        Reader::Updated => "update test.resource.d",
        Reader::DataSource => "read iam.Roles.q",
        _ => "create test.resource.d",
    };
    assert_before(&log, READ_N, operation);
    if reader.replaced() {
        assert!(log.contains("delete test.resource.d"), "{log}");
    }
    if reader.waited() {
        assert_before(&applied, "✓ Imported mock.test.resource.n", "✓ Wait w");
        assert_before(&applied, "✓ Wait w", "✓ Create mock.test.resource d");
    }
    if !matches!(reader, Reader::DataSource) {
        assert_eq!(s.mock_attrs("d")["comment"], "ext-n");
    }
    if matches!(reader, Reader::Chain) {
        assert_before(&log, "create test.resource.d", "create test.resource.e");
        let d = s.mock_attrs("d");
        assert_eq!(s.mock_attrs("e")["comment"], d["identifier"]);
    }
    s.assert_no_changes();
}

fn failed_import(reader: Reader, saved: bool) {
    let s = Scenario::fresh(reader);
    let target = s.apply_target(saved);
    let text = s.run(&["apply", "--auto-approve", target], true);
    let failed = "Import failed for mock.test.resource.n";
    assert!(text.contains(failed), "{text}");
    assert!(!text.contains("has not been published yet"), "{text}");
    let skipped = "⊘ Create mock.test.resource d - dependency 'n' failed";
    assert!(text.contains(skipped), "{text}");
    if reader.waited() {
        assert!(
            text.lines()
                .any(|line| line.contains("⊘ Wait w") && line.contains("dependency 'n' failed")),
            "{text}"
        );
    }
    let log = s.operations();
    assert!(!log.contains("create test.resource.d"), "{log}");
    if reader.replaced() {
        assert!(text.contains("⊘ Delete mock.test.resource d"), "{text}");
        assert!(!log.contains("delete test.resource.d"), "{log}");
        assert_eq!(s.mock_attrs("d")["comment"], "x");
    }
    let target = s.apply_target(saved);
    s.carina(&["apply", "--auto-approve", target]);
    assert_eq!(s.mock_attrs("d")["comment"], "ext-n");
    s.assert_no_changes();
}

macro_rules! cases {
    ($run:ident; $(($case:ident, $live:ident, $saved:ident)),+ $(,)?) => {
        $(
            #[test]
            fn $live() { $run(Reader::$case, false); }
            #[test]
            fn $saved() { $run(Reader::$case, true); }
        )+
    };
}

cases!(check;
    (Created, created_live, created_saved),
    (Updated, updated_live, updated_saved),
    (Replaced, replaced_live, replaced_saved),
    (DataSource, data_source_live, data_source_saved),
    (WaitCreated, wait_created_live, wait_created_saved),
    (WaitReplaced, wait_replaced_live, wait_replaced_saved),
    (Chain, chain_live, chain_saved),
);
cases!(failed_import;
    (Created, failed_created_live, failed_created_saved),
    (Replaced, failed_replaced_live, failed_replaced_saved),
    (WaitCreated, failed_wait_created_live, failed_wait_created_saved),
);

#[test]
fn imported_observation_preserves_planned_reader_value_live() {
    let s = Scenario::fresh(Reader::Created);
    s.write("main.crn", MAIN.replace(" }", " comment = 'want' }"));
    s.write(
        "readers.crn",
        "let d = mock.test.resource { name = 'd' comment = n.comment }\n",
    );
    let mut mock = s.json("mock-state.json");
    mock["states"]["ext-n"]["comment"] = json!("other");
    s.write("mock-state.json", mock.to_string());
    s.carina(&["validate", "."]);
    let plan = s.carina(&["plan", "."]);
    let (_, reader_plan) = plan
        .split_once("+ mock.test.resource d")
        .expect("d create in plan");
    assert!(reader_plan.contains("comment: 'want'"), "{plan}");
    s.write("operations.log", "");
    s.carina(&["apply", "--auto-approve", "."]);
    assert_eq!(s.mock_attrs("d")["comment"], "want");
    assert_before(&s.operations(), READ_N, "create test.resource.d");
    let plan: Value = serde_json::from_str(&s.carina(&["plan", "--json", "."])).unwrap();
    let effects = plan["plan"]["effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "{plan:#}");
    let update = &effects[0]["Update"]["to"];
    assert_eq!(update["id"]["identity"], "n", "{plan:#}");
}
