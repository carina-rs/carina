use std::fs;
use std::process::Output;

#[path = "support/state_ops.rs"]
mod state_ops;
use state_ops::*;

const OLD: &str = "m_f9f0867ed1984a79";
const NEW: &str = "m_5ed0a43f43d0027a";
const ARGUMENTS: &str = "arguments {\n  n: String\n  c: String\n}\n";

struct Config {
    main: String,
    files: Vec<(&'static str, String)>,
}

impl Config {
    fn new(main: String, body: String) -> Self {
        Self {
            main,
            files: vec![("mod/main.crn", body)],
        }
    }

    fn write(&self, scenario: &Scenario) {
        scenario.write("main.crn", &self.main);
        for (path, source) in &self.files {
            scenario.write(path, source);
        }
    }
}

struct Case {
    number: u8,
    before: Config,
    after: Config,
    counts: Option<[usize; 4]>,
}

fn resource(binding: &str, name: &str) -> String {
    format!("let {binding} = mock.test.resource {{\n  name = {name}\n  comment = c\n}}\n")
}

fn call(name: &str, comment: &str, binding: &str) -> String {
    format!(
        "let m = use {{ source = './mod' }}\n\n{binding}m {{\n  n = '{name}'\n  c = '{comment}'\n}}\n"
    )
}

fn resource_loop(binding: &str) -> String {
    format!(
        "let {binding} = for x in ['p', 'q'] {{\n  mock.test.resource {{\n    name = \"${{n}}-${{x}}\"\n    comment = c\n  }}\n}}\n"
    )
}

fn cases() -> Vec<Case> {
    let first = resource("first", "n");
    let second = resource("second", "n");
    let stay = resource("stay", "\"${n}-stay\"");
    let stays = stay.clone() + &resource("stay2", "\"${n}-stay2\"");
    let ambiguous_before = resource("f1", "n") + &resource("f2", "n");
    let ambiguous_after = resource("s1", "n") + &resource("s2", "n");
    let rows = [
        (
            1,
            first.clone(),
            second.clone(),
            "y",
            "",
            Some([0, 1, 0, 1]),
        ),
        (
            2,
            first.clone(),
            second.clone(),
            "x",
            "",
            Some([0, 0, 0, 1]),
        ),
        (
            3,
            first.clone(),
            second.clone(),
            "y",
            "let i = ",
            Some([0, 1, 0, 1]),
        ),
        (
            4,
            resource("f1", "\"${n}-1\"") + &resource("f2", "\"${n}-2\""),
            resource("s1", "\"${n}-1\"") + &resource("s2", "\"${n}-2\""),
            "y",
            "",
            Some([0, 2, 0, 2]),
        ),
        (
            5,
            first.clone() + &stay,
            second.clone() + &stay,
            "y",
            "",
            Some([0, 2, 0, 2]),
        ),
        (
            6,
            first.clone() + &stays,
            second.clone() + &stays,
            "y",
            "",
            Some([0, 3, 0, 3]),
        ),
        (
            7,
            first.clone() + &stay,
            second.clone() + &stay,
            "x",
            "",
            Some([0, 0, 0, 1]),
        ),
        (
            8,
            first.clone() + &resource_loop("rs"),
            second.clone() + &resource_loop("rs"),
            "y",
            "",
            Some([0, 3, 0, 3]),
        ),
        (
            9,
            resource_loop("rs") + &stay,
            resource_loop("ts") + &stay,
            "y",
            "",
            Some([0, 3, 0, 3]),
        ),
        (
            10,
            ambiguous_before.clone(),
            ambiguous_after.clone(),
            "y",
            "",
            None,
        ),
        (
            11,
            ambiguous_before + &resource("g1", "\"${n}-g\"") + &stay,
            ambiguous_after + &resource("h1", "\"${n}-g\"") + &stay,
            "y",
            "",
            Some([2, 2, 2, 2]),
        ),
        (
            12,
            first.clone() + &stay.replace("let stay = ", ""),
            second.clone() + &stay.replace("let stay = ", ""),
            "y",
            "",
            Some([0, 2, 0, 2]),
        ),
        (
            13,
            first.clone() + &stay,
            second.clone() + &stay + &resource("extra", "\"${n}-extra\""),
            "y",
            "",
            Some([1, 2, 0, 2]),
        ),
        (
            14,
            first.clone() + &stay + &resource("gone", "\"${n}-gone\""),
            second.clone() + &stay,
            "y",
            "",
            Some([0, 2, 1, 2]),
        ),
    ];
    let mut cases = rows
        .into_iter()
        .map(|(number, before, after, comment, binding, counts)| Case {
            number,
            before: Config::new(call("a", "x", binding), before),
            after: Config::new(call("a", comment, binding), after),
            counts,
        })
        .collect::<Vec<_>>();
    for (number, binding) in [(15, "let i = "), (16, "")] {
        let nested = |comment, body| Config {
            main: call("a", comment, ""),
            files: vec![
                (
                    "mod/main.crn",
                    format!(
                        "let inner = use {{ source = '../inner' }}\n{binding}inner {{ n = n c = c }}\n"
                    ),
                ),
                ("inner/arguments.crn", ARGUMENTS.into()),
                ("inner/main.crn", body),
            ],
        };
        cases.push(Case {
            number,
            before: nested("x", first.clone()),
            after: nested("y", second.clone()),
            counts: Some([0, 1, 0, 1]),
        });
    }
    let two_calls = |c1: &str, c2: &str| {
        call("a", c1, "") + &format!("\nm {{ n = 'b-long-other-name' c = '{c2}' }}\n")
    };
    for (number, c2, counts) in [(17, "z", [0, 2, 0, 3]), (18, "w", [0, 4, 0, 4])] {
        cases.push(Case {
            number,
            before: Config::new(two_calls("x", "z"), first.clone() + &stay),
            after: Config::new(two_calls("y", c2), second.clone() + &stay),
            counts: Some(counts),
        });
    }
    let root_resource =
        |binding: &str, name: &str| resource(binding, name).replace("comment = c", "comment = 'x'");
    cases.push(Case {
        number: 19,
        before: Config::new(call("a", "x", ""), first.clone() + &stay),
        after: Config::new(
            call("a", "y", "") + &root_resource("second", "'a'"),
            stay.clone(),
        ),
        counts: Some([0, 1, 0, 2]),
    });
    cases.push(Case {
        number: 20,
        before: Config::new(
            call("a", "x", "") + &root_resource("first", "'a'"),
            stay.clone(),
        ),
        after: Config::new(call("a", "y", ""), second.clone() + &stay),
        counts: Some([0, 2, 0, 1]),
    });
    let loop_call = |comment: &str| {
        format!(
            "let m = use {{ source = './mod' }}\nfor k in ['a', 'bbbbbbbbbbbb'] {{\n  m {{ n = k c = '{comment}' }}\n}}\n"
        )
    };
    cases.push(Case {
        number: 21,
        before: Config::new(loop_call("x"), first.clone() + &stay),
        after: Config::new(loop_call("y"), second.clone() + &stay),
        counts: Some([0, 4, 0, 4]),
    });
    cases.push(Case {
        number: 22,
        before: Config::new(
            call("a", "x", "") + &root_resource("outside", "'z'"),
            first + &stay,
        ),
        after: Config::new(
            call("a", "y", ""),
            second + &resource("inside", "'z'") + &stay,
        ),
        counts: Some([0, 3, 0, 3]),
    });
    cases
}

fn prepare(case: &Case) -> Scenario {
    let scenario = Scenario::new();
    scenario.write("mod/arguments.crn", ARGUMENTS);
    case.before.write(&scenario);
    assert_success(
        "seed possible-move case",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    case.after.write(&scenario);
    scenario
}

fn warning(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(0), "{}", output_text(output));
    String::from_utf8(output.stderr.clone()).expect("UTF-8 warnings")
}

fn printed_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut lines = text.split_inclusive('\n');
    while let Some(line) = lines.next() {
        if line != "  moved {\n" {
            continue;
        }
        let mut pasted = line.strip_prefix("  ").unwrap().to_owned();
        loop {
            let line = lines.next().expect("complete printed moved block");
            pasted.push_str(line.strip_prefix("  ").expect("indented moved block"));
            if line.trim_end() == "  }" {
                break;
            }
        }
        blocks.push(pasted);
    }
    blocks
}

