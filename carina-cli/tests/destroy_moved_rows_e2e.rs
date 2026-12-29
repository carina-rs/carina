//! Destroy must visit persisted rows exactly once regardless of moved blocks (#4901).

use std::fs;
use std::process::Command;

use carina_state::{StateFile, load_state};
use serde_json::{Value, json};
use tempfile::TempDir;

const OLD: &[(&str, &str, Option<&str>)] = &[("old", "a", None)];
const TWO_ROWS: &[(&str, &str, Option<&str>)] = &[("old", "a", None), ("o2", "b", None)];
const THREE_ROWS: &[(&str, &str, Option<&str>)] =
    &[("old", "a", None), ("o2", "b", None), ("new", "c", None)];
const CHAIN_CONFIG: &[(&str, &str, Option<&str>)] = &[("new", "b", None), ("o2", "a", None)];
const CHAIN_MOVES: &[(&str, &str)] = &[("old", "o2"), ("o2", "new")];
const DECLARED_SOURCE: &[(&str, &str, Option<&str>)] = &[("old", "a", None), ("new", "a", None)];
const SINGLE_MOVE: &[(&str, &str)] = &[("old", "new")];
const TWO_TARGETS: &[(&str, &str, Option<&str>)] = &[("p", "a", None), ("q", "a", None)];
const TWO_MOVES: &[(&str, &str)] = &[("old", "p"), ("old", "q")];
const TWO_PROVIDERS: &str = "provider mock {}\nlet second = provider mock {}\n";

struct Fixture {
    project: TempDir,
    label: String,
    refresh: bool,
}

impl Fixture {
    fn new(case: &str, refresh: bool, rows: &[(&str, &str, Option<&str>)]) -> Self {
        Self::new_with_instances(case, refresh, rows, &[])
    }

    fn new_with_instances(
        case: &str,
        refresh: bool,
        rows: &[(&str, &str, Option<&str>)],
        second_rows: &[&str],
    ) -> Self {
        let mode = if refresh {
            "default refresh"
        } else {
            "--refresh=false"
        };
        let label = format!("{case}, {mode}");
        let fixture = Self {
            project: tempfile::tempdir().expect(&label),
            label,
            refresh,
        };
        fixture.write("providers.crn", "provider mock {}\n");
        if !second_rows.is_empty() {
            fixture.write("providers.crn", TWO_PROVIDERS);
        }
        fixture.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        fixture.write("main.crn", Self::resources(rows, &[], second_rows));
        let export_binding = rows
            .iter()
            .find_map(|(row, _, _)| (!row.is_empty()).then_some(*row))
            .expect(&fixture.label);
        fixture.write(
            "exports.crn",
            format!("exports {{ x: String = {export_binding}.identifier }}\n"),
        );
        let label = &fixture.label;
        for args in [&["init", "."][..], &["apply", ".", "--auto-approve"][..]] {
            let (code, text) = fixture.run(args);
            assert_eq!(code, Some(0), "{label}: {args:?}\n{text}");
        }
        let state = fixture.state();
        assert_eq!(state.resources().len(), rows.len(), "{label}: initial rows");
        assert_eq!(state.exports.len(), 1, "{label}: initial exports");
        let mock = fixture.mock_state();
        let objects = mock["states"].as_object().expect(label);
        assert_eq!(objects.len(), rows.len(), "{label}: initial mock objects");
        let mut identifiers = Vec::new();
        for row in state.resources() {
            let identifier = row.identifier().expect(label).as_str();
            assert!(
                objects.contains_key(identifier),
                "{label}: missing mock object {identifier}"
            );
            identifiers.push(identifier);
        }
        identifiers.sort_unstable();
        identifiers.dedup();
        assert_eq!(
            identifiers.len(),
            rows.len(),
            "{label}: distinct identifiers"
        );
        fixture
    }

    fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.project.path().join(file), contents)
            .unwrap_or_else(|error| panic!("{}: write {file}: {error}", self.label));
    }

    fn read(&self, file: &str) -> Vec<u8> {
        fs::read(self.project.path().join(file))
            .unwrap_or_else(|error| panic!("{}: read {file}: {error}", self.label))
    }

    fn resources(
        rows: &[(&str, &str, Option<&str>)],
        protected: &[&str],
        second_rows: &[&str],
    ) -> String {
        rows.iter()
            .map(|(row, name, dependency)| {
                // An empty binding emits an anonymous resource.
                let binding = if row.is_empty() {
                    String::new()
                } else {
                    format!("let {row} = ")
                };
                let mut directives = Vec::new();
                if protected.contains(row) {
                    directives.push("prevent_destroy = true");
                }
                if second_rows.contains(row) {
                    directives.push("provider = second");
                }
                let directive = if directives.is_empty() {
                    String::new()
                } else {
                    format!(" directives {{ {} }}", directives.join(" "))
                };
                let comment = dependency
                    .map(|binding| format!(" comment = {binding}.identifier"))
                    .unwrap_or_default();
                format!("{binding}mock.test.resource {{ name = '{name}'{comment}{directive} }}\n")
            })
            .collect()
    }

    fn configure(
        &self,
        rows: &[(&str, &str, Option<&str>)],
        moves: &[(&str, &str)],
        protected: &[&str],
    ) {
        self.configure_with_instances(rows, moves, protected, &[]);
    }

    fn configure_with_instances(
        &self,
        rows: &[(&str, &str, Option<&str>)],
        moves: &[(&str, &str)],
        protected: &[&str],
        second_rows: &[&str],
    ) {
        if !second_rows.is_empty() {
            self.write("providers.crn", TWO_PROVIDERS);
        }
        self.write("main.crn", Self::resources(rows, protected, second_rows));
        let source: String = moves.iter().map(|(from, to)| {
            format!("moved {{ from = mock.test.resource '{from}' to = mock.test.resource '{to}' }}\n")
        }).collect();
        self.write("moved.crn", source);
        fs::remove_file(self.project.path().join("exports.crn")).expect(&self.label);
        self.write("operations.log", "");
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.project.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.path().join("mock-state.json"),
            )
            .env(
                "CARINA_MOCK_OP_LOG",
                self.project.path().join("operations.log"),
            )
            .env_remove("CARINA_MOCK_DELETE_FAIL_FOR")
            .env_remove("CARINA_MOCK_DELETE_FAIL_IDENTIFIER")
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("{}: run {args:?}: {error}", self.label));
        (
            output.status.code(),
            format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    }

    fn destroy(&self, force: bool) -> (Option<i32>, String) {
        self.destroy_with_env(force, &[])
    }

    fn destroy_with_env(&self, force: bool, env: &[(&str, &str)]) -> (Option<i32>, String) {
        let mut args = vec!["destroy", ".", "--auto-approve"];
        if !self.refresh {
            args.push("--refresh=false");
        }
        if force {
            args.push("--force");
        }
        self.run_with_env(&args, env)
    }

    fn state(&self) -> StateFile {
        load_state(&String::from_utf8(self.read("carina.state.json")).expect(&self.label))
            .expect(&self.label)
    }

    fn mock_state(&self) -> Value {
        serde_json::from_slice(&self.read("mock-state.json")).expect(&self.label)
    }

    fn record_protection(&self, name: &str) {
        let mut state: Value =
            serde_json::from_slice(&self.read("carina.state.json")).expect(&self.label);
        let row = state["resources"]
            .as_array_mut()
            .expect(&self.label)
            .iter_mut()
            .find(|row| row["identity"] == name)
            .expect(&self.label);
        row["directives"]["prevent_destroy"] = json!({"kind": "explicit", "value": true});
        self.write(
            "carina.state.json",
            serde_json::to_vec_pretty(&state).expect(&self.label),
        );
    }

    fn remove_mock_object(&self, name: &str) {
        let state = self.state();
        let identifier = state
            .resources()
            .iter()
            .find(|row| row.identity().as_str() == name)
            .expect(&self.label)
            .identifier()
            .expect(&self.label)
            .as_str();
        let mut mock = self.mock_state();
        assert!(
            mock["states"]
                .as_object_mut()
                .expect(&self.label)
                .remove(identifier)
                .is_some(),
            "{}: missing mock object {identifier}",
            self.label,
        );
        self.write(
            "mock-state.json",
            serde_json::to_vec_pretty(&mock).expect(&self.label),
        );
    }

    fn deletes(&self) -> Vec<String> {
        String::from_utf8(self.read("operations.log"))
            .expect(&self.label)
            .lines()
            .filter(|line| line.starts_with("delete "))
            .map(str::to_owned)
            .collect()
    }

    fn assert_empty(&self) {
        let state = self.state();
        assert!(
            state.resources().is_empty(),
            "{}: state rows remain",
            self.label
        );
        assert!(state.exports.is_empty(), "{}: exports remain", self.label);
        let mock = self.mock_state();
        assert!(
            mock["states"].as_object().expect(&self.label).is_empty(),
            "{}: mock objects remain: {mock}",
            self.label,
        );
    }

    fn assert_cycle(&self) {
        let before = self.read("carina.state.json");
        let mock_before = self.mock_state();
        let (code, text) = self.destroy(false);
        assert_eq!(code, Some(1), "{}:\n{text}", self.label);
        assert!(
            text.contains("Circular dependency detected"),
            "{}:\n{text}",
            self.label
        );
        assert!(self.deletes().is_empty(), "{}:\n{text}", self.label);
        assert_eq!(
            self.read("carina.state.json"),
            before,
            "{}: state changed",
            self.label
        );
        assert_eq!(
            self.mock_state()["states"],
            mock_before["states"],
            "{}: mock objects changed",
            self.label
        );
    }
}

