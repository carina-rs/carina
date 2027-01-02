//! Keep replaced objects until their ignored or unfinished readers release them (#4978).

use std::{fs, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

const STATE: &str = "carina.state.json";
const MOCK: &str = "mock-state.json";
const OPS: &str = "operations.log";
const PLAN: &[&str] = &["plan", "."];
const SAVE: &[&str] = &["plan", ".", "--out", "f.plan"];
const APPLY: &[&str] = &["apply", ".", "--auto-approve"];
const SAVED_APPLY: &[&str] = &["apply", "f.plan", "--auto-approve"];
const DESTROY: &[&str] = &["destroy", ".", "--auto-approve"];
const KNOWN_FOR: &str = r#"let cs = for (i, x) in ['x','y'] {
  mock.test.resource { name = "c-${i}-${x}" }
}
let e = mock.test.resource {
  name = 'e'
  comment = cs[1].identifier
  directives { ignore_changes = [comment] }
}
"#;
const UNKNOWN_FOR: &str = r#"let src = mock.test.deferred_source { name = 'src' }
let cs = for (i, x) in src.generated_strings {
  mock.test.resource { name = "c-${i}-${x}" }
}
let e = mock.test.resource {
  name = 'e'
  comment = 'z'
  directives { ignore_changes = [comment] }
}
"#;
const GENERATED_STRINGS: &[(&str, &str)] = &[("CARINA_MOCK_GENERATED_STRINGS", r#"["x","y"]"#)];

fn resource(binding: &str, name: &str, fields: &str) -> String {
    format!("let {binding} = mock.test.resource {{ name = '{name}' {fields} }}\n")
}

fn producer(binding: &str, name: &str, key: &str, fields: &str) -> String {
    resource(
        binding,
        name,
        &format!("replacement_key = '{key}' {fields}"),
    )
}

fn reader(binding: &str, source: &str, ignored: bool) -> String {
    let directives = if ignored {
        "directives { ignore_changes = [comment] }"
    } else {
        ""
    };
    resource(
        binding,
        binding,
        &format!("comment = {source}.identifier {directives}"),
    )
}

fn configuration(name: &str, key: &str, ignored: bool) -> String {
    producer("r", name, key, "") + &reader("e", "r", ignored)
}

fn identifier(row: &Value) -> &str {
    row["current"]["identifier"].as_str().unwrap()
}

fn row_mut<'a>(state: &'a mut Value, identity: &str) -> &'a mut Value {
    state["resources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["identity"] == identity)
        .unwrap()
}

fn mentions(text: &str, needles: &[&str]) {
    for needle in needles {
        assert!(text.contains(*needle), "missing {needle:?}\n{text}");
    }
}

fn kept_line(text: &str, source: &str, user: &str, path: &str) {
    let source = format!("mock.test.resource.{source}");
    let user = format!("mock.test.resource.{user}");
    assert!(
        text.lines().any(|line| {
            let lower = line.to_ascii_lowercase();
            line.contains(&source)
                && line.contains(&user)
                && line.contains(path)
                && (lower.contains("keep") || lower.contains("kept"))
        }),
        "missing kept object and its reader in one line:\n{text}"
    );
}

fn one_kept_line(text: &str) {
    kept_line(text, "r", "e", "comment");
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("old object is kept"))
            .count(),
        1,
        "{text}"
    );
}

fn released_reader_advice(text: &str, reader: &str) {
    let advice = format!(
        "If `{reader}` no longer uses `mock.test.resource.r`, write the value that the real resource has at `comment` \
         instead of the reference, and apply. Check that value first: if it is still a value of `mock.test.resource.r`, such as its identifier, \
         even in another spelling, do not write it, because the apply would then delete a resource that is in use. The value is not sent, because `comment` is in `ignore_changes`. \
         You can write the reference again after the apply."
    );
    mentions(text, &[&advice]);
    assert_eq!(text.matches(&advice).count(), 1, "{text}");
    assert!(
        !text
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .any(|word| word == "ext"),
        "observed value leaked:\n{text}"
    );
}

fn used(text: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        ["uses", "used", "using"]
            .iter()
            .any(|word| lower.contains(*word)),
        "{text}"
    );
}

fn name_conflict_error(text: &str) {
    let lower = text.to_ascii_lowercase();
    mentions(&lower, &["name", "creat"]);
    assert!(
        ["same", "unique", "conflict", "collision"]
            .iter()
            .any(|word| lower.contains(*word)),
        "{text}"
    );
    assert!(
        ["cannot", "can't", "unable", "blocked"]
            .iter()
            .any(|word| lower.contains(*word)),
        "{text}"
    );
}

fn same_name_error(text: &str) {
    mentions(
        text,
        &["mock.test.resource.r", "mock.test.resource.e", "comment"],
    );
    name_conflict_error(text);
    used(text);
    for line in text
        .lines()
        .filter(|line| line.contains("mock.test.resource.e"))
    {
        assert!(!line.contains('~'), "reader shown as updated:\n{text}");
        assert!(
            !line.to_ascii_lowercase().contains("will be updated"),
            "reader shown as updated:\n{text}"
        );
    }
}

fn used_again_error(text: &str) {
    mentions(
        text,
        &["mock.test.resource.r", "mock.test.resource.e", "comment"],
    );
    used(text);
    let lower = text.to_ascii_lowercase();
    assert!(
        lower.lines().any(|line| {
            line.contains("plan")
                && ["new", "again", "rerun"]
                    .iter()
                    .any(|word| line.contains(*word))
        }),
        "{text}"
    );
}

struct Scenario {
    temp: TempDir,
    label: String,
    resume: &'static str,
}

impl Scenario {
    fn new(label: &str, main: &str) -> Self {
        let s = Self {
            temp: tempfile::tempdir().unwrap(),
            label: label.to_owned(),
            resume: "unchanged",
        };
        s.write("providers.crn", "provider mock {}\n");
        s.write(
            "backend.crn",
            format!("backend local {{ path = '{STATE}' }}\n"),
        );
        s.write("main.crn", main);
        s.run(&["init", "."], 0);
        s
    }

    fn applied(label: &str, main: &str) -> Self {
        let s = Self::new(label, main);
        s.run(APPLY, 0);
        s
    }

    fn old_cycle(label: &str) -> Self {
        let s = Self::applied(
            label,
            &(producer("r", "r2", "k2", "") + &producer("v", "v2", "k2", "")),
        );
        let mut state = s.json(STATE);
        let mut mock = s.json(MOCK);
        // Only the old generations form the cycle.
        for (identity, other) in [("r", "v"), ("v", "r")] {
            let old_id = format!("old-{identity}-object");
            let mut attributes = s.row(identity)["current"]["attributes"].clone();
            attributes["name"] = json!(identity);
            attributes["identifier"] = json!(format!("{identity}-id"));
            attributes["comment"] = json!(format!("{other}-id"));
            attributes["replacement_key"] = json!("k1");
            mock["states"][&old_id] = attributes.clone();
            row_mut(&mut state, identity)["deposed"] = json!([{
                "key": format!("old-{identity}"),
                "identifier": old_id,
                "attributes": attributes,
                "dependency_bindings": [{
                    "provider": "mock",
                    "resource_type": "test.resource",
                    "identity": other,
                    "kind": "Value"
                }]
            }]);
        }
        s.write(STATE, serde_json::to_vec_pretty(&state).unwrap());
        s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
        s
    }

    fn base(label: &str) -> Self {
        Self::applied(label, &configuration("r", "k1", true))
    }

    fn unrecorded(label: &str, literal: Option<&str>, apply_reference: bool) -> Self {
        let s = Self::applied(label, &producer("r", "r", "k1", ""));
        let r = s.actual("r");
        let literal = literal.unwrap_or_else(|| r["identifier"].as_str().unwrap());
        s.write(
            "main.crn",
            producer("r", "r", "k1", "") + &resource("e", "e", &format!("comment = '{literal}'")),
        );
        s.run(APPLY, 0);
        s.edges_are("e", &[]);
        assert_eq!(s.actual("e")["comment"], literal);
        if apply_reference {
            let serial = s.json(STATE)["serial"].clone();
            s.write("main.crn", configuration("r", "k1", true));
            let text = s.unchanged(PLAN, 0);
            mentions(&text, &["No changes. Infrastructure is up-to-date."]);
            s.unchanged(APPLY, 0);
            assert_eq!(s.json(STATE)["serial"], serial);
            s.edges_are("e", &[]);
        }
        s
    }

    fn kept(label: &str) -> (Self, Value) {
        let s = Self::base(label);
        let (r, e) = (s.row("r"), s.row("e"));
        s.write("main.crn", configuration("r2", "k2", true));
        s.run(APPLY, 0);
        s.mutations_are(&["create test.resource.r"]);
        s.base_kept(&r, &e);
        (s, r)
    }

    fn kept_on_instance(label: &str, instance: Option<&str>) -> (Self, Value) {
        let s = Self::new(
            label,
            &(producer("a", "a", "k1", "") + &reader("e", "a", true)),
        );
        s.write(
            "providers.crn",
            "provider mock {}\nlet east = provider mock {}\n",
        );
        s.run(APPLY, 0);
        let old = s.row("a");
        assert!(old["directives"]["provider_instance"].is_null());
        let provider = instance
            .map(|instance| format!("directives {{ provider = {instance} }}"))
            .unwrap_or_default();
        s.write(
            "main.crn",
            producer("a", "a2", "k2", &provider)
                + &resource(
                    "e",
                    "e",
                    "comment = 'x' directives { ignore_changes = [comment] }",
                ),
        );
        s.run(APPLY, 0);
        s.mutations_are(&["create test.resource.a"]);
        s.kept_object_is("a", &old);
        s.edge_is_on("e", "a", None);
        (s, old)
    }

    fn pending(label: &str) -> (Self, Value) {
        let a = producer("a", "a", "k1", "");
        let s = Self::applied(label, &a);
        let original = s.row("a");
        s.write("main.crn", a + &reader("d", "a", false));
        let text = s.run_env(APPLY, &[("CARINA_MOCK_CREATE_MODE", "pending")], 1);
        s.mutations_are(&[]);
        s.objects_are(&[identifier(&original)]);
        assert_eq!(s.row("d")["current"]["kind"], "create_in_flight");
        s.edges_are("d", &["a"]);
        mentions(&text, &["unfinished create recorded in state"]);
        (s, original)
    }

    fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.temp.path().join(file), contents).unwrap();
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.temp.path().join(file)).unwrap()).unwrap()
    }

    fn rows(&self) -> Vec<Value> {
        self.json(STATE)["resources"].as_array().unwrap().clone()
    }

    fn row(&self, identity: &str) -> Value {
        self.rows()
            .into_iter()
            .find(|row| row["identity"] == identity)
            .unwrap_or_else(|| panic!("{}: missing {identity}: {}", self.label, self.json(STATE)))
    }

    fn deposed(&self, identity: &str) -> Vec<Value> {
        self.row(identity)["deposed"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn deposed_is(&self, identity: &str, old: &Value) {
        let generations = self.deposed(identity);
        assert_eq!(generations.len(), 1, "{}: {generations:?}", self.label);
        assert_eq!(generations[0]["identifier"], old["current"]["identifier"]);
        assert_eq!(generations[0]["attributes"], old["current"]["attributes"]);
        assert_eq!(
            generations[0]["dependency_bindings"],
            old["dependency_bindings"]
        );
    }

    fn kept_object_is(&self, identity: &str, old: &Value) {
        let mock = self.json(MOCK);
        assert_eq!(
            mock["states"][identifier(old)],
            old["current"]["attributes"],
            "{}: old object disappeared or changed: {mock}",
            self.label
        );
        let generations = self.deposed(identity);
        let generation = generations
            .iter()
            .find(|generation| generation["identifier"] == old["current"]["identifier"])
            .unwrap_or_else(|| panic!("{}: missing old object: {generations:?}", self.label));
        assert_eq!(generation["attributes"], old["current"]["attributes"]);
        assert_eq!(
            generation["dependency_bindings"],
            old["dependency_bindings"]
        );
        assert_eq!(
            generation["provider_instance"], old["directives"]["provider_instance"],
            "{}: old object changed provider instance: {generation}",
            self.label
        );
    }

    fn edges_are(&self, identity: &str, expected: &[&str]) {
        let row = self.row(identity);
        let edges = row["dependency_bindings"].as_array().unwrap();
        let mut actual: Vec<_> = edges
            .iter()
            .map(|edge| {
                assert_eq!(edge["provider"], "mock");
                assert_eq!(edge["resource_type"], "test.resource");
                assert_eq!(edge["kind"], "Value");
                edge["identity"].as_str().unwrap()
            })
            .collect();
        actual.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{}: {identity}", self.label);
    }

    fn edge_is_on(&self, identity: &str, target: &str, instance: Option<&str>) {
        self.edges_are(identity, &[target]);
        let row = self.row(identity);
        assert_eq!(
            row["dependency_bindings"][0]["provider_instance"],
            json!(instance),
            "{}: {row}",
            self.label
        );
    }

    fn actual(&self, identity: &str) -> Value {
        self.json(MOCK)["states"][identifier(&self.row(identity))].clone()
    }

    fn objects_are(&self, expected: &[&str]) {
        let mock = self.json(MOCK);
        let mut actual: Vec<_> = mock["states"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        actual.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{}: {mock}", self.label);
    }

    fn external(&self, identity: &str, attribute: &str, value: Value) {
        let row = self.row(identity);
        let mut mock = self.json(MOCK);
        mock["states"][identifier(&row)][attribute] = value;
        self.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
    }

    fn run(&self, args: &[&str], code: i32) -> String {
        self.run_env(args, &[], code)
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)], code: i32) -> String {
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
            .env("CARINA_MOCK_RESUME_MODE", self.resume)
            .envs(env.iter().copied())
            .args(args)
            .output()
            .expect("run carina");
        let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}: {args:?}, resume={}, env={env:?}\n{text}",
            self.label,
            self.resume
        );
        text
    }

    fn mutations(&self) -> Vec<String> {
        fs::read_to_string(self.temp.path().join(OPS))
            .unwrap()
            .lines()
            .filter(|line| {
                ["create ", "update ", "delete ", "resume "]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            })
            .map(str::to_owned)
            .collect()
    }

    fn mutations_are(&self, expected: &[&str]) {
        let mut actual = self.mutations();
        let mut expected: Vec<_> = expected.iter().map(|line| line.to_string()).collect();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected, "{}", self.label);
    }

    fn before(&self, first: &str, last: &str) {
        ordered(&self.mutations(), first, last);
    }

    fn unchanged(&self, args: &[&str], code: i32) -> String {
        self.unchanged_env(args, &[], code)
    }

    fn unchanged_env(&self, args: &[&str], env: &[(&str, &str)], code: i32) -> String {
        let (mock, state) = (self.json(MOCK), self.json(STATE));
        let text = self.run_env(args, env, code);
        self.mutations_are(&[]);
        assert_eq!(self.json(MOCK), mock, "{}: {args:?}\n{text}", self.label);
        assert_eq!(self.json(STATE), state, "{}: {args:?}\n{text}", self.label);
        text
    }

    fn saved_effects(&self, kind: &str) -> Vec<Value> {
        self.json("f.plan")["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|effect| effect.get(kind).cloned())
            .collect()
    }

    fn saved_deletes_are(&self, identifiers: &[&str]) {
        let deletes = self.saved_effects("Delete");
        let mut actual: Vec<_> = deletes
            .iter()
            .map(|effect| effect["identifier"].as_str().unwrap())
            .collect();
        actual.sort_unstable();
        let mut expected = identifiers.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{}: {deletes:?}", self.label);
    }

    fn base_kept(&self, old: &Value, e: &Value) {
        let r = self.row("r");
        self.objects_are(&[identifier(old), identifier(&r), identifier(e)]);
        assert_ne!(identifier(&r), identifier(old));
        assert_eq!(self.json(MOCK)["states"][identifier(old)]["name"], "r");
        assert_eq!(self.actual("r")["name"], "r2");
        assert_eq!(
            self.actual("e")["comment"],
            old["current"]["attributes"]["identifier"]
        );
        self.deposed_is("r", old);
        assert_eq!(self.row("e")["current"], e["current"]);
        self.edges_are("e", &["r"]);
        assert_eq!(self.rows().len(), 2);
    }

    fn released(&self, old: &Value) {
        let (r, e) = (self.row("r"), self.row("e"));
        self.objects_are(&[identifier(&r), identifier(&e)]);
        assert_ne!(identifier(&r), identifier(old));
        assert!(self.deposed("r").is_empty());
        assert_eq!(self.rows().len(), 2);
    }
}

fn ordered(ops: &[String], first: &str, last: &str) {
    let positions = ops
        .iter()
        .position(|op| op == first)
        .zip(ops.iter().position(|op| op == last));
    assert!(
        positions.is_some_and(|(a, b)| a < b),
        "{first} before {last}: {ops:?}"
    );
}

#[test]
fn renamed_replacement_keeps_old_object() {
    // Row 32.
    let s = Scenario::base("32");
    let (r, e) = (s.row("r"), s.row("e"));
    s.write("main.crn", configuration("r2", "k2", true));
    let text = s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.r"]);
    s.base_kept(&r, &e);
    mentions(&text, &["1 to add", "0 to destroy"]);
    kept_line(&text, "r", "e", "comment");
}

#[test]
fn failed_kept_replacement_keeps_old_object_after_plain_apply_retry() {
    let s = Scenario::base("32/create failure and retry");
    let (r, e) = (s.row("r"), s.row("e"));
    s.write("main.crn", configuration("r2", "k2", true));
    let text = s.run_env(
        APPLY,
        &[("CARINA_MOCK_CREATE_FAIL_FOR", "test.resource.r")],
        1,
    );
    mentions(&text, &["CARINA_MOCK_CREATE_FAIL_FOR"]);
    s.mutations_are(&[]);
    s.objects_are(&[identifier(&r), identifier(&e)]);
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.r"]);
    s.base_kept(&r, &e);
}

#[test]
fn imported_resource_replacement_keeps_old_object() {
    let s = Scenario::new("32/imported", &configuration("r", "k1", true));
    s.write(
        MOCK,
        json!({"version": 3, "states": {"imported-r": {
            "name": "r", "identifier": "imported-r", "replacement_key": "k1"
        }}})
        .to_string(),
    );
    s.write(
        "imports.crn",
        "import { to = mock.test.resource 'r' id = 'imported-r' }\n",
    );
    s.run(APPLY, 0);
    let (r, e) = (s.row("r"), s.row("e"));
    assert_eq!(identifier(&r), "imported-r");
    assert_eq!(s.actual("e")["comment"], "imported-r");
    s.write("imports.crn", "");
    s.write("main.crn", configuration("r2", "k2", true));
    let text = s.unchanged(PLAN, 0);
    kept_line(&text, "r", "e", "comment");
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.r"]);
    s.base_kept(&r, &e);
}

#[test]
fn gone_ignored_reader_allows_removing_its_producer_definition() {
    for saved in [false, true] {
        let s = Scenario::base("gone reader/remove producer");
        let e = s.row("e");
        let mut mock = s.json(MOCK);
        assert!(
            mock["states"]
                .as_object_mut()
                .unwrap()
                .remove(identifier(&e))
                .is_some()
        );
        s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
        s.write(
            "main.crn",
            resource(
                "e",
                "e",
                "comment = 'literal' directives { ignore_changes = [comment] }",
            ),
        );
        s.unchanged(&["plan", ".", "--refresh=false"], 1);
        let text = s.unchanged(SAVE, 0);
        mentions(&text, &["1 to add", "1 to destroy"]);
        s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
        s.mutations_are(&["create test.resource.e", "delete test.resource.r"]);
        s.objects_are(&[identifier(&s.row("e"))]);
        assert_eq!(s.actual("e")["comment"], "literal");
        assert_eq!(s.rows().len(), 1);
    }
}

#[test]
fn gone_ignored_reader_does_not_keep_replaced_producer() {
    for saved in [false, true] {
        let s = Scenario::base("gone reader/replace producer");
        let (r, e) = (s.row("r"), s.row("e"));
        let mut mock = s.json(MOCK);
        assert!(
            mock["states"]
                .as_object_mut()
                .unwrap()
                .remove(identifier(&e))
                .is_some()
        );
        s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
        s.write("main.crn", configuration("r2", "k2", true));
        let text = s.unchanged(SAVE, 0);
        assert!(!text.contains("object is kept"), "{text}");
        s.saved_deletes_are(&[identifier(&r)]);
        let text = s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
        assert!(!text.contains("object is kept"), "{text}");
        s.mutations_are(&[
            "create test.resource.r",
            "create test.resource.e",
            "delete test.resource.r",
        ]);
        s.released(&r);
        assert_eq!(s.actual("e")["comment"], s.actual("r")["identifier"]);
    }
}