fn paste_printed_blocks(scenario: &Scenario, text: &str) -> usize {
    let blocks = printed_blocks(text);
    assert!(!blocks.is_empty(), "no printed blocks:\n{text}");
    scenario.write("moved.crn", &blocks.join("\n"));
    blocks.len()
}

fn pair_warning(from: &str, created: &str) -> String {
    format!(
        "Warning: this plan destroys mock.test.resource '{from}' and creates mock.test.resource '{created}', whose configured create-only values match. If they are the same resource, add this block to keep it instead of replacing it:\n\n  moved {{\n    from = mock.test.resource '{from}'\n    to   = mock.test.resource '{created}'\n  }}\n"
    )
}

fn pair_warning_to(from: &str, created: &str, to: &str) -> String {
    pair_warning(from, created).replace(
        &format!("    to   = mock.test.resource '{created}'"),
        &format!("    to   = mock.test.resource '{to}'"),
    )
}

fn uncertain_warning(recorded: &[&str], dir: &std::path::Path) -> String {
    let command = carina_core::hint::ProjectCommand::new("plan", dir);
    let calls = recorded
        .iter()
        .map(|prefix| format!("  - '{prefix}'\n"))
        .collect::<String>();
    format!(
        "Warning: more than one call to the same module was changed, added or removed, so Carina cannot tell which call the other resources of these recorded module calls belong to:\n{calls}If you add the moved blocks above, Carina no longer matches those resources to state automatically. Before applying, run `{command}` again and add the blocks it prints, until it prints no new block. Resources that still have no block are destroyed and created again.\n"
    )
}