fn assert_success(
    case: &str,
    rows: &[(&str, &str, Option<&str>)],
    config: &[(&str, &str, Option<&str>)],
    moves: &[(&str, &str)],
    protected: &[&str],
    force: bool,
    delete_order: Option<&[&str]>,
) {
    for refresh in [true, false] {
        let fixture = Fixture::new(case, refresh, rows);
        fixture.configure(config, moves, protected);
        let before = fixture.state();
        let (code, text) = fixture.destroy(force);
        let context = format!("{}:\n{text}", fixture.label);
        assert_eq!(code, Some(0), "{context}");
        let plan = text
            .split_once("Destroy Plan:")
            .expect(&context)
            .1
            .split_once("Plan:")
            .expect(&context)
            .0;
        let mut planned: Vec<_> = plan
            .lines()
            .filter_map(|line| line.split_once("- mock.test.resource ").map(|(_, row)| row))
            .collect();
        let mut completed: Vec<_> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("✓ Delete mock.test.resource "))
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        let mut expected: Vec<_> = before
            .resources()
            .iter()
            .map(|row| row.identity().as_str())
            .collect();
        planned.sort_unstable();
        completed.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            planned, expected,
            "{context}: plan must list each state row once"
        );
        assert_eq!(
            completed, expected,
            "{context}: each state row must complete once"
        );
        assert!(
            text.contains(&format!("Plan: {} to destroy.", rows.len())),
            "{context}"
        );
        assert!(
            text.contains(&format!(
                "Destroy complete! {} resources destroyed.",
                rows.len()
            )),
            "{context}"
        );
        fixture.assert_empty();
        let deletes = fixture.deletes();
        assert_eq!(deletes.len(), rows.len(), "{context}: {deletes:?}");
        if let Some(order) = delete_order {
            let expected_order: Vec<_> = order
                .iter()
                .map(|row| {
                    let row = if row.is_empty() {
                        before
                            .resources()
                            .iter()
                            .find(|row| row.binding.is_none())
                            .expect(&context)
                            .identity()
                            .as_str()
                    } else {
                        *row
                    };
                    format!("delete test.resource.{row}")
                })
                .collect();
            // A subset asserts relative order; every row is still checked below.
            let ordered: Vec<_> = deletes
                .iter()
                .filter(|line| expected_order.contains(line))
                .cloned()
                .collect();
            assert_eq!(ordered, expected_order, "{context}: delete order");
        }
        // Match every row to its applied identifier.
        for row in before.resources() {
            let identifier = row.identifier().expect(&context).as_str();
            let row = row.identity().as_str();
            let operation = format!("delete test.resource.{row}");
            assert_eq!(
                deletes.iter().filter(|line| **line == operation).count(),
                1,
                "{context}: identifier {identifier} at {row} must be deleted once: {deletes:?}"
            );
        }
        let (code, retry) = fixture.destroy(force);
        assert_eq!(code, Some(0), "{}: second destroy\n{retry}", fixture.label);
        assert!(
            retry.contains("No resources to destroy."),
            "{}: second destroy\n{retry}",
            fixture.label
        );
        assert_eq!(
            fixture.deletes(),
            deletes,
            "{}: second destroy must not delete again\n{retry}",
            fixture.label
        );
    }
}