#[test]
fn saved_plan_recreates_gone_reader_and_deletes_its_producer_objects() {
    let (s, old) = Scenario::kept("gone reader/saved removal");
    let (r, e) = (s.row("r"), s.row("e"));
    let mut mock = s.json(MOCK);
    assert!(
        mock["states"]
            .as_object_mut()
            .unwrap()
            .remove(identifier(&e))
            .is_some()
    );
    s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
    s.write(
        "main.crn",
        resource(
            "e",
            "e",
            "comment = 'literal' directives { ignore_changes = [comment] }",
        ),
    );
    let text = s.unchanged(SAVE, 0);
    assert!(!text.contains("object is kept"), "{text}");
    s.saved_deletes_are(&[identifier(&old), identifier(&r)]);
    s.run(SAVED_APPLY, 0);
    s.mutations_are(&[
        "create test.resource.e",
        "delete test.resource.r",
        "delete test.resource.r",
    ]);
    s.objects_are(&[identifier(&s.row("e"))]);
    assert_eq!(s.actual("e")["comment"], "literal");
    assert_eq!(s.rows().len(), 1);
}

#[test]
fn moved_gone_ignored_reader_does_not_use_its_producer() {
    for replace in [false, true] {
        for saved in [false, true] {
            let s = Scenario::base(&format!(
                "gone reader/moved/replace={replace}/saved={saved}"
            ));
            let (r, e) = (s.row("r"), s.row("e"));
            let mut mock = s.json(MOCK);
            assert!(
                mock["states"]
                    .as_object_mut()
                    .unwrap()
                    .remove(identifier(&e))
                    .is_some()
            );
            s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
            let producer = if replace {
                producer("r", "r2", "k2", "")
            } else {
                String::new()
            };
            let comment = if replace { "r.identifier" } else { "'literal'" };
            s.write(
                "main.crn",
                producer
                    + &resource(
                        "ee",
                        "e",
                        &format!("comment = {comment} directives {{ ignore_changes = [comment] }}"),
                    )
                    + "moved { from = mock.test.resource 'e' to = mock.test.resource 'ee' }\n",
            );
            let text = s.unchanged(if saved { SAVE } else { PLAN }, 0);
            assert!(!text.contains("object is kept"), "{text}");
            if saved {
                s.saved_deletes_are(&[identifier(&r)]);
            }
            s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
            let ee = s.row("ee");
            assert_ne!(identifier(&ee), identifier(&e));
            let rows = s.rows();
            assert_eq!(rows.iter().filter(|row| row["identity"] == "ee").count(), 1);
            assert!(!rows.iter().any(|row| row["identity"] == "e"));
            if replace {
                s.mutations_are(&[
                    "create test.resource.r",
                    "create test.resource.ee",
                    "delete test.resource.r",
                ]);
                let new_r = s.row("r");
                assert_ne!(identifier(&new_r), identifier(&r));
                assert!(s.deposed("r").is_empty());
                s.objects_are(&[identifier(&new_r), identifier(&ee)]);
                assert_eq!(s.actual("r")["name"], "r2");
                assert_eq!(s.actual("ee")["comment"], s.actual("r")["identifier"]);
                assert_eq!(rows.len(), 2);
            } else {
                s.mutations_are(&["create test.resource.ee", "delete test.resource.r"]);
                s.objects_are(&[identifier(&ee)]);
                assert_eq!(s.actual("ee")["comment"], "literal");
                assert!(!rows.iter().any(|row| row["identity"] == "r"));
                assert_eq!(rows.len(), 1);
            }
            // This existing cleanup behavior is outside this check.
            let generations = s.deposed("ee");
            assert_eq!(generations.len(), 1);
            assert_eq!(generations[0]["identifier"], e["current"]["identifier"]);
            let text = s.unchanged(PLAN, 0);
            mentions(&text, &["Plan: 0 to add, 0 to change, 1 to destroy."]);
            s.run(APPLY, 0);
            assert!(s.deposed("ee").is_empty());
            clean_after_remove(&s);
        }
    }
}

#[test]
fn kept_replacement_no_changes_preserves_serial() {
    // Row 32, next plan.
    let (s, r) = Scenario::kept("32/no-op");
    let serial = s.json(STATE)["serial"].as_u64().unwrap();
    let text = s.unchanged(&["plan", ".", "--detailed-exitcode"], 0);
    s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    s.unchanged(APPLY, 0);
    assert_eq!(s.json(STATE)["serial"], json!(serial));
    s.deposed_is("r", &r);
    s.edges_are("e", &["r"]);
    mentions(&text, &["Plan: 0 to add, 0 to change, 0 to destroy."]);
    kept_line(&text, "r", "e", "comment");
}

#[test]
fn external_change_releases_only_old_generation() {
    // Row 97.
    let (s, old) = Scenario::kept("97");
    let r = s.row("r");
    s.external("e", "comment", json!("ext"));
    let e = s.actual("e");
    let text = s.unchanged(PLAN, 0);
    s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[identifier(&old)]);
    let deletes = s.saved_effects("Delete");
    assert_eq!(deletes[0]["id"]["identity"], "r");
    assert_eq!(
        deletes[0]["generation"],
        json!({"Deposed": s.deposed("r")[0]["key"]})
    );
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.r"]);
    s.released(&old);
    assert_eq!(s.row("r")["current"], r["current"]);
    assert_eq!(s.actual("e"), e);
    mentions(&text, &["0 to add", "0 to change", "1 to destroy"]);
}

#[test]
fn removing_ignore_changes_updates_reader_before_deleting_old() {
    // Rows 32, 95.
    let (s, old) = Scenario::kept("95");
    s.write("main.crn", configuration("r2", "k2", false));
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.e", "delete test.resource.r"]);
    s.before("update test.resource.e", "delete test.resource.r");
    s.released(&old);
    assert_eq!(s.actual("e")["comment"], s.actual("r")["identifier"]);
    s.edges_are("e", &["r"]);
}

#[test]
fn deleting_reader_releases_old_generation() {
    // Rows 22, 32.
    let (s, old) = Scenario::kept("32/remove e");
    let r = s.row("r");
    s.write("main.crn", producer("r", "r2", "k2", ""));
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.e", "delete test.resource.r"]);
    s.before("delete test.resource.e", "delete test.resource.r");
    s.objects_are(&[identifier(&r)]);
    assert_eq!(s.rows().len(), 1);
    assert_eq!(s.row("r")["current"], r["current"]);
    assert!(s.deposed("r").is_empty());
    assert!(s.json(MOCK)["states"].get(identifier(&old)).is_none());
}

#[test]
fn saved_replacement_plan_keeps_old_object() {
    // Rows 32, 36.
    let s = Scenario::base("36");
    let (r, e) = (s.row("r"), s.row("e"));
    s.write("main.crn", configuration("r2", "k2", true));
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    let creates = s.saved_effects("Create");
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["id"]["identity"], "r");
    assert!(s.saved_effects("Update").is_empty());
    s.run(SAVED_APPLY, 0);
    s.mutations_are(&["create test.resource.r"]);
    s.base_kept(&r, &e);
    mentions(&text, &["1 to add", "0 to destroy"]);
    kept_line(&text, "r", "e", "comment");
}

#[test]
fn saved_cleanup_plan_rejects_reacquired_old_value() {
    // Row 97, saved plan.
    let (s, old) = Scenario::kept("97/saved");
    s.external("e", "comment", json!("ext"));
    s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[identifier(&old)]);
    s.external(
        "e",
        "comment",
        old["current"]["attributes"]["identifier"].clone(),
    );
    let text = s.unchanged(SAVED_APPLY, 1);
    s.deposed_is("r", &old);
    s.edges_are("e", &["r"]);
    used_again_error(&text);
}

#[test]
fn same_name_replacement_reports_live_ignored_reader() {
    // Row 30.
    let s = Scenario::base("30");
    s.write("main.crn", configuration("r", "k2", true));
    let text = s.unchanged(PLAN, 1);
    same_name_error(&text);
}

fn unrecorded_same_name_replacement(apply_reference: bool) {
    let s = Scenario::unrecorded(
        &format!("unrecorded/same name/prior apply={apply_reference}"),
        None,
        apply_reference,
    );
    s.write("main.crn", configuration("r", "k2", true));
    for args in [PLAN, SAVE, APPLY] {
        let text = s.unchanged(args, 1);
        same_name_error(&text);
        assert!(text.contains("it is kept because"), "{text}");
    }
    assert!(!s.temp.path().join("f.plan").exists());
    s.edges_are("e", &[]);
}

#[test]
fn unrecorded_ignored_reference_blocks_same_name_replacement() {
    unrecorded_same_name_replacement(false);
}

#[test]
fn noop_reference_rewrite_still_blocks_same_name_replacement() {
    unrecorded_same_name_replacement(true);
}

fn unrecorded_renamed_replacement(literal: Option<&str>, apply_reference: bool, kept: bool) {
    for saved in [false, true] {
        let s = Scenario::unrecorded(
            &format!("unrecorded/renamed/{literal:?}/prior apply={apply_reference}/saved={saved}"),
            literal,
            apply_reference,
        );
        let (old, e, actual_e) = (s.row("r"), s.row("e"), s.actual("e"));
        s.write("main.crn", configuration("r2", "k2", true));
        for args in [PLAN, SAVE] {
            let text = s.unchanged(args, 0);
            if kept {
                mentions(&text, &["1 to add", "0 to change", "0 to destroy"]);
                one_kept_line(&text);
            } else {
                assert!(!text.contains("old object is kept"), "{text}");
            }
        }
        let creates = s.saved_effects("Create");
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["id"]["identity"], "r");
        assert!(s.saved_effects("Update").is_empty());
        if kept {
            s.saved_deletes_are(&[]);
        } else {
            s.saved_deletes_are(&[identifier(&old)]);
        }
        let text = s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
        if kept {
            s.mutations_are(&["create test.resource.r"]);
            if !saved {
                one_kept_line(&text);
            }
            s.deposed_is("r", &old);
            s.objects_are(&[identifier(&old), identifier(&s.row("r")), identifier(&e)]);
        } else {
            assert_eq!(
                s.mutations(),
                ["create test.resource.r", "delete test.resource.r"]
            );
            s.released(&old);
        }
        assert_eq!(s.row("e")["current"], e["current"]);
        assert_eq!(s.actual("e"), actual_e);
        let text = s.unchanged(&["plan", ".", "--detailed-exitcode"], 0);
        if kept {
            assert!(
                text.contains("No changes")
                    || text
                        .lines()
                        .any(|line| line == "Plan: 0 to add, 0 to change, 0 to destroy."),
                "{text}",
            );
            one_kept_line(&text);
            s.external("e", "comment", json!("ext"));
            let text = s.unchanged(PLAN, 0);
            mentions(&text, &["0 to add", "0 to change", "1 to destroy"]);
            s.unchanged(SAVE, 0);
            s.saved_deletes_are(&[identifier(&old)]);
            s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
            s.mutations_are(&["delete test.resource.r"]);
            s.released(&old);
            assert_eq!(s.actual("e")["comment"], "ext");
            s.unchanged(&["plan", ".", "--detailed-exitcode"], 0);
        } else {
            mentions(
                &text,
                &[
                    "1 ignored attribute(s) differ",
                    "Plan: 0 to add, 0 to change, 0 to destroy.",
                ],
            );
        }
    }
}