fn assert_identifiers_kept<'a>(
    before: impl IntoIterator<Item = &'a serde_json::Value>,
    after: &serde_json::Value,
    label: &str,
) {
    for old in before {
        assert!(
            rows(after)
                .iter()
                .any(|new| identifier(new) == identifier(old)),
            "{label}: lost identifier {} from {}",
            identifier(old),
            old["identity"]
        );
    }
}

fn apply_moves(scenario: &Scenario, label: &str) -> serde_json::Value {
    assert_success(
        &format!("{label}: apply moves"),
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    let next = assert_success(
        &format!("{label}: plan after moves"),
        &scenario.carina(&["plan", "."]),
    );
    assert!(next.contains("No changes."), "{label}:\n{next}");
    scenario.state()
}

fn expected_warning(number: u8) -> Option<String> {
    match number {
        2 | 7 => Some(pair_warning(
            &format!("{OLD}.first"),
            &format!("{OLD}.second"),
        )),
        3 => Some(pair_warning("i.first", "i.second")),
        5 => Some(format!(
            "Warning: this plan destroys mock.test.resource '{OLD}.first' and creates mock.test.resource '{OLD}.second', whose configured create-only values match. If they are the same resource, add this block to keep it instead of replacing it:\n\n  moved {{\n    from = mock.test.resource '{OLD}.first'\n    to   = mock.test.resource '{NEW}.second'\n  }}\n\nWarning: the module call recorded in state as '{OLD}' now has the address '{NEW}' because its arguments changed. If you add a moved block suggested above for this module call, Carina no longer matches the call's other resources to state automatically. Add these blocks too to keep that match; without them, those resources are destroyed and created again:\n\n  moved {{\n    from = mock.test.resource '{OLD}.stay'\n    to   = mock.test.resource '{NEW}.stay'\n  }}\n"
        )),
        10 => Some(format!(
            "Warning: the following destroyed and created resources have matching create-only values, but Carina cannot tell which pairs belong together:\nDestroyed:\n  - mock.test.resource '{OLD}.f1'\n  - mock.test.resource '{OLD}.f2'\nCreated:\n  - mock.test.resource '{OLD}.s1'\n  - mock.test.resource '{OLD}.s2'\nAdd a moved block for each pair that is the same resource to keep those resources.\n"
        )),
        18 => Some(
            pair_warning_to(
                "m_be586f3144fb4314.first",
                "m_be586f3144fb4314.second",
                "m_7640ce3740791111.second",
            ) + "\n"
                + &pair_warning_to(
                    &format!("{OLD}.first"),
                    &format!("{OLD}.second"),
                    &format!("{NEW}.second"),
                )
                + "\n"
                + &uncertain_warning(&["m_be586f3144fb4314", OLD], std::path::Path::new(".")),
        ),
        20 => Some(pair_warning("first", &format!("{OLD}.second"))),
        _ => None,
    }
}

fn round_trip(case: &Case) {
    let scenario = prepare(case);
    let before = scenario.state();
    let state = fs::read(scenario.project.join("carina.state.json")).unwrap();
    let printed = warning(&scenario.carina(&["plan", "."]));
    if let Some(expected) = expected_warning(case.number) {
        assert_eq!(printed, expected, "case {:02}", case.number);
    }
    assert_eq!(
        warning(&scenario.carina(&["apply", "."])),
        printed,
        "case {:02}: live apply warning",
        case.number
    );
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).unwrap(),
        state,
        "case {:02}: cancelled apply changed state",
        case.number
    );
    let Some([add, change, destroy, moves]) = case.counts else {
        assert!(
            !printed.contains("  moved {"),
            "case {:02}:\n{printed}",
            case.number
        );
        return;
    };
    let plan = if matches!(case.number, 18 | 21) {
        assert_eq!(
            printed_blocks(&printed).len(),
            2,
            "case {:02}: only renamed resources",
            case.number
        );
        assert!(
            printed.contains("more than one call to the same module was changed, added or removed"),
            "case {:02}:\n{printed}",
            case.number
        );
        iterate_printed_moves(
            &scenario,
            &format!("case {:02}", case.number),
            |round, _, warning, _| {
                if round == 0 {
                    assert_eq!(warning, printed);
                }
            },
        )
    } else {
        assert_eq!(
            paste_printed_blocks(&scenario, &printed),
            moves,
            "case {:02}: printed block count",
            case.number
        );
        assert_success("plan pasted warnings", &scenario.carina(&["plan", "."]))
    };
    let expected =
        format!("Plan: {add} to add, {change} to change, {destroy} to destroy, {moves} to move.");
    assert_eq!(
        plan.lines().find(|line| line.starts_with("Plan:")),
        Some(expected.as_str()),
        "case {:02}:\n{plan}",
        case.number
    );
    let after = apply_moves(&scenario, &format!("case {:02}", case.number));
    if matches!(case.number, 18 | 21) {
        assert_identifiers_kept(rows(&before), &after, &format!("case {:02}", case.number));
    }
}