fn assert_protected(
    case: &str,
    rows: &[(&str, &str, Option<&str>)],
    config: &[(&str, &str, Option<&str>)],
    moves: &[(&str, &str)],
    protected: &[&str],
    protected_rows: &[&str],
) {
    for refresh in [true, false] {
        let fixture = Fixture::new(case, refresh, rows);
        fixture.configure(config, moves, protected);
        let before_bytes = fixture.read("carina.state.json");
        let before = fixture.state();
        let mock_before = fixture.mock_state();
        let (code, text) = fixture.destroy(false);
        let context = format!("{}:\n{text}", fixture.label);
        assert_eq!(code, Some(1), "{context}");
        let listed: Vec<_> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("✗ mock.test.resource."))
            .collect();
        assert_eq!(
            listed, protected_rows,
            "{context}: list each protected state row once in dependency order"
        );
        assert!(
            text.lines().any(|line| line.starts_with("Plan: ")
                && line.ends_with(&format!(", {} protected.", protected_rows.len()))),
            "{context}"
        );
        assert!(!text.contains("Destroy complete!"), "{context}");
        assert!(
            fixture.deletes().is_empty(),
            "{context}: provider delete was called"
        );
        assert_eq!(
            fixture.read("carina.state.json"),
            before_bytes,
            "{context}: state bytes changed"
        );
        assert_eq!(
            fixture.state().exports,
            before.exports,
            "{context}: exports changed"
        );
        assert_eq!(
            fixture.mock_state()["states"],
            mock_before["states"],
            "{context}: mock objects changed"
        );
    }
}

#[test]
fn two_step_chain_deletes_every_state_row_once() {
    assert_success(
        "two-step chain",
        &[("o2", "b", None), ("old", "a", Some("o2"))],
        &[("new", "b", None), ("o2", "a", Some("new"))],
        CHAIN_MOVES,
        &[],
        false,
        Some(&["old", "o2"]),
    );
}

#[test]
fn two_step_chain_preserves_the_opposite_dependency() {
    assert_success(
        "two-step chain, opposite dependency",
        &[("old", "a", None), ("o2", "b", Some("old"))],
        &[("o2", "a", None), ("new", "b", Some("o2"))],
        CHAIN_MOVES,
        &[],
        false,
        Some(&["o2", "old"]),
    );
}

#[test]
fn three_step_chain_deletes_every_state_row_once() {
    assert_success(
        "three-step chain",
        &[
            ("o2", "b", None),
            ("old", "a", Some("o2")),
            ("o3", "c", Some("old")),
        ],
        &[
            ("o3", "b", None),
            ("o2", "a", Some("o3")),
            ("new", "c", Some("o2")),
        ],
        &[("old", "o2"), ("o2", "o3"), ("o3", "new")],
        &[],
        false,
        Some(&["o3", "old", "o2"]),
    );
}

#[test]
fn swap_deletes_every_state_row_once() {
    assert_success(
        "swap",
        &[("o2", "b", None), ("old", "a", Some("o2"))],
        &[("old", "b", None), ("o2", "a", Some("old"))],
        &[("old", "o2"), ("o2", "old")],
        &[],
        false,
        Some(&["old", "o2"]),
    );
}

#[test]
fn declared_source_reading_destination_deletes_its_state_row_once() {
    assert_success(
        "source still declared and reading destination",
        OLD,
        &[("new", "a", None), ("old", "a", Some("new"))],
        SINGLE_MOVE,
        &[],
        false,
        Some(&["old"]),
    );
}

#[test]
fn unmoved_consumer_reads_a_chained_row() {
    assert_success(
        "unmoved consumer of a chained row",
        &[
            ("old", "a", None),
            ("x", "x", Some("old")),
            ("o2", "b", Some("x")),
        ],
        &[
            ("o2", "a", None),
            ("x", "x", Some("o2")),
            ("new", "b", Some("x")),
        ],
        CHAIN_MOVES,
        &[],
        false,
        Some(&["o2", "x", "old"]),
    );
}

#[test]
fn plain_move_ignores_reversed_configuration_dependency() {
    assert_success(
        "plain move with reversed dependency",
        &[("u", "u", None), ("old", "a", Some("u"))],
        &[("new", "a", None), ("u", "u", Some("new"))],
        SINGLE_MOVE,
        &[],
        false,
        Some(&["old", "u"]),
    );
}

