//! Failed applies must retain the dependencies of live readers (#4961).

use std::{fs, process::Command};

use serde_json::Value;
use tempfile::TempDir;

const STATE: &str = "carina.state.json";
const MOCK: &str = "mock-state.json";
const CREATE: &str = "CARINA_MOCK_CREATE_FAIL_FOR";
const UPDATE: &str = "CARINA_MOCK_UPDATE_FAIL_FOR";
const APPLY: &[&str] = &["apply", ".", "--auto-approve"];
const DESTROY: &[&str] = &["destroy", ".", "--auto-approve"];
const FAILURES: &[(&str, &str)] = &[(CREATE, "n"), (UPDATE, "d")];
const SHAPES: &[(&str, &str)] = &[
    ("plain", "d"),
    ("module", "mm.d"),
    ("for", "ds.x"),
    ("depends_on", "d"),
    ("chain", "d"),
    ("replace", "d"),
    ("drop", "d"),
];

fn resource(binding: &str, name: &str, fields: &str) -> String {
    format!("let {binding} = mock.test.resource {{ name = '{name}' {fields} }}\n")
}

fn config(shape: &str, next: bool) -> String {
    let source = if next { "n" } else { "a" };
    let template = match shape {
        "module" => "let m = use { source = './m' }\nlet mm = m { c = SOURCE.identifier }\n",
        "for" => {
            "let ds = for k in ['x', 'y'] { mock.test.resource { name = \"d-${k}\" comment = SOURCE.identifier } }\n"
        }
        "depends_on" => {
            "let d = mock.test.resource { name = 'd' comment = 'SOURCE' directives { depends_on = [SOURCE] } }\n"
        }
        "drop" if next => {
            "let d = mock.test.resource { name = 'd' comment = 'lit' directives { depends_on = [n] } }\n"
        }
        "replace" => {
            "let d = mock.test.resource { name = 'NAME' comment = SOURCE.identifier directives { create_before_destroy = true } }\n"
        }
        "plain" | "saved" | "chain" | "drop" => {
            "let d = mock.test.resource { name = 'd' comment = SOURCE.identifier }\n"
        }
        _ => panic!("unknown shape {shape}"),
    };
    let reader = template
        .replace("SOURCE", source)
        .replace("NAME", if next { "d2" } else { "d" });
    let mut main = resource(source, source, "") + &reader;
    if shape == "chain" {
        main += &resource("e", "e", "comment = d.comment");
    }
    main
}

struct Scenario(TempDir);