fn run_pasteable_cases(shard: usize) {
    let mut ran = 0;
    for (index, case) in cases().into_iter().enumerate() {
        if index % 4 != shard {
            continue;
        }
        round_trip(&case);
        ran += 1;
    }
    assert!(ran > 0, "shard {shard} ran no cases");
}

#[test]
fn possible_move_warnings_are_pasteable_shard_0() {
    run_pasteable_cases(0);
}

#[test]
fn possible_move_warnings_are_pasteable_shard_1() {
    run_pasteable_cases(1);
}

#[test]
fn possible_move_warnings_are_pasteable_shard_2() {
    run_pasteable_cases(2);
}

#[test]
fn possible_move_warnings_are_pasteable_shard_3() {
    run_pasteable_cases(3);
}

#[test]
fn saved_plan_warns_without_guessing_an_anonymous_module_destination() {
    let mut cases = cases()
        .into_iter()
        .filter(|case| [3, 5, 20, 22].contains(&case.number))
        .collect::<Vec<_>>();
    cases.push(Case {
        number: 0,
        before: Config::new(
            "let first = mock.test.resource { name = 'a' }\n".into(),
            String::new(),
        ),
        after: Config::new(
            "let second = mock.test.resource { name = 'a' }\n".into(),
            String::new(),
        ),
        counts: None,
    });
    for case in cases {
        let scenario = prepare(&case);
        let state = fs::read(scenario.project.join("carina.state.json")).unwrap();
        assert_success(
            "save possible-move plan",
            &scenario.carina(&["plan", ".", "--out", "p.json"]),
        );
        let printed = warning(&scenario.carina(&["apply", "p.json"]));
        let expected = if [5, 22].contains(&case.number) {
            assert!(!printed.contains("moved {"), "{printed}");
            let plan = read_json(&scenario.project.join("p.json"));
            let source_dir = std::path::Path::new(plan["source_path"].as_str().unwrap());
            let command = carina_core::hint::ProjectCommand::new("plan", source_dir);
            let mut pairs = vec![(format!("{OLD}.first"), format!("{OLD}.second"))];
            if case.number == 22 {
                pairs.push(("outside".into(), format!("{OLD}.inside")));
            }
            pairs.into_iter().map(|(from, created)| format!(
                "Warning: this plan destroys mock.test.resource '{from}' and creates mock.test.resource '{created}', whose configured create-only values match. If they are the same resource, run `{command}` and add the moved blocks it prints to keep it instead of replacing it. A saved plan does not record the current address of a module called without `let`.\n"
            )).collect::<Vec<_>>().join("\n")
        } else if case.number == 3 {
            pair_warning("i.first", "i.second")
        } else if case.number == 20 {
            expected_warning(20).unwrap()
        } else {
            pair_warning("first", "second")
        };
        assert_eq!(printed, expected, "saved case {:02}", case.number);
        assert_eq!(
            fs::read(scenario.project.join("carina.state.json")).unwrap(),
            state
        );
    }
}