#[test]
fn renamed_replacement_keeps_unrecorded_ignored_reader_live_and_saved() {
    unrecorded_renamed_replacement(None, false, true);
}

#[test]
fn noop_reference_rewrite_still_keeps_renamed_replacement_live_and_saved() {
    unrecorded_renamed_replacement(None, true, true);
}

#[test]
fn unrefreshed_unrecorded_ignored_reader_is_judged_by_its_cached_value() {
    for apply_reference in [false, true] {
        for renamed in [false, true] {
            let s = Scenario::unrecorded(
                &format!("unrecorded/cached/prior apply={apply_reference}/renamed={renamed}"),
                None,
                apply_reference,
            );
            s.external("e", "comment", json!("ext"));
            s.write(
                "main.crn",
                configuration(if renamed { "r2" } else { "r" }, "k2", true),
            );
            let text = s.unchanged(&["plan", ".", "--refresh=false"], i32::from(!renamed));
            if renamed {
                mentions(&text, &["1 to add", "0 to destroy"]);
                one_kept_line(&text);
            } else {
                same_name_error(&text);
                assert!(text.contains("it is kept because"), "{text}");
            }
            s.edges_are("e", &[]);
        }
    }

    let s = Scenario::unrecorded(
        "unrecorded/cached literal/real reference",
        Some("zzz"),
        false,
    );
    let old = s.row("r");
    assert_eq!(s.row("e")["current"]["attributes"]["comment"], "zzz");
    s.external(
        "e",
        "comment",
        old["current"]["attributes"]["identifier"].clone(),
    );
    s.write("main.crn", configuration("r2", "k2", true));
    s.unchanged(&["plan", ".", "--refresh=false", "--out", "f.plan"], 0);
    s.saved_deletes_are(&[identifier(&old)]);
    assert_eq!(s.row("e")["current"]["attributes"]["comment"], "zzz");
    let text = s.unchanged(SAVED_APPLY, 1);
    used_again_error(&text);
    mentions(&text, &["is used again since the plan was saved"]);
    s.edges_are("e", &[]);
}

#[test]
fn coincidental_unique_name_keeps_unrecorded_reader_live_and_saved() {
    // Matching a unique name is deliberately over-strict.
    unrecorded_renamed_replacement(Some("r"), false, true);
}

#[test]
fn unmatched_unrecorded_reader_does_not_keep_old_object_live_and_saved() {
    unrecorded_renamed_replacement(Some("other"), false, false);
}

#[test]
fn same_name_replacement_succeeds_after_following_ignored_path_advice() {
    let s = Scenario::base("same name/release reader first");
    let (r, e) = (s.row("r"), s.row("e"));
    s.write("main.crn", configuration("r", "k2", true));
    let text = s.unchanged(PLAN, 1);
    same_name_error(&text);
    mentions(
        &text,
        &[concat!(
            "Give the new definition another name or `name_prefix`.",
            " To keep the name, first set the path to a value that does not come from `mock.test.resource.r`,",
            " take it out of `ignore_changes`, and apply; then replace the resource.",
        )],
    );

    let released_reader = resource("e", "e", "comment = 'external'");
    s.write("main.crn", producer("r", "r", "k1", "") + &released_reader);
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.e"]);
    assert_eq!(s.row("r")["current"], r["current"]);
    assert_eq!(s.actual("e")["comment"], "external");
    s.edges_are("e", &[]);

    s.write("main.crn", producer("r", "r", "k2", "") + &released_reader);
    let text = s.unchanged(PLAN, 0);
    mentions(&text, &["1 to replace"]);
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.r", "create test.resource.r"]);
    s.before("delete test.resource.r", "create test.resource.r");
    s.released(&r);
    assert_eq!(identifier(&s.row("e")), identifier(&e));
    assert_eq!(s.actual("e")["comment"], "external");
    s.unchanged(&["plan", ".", "--detailed-exitcode"], 0);
}

#[test]
fn ignored_reference_forms_preserve_replacement_safety_and_order() {
    for (label, expression, prelude, module, kept, initial_literal) in [
        ("upper", "upper(r.identifier)", "", false, false, None),
        (
            "joined interpolation",
            "\"p${r.identifier}q\"",
            "",
            false,
            false,
            None,
        ),
        ("ordinary attribute", "r.comment", "", false, false, None),
        (
            "separated interpolation",
            "\"p/${r.identifier}/q\"",
            "",
            false,
            true,
            None,
        ),
        ("unique name", "r.name", "", false, true, None),
        ("identifier", "r.identifier", "", false, true, None),
        (
            "let alias",
            "v",
            "let v = r.identifier\n",
            false,
            true,
            None,
        ),
        ("module argument", "v", "", true, true, None),
        (
            "unrecorded dependency",
            "r.identifier",
            "",
            false,
            true,
            Some("'r-id'"),
        ),
    ] {
        for renamed in [false, true] {
            let s = Scenario::new(&format!("{label}, renamed={renamed}"), "");
            let dependent = if module {
                fs::create_dir(s.temp.path().join("mod")).unwrap();
                s.write(
                    "mod/main.crn",
                    "arguments { v: String }\nlet e = mock.test.resource {\n\
                     name = 'e' comment = v directives { ignore_changes = [comment] }\n}\n",
                );
                "let module = use { source = './mod' }\nlet m = module { v = r.identifier }\n"
                    .to_owned()
            } else {
                format!(
                    "{prelude}let e = mock.test.resource {{ name = 'e' comment = {expression}\n\
                     directives {{ ignore_changes = [comment] }} }}\n"
                )
            };
            let configuration = |name, key, comment| {
                producer("r", name, key, &format!("comment = '{comment}'")) + &dependent
            };
            let initial = if let Some(literal) = initial_literal {
                // Add the ignored reference with the replacement, without a recorded edge.
                producer("r", "r", "k1", "comment = 'old-comment'")
                    + &resource("e", "e", &format!("comment = {literal}"))
            } else {
                configuration("r", "k1", "old-comment")
            };
            s.write("main.crn", initial);
            s.run(APPLY, 0);
            let reader = if module { "m.e" } else { "e" };
            let (old, e, actual_e) = (s.row("r"), s.row(reader), s.actual(reader));
            if initial_literal.is_some() {
                s.edges_are(reader, &[]);
                assert_eq!(
                    actual_e["comment"],
                    old["current"]["attributes"]["identifier"]
                );
            }
            s.write(
                "main.crn",
                configuration(if renamed { "r2" } else { "r" }, "k2", "new-comment"),
            );
            if !renamed {
                for args in [PLAN, APPLY, SAVE] {
                    let text = s.unchanged(args, 1);
                    name_conflict_error(&text);
                    mentions(&text, &["mock.test.resource.r"]);
                    if initial_literal.is_some() {
                        same_name_error(&text);
                        assert!(text.contains("it is kept because"), "{text}");
                    }
                }
                assert!(!s.temp.path().join("f.plan").exists());
                s.objects_are(&[identifier(&old), identifier(&e)]);
            } else {
                s.unchanged(PLAN, 0);
                s.run(APPLY, 0);
                if kept {
                    s.mutations_are(&["create test.resource.r"]);
                    s.deposed_is("r", &old);
                    s.objects_are(&[identifier(&old), identifier(&s.row("r")), identifier(&e)]);
                } else {
                    // Transformed or non-identifying references remain outside matching.
                    assert_eq!(
                        s.mutations(),
                        ["create test.resource.r", "delete test.resource.r"],
                        "{}",
                        s.label,
                    );
                    s.released(&old);
                }
            }
            assert_eq!(s.actual(reader), actual_e, "{}", s.label);
            assert_eq!(identifier(&s.row(reader)), identifier(&e));
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ReaderHistory {
    Unchanged,
    Refreshed,
    OtherResourceUpdated,
}

fn follow_released_reader_advice(history: ReaderHistory, change_tags: bool) {
    let config = |key, comment, version| {
        producer("r", "r", key, "")
            + &resource(
                "e",
                "e",
                &format!(
                    "comment = {comment} tags = {{ version = '{version}' }} \
                     directives {{ ignore_changes = [comment] }}"
                ),
            )
    };
    let s = Scenario::applied(
        &format!("released reader/advice/{history:?}/tags={change_tags}"),
        &config("k1", "r.identifier", "old"),
    );
    if matches!(history, ReaderHistory::OtherResourceUpdated) {
        s.write(
            "other.crn",
            resource("other", "other", "comment = 'before'"),
        );
        s.run(APPLY, 0);
    }
    s.external("e", "comment", json!("ext"));
    match history {
        ReaderHistory::Unchanged => {}
        ReaderHistory::Refreshed => {
            s.run(&["state", "refresh", "."], 0);
            s.mutations_are(&[]);
            assert_eq!(s.row("e")["current"]["attributes"]["comment"], "ext");
        }
        ReaderHistory::OtherResourceUpdated => {
            s.write("other.crn", resource("other", "other", "comment = 'after'"));
            s.run(APPLY, 0);
            s.mutations_are(&["update test.resource.other"]);
        }
    }
    let (old, e, actual_e) = (s.row("r"), s.row("e"), s.actual("e"));
    let version = if change_tags { "new" } else { "old" };
    s.write("main.crn", config("k2", "r.identifier", version));
    for args in [PLAN, SAVE, APPLY] {
        let text = s.unchanged(args, 1);
        mentions(
            &text,
            &[
                "mock.test.resource.r",
                "mock.test.resource.e",
                "must be replaced before it is deleted (create before destroy)",
            ],
        );
        name_conflict_error(&text);
        released_reader_advice(&text, "mock.test.resource.e");
    }
    assert_eq!(s.row("r"), old);
    assert_eq!(s.row("e"), e);
    assert_eq!(s.actual("e"), actual_e);
    assert!(!s.temp.path().join("f.plan").exists());

    s.write("main.crn", config("k2", "'ext'", version));
    let text = s.unchanged(PLAN, 0);
    mentions(&text, &["1 to replace"]);
    s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[identifier(&old)]);
    let updates = s.saved_effects("Update");
    if change_tags {
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["to"]["id"]["identity"], "e");
        assert_eq!(updates[0]["changed_attributes"], json!(["tags"]));
    } else {
        assert!(updates.is_empty());
    }
    s.write("patches.jsonl", "");
    let patch_path = s.temp.path().join("patches.jsonl");
    s.run_env(
        APPLY,
        &[("CARINA_MOCK_UPDATE_PATCH_LOG", patch_path.to_str().unwrap())],
        0,
    );
    if change_tags {
        s.mutations_are(&[
            "delete test.resource.r",
            "create test.resource.r",
            "update test.resource.e",
        ]);
    } else {
        s.mutations_are(&["delete test.resource.r", "create test.resource.r"]);
        assert_eq!(s.actual("e"), actual_e);
    }
    s.before("delete test.resource.r", "create test.resource.r");
    assert!(s.deposed("r").is_empty());
    assert_ne!(identifier(&s.row("r")), identifier(&old));
    assert_eq!(identifier(&s.row("e")), identifier(&e));
    assert_eq!(s.actual("e")["comment"], "ext");
    assert_eq!(s.actual("e")["tags"]["version"], version);
    assert!(s.json(MOCK)["states"].get(identifier(&old)).is_none());
    let patches = fs::read_to_string(patch_path).unwrap();
    let patches = patches
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    if change_tags {
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0]["resource"], "mock.test.resource.e");
        let keys = patches[0]["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|op| op["key"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(keys, ["tags"]);
    } else {
        assert!(patches.is_empty());
    }
    s.write("main.crn", config("k2", "r.identifier", version));
    let text = s.unchanged(&["plan", ".", "--detailed-exitcode"], 0);
    mentions(
        &text,
        &[
            "1 ignored attribute(s) differ",
            "Plan: 0 to add, 0 to change, 0 to destroy.",
        ],
    );
    s.unchanged(APPLY, 0);
}

