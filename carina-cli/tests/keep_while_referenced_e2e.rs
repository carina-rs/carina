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
        &["An old object keeps the values it has, so change a listed resource that is not an old object, in the way above that fits it."],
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
