//! Removed producers must stay safe for ignored and unfinished readers (#4978, #4977, #5013).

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
const COMMANDS: &[&[&str]] = &[PLAN, SAVE, APPLY];
const RESUME_MODES: &[&str] = &[
    "unchanged",
    "resumed",
    "resend",
    "no_resource",
    "not_created",
    "pending",
    "identifier_reported_read_failed",
];

fn assert_two_member_delete_cycle(text: &str, a: &str) {
    let d = "`mock.test.resource.d`";
    assert!(
        [(a, d), (d, a)].into_iter().any(|(first, second)| {
            text.contains(&format!(
                "these resources cannot be deleted, because each of them must wait until another is deleted: {first} -> {second} -> {first}."
            ))
        }),
        "{text}"
    );
}

fn resource(binding: &str, name: &str, fields: &str) -> String {
    format!("let {binding} = mock.test.resource {{ name = '{name}' {fields} }}\n")
}

fn producer(source: &str) -> String {
    resource(source, source, "")
}

fn reader(fields: &str, ignored: &str) -> String {
    let directives = if ignored.is_empty() {
        String::new()
    } else {
        format!("directives {{ ignore_changes = [{ignored}] }}")
    };
    resource("d", "d", &format!("{fields} {directives}"))
}

fn configuration(source: &str, fields: &str, ignored: &str) -> String {
    producer(source) + &reader(&fields.replace("SOURCE", source), ignored)
}

fn shaped(shape: &str, source: &str, ignored: bool) -> String {
    let path = if ignored { "comment" } else { "" };
    let readers = match shape {
        "plain" => reader(&format!("comment = {source}.identifier"), path),
        "module" => {
            format!("let m = use {{ source = './m' }}\nlet mm = m {{ c = {source}.identifier }}\n")
        }
        "for" => {
            let keys = if ignored { "['x', 'y']" } else { "['x']" };
            let body = reader(&format!("comment = {source}.identifier"), path)
                .replace("let d = ", "")
                .replace("name = 'd'", "name = \"d-${k}\"");
            format!("let ds = for k in {keys} {{\n{body}}}\n")
        }
        _ => panic!("unknown shape {shape}"),
    };
    producer(source) + &readers
}

struct Scenario {
    temp: TempDir,
    label: String,
    removed: &'static str,
    resume: &'static str,
}

impl Scenario {
    fn new(label: &str, main: &str) -> Self {
        let s = Self {
            temp: tempfile::tempdir().unwrap(),
            label: label.to_owned(),
            removed: "a",
            resume: "unchanged",
        };
        s.write("providers.crn", "provider mock {}\n");
        s.write(
            "backend.crn",
            format!("backend local {{ path = '{STATE}' }}\n"),
        );
        s.write("main.crn", main);
        fs::create_dir(s.temp.path().join("m")).unwrap();
        s.module(false);
        s.run(&["init", "."], 0);
        s
    }

    fn applied(label: &str, main: &str) -> Self {
        let s = Self::new(label, main);
        s.run(APPLY, 0);
        s
    }

    fn mutual(label: &str, fields: &str) -> Self {
        let s = Self::new(label, &resource("a", "a", fields));
        s.write(
            "readers.crn",
            reader(&format!("comment = a.identifier {fields}"), "comment"),
        );
        s.run(APPLY, 0);
        s.write(
            "main.crn",
            resource("a", "a", &format!("comment = d.identifier {fields}")),
        );
        s.write(
            "readers.crn",
            reader(&format!("comment = 'x' {fields}"), "comment"),
        );
        s.run(APPLY, 0);
        s.mutations_are(&["update test.resource.a"]);
        s.edges_are("a", &["d"]);
        s.edges_are("d", &["a"]);
        assert_eq!(s.actual("d")["comment"], s.actual("a")["identifier"]);
        s
    }

    fn ring(label: &str, fields: &str) -> Self {
        let s = Self::applied(
            label,
            &(resource("a", "a", fields)
                + &resource("b", "b", &format!("comment = d.identifier {fields}"))
                + &reader(&format!("comment = a.identifier {fields}"), "comment")),
        );
        s.write(
            "main.crn",
            resource("a", "a", &format!("comment = b.identifier {fields}"))
                + &resource("b", "b", &format!("comment = d.identifier {fields}"))
                + &reader(&format!("comment = 'x' {fields}"), "comment"),
        );
        s.run(APPLY, 0);
        s.mutations_are(&["update test.resource.a"]);
        s.edges_are("a", &["b"]);
        s.edges_are("b", &["d"]);
        s.edges_are("d", &["a"]);
        s
    }

