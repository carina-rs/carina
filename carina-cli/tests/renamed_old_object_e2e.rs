//! A move must preserve ordering between a live reader and a replaced object (#5019).

use std::{collections::BTreeMap, fs, process::Command};

use serde_json::Value;
use tempfile::TempDir;

const STATE: &str = "carina.state.json";
const MOCK: &str = "mock-state.json";
const OPS: &str = "operations.log";
const DELETE: &str = "CARINA_MOCK_DELETE_FAIL_FOR";
const UPDATE: &str = "CARINA_MOCK_UPDATE_FAIL_FOR";
const APPLY: &[&str] = &["apply", ".", "--auto-approve"];
const SAVE: &[&str] = &["plan", ".", "--out", "f.plan"];
const SAVED_APPLY: &[&str] = &["apply", "f.plan", "--auto-approve"];
const REMOVED: &[&str] = &["plain", "provider", "module", "for", "depends_on"];
const UPDATED: &[&str] = &["plain", "reader_move", "depends_on"];

fn resource(binding: &str, name: &str, fields: &str) -> String {
    format!("let {binding} = mock.test.resource {{ name = '{name}' {fields} }}\n")
}

fn moves(shape: &str) -> &'static [(&'static str, &'static str)] {
    match shape {
        "module" => &[("i.m", "j.m")],
        "for" => &[("rs[0]", "ts[0]"), ("rs[1]", "ts[1]")],
        _ => &[("m", "z")],
    }
}

struct Scenario {
    temp: TempDir,
    label: String,
}

impl Scenario {
    fn new(label: String) -> Self {
        let s = Self {
            temp: tempfile::tempdir().unwrap(),
            label,
        };
        s.write(
            "providers.crn",
            "provider mock {}\nlet east = provider mock {}\n",
        );
        s.write(
            "backend.crn",
            format!("backend local {{ path = '{STATE}' }}\n"),
        );
        s
    }

    fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.temp.path().join(file), contents).unwrap();
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.temp.path().join(file)).unwrap()).unwrap()
    }

    fn objects(&self) -> BTreeMap<String, Value> {
        self.json(MOCK)["states"]
            .as_object()
            .unwrap()
            .values()
            .map(|object| {
                (
                    object["identifier"].as_str().unwrap().to_owned(),
                    object.clone(),
                )
            })
            .collect()
    }

    fn configure(&self, shape: &str, removed: bool, renamed: bool, cbd: bool, next: bool) {
        let (name, key) = if next { ("m2", "k2") } else { ("m", "k1") };
        let moved = next && renamed;
        let binding = if moved { "z" } else { "m" };
        let mut directives = String::new();
        if next && cbd {
            directives += "create_before_destroy = true ";
        }
        if shape == "provider" {
            directives += "provider = east ";
        }
        if !directives.is_empty() {
            directives = format!("directives {{ {directives} }}");
        }
        let fields = format!("replacement_key = '{key}' {directives}");
        let (mut main, reference) = match shape {
            "module" => {
                fs::create_dir_all(self.temp.path().join("module")).unwrap();
                self.write(
                    "module/main.crn",
                    resource("m", name, &fields) + "attributes { out: String = m.identifier }\n",
                );
                let instance = if moved { "j" } else { "i" };
                (
                    format!(
                        "let module = use {{ source = './module' }}\nlet {instance} = module {{}}\n"
                    ),
                    format!("{instance}.out"),
                )
            }
            "for" => {
                let group = if moved { "ts" } else { "rs" };
                (
                    format!(
                        "let {group} = for (_, x) in ['x','y'] {{\n  mock.test.resource {{ name = \"{name}-${{x}}\" {fields} }}\n}}\n"
                    ),
                    format!("\"${{{group}[0].identifier}}/${{{group}[1].identifier}}\""),
                )
            }
            _ => (
                resource(binding, name, &fields),
                format!("{binding}.identifier"),
            ),
        };
        if !next || !removed {
            let reader = if moved && shape == "reader_move" {
                "f"
            } else {
                "d"
            };
            let fields = if next {
                "comment = 'x'".to_owned()
            } else if shape == "depends_on" {
                "comment = 'before' directives { depends_on = [m] }".to_owned()
            } else {
                format!("comment = {reference}")
            };
            main += &resource(reader, "d", &format!("replacement_key = 'k1' {fields}"));
        }
        if moved {
            for &(from, to) in moves(shape)
                .iter()
                .chain((shape == "reader_move").then_some(&("d", "f")))
            {
                main += &format!(
                    "moved {{ from = mock.test.resource '{from}' to = mock.test.resource '{to}' }}\n"
                );
            }
        }
        self.write("main.crn", main);
    }

    fn run(&self, args: &[&str], failure: Option<(&str, &str)>, code: i32) -> String {
        self.write(OPS, "");
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        let output = command
            .current_dir(self.temp.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", self.temp.path().join(MOCK))
            .env("CARINA_MOCK_OP_LOG", self.temp.path().join(OPS))
            .envs(failure)
            .args(args)
            .output()
            .expect("run carina");
        let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}: {args:?} {failure:?}\n{text}",
            self.label
        );
        text
    }

    fn apply(&self, saved: bool, failure: Option<(&str, &str)>, code: i32) -> String {
        // A partial apply changes state, so save a fresh plan for each retry.
        let plan = if saved {
            self.run(SAVE, None, 0)
        } else {
            String::new()
        };
        plan + &self.run(if saved { SAVED_APPLY } else { APPLY }, failure, code)
    }

    fn operations(&self) -> Vec<String> {
        fs::read_to_string(self.temp.path().join(OPS))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn exercise_variant(
    s: Scenario,
    shape: &str,
    removed: bool,
    fail: bool,
    cbd: bool,
    saved: bool,
    renamed: bool,
) {
    s.configure(shape, removed, renamed, cbd, false);
    s.run(&["init", "."], None, 0);
    s.run(APPLY, None, 0);
    let before = s.objects();
    let (old_ids, new_ids): (&[&str], &[&str]) = if shape == "for" {
        (&["m-x-id", "m-y-id"], &["m2-x-id", "m2-y-id"])
    } else {
        (&["m-id"], &["m2-id"])
    };
    for id in old_ids {
        assert!(before[*id].is_object(), "{}: {before:?}", s.label);
    }
    s.configure(shape, removed, renamed, cbd, true);
    let reader = if renamed && shape == "reader_move" {
        "f"
    } else {
        "d"
    };
    let verb = if removed { "delete" } else { "update" };
    if fail {
        let key = if removed { DELETE } else { UPDATE };
        let target = format!("test.resource.{reader}");
        let text = s.apply(saved, Some((key, &target)), 1);
        let after = s.objects();
        for id in old_ids {
            assert_eq!(after[*id], before[*id], "{}: {id}\n{text}", s.label);
        }
        assert_eq!(after["d-id"], before["d-id"], "{}:\n{text}", s.label);
        assert!(
            text.contains(&format!("{key} requested")),
            "{}:\n{text}",
            s.label
        );
        let ops = s.operations();
        for &(from, to) in moves(shape) {
            let source = if renamed { to } else { from };
            let delete = format!("Delete mock.test.resource {source} ");
            let reason = format!("dependency '{reader}' failed");
            assert!(
                text.lines()
                    .any(|line| line.contains(&delete) && line.contains(&reason)),
                "{}: missing skipped delete of {source} because of {reader}\n{text}",
                s.label
            );
            assert!(
                !ops.contains(&format!("delete test.resource.{source}")),
                "{}: {ops:?}",
                s.label
            );
        }
        assert!(!text.contains("no longer resolves"), "{}:\n{text}", s.label);
        if shape == "depends_on" && removed {
            let text = s.run(&["plan", "."], None, 0);
            assert!(!text.contains("no longer resolves"), "{}:\n{text}", s.label);
        }
    }
    let text = s.apply(saved, None, 0);
    assert!(!text.contains("no longer resolves"), "{}:\n{text}", s.label);
    let ops = s.operations();
    let released = ops
        .iter()
        .position(|op| op == &format!("{verb} test.resource.{reader}"));
    for &(from, to) in moves(shape) {
        let source = if renamed { to } else { from };
        let deleted = ops
            .iter()
            .position(|op| op == &format!("delete test.resource.{source}"));
        assert!(
            released.zip(deleted).is_some_and(|(a, b)| a < b),
            "{}: {verb} {reader} before delete {source}: {ops:?}",
            s.label
        );
    }
    let mock = s.objects();
    let actual: Vec<_> = mock.keys().map(String::as_str).collect();
    let mut expected = new_ids.to_vec();
    if !removed {
        expected.push("d-id");
        assert_eq!(mock["d-id"]["comment"], "x", "{}: {mock:?}", s.label);
    }
    expected.sort_unstable();
    assert_eq!(actual, expected, "{}: {mock:?}", s.label);
    let text = s.run(&["plan", "."], None, 0);
    assert!(text.contains("No changes"), "{}:\n{text}", s.label);
    assert!(!text.contains("no longer resolves"), "{}:\n{text}", s.label);
}

fn exercise(cases: &[(&[&str], bool)], fail: bool) {
    let mut failures = Vec::new();
    for &(shapes, removed) in cases {
        for &shape in shapes {
            for cbd in [false, true] {
                for saved in [false, true] {
                    // Every renamed case has an otherwise identical control without a move.
                    for renamed in [false, true] {
                        let label = format!(
                            "{shape}/removed={removed}/cbd={cbd}/saved={saved}/renamed={renamed}/fail={fail}"
                        );
                        if std::panic::catch_unwind(|| {
                            exercise_variant(
                                Scenario::new(label.clone()),
                                shape,
                                removed,
                                fail,
                                cbd,
                                saved,
                                renamed,
                            );
                        })
                        .is_err()
                        {
                            failures.push(label);
                        }
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "failing variants:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_removed_reader_is_deleted_before_the_renamed_replaced_object() {
    exercise(&[(REMOVED, true)], true);
}

#[test]
fn a_reader_that_drops_its_reference_is_updated_before_the_renamed_object_is_deleted() {
    exercise(&[(UPDATED, false)], true);
}

#[test]
fn a_successful_rename_and_replacement_is_unchanged() {
    exercise(&[(REMOVED, true), (UPDATED, false)], false);
}

#[test]
fn a_kept_old_object_survives_a_rename_and_failed_reader_deletes() {
    for saved in [false, true] {
        for renamed in [false, true] {
            let s = Scenario::new(format!("kept_old/saved={saved}/renamed={renamed}"));
            s.write("providers.crn", "provider mock {}\n");
            let reader = resource(
                "e",
                "e",
                "comment = a.identifier directives { ignore_changes = [comment] }",
            );
            s.write(
                "main.crn",
                resource("a", "a", "replacement_key = 'k1'") + &reader,
            );
            s.run(&["init", "."], None, 0);
            s.run(APPLY, None, 0);
            let before = s.objects();
            s.write(
                "main.crn",
                resource("a", "a2", "replacement_key = 'k2'") + &reader,
            );
            let text = s.apply(saved, None, 0);
            let kept = s.objects();
            assert!(text.contains("old object is kept"), "{}:\n{text}", s.label);
            assert_eq!(kept["a-id"], before["a-id"], "{}: {kept:?}", s.label);
            assert_eq!(kept["e-id"], before["e-id"], "{}: {kept:?}", s.label);
            assert!(kept["a2-id"].is_object(), "{}: {kept:?}", s.label);

            let source = if renamed { "m" } else { "a" };
            let moved = if renamed {
                "moved { from = mock.test.resource 'a' to = mock.test.resource 'm' }\n"
            } else {
                ""
            };
            s.write(
                "main.crn",
                resource(source, "a2", "replacement_key = 'k2'") + moved,
            );
            for attempt in 1..=2 {
                let text = s.apply(saved, Some((DELETE, "test.resource.e")), 1);
                assert!(
                    text.contains(&format!("{DELETE} requested")),
                    "{}: attempt {attempt}\n{text}",
                    s.label
                );
                assert_eq!(s.objects(), kept, "{}: attempt {attempt}\n{text}", s.label);
                assert!(
                    !s.operations()
                        .contains(&format!("delete test.resource.{source}")),
                    "{}: attempt {attempt}\n{text}",
                    s.label
                );
                let state = s.json(STATE);
                let row = state["resources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["identity"] == source)
                    .unwrap();
                assert_eq!(
                    row["deposed"][0]["attributes"]["identifier"], "a-id",
                    "{}: {state}",
                    s.label
                );
            }
            s.apply(saved, None, 0);
            let ops = s.operations();
            let deletes: Vec<_> = ops
                .iter()
                .filter(|op| op.starts_with("delete "))
                .map(String::as_str)
                .collect();
            assert_eq!(
                deletes,
                [
                    "delete test.resource.e",
                    &format!("delete test.resource.{source}")
                ],
                "{}: {ops:?}",
                s.label
            );
            let after = s.objects();
            assert_eq!(
                after.keys().map(String::as_str).collect::<Vec<_>>(),
                ["a2-id"],
                "{}: {after:?}",
                s.label
            );
            assert_eq!(after["a2-id"], kept["a2-id"], "{}: {after:?}", s.label);
            let text = s.run(&["plan", "."], None, 0);
            assert!(text.contains("No changes"), "{}:\n{text}", s.label);
        }
    }
}