#[test]
fn declared_move_source_ignores_its_configuration_only_dependency() {
    assert_success(
        "source still declared with reversed dependency",
        &[("old", "a", None), ("u", "u", None)],
        &[
            ("new", "a", None),
            ("u", "u", Some("new")),
            ("old", "a", Some("u")),
        ],
        SINGLE_MOVE,
        &[],
        false,
        None,
    );
}

#[test]
fn declared_move_source_ignores_a_new_reference_that_reverses_state_order() {
    assert_success(
        "source still declared with a new reference",
        &[("old", "a", None), ("u", "u", Some("old"))],
        &[
            ("new", "a", None),
            ("u", "u", Some("new")),
            ("old", "a", Some("u")),
        ],
        SINGLE_MOVE,
        &[],
        false,
        Some(&["u", "old"]),
    );
}

#[test]
fn retry_after_partial_chain_or_swap_uses_remaining_state_dependencies() {
    for (case, destination) in [("chain", "new"), ("swap", "old")] {
        for refresh in [true, false] {
            let fixture = Fixture::new(
                &format!("partial {case} retry"),
                refresh,
                &[
                    ("o2", "b", None),
                    ("y", "y", Some("o2")),
                    ("old", "a", Some("y")),
                ],
            );
            fixture.configure(
                &[
                    (destination, "b", None),
                    ("y", "y", Some(destination)),
                    ("o2", "a", Some("y")),
                ],
                &[("old", "o2"), ("o2", destination)],
                &[],
            );
            let (code, text) = fixture
                .destroy_with_env(false, &[("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.y")]);
            let context = format!("{}:\n{text}", fixture.label);
            assert_eq!(code, Some(1), "{context}");
            assert!(text.contains("CARINA_MOCK_DELETE_FAIL_FOR"), "{context}");
            assert_eq!(fixture.deletes(), ["delete test.resource.old"], "{context}");
            let remaining = fixture.state();
            let mut names: Vec<_> = remaining
                .resources()
                .iter()
                .map(|row| row.identity().as_str())
                .collect();
            names.sort_unstable();
            assert_eq!(names, ["o2", "y"], "{context}");
            let mock = fixture.mock_state();
            let objects = mock["states"].as_object().expect(&context);
            assert_eq!(objects.len(), 2, "{context}");
            for row in remaining.resources() {
                assert!(
                    objects.contains_key(row.identifier().expect(&context).as_str()),
                    "{context}"
                );
            }
            fixture.write("operations.log", "");
            let (code, retry) = fixture.destroy(false);
            let context = format!("{}: retry\n{retry}", fixture.label);
            assert_eq!(code, Some(0), "{context}");
            assert_eq!(
                fixture.deletes(),
                ["delete test.resource.y", "delete test.resource.o2"],
                "{context}: each remaining row must be deleted once in state order",
            );
            fixture.assert_empty();
        }
    }
}

