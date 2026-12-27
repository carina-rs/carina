use std::collections::BTreeSet;
use std::fs;
use std::process::Output;

#[path = "support/state_ops.rs"]
mod state_ops;
use state_ops::*;

const OLD: &str = "let old = mock.test.resource { name = 'a' }\n";
const OLD2: &str = "let old2 = mock.test.resource { name = 'b' }\n";
const KEEP: &str = "let keep = mock.test.resource { name = 'k' }\n";
const NEW: &str = "let new = mock.test.resource { name = 'a' }\n";
const NEW_B: &str = "let new = mock.test.resource { name = 'b' }\n";
const KNOWN_LIST: &str = "let rs = for (_, x) in ['a', 'b'] { mock.test.resource { name = x } }\n";
const KNOWN_KEYS: &str = "let rs = for x in ['a', 'b'] { mock.test.resource { name = x } }\n";
const PRODUCER: &str = "let producer = mock.test.deferred_source { name = 'producer' }\n";
const DEFERRED_LIST: &str =
    "let rs = for (_, x) in producer.generated_strings { mock.test.resource { name = x } }\n";
const ANONYMOUS_A: &str = "mock.test.resource { name = 'a' }\n";
const ANONYMOUS_Z: &str = "mock.test.resource { name = 'z' }\n";
const ANONYMOUS_ADDRESS: &str = "mock_test_resource_16fd5378";
const MODULE_CALL: &str = "let m = use { source = './mod' }\nlet c = m { n = 'a' }\n";

struct Case {
    name: &'static str,
    seed: String,
    files: Vec<(&'static str, String)>,
    external_names: &'static [&'static str],
}

impl Case {
    fn new(name: &'static str, seed: impl Into<String>, main: impl Into<String>) -> Self {
        Self {
            name,
            seed: seed.into(),
            files: vec![("main.crn", main.into())],
            external_names: &[],
        }
    }

    fn file(mut self, path: &'static str, source: impl Into<String>) -> Self {
        self.files.push((path, source.into()));
        self
    }

    fn external(mut self, names: &'static [&'static str]) -> Self {
        self.external_names = names;
        self
    }

    fn module(self) -> Self {
        self.file("mod/arguments.crn", "arguments { n: String }\n")
            .file(
                "mod/main.crn",
                "let new = mock.test.resource { name = n }\n",
            )
    }

    fn prepare(&self) -> Scenario {
        let scenario = Scenario::new();
        let identifiers = self
            .external_names
            .iter()
            .map(|name| scenario.prepare_external_object(name))
            .collect::<Vec<_>>();
        if !self.seed.is_empty() {
            scenario.write("main.crn", &self.seed);
            assert_success(
                &format!("{}: seed state", self.name),
                &scenario.carina(&["apply", ".", "--auto-approve"]),
            );
        }
        for (path, source) in &self.files {
            let mut source = source.clone();
            for (index, identifier) in identifiers.iter().enumerate() {
                source = source.replace(&format!("@E{}@", index + 1), identifier);
            }
            scenario.write(path, &source);
        }
        scenario
    }
}

fn moved(from: &str, to: &str) -> String {
    format!(
        "moved {{\n  from = mock.test.resource '{from}'\n  to = mock.test.resource '{to}'\n}}\n"
    )
}

fn import(to: &str, identifier: &str) -> String {
    format!("import {{\n  to = mock.test.resource '{to}'\n  id = '{identifier}'\n}}\n")
}

fn missing_move(case: Case, to: &'static str) -> (Case, &'static str, &'static str) {
    (case.file("moved.crn", moved("old", to)), "moved.to", to)
}

fn missing_import(case: Case, to: &'static str) -> (Case, &'static str, &'static str) {
    (
        case.file("import.crn", import(to, "@E1@"))
            .external(&["e1"]),
        "import.to",
        to,
    )
}