fn iterate_printed_moves(
    scenario: &Scenario,
    label: &str,
    mut inspect: impl FnMut(usize, &str, &str, &[String]),
) -> String {
    let mut pasted = Vec::new();
    for round in 0..5 {
        let output = scenario.carina(&["plan", "."]);
        let text = assert_success(&format!("{label}, round {round}"), &output);
        let printed = warning(&output);
        let blocks = printed_blocks(&printed);
        inspect(round, &text, &printed, &blocks);
        if blocks.is_empty() {
            return text;
        }
        assert!(
            blocks.iter().all(|block| !pasted.contains(block)),
            "{label}: repeated block in round {round}"
        );
        pasted.extend(blocks);
        scenario.write("moved.crn", &pasted.join("\n"));
    }
    panic!("{label}: suggestions did not end within five rounds")
}

#[test]
fn declarations_sharing_a_recorded_instance_keep_their_own_destinations() {
    let stay = resource("stay", "\"${n}-stay\"").replace("let stay = ", "");
    let loop_body = |binding| {
        format!(
            "let {binding} = for x in [n] {{\n  mock.test.resource {{\n    name = \"${{n}}-r\"\n    comment = c\n  }}\n}}\n"
        )
    };
    for (form, before_body, after_body, extra) in [
        (
            "t14 companion",
            resource("first", "n") + &stay,
            stay,
            resource("o0", "'east'").replace("comment = c", "comment = '30'"),
        ),
        ("t15 pair", loop_body("rs"), loop_body("ts"), String::new()),
    ] {
        for reversed in [false, true] {
            let label = format!("{form}, reversed={reversed}");
            let calls = if reversed {
                call("west", "30", "") + "m { n = 'east' c = 'v2' }\n"
            } else {
                call("east", "v2", "") + "m { n = 'west' c = '30' }\n"
            };
            let scenario = prepare(&Case {
                number: if form.starts_with("t14") { 26 } else { 27 },
                before: Config::new(call("east", "30", ""), before_body.clone()),
                after: Config::new(calls + &extra, after_body.clone()),
                counts: None,
            });
            let before = scenario.state();
            let final_plan = iterate_printed_moves(
                &scenario,
                &label,
                |round, _, printed, blocks| {
                    if round == 0 {
                        assert!(
                            !printed.contains("because its arguments changed"),
                            "{label}:\n{printed}"
                        );
                        if form.starts_with("t14") {
                            assert_eq!(blocks.len(), 1, "{label}: only the renamed resource");
                            assert!(printed.contains("more than one call to the same module was changed, added or removed"), "{label}:\n{printed}");
                        } else {
                            assert_eq!(blocks.len(), 1, "{label}: the renamed loop child");
                            assert!(
                                !printed.contains("more than one call"),
                                "{label}: no untouched row needs guidance:\n{printed}"
                            );
                        }
                    }
                },
            );
            assert!(
                final_plan.contains("0 to destroy"),
                "{label}:\n{final_plan}"
            );
            let after = apply_moves(&scenario, &label);
            assert_identifiers_kept(rows(&before), &after, &label);
        }
    }
}

#[test]
fn wrongly_rematched_calls_converge_after_replanning() {
    let two = |dev: &str, prod: &str| {
        call("dev", dev, "") + &format!("m {{ n = 'prod' c = '{prod}' }}\n")
    };
    let stay = resource("stay", "\"${n}-stay\"");
    for (form, body, extra, counts) in [
        (
            "A",
            resource("second", "n") + &stay,
            String::new(),
            [0, 4, 0, 4],
        ),
        (
            "B",
            stay.clone(),
            resource("second", "'prod'").replace("comment = c", "comment = 'v2'"),
            [0, 2, 1, 3],
        ),
    ] {
        let case = Case {
            number: if form == "A" { 24 } else { 25 },
            before: Config::new(two("v1", "v2"), resource("first", "n") + &stay),
            after: Config::new(two("v2", "v3") + &extra, body),
            counts: Some(counts),
        };
        let scenario = prepare(&case);
        let text = iterate_printed_moves(
            &scenario,
            &format!("form {form}"),
            |round, text, printed, blocks| {
                if round == 0 {
                    assert!(text.contains("must be replaced"), "form {form}:\n{text}");
                    assert!(
                        !blocks.iter().any(|block| block
                            .lines()
                            .any(|line| line.starts_with("  from = ") && line.ends_with(".stay'"))),
                        "form {form}:\n{printed}"
                    );
                    assert!(
                        printed.contains(
                            "more than one call to the same module was changed, added or removed"
                        ),
                        "form {form}:\n{printed}"
                    );
                    assert!(
                        !printed.contains("already replaces"),
                        "form {form}:\n{printed}"
                    );
                    if form == "B" {
                        let old = "m_de5cf619d9db89f8";
                        let command = carina_core::hint::ProjectCommand::new(
                            "plan",
                            std::path::Path::new("."),
                        );
                        let expected = pair_warning(&format!("{old}.first"), "second")
                            + "\n"
                            + &uncertain_warning(&[old], std::path::Path::new("."));
                        assert_eq!(printed, expected, "form B: first warning");
                        let explicit_dir = scenario.project.join(".");
                        let argument = explicit_dir.to_str().unwrap();
                        let explicit_command =
                            carina_core::hint::ProjectCommand::new("plan", &explicit_dir);
                        let explicit_warning = warning(&scenario.carina(&["plan", argument]));
                        assert_eq!(
                            explicit_warning,
                            printed
                                .replace(&format!("`{command}`"), &format!("`{explicit_command}`"))
                        );
                        assert_eq!(
                            warning(&scenario.carina(&["apply", argument])),
                            explicit_warning
                        );
                    }
                }
            },
        );
        let [add, change, destroy, moves] = counts;
        let expected = format!(
            "Plan: {add} to add, {change} to change, {destroy} to destroy, {moves} to move."
        );
        assert_eq!(
            text.lines().find(|line| line.starts_with("Plan:")),
            Some(expected.as_str()),
            "form {form}:\n{text}"
        );
        assert_success(
            &format!("form {form}: apply accumulated blocks"),
            &scenario.carina(&["apply", ".", "--auto-approve"]),
        );
        let next = assert_success(
            &format!("form {form}: plan after moves"),
            &scenario.carina(&["plan", "."]),
        );
        assert!(next.contains("No changes."), "form {form}:\n{next}");
    }
}

