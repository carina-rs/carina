use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
    operation_log: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let project = temp.path().to_path_buf();
        let scenario = Self {
            mock_state: project.join("mock-state.json"),
            operation_log: project.join("operations.log"),
            project,
            _temp: temp,
        };
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario.write("resources.crn", "");
        scenario.success(&["init", "."]);
        scenario
    }

    fn write(&self, path: &str, source: &str) {
        fs::write(self.project.join(path), source).expect("write configuration");
    }

    fn operation_log_lines(&self) -> Vec<String> {
        fs::read_to_string(&self.operation_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn clear_operations(&self) {
        fs::write(&self.operation_log, "").expect("clear operation log");
    }

    fn mutations(&self) -> Vec<String> {
        let mut lines: Vec<_> = self
            .operation_log_lines()
            .into_iter()
            .filter(|line| {
                line.starts_with("create ")
                    || line.starts_with("update ")
                    || line.starts_with("delete ")
            })
            .collect();
        lines.sort();
        lines
    }

    fn success(&self, args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env("CARINA_MOCK_GENERATED_STRINGS", r#"["r","s"]"#)
            .args(args)
            .output()
            .expect("run carina");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && !stderr.contains("panicked"),
            "{args:?} failed\nstdout:\n{}\nstderr:\n{stderr}\noperation log:\n{}",
            String::from_utf8_lossy(&output.stdout),
            self.operation_log_lines().join("\n"),
        );
        output
    }

    fn assert_unlocked(&self) {
        assert!(
            !self.project.join("carina.state.lock").exists(),
            "apply retained its lock\noperation log:\n{}",
            self.operation_log_lines().join("\n"),
        );
    }

    fn assert_no_changes(&self) {
        let plan = self.success(&["plan", "."]);
        assert!(
            String::from_utf8_lossy(&plan.stdout).contains("No changes."),
            "expected no changes\nstdout:\n{}\nstderr:\n{}\noperation log:\n{}",
            String::from_utf8_lossy(&plan.stdout),
            String::from_utf8_lossy(&plan.stderr),
            self.operation_log_lines().join("\n"),
        );
    }

    fn configure(&self, form: LoopForm, name: &str, comment: &str, ignore: bool) {
        let directives = if ignore {
            "directives { ignore_changes = [comment] }"
        } else {
            ""
        };
        let resource =
            format!("mock.test.resource {{ name = x comment = '{comment}' {directives} }}");
        let loop_source = match form {
            LoopForm::Bound | LoopForm::Module => {
                format!("let cs = for x in g.generated_strings {{ {resource} }}\n")
            }
            LoopForm::Unbound => format!("for x in g.generated_strings {{ {resource} }}\n"),
            LoopForm::Indexed => {
                format!("let cs = for (_, x) in g.generated_strings {{ {resource} }}\n")
            }
        };
        let source =
            format!("let g = mock.test.deferred_source {{ name = '{name}' }}\n{loop_source}");
        if matches!(form, LoopForm::Module) {
            fs::create_dir_all(self.project.join("child")).expect("create module directory");
            self.write("child/arguments.crn", "arguments { u: String }\n");
            self.write("child/resources.crn", &source);
            self.write(
                "resources.crn",
                "let child = use { source = './child' }\nlet instance = child { u = 'u' }\n",
            );
        } else {
            self.write("resources.crn", &source);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum LoopForm {
    Bound,
    Unbound,
    Indexed,
    Module,
}

fn replacement_with_ignored_comment(form: LoopForm, saved: bool) {
    let operations = [true, false].map(|ignore| {
        let scenario = Scenario::new();
        scenario.configure(form, "g", "n", ignore);
        scenario.success(&["apply", ".", "--auto-approve"]);
        scenario.assert_unlocked();

        scenario.configure(form, "g2", "changed", ignore);
        scenario.success(&["plan", "."]);
        if saved {
            scenario.success(&["plan", ".", "--out", "plan.json"]);
        }
        scenario.clear_operations();
        scenario.success(&[
            "apply",
            if saved { "plan.json" } else { "." },
            "--auto-approve",
        ]);
        scenario.assert_unlocked();
        let operations = scenario.mutations();
        assert_eq!(
            operations
                .iter()
                .filter(|line| line.starts_with("delete test.resource."))
                .count(),
            2,
            "replacement must delete both children ({form:?}, saved={saved}, ignore={ignore})",
        );
        assert_eq!(
            operations
                .iter()
                .filter(|line| line.starts_with("create test.resource."))
                .count(),
            2,
            "replacement must create both children ({form:?}, saved={saved}, ignore={ignore})",
        );
        if saved {
            scenario.success(&["apply", ".", "--auto-approve"]);
            scenario.assert_unlocked();
            assert_eq!(
                scenario.mutations(),
                operations,
                "direct apply after saved plan must add no mutations ({form:?}, ignore={ignore})",
            );
        }
        scenario.assert_no_changes();
        operations
    });
    assert_eq!(
        operations[0], operations[1],
        "ignore_changes must preserve replacement operations ({form:?}, saved={saved})",
    );
}

#[test]
fn deferred_for_ignore_changes_known_list() {
    for form in [
        LoopForm::Bound,
        LoopForm::Indexed,
        LoopForm::Unbound,
        LoopForm::Module,
    ] {
        for ignore in [true, false] {
            let scenario = Scenario::new();
            scenario.configure(form, "g", "n", ignore);
            scenario.success(&["apply", ".", "--auto-approve"]);
            scenario.assert_unlocked();
            let updates: Vec<_> = scenario
                .mutations()
                .iter()
                .filter_map(|line| line.strip_prefix("create test.resource."))
                .map(|child| format!("update test.resource.{child}"))
                .collect();
            assert_eq!(updates.len(), 2, "expected two children ({form:?})");

            scenario.configure(form, "g", "changed", ignore);
            let plan = scenario.success(&["plan", "."]);
            if ignore {
                let stdout = String::from_utf8_lossy(&plan.stdout);
                assert!(
                    stdout.contains("Plan: 0 to add, 0 to change, 0 to destroy."),
                    "expected no planned changes ({form:?})\nstdout:\n{stdout}",
                );
                assert!(
                    stdout.contains("1 ignored attribute(s) differ"),
                    "expected ignored comment changes ({form:?})\nstdout:\n{stdout}",
                );
            }
            scenario.clear_operations();
            scenario.success(&["apply", ".", "--auto-approve"]);
            scenario.assert_unlocked();
            assert_eq!(
                scenario.mutations(),
                if ignore { vec![] } else { updates },
                "known-list comment changes ({form:?}, ignore={ignore})",
            );
        }
    }
}

#[test]
fn deferred_for_ignore_changes_bound_saved_plan() {
    replacement_with_ignored_comment(LoopForm::Bound, true);
}

#[test]
fn deferred_for_ignore_changes_bound_replacement() {
    replacement_with_ignored_comment(LoopForm::Bound, false);
}

#[test]
fn deferred_for_ignore_changes_unbound_replacement() {
    replacement_with_ignored_comment(LoopForm::Unbound, false);
}

#[test]
fn deferred_for_ignore_changes_indexed_replacement() {
    replacement_with_ignored_comment(LoopForm::Indexed, false);
}

#[test]
fn deferred_for_ignore_changes_module_replacement() {
    replacement_with_ignored_comment(LoopForm::Module, false);
}