fn undeclared_cases() -> Vec<(Case, &'static str, &'static str)> {
    vec![
        missing_move(Case::new("1a", OLD, ""), "new"),
        missing_move(Case::new("1a2", format!("{OLD}{KEEP}"), KEEP), "new"),
        missing_move(Case::new("1b", KEEP, KEEP), "new"),
        missing_move(Case::new("1c2", OLD, OLD), "new"),
        missing_move(Case::new("1d2", format!("{OLD}{NEW_B}"), ""), "new"),
        missing_move(Case::new("1d4", format!("{NEW_B}{KEEP}"), KEEP), "new"),
        missing_move(Case::new("2b", OLD, KNOWN_LIST), "rs[5]"),
        missing_move(Case::new("2b2", OLD, KNOWN_KEYS), "rs.zzz"),
        missing_move(
            Case::new("2f", OLD, DEFERRED_LIST).file("producer.crn", PRODUCER),
            "typo[0]",
        ),
        missing_import(Case::new("5a", KEEP, KEEP), "new"),
        missing_import(Case::new("5a2", "", KNOWN_LIST), "rs[5]"),
        missing_move(Case::new("E3", KEEP, KEEP), "new"),
        missing_move(Case::new("E4", ANONYMOUS_Z, ANONYMOUS_Z), ANONYMOUS_ADDRESS),
        (
            Case::new(
                "E7b",
                "let rs = for x in ['a'] { mock.test.resource { name = x } }\n",
                "let rs = for x in ['a'] { mock.test.resource { name = x } }\n",
            )
            .file(
                "moved.crn",
                format!("{}{}", moved("rs[0]", "rs.a"), moved("rs[1]", "rs.b")),
            ),
            "moved.to",
            "rs.b",
        ),
        missing_move(Case::new("D2", OLD, MODULE_CALL).module(), "c.nope"),
    ]
}

fn assert_undeclared(label: &str, output: &Output, field: &str, address: &str) {
    let text = output_text(output);
    let lower = text.to_ascii_lowercase();
    assert_eq!(output.status.code(), Some(1), "{label}:\n{text}");
    for fragment in [field, &format!("mock.test.resource '{address}'")] {
        assert!(
            text.contains(fragment),
            "{label}: missing {fragment:?}:\n{text}"
        );
    }
    assert!(lower.contains("undeclared"), "{label}:\n{text}");
    assert!(lower.contains("no resource declares"), "{label}:\n{text}");
    assert!(
        lower.contains("delete the block") && lower.contains("declare "),
        "{label}: missing corrective guidance:\n{text}",
    );
    if field == "moved.to" {
        assert!(
            lower.contains("removed") && lower.contains("stop managing"),
            "{label}: missing removed guidance:\n{text}"
        );
    } else {
        assert!(
            !lower.contains("removed"),
            "{label}: import must not recommend removed:\n{text}"
        );
    }
}

fn assert_undeclared_cases(args: &[&str]) {
    for (case, field, address) in undeclared_cases() {
        let scenario = case.prepare();
        let before = fs::read(scenario.project.join("carina.state.json")).ok();
        let output = scenario.carina(args);
        let label = format!("{}: {}", case.name, args.join(" "));
        assert_undeclared(&label, &output, field, address);
        if args[0] == "apply" {
            assert_eq!(
                fs::read(scenario.project.join("carina.state.json")).ok(),
                before,
                "{label}: rejected apply must preserve state",
            );
            if case.name == "1a" {
                assert_eq!(
                    row(&scenario.state(), "old")["current"]["attributes"]["name"],
                    "a",
                    "{label}"
                );
            }
        }
    }
}

#[test]
fn validate_rejects_undeclared_state_block_destinations() {
    assert_undeclared_cases(&["validate", "."]);
}

#[test]
fn plan_rejects_undeclared_state_block_destinations() {
    assert_undeclared_cases(&["plan", "."]);
}

#[test]
fn apply_rejects_undeclared_state_block_destinations_and_preserves_state() {
    assert_undeclared_cases(&["apply", ".", "--auto-approve"]);
}

type DuplicateCase = (Case, &'static str, [(&'static str, usize); 2]);

fn move_and_import(case: Case, target: &'static str, import_file: &'static str) -> DuplicateCase {
    (
        case.file("moved.crn", moved("old", target))
            .file(import_file, import(target, "@E1@"))
            .external(&["e1"]),
        target,
        [("moved.crn", 1), (import_file, 1)],
    )
}

fn two_imports(case: Case, target: &'static str, same_id: bool, split: bool) -> DuplicateCase {
    let first = import(target, "@E1@");
    let second = import(target, if same_id { "@E1@" } else { "@E2@" });
    let case = case.external(if same_id { &["e1"] } else { &["e1", "e2"] });
    if split {
        (
            case.file("import_1.crn", first)
                .file("import_2.crn", second),
            target,
            [("import_1.crn", 1), ("import_2.crn", 1)],
        )
    } else {
        (
            case.file("import.crn", first + &second),
            target,
            [("import.crn", 1), ("import.crn", 5)],
        )
    }
}