fn module_prefix(source: &str) -> String {
    let context =
        carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let parsed =
        carina_core::parser::parse_file(source, std::path::Path::new("main.crn"), &context)
            .unwrap();
    carina_core::module_resolver::instance_prefix_for_call(&parsed.module_calls[0])
}

#[test]
fn concrete_renames_and_updates_survive_overlapping_unknown_templates() {
    let dev = |comment| format!("m {{ n = 'dev' c = '{comment}' l = ['g1', 'g2'] }}\n");
    let main = |calls: String| "let m = use { source = './mod' }\n".to_owned() + &calls;
    let body = |binding, first| {
        let loop_body = format!(
            "let {binding} = for (_, x) in l {{ mock.test.resource {{ name = \"${{n}}-${{x}}\" comment = c }} }}\n"
        );
        let stay = resource("stay", "\"${n}-stay\"").replace("let stay = ", "");
        (if first {
            resource("first", "n")
        } else {
            String::new()
        }) + &loop_body
            + &stay
    };
    for (label, rename_loop) in [("F2 rename", true), ("F3 update", false)] {
        let scenario = Scenario::new();
        scenario.write(
            "mod/arguments.crn",
            "arguments { n: String c: String l: list(String) }\n",
        );
        scenario.producer("p");
        let initial = main(dev("v2"));
        let old = module_prefix(&initial);
        scenario.write("main.crn", &initial);
        scenario.write("mod/main.crn", &body("rs", !rename_loop));
        assert_success(label, &scenario.carina(&["apply", ".", "--auto-approve"]));
        let before = scenario.state();
        scenario.producer("q");
        let current = module_prefix(&main(dev("v1")));
        let mut after =
            main(dev("v1") + "m { n = 'prod' c = 'v4' l = producer.generated_strings }\n");
        if !rename_loop {
            after += "let second = mock.test.resource { name = 'dev' comment = 'v2' }\n";
        }
        scenario.write("main.crn", &after);
        scenario.write(
            "mod/main.crn",
            &body(if rename_loop { "ts" } else { "rs" }, false),
        );
        iterate_printed_moves(&scenario, label, |round, plan, printed, blocks| {
            if round != 0 {
                return;
            }
            assert!(
                printed.contains(
                    "more than one call to the same module was changed, added or removed"
                ),
                "{label}:\n{printed}"
            );
            assert!(!printed.contains("already replaces"), "{label}:\n{printed}");
            assert_eq!(
                warning(&scenario.carina(&["apply", "."])),
                printed,
                "{label}: live apply warning"
            );
            assert_eq!(
                scenario.state(),
                before,
                "{label}: cancelled apply changed state"
            );
            if rename_loop {
                assert_eq!(blocks.len(), 2, "{label}: concrete rename blocks");
                for index in 0..2 {
                    assert!(
                        blocks.iter().any(|block| block
                            .contains(&format!("from = mock.test.resource '{old}.rs[{index}]'"))
                            && block.contains(&format!(
                                "to   = mock.test.resource '{current}.ts[{index}]'"
                            ))),
                        "{label}: missing rename {index}:\n{printed}"
                    );
                }
            } else {
                for index in 0..2 {
                    assert!(
                        plan.contains(&format!("~ mock.test.resource {old}.rs[{index}]")),
                        "{label}: loop child must be updated:\n{plan}"
                    );
                }
                assert!(
                    !blocks.iter().any(|block| block.contains(".rs[")),
                    "{label}: no loop companions in the first round:\n{printed}"
                );
            }
        });
        let after = apply_moves(&scenario, label);
        assert_identifiers_kept(
            rows(&before).iter().filter(|row| {
                row["identity"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("{old}."))
            }),
            &after,
            label,
        );
    }
}