#[test]
fn destroy_rejects_moves_between_provider_instances_until_moved_blocks_are_removed() {
    for (case, rows, config, moves, source_second) in [
        (
            "default to second provider instance",
            OLD,
            &[("new", "a", None)][..],
            SINGLE_MOVE,
            false,
        ),
        (
            "second to default provider instance",
            OLD,
            &[("new", "a", None)][..],
            SINGLE_MOVE,
            true,
        ),
        (
            "chain destination on second provider instance",
            &[("o2", "b", None), ("old", "a", Some("o2"))][..],
            &[("new", "b", None), ("o2", "a", Some("new"))][..],
            CHAIN_MOVES,
            false,
        ),
    ] {
        for refresh in [true, false] {
            let fixture = Fixture::new_with_instances(
                case,
                refresh,
                rows,
                if source_second { &["old"] } else { &[] },
            );
            fixture.configure_with_instances(
                config,
                moves,
                &[],
                if source_second { &[] } else { &["new"] },
            );
            let before = fixture.read("carina.state.json");
            let mock_before = fixture.mock_state();
            if !source_second && moves.len() == 1 {
                for args in [&["plan", "."][..], &["state", "refresh", "."][..]] {
                    let (code, text) = fixture.run(args);
                    let context = format!("{}: {args:?}\n{text}", fixture.label);
                    assert_eq!(code, Some(1), "{context}");
                    assert!(
                        text.contains("cannot move a resource between provider instances"),
                        "{context}"
                    );
                    assert_eq!(fixture.read("carina.state.json"), before, "{context}");
                    assert!(fixture.deletes().is_empty(), "{context}");
                }
            }
            let (code, text) = fixture.destroy(false);
            let context = format!("{}:\n{text}", fixture.label);
            assert_eq!(code, Some(1), "{context}");
            assert!(
                text.contains("cannot move a resource between provider instances"),
                "{context}"
            );
            assert!(fixture.deletes().is_empty(), "{context}");
            assert_eq!(fixture.read("carina.state.json"), before, "{context}");
            assert_eq!(
                fixture.mock_state()["states"],
                mock_before["states"],
                "{context}"
            );
            fixture.write("moved.crn", "");
            let (code, retry) = fixture.destroy(false);
            let context = format!("{}: without moved blocks\n{retry}", fixture.label);
            assert_eq!(code, Some(0), "{context}");
            let expected_deletes = if rows.len() == 1 {
                vec!["delete test.resource.old"]
            } else {
                vec!["delete test.resource.old", "delete test.resource.o2"]
            };
            assert_eq!(fixture.deletes(), expected_deletes, "{context}");
            fixture.assert_empty();
        }
    }
}

fn assert_source_row_protected(fixture: &Fixture, protected_rows: &[&str]) {
    let before = fixture.read("carina.state.json");
    let mock_before = fixture.mock_state();
    let (code, text) = fixture.destroy(false);
    let context = format!("{}:\n{text}", fixture.label);
    assert_eq!(code, Some(1), "{context}");
    let listed: Vec<_> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("✗ mock.test.resource."))
        .collect();
    assert_eq!(listed, protected_rows, "{context}");
    assert!(fixture.deletes().is_empty(), "{context}");
    assert_eq!(fixture.read("carina.state.json"), before, "{context}");
    assert_eq!(
        fixture.mock_state()["states"],
        mock_before["states"],
        "{context}"
    );
}

fn assert_protected_with_removed_row(fixture: &Fixture, removed: &str, protected_rows: &[&str]) {
    fixture.write(
        "removed.crn",
        format!("removed {{ from = mock.test.resource '{removed}' }}\n"),
    );
    assert_source_row_protected(fixture, protected_rows);
    let state = fixture.state();
    let mock = fixture.mock_state();
    let objects = mock["states"].as_object().expect(&fixture.label);
    for name in protected_rows {
        let row = state
            .resources()
            .iter()
            .find(|row| row.identity().as_str() == *name)
            .expect(&fixture.label);
        assert!(
            objects.contains_key(row.identifier().expect(&fixture.label).as_str()),
            "{}: protected {name} object must remain",
            fixture.label,
        );
    }
}

#[test]
fn recorded_source_protection_survives_an_unprotected_declaration_on_another_instance() {
    for refresh in [true, false] {
        let fixture = Fixture::new_with_instances(
            "recorded source protection on second provider instance",
            refresh,
            OLD,
            &["old"],
        );
        fixture.record_protection("old");
        fixture.configure(OLD, SINGLE_MOVE, &[]);
        assert_source_row_protected(&fixture, &["old"]);
    }
}

#[test]
fn protected_swap_source_survives_when_the_other_object_is_missing() {
    for refresh in [true, false] {
        let fixture = Fixture::new(
            "protected swap source with missing destination object",
            refresh,
            &[("old", "a", None), ("new", "b", None)],
        );
        fixture.configure(
            &[("new", "a", None), ("old", "b", None)],
            &[("old", "new"), ("new", "old")],
            &["old"],
        );
        fixture.remove_mock_object("new");
        assert_source_row_protected(&fixture, if refresh { &["old"] } else { &["old", "new"] });
    }
}

#[test]
fn protected_chain_source_survives_when_the_other_object_is_missing_or_removed() {
    for removed in [false, true] {
        for refresh in [true, false] {
            let fixture = Fixture::new(
                &format!("protected chain source with missing old object, removed={removed}"),
                refresh,
                TWO_ROWS,
            );
            fixture.configure(CHAIN_CONFIG, CHAIN_MOVES, &["o2"]);
            fixture.remove_mock_object("old");
            if !removed {
                assert_source_row_protected(
                    &fixture,
                    if refresh { &["o2"] } else { &["o2", "old"] },
                );
                continue;
            }
            assert_protected_with_removed_row(&fixture, "old", &["o2"]);
        }
    }
}

