//! Destroy must visit persisted rows exactly once regardless of moved blocks (#4901).

use std::fs;
use std::process::Command;

use carina_state::{StateFile, load_state};
use serde_json::{Value, json};
use tempfile::TempDir;

const OLD: &[(&str, &str, Option<&str>)] = &[("old", "a", None)];
const TWO_ROWS: &[(&str, &str, Option<&str>)] = &[("old", "a", None), ("o2", "b", None)];
const CHAIN_CONFIG: &[(&str, &str, Option<&str>)] = &[("new", "b", None), ("o2", "a", None)];
const CHAIN_MOVES: &[(&str, &str)] = &[("old", "o2"), ("o2", "new")];
const DECLARED_SOURCE: &[(&str, &str, Option<&str>)] = &[("old", "a", None), ("new", "a", None)];
const SINGLE_MOVE: &[(&str, &str)] = &[("old", "new")];
const TWO_TARGETS: &[(&str, &str, Option<&str>)] = &[("p", "a", None), ("q", "a", None)];
const TWO_MOVES: &[(&str, &str)] = &[("old", "p"), ("old", "q")];

struct Fixture {
    project: TempDir,
    label: String,
    refresh: bool,
}

impl Fixture {
    fn new(case: &str, refresh: bool, rows: &[(&str, &str, Option<&str>)]) -> Self {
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
        fixture.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        fixture.write("main.crn", Self::resources(rows, &[]));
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

    fn resources(rows: &[(&str, &str, Option<&str>)], protected: &[&str]) -> String {
        rows.iter()
            .map(|(row, name, dependency)| {
                // An empty binding emits an anonymous resource.
                let binding = if row.is_empty() {
                    String::new()
                } else {
                    format!("let {row} = ")
                };
                let directive = if protected.contains(row) {
                    " directives { prevent_destroy = true }"
                } else {
                    ""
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
        self.write("main.crn", Self::resources(rows, protected));
        let source: String = moves.iter().map(|(from, to)| {
            format!("moved {{ from = mock.test.resource '{from}' to = mock.test.resource '{to}' }}\n")
        }).collect();
        self.write("moved.crn", source);
        fs::remove_file(self.project.path().join("exports.crn")).expect(&self.label);
        self.write("operations.log", "");
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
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
        let mut args = vec!["destroy", ".", "--auto-approve"];
        if !self.refresh {
            args.push("--refresh=false");
        }
        if force {
            args.push("--force");
        }
        self.run(&args)
    }

    fn state(&self) -> StateFile {
        load_state(&String::from_utf8(self.read("carina.state.json")).expect(&self.label))
            .expect(&self.label)
    }

    fn mock_state(&self) -> Value {
        serde_json::from_slice(&self.read("mock-state.json")).expect(&self.label)
    }

    fn deletes(&self) -> Vec<String> {
        String::from_utf8(self.read("operations.log"))
            .expect(&self.label)
            .lines()
            .filter(|line| line.starts_with("delete "))
            .map(str::to_owned)
            .collect()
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
        let after = fixture.state();
        assert!(after.resources().is_empty(), "{context}: state rows remain");
        assert!(after.exports.is_empty(), "{context}: exports remain");
        let mock = fixture.mock_state();
        assert!(
            mock["states"].as_object().expect(&context).is_empty(),
            "{context}: mock objects remain: {mock}"
        );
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
fn declared_move_source_keeps_its_stationary_dependency() {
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
        Some(&["old", "u"]),
    );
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
fn chain_protection_uses_each_immediate_source_row() {
    for (target, row) in [("new", "o2"), ("o2", "old")] {
        assert_protected(
            &format!("chain protection on {target}"),
            TWO_ROWS,
            CHAIN_CONFIG,
            CHAIN_MOVES,
            &[target],
            &[row],
        );
    }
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