#[test]
fn uncertain_unmatched_resources_without_create_only_values_are_recreated() {
    let mut case = cases().into_iter().find(|case| case.number == 18).unwrap();
    let free = "let free = mock.example.thing { name = c }\n";
    case.before.files = vec![("mod/main.crn", resource("first", "n") + free)];
    case.after.files = vec![("mod/main.crn", resource("second", "n") + free)];
    let scenario = prepare(&case);
    let plan = iterate_printed_moves(
        &scenario,
        "unmatched free resources",
        |round, plan, _, _| {
            if round == 0 {
                assert_eq!(
                    plan.lines()
                        .filter(
                            |line| line.contains("~ mock.example.thing") && line.contains(".free")
                        )
                        .count(),
                    2,
                    "{plan}"
                );
            }
        },
    );
    assert_eq!(
        plan.lines().find(|line| line.starts_with("Plan:")),
        Some("Plan: 2 to add, 2 to change, 2 to destroy, 2 to move."),
        "{plan}"
    );
}

#[test]
fn certain_companions_preserve_replacements_as_replacements() {
    let stay = resource("stay", "\"${n}-${c}\"");
    let scenario = prepare(&Case {
        number: 28,
        before: Config::new(call("a", "x", ""), resource("first", "n") + &stay),
        after: Config::new(call("a", "y", ""), resource("second", "n") + &stay),
        counts: None,
    });
    let printed = warning(&scenario.carina(&["plan", "."]));
    assert_eq!(paste_printed_blocks(&scenario, &printed), 2, "{printed}");
    let plan = assert_success(
        "plan certain replacement companion",
        &scenario.carina(&["plan", "."]),
    );
    assert!(
        plan.lines()
            .any(|line| line.contains(&format!("{NEW}.stay")) && line.contains("must be replaced")),
        "{plan}"
    );
    assert_eq!(
        plan.lines().find(|line| line.starts_with("Plan:")),
        Some("Plan: 0 to add, 1 to change, 1 to replace, 0 to destroy, 2 to move."),
        "{plan}"
    );
    apply_moves(&scenario, "certain replacement companion");
}