fn two_moves(case: Case, target: &'static str) -> DuplicateCase {
    (
        case.file("moved.crn", moved("old", target) + &moved("old2", target)),
        target,
        [("moved.crn", 1), ("moved.crn", 5)],
    )
}

fn duplicate_cases() -> Vec<DuplicateCase> {
    vec![
        move_and_import(Case::new("3a", OLD, NEW), "new", "import.crn"),
        move_and_import(Case::new("3a2", OLD, NEW), "new", "a_import.crn"),
        move_and_import(Case::new("3b", OLD, KNOWN_LIST), "rs[0]", "import.crn"),
        move_and_import(
            Case::new("3c", OLD, DEFERRED_LIST).file("producer.crn", PRODUCER),
            "rs[0]",
            "import.crn",
        ),
        move_and_import(
            Case::new("3d", KEEP, format!("{KEEP}{NEW}")),
            "new",
            "import.crn",
        ),
        two_imports(Case::new("4a", "", NEW), "new", false, false),
        two_imports(Case::new("4b", "", NEW), "new", false, true),
        two_imports(Case::new("4c", "", NEW), "new", true, false),
        two_imports(Case::new("4c2", "", NEW), "new", true, true),
        two_imports(Case::new("4d", NEW, NEW), "new", false, false),
        two_imports(
            Case::new("4e", "", DEFERRED_LIST).file("producer.crn", PRODUCER),
            "rs[0]",
            false,
            false,
        ),
        two_moves(Case::new("5c", format!("{OLD}{OLD2}"), NEW), "new"),
        two_moves(Case::new("5c2", OLD, NEW), "new"),
        two_moves(
            Case::new("5c3", format!("{OLD}{OLD2}"), DEFERRED_LIST).file("producer.crn", PRODUCER),
            "rs[0]",
        ),
    ]
}