#[test]
fn same_name_replacement_advice_releases_ignored_reader_without_sending_literal() {
    follow_released_reader_advice(ReaderHistory::Unchanged, false);
}

#[test]
fn ignored_literal_does_not_release_reader_that_still_uses_old_object() {
    let s = Scenario::base("released reader/advice/value still used");
    let old = s.row("r");
    assert_eq!(
        s.actual("e")["comment"],
        old["current"]["attributes"]["identifier"]
    );
    s.write(
        "main.crn",
        producer("r", "r", "k2", "")
            + &resource(
                "e",
                "e",
                "comment = 'ext' directives { ignore_changes = [comment] }",
            ),
    );
    for args in [PLAN, SAVE, APPLY] {
        let text = s.unchanged(args, 1);
        same_name_error(&text);
        assert!(text.contains("it is kept because"), "{text}");
    }
    s.edges_are("e", &["r"]);
    assert!(!s.temp.path().join("f.plan").exists());
}

#[test]
fn released_reader_advice_works_after_refresh_and_unrelated_apply() {
    for history in [
        ReaderHistory::Refreshed,
        ReaderHistory::OtherResourceUpdated,
    ] {
        follow_released_reader_advice(history, false);
    }
}

#[test]
fn released_reader_advice_with_tag_change_sends_only_tags() {
    follow_released_reader_advice(ReaderHistory::Unchanged, true);
}

#[test]
fn released_reader_advice_respects_parsed_reader_sources() {
    for (label, source, advice) in [
        (
            "bound for",
            "let es = for n in ['a', 'b'] {\n\
               mock.test.resource { name = n comment = r.identifier\n\
                 directives { ignore_changes = [comment] } }\n}\n",
            false,
        ),
        (
            "upper",
            "let e = mock.test.resource { name = 'e' comment = upper(r.identifier)\n\
               directives { ignore_changes = [comment] } }\n",
            false,
        ),
        (
            "anonymous",
            "mock.test.resource { name = 'e' comment = r.identifier\n\
               directives { ignore_changes = [comment] } }\n",
            true,
        ),
        (
            "let alias",
            "let x = r.identifier\n\
             let e = mock.test.resource { name = 'e' comment = x\n\
               directives { ignore_changes = [comment] } }\n",
            true,
        ),
    ] {
        let config = |key| producer("r", "r", key, "") + source;
        let s = Scenario::applied(&format!("released reader/parser/{label}"), &config("k1"));
        let readers = s
            .rows()
            .into_iter()
            .filter(|row| row["identity"] != "r")
            .map(|row| row["identity"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        if label == "bound for" {
            let mut addresses = readers.clone();
            addresses.sort();
            assert_eq!(addresses, ["es.a", "es.b"]);
        } else {
            assert_eq!(readers.len(), 1);
        }
        for reader in &readers {
            s.external(reader, "comment", json!("ext"));
        }
        s.write("main.crn", config("k2"));
        for args in [PLAN, SAVE, APPLY] {
            let text = s.unchanged(args, 1);
            mentions(&text, &["must be replaced before it is deleted"]);
            name_conflict_error(&text);
            if advice {
                released_reader_advice(&text, &format!("mock.test.resource.{}", readers[0]));
            } else {
                for phrase in [
                    "no longer uses",
                    "write the value that the real resource has",
                    "The value is not sent",
                    "You can write the reference again",
                ] {
                    assert!(!text.contains(phrase), "{}: {text}", s.label);
                }
            }
        }
        assert!(!s.temp.path().join("f.plan").exists());
    }
}

#[test]
fn released_reader_advice_checks_persisted_secrets_only_in_affected_ignored_paths() {
    for (label, initial, edited, secret_path) in [
        (
            "secret comment",
            "comment = secret('made-up')",
            "comment = r.identifier directives { ignore_changes = [comment] }",
            "/current/attributes/comment",
        ),
        (
            "secret sibling in ignored map",
            "tags = { p = 'old', q = secret('made-up') }",
            "tags = { p = r.identifier, q = 'made-up' } directives { ignore_changes = [tags] }",
            "/current/attributes/tags/q",
        ),
    ] {
        let s = Scenario::applied(
            &format!("released reader/persisted secret/{label}"),
            &(producer("r", "r", "k1", "") + &resource("e", "e", initial)),
        );
        let e = s.row("e");
        assert!(
            e.pointer(secret_path).unwrap()["$secret"].is_string(),
            "{}: expected a persisted secret marker at {secret_path}: {e}",
            s.label
        );
        assert!(!e.to_string().contains("made-up"), "{}: {e}", s.label);

        s.write(
            "main.crn",
            producer("r", "r", "k2", "") + &resource("e", "e", edited),
        );
        for args in [PLAN, SAVE, APPLY] {
            let text = s.unchanged(args, 1);
            mentions(
                &text,
                &[
                    "mock.test.resource.r",
                    "mock.test.resource.e",
                    "must be replaced before it is deleted (create before destroy)",
                ],
            );
            name_conflict_error(&text);
            for phrase in ["no longer uses", "made-up"] {
                assert!(!text.contains(phrase), "{}: {text}", s.label);
            }
        }
        assert!(!s.temp.path().join("f.plan").exists());
    }

    let config = |key| {
        producer("r", "r", key, "")
            + &resource(
                "e",
                "e",
                "comment = r.identifier tags = { q = secret('made-up') } \
                 directives { ignore_changes = [comment, tags] }",
            )
    };
    let s = Scenario::applied("released reader/unrelated ignored secret", &config("k1"));
    let e = s.row("e");
    assert!(e["current"]["attributes"]["tags"]["q"]["$secret"].is_string());
    assert!(!e.to_string().contains("made-up"), "{e}");
    s.external("e", "comment", json!("ext"));
    s.write("main.crn", config("k2"));
    for args in [PLAN, SAVE, APPLY] {
        let text = s.unchanged(args, 1);
        mentions(
            &text,
            &["must be replaced before it is deleted (create before destroy)"],
        );
        name_conflict_error(&text);
        released_reader_advice(&text, "mock.test.resource.e");
        assert!(!text.contains("made-up"), "{text}");
    }
    assert!(!s.temp.path().join("f.plan").exists());
}

#[test]
fn same_name_replacement_after_external_release_still_stops_for_upper() {
    let configuration = |key| {
        producer("r", "r", key, "")
            + &resource(
                "e",
                "e",
                "comment = upper(r.identifier) directives { ignore_changes = [comment] }",
            )
    };
    let s = Scenario::applied("34/upper", &configuration("k1"));
    s.external("e", "comment", json!("ext"));
    s.write("main.crn", configuration("k2"));
    let text = s.unchanged(PLAN, 1);
    mentions(&text, &["must be replaced before it is deleted"]);
    s.unchanged(APPLY, 1);
}

#[test]
fn retargeted_ignored_reader_blocks_same_name_replacement() {
    // Row 30b.
    let s = Scenario::applied(
        "30b",
        &(configuration("r", "k1", true) + &resource("n", "n", "")),
    );
    s.write(
        "main.crn",
        producer("r", "r", "k2", "") + &resource("n", "n", "") + &reader("e", "n", true),
    );
    let text = s.unchanged(PLAN, 1);
    assert_eq!(s.actual("e")["comment"], "r-id");
    same_name_error(&text);
}

#[test]
fn replacement_cannot_reuse_kept_generation_name() {
    // Row 30c.
    let (s, old) = Scenario::kept("30c");
    s.write("main.crn", configuration("r", "k3", true));
    let text = s.unchanged(PLAN, 1);
    s.deposed_is("r", &old);
    name_conflict_error(&text);
    let lower = text.to_ascii_lowercase();
    mentions(&text, &["mock.test.resource.r"]);
    mentions(&lower, &["old"]);
    assert!(lower.contains("keep") || lower.contains("kept"), "{text}");
    assert!(!lower.contains("create_before_destroy"), "{text}");
}

#[test]
fn unfinished_create_keeps_replaced_input_across_retries() {
    // Row 42.
    let (mut s, old) = Scenario::pending("42");
    let pending = s.row("d")["current"].clone();
    s.write(
        "main.crn",
        producer("a", "a2", "k2", "") + &reader("d", "a", false),
    );
    let text = s.unchanged(PLAN, 0);
    s.run(APPLY, 1);
    s.mutations_are(&["create test.resource.a"]);
    let a = s.row("a");
    s.objects_are(&[identifier(&old), identifier(&a)]);
    s.deposed_is("a", &old);
    assert_eq!(s.row("d")["current"], pending);
    s.edges_are("d", &["a"]);
    mentions(&text, &["2 to add", "0 to destroy"]);
    s.run(APPLY, 1);
    s.mutations_are(&[]);
    s.objects_are(&[identifier(&old), identifier(&a)]);
    s.deposed_is("a", &old);
    assert_eq!(s.row("d")["current"], pending);
    s.edges_are("d", &["a"]);
    s.resume = "resumed";
    s.run(APPLY, 0);
    assert_eq!(s.row("d")["current"]["kind"], "applied");
    assert_eq!(s.actual("d")["comment"], s.actual("a")["identifier"]);
    let mut ops = s.mutations();
    if !s.deposed("a").is_empty() {
        s.run(APPLY, 0);
        ops.extend(s.mutations());
    }
    assert_eq!(ops, ["delete test.resource.a"]);
    s.objects_are(&[identifier(&a), identifier(&s.row("d"))]);
    assert!(s.deposed("a").is_empty());
    s.edges_are("d", &["a"]);
}

#[test]
fn unfinished_create_blocks_same_name_replacement() {
    // Row 42, same name.
    let (s, old) = Scenario::pending("42/same name");
    s.write(
        "main.crn",
        producer("a", "a", "k2", "") + &reader("d", "a", false),
    );
    let text = s.unchanged(PLAN, 1);
    assert_eq!(s.row("a"), old);
    mentions(&text, &["mock.test.resource.a", "mock.test.resource.d"]);
    let lower = text.to_ascii_lowercase();
    mentions(&lower, &["name", "restore", "definition", "creat"]);
    assert!(
        ["finish", "complete", "resume"]
            .iter()
            .any(|word| lower.contains(*word)),
        "{text}"
    );
    assert!(
        lower.contains("first") || lower.contains("before"),
        "{text}"
    );
}

#[test]
fn kept_old_generation_blocks_removal_of_its_input() {
    // Row 32, chain.
    let s = Scenario::applied(
        "32/chain removal",
        &(producer("v", "v", "k1", "")
            + &producer("r", "r", "k1", "comment = v.identifier")
            + &reader("e", "r", true)),
    );
    s.write("main.crn", configuration("r2", "k2", true));
    let text = s.unchanged(PLAN, 1);
    mentions(&text, &["mock.test.resource.v", "mock.test.resource.r"]);
    mentions(&text.to_ascii_lowercase(), &["old"]);
    used(&text);
}

#[test]
fn kept_generation_chain_releases_in_dependency_order() {
    // Rows 32, 97, chain.
    let s = Scenario::applied(
        "32/chain replacements",
        &(producer("v", "v", "k1", "")
            + &producer("r", "r", "k1", "comment = v.identifier")
            + &reader("e", "r", true)),
    );
    let (old_r, old_v, e) = (s.row("r"), s.row("v"), s.row("e"));
    let next = |ignored| producer("v", "v2", "k2", "") + &configuration("r2", "k2", ignored);
    s.write("main.crn", next(true));
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.r", "create test.resource.v"]);
    let (r, v) = (s.row("r"), s.row("v"));
    s.objects_are(&[
        identifier(&old_r),
        identifier(&old_v),
        identifier(&r),
        identifier(&v),
        identifier(&e),
    ]);
    s.deposed_is("r", &old_r);
    s.deposed_is("v", &old_v);
    s.edges_are("r", &[]);
    s.edges_are("e", &["r"]);
    assert_eq!(s.actual("e")["comment"], "r-id");
    mentions(&text, &["2 to add", "0 to destroy"]);
    s.unchanged(APPLY, 0);
    s.write("main.crn", next(false));
    s.run(APPLY, 0);
    let mut ops = s.mutations();
    if !s.deposed("r").is_empty() || !s.deposed("v").is_empty() {
        s.run(APPLY, 0);
        ops.extend(s.mutations());
    }
    let mut sorted = ops.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            "delete test.resource.r",
            "delete test.resource.v",
            "update test.resource.e"
        ]
    );
    ordered(&ops, "update test.resource.e", "delete test.resource.r");
    ordered(&ops, "delete test.resource.r", "delete test.resource.v");
    s.objects_are(&[identifier(&r), identifier(&v), identifier(&e)]);
    assert!(s.deposed("r").is_empty());
    assert!(s.deposed("v").is_empty());
    assert_eq!(s.actual("e")["comment"], s.actual("r")["identifier"]);
}