#[test]
fn recorded_chain_source_protection_survives_an_unprotected_intermediate_declaration() {
    for refresh in [true, false] {
        let fixture = Fixture::new("recorded chain source protection", refresh, TWO_ROWS);
        fixture.record_protection("o2");
        fixture.configure(&[("o2", "a", None)], CHAIN_MOVES, &[]);
        assert_source_row_protected(&fixture, &["o2"]);
    }
}

#[test]
fn chain_ignores_reversed_consumer_configuration_dependency() {
    assert_success(
        "chain with reversed consumer dependency",
        &[("u", "u", None), ("old", "a", Some("u")), ("o2", "b", None)],
        &[
            ("new", "b", Some("u")),
            ("o2", "a", None),
            ("u", "u", Some("o2")),
        ],
        CHAIN_MOVES,
        &[],
        false,
        Some(&["old", "u"]),
    );
}

#[test]
fn automatic_anonymous_move_ignores_reversed_configuration_dependency() {
    assert_success(
        "automatic anonymous-to-let move without a moved block",
        &[("u", "u", None), ("", "a", Some("u"))],
        &[("na", "a", None), ("u", "u", Some("na"))],
        &[],
        &[],
        false,
        Some(&["", "u"]),
    );
}

#[test]
fn persisted_cycle_still_fails_without_deleting() {
    for refresh in [true, false] {
        let fixture = Fixture::new("persisted cycle", refresh, TWO_ROWS);
        fixture.configure(TWO_ROWS, &[], &[]);
        let mut state: Value =
            serde_json::from_slice(&fixture.read("carina.state.json")).expect(&fixture.label);
        for row in state["resources"].as_array_mut().expect(&fixture.label) {
            let dependency = if row["identity"] == "old" {
                "o2"
            } else {
                "old"
            };
            row["dependency_bindings"] = json!([{
                "provider": "mock",
                "resource_type": "test.resource",
                "identity": dependency,
                "kind": "Value"
            }]);
        }
        fixture.write(
            "carina.state.json",
            serde_json::to_vec_pretty(&state).expect(&fixture.label),
        );
        fixture.assert_cycle();
    }
}

#[test]
fn declared_cycle_still_fails_without_deleting() {
    for refresh in [true, false] {
        let fixture = Fixture::new("declared cycle", refresh, TWO_ROWS);
        fixture.configure(
            &[("old", "a", Some("o2")), ("o2", "b", Some("old"))],
            &[],
            &[],
        );
        fixture.assert_cycle();
    }
}

#[test]
fn two_moves_from_one_source_delete_its_state_row_once() {
    assert_success(
        "two moves from one source",
        OLD,
        TWO_TARGETS,
        TWO_MOVES,
        &[],
        false,
        None,
    );
}

#[test]
fn second_destroy_deletes_the_remaining_chain_row_once() {
    assert_success(
        "second destroy with only o2",
        &[("o2", "b", None)],
        CHAIN_CONFIG,
        CHAIN_MOVES,
        &[],
        false,
        None,
    );
}

#[test]
fn chain_protection_covers_every_row_in_the_group() {
    for target in ["new", "o2"] {
        assert_protected(
            &format!("chain protection on {target}"),
            TWO_ROWS,
            CHAIN_CONFIG,
            CHAIN_MOVES,
            &[target],
            &["o2", "old"],
        );
    }
}

#[test]
fn four_row_chain_protection_covers_the_entire_group() {
    for target in ["b", "c", "d"] {
        assert_protected(
            &format!("four-row chain protection on {target}"),
            &[
                ("a", "a", None),
                ("b", "b", None),
                ("c", "c", None),
                ("d", "d", None),
            ],
            &[("b", "a", None), ("c", "b", None), ("d", "c", None)],
            &[("a", "b"), ("b", "c"), ("c", "d")],
            &[target],
            &["a", "b", "c", "d"],
        );
    }
}