fn assert_block_location(label: &str, text: &str, file: &str, first_line: usize) {
    let prefix = format!("{file}:");
    let found = text.match_indices(&prefix).any(|(offset, _)| {
        let digits = text[offset + prefix.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>();
        digits
            .parse::<usize>()
            .is_ok_and(|line| (first_line..first_line + 4).contains(&line))
    });
    assert!(
        found,
        "{label}: missing file:line for {file} block at line {first_line}:\n{text}"
    );
}

fn assert_duplicate_cases(args: &[&str]) {
    for (case, address, locations) in duplicate_cases() {
        let scenario = case.prepare();
        let before = fs::read(scenario.project.join("carina.state.json")).ok();
        let output = scenario.carina(args);
        let text = output_text(&output);
        let lower = text.to_ascii_lowercase();
        let label = format!("{}: {}", case.name, args.join(" "));
        assert_eq!(output.status.code(), Some(1), "{label}:\n{text}");
        for fragment in ["duplicate", "mock.test.resource", address] {
            assert!(
                lower.contains(fragment),
                "{label}: missing {fragment:?}:\n{text}"
            );
        }
        assert!(
            lower.contains("delete one of the blocks"),
            "{label}: missing corrective guidance:\n{text}",
        );
        assert!(
            !lower.contains("undeclared"),
            "{label}: destination is declared:\n{text}"
        );
        for (file, first_line) in locations {
            assert_block_location(&label, &text, file, first_line);
        }
        if args[0] == "apply" {
            assert_eq!(
                fs::read(scenario.project.join("carina.state.json")).ok(),
                before,
                "{label}: rejected apply must preserve state",
            );
        }
    }
}

#[test]
fn validate_rejects_duplicate_state_block_destinations() {
    assert_duplicate_cases(&["validate", "."]);
}

#[test]
fn plan_rejects_duplicate_state_block_destinations() {
    assert_duplicate_cases(&["plan", "."]);
}

#[test]
fn apply_rejects_duplicate_state_block_destinations() {
    assert_duplicate_cases(&["apply", ".", "--auto-approve"]);
}

#[test]
fn declared_state_block_destinations_preserve_plan_apply_and_convergence() {
    let cases = [
        (Case::new("1d3", NEW_B, NEW_B), "new"),
        (Case::new("1e", OLD, NEW), "new"),
        (Case::new("2a", OLD, KNOWN_LIST), "rs[0]"),
        (Case::new("2a2", OLD, KNOWN_KEYS), "rs.a"),
        (
            Case::new("2c", OLD, DEFERRED_LIST).file("producer.crn", PRODUCER),
            "rs[0]",
        ),
        (
            Case::new(
                "2h",
                OLD,
                "for (_, x) in ['a', 'b'] { mock.test.resource { name = x } }\n",
            ),
            ANONYMOUS_ADDRESS,
        ),
        (Case::new("D1", OLD, MODULE_CALL).module(), "c.new"),
        (Case::new("D3", OLD, ANONYMOUS_A), ANONYMOUS_ADDRESS),
    ];
    for (case, target) in cases {
        let case = case.file("moved.crn", moved("old", target));
        let scenario = case.prepare();
        let initial_state = scenario.state();
        let source = if case.name == "1d3" { "new" } else { "old" };
        let original_identifier = identifier(row(&initial_state, source));
        assert_success(
            &format!("{}: validate", case.name),
            &scenario.carina(&["validate", "."]),
        );
        let plan = assert_success(
            &format!("{}: plan", case.name),
            &scenario.carina(&["plan", "."]),
        );
        let expected = if case.name == "1d3" {
            "No changes"
        } else {
            "1 to move"
        };
        assert!(
            plan.contains(expected),
            "{}: missing {expected:?}:\n{plan}",
            case.name
        );
        assert_success(
            &format!("{}: apply", case.name),
            &scenario.carina(&["apply", ".", "--auto-approve"]),
        );
        let state = scenario.state();
        assert_eq!(
            identifier(row(&state, target)),
            original_identifier,
            "{}: {state:#}",
            case.name
        );
        assert!(
            find_row(&state, "old").is_none(),
            "{}: {state:#}",
            case.name
        );
        assert_eq!(
            rows(&state).iter().map(identifier).collect::<BTreeSet<_>>(),
            scenario
                .objects()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            "{}: every provider object must remain managed",
            case.name,
        );
        let plan = assert_success(
            &format!("{}: second plan", case.name),
            &scenario.carina(&["plan", "."]),
        );
        assert!(plan.contains("No changes"), "{}:\n{plan}", case.name);
    }
}

#[test]
fn deferred_destinations_keep_the_existing_apply_time_missing_child_error() {
    for (name, operation, target) in [
        ("2d", Operation::Move, "rs[5]"),
        ("2e", Operation::Move, "rs.a"),
        ("5a3", Operation::Import, "rs[5]"),
    ] {
        let scenario = Scenario::new();
        let original_identifier = scenario.prepare_object(operation);
        let old = match operation {
            Operation::Move => Some(row(&scenario.state(), "old").clone()),
            Operation::Import => None,
        };
        scenario.deferred_loop(LoopShape::Positional);
        scenario.state_op(operation, target, &original_identifier);
        assert_success(
            &format!("{name}: validate"),
            &scenario.carina(&["validate", "."]),
        );
        let plan = assert_success(&format!("{name}: plan"), &scenario.carina(&["plan", "."]));
        assert!(
            plan.contains("rs[*]"),
            "{name}: loop must remain deferred:\n{plan}"
        );
        let output = scenario.carina(&["apply", ".", "--auto-approve"]);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{name}:\n{text}");
        for fragment in ["did not produce child", target, "was not applied"] {
            assert!(
                text.contains(fragment),
                "{name}: missing {fragment:?}:\n{text}"
            );
        }
        assert!(
            !text.to_ascii_lowercase().contains("undeclared"),
            "{name}:\n{text}"
        );
        let state = scenario.state();
        assert!(find_row(&state, target).is_none(), "{name}: {state:#}");
        if let Some(old) = old {
            assert_eq!(
                row(&state, "old"),
                &old,
                "{name}: failed move must preserve its source"
            );
        } else {
            assert!(
                rows(&state)
                    .iter()
                    .all(|row| identifier(row) != original_identifier),
                "{name}: {state:#}"
            );
        }
        assert!(
            scenario.objects().contains_key(&original_identifier),
            "{name}: original object must survive"
        );
    }
}

#[test]
fn unbound_deferred_anonymous_destinations_fail_at_plan_and_apply_before_writes() {
    for operation in [Operation::Move, Operation::Import] {
        let scenario = Scenario::new();
        let old_identifier = scenario.prepare_object(Operation::Move);
        let import_identifier = match operation {
            Operation::Move => old_identifier,
            Operation::Import => scenario.prepare_external_object("external"),
        };
        scenario.producer("producer");
        scenario.write(
            "main.crn",
            "for (_, x) in producer.generated_strings { mock.test.resource { name = x } }\n",
        );
        scenario.state_op(operation, ANONYMOUS_ADDRESS, &import_identifier);
        let before = fs::read(scenario.project.join("carina.state.json")).unwrap();
        let old = row(&scenario.state(), "old").clone();
        let objects = scenario.objects();
        scenario.clear_operations();
        assert_success("2g/5a4: validate", &scenario.carina(&["validate", "."]));
        for args in [
            ["plan", "."].as_slice(),
            ["apply", ".", "--auto-approve"].as_slice(),
        ] {
            let output = scenario.carina(args);
            let text = output_text(&output);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{}: {text}",
                operation.name()
            );
            for fragment in [
                "cannot be confirmed before apply",
                "`let`",
                "`name[index]`",
                "once the list is known",
                ANONYMOUS_ADDRESS,
            ] {
                assert!(text.contains(fragment), "missing {fragment:?}:\n{text}");
            }
            assert_eq!(
                fs::read(scenario.project.join("carina.state.json")).unwrap(),
                before
            );
            assert_eq!(row(&scenario.state(), "old"), &old);
            assert_eq!(
                scenario.objects(),
                objects,
                "rejection must not create an object"
            );
            assert!(scenario.operations().iter().all(|line| {
                !["create ", "update ", "delete "]
                    .iter()
                    .any(|prefix| line.starts_with(*prefix))
            }));
        }
    }
}