impl Scenario {
    fn new(main: &str) -> Self {
        let s = Self(tempfile::tempdir().unwrap());
        s.write("providers.crn", "provider mock {}\n");
        s.write(
            "backend.crn",
            format!("backend local {{ path = '{STATE}' }}\n"),
        );
        s.write("main.crn", main);
        fs::create_dir(s.0.path().join("m")).unwrap();
        s.write(
            "m/main.crn",
            "arguments {\n  c: String\n}\nlet d = mock.test.resource { name = 'd' comment = c }\n",
        );
        s.run(&["init", "."], None, 0);
        s.run(APPLY, None, 0);
        s
    }
    fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.0.path().join(file), contents).unwrap();
    }
    fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.0.path().join(file)).unwrap()).unwrap()
    }
    fn rows(&self) -> Vec<Value> {
        self.json(STATE)["resources"].as_array().unwrap().clone()
    }
    fn mock(&self) -> Value {
        self.json(MOCK)["states"].clone()
    }
    fn run(&self, args: &[&str], failure: Option<(&str, &str)>, code: i32) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.0.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", self.0.path().join(MOCK))
            .env("CARINA_MOCK_GENERATED_STRINGS", r#"["x","y"]"#)
            .env_remove(CREATE)
            .env_remove(UPDATE)
            .envs(failure)
            .args(args)
            .output()
            .expect("run carina");
        let status = output.status.code();
        let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
        assert_eq!(status, Some(code), "{args:?} {failure:?}\n{text}");
        if matches!(args[0], "plan" | "apply") {
            assert!(!text.contains("until it succeeds"), "{text}");
        }
        text
    }
    fn fail(&self, key: &str, identity: &str, saved: bool) -> String {
        let args = if saved {
            self.run(&["plan", ".", "--out", "f.plan"], None, 0);
            &["apply", "f.plan", "--auto-approve"][..]
        } else {
            APPLY
        };
        let target = format!("test.resource.{identity}");
        let text = self.run(args, Some((key, &target)), 1);
        assert!(text.contains(&format!("{key} requested")), "{text}");
        let cycle = text.contains("dependency cycle")
            || text.contains("Circular dependency")
            || text.contains("each of them must wait until another is deleted");
        assert!(!cycle, "{text}");
        text
    }
    fn row(&self, identity: &str) -> Value {
        let row = self
            .rows()
            .into_iter()
            .find(|r| r["identity"] == identity)
            .unwrap_or_else(|| panic!("missing {identity}: {}", self.json(STATE)));
        let id = row["current"]["identifier"].as_str().unwrap();
        assert_eq!(self.mock()[id], row["current"]["attributes"], "{identity}");
        row
    }
    fn attrs(&self, identity: &str) -> Value {
        self.row(identity)["current"]["attributes"].clone()
    }
    fn kept(&self, text: &str, identity: &str, before: &Value) {
        assert!(operation(text, "Delete", identity).is_none(), "{text}");
        let current = &self.row(identity)["current"];
        assert_eq!(current, &before["current"], "{identity}");
    }
    fn edges(&self, identity: &str, explicit: bool) -> Vec<String> {
        let row = self.row(identity);
        let entries = if explicit {
            &row["directives"]["depends_on"]
        } else {
            &row["dependency_bindings"]
        };
        let mut ids: Vec<_> = entries
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| e["identity"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    }
    fn retired(&self, before: &Value) {
        let id = before["current"]["identifier"].as_str().unwrap();
        assert!(self.mock()[id].is_null());
        let stale = self.json(STATE).to_string().contains(id);
        assert!(!stale, "stale object {id}");
    }
    fn no_changes(&self) {
        let text = self.run(&["plan", "."], None, 0);
        assert!(text.contains("No changes"), "{text}");
    }
    fn stopped_destroy(&self) {
        let (rows, mock) = (self.rows(), self.mock());
        let text = self.run(DESTROY, None, 1);
        assert!(text.contains("Circular dependency"), "{text}");
        assert!(text.contains("Nothing was deleted."), "{text}");
        for hint in [
            "  - run `carina apply` until it succeeds, then run `carina destroy`",
            "  - restore the previous configuration, run `carina apply`, then run `carina destroy`",
            "  - if one of them uses another through an attribute in `ignore_changes`, \
             take that attribute out of `ignore_changes`, run `carina apply`, then run `carina destroy`; \
             this sets the configured value or replaces the resource",
            "If that `carina apply` reports no changes, the recorded dependencies stay as they are: \
             change one attribute of any resource, run `carina apply`, then run `carina destroy`. \
             This does not release a value held through `ignore_changes`: \
             only taking that attribute out, or removing the use, does.",
        ] {
            assert!(text.contains(hint), "{text}");
        }
        assert!(!text.contains("✓ Delete "), "{text}");
        assert_eq!(self.rows(), rows);
        assert_eq!(self.mock(), mock);
    }
    fn destroy(&self) -> String {
        let text = self.run(DESTROY, None, 0);
        assert!(self.rows().is_empty());
        assert!(self.mock().as_object().unwrap().is_empty());
        text
    }
}

fn operation(text: &str, verb: &str, identity: &str) -> Option<usize> {
    let prefix = format!("✓ {verb} mock.test.resource {identity} ");
    text.lines()
        .position(|line| line.trim_start().starts_with(&prefix))
}

fn ordered(text: &str, first: (&str, &str), last: (&str, &str)) {
    let positions = operation(text, first.0, first.1).zip(operation(text, last.0, last.1));
    let ordered = positions.is_some_and(|(a, b)| a < b);
    assert!(ordered, "{first:?} before {last:?}:\n{text}");
}