    fn replaced_mutual(label: &str) -> Self {
        let s = Self::mutual(label, "replacement_key = 'k1'");
        let (a, d) = (s.row("a"), s.actual("d"));
        s.write(
            "main.crn",
            resource("a", "a2", "replacement_key = 'k2' comment = d.identifier"),
        );
        s.unchanged(PLAN, 0);
        s.run(APPLY, 0);
        s.mutations_are(&["create test.resource.a"]);
        let row = s.row("a");
        let old = row["deposed"].as_array().unwrap();
        assert_eq!(old.len(), 1, "{}: {row}", s.label);
        assert_eq!(old[0]["identifier"], a["current"]["identifier"]);
        assert_eq!(s.actual("a")["name"], "a2");
        assert_ne!(row["current"]["identifier"], a["current"]["identifier"]);
        assert_eq!(s.actual("d"), d);
        assert_eq!(
            s.json(MOCK)["states"][a["current"]["identifier"].as_str().unwrap()],
            a["current"]["attributes"]
        );
        assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 3);
        s
    }

    fn pending(label: &str, shape: &str) -> Self {
        let s = Self::applied(label, &producer("a"));
        s.write("main.crn", shaped(shape, "a", false));
        let text = s.run_env(APPLY, &[("CARINA_MOCK_CREATE_MODE", "pending")], 1);
        assert!(
            text.contains("unfinished create recorded in state"),
            "{text}"
        );
        let identity = match shape {
            "plain" => "d",
            "module" => "mm.d",
            "for" => "ds.x",
            _ => unreachable!(),
        };
        let row = s.row(identity);
        assert_eq!(row["current"]["kind"], "create_in_flight", "{}", s.label);
        assert!(
            row["dependency_bindings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|edge| { edge["identity"] == "a" && edge["kind"] == "Value" }),
            "{}: {row}",
            s.label
        );
        s
    }

    fn module(&self, ignored: bool) {
        self.write(
            "m/main.crn",
            "arguments {\n  c: String\n}\n".to_owned()
                + &reader("comment = c", if ignored { "comment" } else { "" }),
        );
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

    fn edges_are(&self, identity: &str, expected: &[&str]) {
        let row = self.row(identity);
        let mut actual: Vec<_> = row["dependency_bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|edge| edge["identity"].as_str().unwrap())
            .collect();
        actual.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{}: {identity}", self.label);
    }

    fn actual(&self, identity: &str) -> Value {
        let row = self.row(identity);
        self.json(MOCK)["states"][row["current"]["identifier"].as_str().unwrap()].clone()
    }

    fn external(&self, identity: &str, attribute: &str, value: Value) {
        let row = self.row(identity);
        let id = row["current"]["identifier"].as_str().unwrap();
        let mut mock = self.json(MOCK);
        mock["states"][id][attribute] = value;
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
            .env("CARINA_MOCK_GENERATED_STRINGS", r#"["x","y"]"#)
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
        let ops = self.mutations();
        let positions = ops
            .iter()
            .position(|op| op == first)
            .zip(ops.iter().position(|op| op == last));
        assert!(
            positions.is_some_and(|(a, b)| a < b),
            "{}: {first} before {last}: {ops:?}",
            self.label
        );
    }

    fn unchanged(&self, args: &[&str], code: i32) -> String {
        let (mock, rows) = (fs::read(self.temp.path().join(MOCK)).unwrap(), self.rows());
        let text = self.run(args, code);
        assert!(
            self.mutations().is_empty(),
            "{}: {args:?}\n{text}",
            self.label
        );
        assert_eq!(
            fs::read(self.temp.path().join(MOCK)).unwrap(),
            mock,
            "{}: {args:?}\n{text}",
            self.label
        );
        assert_eq!(self.rows(), rows, "{}: {args:?}\n{text}", self.label);
        text
    }

    fn stopped(&self, args: &[&str], reader: &str, attribute: Option<&str>) -> String {
        let text = self.unchanged(args, 1);
        for needle in [
            format!("mock.test.resource.{}", self.removed),
            format!("mock.test.resource.{reader}"),
            "was removed from the configuration".to_owned(),
        ] {
            assert!(
                text.contains(&needle),
                "{}: missing {needle:?}\n{text}",
                self.label
            );
        }
        let lower = text.to_ascii_lowercase();
        assert!(
            lower.contains("keep") || lower.contains("restore"),
            "{text}"
        );
        assert!(
            text.contains("`removed`") || text.contains("removed {"),
            "{text}"
        );
        if let Some(path) = attribute {
            assert!(text.contains("still uses"), "{text}");
            assert!(text.contains(&format!("`{path}`")), "{text}");
            if path == "password" {
                let advice = regex_lite::Regex::new(concat!(
                    r"(?i)\b(?:remove|take|drop|exclude)\s+",
                    r"(?:`?password`?|it|the attribute|this attribute)\s+",
                    r"(?:from|out of)\s+(?:(?:the|its)\s+)?`?ignore_changes\b",
                    r"|\b(?:remove|drop)\s+`?ignore_changes\b|\bunignore\b",
                ))
                .unwrap();
                assert!(!advice.is_match(&text), "unsafe write-only advice:\n{text}");
            } else {
                assert!(text.contains("ignore_changes"), "{text}");
            }
        } else {
            assert!(text.contains("is unfinished"), "{text}");
            assert!(lower.contains("resume"), "{text}");
        }
        text
    }

    fn stopped_all(&self, readers: &[&str], attribute: Option<&str>) -> Vec<String> {
        let mut outputs = Vec::new();
        for args in COMMANDS {
            let text = self.stopped(args, readers[0], attribute);
            for reader in &readers[1..] {
                assert!(
                    text.contains(&format!("mock.test.resource.{reader}")),
                    "{text}"
                );
            }
            outputs.push(text);
        }
        outputs
    }

    fn stopped_delete_cycle(&self, commands: &[&[&str]], expected: &[&str]) -> Vec<String> {
        let mut outputs = Vec::new();
        for args in commands {
            let text = self.unchanged(args, 1);
            for needle in [
                "these resources cannot be deleted, because each of them must wait until another is deleted:",
                "take that attribute out of `ignore_changes`, and run `carina apply",
                "removed {",
            ]
            .into_iter()
            .chain(expected.iter().copied())
            {
                assert!(
                    text.contains(needle),
                    "{}: {args:?}: missing {needle:?}\n{text}",
                    self.label
                );
            }
            assert!(!text.contains("dependency cycle among"), "{text}");
            outputs.push(text);
        }
        outputs
    }

    fn follow_destroy_removed_guidance(&self, expected: &[&str]) -> (String, String, Value) {
        let text = self.unchanged(DESTROY, 1);
        let path = text
            .split_once("Circular dependency detected: ")
            .unwrap_or_else(|| panic!("{}: {text}", self.label))
            .1
            .lines()
            .next()
            .unwrap();
        let expected: Vec<_> = expected
            .iter()
            .copied()
            .filter(|identity| path.split(" -> ").any(|member| member == *identity))
            .collect();
        assert_eq!(expected.len(), 1, "{}: {text}", self.label);
        assert!(text.contains("Nothing was deleted."), "{text}");
        assert!(
            text.contains(concat!(
                "If this error comes back for the same resources, try another of these. ",
                "If it names other resources, follow the new error as well.",
            )),
            "{text}"
        );
        let block = text
            .split_once("Or add `")
            .and_then(|(_, rest)| rest.split_once('`'))
            .map(|(block, _)| block)
            .unwrap_or_else(|| panic!("{}: missing removed suggestion\n{text}", self.label));
        let address = block
            .strip_prefix("removed { from = mock.test.resource ")
            .and_then(|rest| rest.strip_suffix(" }"))
            .unwrap_or_else(|| panic!("{}: {block}", self.label));
        let identity: String = serde_json::from_str(address).unwrap();
        assert_eq!(identity, expected[0], "{}: {text}", self.label);
        let provider_identifier = self.row(&identity)["current"]["identifier"]
            .as_str()
            .unwrap()
            .to_owned();
        let original = self.actual(&identity);
        let file = format!("removed-{identity}.crn");
        assert!(!self.temp.path().join(&file).exists(), "{}", self.label);
        self.write(&file, block);
        (identity, provider_identifier, original)
    }

    fn destroy_leaving(&self, forgotten: &[(String, String, Value)], deleted: &[&str]) {
        self.run(DESTROY, 0);
        let deletes: Vec<_> = deleted
            .iter()
            .map(|identity| format!("delete test.resource.{identity}"))
            .collect();
        self.mutations_are(&deletes.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(
            self.rows().is_empty(),
            "{}: {}",
            self.label,
            self.json(STATE)
        );
        let objects = forgotten
            .iter()
            .map(|(_, identifier, object)| (identifier.clone(), object.clone()))
            .collect();
        assert_eq!(
            self.json(MOCK)["states"],
            Value::Object(objects),
            "{}",
            self.label
        );
    }

    fn gone(&self, identity: &str, original: &Value) {
        assert!(
            !self.rows().iter().any(|row| row["identity"] == identity),
            "{}",
            self.label
        );
        let id = original["current"]["identifier"].as_str().unwrap();
        assert!(
            self.json(MOCK)["states"].get(id).is_none(),
            "{}: {id}",
            self.label
        );
    }

    fn no_changes(&self) {
        let text = self.unchanged(PLAN, 0);
        assert!(text.contains("No changes"), "{}\n{text}", self.label);
    }
}

struct StopCase {
    label: &'static str,
    path: &'static str,
    before: String,
    after: String,
    readers: &'static [&'static str],
    removed: &'static str,
}

impl StopCase {
    fn new(label: &'static str, path: &'static str, before: String, after: String) -> Self {
        Self {
            label,
            path,
            before,
            after,
            readers: &["d"],
            removed: "a",
        }
    }

    fn write(&self, s: &Scenario, next: bool) {
        let main = if next { &self.after } else { &self.before };
        if self.label == "01" {
            let (producer, readers) = main.split_once('\n').unwrap();
            s.write("main.crn", format!("{producer}\n"));
            s.write("readers.crn", readers);
        } else {
            s.write("main.crn", main);
        }
    }
}

fn ignored_cases() -> Vec<StopCase> {
    let mut cases: Vec<_> = [
        ("01", "comment", "comment = SOURCE.identifier"),
        (
            "10",
            r#"tags["k"]"#,
            "tags = { k = SOURCE.identifier, z = 'z' }",
        ),
        (
            "09b",
            "oidc_config.issuer",
            "oidc_config = { issuer = SOURCE.identifier, client_secret = 's' }",
        ),
        (
            "24",
            "domain_validation_options",
            "domain_validation_options = [SOURCE.identifier]",
        ),
        (
            "12",
            "comment",
            "comment = SOURCE.identifier parent = SOURCE.identifier",
        ),
        ("20", "comment", r#"comment = "id/${SOURCE.identifier}""#),
        ("21", "comment", "comment = SOURCE.name"),
        ("93", "password", "password = SOURCE.identifier"),
    ]
    .into_iter()
    .map(|(label, path, fields)| {
        StopCase::new(
            label,
            path,
            configuration("a", fields, path),
            configuration("n", fields, path),
        )
    })
    .collect();
    cases.push(StopCase::new(
        "07",
        "comment",
        configuration("a", "comment = SOURCE.identifier", "comment"),
        reader("comment = 'x'", "comment"),
    ));
    cases.push(StopCase::new(
        "11",
        r#"tags["k"]"#,
        configuration(
            "a",
            "tags = { k = SOURCE.identifier, z = 'z' }",
            r#"tags["k"]"#,
        ),
        configuration(
            "n",
            "tags = { k = SOURCE.identifier, z = 'z2' }",
            r#"tags["k"]"#,
        ),
    ));
    const COMPOSED: &[(&str, &str, &[&str])] = &[
        ("14", "module", &["mm.d"]),
        ("15", "for", &["ds.x", "ds.y"]),
    ];
    for &(label, shape, readers) in COMPOSED {
        let mut case = StopCase::new(
            label,
            "comment",
            shaped(shape, "a", true),
            shaped(shape, "n", true),
        );
        case.readers = readers;
        cases.push(case);
    }
    let wait = |source: &str| {
        producer(source)
            + &format!("let w = wait {source} {{ until = {source}.name == '{source}' }}\n")
            + &reader("comment = w.identifier", "comment")
    };
    cases.push(StopCase::new("94", "comment", wait("a"), wait("n")));
    let mut create_only = StopCase::new(
        "78_removed",
        "replacement_key",
        resource("r", "alpha", "")
            + &resource(
                "e",
                "x",
                "replacement_key = r.identifier directives { ignore_changes = [replacement_key] }",
            ),
        resource("n", "beta", "")
            + &resource(
                "e",
                "x",
                "replacement_key = n.identifier directives { ignore_changes = [replacement_key] }",
            ),
    );
    create_only.removed = "r";
    create_only.readers = &["e"];
    cases.push(create_only);
    let mut moved = StopCase::new(
        "moved",
        "comment",
        configuration("a", "comment = SOURCE.identifier", "comment"),
        configuration("n", "comment = SOURCE.identifier", "comment").replace("let d =", "let dd =")
            + "moved { from = mock.test.resource 'd' to = mock.test.resource 'dd' }\n",
    );
    moved.readers = &["dd"];
    cases.push(moved);
    cases
}

#[test]
fn ignored_values_stop_removed_producer_before_mutations() {
    for case in ignored_cases() {
        let mut s = Scenario::new(case.label, "");
        s.removed = case.removed;
        s.module(true);
        case.write(&s, false);
        s.run(APPLY, 0);
        case.write(&s, true);
        s.stopped_all(case.readers, Some(case.path));
        if case.label == "01" {
            s.stopped(&["plan", ".", "--refresh=false"], "d", Some(case.path));
        }
    }
}

#[test]
fn saved_plan_rechecks_ignored_values_before_mutations() {
    let s = Scenario::applied(
        "S1",
        &configuration("a", "comment = SOURCE.identifier", "comment"),
    );
    let a = s.row("a");
    s.external("d", "comment", json!("ext"));
    s.write(
        "main.crn",
        configuration("n", "comment = SOURCE.identifier", "comment"),
    );
    s.unchanged(SAVE, 0);
    assert!(s.temp.path().join("f.plan").is_file());
    s.external(
        "d",
        "comment",
        a["current"]["attributes"]["identifier"].clone(),
    );
    s.stopped(SAVED_APPLY, "d", Some("comment"));
    assert_eq!(s.row("a"), a);
}

#[test]
fn unfinished_creates_stop_removed_producer_before_resume() {
    for (label, shape, modes, reader) in [
        ("40", "plain", RESUME_MODES, "d"),
        ("50", "module", &["unchanged"][..], "mm.d"),
        ("51", "for", &["unchanged"][..], "ds.x"),
    ] {
        for &mode in modes {
            let mut s = Scenario::pending(&format!("{label}/{mode}"), shape);
            s.resume = mode;
            s.write("main.crn", shaped(shape, "n", false));
            let _ = s.stopped_all(&[reader], None);
        }
    }
}

#[test]
fn unrelated_ignored_values_allow_removal() {
    for (label, producer_fields, fields, ignored, external) in [
        (
            "08",
            "",
            "comment = SOURCE.identifier",
            "comment",
            vec![("d", "comment", json!("ext"))],
        ),
        (
            "13",
            "",
            "comment = 'img:v1' parent = SOURCE.identifier",
            "comment",
            vec![("d", "comment", json!("img:v2"))],
        ),
        (
            "13b",
            "tags = { env = 'prod' }",
            "comment = 'img:v1' parent = SOURCE.identifier tags = { env = 'prod' }",
            "tags, comment",
            vec![("d", "comment", json!("img:v2"))],
        ),
        (
            "13c",
            "",
            "comment = 'img:v1' parent = SOURCE.identifier tags = { own = 'd' }",
            "tags, comment",
            vec![
                ("d", "comment", json!("img:v2")),
                ("d", "tags", json!({ "own": "d", "env": "prod" })),
                ("a", "tags", json!({ "env": "prod" })),
            ],
        ),
        (
            "13d",
            "",
            "comment = 'a' parent = SOURCE.identifier",
            "comment",
            vec![],
        ),
        (
            "13e",
            "domain_validation_options = ['s3:ListBucket', 's3:GetObject']",
            "parent = SOURCE.identifier domain_validation_options = ['s3:ListBucket', 's3:GetObject']",
            "domain_validation_options",
            vec![(
                "d",
                "domain_validation_options",
                json!(["s3:GetObject", "s3:ListBucket"]),
            )],
        ),
        (
            "13f",
            "tags = { owner = 'prod' }",
            "parent = SOURCE.identifier tags = { env = 'dev' }",
            "tags",
            vec![("d", "tags", json!({ "env": "prod" }))],
        ),
        (
            "13g",
            "comment = 'img:v2'",
            "comment = 'img:v1' parent = SOURCE.identifier",
            "comment",
            vec![("d", "comment", json!("img:v2"))],
        ),
    ] {
        let config = |source| {
            resource(source, source, producer_fields)
                + &reader(&fields.replace("SOURCE", source), ignored)
        };
        let s = Scenario::applied(label, &config("a"));
        let a = s.row("a");
        for (identity, attribute, value) in external {
            s.external(identity, attribute, value);
        }
        let d = s.actual("d");
        s.write("main.crn", config("n"));
        s.unchanged(PLAN, 0);
        s.run(APPLY, 0);
        if label == "08" {
            s.mutations_are(&["create test.resource.n", "delete test.resource.a"]);
            assert_eq!(s.actual("d"), d);
        } else {
            s.mutations_are(&[
                "create test.resource.n",
                "update test.resource.d",
                "delete test.resource.a",
            ]);
            s.before("create test.resource.n", "update test.resource.d");
            s.before("update test.resource.d", "delete test.resource.a");
            let actual = s.actual("d");
            assert_eq!(actual["comment"], d["comment"], "{label}");
            assert_eq!(actual["parent"], s.actual("n")["identifier"], "{label}");
            for attribute in ["tags", "domain_validation_options"] {
                assert_eq!(actual[attribute], d[attribute], "{label}: {attribute}");
            }
        }
        s.gone("a", &a);
    }

    // The shared value identifies v, which stays; it does not identify a.
    let s = Scenario::applied(
        "13h",
        &(producer("v")
            + &resource("a", "a", "parent = v.identifier")
            + &reader("comment = v.identifier parent = a.identifier", "comment")),
    );
    let (a, v, actual_v, d) = (s.row("a"), s.row("v"), s.actual("v"), s.actual("d"));
    s.write(
        "main.crn",
        producer("v")
            + &producer("w")
            + &configuration(
                "n",
                "comment = w.identifier parent = SOURCE.identifier",
                "comment",
            ),
    );
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&[
        "create test.resource.n",
        "create test.resource.w",
        "update test.resource.d",
        "delete test.resource.a",
    ]);
    s.before("create test.resource.n", "update test.resource.d");
    s.before("update test.resource.d", "delete test.resource.a");
    assert_eq!(s.row("v")["current"], v["current"]);
    assert_eq!(s.actual("v"), actual_v);
    assert_eq!(s.actual("d")["comment"], d["comment"]);
    assert_eq!(s.actual("d")["comment"], actual_v["identifier"]);
    assert_eq!(s.actual("d")["parent"], s.actual("n")["identifier"]);
    s.gone("a", &a);
}

#[test]
fn explicit_dependencies_allow_removed_producer() {
    let config = |source| {
        producer(source)
            + &resource(
                "d",
                "d",
                &format!(
                    "comment = 'x' directives {{ ignore_changes = [comment] depends_on = [{source}] }}"
                ),
            )
    };
    let s = Scenario::applied("19", &config("a"));
    let (a, d) = (s.row("a"), s.actual("d"));
    s.write("main.crn", config("n"));
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.n", "delete test.resource.a"]);
    assert_eq!(s.actual("d"), d);
    s.gone("a", &a);
    s.no_changes();
}

#[test]
fn removing_or_replacing_reader_allows_removal() {
    for label in ["22", "23"] {
        let s = Scenario::applied(
            label,
            &configuration("a", "comment = SOURCE.identifier", "comment"),
        );
        let a = s.row("a");
        s.write(
            "main.crn",
            if label == "22" {
                producer("n")
            } else {
                configuration(
                    "n",
                    "comment = SOURCE.identifier replacement_key = 'k2'",
                    "comment",
                )
            },
        );
        s.unchanged(PLAN, 0);
        s.run(APPLY, 0);
        let mut expected = vec![
            "create test.resource.n",
            "delete test.resource.d",
            "delete test.resource.a",
        ];
        if label == "23" {
            expected.push("create test.resource.d");
            s.before("delete test.resource.d", "create test.resource.d");
            s.before("create test.resource.n", "create test.resource.d");
            assert_eq!(s.actual("d")["comment"], s.actual("n")["identifier"]);
        }
        s.mutations_are(&expected);
        s.before("delete test.resource.d", "delete test.resource.a");
        s.gone("a", &a);
        s.no_changes();
    }
}

#[test]
fn destroy_keeps_reader_before_producer() {
    for label in ["05", "06"] {
        let s = Scenario::applied(
            label,
            &configuration("a", "comment = SOURCE.identifier", "comment"),
        );
        let a = s.row("a");
        if label == "06" {
            s.write(
                "main.crn",
                configuration("n", "comment = SOURCE.identifier", "comment"),
            );
        }
        s.run(DESTROY, 0);
        assert_eq!(
            s.mutations(),
            ["delete test.resource.d", "delete test.resource.a"]
        );
        assert!(s.rows().is_empty());
        assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
        s.gone("a", &a);
    }
}

#[test]
fn unfinished_reader_removal_and_destroy_keep_existing_errors() {
    for label in ["43", "44"] {
        let s = Scenario::pending(label, "plain");
        let expected = if label == "43" {
            s.write("main.crn", producer("n"));
            "saved state contains an unfinished create, but the resource is absent from configuration"
        } else {
            "saved state contains an unfinished create, which destroy cannot delete"
        };
        let commands = if label == "43" {
            COMMANDS
        } else {
            &[DESTROY][..]
        };
        for args in commands {
            let text = s.unchanged(args, 1);
            assert!(text.contains("mock.test.resource.d"), "{text}");
            assert!(text.contains(expected), "{text}");
            assert!(text.contains("`removed`"), "{text}");
            assert!(
                !text.contains("was removed from the configuration"),
                "{text}"
            );
        }
    }
}

#[test]
fn renaming_replacement_preserves_ignored_reader_behavior() {
    let config = |name, key| {
        resource("r", name, &format!("replacement_key = '{key}'"))
            + &resource(
                "e",
                "e",
                "comment = r.identifier directives { ignore_changes = [comment] }",
            )
    };
    let s = Scenario::applied("32", &config("r", "k1"));
    let (r, e, actual_e) = (s.row("r"), s.row("e"), s.actual("e"));
    s.write("main.crn", config("r2", "k2"));
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    assert_eq!(s.mutations(), ["create test.resource.r"]);
    assert_ne!(
        s.row("r")["current"]["identifier"],
        r["current"]["identifier"]
    );
    assert!(
        s.json(MOCK)["states"]
            .get(r["current"]["identifier"].as_str().unwrap())
            .is_some()
    );
    assert!(
        s.json(MOCK)["states"]
            .get(s.row("r")["current"]["identifier"].as_str().unwrap())
            .is_some()
    );
    let row = s.row("r");
    let deposed = row["deposed"].as_array().unwrap();
    assert_eq!(deposed.len(), 1);
    assert_eq!(deposed[0]["identifier"], r["current"]["identifier"]);
    assert_eq!(s.row("e")["current"], e["current"]);
    assert_eq!(s.actual("e"), actual_e);
}

#[test]
fn ignored_reader_recovery_paths_converge() {
    for label in ["16", "18", "79"] {
        let s = Scenario::applied(
            label,
            &configuration("a", "comment = SOURCE.identifier", "comment"),
        );
        let (a, actual_a, d) = (s.row("a"), s.actual("a"), s.actual("d"));
        let next = configuration("n", "comment = SOURCE.identifier", "comment");
        let removed = "removed { from = mock.test.resource 'a' }\n";
        let main = match label {
            "16" => next.clone() + removed,
            "18" => configuration("n", "comment = SOURCE.identifier", ""),
            "79" => producer("a") + &next,
            _ => unreachable!(),
        };
        s.write("main.crn", main);
        s.unchanged(PLAN, 0);
        s.run(APPLY, 0);
        if label == "18" {
            s.mutations_are(&[
                "create test.resource.n",
                "update test.resource.d",
                "delete test.resource.a",
            ]);
            s.before("create test.resource.n", "update test.resource.d");
            s.before("update test.resource.d", "delete test.resource.a");
            s.gone("a", &a);
            s.write("main.crn", next);
        } else {
            s.mutations_are(&["create test.resource.n"]);
            let id = a["current"]["identifier"].as_str().unwrap();
            assert_eq!(s.json(MOCK)["states"][id], actual_a);
            assert_eq!(s.actual("d"), d);
            // Match the retained ignored value for the final no-op plan.
            if label == "16" {
                assert!(!s.rows().iter().any(|row| row["identity"] == "a"));
                s.write(
                    "main.crn",
                    producer("n")
                        + &reader(
                            &format!("comment = '{}'", d["comment"].as_str().unwrap()),
                            "comment",
                        )
                        + removed,
                );
            } else {
                assert_eq!(s.row("a")["current"], a["current"]);
                s.write(
                    "main.crn",
                    configuration("a", "comment = SOURCE.identifier", "comment") + &producer("n"),
                );
            }
        }
        s.no_changes();
    }
}

#[test]
fn unfinished_reader_recovery_paths_converge() {
    for label in ["56", "58"] {
        let mut s = Scenario::pending(label, "plain");
        let a = s.row("a");
        if label == "56" {
            s.write("main.crn", shaped("plain", "a", false));
            s.resume = "resumed";
            s.run(APPLY, 0);
            assert_eq!(s.row("d")["current"]["kind"], "applied");
            assert_eq!(s.actual("d")["comment"], s.actual("a")["identifier"]);
        } else {
            s.write(
                "main.crn",
                producer("a") + "removed { from = mock.test.resource 'd' }\n",
            );
            s.unchanged(PLAN, 0);
            let mock = s.json(MOCK);
            s.run(APPLY, 0);
            s.mutations_are(&[]);
            assert_eq!(s.json(MOCK), mock);
            assert!(!s.rows().iter().any(|row| row["identity"] == "d"));
        }
        assert_eq!(s.row("a")["current"], a["current"]);
        s.no_changes();
        s.write("main.crn", shaped("plain", "n", false));
        s.unchanged(PLAN, 0);
        s.run(APPLY, 0);
        if label == "56" {
            s.mutations_are(&[
                "create test.resource.n",
                "update test.resource.d",
                "delete test.resource.a",
            ]);
            s.before("create test.resource.n", "update test.resource.d");
            s.before("update test.resource.d", "delete test.resource.a");
        } else {
            s.mutations_are(&[
                "create test.resource.n",
                "create test.resource.d",
                "delete test.resource.a",
            ]);
            s.before("create test.resource.n", "create test.resource.d");
        }
        s.gone("a", &a);
        assert_eq!(s.actual("d")["comment"], s.actual("n")["identifier"]);
        s.no_changes();
    }
}

fn retargeted_ignored_reader(label: &str, updated: bool) -> Scenario {
    let initial_extra = if updated { " parent = 'before'" } else { "" };
    let desired_extra = if updated { " parent = 'after'" } else { "" };
    let s = Scenario::applied(
        label,
        &configuration(
            "a",
            &format!("comment = SOURCE.identifier{initial_extra}"),
            "comment",
        ),
    );
    s.write(
        "main.crn",
        producer("a")
            + &configuration(
                "n",
                &format!("comment = SOURCE.identifier{desired_extra}"),
                "comment",
            ),
    );
    s.run(APPLY, 0);
    if updated {
        s.mutations_are(&["create test.resource.n", "update test.resource.d"]);
        assert_eq!(s.actual("d")["parent"], "after");
    } else {
        s.mutations_are(&["create test.resource.n"]);
    }
    assert_eq!(s.actual("d")["comment"], s.actual("a")["identifier"]);
    s.edges_are("d", &["a", "n"]);
    s
}

#[test]
fn retargeted_ignored_edges_survive_unchanged_and_updated_apply_until_target_is_gone() {
    for updated in [false, true] {
        for saved in [false, true] {
            let s =
                retargeted_ignored_reader(&format!("03/updated={updated}/saved={saved}"), updated);
            let a = s.row("a");
            let extra = if updated { " parent = 'after'" } else { "" };
            s.write(
                "main.crn",
                configuration(
                    "n",
                    &format!("comment = SOURCE.identifier{extra}"),
                    "comment",
                ),
            );
            s.stopped_all(&["d"], Some("comment"));
            s.edges_are("d", &["a", "n"]);
            s.external("d", "comment", json!("ext"));
            s.unchanged(PLAN, 0);
            let args = if saved {
                s.unchanged(SAVE, 0);
                SAVED_APPLY
            } else {
                APPLY
            };
            s.run(args, 0);
            s.mutations_are(&["delete test.resource.a"]);
            s.gone("a", &a);
            s.edges_are("d", &["n"]);
            assert_eq!(s.actual("d")["comment"], "ext");
            let text = s.unchanged(PLAN, 0);
            assert!(text.contains("1 ignored attribute(s) differ"), "{text}");
            assert!(
                text.contains("Plan: 0 to add, 0 to change, 0 to destroy."),
                "{text}"
            );
        }
    }
}

#[test]
fn retargeted_ignored_edges_keep_producer_when_destroy_of_reader_fails() {
    let s = retargeted_ignored_reader("04b", false);
    let (a, d) = (s.row("a"), s.row("d"));
    let text = s.run_env(
        DESTROY,
        &[("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.d")],
        1,
    );
    assert!(
        text.contains("CARINA_MOCK_DELETE_FAIL_FOR requested"),
        "{text}"
    );
    s.mutations_are(&[]);
    assert_eq!(s.row("a"), a);
    assert_eq!(s.row("d"), d);
    s.edges_are("d", &["a", "n"]);
    s.run(DESTROY, 0);
    s.mutations_are(&[
        "delete test.resource.d",
        "delete test.resource.a",
        "delete test.resource.n",
    ]);
    s.before("delete test.resource.d", "delete test.resource.a");
    s.before("delete test.resource.d", "delete test.resource.n");
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn resumed_creates_release_prior_edges_only_after_reading_the_new_value() {
    for mode in ["resumed", "identifier_reported_read_failed"] {
        let mut s = Scenario::pending(&format!("55/{mode}"), "plain");
        s.resume = mode;
        s.write("main.crn", producer("a") + &shaped("plain", "n", false));
        s.run(APPLY, if mode == "resumed" { 0 } else { 1 });
        assert_eq!(s.row("d")["current"]["kind"], "applied");
        let a = s.row("a");
        if mode == "resumed" {
            s.edges_are("d", &["n"]);
            assert_eq!(s.actual("d")["comment"], s.actual("n")["identifier"]);
            s.write("main.crn", shaped("plain", "n", false));
            s.run(APPLY, 0);
            s.gone("a", &a);
            s.no_changes();
            continue;
        }
        s.edges_are("d", &["a", "n"]);
        s.external("d", "comment", s.actual("a")["identifier"].clone());
        s.write("main.crn", shaped("plain", "n", false));
        s.unchanged(PLAN, 0);
        let text = s.run_env(
            APPLY,
            &[("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.d")],
            1,
        );
        assert!(
            text.contains("CARINA_MOCK_UPDATE_FAIL_FOR requested"),
            "{text}"
        );
        s.mutations_are(&[]);
        assert_eq!(s.row("a"), a);
        assert_eq!(s.actual("d")["comment"], s.actual("a")["identifier"]);
        s.edges_are("d", &["a", "n"]);
        s.run(APPLY, 0);
        s.mutations_are(&["update test.resource.d", "delete test.resource.a"]);
        s.before("update test.resource.d", "delete test.resource.a");
        s.gone("a", &a);
        s.edges_are("d", &["n"]);
        assert_eq!(s.actual("d")["comment"], s.actual("n")["identifier"]);
        s.no_changes();
    }
}

#[test]
fn released_values_do_not_make_cycles_with_an_unrelated_ignored_attribute() {
    for case in ["u1b", "ob", "u2", "oa"] {
        let (ignored, fields) = if case == "oa" {
            ("comment", "comment = 'img:v1'")
        } else {
            ("tags", "tags = { k = 'v' }")
        };
        let d = |source| reader(&format!("parent = {source}.identifier {fields}"), ignored);
        let s = Scenario::applied(case, &(producer("a") + &producer("n") + &d("a")));
        if case == "oa" {
            s.external("d", "comment", json!("img:v2"));
        }
        if case == "u2" {
            s.write("main.crn", producer("a") + &producer("n") + &d("n"));
            s.run(APPLY, 0);
        }
        s.write(
            "main.crn",
            resource("a", "a", "comment = d.identifier") + &producer("n") + &d("n"),
        );
        s.run(APPLY, 0);
        s.edges_are("d", &["n"]);
        s.edges_are("a", &["d"]);
        if case == "oa" {
            assert_eq!(s.actual("d")["comment"], "img:v2");
        }
        let args = if matches!(case, "ob" | "u2") {
            s.write(
                "main.crn",
                if case == "u2" {
                    producer("n")
                } else {
                    String::new()
                },
            );
            s.run(PLAN, 0);
            APPLY
        } else {
            DESTROY
        };
        s.run(args, 0);
        s.before("delete test.resource.a", "delete test.resource.d");
        if case == "u2" {
            assert_eq!(s.rows().len(), 1);
            assert_eq!(s.row("n")["identity"], "n");
        } else {
            s.before("delete test.resource.d", "delete test.resource.n");
            assert!(s.rows().is_empty());
            assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
        }
    }
}

#[test]
fn resumed_create_with_new_values_can_reverse_the_prior_dependency() {
    let mut s = Scenario::pending("q3", "plain");
    s.resume = "resumed";
    s.write(
        "main.crn",
        resource("a", "a", "comment = d.identifier") + &shaped("plain", "n", false),
    );
    s.run(PLAN, 0);
    s.run(APPLY, 0);
    s.edges_are("a", &["d"]);
    s.edges_are("d", &["n"]);
    assert_eq!(s.actual("d")["comment"], s.actual("n")["identifier"]);
    s.run(APPLY, 0);
    s.run(DESTROY, 0);
    s.before("delete test.resource.a", "delete test.resource.d");
    s.before("delete test.resource.d", "delete test.resource.n");
    assert!(s.rows().is_empty());
    s.run(APPLY, 0);
    s.edges_are("a", &["d"]);
    s.edges_are("d", &["n"]);
    s.run(DESTROY, 0);
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn orphan_with_failed_delete_keeps_the_producer_after_its_move() {
    let s = Scenario::applied(
        "o8",
        &configuration("a", "comment = SOURCE.identifier", "comment"),
    );
    let a = s.actual("a");
    s.write(
        "main.crn",
        resource("aa", "a", "")
            + &producer("n")
            + "moved { from = mock.test.resource 'a' to = mock.test.resource 'aa' }\n",
    );
    let failure = [("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.d")];
    let text = s.run_env(APPLY, &failure, 1);
    assert!(
        text.contains("CARINA_MOCK_DELETE_FAIL_FOR requested"),
        "{text}"
    );
    assert_eq!(s.actual("aa"), a);
    s.edges_are("d", &["aa"]);
    s.write("main.crn", producer("n"));
    s.run(PLAN, 0);
    let text = s.run_env(APPLY, &failure, 1);
    assert!(
        text.contains("CARINA_MOCK_DELETE_FAIL_FOR requested"),
        "{text}"
    );
    s.mutations_are(&[]);
    assert_eq!(s.actual("aa"), a);
    s.edges_are("d", &["aa"]);
    s.run(DESTROY, 0);
    s.before("delete test.resource.d", "delete test.resource.aa");
    assert!(s.rows().is_empty());
}

#[test]
fn failed_destroy_of_a_retargeted_reader_does_not_keep_the_released_producer() {
    let d = |source| {
        reader(
            &format!("parent = {source}.identifier tags = {{ k = 'v' }}"),
            "tags",
        )
    };
    let s = Scenario::applied("v3", &(producer("a") + &producer("n") + &d("a")));
    let a = s.row("a");
    s.write("main.crn", producer("a") + &producer("n") + &d("n"));
    s.run(APPLY, 0);
    s.edges_are("d", &["n"]);
    let text = s.run_env(
        DESTROY,
        &[("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.d")],
        1,
    );
    assert!(
        text.contains("CARINA_MOCK_DELETE_FAIL_FOR requested"),
        "{text}"
    );
    s.mutations_are(&["delete test.resource.a"]);
    s.gone("a", &a);
    s.edges_are("d", &["n"]);
    assert_eq!(s.rows().len(), 2);
    s.run(DESTROY, 0);
    assert!(s.rows().is_empty());
}

#[test]
fn repended_and_preserved_creates_keep_prior_and_new_desired_edges() {
    for mode in ["pending", "unchanged"] {
        let mut s = Scenario::pending(&format!("55/{mode}"), "plain");
        s.resume = mode;
        s.write("main.crn", producer("a") + &shaped("plain", "n", false));
        s.run(APPLY, 1);
        s.edges_are("d", &["a", "n"]);
        assert_eq!(s.row("d")["current"]["kind"], "create_in_flight");
        s.write("main.crn", shaped("plain", "n", false));
        s.stopped_all(&["d"], None);
    }
}

#[test]
fn readers_without_ignore_changes_keep_only_desired_edges_after_completed_apply() {
    for updated in [false, true] {
        let s = Scenario::applied(
            &format!("03/no-ignore/updated={updated}"),
            &(producer("n") + &configuration("a", "comment = SOURCE.identifier", "")),
        );
        let mut desired = producer("a") + &configuration("n", "comment = SOURCE.identifier", "");
        if !updated {
            s.external("d", "comment", s.actual("n")["identifier"].clone());
            // The unrelated create makes this apply write the unchanged reader.
            desired.push_str(&producer("unrelated"));
        }
        s.write("main.crn", desired);
        s.run(APPLY, 0);
        if updated {
            s.mutations_are(&["update test.resource.d"]);
        } else {
            s.mutations_are(&["create test.resource.unrelated"]);
        }
        s.edges_are("d", &["n"]);
        s.no_changes();
    }
}

#[test]
fn destroy_mutual_use_reports_and_accepts_removing_the_ignored_attribute() {
    let s = retargeted_ignored_reader("90b", false);
    let config = |ignored| {
        resource("a", "a", "comment = d.identifier")
            + &configuration("n", "comment = SOURCE.identifier", ignored)
    };
    s.write("main.crn", config("comment"));
    s.run(APPLY, 0);
    s.edges_are("a", &["d"]);
    s.edges_are("d", &["a", "n"]);
    let text = s.unchanged(DESTROY, 1);
    assert!(
        text.contains("Circular dependency detected: a -> d -> a"),
        "{text}"
    );
    assert!(text.contains("Nothing was deleted."), "{text}");
    assert!(
        text.contains(
            "if one of them uses another through an attribute in `ignore_changes`, \
             take that attribute out of `ignore_changes`, run `carina apply`, then run `carina destroy`"
        ),
        "{text}"
    );
    assert!(
        text.contains("this sets the configured value or replaces the resource"),
        "{text}"
    );
    assert!(
        text.contains(
            "This does not release a value held through `ignore_changes`: \
             only taking that attribute out, or removing the use, does."
        ),
        "{text}"
    );
    // Follow the diagnostic literally: unignore, apply the configured value,
    // then destroy without changing any other attribute.
    s.write("main.crn", config(""));
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.d"]);
    assert_eq!(s.actual("d")["comment"], s.actual("n")["identifier"]);
    s.edges_are("d", &["n"]);
    s.run(DESTROY, 0);
    s.mutations_are(&[
        "delete test.resource.a",
        "delete test.resource.d",
        "delete test.resource.n",
    ]);
    s.before("delete test.resource.a", "delete test.resource.d");
    s.before("delete test.resource.d", "delete test.resource.n");
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn destroy_removed_guidance_releases_replaced_ignored_cycles() {
    for (a, d) in [("a", "d"), ("d", "a")] {
        for definitions_gone in [false, true] {
            let initial = resource(a, "a", "replacement_key = 'k1'")
                + &cycle_resource(d, "d", &format!("{a}.identifier"), "", "replacement_key");
            let s = Scenario::applied(
                &format!("5022/{a}/{d}/definitions_gone={definitions_gone}"),
                &initial,
            );
            for (name, key) in [("a", "k1"), ("a_7", "g7")] {
                s.write(
                    "main.crn",
                    cycle_resource(a, name, &format!("'{key}'"), &format!("{d}.identifier"), "")
                        + &cycle_resource(d, "d", "'x'", "", "replacement_key"),
                );
                s.run(APPLY, 0);
            }
            if definitions_gone {
                s.write("main.crn", "");
            }
            let forgotten = s.follow_destroy_removed_guidance(&[d]);
            s.destroy_leaving(&[forgotten], &[a, a]);
        }
    }
}

#[test]
fn destroy_removed_guidance_releases_create_only_use_held_by_a_live_reference() {
    for (a, d, deleted) in [("a", "d", ["a", "d"]), ("d", "a", ["d", "d"])] {
        let s = Scenario::applied(
            &format!("5022/live/{a}/{d}"),
            &(resource(a, "a", "")
                + &cycle_resource(d, "d", "", &format!("{a}.identifier"), "comment")),
        );
        s.write(
            "main.crn",
            cycle_resource(a, "a_7", &format!("{d}.identifier"), "", "")
                + &cycle_resource(d, "d", "", "'x'", "comment"),
        );
        s.run(APPLY, 0);
        let forgotten = s.follow_destroy_removed_guidance(&["a"]);
        s.destroy_leaving(&[forgotten], &deleted);
    }
}

#[test]
fn destroy_removed_guidance_releases_a_ring_with_an_ignored_create_only_use() {
    let middle = resource("b", "b", "comment = d.identifier");
    let s = Scenario::applied(
        "5022/ring",
        &(resource("a", "a", "replacement_key = 'k1'")
            + &middle
            + &create_only_d("d", "a.identifier", true)),
    );
    for (name, key) in [("a", "k1"), ("a_7", "g7")] {
        s.write(
            "main.crn",
            cycle_resource("a", name, &format!("'{key}'"), "b.identifier", "")
                + &middle
                + &create_only_d("d", "'x'", true),
        );
        s.run(APPLY, 0);
    }
    let forgotten = s.follow_destroy_removed_guidance(&["b"]);
    s.destroy_leaving(&[forgotten], &["a", "a", "d"]);
}

#[test]
fn destroy_removed_guidance_addresses_for_children_and_module_members() {
    for shape in ["for", "module"] {
        let ignoring = |value| match shape {
            "for" => format!(
                "let d = for (i, k) in ['x'] {{\n\
                   mock.test.resource {{ name = \"d-${{i}}-${{k}}\" replacement_key = {value}\n\
                     directives {{ ignore_changes = [replacement_key] }} }}\n\
                 }}\n"
            ),
            "module" => format!("let m = use {{ source = './m' }}\nlet mm = m {{ c = {value} }}\n"),
            _ => unreachable!(),
        };
        let (expected, reference) = if shape == "for" {
            ("d[0]", "d[0].identifier")
        } else {
            ("mm.d", "mm.identifier")
        };
        let s = Scenario::new(
            &format!("5022/{shape}"),
            &(resource("a", "a", "replacement_key = 'k1'") + &ignoring("a.identifier")),
        );
        if shape == "module" {
            s.module(true);
            s.write(
                "m/attributes.crn",
                "attributes { identifier: String = d.identifier }\n",
            );
        }
        s.run(APPLY, 0);
        for (name, key) in [("a", "k1"), ("a_7", "g7")] {
            s.write(
                "main.crn",
                cycle_resource("a", name, &format!("'{key}'"), reference, "") + &ignoring("'x'"),
            );
            s.run(APPLY, 0);
        }
        let forgotten = s.follow_destroy_removed_guidance(&[expected]);
        s.destroy_leaving(&[forgotten], &["a", "a"]);
    }
}

#[test]
fn destroy_removed_guidance_follows_each_separate_cycle_before_deleting_anything() {
    let pair = |a: &str, d: &str, mutual| {
        let (a_comment, d_comment) = if mutual {
            (format!("{d}.identifier"), "'x'".to_owned())
        } else {
            (String::new(), format!("{a}.identifier"))
        };
        cycle_resource(a, a, "", &a_comment, "") + &cycle_resource(d, d, "", &d_comment, "comment")
    };
    let s = Scenario::applied(
        "5022/separate",
        &(pair("a", "d", false) + &pair("p", "q", false)),
    );
    s.write("main.crn", pair("a", "d", true) + &pair("p", "q", true));
    s.run(APPLY, 0);
    let first = s.follow_destroy_removed_guidance(&["a", "p"]);
    let other = if first.0 == "a" { "p" } else { "a" };
    let second = s.follow_destroy_removed_guidance(&[other]);
    s.destroy_leaving(&[first, second], &["d", "q"]);
}

#[test]
fn retargeted_ignored_edge_follows_producer_moved_in_the_same_apply() {
    let mut s = Scenario::applied(
        "03/moved",
        &configuration("a", "comment = SOURCE.identifier", "comment"),
    );
    let original = s.actual("a");
    let movement = "moved { from = mock.test.resource 'a' to = mock.test.resource 'aa' }\n";
    s.write(
        "main.crn",
        resource("aa", "a", "")
            + &configuration("n", "comment = SOURCE.identifier", "comment")
            + movement,
    );
    s.run(APPLY, 0);
    s.mutations_are(&["create test.resource.n"]);
    assert_eq!(s.actual("aa"), original);
    s.edges_are("d", &["aa", "n"]);
    s.removed = "aa";
    s.write(
        "main.crn",
        configuration("n", "comment = SOURCE.identifier", "comment"),
    );
    s.stopped_all(&["d"], Some("comment"));
}

#[test]
fn composite_identifier_does_not_make_its_configured_parent_identify_the_resource() {
    for cycle in [false, true] {
        let base = producer("v") + &producer("n");
        let a = resource("a", "a", "parent = v.identifier");
        let d = |source| {
            reader(
                &format!("comment = v.identifier parent = {source}.identifier"),
                "comment",
            )
        };
        let s = Scenario::applied("composite identifier", &base);
        s.write("main.crn", base.clone() + &a + &d("a"));
        let v = s.actual("v")["identifier"].as_str().unwrap().to_owned();
        s.run_env(APPLY, &[("CARINA_MOCK_IDENTIFIER_SUFFIX", &v)], 0);
        assert!(s.actual("a")["identifier"].as_str().unwrap().contains(&v));
        if cycle {
            s.write(
                "main.crn",
                base + &resource("a", "a", "parent = v.identifier comment = d.identifier")
                    + &d("n"),
            );
            s.run(APPLY, 0);
            s.edges_are("d", &["n", "v"]);
            s.run(DESTROY, 0);
            s.before("delete test.resource.a", "delete test.resource.d");
            assert!(s.rows().is_empty());
        } else {
            let a = s.row("a");
            s.write(
                "main.crn",
                base + &producer("w")
                    + &reader("comment = w.identifier parent = n.identifier", "comment"),
            );
            s.unchanged(PLAN, 0);
            s.run(APPLY, 0);
            s.gone("a", &a);
            assert_eq!(s.actual("d")["comment"], v);
        }
    }
}

#[test]
fn a_configured_value_inside_a_provider_arn_does_not_identify_the_resource() {
    let a = "let a = mock.compute.Instance { name = 'web' cluster_name = 'prod' }\n";
    let d = |source| {
        reader(
            &format!("comment = 'dev' parent = {source}.name"),
            "comment",
        )
    };
    let s = Scenario::applied("configured ARN component", a);
    s.external("a", "arn", json!("arn:x:ecs:prod:web"));
    s.run(&["state", "refresh", "."], 0);
    s.write("main.crn", a.to_owned() + &d("a"));
    s.run(APPLY, 0);
    let a = s.row("a");
    s.external("d", "comment", json!("prod"));
    s.write("main.crn", producer("n") + &d("n"));
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.gone("a", &a);
    s.edges_are("d", &["n"]);
    assert_eq!(s.actual("d")["comment"], "prod");
}

#[test]
fn equal_literal_unique_name_does_not_keep_a_cycle_after_retargeting() {
    for remove_both in [false, true] {
        let d = |source| {
            reader(
                &format!("comment = 'app' parent = {source}.identifier"),
                "comment",
            )
        };
        let s = Scenario::applied(
            "literal equal to unique name",
            &(resource("a", "app", "") + &producer("n") + &d("a")),
        );
        s.write(
            "main.crn",
            resource("a", "app", "parent = d.identifier") + &producer("n") + &d("n"),
        );
        s.run(APPLY, 0);
        s.edges_are("d", &["n"]);
        s.edges_are("a", &["d"]);
        if remove_both {
            s.write("main.crn", producer("n"));
            s.unchanged(PLAN, 0);
            s.run(APPLY, 0);
            assert_eq!(s.rows().len(), 1);
        } else {
            s.run(DESTROY, 0);
            assert!(s.rows().is_empty());
        }
        s.before("delete test.resource.a", "delete test.resource.d");
    }
}

#[test]
fn resumed_create_with_its_own_equal_name_releases_the_prior_edge() {
    let a = resource("a", "app", "");
    let d = |source| {
        format!("let d = mock.example.consumer {{ name = 'app' plain = {source}.identifier }}\n")
    };
    let mut s = Scenario::applied("resumed equal name", &a);
    s.write("main.crn", a + &d("a"));
    s.run_env(APPLY, &[("CARINA_MOCK_CREATE_MODE", "pending")], 1);
    assert_eq!(s.row("d")["current"]["kind"], "create_in_flight");
    s.resume = "resumed";
    s.write(
        "main.crn",
        resource("a", "app", "comment = d.name") + &producer("n") + &d("n"),
    );
    s.run(APPLY, 0);
    s.edges_are("a", &["d"]);
    s.edges_are("d", &["n"]);
    s.run(DESTROY, 0);
    s.before("delete test.resource.a", "delete example.consumer.d");
    assert!(s.rows().is_empty());
}

#[test]
fn editing_an_ignored_comment_retires_an_edge_to_a_target_already_gone() {
    let d = |source| reader(&format!("comment = {source}.identifier"), "comment");
    let s = Scenario::applied("target already absent", &(producer("a") + &d("a")));
    let a = s.row("a")["current"]["identifier"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut mock = s.json(MOCK);
    mock["states"].as_object_mut().unwrap().remove(&a);
    s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());
    s.run(&["state", "refresh", "."], 0);
    assert!(!s.rows().iter().any(|row| row["identity"] == "a"));
    s.edges_are("d", &["a"]);
    s.write("main.crn", producer("n") + &d("n"));
    s.run(APPLY, 0);
    s.edges_are("d", &["n"]);
    s.write(
        "main.crn",
        resource("a", "a", "comment = d.identifier") + &producer("n") + &d("n"),
    );
    s.run(APPLY, 0);
    s.edges_are("a", &["d"]);
    s.run(DESTROY, 0);
    s.before("delete test.resource.a", "delete test.resource.d");
    assert!(s.rows().is_empty());
}

#[test]
fn provider_decided_constant_equality_still_stops_removal() {
    // Known limit: a provider-decided constant equal on both rows counts as
    // identifying even when the constant has no resource-specific meaning.
    let a = "let a = mock.compute.Instance { name = 'a' }\n";
    let d = |source| reader(&format!("comment = 'x' parent = {source}.name"), "comment");
    let s = Scenario::applied("known limit: constant", a);
    s.external("a", "arn", json!("123456789012"));
    s.run(&["state", "refresh", "."], 0);
    s.write("main.crn", a.to_owned() + &d("a"));
    s.run(APPLY, 0);
    s.external("d", "comment", json!("123456789012"));
    s.write("main.crn", producer("n") + &d("n"));
    for args in COMMANDS {
        let text = s.unchanged(args, 1);
        assert!(text.contains("other resources still use it"), "{text}");
    }
}

#[test]
fn provider_filled_optional_attribute_is_still_missed() {
    // Known limit: optional attributes are not schema provider-populated;
    // a provider-filled value there does not identify a, so a is deleted.
    let s = Scenario::applied("known limit: optional output", &producer("a"));
    s.external("a", "computed", json!("10.0.0.7"));
    s.run(&["state", "refresh", "."], 0);
    s.write(
        "main.crn",
        configuration("a", "comment = SOURCE.computed", "comment"),
    );
    s.run(APPLY, 0);
    let a = s.row("a");
    s.write(
        "main.crn",
        configuration("n", "comment = SOURCE.identifier", "comment"),
    );
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.gone("a", &a);
    assert_eq!(s.actual("d")["comment"], "10.0.0.7");
}

#[test]
fn damaged_saved_plan_without_a_delete_snapshot_returns_an_error_before_mutations() {
    for missing_row in [false, true] {
        let s = Scenario::applied(
            "missing delete snapshot",
            &configuration("a", "comment = SOURCE.identifier", "comment"),
        );
        s.external("d", "comment", json!("ext"));
        s.write(
            "main.crn",
            configuration("n", "comment = SOURCE.identifier", "comment"),
        );
        s.run(SAVE, 0);
        let mut plan = s.json("f.plan");
        plan["plan"]
            .as_object_mut()
            .unwrap()
            .remove("replacement_inputs");
        s.write("f.plan", serde_json::to_vec_pretty(&plan).unwrap());
        if missing_row {
            let mut state = s.json(STATE);
            state["resources"]
                .as_array_mut()
                .unwrap()
                .retain(|row| row["identity"] != "a");
            s.write(STATE, serde_json::to_vec_pretty(&state).unwrap());
        }
        let text = s.unchanged(SAVED_APPLY, 1);
        if missing_row {
            assert!(
                text.contains(
                    "Saved plan objects changed. Nothing was changed. Create a new plan with"
                ),
                "{text}"
            );
            assert!(
                text.contains("State no longer records identifier"),
                "{text}"
            );
        } else {
            assert!(
                text.contains("saved plan is missing the previous attributes"),
                "{text}"
            );
            assert!(text.contains("generate a new plan"), "{text}");
        }
        assert!(!text.contains("panicked"), "{text}");
    }
}

#[test]
fn delete_cycle_stops_removal_and_unignoring_releases_it() {
    let s = Scenario::mutual("01", "");
    s.write("main.crn", "");
    s.write("readers.crn", "");
    for text in s.stopped_delete_cycle(COMMANDS, &[]) {
        assert_two_member_delete_cycle(&text, "`mock.test.resource.a`");
    }
    s.write("main.crn", resource("a", "a", "comment = d.identifier"));
    s.write("readers.crn", reader("comment = 'x'", ""));
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.d"]);
    s.edges_are("a", &["d"]);
    s.edges_are("d", &[]);
    assert_eq!(s.actual("d")["comment"], "x");
    s.write("main.crn", "");
    s.write("readers.crn", "");
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.a", "delete test.resource.d"]);
    s.before("delete test.resource.a", "delete test.resource.d");
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn delete_ring_stops_all_removals_but_allows_removing_one_reader() {
    for (label, all) in [("05/all", true), ("05/b", false)] {
        let s = Scenario::ring(label, "");
        let b = s.row("b");
        s.write(
            "main.crn",
            if all {
                String::new()
            } else {
                resource("a", "a", "comment = d.identifier") + &reader("comment = 'x'", "comment")
            },
        );
        if all {
            s.stopped_delete_cycle(
                COMMANDS,
                &[
                    "`mock.test.resource.a`",
                    "`mock.test.resource.b`",
                    "`mock.test.resource.d`",
                ],
            );
        } else {
            s.unchanged(PLAN, 0);
            s.run(APPLY, 0);
            s.mutations_are(&["update test.resource.a", "delete test.resource.b"]);
            s.before("update test.resource.a", "delete test.resource.b");
            s.gone("b", &b);
            assert_eq!(s.rows().len(), 2);
            s.edges_are("a", &["d"]);
            s.edges_are("d", &["a"]);
        }
    }
}

#[test]
fn delete_cycle_stops_renamed_replacements_before_creates() {
    for (label, next) in [
        ("06a", resource("a", "a2", "replacement_key = 'k2'")),
        (
            "06b",
            resource("a", "a2", "replacement_key = 'k2' comment = d.identifier")
                + &resource(
                    "d",
                    "d2",
                    "replacement_key = 'k2' comment = 'x' directives { ignore_changes = [comment] }",
                ),
        ),
    ] {
        let s = Scenario::mutual(label, "replacement_key = 'k1'");
        s.write("main.crn", &next);
        s.write("readers.crn", "");
        for text in s.stopped_delete_cycle(COMMANDS, &[]) {
            assert_two_member_delete_cycle(&text, "`mock.test.resource.a`");
        }
        if label == "06b" {
            s.write(
                "main.crn",
                resource("a", "a", "replacement_key = 'k1' comment = d.identifier"),
            );
            s.write(
                "readers.crn",
                reader("replacement_key = 'k1' comment = 'x'", ""),
            );
            s.run(APPLY, 0);
            s.mutations_are(&["update test.resource.d"]);
            s.edges_are("d", &[]);
            s.write("main.crn", next);
            s.write("readers.crn", "");
            s.run(APPLY, 0);
            s.mutations_are(&[
                "create test.resource.a",
                "create test.resource.d",
                "delete test.resource.a",
                "delete test.resource.d",
            ]);
            s.before("delete test.resource.a", "delete test.resource.d");
            assert!(
                s.rows()
                    .iter()
                    .all(|row| { row["deposed"].as_array().is_none_or(|old| old.is_empty()) })
            );
            assert_eq!(s.rows().len(), 2);
            assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 2);
            assert_eq!(s.actual("a")["name"], "a2");
            assert_eq!(s.actual("d")["name"], "d2");
            s.no_changes();
        }
    }
}

#[test]
fn delete_cycle_keeps_replaced_producer_with_live_reader() {
    let s = Scenario::replaced_mutual("06d");
    let text = s.unchanged(PLAN, 0);
    for expected in [
        "Plan: 0 to add, 0 to change, 0 to destroy.",
        "the old object is kept",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn replacing_delete_ring_stops_before_creates_and_unignoring_releases_it() {
    let s = Scenario::ring("61", "replacement_key = 'k1'");
    let next = resource("a", "a2", "replacement_key = 'k2' comment = b.identifier")
        + &resource("b", "b2", "replacement_key = 'k2' comment = d.identifier")
        + &resource(
            "d",
            "d2",
            "replacement_key = 'k2' comment = 'x' directives { ignore_changes = [comment] }",
        );
    s.write("main.crn", &next);
    s.stopped_delete_cycle(
        COMMANDS,
        &[concat!(
            "`mock.test.resource.a` -> `mock.test.resource.d` -> ",
            "`mock.test.resource.b` -> `mock.test.resource.a`",
        )],
    );
    s.write(
        "main.crn",
        resource("a", "a", "replacement_key = 'k1' comment = b.identifier")
            + &resource("b", "b", "replacement_key = 'k1' comment = d.identifier")
            + &reader("replacement_key = 'k1' comment = 'x'", ""),
    );
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.d"]);
    s.edges_are("d", &[]);
    assert_eq!(s.actual("d")["comment"], "x");
    s.write("main.crn", next);
    s.run(APPLY, 0);
    s.mutations_are(&[
        "create test.resource.a",
        "create test.resource.b",
        "create test.resource.d",
        "delete test.resource.a",
        "delete test.resource.b",
        "delete test.resource.d",
    ]);
    s.before("delete test.resource.a", "delete test.resource.b");
    s.before("delete test.resource.b", "delete test.resource.d");
    assert!(
        s.rows()
            .iter()
            .all(|row| { row["deposed"].as_array().is_none_or(|old| old.is_empty()) })
    );
    assert_eq!(s.rows().len(), 3);
    assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 3);
    for identity in ["a", "b", "d"] {
        assert_eq!(s.actual(identity)["name"], format!("{identity}2"));
    }
    s.no_changes();
}

#[test]
fn no_change_apply_preserves_delete_cycle_until_an_attribute_changes() {
    let s = Scenario::mutual("62", "");
    s.external("d", "comment", json!("ext"));
    s.write("readers.crn", reader("comment = 'ext'", ""));
    let text = s.unchanged(APPLY, 0);
    assert!(text.contains("No changes"), "{text}");
    s.edges_are("a", &["d"]);
    s.edges_are("d", &["a"]);
    s.write("main.crn", "");
    s.write("readers.crn", "");
    for text in s.stopped_delete_cycle(COMMANDS, &["reports no changes"]) {
        assert_two_member_delete_cycle(&text, "`mock.test.resource.a`");
    }
    s.write(
        "main.crn",
        resource(
            "a",
            "a",
            "comment = d.identifier tags = { refresh = 'dependencies' }",
        ),
    );
    s.write("readers.crn", reader("comment = 'ext'", ""));
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.a"]);
    s.edges_are("a", &["d"]);
    s.edges_are("d", &[]);
    assert_eq!(s.actual("d")["comment"], "ext");
    s.write("main.crn", "");
    s.write("readers.crn", "");
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.a", "delete test.resource.d"]);
    s.before("delete test.resource.a", "delete test.resource.d");
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn delete_cycle_stops_removal_of_last_reader_of_old_generation() {
    let s = Scenario::replaced_mutual("07b");
    let (a, d) = (s.row("a"), s.row("d"));
    let old = a["deposed"][0]["identifier"].as_str().unwrap();
    s.write(
        "main.crn",
        resource("a", "a2", "replacement_key = 'k2' comment = 'x'"),
    );
    s.write("readers.crn", "");
    for text in s.stopped_delete_cycle(
        COMMANDS,
        &["If this error comes back after one of these, try another."],
    ) {
        assert_two_member_delete_cycle(&text, "the old object of `mock.test.resource.a`");
    }
    s.write(
        "readers.crn",
        reader("replacement_key = 'k1' comment = 'x'", ""),
    );
    s.run(APPLY, 0);
    s.mutations_are(&[
        "update test.resource.a",
        "update test.resource.d",
        "delete test.resource.a",
    ]);
    assert!(s.json(MOCK)["states"].get(old).is_none());
    assert!(
        s.row("a")["deposed"]
            .as_array()
            .is_none_or(|old| old.is_empty())
    );
    assert_eq!(
        s.row("a")["current"]["identifier"],
        a["current"]["identifier"]
    );
    assert_eq!(s.rows().len(), 2);
    assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 2);
    s.no_changes();
    s.write("readers.crn", "");
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.d"]);
    s.gone("d", &d);
    assert_eq!(s.rows().len(), 1);
    assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 1);
    s.no_changes();
}

#[test]
fn delete_cycle_stops_ignored_for_children_before_deletes() {
    let children = |comment| {
        format!(
            "let cs = for (i, k) in ['p','q'] {{\n\
               mock.test.resource {{ name = \"c-${{i}}-${{k}}\" comment = {comment}\n\
                 directives {{ ignore_changes = [comment] }} }}\n\
             }}\n"
        )
    };
    let s = Scenario::applied("09", &(producer("a") + &children("a.identifier")));
    s.write(
        "main.crn",
        resource("a", "a", "comment = cs[0].identifier") + &children("'x'"),
    );
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.a"]);
    s.edges_are("a", &["cs[0]"]);
    for child in ["cs[0]", "cs[1]"] {
        s.edges_are(child, &["a"]);
        assert_eq!(s.actual(child)["comment"], s.actual("a")["identifier"]);
    }
    s.write("main.crn", "");
    s.stopped_delete_cycle(
        COMMANDS,
        &["`mock.test.resource.a`", "`mock.test.resource.cs[0]`"],
    );
}

#[test]
fn delete_cycle_in_deferred_teardown_stops_before_mutations_and_can_be_released() {
    let g = "let g = mock.test.deferred_source { name = 'g' }\n";
    let children = |comment| {
        format!(
            "let cs = for (i, n) in ['p','q'] {{\n\
               mock.test.resource {{ name = \"c-${{n}}\" comment = {comment}\n\
                 directives {{ ignore_changes = [comment] }} }}\n\
             }}\n"
        )
    };
    let s = Scenario::applied(
        "deferred teardown cycle",
        &(g.to_owned() + &children("a.identifier") + &producer("a")),
    );
    let previous =
        g.to_owned() + &children("'x'") + &resource("a", "a", "comment = cs[0].identifier");
    s.write("main.crn", &previous);
    s.run(APPLY, 0);
    s.edges_are("a", &["cs[0]"]);
    for child in ["cs[0]", "cs[1]"] {
        s.edges_are(child, &["a"]);
        assert_eq!(s.actual(child)["comment"], s.actual("a")["identifier"]);
    }
    let next = "let g = mock.test.deferred_source { name = 'g2' }\n\
                let cs = for v in g.generated_strings {\n\
                  mock.test.resource {\n\
                    name = \"c-${v}\"\n\
                    comment = 'x'\n\
                    directives { ignore_changes = [comment] }\n\
                  }\n\
                }\n"
    .to_owned()
        + &producer("zz");
    s.write("main.crn", &next);
    let state = fs::read(s.temp.path().join(STATE)).unwrap();
    let outputs = s.stopped_delete_cycle(
        &[PLAN, APPLY],
        &[
            "`mock.test.resource.a`",
            "`mock.test.resource.cs[0]`",
            "Or add `removed { from = mock.test.resource \"a\" }`",
        ],
    );
    let messages: Vec<_> = outputs
        .iter()
        .map(|text| {
            text.split_once("these resources cannot be deleted")
                .unwrap()
                .1
                .lines()
                .next()
                .unwrap()
        })
        .collect();
    for message in &messages {
        for member in ["`mock.test.resource.a`", "`mock.test.resource.cs[0]`"] {
            assert!(message.contains(member), "{message}");
        }
    }
    assert_eq!(messages[0], messages[1]);
    assert_eq!(fs::read(s.temp.path().join(STATE)).unwrap(), state);
    assert_eq!(s.actual("g")["name"], "g");
    assert!(s.rows().iter().all(|row| row["identity"] != "zz"));

    s.write(
        "main.crn",
        previous.replace("directives { ignore_changes = [comment] }", ""),
    );
    s.run(APPLY, 0);
    for child in ["cs[0]", "cs[1]"] {
        s.edges_are(child, &[]);
        assert_eq!(s.actual(child)["comment"], "x");
    }
    s.write("main.crn", next);
    s.run(APPLY, 0);
    assert_eq!(s.rows().len(), 4);
    assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 4);
    for (identity, name) in [("g", "g2"), ("cs.x", "c-x"), ("cs.y", "c-y"), ("zz", "zz")] {
        assert_eq!(s.actual(identity)["name"], name);
    }
}

#[test]
fn delete_cycle_from_explicit_dependency_can_be_released() {
    let s = Scenario::applied(
        "10",
        &configuration("a", "comment = SOURCE.identifier", "comment"),
    );
    s.write(
        "main.crn",
        resource("a", "a", "directives { depends_on = [d] }") + &reader("comment = 'x'", "comment"),
    );
    s.run(APPLY, 0);
    s.edges_are("a", &[]);
    s.edges_are("d", &["a"]);
    assert_eq!(s.row("a")["directives"]["depends_on"][0]["identity"], "d");
    s.write("main.crn", "");
    for text in s.stopped_delete_cycle(COMMANDS, &[]) {
        assert_two_member_delete_cycle(&text, "`mock.test.resource.a`");
    }
    s.write(
        "main.crn",
        producer("a") + &reader("comment = 'x'", "comment"),
    );
    s.run(APPLY, 0);
    s.write("main.crn", "");
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.d", "delete test.resource.a"]);
    s.before("delete test.resource.d", "delete test.resource.a");
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn delete_cycle_after_failed_update_can_be_recovered() {
    let s = Scenario::applied(
        "14",
        &(producer("y") + &resource("n", "n", "comment = y.identifier")),
    );
    let reversed = resource("y", "y", "comment = n.identifier") + &producer("n");
    s.write("main.crn", &reversed);
    let text = s.run_env(
        APPLY,
        &[("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.n")],
        1,
    );
    assert!(
        text.contains("CARINA_MOCK_UPDATE_FAIL_FOR requested"),
        "{text}"
    );
    s.mutations_are(&["update test.resource.y"]);
    s.edges_are("y", &["n"]);
    s.edges_are("n", &["y"]);
    s.write("main.crn", "");
    s.stopped_delete_cycle(
        COMMANDS,
        &["`mock.test.resource.y`", "`mock.test.resource.n`"],
    );
    s.write("main.crn", reversed);
    s.run(APPLY, 0);
    s.mutations_are(&["update test.resource.n"]);
    s.edges_are("n", &[]);
    s.write("main.crn", "");
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.y", "delete test.resource.n"]);
    s.before("delete test.resource.y", "delete test.resource.n");
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn delete_cycle_stops_unrelated_create() {
    let s = Scenario::mutual("17", "");
    s.write("main.crn", producer("z"));
    s.write("readers.crn", "");
    for text in s.stopped_delete_cycle(COMMANDS, &[]) {
        assert_two_member_delete_cycle(&text, "`mock.test.resource.a`");
    }
}

#[test]
fn removed_block_breaks_delete_cycle_without_deleting_producer() {
    let s = Scenario::mutual("11", "");
    let (a, d) = (s.actual("a"), s.row("d"));
    s.write("main.crn", "removed { from = mock.test.resource \"a\" }\n");
    s.write("readers.crn", "");
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.d"]);
    s.gone("d", &d);
    assert!(s.rows().is_empty());
    let mock = s.json(MOCK);
    assert_eq!(mock["states"].as_object().unwrap().len(), 1);
    assert_eq!(
        mock["states"].as_object().unwrap().values().next().unwrap(),
        &a
    );
}

#[test]
fn removed_suggestion_breaks_delete_cycle_with_current_and_old_objects() {
    let s = Scenario::replaced_mutual("11/replaced");
    let (a, d) = (s.row("a"), s.row("d"));
    let removed = "removed { from = mock.test.resource \"d\" }";
    s.write("main.crn", "");
    s.write("readers.crn", "");
    s.stopped_delete_cycle(COMMANDS, &[&format!("Or add `{removed}`")]);
    s.write("main.crn", removed);
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.a", "delete test.resource.a"]);
    s.gone("a", &a);
    let mock = s.json(MOCK);
    assert!(
        mock["states"]
            .get(a["deposed"][0]["identifier"].as_str().unwrap())
            .is_none()
    );
    assert!(s.rows().is_empty());
    assert_eq!(mock["states"].as_object().unwrap().len(), 1);
    assert_eq!(
        mock["states"][d["current"]["identifier"].as_str().unwrap()],
        d["current"]["attributes"]
    );
}

#[test]
fn acyclic_ignored_reader_is_deleted_before_producer() {
    let s = Scenario::applied(
        "15",
        &configuration("a", "comment = SOURCE.identifier", "comment"),
    );
    s.write("main.crn", "");
    s.unchanged(PLAN, 0);
    s.run(APPLY, 0);
    s.mutations_are(&["delete test.resource.d", "delete test.resource.a"]);
    s.before("delete test.resource.d", "delete test.resource.a");
    assert!(s.rows().is_empty());
    assert!(s.json(MOCK)["states"].as_object().unwrap().is_empty());
}

#[test]
fn saved_delete_cycle_stops_before_mutations() {
    let s = Scenario::applied(
        "04",
        &configuration("a", "comment = SOURCE.identifier", "comment"),
    );
    s.write("main.crn", "");
    s.unchanged(SAVE, 0);
    let mut plan = s.json("f.plan");
    let effects = plan["plan"]["effects"].as_array_mut().unwrap();
    let d = effects
        .iter()
        .filter_map(|effect| effect.get("Delete"))
        .find(|delete| delete["id"]["identity"] == "d")
        .unwrap();
    let dependencies = d["dependencies"].as_array().unwrap();
    assert_eq!(dependencies.len(), 1);
    assert_eq!(dependencies[0]["identity"], "a");
    let mut dependency = dependencies[0].clone();
    dependency["identity"] = json!("d");
    // Stand in for a plan saved before deletion-cycle validation existed.
    let a = effects
        .iter_mut()
        .filter_map(|effect| effect.get_mut("Delete"))
        .find(|delete| delete["id"]["identity"] == "a")
        .unwrap();
    assert_eq!(a["dependencies"], json!([]));
    a["dependencies"] = json!([dependency]);
    s.write("f.plan", serde_json::to_vec_pretty(&plan).unwrap());
    for text in s.stopped_delete_cycle(&[SAVED_APPLY], &["reports no changes"]) {
        assert_two_member_delete_cycle(&text, "`mock.test.resource.a`");
    }
}

// #5018: reject replacements that would newly leave a cycle of kept old objects.
fn cycle_resource(binding: &str, name: &str, key: &str, comment: &str, ignored: &str) -> String {
    let mut fields = String::new();
    if !key.is_empty() {
        fields += &format!("replacement_key = {key} ");
    }
    if !comment.is_empty() {
        fields += &format!("comment = {comment} ");
    }
    if !ignored.is_empty() {
        fields += &format!("directives {{ ignore_changes = [{ignored}] }}");
    }
    resource(binding, name, &fields)
}

fn kept_pair(key: &str, suffix: &str, ignored: bool) -> String {
    cycle_resource(
        "a",
        &format!("a{suffix}"),
        &format!("'{key}'"),
        "d.identifier",
        "",
    ) + &cycle_resource(
        "d",
        &format!("d{suffix}"),
        &format!("'{key}'"),
        "'x'",
        if ignored { "comment" } else { "" },
    )
}

fn kept_ring(key: &str, suffix: &str, ignored: bool) -> String {
    kept_pair(key, suffix, ignored).replace("comment = d.identifier", "comment = b.identifier")
        + &cycle_resource(
            "b",
            &format!("b{suffix}"),
            &format!("'{key}'"),
            "d.identifier",
            "",
        )
}

fn create_only_d(name: &str, key: &str, ignored: bool) -> String {
    cycle_resource(
        "d",
        name,
        key,
        "",
        if ignored { "replacement_key" } else { "" },
    )
}

fn updatable_d(name: &str, key: &str, ignored: bool) -> String {
    cycle_resource(
        "d",
        name,
        &format!("'{key}'"),
        "'x'",
        if ignored { "comment" } else { "" },
    )
}

fn for_cycle(
    key: &str,
    suffix: &str,
    ignored: bool,
    a_comment: &str,
    child_comment: &str,
) -> String {
    cycle_resource(
        "a",
        &format!("a{suffix}"),
        &format!("'{key}'"),
        a_comment,
        "",
    ) + &format!(
        "let cs = for (i, k) in ['p', 'q'] {{\n\
               mock.test.resource {{ name = \"c{suffix}-${{k}}\" replacement_key = '{key}'\n\
                 comment = {child_comment}\n{}\
               }}\n\
             }}\n",
        if ignored {
            "directives { ignore_changes = [comment] }\n"
        } else {
            ""
        },
    )
}

const MOVE_A_TO_B: &str = "moved { from = mock.test.resource 'a' to = mock.test.resource 'b' }\n";
const KEPT_CYCLE_ERROR: &str = "this change would leave old objects that Carina can never delete, because each of them must wait until another is deleted: ";
const CURRENT_PAIR: &[(&str, &str)] = &[("current", "a"), ("current", "d")];
const OLD_A_CURRENT_D: &[(&str, &str)] = &[("old", "a"), ("current", "d")];

impl Scenario {
    fn holder(&self, binding: &str, value: &str, ignored: bool) {
        self.write(
            &format!("{binding}.crn"),
            cycle_resource(
                binding,
                binding,
                "",
                value,
                if ignored { "comment" } else { "" },
            ),
        );
    }

    fn with_holder(self, binding: &str, source: &str) -> Self {
        self.holder(binding, &format!("{source}.identifier"), true);
        self.run(APPLY, 0);
        self.holder(binding, "'x'", true);
        self
    }

    fn kept_mutual(label: &str) -> Self {
        Self::mutual(label, "replacement_key = 'k1'").with_holder("e", "a")
    }

    fn create_only_mutual(label: &str, both: bool) -> Self {
        let d = |value| {
            if both {
                create_only_d("d", value, true)
            } else {
                cycle_resource("d", "d", "'k1'", value, "comment")
            }
        };
        let s = Self::applied(
            label,
            &(cycle_resource("a", "a", "'k1'", "", "") + &d("a.identifier")),
        );
        s.apply_cycle(&(cycle_resource("a", "a1", "d.identifier", "", "") + &d("'x'")));
        let s = s.with_holder("e", "a");
        assert_eq!(
            s.row("a")["deposed"].as_array().unwrap().len(),
            1,
            "{}",
            s.label
        );
        s.edges_are("a", &["d"]);
        s.edges_are("d", &["a"]);
        s
    }

    fn cycle_config(&self, main: &str) {
        self.write("readers.crn", "");
        self.write("main.crn", main);
    }

    fn apply_cycle(&self, main: &str) {
        self.cycle_config(main);
        self.unchanged(PLAN, 0);
        self.unchanged(SAVE, 0);
        fs::remove_file(self.temp.path().join("f.plan")).unwrap();
        self.run(APPLY, 0);
    }

    fn stopped_pair_delete_cycle(&self, main: &str) {
        self.cycle_config(main);
        let state = fs::read(self.temp.path().join(STATE)).unwrap();
        for args in COMMANDS {
            for text in self.stopped_delete_cycle(&[args], &[]) {
                assert_two_member_delete_cycle(&text, "`mock.test.resource.a`");
                assert!(!text.contains(KEPT_CYCLE_ERROR), "{text}");
            }
            assert_eq!(fs::read(self.temp.path().join(STATE)).unwrap(), state);
            assert!(!self.temp.path().join("f.plan").exists());
        }
    }

    // members[0] is the cycle member kept by the named external reader.
    fn stopped_kept_cycle(
        &self,
        members: &[(&str, &str)],
        reader: &str,
        attribute: Option<&str>,
    ) -> String {
        let labels: Vec<_> = members
            .iter()
            .map(|(generation, identity)| {
                format!("the {generation} object of `mock.test.resource.{identity}`")
            })
            .collect();
        let reason = if let Some(attribute) = attribute {
            format!(
                "`mock.test.resource.{reader}` still uses it through \"{attribute}\" (in ignore_changes)"
            )
        } else {
            format!(
                "the create of `mock.test.resource.{reader}` is unfinished and may still use it"
            )
        };
        let project = self.temp.path().to_str().unwrap();
        let apply = carina_core::hint::ProjectCommand::new("apply", self.temp.path()).to_string();
        let guidance = format!(
            "\nThe {} would be kept, because {reason}.\n\
             To continue, put the previous definitions back, do one of these in a separate `{apply}`, and then make this change again:\n  \
             - if one of them uses another through an attribute in `ignore_changes`: take that attribute out of `ignore_changes`. This sets the configured value, or replaces the resource, so first check that no other tool manages that value.\n  \
             - change one of them so that it no longer uses the other.\n  \
             - make each resource named above as still using one of them stop using it: take the attribute out of its `ignore_changes`, or let its unfinished create finish.\n\
             Doing both in one `{apply}` does not help, because the old objects keep the values they have.\n\
             If this error, or another one about objects that wait for each other, comes up after one of these, do another as well.",
            labels[0].strip_prefix("the ").unwrap(),
        );
        let state = fs::read(self.temp.path().join(STATE)).unwrap();
        let mut error = String::new();
        for args in COMMANDS {
            // Exercise project-scoped command rendering as well as PLAN/SAVE/APPLY.
            let mut args = args.to_vec();
            args[1] = project;
            assert!(!self.temp.path().join("f.plan").exists(), "{}", self.label);
            let text = self.unchanged(&args, 1);
            assert_eq!(
                fs::read(self.temp.path().join(STATE)).unwrap(),
                state,
                "{}: {args:?}",
                self.label
            );
            assert!(
                !self.temp.path().join("f.plan").exists(),
                "{}: {args:?}\n{text}",
                self.label
            );
            assert_eq!(
                text.matches(KEPT_CYCLE_ERROR).count(),
                1,
                "{}: {args:?}\n{text}",
                self.label
            );
            assert!(
                (0..labels.len()).any(|offset| {
                    let path = (0..=labels.len())
                        .map(|index| labels[(offset + index) % labels.len()].as_str())
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    let expected = format!("{KEPT_CYCLE_ERROR}{path}.{guidance}");
                    text.contains(&expected)
                }),
                "{}: {args:?}: wrong cycle or guidance\n{text}",
                self.label
            );
            let kept_lines: Vec<_> = text
                .lines()
                .filter(|line| line.contains("would be kept"))
                .collect();
            assert_eq!(kept_lines.len(), 1, "{text}");
            assert!(kept_lines[0].contains(&reason), "{text}");
            if reader == "f" {
                assert!(!kept_lines[0].contains("`mock.test.resource.e`"), "{text}");
            }
            assert!(
                !text.contains("these resources cannot be deleted,"),
                "{text}"
            );
            let start = text.find(KEPT_CYCLE_ERROR).unwrap();
            let end = text.find(&guidance).unwrap() + guidance.len();
            error = text[start..end].replace(project, "<project>");
        }
        error
    }

    fn object_ids(&self, identities: &[&str]) -> Vec<String> {
        identities
            .iter()
            .flat_map(|identity| {
                let row = self.row(identity);
                std::iter::once(row["current"]["identifier"].as_str().unwrap().to_owned())
                    .chain(
                        row["deposed"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|old| old["identifier"].as_str().unwrap().to_owned()),
                    )
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn objects_gone(&self, identifiers: &[String]) {
        let mock = self.json(MOCK);
        for identifier in identifiers {
            assert!(
                mock["states"].get(identifier).is_none(),
                "{}: real object {identifier} remains",
                self.label
            );
        }
    }

    fn no_old_rows(&self) {
        assert!(
            self.rows()
                .iter()
                .all(|row| row["deposed"].as_array().is_none_or(Vec::is_empty)),
            "{}: {}",
            self.label,
            self.json(STATE)
        );
    }

    fn finished_cycle(&self, retired: &[String], expected: &[(&str, &str)]) {
        self.objects_gone(retired);
        self.no_old_rows();
        assert_eq!(self.rows().len(), expected.len(), "{}", self.label);
        assert_eq!(
            self.json(MOCK)["states"].as_object().unwrap().len(),
            expected.len(),
            "{}",
            self.label
        );
        for (identity, name) in expected {
            assert_eq!(
                self.actual(identity)["name"],
                *name,
                "{}: {identity}",
                self.label
            );
        }
        self.no_changes();
    }

    fn legacy_kept_cycle(label: &str) -> Self {
        let s = Self::kept_mutual(label);
        let old_d = s.row("d");
        // Replacing only a and creating an unrelated d2 is allowed. Convert that
        // normal run's d2 into d's current object to model a pre-#5018 state.
        // All real objects and a's old generation come from the normal apply.
        s.apply_cycle(
            &(cycle_resource("a", "a2", "'k2'", "next_d.identifier", "")
                + &updatable_d("d", "k1", true)
                + &cycle_resource("next_d", "d2", "'k2'", "'x'", "comment")),
        );
        let next_d = s.row("next_d");
        let mut state = s.json(STATE);
        let rows = state["resources"].as_array_mut().unwrap();
        rows.retain(|row| row["identity"] != "next_d");
        let d = rows.iter_mut().find(|row| row["identity"] == "d").unwrap();
        d["current"] = next_d["current"].clone();
        d["dependency_bindings"] = next_d["dependency_bindings"].clone();
        d["deposed"] = json!([{
            "key": "legacy-d",
            "identifier": old_d["current"]["identifier"],
            "attributes": old_d["current"]["attributes"],
            "dependency_bindings": old_d["dependency_bindings"],
        }]);
        let a = rows.iter_mut().find(|row| row["identity"] == "a").unwrap();
        for edge in a["dependency_bindings"].as_array_mut().unwrap() {
            assert_eq!(edge["identity"], "next_d");
            edge["identity"] = json!("d");
        }
        s.write(STATE, serde_json::to_vec_pretty(&state).unwrap());
        s.cycle_config(&kept_pair("k2", "2", true));
        for identity in ["a", "d"] {
            assert_eq!(
                s.row(identity)["deposed"].as_array().unwrap().len(),
                1,
                "{}",
                s.label
            );
        }
        s
    }

    fn legacy_objects_are(&self, old_a: &Value, old_d: &Value) {
        for (identity, old) in [("a", old_a), ("d", old_d)] {
            assert_eq!(self.row(identity)["deposed"], *old, "{}", self.label);
            for object in old.as_array().unwrap() {
                assert_eq!(
                    self.json(MOCK)["states"][object["identifier"].as_str().unwrap()],
                    object["attributes"],
                    "{}",
                    self.label
                );
            }
        }
    }
}

#[test]
fn kept_delete_cycle_pair_stops_and_separate_ways_out_finish() {
    // 50, 54, c50/i: each recovery starts from the state left by a rejected change.
    for way in ["unignore", "remove_use", "release_reader"] {
        let s = Scenario::kept_mutual(&format!("50/{way}"));
        let retired = s.object_ids(&["a", "d"]);
        let next = kept_pair("k2", "2", true);
        s.cycle_config(&next);
        s.stopped_kept_cycle(CURRENT_PAIR, "e", Some("comment"));
        if way == "release_reader" {
            s.holder("e", "'x'", false);
            s.apply_cycle(&kept_pair("k1", "", true));
            s.stopped_pair_delete_cycle(&next);
        }
        let fix = if way == "remove_use" {
            kept_pair("k1", "", true).replace("comment = d.identifier", "comment = 'y'")
        } else {
            kept_pair("k1", "", false)
        };
        s.apply_cycle(&fix);
        s.apply_cycle(&next);
        if way != "release_reader" {
            s.holder("e", "'x'", false);
            s.apply_cycle(&next);
        }
        s.finished_cycle(&retired, &[("a", "a2"), ("d", "d2"), ("e", "e")]);
    }
}

#[test]
fn kept_delete_cycle_unignoring_during_replacement_still_stops() {
    // c50/ii: changing the new d does not change the old d's ignored value.
    let s = Scenario::kept_mutual("50/unignore at once");
    s.cycle_config(&kept_pair("k2", "2", false));
    s.stopped_kept_cycle(CURRENT_PAIR, "e", Some("comment"));
}

#[test]
fn kept_delete_cycle_ring_stops_and_separate_ways_out_finish() {
    for unignore in [true, false] {
        let s = Scenario::ring(&format!("81/unignore={unignore}"), "replacement_key = 'k1'")
            .with_holder("e", "a");
        let retired = s.object_ids(&["a", "b", "d"]);
        let next = kept_ring("k2", "2", true);
        s.cycle_config(&next);
        s.stopped_kept_cycle(
            &[("current", "a"), ("current", "d"), ("current", "b")],
            "e",
            Some("comment"),
        );
        let fix = if unignore {
            kept_ring("k1", "", false)
        } else {
            kept_ring("k1", "", true).replace("comment = b.identifier", "comment = 'y'")
        };
        s.apply_cycle(&fix);
        s.apply_cycle(&next);
        s.holder("e", "'x'", false);
        s.apply_cycle(&next);
        s.finished_cycle(
            &retired,
            &[("a", "a2"), ("b", "b2"), ("d", "d2"), ("e", "e")],
        );
    }
}

#[test]
fn kept_delete_cycle_replacing_only_part_of_ring_is_allowed() {
    let s = Scenario::ring("81c", "replacement_key = 'k1'").with_holder("e", "a");
    let retired = s.object_ids(&["a", "b"]);
    let next = cycle_resource("a", "a2", "'k2'", "b.identifier", "")
        + &cycle_resource("b", "b2", "'k2'", "d.identifier", "")
        + &updatable_d("d", "k1", true);
    s.apply_cycle(&next);
    s.holder("e", "'x'", false);
    s.apply_cycle(&next);
    s.apply_cycle(&next.replace("directives { ignore_changes = [comment] }", ""));
    s.finished_cycle(
        &retired,
        &[("a", "a2"), ("b", "b2"), ("d", "d"), ("e", "e")],
    );
}

#[test]
fn kept_delete_cycle_create_only_ignored_input_stops_and_ways_out_finish() {
    for unignore in [true, false] {
        let s = Scenario::applied(
            &format!("82/unignore={unignore}"),
            &(cycle_resource("a", "a", "'k1'", "", "") + &create_only_d("d", "a.identifier", true)),
        );
        s.apply_cycle(
            &(cycle_resource("a", "a", "'k1'", "d.identifier", "")
                + &create_only_d("d", "'x'", true)),
        );
        let s = s.with_holder("e", "a");
        let mut retired = s.object_ids(&["a", "d"]);
        let a2 = cycle_resource("a", "a2", "'k2'", "d.identifier", "");
        s.cycle_config(&(a2.clone() + &create_only_d("d2", "'z'", false)));
        s.stopped_kept_cycle(CURRENT_PAIR, "e", Some("comment"));
        let final_d = if unignore {
            s.apply_cycle(
                &(cycle_resource("a", "a", "'k1'", "d.identifier", "")
                    + &create_only_d("d2", "'x'", false)),
            );
            retired.extend(s.object_ids(&["d"]));
            "d3"
        } else {
            s.apply_cycle(
                &(cycle_resource("a", "a", "'k1'", "'y'", "") + &create_only_d("d", "'x'", true)),
            );
            "d2"
        };
        let next = a2 + &create_only_d(final_d, "'z'", false);
        s.apply_cycle(&next);
        s.holder("e", "'x'", false);
        s.apply_cycle(&next);
        s.finished_cycle(&retired, &[("a", "a2"), ("d", final_d), ("e", "e")]);
    }
}

#[test]
fn kept_delete_cycle_both_create_only_need_reader_release_after_way_two() {
    // 92, 92b, 96: way two replaces a, so e still holds the earlier a's use of d.
    let s = Scenario::create_only_mutual("92/96", true);
    let mut retired = s.object_ids(&["a", "d"]);
    let d = create_only_d("d", "'x'", true);
    let d2 = create_only_d("d2", "'x'", false);
    s.cycle_config(&(cycle_resource("a", "a2", "d.identifier", "", "") + &d2));
    s.stopped_kept_cycle(CURRENT_PAIR, "e", Some("comment"));
    let cut = cycle_resource("a", "a2", "'y'", "", "");
    s.apply_cycle(&(cut.clone() + &d));
    retired.extend(s.object_ids(&["a"]));
    s.cycle_config(&(cut.clone() + &d2));
    s.stopped_kept_cycle(OLD_A_CURRENT_D, "e", Some("comment"));
    s.holder("e", "'x'", false);
    s.apply_cycle(&(cut + &d));
    s.apply_cycle(&(cycle_resource("a", "a3", "d.identifier", "", "") + &d2));
    s.finished_cycle(&retired, &[("a", "a3"), ("d", "d2"), ("e", "e")]);
}

#[test]
fn kept_delete_cycle_both_create_only_need_both_ways_after_reader_release() {
    // 92a2, 96c: after e is released the same change gets the #5013 error.
    let s = Scenario::create_only_mutual("92/96c", true);
    let mut retired = s.object_ids(&["a", "d"]);
    let d = create_only_d("d", "'x'", true);
    let next =
        cycle_resource("a", "a2", "d.identifier", "", "") + &create_only_d("d2", "'x'", false);
    s.cycle_config(&next);
    s.stopped_kept_cycle(CURRENT_PAIR, "e", Some("comment"));
    s.holder("e", "'x'", false);
    s.apply_cycle(&(cycle_resource("a", "a1", "d.identifier", "", "") + &d));
    s.stopped_pair_delete_cycle(&next);
    s.apply_cycle(&(cycle_resource("a", "a2", "'y'", "", "") + &d));
    retired.extend(s.object_ids(&["a"]));
    s.apply_cycle(
        &(cycle_resource("a", "a3", "d.identifier", "", "") + &create_only_d("d2", "'x'", false)),
    );
    s.finished_cycle(&retired, &[("a", "a3"), ("d", "d2"), ("e", "e")]);
}

#[test]
fn kept_delete_cycle_create_only_a_way_one_finishes() {
    let s = Scenario::create_only_mutual("93a", false);
    let retired = s.object_ids(&["a", "d"]);
    s.apply_cycle(
        &(cycle_resource("a", "a1", "d.identifier", "", "") + &updatable_d("d", "k1", false)),
    );
    let next = cycle_resource("a", "a2", "d.identifier", "", "") + &updatable_d("d2", "k2", true);
    s.apply_cycle(&next);
    s.holder("e", "'x'", false);
    s.apply_cycle(&next);
    s.finished_cycle(&retired, &[("a", "a2"), ("d", "d2"), ("e", "e")]);
}

#[test]
fn kept_delete_cycle_create_only_a_way_two_needs_another_step() {
    for release_e in [true, false] {
        let s = Scenario::create_only_mutual(&format!("93/97/release_e={release_e}"), false);
        let mut retired = s.object_ids(&["a", "d"]);
        s.cycle_config(
            &(cycle_resource("a", "a2", "d.identifier", "", "") + &updatable_d("d2", "k2", true)),
        );
        s.stopped_kept_cycle(CURRENT_PAIR, "e", Some("comment"));
        let cut = cycle_resource("a", "a2", "'y'", "", "");
        s.apply_cycle(&(cut.clone() + &updatable_d("d", "k1", true)));
        retired.extend(s.object_ids(&["a"]));
        let next =
            cycle_resource("a", "a3", "d.identifier", "", "") + &updatable_d("d2", "k2", true);
        s.cycle_config(&next);
        s.stopped_kept_cycle(OLD_A_CURRENT_D, "e", Some("comment"));
        if release_e {
            s.holder("e", "'x'", false);
            s.apply_cycle(&(cut + &updatable_d("d", "k1", true)));
        } else {
            s.apply_cycle(&(cut + &updatable_d("d", "k1", false)));
        }
        s.apply_cycle(&next);
        s.holder("e", "'x'", false);
        s.apply_cycle(&next);
        s.finished_cycle(&retired, &[("a", "a3"), ("d", "d2"), ("e", "e")]);
    }
}

#[test]
fn kept_delete_cycle_old_only_pair_allows_unrelated_changes() {
    for change in ["unchanged", "create", "replace_pair", "replace_a"] {
        let s = Scenario::legacy_kept_cycle(&format!("90b/90c/{change}"));
        let (old_a, old_d) = (s.row("a")["deposed"].clone(), s.row("d")["deposed"].clone());
        let pair = kept_pair("k2", "2", true);
        match change {
            "unchanged" => {
                for args in COMMANDS {
                    s.unchanged(args, 0);
                }
                assert!(s.temp.path().join("f.plan").exists());
            }
            "create" => {
                s.apply_cycle(&(pair + &producer("z")));
                assert_eq!(s.actual("z")["name"], "z");
            }
            "replace_pair" => {
                s.apply_cycle(
                    &(pair.clone()
                        + &cycle_resource("p", "p", "'k1'", "", "")
                        + &cycle_resource("q", "q", "'k1'", "p.identifier", "")),
                );
                let retired = s.object_ids(&["p", "q"]);
                s.apply_cycle(
                    &(pair
                        + &cycle_resource("p", "p2", "'k2'", "", "")
                        + &cycle_resource("q", "q2", "'k2'", "p.identifier", "")),
                );
                s.objects_gone(&retired);
                for identity in ["p", "q"] {
                    assert!(
                        s.row(identity)["deposed"]
                            .as_array()
                            .is_none_or(Vec::is_empty)
                    );
                    assert_eq!(s.actual(identity)["name"], format!("{identity}2"));
                }
            }
            "replace_a" => {
                let retired = vec![
                    s.row("a")["current"]["identifier"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                ];
                s.apply_cycle(
                    &(cycle_resource("a", "a3", "'k3'", "d.identifier", "")
                        + &updatable_d("d2", "k2", true)),
                );
                s.objects_gone(&retired);
                assert_eq!(s.actual("a")["name"], "a3");
            }
            _ => unreachable!(),
        }
        s.legacy_objects_are(&old_a, &old_d);
        let extra = match change {
            "create" => 1,
            "replace_pair" => 2,
            _ => 0,
        };
        assert_eq!(s.rows().len(), 3 + extra);
        assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 5 + extra);
        let text = s.unchanged(PLAN, 0);
        assert!(
            text.contains("Plan: 0 to add, 0 to change, 0 to destroy."),
            "{text}"
        );
    }
}

#[test]
fn kept_delete_cycle_new_member_of_legacy_pair_names_its_own_reader() {
    for cut_a in [true, false] {
        let s =
            Scenario::legacy_kept_cycle(&format!("90/90a/94a/cut_a={cut_a}")).with_holder("f", "a");
        let (old_a, old_d) = (s.row("a")["deposed"].clone(), s.row("d")["deposed"].clone());
        let intermediate = vec![
            s.row("a")["current"]["identifier"]
                .as_str()
                .unwrap()
                .to_owned(),
        ];
        let next =
            cycle_resource("a", "a3", "'k3'", "d.identifier", "") + &updatable_d("d2", "k2", true);
        s.cycle_config(&next);
        s.stopped_kept_cycle(&[("current", "a"), ("old", "d")], "f", Some("comment"));
        if cut_a {
            s.apply_cycle(
                &(cycle_resource("a", "a2", "'k2'", "'y'", "") + &updatable_d("d2", "k2", true)),
            );
        } else {
            s.holder("f", "'x'", false);
            s.apply_cycle(&kept_pair("k2", "2", true));
        }
        s.apply_cycle(&next);
        s.holder("f", "'x'", false);
        s.apply_cycle(&next);
        s.objects_gone(&intermediate);
        // 90a/94a retain the pre-existing pair; no additional old a may remain.
        s.legacy_objects_are(&old_a, &old_d);
        assert_eq!(s.json(MOCK)["states"].as_object().unwrap().len(), 6);
        let text = s.unchanged(PLAN, 0);
        assert!(
            text.contains("Plan: 0 to add, 0 to change, 0 to destroy."),
            "{text}"
        );
    }
}

#[test]
fn kept_delete_cycle_moves_stop_and_separate_ways_out_finish() {
    let mut errors = std::collections::BTreeMap::new();
    for (move_first, unignore) in [(false, true), (false, false), (true, true), (true, false)] {
        let s = Scenario::kept_mutual(&format!(
            "86/98/move_first={move_first}/unignore={unignore}"
        ));
        let retired = s.object_ids(&["a", "d"]);
        let moved = |key, suffix, ignored| {
            kept_pair(key, suffix, ignored).replacen("let a =", "let b =", 1)
        };
        if move_first {
            s.apply_cycle(&(moved("k1", "", true) + MOVE_A_TO_B));
            s.edges_are("e", &["b"]);
        }
        let next = moved("k2", "2", true) + if move_first { "" } else { MOVE_A_TO_B };
        s.cycle_config(&next);
        let error =
            s.stopped_kept_cycle(&[("current", "b"), ("current", "d")], "e", Some("comment"));
        if let Some(expected) = errors.insert(unignore, error.clone()) {
            assert_eq!(error, expected);
        }
        let fix = if move_first {
            moved("k1", "", !unignore)
        } else {
            kept_pair("k1", "", !unignore)
        };
        let fix = if unignore {
            fix
        } else {
            fix.replace("comment = d.identifier", "comment = 'y'")
        };
        s.apply_cycle(&fix);
        s.apply_cycle(&next);
        s.holder("e", "'x'", false);
        s.apply_cycle(&moved("k2", "2", true));
        s.finished_cycle(&retired, &[("b", "a2"), ("d", "d2"), ("e", "e")]);
    }
}

#[test]
fn kept_delete_cycle_moves_old_a_and_newly_replaced_d_stop() {
    let mut errors = Vec::new();
    for move_first in [false, true] {
        let s = Scenario::kept_mutual(&format!("88/move_first={move_first}"));
        let retired = s.object_ids(&["a", "d"]);
        let a2 = cycle_resource("a", "a2", "'k2'", "d.identifier", "");
        s.apply_cycle(&(a2.clone() + &updatable_d("d", "k1", true)));
        assert_eq!(s.row("a")["deposed"].as_array().unwrap().len(), 1);
        if move_first {
            s.apply_cycle(
                &(a2.replacen("let a =", "let b =", 1)
                    + &updatable_d("d", "k1", true)
                    + MOVE_A_TO_B),
            );
            s.edges_are("e", &["b"]);
        }
        let moved = kept_pair("k2", "2", true).replacen("let a =", "let b =", 1);
        let next = moved.clone() + if move_first { "" } else { MOVE_A_TO_B };
        s.cycle_config(&next);
        errors.push(s.stopped_kept_cycle(&[("old", "b"), ("current", "d")], "e", Some("comment")));
        // Way one runs separately, under the old name when the move was rejected.
        let fix = a2 + &updatable_d("d", "k1", false);
        s.apply_cycle(&if move_first {
            fix.replacen("let a =", "let b =", 1)
        } else {
            fix
        });
        s.apply_cycle(&next);
        s.holder("e", "'x'", false);
        s.apply_cycle(&moved);
        s.finished_cycle(&retired, &[("b", "a2"), ("d", "d2"), ("e", "e")]);
    }
    assert_eq!(errors[0], errors[1]);
}

#[test]
fn kept_delete_cycle_moves_only_a_replaced_is_allowed() {
    for move_first in [false, true] {
        let s = Scenario::kept_mutual(&format!("86/control/move_first={move_first}"));
        let retired = s.object_ids(&["a"]);
        if move_first {
            s.apply_cycle(
                &(kept_pair("k1", "", true).replacen("let a =", "let b =", 1) + MOVE_A_TO_B),
            );
        }
        let moved =
            cycle_resource("b", "a2", "'k2'", "d.identifier", "") + &updatable_d("d", "k1", true);
        let old_a = s.actual(if move_first { "b" } else { "a" });
        s.apply_cycle(&(moved.clone() + if move_first { "" } else { MOVE_A_TO_B }));
        for reader in ["d", "e"] {
            assert_eq!(s.actual(reader)["comment"], old_a["identifier"]);
        }
        assert_eq!(s.row("b")["deposed"].as_array().unwrap().len(), 1);
        s.holder("e", "'x'", false);
        s.apply_cycle(&moved.replace("directives { ignore_changes = [comment] }", ""));
        s.finished_cycle(&retired, &[("b", "a2"), ("d", "d"), ("e", "e")]);
    }
}

#[test]
fn kept_delete_cycle_moves_unkept_deletes_stop_and_separate_unignore_finishes() {
    let s = Scenario::mutual("86/unkept/#5019", "replacement_key = 'k1'");
    let retired = s.object_ids(&["a", "d"]);
    let next = kept_pair("k2", "2", true);
    s.stopped_pair_delete_cycle(&next);
    let moved = next.replacen("let a =", "let b =", 1) + MOVE_A_TO_B;
    s.cycle_config(&moved);
    let state = fs::read(s.temp.path().join(STATE)).unwrap();
    for args in COMMANDS {
        for text in s.stopped_delete_cycle(&[args], &[]) {
            assert_two_member_delete_cycle(&text, "`mock.test.resource.b`");
            assert!(!text.contains(KEPT_CYCLE_ERROR), "{text}");
        }
        assert_eq!(fs::read(s.temp.path().join(STATE)).unwrap(), state);
        assert!(!s.temp.path().join("f.plan").exists());
    }
    s.apply_cycle(&kept_pair("k1", "", false));
    s.apply_cycle(&moved);
    s.finished_cycle(&retired, &[("b", "a2"), ("d", "d2")]);
}

#[test]
fn kept_delete_cycle_only_a_replaced_is_allowed() {
    let s = Scenario::kept_mutual("06d/c50/iii");
    let retired = s.object_ids(&["a"]);
    let next =
        cycle_resource("a", "a2", "'k2'", "d.identifier", "") + &updatable_d("d", "k1", true);
    s.apply_cycle(&next);
    s.holder("e", "'x'", false);
    s.apply_cycle(&next);
    s.apply_cycle(&next.replace("directives { ignore_changes = [comment] }", ""));
    s.finished_cycle(&retired, &[("a", "a2"), ("d", "d"), ("e", "e")]);
}

#[test]
fn kept_delete_cycle_removed_member_is_not_counted() {
    let s = Scenario::kept_mutual("95");
    let (a, retired) = (s.actual("a"), s.object_ids(&["d"]));
    let a_identifier = s.row("a")["current"]["identifier"]
        .as_str()
        .unwrap()
        .to_owned();
    let d2 = updatable_d("d2", "k2", true);
    s.apply_cycle(&("removed { from = mock.test.resource 'a' }\n".to_owned() + &d2));
    s.holder("e", "'x'", false);
    s.apply_cycle(&d2);
    s.objects_gone(&retired);
    s.no_old_rows();
    assert!(s.rows().iter().all(|row| row["identity"] != "a"));
    assert_eq!(s.rows().len(), 2);
    assert_eq!(s.actual("d")["name"], "d2");
    let mock = s.json(MOCK);
    assert_eq!(mock["states"].as_object().unwrap().len(), 3);
    assert_eq!(mock["states"][&a_identifier], a);
    s.no_changes();
}

#[test]
fn kept_delete_cycle_depends_on_without_value_use_is_allowed() {
    for drop_depends_on in [false, true] {
        let s = Scenario::applied(
            &format!("91/drop_depends_on={drop_depends_on}"),
            &(cycle_resource("a", "a", "'k1'", "", "")
                + &cycle_resource("d", "d", "'k1'", "a.identifier", "comment")),
        )
        .with_holder("e", "a")
        .with_holder("f", "d");
        let pair = |key, suffix, depends_on| {
            let a = cycle_resource("a", &format!("a{suffix}"), &format!("'{key}'"), "", "");
            (if depends_on {
                a.replace(" }\n", " directives { depends_on = [d] } }\n")
            } else {
                a
            }) + &updatable_d(&format!("d{suffix}"), key, true)
        };
        s.apply_cycle(&pair("k1", "", true));
        for (identity, edges) in [
            ("a", &[][..]),
            ("d", &["a"][..]),
            ("e", &["a"][..]),
            ("f", &["d"][..]),
        ] {
            s.edges_are(identity, edges);
        }
        assert_eq!(s.row("a")["directives"]["depends_on"][0]["identity"], "d");
        let retired = s.object_ids(&["a", "d"]);
        let next = pair("k2", "2", !drop_depends_on);
        s.apply_cycle(&next);
        for identity in ["a", "d"] {
            assert_eq!(s.row(identity)["deposed"].as_array().unwrap().len(), 1);
        }
        s.holder("e", "'x'", false);
        s.holder("f", "'x'", false);
        s.apply_cycle(&next);
        s.finished_cycle(
            &retired,
            &[("a", "a2"), ("d", "d2"), ("e", "e"), ("f", "f")],
        );
    }
}

#[test]
fn kept_delete_cycle_recorded_value_use_also_in_depends_on_still_stops() {
    for drop_depends_on in [false, true] {
        let s = Scenario::kept_mutual(&format!("91/value/drop_depends_on={drop_depends_on}"));
        let pair = |key, suffix| {
            kept_pair(key, suffix, true).replace(
                "comment = d.identifier",
                "comment = d.identifier directives { depends_on = [d] }",
            )
        };
        s.apply_cycle(&pair("k1", ""));
        s.edges_are("a", &["d"]);
        assert_eq!(s.row("a")["directives"]["depends_on"][0]["identity"], "d");
        s.cycle_config(&if drop_depends_on {
            kept_pair("k2", "2", true)
        } else {
            pair("k2", "2")
        });
        s.stopped_kept_cycle(CURRENT_PAIR, "e", Some("comment"));
    }
}

#[test]
fn kept_delete_cycle_for_child_stops_and_unignoring_first_finishes() {
    let s = Scenario::applied("85", &for_cycle("k1", "", true, "", "a.identifier"));
    s.apply_cycle(&for_cycle("k1", "", true, "cs[0].identifier", "'x'"));
    let s = s.with_holder("e", "a");
    let retired = s.object_ids(&["a", "cs[0]", "cs[1]"]);
    let next = for_cycle("k2", "2", true, "cs[0].identifier", "'x'");
    s.cycle_config(&next);
    s.stopped_kept_cycle(
        &[("current", "a"), ("current", "cs[0]")],
        "e",
        Some("comment"),
    );
    s.apply_cycle(&for_cycle("k1", "", false, "cs[0].identifier", "'x'"));
    s.apply_cycle(&next);
    s.holder("e", "'x'", false);
    s.apply_cycle(&next);
    s.finished_cycle(
        &retired,
        &[
            ("a", "a2"),
            ("cs[0]", "c2-p"),
            ("cs[1]", "c2-q"),
            ("e", "e"),
        ],
    );
}

#[test]
fn kept_delete_cycle_unfinished_reader_stops_before_resume() {
    let s = Scenario::mutual("84", "replacement_key = 'k1'");
    s.holder("e", "a.identifier", false);
    let text = s.run_env(APPLY, &[("CARINA_MOCK_CREATE_MODE", "pending")], 1);
    assert!(
        text.contains("unfinished create recorded in state"),
        "{text}"
    );
    assert_eq!(s.row("e")["current"]["kind"], "create_in_flight");
    s.cycle_config(&kept_pair("k2", "2", true));
    s.stopped_kept_cycle(CURRENT_PAIR, "e", None);
}

#[test]
fn kept_delete_cycle_half_applied_reverse_stops_until_finished() {
    let s = Scenario::applied(
        "87",
        &(cycle_resource("y", "y", "'k1'", "", "")
            + &cycle_resource("n", "n", "'k1'", "y.identifier", "")),
    )
    .with_holder("e", "y");
    let retired = s.object_ids(&["y", "n"]);
    let reversed = cycle_resource("y", "y", "'k1'", "n.identifier", "")
        + &cycle_resource("n", "n", "'k1'", "", "");
    s.cycle_config(&reversed);
    let text = s.run_env(
        APPLY,
        &[("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.n")],
        1,
    );
    assert!(
        text.contains("CARINA_MOCK_UPDATE_FAIL_FOR requested"),
        "{text}"
    );
    s.edges_are("y", &["n"]);
    s.edges_are("n", &["y"]);
    let next = cycle_resource("y", "y2", "'k2'", "n.identifier", "")
        + &cycle_resource("n", "n2", "'k2'", "", "");
    s.cycle_config(&next);
    s.stopped_kept_cycle(&[("current", "y"), ("current", "n")], "e", Some("comment"));
    s.apply_cycle(&reversed);
    s.apply_cycle(&next);
    s.holder("e", "'x'", false);
    s.apply_cycle(&next);
    s.finished_cycle(&retired, &[("y", "y2"), ("n", "n2"), ("e", "e")]);
}

#[test]
fn kept_delete_cycle_old_a_and_newly_replaced_d_stop() {
    let s = Scenario::kept_mutual("88");
    let retired = s.object_ids(&["a", "d"]);
    let a2 = cycle_resource("a", "a2", "'k2'", "d.identifier", "");
    s.apply_cycle(&(a2.clone() + &updatable_d("d", "k1", true)));
    let next = kept_pair("k2", "2", true);
    s.cycle_config(&next);
    s.stopped_kept_cycle(OLD_A_CURRENT_D, "e", Some("comment"));
    s.apply_cycle(&(a2 + &updatable_d("d", "k1", false)));
    s.apply_cycle(&next);
    s.holder("e", "'x'", false);
    s.apply_cycle(&next);
    s.finished_cycle(&retired, &[("a", "a2"), ("d", "d2"), ("e", "e")]);
}

#[test]
fn kept_delete_cycle_address_only_wait_still_stops() {
    let s = Scenario::applied(
        "89",
        &(cycle_resource("d", "d", "'k1'", "", "")
            + &cycle_resource("a", "a", "'k1'", "d.identifier", "")),
    )
    .with_holder("e", "a");
    let a2 = cycle_resource("a", "a2", "'k2'", "", "");
    s.apply_cycle(&(a2.clone() + &cycle_resource("d", "d", "'k1'", "", "")));
    s.apply_cycle(&(a2.clone() + &cycle_resource("d", "d", "'k1'", "a.identifier", "")));
    assert_eq!(s.actual("d")["comment"], s.actual("a")["identifier"]);
    assert_ne!(
        s.actual("d")["comment"],
        s.row("a")["deposed"][0]["attributes"]["identifier"]
    );
    s.cycle_config(&(a2 + &cycle_resource("d", "d2", "'k2'", "a.identifier", "")));
    s.stopped_kept_cycle(OLD_A_CURRENT_D, "e", Some("comment"));
}