#[test]
fn named_instance_state_operations_target_declared_resources_and_deferred_children() {
    for operation in [Operation::Move, Operation::Import] {
        for deferred in [false, true] {
            for mode in [ApplyMode::Live, ApplyMode::SavedPlan] {
                let scenario = Scenario::new();
                scenario.write(
                    "providers.crn",
                    "provider mock {}\nlet second = provider mock {}\n",
                );
                let original_identifier = match operation {
                    Operation::Move => {
                        scenario.write("main.crn", "let old = mock.test.resource { name = 'a' directives { provider = second } }\n");
                        assert_success(
                            "seed named move",
                            &scenario.carina(&["apply", ".", "--auto-approve"]),
                        );
                        identifier(row(&scenario.state(), "old")).to_owned()
                    }
                    Operation::Import => scenario.prepare_external_object("a"),
                };
                let target = if deferred {
                    scenario.producer("producer");
                    scenario.write("main.crn", "let rs = for (_, x) in producer.generated_strings { mock.test.resource { name = x directives { provider = second } } }\n");
                    "rs[0]"
                } else {
                    scenario.write("main.crn", "let new = mock.test.resource { name = 'a' directives { provider = second } }\n");
                    "new"
                };
                scenario.state_op(operation, target, &original_identifier);
                assert_success(
                    "named target validation",
                    &scenario.carina(&["validate", "."]),
                );
                assert_success("named target plan", &scenario.plan(mode, GENERATED_STRINGS));
                scenario.clear_operations();
                assert_success(
                    "named target apply",
                    &scenario.apply(mode, GENERATED_STRINGS),
                );
                let state = scenario.state();
                let target_row = row(&state, target);
                assert_eq!(identifier(target_row), original_identifier);
                assert_eq!(target_row["directives"]["provider_instance"], "second");
                assert!(
                    !scenario
                        .operations()
                        .contains(&format!("create test.resource.{target}"))
                );
                let converged =
                    assert_success("named target convergence", &scenario.carina(&["plan", "."]));
                assert!(converged.contains("No changes."), "{converged}");
            }
        }
    }
}