#[test]
fn repeated_failed_applies_keep_live_dependencies_including_saved_plans() {
    for (shape, reader) in SHAPES.iter().copied().chain([("saved", "d")]) {
        for create_n in [true, false] {
            let replace = shape == "replace";
            let key = if create_n || replace { CREATE } else { UPDATE };
            let target = if create_n { "n" } else { reader };
            let s = Scenario::new(&config(shape, false));
            let (a, d) = (s.row("a"), s.row(reader));
            s.write("main.crn", config(shape, true));
            for _ in 0..3 {
                let text = s.fail(key, target, shape == "saved");
                s.kept(&text, "a", &a);
                s.kept(&text, reader, &d);
                if shape == "chain" {
                    assert_eq!(s.attrs("e")["comment"], "a-id");
                }
            }
            let text = s.run(APPLY, None, 0);
            let action = if replace { "Create" } else { "Update" };
            ordered(&text, (action, reader), ("Delete", "a"));
            if shape == "replace" {
                ordered(&text, ("Delete", "d"), ("Delete", "a"));
            }
            if shape == "chain" {
                ordered(&text, ("Update", "e"), ("Delete", "a"));
            }
            let comment = match shape {
                "depends_on" => "n",
                "drop" => "lit",
                _ => "n-id",
            };
            assert_eq!(s.attrs(reader)["comment"], comment);
            let explicit = matches!(shape, "depends_on" | "drop");
            assert_eq!(s.edges(reader, explicit), ["n"]);
            assert!(s.edges(reader, !explicit).is_empty());
            s.retired(&a);
            s.no_changes();
        }
    }
}

#[test]
fn failed_writeback_records_only_sent_edges_and_destroy_keeps_reader_order() {
    for shape in ["plain", "depends_on"] {
        for &(key, target) in FAILURES {
            let s = Scenario::new(&config(shape, false));
            let (a, d) = (s.row("a"), s.row("d"));
            s.write("main.crn", config(shape, true));
            let text = s.fail(key, target, false);
            s.kept(&text, "a", &a);
            s.kept(&text, "d", &d);
            let expected = if key == CREATE {
                vec!["a"]
            } else {
                vec!["a", "n"]
            };
            assert_eq!(
                s.edges("d", shape == "depends_on"),
                expected,
                "{shape}/{key}"
            );
            assert!(s.edges("d", shape != "depends_on").is_empty());
            ordered(&s.destroy(), ("Delete", "d"), ("Delete", "a"));
        }
    }
}

#[test]
fn never_sent_updates_do_not_record_a_false_destroy_cycle() {
    for followup in ["apply", "restore", "empty"] {
        let s = Scenario::new(&config("plain", false));
        let (a, d) = (s.row("a"), s.row("d"));
        let next = config("plain", true) + &resource("a", "a", "comment = d.comment");
        s.write("main.crn", next);
        let text = s.fail(CREATE, "n", false);
        s.kept(&text, "a", &a);
        s.kept(&text, "d", &d);
        assert!(s.edges("a", false).is_empty());
        assert_eq!(s.edges("d", false), ["a"]);
        s.run(&["plan", "."], None, 0);
        let text = s.fail(CREATE, "n", false);
        s.kept(&text, "a", &a);
        s.kept(&text, "d", &d);
        s.stopped_destroy();
        if followup == "restore" {
            s.write("main.crn", config("plain", false));
        }
        let text = if followup == "empty" {
            s.write("main.crn", "");
            s.run(APPLY, None, 0)
        } else {
            s.run(APPLY, None, 0);
            s.no_changes();
            s.destroy()
        };
        let (first, last) = if followup == "apply" {
            ("a", "d")
        } else {
            ("d", "a")
        };
        ordered(&text, ("Delete", first), ("Delete", last));
        assert!(s.rows().is_empty());
        assert!(s.mock().as_object().unwrap().is_empty());
    }
}