#[test]
fn chain_protection_survives_a_missing_intermediate_object() {
    for refresh in [true, false] {
        let fixture = Fixture::new(
            "chain protection with missing intermediate object",
            refresh,
            THREE_ROWS,
        );
        fixture.configure(THREE_ROWS, CHAIN_MOVES, &["new"]);
        fixture.remove_mock_object("o2");
        assert_source_row_protected(
            &fixture,
            if refresh {
                &["old", "new"]
            } else {
                &["old", "o2", "new"]
            },
        );
    }
}

#[test]
fn chain_protection_survives_missing_intermediate_and_destination_objects() {
    for refresh in [true, false] {
        let fixture = Fixture::new(
            "chain protection with missing intermediate and destination objects",
            refresh,
            THREE_ROWS,
        );
        fixture.configure(THREE_ROWS, CHAIN_MOVES, &["new"]);
        fixture.remove_mock_object("o2");
        fixture.remove_mock_object("new");
        assert_source_row_protected(
            &fixture,
            if refresh {
                &["old"]
            } else {
                &["old", "o2", "new"]
            },
        );
    }
}

#[test]
fn chain_protection_survives_a_removed_intermediate_row() {
    for refresh in [true, false] {
        let fixture = Fixture::new(
            "chain protection with removed intermediate row",
            refresh,
            THREE_ROWS,
        );
        fixture.configure(&[("new", "c", None)], CHAIN_MOVES, &["new"]);
        assert_protected_with_removed_row(&fixture, "o2", &["new", "old"]);
    }
}

#[test]
fn cycle_protection_survives_a_removed_row() {
    for refresh in [true, false] {
        let fixture = Fixture::new(
            "cycle protection with removed row",
            refresh,
            &[("o2", "b", None), ("new", "c", None)],
        );
        fixture.configure(
            &[("old", "c", None)],
            &[("new", "old"), ("o2", "new"), ("old", "o2")],
            &["old"],
        );
        assert_protected_with_removed_row(&fixture, "new", &["o2"]);
    }
}

#[test]
fn protected_move_destination_survives_a_missing_source_object() {
    for refresh in [true, false] {
        let fixture = Fixture::new(
            "protected move destination with missing source object",
            refresh,
            &[("old", "a", None), ("new", "b", None)],
        );
        fixture.configure(&[("new", "a", None)], SINGLE_MOVE, &["new"]);
        fixture.remove_mock_object("old");
        assert_source_row_protected(&fixture, if refresh { &["new"] } else { &["old", "new"] });
    }
}

#[test]
fn move_protection_does_not_cross_unconnected_groups() {
    assert_protected(
        "protection on one of two unconnected move groups",
        &[("a", "a", None), ("c", "c", None)],
        &[("b", "a", None), ("d", "c", None)],
        &[("a", "b"), ("c", "d")],
        &["b"],
        &["a"],
    );
}

#[test]
fn protected_rows_follow_dependency_order_with_reversed_declarations() {
    let rows = &[
        ("c", "c", Some("b")),
        ("b", "b", Some("a")),
        ("a", "a", None),
    ];
    assert_protected(
        "protected rows authored in reverse dependency order",
        rows,
        rows,
        &[],
        &["c", "b", "a"],
        &["a", "b", "c"],
    );
}

#[test]
fn declared_source_is_protected_by_either_declaration() {
    for target in ["old", "new"] {
        assert_protected(
            &format!("declared source protection on {target}"),
            OLD,
            DECLARED_SOURCE,
            SINGLE_MOVE,
            &[target],
            &["old"],
        );
    }
}

#[test]
fn either_of_two_move_targets_protects_the_source_row() {
    for target in ["p", "q"] {
        assert_protected(
            &format!("two targets with protection on {target}"),
            OLD,
            TWO_TARGETS,
            TWO_MOVES,
            &[target],
            &["old"],
        );
    }
}

#[test]
fn protection_on_both_declarations_lists_the_source_row_once() {
    assert_protected(
        "protection on both old and new",
        OLD,
        DECLARED_SOURCE,
        SINGLE_MOVE,
        &["old", "new"],
        &["old"],
    );
}

#[test]
fn force_overrides_chain_protection_and_deletes_every_row_once() {
    for target in ["new", "o2"] {
        assert_success(
            &format!("forced chain with protection on {target}"),
            TWO_ROWS,
            CHAIN_CONFIG,
            CHAIN_MOVES,
            &[target],
            true,
            None,
        );
    }
}