#[test]
fn removing_producer_definition_with_kept_generation_stops() {
    // Row 99.
    let (s, old) = Scenario::kept("99");
    s.write("main.crn", resource("n", "n", "") + &reader("e", "n", true));
    let text = s.unchanged(PLAN, 1);
    s.deposed_is("r", &old);
    mentions(
        &text,
        &["mock.test.resource.r", "mock.test.resource.e", "comment"],
    );
    used(&text);
}

#[test]
fn only_referenced_generation_survives_second_replacement() {
    // Rows 32, 97, two replacements.
    let (s, first) = Scenario::kept("32/two generations");
    let (second, e) = (s.row("r"), s.row("e"));
    s.write("main.crn", configuration("r3", "k3", true));
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[identifier(&second)]);
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.r", "delete test.resource.r"]);
    let third = s.row("r");
    s.objects_are(&[identifier(&first), identifier(&third), identifier(&e)]);
    assert_eq!(s.actual("r")["name"], "r3");
    assert_ne!(identifier(&third), identifier(&second));
    s.deposed_is("r", &first);
    assert_eq!(s.row("e")["current"], e["current"]);
    assert_eq!(s.actual("e")["comment"], "r-id");
    s.edges_are("e", &["r"]);
    mentions(&text, &["0 to add", "1 to replace", "0 to destroy"]);
    kept_line(&text, "r", "e", "comment");
}

#[test]
fn unrooted_old_generation_cycle_has_both_deletes_in_plan() {
    // Rows 32, 97, old generations without a live reader.
    let s = Scenario::old_cycle("97/unrooted cycle");
    let (r, v) = (s.row("r"), s.row("v"));
    s.edges_are("r", &[]);
    s.edges_are("v", &[]);
    s.objects_are(&[
        identifier(&r),
        identifier(&v),
        "old-r-object",
        "old-v-object",
    ]);
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&["old-r-object", "old-v-object"]);
    mentions(&text, &["0 to add", "2 to destroy"]);
}

#[test]
fn unrooted_old_generation_cycle_does_not_block_unrelated_create() {
    let main = producer("r", "r2", "k2", "") + &producer("v", "v2", "k2", "");
    let s = Scenario::old_cycle("49/unrooted cycle");
    let (r, v) = (s.row("r"), s.row("v"));
    s.write("main.crn", main + &resource("z", "z", ""));
    let text = s.unchanged(PLAN, 0);
    mentions(&text, &["1 to add", "2 to destroy"]);
    let text = s.run(APPLY, 1);
    mentions(&text, &["dependency cycle among"]);
    s.mutations_are(&["create test.resource.z"]);
    assert_eq!(s.row("r"), r);
    assert_eq!(s.row("v"), v);
    s.objects_are(&[
        identifier(&r),
        identifier(&v),
        identifier(&s.row("z")),
        "old-r-object",
        "old-v-object",
    ]);
    let text = s.unchanged(DESTROY, 1);
    mentions(
        &text,
        &["Circular dependency detected", "Nothing was deleted."],
    );
}

#[test]
fn old_only_cycle_with_both_definitions_removed_is_admitted() {
    // Row 34: apply deliberately leaves old-only cycles to the runtime backstop.
    let s = Scenario::old_cycle("34");
    let (r, v) = (s.row("r"), s.row("v"));
    s.write("main.crn", "");
    let text = s.unchanged(PLAN, 0);
    mentions(&text, &["0 to add", "4 to destroy"]);
    s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[
        identifier(&r),
        identifier(&v),
        "old-r-object",
        "old-v-object",
    ]);
}

#[test]
fn old_only_destroy_cycle_guidance_recovers_after_manual_deletion() {
    let s = Scenario::old_cycle("60");
    let (r, v) = (s.row("r"), s.row("v"));
    let text = s.unchanged(DESTROY, 1);
    mentions(
        &text,
        &[
            "Circular dependency detected",
            "Nothing was deleted.",
            "These are old objects that replacements left behind, and no change of the configuration can release them.",
            "delete one of them outside Carina, run `carina state refresh`, run `carina apply` with the definitions of these resources in place, then run `carina destroy`",
            "The state records their identifiers.",
            "the old object of `mock.test.resource.r`",
            "the old object of `mock.test.resource.v`",
        ],
    );
    for inappropriate in [
        "To continue, do one of:",
        "restore the previous configuration",
        "take that attribute out of `ignore_changes`",
        "old-r-object",
        "old-v-object",
    ] {
        assert!(!text.contains(inappropriate), "{text}");
    }
    let mut mock = s.json(MOCK);
    mock["states"]
        .as_object_mut()
        .unwrap()
        .remove("old-r-object")
        .unwrap();
    s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
    s.run(&["state", "refresh", "."], 0);
    s.mutations_are(&[]);
    assert!(s.deposed("r").is_empty());
    s.objects_are(&[identifier(&r), identifier(&v), "old-v-object"]);
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.v"]);
    assert!(s.deposed("r").is_empty());
    assert!(s.deposed("v").is_empty());
    s.objects_are(&[identifier(&r), identifier(&v)]);
    s.run(DESTROY, 0);
    s.mutations_are(&["delete test.resource.r", "delete test.resource.v"]);
    assert!(s.rows().is_empty());
    s.objects_are(&[]);
}