fn check_invisible_module_claim_moves(
    number: u8,
    label: &str,
    single: bool,
    moved_out: bool,
    rename_free: bool,
    summary: Option<&str>,
) {
    let calls = |single: bool, after: bool| {
        let values = if single {
            vec![("web", if after { "y" } else { "x" })]
        } else {
            vec![
                ("dev", if after { "v3" } else { "v1" }),
                ("prod", if after { "y" } else { "x" }),
            ]
        };
        "let m = use { source = './mod' }\n".to_owned()
            + &values
                .into_iter()
                .map(|(n, c)| format!("m {{ n = '{n}' c = '{c}' l = ['g1', 'g2'] }}\n"))
                .collect::<String>()
    };
    let body = |binding, free| {
        format!(
            "let {binding} = for (_, x) in l {{ mock.test.resource {{ name = \"${{n}}-o-${{x}}\" comment = c }} }}\nlet {free} = mock.example.thing {{ name = c }}\n"
        )
    };
    let config = |main, body| Config {
        main,
        files: vec![
            ("mod/main.crn", body),
            (
                "mod/arguments.crn",
                "arguments { n: String c: String l: list(String) }\n".into(),
            ),
        ],
    };
    let before_body = if moved_out {
        resource("mo", "n") + "let free = mock.example.thing { name = c }\n"
    } else {
        body("os", if rename_free { "fa" } else { "free" })
    };
    let after_body = if moved_out {
        "let free = mock.example.thing { name = c }\n".into()
    } else {
        body("ot", if rename_free { "fb" } else { "free" })
    };
    let mut after_main = calls(single, true);
    if moved_out {
        after_main += "let dev = mock.test.resource { name = 'dev' comment = 'v3' }\nlet prod = mock.test.resource { name = 'prod' comment = 'y' }\n";
    }
    let scenario = prepare(&Case {
        number,
        before: config(calls(single, false), before_body),
        after: config(after_main, after_body),
        counts: None,
    });
    let before = scenario.state();
    let label = format!("case {number}: {label}");
    let plan = iterate_printed_moves(&scenario, &label, |round, _, printed, blocks| {
        if round == 0 {
            assert_eq!(
                blocks.len(),
                if moved_out || single { 2 } else { 4 },
                "{label}:\n{printed}"
            );
            assert!(
                !printed.contains("more than one call")
                    && !printed.contains("other resources to state automatically"),
                "{label}: rematching stays enabled:\n{printed}"
            );
            if !moved_out {
                assert!(
                    blocks.iter().all(|block| block
                        .lines()
                        .any(|line| line.starts_with("  from = ") && line.contains(".os["))),
                    "{label}: only renamed loop children:\n{printed}"
                );
            }
            assert_eq!(
                warning(&scenario.carina(&["apply", "."])),
                printed,
                "{label}: live apply warning"
            );
            assert_eq!(
                scenario.state(),
                before,
                "{label}: cancelled apply changed state"
            );
        }
    });
    if let Some(expected) = summary {
        assert_eq!(
            plan.lines().find(|line| line.starts_with("Plan:")),
            Some(expected),
            "{label}:\n{plan}"
        );
    } else {
        assert_eq!(
            plan.lines()
                .filter(|line| line.contains("~ mock.example.thing") && line.contains(".free"))
                .count(),
            1,
            "{label}: one free resource remains matched:\n{plan}"
        );
    }
    let after = apply_moves(&scenario, &label);
    assert_identifiers_kept(
        rows(&before)
            .iter()
            .filter(|row| row["resource_type"] == "test.resource" || (single && !rename_free)),
        &after,
        &label,
    );
}

#[test]
fn invisible_loop_moves_with_renamed_free_resource() {
    check_invisible_module_claim_moves(
        29,
        "one call, both bindings renamed",
        true,
        false,
        true,
        Some("Plan: 1 to add, 2 to change, 1 to destroy, 2 to move."),
    );
}

#[test]
fn invisible_loop_moves_in_two_edited_calls() {
    check_invisible_module_claim_moves(
        30,
        "two calls, loop renamed",
        false,
        false,
        false,
        Some("Plan: 1 to add, 5 to change, 1 to destroy, 4 to move."),
    );
}

#[test]
fn root_only_type_moves_keep_module_resources_matched() {
    check_invisible_module_claim_moves(
        31,
        "module resource moved to root",
        false,
        true,
        false,
        None,
    );
}

#[test]
fn invisible_loop_moves_keep_untouched_free_resource() {
    check_invisible_module_claim_moves(
        32,
        "one call, untouched free resource",
        true,
        false,
        false,
        Some("Plan: 0 to add, 3 to change, 0 to destroy, 2 to move."),
    );
}

#[test]
fn deferred_module_children_get_companion_blocks_from_state() {
    let scenario = Scenario::new();
    scenario.write(
        "mod/arguments.crn",
        "arguments {\n  c: String\n  l: list(String)\n}\n",
    );
    let configure = |comment: &str, binding: &str| {
        scenario.write("main.crn", &format!("let m = use {{ source = './mod' }}\nm {{ c = '{comment}' l = producer.generated_strings }}\n"));
        scenario.write(
            "mod/main.crn",
            &(resource(binding, "'n'")
                + "let rs = for (_, x) in l { mock.test.resource { name = x comment = c } }\n"),
        );
    };
    scenario.producer("p");
    configure("x", "first");
    assert_success(
        "seed deferred module",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    scenario.producer("q");
    configure("y", "second");
    let state = fs::read(scenario.project.join("carina.state.json")).unwrap();
    let printed = warning(&scenario.carina(&["plan", "."]));
    assert_eq!(warning(&scenario.carina(&["apply", "."])), printed);
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).unwrap(),
        state
    );
    assert_eq!(paste_printed_blocks(&scenario, &printed), 3);
    let plan = assert_success("plan deferred companions", &scenario.carina(&["plan", "."]));
    let line = plan
        .lines()
        .find(|line| line.starts_with("Plan:"))
        .expect("plan summary");
    assert!(
        line.contains("0 to destroy") && line.contains("3 to move"),
        "{plan}"
    );
    assert_success(
        "apply deferred companions",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
}