#[test]
fn moved_deferred_child_rejects_another_provider_instance_before_writes() {
    let scenario = Scenario::new();
    let original_identifier = scenario.prepare_object(Operation::Move);
    scenario.write(
        "providers.crn",
        "provider mock {}\nlet second = provider mock {}\n",
    );
    scenario.producer("producer");
    scenario.write("main.crn", "let rs = for (_, x) in producer.generated_strings { mock.test.resource { name = x directives { provider = second } } }\n");
    scenario.state_op(Operation::Move, "rs[0]", &original_identifier);
    let state_before = fs::read(scenario.project.join("carina.state.json")).unwrap();
    let objects_before = scenario.objects();
    assert_success(
        "provider mismatch validate",
        &scenario.carina(&["validate", "."]),
    );
    for args in [
        ["plan", "."].as_slice(),
        ["apply", ".", "--auto-approve"].as_slice(),
    ] {
        let output = scenario.carina(args);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        for fragment in [
            "cannot move a resource between provider instances",
            "second",
            "<default>",
            "rs[0]",
        ] {
            assert!(text.contains(fragment), "{text}");
        }
        assert_eq!(
            fs::read(scenario.project.join("carina.state.json")).unwrap(),
            state_before
        );
        assert_eq!(scenario.objects(), objects_before);
    }
}

#[test]
fn upstream_export_loop_is_deferred_at_validate_but_rejected_when_known_at_plan() {
    let upstream = Scenario::new();
    upstream.write("main.crn", "let u = mock.test.resource { name = 'u' }\n");
    upstream.write(
        "exports.crn",
        "exports { names: list(String) = ['a', 'b'] }\n",
    );
    assert_success(
        "D5: seed upstream exports",
        &upstream.carina(&["apply", ".", "--auto-approve"]),
    );
    let case = Case::new(
        "D5",
        OLD,
        format!("let up = upstream_state {{ source = '{}' }}\nlet rs = for (_, x) in up.names {{ mock.test.resource {{ name = x }} }}\n", upstream.project.display()),
    ).file("moved.crn", moved("old", "rs[5]"));
    let scenario = case.prepare();
    assert_success("D5: validate", &scenario.carina(&["validate", "."]));
    let before = row(&scenario.state(), "old").clone();
    for args in [
        ["plan", "."].as_slice(),
        ["apply", ".", "--auto-approve"].as_slice(),
    ] {
        let output = scenario.carina(args);
        assert_undeclared(
            &format!("D5: {}", args.join(" ")),
            &output,
            "moved.to",
            "rs[5]",
        );
        assert_eq!(
            row(&scenario.state(), "old"),
            &before,
            "D5: source must remain managed"
        );
    }
}

#[test]
fn inactive_blocks_reject_destinations_absent_from_a_plan_time_loop() {
    let upstream = Scenario::new();
    upstream.write("main.crn", "let u = mock.test.resource { name = 'u' }\n");
    upstream.write(
        "exports.crn",
        "exports { names: list(String) = ['a', 'b'] }\n",
    );
    assert_success(
        "seed upstream exports",
        &upstream.carina(&["apply", ".", "--auto-approve"]),
    );
    for from_upstream in [false, true] {
        for bound in [false, true] {
            for operation in [Operation::Move, Operation::Import] {
                let scenario = Scenario::new();
                let producer = if from_upstream { "" } else { PRODUCER };
                let held = match operation {
                    Operation::Move => "",
                    Operation::Import => "let held = mock.test.resource { name = 'held' }\n",
                };
                scenario.write("main.crn", &format!("{KEEP}{producer}{held}"));
                assert_success(
                    "seed inactive block",
                    &scenario.carina(&["apply", ".", "--auto-approve"]),
                );
                let destination = if bound {
                    "rs[5]"
                } else {
                    "mock_test_resource_deadbeef"
                };
                let mut identifier = String::new();
                if let Operation::Import = operation {
                    let mut state = scenario.state();
                    identifier = state_ops::identifier(row(&state, "held")).to_owned();
                    let held = state["resources"]
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|row| row["identity"] == "held")
                        .unwrap();
                    held["identity"] = destination.into();
                    fs::write(
                        scenario.project.join("carina.state.json"),
                        serde_json::to_vec_pretty(&state).unwrap(),
                    )
                    .unwrap();
                }
                let source = if from_upstream {
                    format!(
                        "let up = upstream_state {{ source = '{}' }}\n",
                        upstream.project.display()
                    )
                } else {
                    PRODUCER.to_owned()
                };
                let list = if from_upstream {
                    "up.names"
                } else {
                    "producer.generated_strings"
                };
                let binding = if bound { "let rs = " } else { "" };
                scenario.write("main.crn", &format!("{KEEP}{source}{binding}for (_, x) in {list} {{ mock.test.resource {{ name = x }} }}\n"));
                scenario.state_op(operation, destination, &identifier);
                assert_success(
                    "inactive block validate",
                    &scenario.carina(&["validate", "."]),
                );
                let before = fs::read(scenario.project.join("carina.state.json")).unwrap();
                let objects = scenario.objects();
                scenario.clear_operations();
                for args in [
                    ["plan", "."].as_slice(),
                    ["apply", ".", "--auto-approve"].as_slice(),
                ] {
                    let output = scenario.carina(args);
                    let field = match operation {
                        Operation::Move => "moved.to",
                        Operation::Import => "import.to",
                    };
                    assert_undeclared(
                        &format!(
                            "upstream={from_upstream}, bound={bound}, {}",
                            operation.name()
                        ),
                        &output,
                        field,
                        destination,
                    );
                    assert_eq!(
                        fs::read(scenario.project.join("carina.state.json")).unwrap(),
                        before
                    );
                    assert_eq!(scenario.objects(), objects);
                }
            }
        }
    }
}