#[test]
fn moved_rows_keep_the_dependencies_of_the_same_live_objects() {
    let rename_d = config("plain", true).replace("let d =", "let dd =")
        + "moved { from = mock.test.resource 'd' to = mock.test.resource 'dd' }\n";
    let drop = resource("d", "d", "comment = 'lit'");
    let rename_a = resource("b", "a", "")
        + &drop
        + "moved { from = mock.test.resource 'a' to = mock.test.resource 'b' }\n";
    for (reader, producer, first, next) in [
        ("dd", "a", rename_d.clone(), rename_d),
        ("d", "b", rename_a, drop),
    ] {
        let s = Scenario::new(&config("plain", false));
        let (a, d) = (s.row("a"), s.row("d"));
        for attempt in 0..3 {
            s.write("main.crn", if attempt == 0 { &first } else { &next });
            let text = s.fail(UPDATE, reader, false);
            s.kept(&text, producer, &a);
            s.kept(&text, reader, &d);
        }
        let text = s.run(APPLY, None, 0);
        ordered(&text, ("Update", reader), ("Delete", producer));
        let comment = if reader == "dd" { "n-id" } else { "lit" };
        assert_eq!(s.attrs(reader)["comment"], comment);
        let expected = if reader == "dd" { vec!["n"] } else { vec![] };
        assert_eq!(s.edges(reader, false), expected);
        s.retired(&a);
        s.no_changes();
    }
}