#[test]
fn a_kept_old_object_on_another_provider_instance_survives_state_writes() {
    let mut failures = Vec::new();
    for (variant, renamed, unrelated, update_reader, replace_again) in [
        ("rename only", true, false, false, false),
        ("unrelated create", false, true, false, false),
        ("reader update", false, false, true, false),
        ("second replacement", false, false, false, true),
        ("rename and unrelated create", true, true, false, false),
    ] {
        for saved in [false, true] {
            // Keep the same state writes as controls when the current and old
            // objects both belong to the default provider instance.
            for east in [false, true] {
                let label = format!("#5020/{variant}/saved={saved}/east={east}");
                if std::panic::catch_unwind(|| {
                    let (s, old) = Scenario::kept_on_instance(&label, east.then_some("east"));
                    let provider = if east {
                        "directives { provider = east }"
                    } else {
                        ""
                    };
                    let ignored = "comment = 'x' directives { ignore_changes = [comment] }";

                    let binding = if renamed { "m" } else { "a" };
                    let (name, key) = if replace_again {
                        ("a3", "k3")
                    } else {
                        ("a2", "k2")
                    };
                    let parent = if update_reader { "parent = 'p'" } else { "" };
                    let extra = if unrelated {
                        resource("u", "u", "")
                    } else {
                        String::new()
                    };
                    let current = producer(binding, name, key, provider) + &extra;
                    let main =
                        current.clone() + &resource("e", "e", &format!("{ignored} {parent}"));
                    let moved = if renamed {
                        "moved { from = mock.test.resource 'a' to = mock.test.resource 'm' }\n"
                    } else {
                        ""
                    };
                    let serial = s.json(STATE)["serial"].clone();
                    for remove_moved in [false, true] {
                        s.write(
                            "main.crn",
                            main.clone() + if remove_moved { "" } else { moved },
                        );
                        if saved {
                            s.unchanged(SAVE, 0);
                        }
                        s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
                        if remove_moved {
                            s.mutations_are(&[]);
                        } else {
                            let expected: &[&str] = if unrelated {
                                &["create test.resource.u"]
                            } else if update_reader {
                                &["update test.resource.e"]
                            } else if replace_again {
                                &["create test.resource.a", "delete test.resource.a"]
                            } else {
                                &[]
                            };
                            s.mutations_are(expected);
                            assert_ne!(
                                s.json(STATE)["serial"],
                                serial,
                                "{label}: state must be written"
                            );
                        }
                        s.kept_object_is(binding, &old);
                        assert_eq!(s.deposed(binding).len(), 1, "{label}");
                        s.edge_is_on("e", binding, None);
                        assert_eq!(
                            s.actual("e")["comment"],
                            old["current"]["attributes"]["identifier"]
                        );
                        assert_eq!(s.actual(binding)["name"], name);
                        if update_reader {
                            assert_eq!(s.actual("e")["parent"], "p");
                        }
                        assert_eq!(
                            s.row(binding)["directives"]["provider_instance"],
                            json!(east.then_some("east"))
                        );
                        assert_eq!(s.rows().len(), if unrelated { 3 } else { 2 }, "{label}");
                        if renamed {
                            assert!(
                                !s.rows().iter().any(|row| row["identity"] == "a"),
                                "{label}"
                            );
                        }
                        let text = s.unchanged(SAVE, 0);
                        s.saved_deletes_are(&[]);
                        mentions(&text, &["Plan: 0 to add, 0 to change, 0 to destroy."]);
                    }

                    s.write(
                        "main.crn",
                        current + &resource("e", "e", &format!("comment = 'y' {parent}")),
                    );
                    if saved {
                        s.unchanged(SAVE, 0);
                        s.saved_deletes_are(&[identifier(&old)]);
                    }
                    s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
                    let delete = format!("delete test.resource.{binding}");
                    s.mutations_are(&["update test.resource.e", &delete]);
                    s.before("update test.resource.e", &delete);
                    assert_eq!(s.actual("e")["comment"], "y");
                    s.edges_are("e", &[]);
                    assert!(s.deposed(binding).is_empty(), "{label}");
                    assert!(
                        s.json(MOCK)["states"].get(identifier(&old)).is_none(),
                        "{label}"
                    );
                    let rows = s.rows();
                    let ids: Vec<_> = rows.iter().map(identifier).collect();
                    assert!(!ids.contains(&identifier(&old)), "{label}: {rows:?}");
                    s.objects_are(&ids);
                    let text = s.unchanged(PLAN, 0);
                    mentions(&text, &["No changes. Infrastructure is up-to-date."]);
                })
                .is_err()
                {
                    failures.push(label);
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
fn a_kept_old_object_on_another_provider_instance_survives_reader_delete_failure() {
    for destroy in [false, true] {
        let label = format!("#5020/reader delete failure/destroy={destroy}");
        let (s, old) = Scenario::kept_on_instance(&label, Some("east"));
        s.write("unrelated.crn", resource("u", "u", ""));
        s.run(APPLY, 0);
        s.mutations_are(&["create test.resource.u"]);
        s.kept_object_is("a", &old);
        s.edge_is_on("e", "a", None);
        assert_eq!(s.row("a")["directives"]["provider_instance"], "east");
        assert_eq!(
            s.actual("e")["comment"],
            old["current"]["attributes"]["identifier"]
        );

        let args = if destroy {
            s.run(&["state", "refresh", "."], 0);
            s.mutations_are(&[]);
            s.kept_object_is("a", &old);
            s.edge_is_on("e", "a", None);
            DESTROY
        } else {
            s.write(
                "main.crn",
                producer("a", "a2", "k2", "directives { provider = east }"),
            );
            APPLY
        };
        let text = s.run_env(
            args,
            &[("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.e")],
            1,
        );
        mentions(
            &text,
            &["CARINA_MOCK_DELETE_FAIL_FOR requested delete failure for test.resource.e"],
        );
        s.kept_object_is("a", &old);
        s.edge_is_on("e", "a", None);
        if !destroy {
            s.mutations_are(&[]);
        }

        s.run(args, 0);
        if destroy {
            assert!(s.rows().is_empty());
            s.objects_are(&[]);
        } else {
            s.mutations_are(&["delete test.resource.e", "delete test.resource.a"]);
            s.before("delete test.resource.e", "delete test.resource.a");
            assert!(s.deposed("a").is_empty());
            let (a, u) = (s.row("a"), s.row("u"));
            assert_eq!(s.rows().len(), 2);
            s.objects_are(&[identifier(&a), identifier(&u)]);
        }
    }
}

#[test]
fn two_kept_old_objects_on_different_provider_instances_survive_state_writes() {
    let s = Scenario::new(
        "#5020/two kept provider instances",
        &(producer("a", "a", "k1", "") + &reader("e", "a", true)),
    );
    s.write(
        "providers.crn",
        "provider mock {}\nlet east = provider mock {}\n",
    );
    s.run(APPLY, 0);
    let first = s.row("a");
    assert!(first["directives"]["provider_instance"].is_null());
    let e = resource(
        "e",
        "e",
        "comment = 'x' directives { ignore_changes = [comment] }",
    );
    // h acquires the east object's value as that object is created.
    s.write(
        "main.crn",
        producer("a", "a2", "k2", "directives { provider = east }") + &e + &reader("h", "a", true),
    );
    s.run(APPLY, 0);
    let second = s.row("a");
    assert_eq!(second["directives"]["provider_instance"], "east");
    s.kept_object_is("a", &first);
    s.edge_is_on("e", "a", None);
    s.edge_is_on("h", "a", Some("east"));
    assert_eq!(
        s.actual("h")["comment"],
        second["current"]["attributes"]["identifier"]
    );

    s.write(
        "main.crn",
        producer("a", "a3", "k3", "")
            + &e
            + &resource(
                "h",
                "h",
                "comment = 'x' directives { ignore_changes = [comment] }",
            ),
    );
    s.run(APPLY, 0);
    s.kept_object_is("a", &first);
    s.kept_object_is("a", &second);
    s.write("unrelated.crn", resource("u", "u", ""));
    for pass in 1..=2 {
        s.run(APPLY, 0);
        s.mutations_are(if pass == 1 {
            &["create test.resource.u"]
        } else {
            &[]
        });
        s.kept_object_is("a", &first);
        s.kept_object_is("a", &second);
        assert_eq!(s.deposed("a").len(), 2);
        assert_eq!(s.rows().len(), 4);
        assert!(s.row("a")["directives"]["provider_instance"].is_null());
        assert_eq!(s.actual("a")["name"], "a3");
        s.edge_is_on("e", "a", None);
        s.edge_is_on("h", "a", Some("east"));
        assert_eq!(
            s.actual("e")["comment"],
            first["current"]["attributes"]["identifier"]
        );
        assert_eq!(
            s.actual("h")["comment"],
            second["current"]["attributes"]["identifier"]
        );
        let text = s.unchanged(SAVE, 0);
        s.saved_deletes_are(&[]);
        mentions(&text, &["Plan: 0 to add, 0 to change, 0 to destroy."]);
    }
}

#[test]
fn moved_resource_keeps_old_generation_under_new_address() {
    // Row 32, moved after replacement.
    let (s, old) = Scenario::kept("32/moved");
    let (r, e) = (s.row("r"), s.row("e"));
    s.write(
        "main.crn",
        producer("rr", "r2", "k2", "")
            + &reader("e", "rr", true)
            + "moved { from = mock.test.resource 'r' to = mock.test.resource 'rr' }\n",
    );
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    s.run(APPLY, 0);
    s.mutations_are(&[]);
    s.objects_are(&[identifier(&old), identifier(&r), identifier(&e)]);
    assert!(!s.rows().iter().any(|row| row["identity"] == "r"));
    assert_eq!(s.rows().len(), 2);
    assert_eq!(s.row("rr")["current"], r["current"]);
    s.deposed_is("rr", &old);
    s.edges_are("e", &["rr"]);
    assert_eq!(s.row("e")["current"], e["current"]);
    kept_line(&text, "rr", "e", "comment");
    let text = s.unchanged(&["plan", ".", "--detailed-exitcode"], 0);
    mentions(&text, &["Plan: 0 to add, 0 to change, 0 to destroy."]);
    kept_line(&text, "rr", "e", "comment");
}

#[test]
fn moving_and_replacing_preserves_ignored_old_generation() {
    // Row 32, move and replacement together.
    let s = Scenario::base("32/move and replace");
    let (r, e) = (s.row("r"), s.row("e"));
    s.write(
        "main.crn",
        producer("rr", "r2", "k2", "")
            + &reader("e", "rr", true)
            + "moved { from = mock.test.resource 'r' to = mock.test.resource 'rr' }\n",
    );
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    s.run(SAVED_APPLY, 0);
    s.mutations_are(&["create test.resource.rr"]);
    let rr = s.row("rr");
    s.objects_are(&[identifier(&r), identifier(&rr), identifier(&e)]);
    assert!(!s.rows().iter().any(|row| row["identity"] == "r"));
    assert_eq!(s.rows().len(), 2);
    assert_eq!(s.actual("rr")["name"], "r2");
    s.deposed_is("rr", &r);
    s.edges_are("e", &["rr"]);
    assert_eq!(s.row("e")["current"], e["current"]);
    mentions(&text, &["1 to add", "0 to destroy"]);
    kept_line(&text, "rr", "e", "comment");
}

#[test]
fn name_prefix_replacement_keeps_old_name() {
    // Row 33.
    let config = |key| {
        format!("let r = mock.test.resource {{ name_prefix = 'r-' replacement_key = '{key}' }}\n")
            + &reader("e", "r", true)
    };
    let s = Scenario::applied("33", &config("k1"));
    let (r, e, old_name) = (s.row("r"), s.row("e"), s.actual("r")["name"].clone());
    s.write("main.crn", config("k2"));
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.r"]);
    let current = s.row("r");
    s.objects_are(&[identifier(&r), identifier(&current), identifier(&e)]);
    assert_ne!(s.actual("r")["name"], old_name);
    assert!(s.actual("r")["name"].as_str().unwrap().starts_with("r-"));
    assert_eq!(s.json(MOCK)["states"][identifier(&r)]["name"], old_name);
    assert_eq!(
        s.actual("e")["comment"],
        r["current"]["attributes"]["identifier"]
    );
    assert_eq!(s.row("e")["current"], e["current"]);
    s.deposed_is("r", &r);
    s.edges_are("e", &["r"]);
    mentions(&text, &["1 to add", "0 to destroy"]);
    kept_line(&text, "r", "e", "comment");
}

#[test]
fn literal_for_index_child_keeps_old_generation() {
    // Row 32, literal for child.
    let config = |key| {
        format!(
            "let cs = for (i, k) in ['{key}'] {{\n\
             mock.test.resource {{ name = \"c-${{i}}-${{k}}\" replacement_key = k }}\n}}\n"
        ) + &reader("e", "cs[0]", true)
    };
    let s = Scenario::applied("32/for cs[0]", &config("x"));
    let (old, e) = (s.row("cs[0]"), s.row("e"));
    s.write("main.crn", config("y"));
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    s.run(SAVED_APPLY, 0);
    s.mutations_are(&["create test.resource.cs[0]"]);
    let current = s.row("cs[0]");
    s.objects_are(&[identifier(&old), identifier(&current), identifier(&e)]);
    assert_eq!(s.actual("cs[0]")["name"], "c-0-y");
    assert_eq!(s.json(MOCK)["states"][identifier(&old)]["name"], "c-0-x");
    assert_eq!(s.actual("e")["comment"], "c-0-x-id");
    assert_eq!(s.row("e")["current"], e["current"]);
    s.deposed_is("cs[0]", &old);
    s.edges_are("e", &["cs[0]"]);
    mentions(&text, &["1 to add", "0 to destroy"]);
    kept_line(&text, "cs[0]", "e", "comment");
}

fn unknown_for_error(text: &str) {
    mentions(
        text,
        &[
            "mock.test.resource.cs[1]",
            "mock.test.resource.e",
            "comment",
            "known only during apply",
            "restore the previous list",
            "out of `ignore_changes`",
            "remove the definitions of the resources that use",
        ],
    );
    used(text);
    assert!(!text.contains("removed {"), "{text}");
    assert!(
        !text.contains("was removed from the configuration"),
        "{text}"
    );
}

#[test]
fn unknown_for_list_rejects_used_child_before_any_write() {
    let s = Scenario::applied("for/unknown list used child", KNOWN_FOR);
    assert_eq!(s.actual("e")["comment"], "c-1-y-id");
    s.write("main.crn", UNKNOWN_FOR);
    for args in [PLAN, APPLY, SAVE] {
        let text = s.unchanged_env(args, GENERATED_STRINGS, 1);
        unknown_for_error(&text);
    }
    assert!(!s.temp.path().join("f.plan").exists());
}

#[test]
fn unknown_for_list_allows_replacement_after_external_release() {
    let s = Scenario::applied("for/unknown list released child", KNOWN_FOR);
    s.external("e", "comment", json!("ext"));
    s.write("main.crn", UNKNOWN_FOR);
    s.unchanged_env(PLAN, GENERATED_STRINGS, 0);
    s.run_env(APPLY, GENERATED_STRINGS, 0);
    s.mutations_are(&[
        "create test.deferred_source.src",
        "delete test.resource.cs[0]",
        "delete test.resource.cs[1]",
        "create test.resource.cs[0]",
        "create test.resource.cs[1]",
    ]);
    for child in ["cs[0]", "cs[1]"] {
        s.before(
            &format!("delete test.resource.{child}"),
            &format!("create test.resource.{child}"),
        );
        assert!(s.deposed(child).is_empty());
    }
    assert_eq!(s.actual("cs[0]")["name"], "c-0-x");
    assert_eq!(s.actual("cs[1]")["name"], "c-1-y");
    assert_eq!(s.actual("e")["comment"], "ext");
    assert_eq!(s.rows().len(), 4);
    s.objects_are(&[
        identifier(&s.row("src")),
        identifier(&s.row("cs[0]")),
        identifier(&s.row("cs[1]")),
        identifier(&s.row("e")),
    ]);
    let text = s.unchanged_env(&["plan", ".", "--detailed-exitcode"], GENERATED_STRINGS, 0);
    mentions(&text, &["Plan: 0 to add, 0 to change, 0 to destroy."]);
}

#[test]
fn saved_unknown_for_list_rejects_child_used_again_before_any_write() {
    let s = Scenario::applied("for/saved unknown list used again", KNOWN_FOR);
    s.external("e", "comment", json!("ext"));
    s.write("main.crn", UNKNOWN_FOR);
    s.unchanged_env(SAVE, GENERATED_STRINGS, 0);
    let replacements = s.saved_effects("DeferredReplace");
    assert_eq!(replacements.len(), 1);
    assert!(
        replacements[0]["deletes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|old| old["id"]["identity"] == "cs[1]"),
        "{replacements:#?}",
    );
    s.external("e", "comment", json!("c-1-y-id"));
    let text = s.unchanged_env(SAVED_APPLY, GENERATED_STRINGS, 1);
    unknown_for_error(&text);
}

#[test]
fn destroy_deletes_reader_before_current_and_old_objects() {
    // Row 96.
    let (s, _) = Scenario::kept("96");
    s.run(DESTROY, 0);
    assert_eq!(
        s.mutations(),
        [
            "delete test.resource.e",
            "delete test.resource.r",
            "delete test.resource.r"
        ]
    );
    s.objects_are(&[]);
    assert!(s.rows().is_empty());
}

#[test]
fn ordinary_replacement_updates_reader_and_deletes_old() {
    // Row 32, control without ignore_changes.
    let s = Scenario::applied("32/ordinary reader", &configuration("r", "k1", false));
    let old = s.row("r");
    s.write("main.crn", configuration("r2", "k2", false));
    let text = s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&[
        "create test.resource.r",
        "update test.resource.e",
        "delete test.resource.r",
    ]);
    s.before("create test.resource.r", "update test.resource.e");
    s.before("update test.resource.e", "delete test.resource.r");
    s.released(&old);
    assert_eq!(s.actual("e")["comment"], s.actual("r")["identifier"]);
    s.edges_are("e", &["r"]);
    mentions(
        &text,
        &["0 to add", "1 to change", "1 to replace", "0 to destroy"],
    );
}

fn removed_configuration() -> String {
    resource("n", "n", "") + &reader("e", "n", true) + "removed { from = mock.test.resource 'r' }\n"
}

fn forgotten_line(text: &str) {
    assert!(
        text.lines().any(|line| {
            line.contains("mock.test.resource.r")
                && line.contains("mock.test.resource.e")
                && line.contains("comment")
                && line.contains("removed from state without deleting")
        }),
        "missing forgotten old object and its reader:\n{text}"
    );
}

fn clean_after_remove(s: &Scenario) {
    let text = s.unchanged(&["plan", ".", "--detailed-exitcode"], 0);
    assert!(
        text.contains("No changes")
            || text
                .lines()
                .any(|line| line == "Plan: 0 to add, 0 to change, 0 to destroy."),
        "{text}",
    );
    assert!(!text.contains("old object"), "{text}");
    assert!(!text.contains("mock.test.resource.r"), "{text}");
    s.unchanged(APPLY, 0);
}

fn remove_used_generation(saved: bool) {
    let (s, old) = Scenario::kept(if saved {
        "32/removed saved"
    } else {
        "32/removed"
    });
    let (r, e) = (s.row("r"), s.row("e"));
    s.write("main.crn", removed_configuration());
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[]);
    assert_eq!(s.saved_effects("Remove").len(), 1);
    mentions(&text, &["1 to remove from state", "0 to destroy"]);
    forgotten_line(&text);
    s.run(if saved { SAVED_APPLY } else { APPLY }, 0);
    s.mutations_are(&["create test.resource.n"]);
    s.objects_are(&[
        identifier(&old),
        identifier(&r),
        identifier(&e),
        identifier(&s.row("n")),
    ]);
    assert!(!s.rows().iter().any(|row| row["identity"] == "r"));
    assert_eq!(s.actual("e")["comment"], "r-id");
    clean_after_remove(&s);
}

#[test]
fn removed_row_forgets_used_generation_without_deleting_it() {
    remove_used_generation(false);
}

#[test]
fn saved_removed_row_forgets_used_generation_without_deleting_it() {
    remove_used_generation(true);
}

#[test]
fn saved_removed_row_rejects_released_ownerless_generation() {
    let (s, old) = Scenario::kept("32/removed saved released");
    s.write("main.crn", removed_configuration());
    let text = s.unchanged(SAVE, 0);
    forgotten_line(&text);
    s.saved_deletes_are(&[]);
    s.external("e", "comment", json!("ext"));
    let text = s.unchanged(SAVED_APPLY, 1);
    mentions(
        &text,
        &["mock.test.resource.r", "no current owner", "new plan"],
    );
    s.deposed_is("r", &old);
    assert!(!s.rows().iter().any(|row| row["identity"] == "n"));
}

#[test]
fn saved_removed_row_rejects_reacquired_old_value_before_any_write() {
    let (s, old) = Scenario::kept("32/removed saved used again");
    s.external("e", "comment", json!("ext"));
    s.write("main.crn", removed_configuration());
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&[identifier(&old)]);
    assert_eq!(s.saved_effects("Remove").len(), 1);
    assert!(
        !text.contains("removed from state without deleting it"),
        "{text}"
    );
    s.external(
        "e",
        "comment",
        old["current"]["attributes"]["identifier"].clone(),
    );
    let text = s.unchanged(SAVED_APPLY, 1);
    used_again_error(&text);
    s.deposed_is("r", &old);
    assert!(!s.rows().iter().any(|row| row["identity"] == "n"));
}

#[test]
fn removed_row_deletes_only_the_unused_old_generation() {
    let (s, old) = Scenario::kept("32/removed two old generations");
    let (r, e) = (s.row("r"), s.row("e"));
    let mut state = s.json(STATE);
    let mut mock = s.json(MOCK);
    let mut attributes = r["current"]["attributes"].clone();
    attributes["identifier"] = json!("unused-r-id");
    attributes["name"] = json!("unused-r");
    mock["states"]["unused-r-object"] = attributes.clone();
    row_mut(&mut state, "r")["deposed"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "key": "unused-old-r", "identifier": "unused-r-object",
            "attributes": attributes, "dependency_bindings": []
        }));
    s.write(STATE, serde_json::to_vec_pretty(&state).unwrap());
    s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
    s.write("main.crn", removed_configuration());
    let text = s.unchanged(SAVE, 0);
    s.saved_deletes_are(&["unused-r-object"]);
    mentions(&text, &["1 to remove from state", "1 to destroy"]);
    forgotten_line(&text);
    s.run(SAVED_APPLY, 0);
    s.mutations_are(&["create test.resource.n", "delete test.resource.r"]);
    s.objects_are(&[
        identifier(&old),
        identifier(&r),
        identifier(&e),
        identifier(&s.row("n")),
    ]);
    assert!(!s.rows().iter().any(|row| row["identity"] == "r"));
    clean_after_remove(&s);
}