#[test]
fn anonymous_uncertainty_requires_the_right_stem_and_module_at_validate() {
    for in_module in [false, true] {
        let correct = if in_module {
            "child.mock_test_resource_deadbeef"
        } else {
            "mock_test_resource_deadbeef"
        };
        for (destination, undeclared) in [
            ("foo_deadbeef", true),
            ("nomodule.mock_test_resource_deadbeef", true),
            (correct, false),
        ] {
            let scenario = Scenario::new();
            if in_module {
                scenario.write("mod/arguments.crn", "arguments { n: String }\n");
                scenario.write("mod/main.crn", "let producer = mock.test.deferred_source { name = n }\nfor (_, x) in producer.generated_strings { mock.test.resource { name = x } }\n");
                scenario.write(
                    "main.crn",
                    "let m = use { source = './mod' }\nlet child = m { n = 'p' }\n",
                );
            } else {
                scenario.write("main.crn", &format!("{PRODUCER}for (_, x) in producer.generated_strings {{ mock.test.resource {{ name = x }} }}\n"));
            }
            scenario.state_op(Operation::Move, destination, "");
            let output = scenario.carina(&["validate", "."]);
            if undeclared {
                assert_undeclared(
                    "invalid anonymous stem/scope",
                    &output,
                    "moved.to",
                    destination,
                );
            } else {
                assert_success(
                    "matching anonymous stem/scope remains undetermined",
                    &output,
                );
            }
        }
    }
}

#[test]
fn state_dependent_source_conflicts_stay_at_plan_time() {
    let cases = [
        (
            Case::new("1c", OLD, format!("{OLD}{NEW}")).file("moved.crn", moved("old", "new")),
            "collides with a desired resource",
        ),
        (
            Case::new("1d", format!("{OLD}{NEW_B}"), NEW_B).file("moved.crn", moved("old", "new")),
            "would overwrite an existing state entry",
        ),
        (
            Case::new("5b", OLD, NEW)
                .file("moved.crn", moved("old", "new"))
                .file(
                    "removed.crn",
                    "removed { from = mock.test.resource 'old' }\n",
                ),
            "source state is not loaded",
        ),
        (
            Case::new(
                "5d",
                OLD,
                format!("{NEW}let new2 = mock.test.resource {{ name = 'a' }}\n"),
            )
            .file("moved.crn", moved("old", "new") + &moved("old", "new2")),
            "source state is not loaded",
        ),
    ];
    for (case, expected) in cases {
        let scenario = case.prepare();
        assert_success(
            &format!("{}: validate", case.name),
            &scenario.carina(&["validate", "."]),
        );
        let output = scenario.carina(&["plan", "."]);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{}:\n{text}", case.name);
        assert!(
            text.contains(expected),
            "{}: missing {expected:?}:\n{text}",
            case.name
        );
        for unexpected in ["undeclared", "duplicate"] {
            assert!(
                !text.to_ascii_lowercase().contains(unexpected),
                "{}: conflict must retain its plan-time error:\n{text}",
                case.name
            );
        }
    }
}