#[test]
fn deferred_child_moves_keep_recorded_dependencies_until_updated() {
    let base = resource("a", "a", "") + &resource("d", "c-x", "comment = a.identifier");
    let next = resource("n", "n", "")
        + "let early = mock.test.deferred_source { name = 'early' }\n\
           let cs = for v in early.generated_strings { mock.test.resource { name = \"c-${v}\" comment = n.identifier } }\n\
           moved { from = mock.test.resource 'd' to = mock.test.resource 'cs.x' }\n";
    for followup in ["apply", "destroy", "empty"] {
        let s = Scenario::new(&base);
        let (a, d) = (s.row("a"), s.row("d"));
        s.write("main.crn", resource("a", "a", "") + &next);
        let text = s.run(APPLY, None, 0);
        s.kept(&text, "cs.x", &d);
        assert_eq!(s.attrs("cs.x")["comment"], "a-id");
        assert_eq!(s.edges("cs.x", false), ["a"]);
        s.write("main.crn", &next);
        let text = s.fail(UPDATE, "cs.x", false);
        s.kept(&text, "a", &a);
        s.kept(&text, "cs.x", &d);
        match followup {
            "apply" => {
                ordered(&s.run(APPLY, None, 0), ("Update", "cs.x"), ("Delete", "a"));
                assert_eq!(s.attrs("cs.x")["comment"], "n-id");
                s.retired(&a);
                s.no_changes();
            }
            "destroy" => ordered(&s.destroy(), ("Delete", "cs.x"), ("Delete", "a")),
            "empty" => {
                s.write("main.crn", "");
                ordered(&s.run(APPLY, None, 0), ("Delete", "cs.x"), ("Delete", "a"));
                assert!(s.rows().is_empty());
                assert!(s.mock().as_object().unwrap().is_empty());
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn refresh_preserves_recorded_edges_and_backfills_legacy_kinds() {
    for &(shape, reader) in &SHAPES[..4] {
        let s = Scenario::new(&config(shape, false));
        let (a, d) = (s.row("a"), s.row(reader));
        let text = s.run(&["state", "refresh", "."], None, 0);
        s.kept(&text, reader, &d);
        let after = s.row(reader);
        for field in ["dependency_bindings", "directives"] {
            assert_eq!(after[field], d[field]);
        }
        if shape != "plain" {
            continue;
        }
        let mut state = s.json(STATE);
        let rows = state["resources"].as_array_mut().unwrap();
        let row = rows.iter_mut().find(|r| r["identity"] == "d").unwrap();
        row["dependency_bindings"][0]
            .as_object_mut()
            .unwrap()
            .remove("kind")
            .unwrap();
        s.write(STATE, serde_json::to_vec_pretty(&state).unwrap());
        s.run(&["state", "refresh", "."], None, 0);
        assert_eq!(s.row("d")["dependency_bindings"][0]["kind"], "Value");
        s.write("main.crn", config("plain", true));
        s.run(&["state", "refresh", "."], None, 0);
        assert_eq!(s.edges("d", false), ["a"]);
        let text = s.fail(CREATE, "n", false);
        s.kept(&text, "a", &a);
        s.kept(&text, "d", &d);
    }
}

#[test]
fn reversed_edges_allow_apply_recovery_but_block_unsafe_destroy() {
    for followup in ["retry", "apply", "restore"] {
        let s = Scenario::new(&config("plain", false));
        let d = s.row("d");
        let reversed =
            resource("a", "a", "comment = d.identifier") + &resource("d", "d", "comment = 'lit'");
        s.write("main.crn", reversed);
        let text = s.fail(UPDATE, "d", false);
        assert!(operation(&text, "Update", "a").is_some(), "{text}");
        s.kept(&text, "d", &d);
        assert_eq!(s.attrs("a")["comment"], "d-id");
        s.run(&["plan", "."], None, 0);
        if followup == "retry" {
            let text = s.fail(UPDATE, "d", false);
            s.kept(&text, "d", &d);
        }
        s.stopped_destroy();
        if followup == "restore" {
            s.write("main.crn", config("plain", false));
        }
        s.run(APPLY, None, 0);
        let restore = followup == "restore";
        let comment = if restore { "a-id" } else { "lit" };
        assert_eq!(s.attrs("d")["comment"], comment);
        s.row("a");
        s.no_changes();
        let (first, last) = if restore { ("d", "a") } else { ("a", "d") };
        ordered(&s.destroy(), ("Delete", first), ("Delete", last));
    }
}

#[test]
fn destroy_cycle_from_equal_literals_clears_after_an_apply_with_changes() {
    let z = resource("z", "z", "");
    let base =
        resource("a", "a", "comment = 'd-id'") + &resource("d", "d", "comment = a.identifier") + &z;
    let next =
        resource("a", "a", "comment = d.identifier") + &resource("d", "d", "comment = 'a-id'") + &z;
    for changed in ["a", "d", "z"] {
        let s = Scenario::new(&base);
        s.write("main.crn", &next);
        s.run(&["state", "refresh", "."], None, 0);
        s.stopped_destroy();
        let text = s.run(APPLY, None, 0);
        assert!(text.contains("No changes"), "{text}");
        s.stopped_destroy();
        s.write(
            "main.crn",
            next.replace(
                &format!("name = '{changed}'"),
                &format!("name = '{changed}' tags = {{ k = 'v' }}"),
            ),
        );
        s.run(APPLY, None, 0);
        assert_eq!(s.edges("a", false), ["d"]);
        assert!(s.edges("d", false).is_empty());
        s.no_changes();
        ordered(&s.destroy(), ("Delete", "a"), ("Delete", "d"));
    }
}

#[test]
fn failed_reader_update_retains_the_deposed_generation_until_recovery() {
    for directive in ["", "directives { create_before_destroy = true }"] {
        let reader = resource("d", "d", "comment = a.identifier");
        let s = Scenario::new(&(resource("a", "a", directive) + &reader));
        let (a, d) = (s.row("a"), s.row("d"));
        let old_id = a["current"]["identifier"].as_str().unwrap();
        s.write("main.crn", resource("a", "n", directive) + &reader);
        for _ in 0..2 {
            let text = s.fail(UPDATE, "d", false);
            assert!(operation(&text, "Delete", "a").is_none(), "{text}");
            s.kept(&text, "d", &d);
            let row = s.row("a");
            assert_eq!(row["current"]["attributes"]["name"], "n");
            assert_ne!(row["current"]["identifier"], old_id);
            let deposed = row["deposed"].as_array().unwrap();
            assert_eq!(deposed.len(), 1);
            assert_eq!(deposed[0]["identifier"], old_id);
            assert_eq!(s.mock()[old_id], a["current"]["attributes"]);
        }
        ordered(&s.run(APPLY, None, 0), ("Update", "d"), ("Delete", "a"));
        assert_eq!(s.attrs("d")["comment"], "n-id");
        assert_eq!(s.edges("d", false), ["a"]);
        s.retired(&a);
        s.no_changes();
    }
}

#[test]
fn a_deposed_reader_is_deleted_before_the_object_it_reads() {
    let base = resource("a", "a", "");
    let reader = resource("d", "d", "comment = src.identifier");
    let s =
        Scenario::new(&(base.clone() + &resource("src", "s1", "comment = a.identifier") + &reader));
    let (a, src) = (s.row("a"), s.row("src"));
    let old_id = src["current"]["identifier"].as_str().unwrap();
    let next = resource("src", "s2", "comment = 'lit'") + &reader;
    s.write("main.crn", base + &next);
    s.fail(UPDATE, "d", false);
    let row = s.row("src");
    assert_eq!(row["current"]["attributes"]["name"], "s2");
    assert_ne!(row["current"]["identifier"], old_id);
    let deposed = row["deposed"].as_array().unwrap();
    assert_eq!(deposed.len(), 1);
    assert_eq!(deposed[0]["identifier"], old_id);
    let identities: Vec<_> = deposed[0]["dependency_bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["identity"].as_str().unwrap())
        .collect();
    assert_eq!(identities, ["a"]);
    s.write("main.crn", &next);
    let text = s.fail(UPDATE, "d", false);
    assert!(operation(&text, "Delete", "src").is_none(), "{text}");
    s.kept(&text, "a", &a);
    assert_eq!(s.mock()[old_id], src["current"]["attributes"]);
    let text = s.run(APPLY, None, 0);
    ordered(&text, ("Update", "d"), ("Delete", "src"));
    ordered(&text, ("Delete", "src"), ("Delete", "a"));
    assert_eq!(s.attrs("d")["comment"], "s2-id");
    s.retired(&a);
    assert!(s.mock()[old_id].is_null());
    s.no_changes();
}

#[test]
fn refresh_proves_a_new_reference_to_an_unchanged_literal() {
    let literal = resource("a", "a", "") + &resource("d", "d", "comment = 'a-id'");
    for args in [DESTROY, APPLY] {
        let s = Scenario::new(&literal);
        assert!(s.edges("d", false).is_empty());
        s.write("main.crn", config("plain", false));
        s.run(&["state", "refresh", "."], None, 0);
        assert_eq!(s.edges("d", false), ["a"]);
        if args == APPLY {
            s.write("main.crn", "");
        }
        ordered(&s.run(args, None, 0), ("Delete", "d"), ("Delete", "a"));
        assert!(s.rows().is_empty());
        assert!(s.mock().as_object().unwrap().is_empty());
    }
}

#[test]
fn transitive_live_readers_are_deleted_in_order_with_or_without_refresh() {
    for refresh in [false, true] {
        for args in [DESTROY, APPLY] {
            let s = Scenario::new(&config("chain", false));
            if refresh {
                s.run(&["state", "refresh", "."], None, 0);
            }
            if args == APPLY {
                s.write("main.crn", "");
            }
            let text = s.run(args, None, 0);
            ordered(&text, ("Delete", "e"), ("Delete", "d"));
            ordered(&text, ("Delete", "d"), ("Delete", "a"));
            assert!(s.rows().is_empty());
            assert!(s.mock().as_object().unwrap().is_empty());
        }
    }
}

#[test]
fn refresh_recovers_missing_and_empty_dependency_bindings() {
    for missing in [true, false] {
        let s = Scenario::new(&config("plain", false));
        let mut state = s.json(STATE);
        let row = state["resources"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["identity"] == "d")
            .unwrap();
        if missing {
            row.as_object_mut()
                .unwrap()
                .remove("dependency_bindings")
                .unwrap();
        } else {
            row["dependency_bindings"] = serde_json::json!([]);
        }
        s.write(STATE, serde_json::to_vec_pretty(&state).unwrap());
        s.run(&["state", "refresh", "."], None, 0);
        assert_eq!(s.edges("d", false), ["a"]);
        assert_eq!(s.row("d")["dependency_bindings"][0]["kind"], "Value");
    }
}

#[test]
fn refreshing_unapplied_reversed_edges_does_not_create_a_destroy_cycle() {
    let s = Scenario::new(&config("plain", false));
    s.write(
        "main.crn",
        resource("a", "a", "comment = d.identifier") + &resource("d", "d", "comment = 'lit'"),
    );
    s.run(&["state", "refresh", "."], None, 0);
    assert!(s.edges("a", false).is_empty());
    assert_eq!(s.edges("d", false), ["a"]);
    s.write("main.crn", config("plain", false));
    ordered(&s.destroy(), ("Delete", "d"), ("Delete", "a"));
}