#[test]
fn unavailable_anonymous_schema_reports_only_the_existing_provider_error() {
    let scenario = Case::new("D7", OLD, "awscc.ec2.Vpc { cidr_block = '10.0.0.0/16' }\n")
        .file("providers.crn", "provider mock {}\nprovider awscc { source = 'file:///definitely-missing/broken.wasm' }\n")
        .file("moved.crn", "moved { from = awscc.ec2.Vpc 'old' to = awscc.ec2.Vpc 'awscc_ec2_vpc_0123456789abcdef' }\n")
        .prepare();
    for args in [
        ["validate", "."].as_slice(),
        ["plan", "."].as_slice(),
        ["apply", ".", "--auto-approve"].as_slice(),
    ] {
        let output = scenario.carina(args);
        let text = output_text(&output);
        assert_eq!(
            output.status.code(),
            Some(1),
            "D7: {}:\n{text}",
            args.join(" ")
        );
        assert!(
            text.contains("Provider 'awscc' not installed"),
            "D7:\n{text}"
        );
        for unexpected in ["undeclared", "no resource declares"] {
            assert!(
                !text.to_ascii_lowercase().contains(unexpected),
                "D7: schema is unavailable:\n{text}"
            );
        }
    }
}

#[test]
fn legacy_loop_destinations_do_not_also_report_undeclared() {
    for operation in [Operation::Move, Operation::Import] {
        let scenario = Scenario::new();
        scenario.write(
            "main.crn",
            "for (_, x) in ['a'] { mock.test.resource { name = x } }\n",
        );
        scenario.state_op(operation, "_for0[0]", "resource-existing");
        for args in [
            ["validate", "."].as_slice(),
            ["plan", "."].as_slice(),
            ["apply", ".", "--auto-approve"].as_slice(),
        ] {
            let output = scenario.carina(args);
            let text = output_text(&output);
            let label = format!("legacy {}: {}", operation.name(), args.join(" "));
            assert_eq!(output.status.code(), Some(1), "{label}:\n{text}");
            assert_eq!(
                text.matches("is a legacy synthetic loop address and cannot be a destination")
                    .count(),
                1,
                "{label}:\n{text}"
            );
            for unexpected in ["undeclared", "no resource declares"] {
                assert!(
                    !text.to_ascii_lowercase().contains(unexpected),
                    "{label}:\n{text}"
                );
            }
        }
    }
}

#[test]
fn destroy_and_state_refresh_ignore_undeclared_and_duplicate_destinations() {
    let cases = [
        missing_move(Case::new("recovery: undeclared moved", OLD, ""), "new").0,
        missing_import(Case::new("recovery: undeclared import", KEEP, KEEP), "new").0,
        move_and_import(
            Case::new("recovery: moved and import", OLD, NEW),
            "new",
            "import.crn",
        )
        .0,
        two_imports(Case::new("recovery: imports", NEW, NEW), "new", false, true).0,
        two_moves(
            Case::new("recovery: moves", format!("{OLD}{OLD2}"), NEW),
            "new",
        )
        .0,
        move_and_import(
            Case::new("recovery: deferred child", OLD, DEFERRED_LIST)
                .file("producer.crn", PRODUCER),
            "rs[0]",
            "import.crn",
        )
        .0,
    ];
    for case in cases {
        for args in [
            ["destroy", ".", "--auto-approve"].as_slice(),
            ["state", "refresh", "."].as_slice(),
        ] {
            let scenario = case.prepare();
            let before = scenario.state();
            let objects_before = scenario.objects();
            let label = format!("{}: {}", case.name, args.join(" "));
            assert_success(&label, &scenario.carina(args));
            let state = scenario.state();
            if args[0] == "destroy" {
                assert!(rows(&state).is_empty(), "{label}: {state:#}");
                let mut expected_objects = objects_before;
                for row in rows(&before) {
                    expected_objects.remove(identifier(row));
                }
                assert_eq!(scenario.objects(), expected_objects, "{label}");
            } else {
                let identities = |state: &serde_json::Value| {
                    rows(state)
                        .iter()
                        .map(|row| {
                            (
                                row["identity"].as_str().unwrap().to_owned(),
                                identifier(row).to_owned(),
                            )
                        })
                        .collect::<BTreeSet<_>>()
                };
                assert_eq!(identities(&state), identities(&before), "{label}");
                assert_eq!(scenario.objects(), objects_before, "{label}");
            }
        }
    }
}
