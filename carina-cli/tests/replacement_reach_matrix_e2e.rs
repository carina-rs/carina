//! Mixed replacement reads change each attribute in only one apply (#4893).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Followed,
    Old,
    Decided,
}

#[derive(Clone, Copy)]
struct Part(&'static str, Kind);

const PARTS: [Part; 13] = [
    Part("d.comment", Kind::Followed),
    Part("d.tags[\"k\"]", Kind::Followed),
    Part("m.comment", Kind::Followed),
    Part("i.out", Kind::Followed),
    Part("di.comment", Kind::Old),
    Part("di2.tags[\"k\"]", Kind::Old),
    Part("di2.tags[\"o\"]", Kind::Old),
    Part("w.comment", Kind::Old),
    Part("m2.comment", Kind::Old),
    Part("m3.comment", Kind::Old),
    Part("d.name", Kind::Decided),
    Part("d.identifier", Kind::Decided),
    Part("r.name", Kind::Decided),
];

// Fill from main; the empty baseline deliberately prints all these rows.
const MAIN_OLD_NAME_OPERATIONS: &[(&str, [&[&str]; 3])] = &[];

struct Field {
    name: &'static str,
    expression: String,
    parts: Vec<Part>,
}

#[derive(Debug, Default)]
struct Round {
    planned: bool,
    operations: Vec<String>,
    changed: BTreeSet<&'static str>,
}

struct Reader {
    binding: String,
    fields: Vec<Field>,
    rounds: [Round; 3],
}

impl Reader {
    fn new(binding: String, fields: Vec<Field>) -> Self {
        Self {
            binding,
            fields,
            rounds: std::array::from_fn(|_| Round::default()),
        }
    }

    fn describe(&self) -> String {
        let fields = self
            .fields
            .iter()
            .map(|field| {
                let kinds = field.parts.iter().map(|part| part.1).collect::<Vec<_>>();
                format!("{} = {} ({kinds:?})", field.name, field.expression)
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}: {fields}; rounds: {:?}", self.binding, self.rounds)
    }
}

fn configuration() -> (String, Vec<Reader>) {
    let mut main = String::from(
        r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier tags = { k = r.identifier } }
let m = mock.test.resource { name = "m" comment = d.comment }
let component = use { source = "./module" }
let i = component { v = r.identifier }
let di = mock.test.resource { name = "di" comment = r.identifier directives { ignore_changes = [comment] } }
let m2 = mock.test.resource { name = "m2" comment = di.comment }
let di2 = mock.test.resource { name = "di2" tags = { k = r.identifier, o = r.identifier } directives { ignore_changes = [tags["k"]] } }
let w = wait d { until = d.name == "d" }
let m3 = mock.test.resource { name = "m3" comment = w.comment }
"#,
    );
    let combinations = (0..PARTS.len()).map(|index| vec![PARTS[index]]).chain(
        (0..PARTS.len()).flat_map(|a| (a + 1..PARTS.len()).map(move |b| vec![PARTS[a], PARTS[b]])),
    );
    let mut readers = Vec::new();
    let mut representatives = BTreeSet::new();
    for (index, parts) in combinations.enumerate() {
        let interpolation = parts
            .iter()
            .map(|part| format!("${{{}}}", part.0))
            .collect::<Vec<_>>()
            .join("-");
        let name = format!("n{index:03}");
        let expression = format!("\"{name}-{interpolation}\"");
        main.push_str(&format!(
            "let {name} = mock.test.resource {{ name = {expression} }}\n"
        ));
        readers.push(Reader::new(
            name,
            vec![Field {
                name: "name",
                expression,
                parts: parts.clone(),
            }],
        ));
        let name = format!("c{index:03}");
        let expression = format!("\"{interpolation}\"");
        main.push_str(&format!(
            "let {name} = mock.test.resource {{ name = \"{name}\" comment = {expression} }}\n"
        ));
        readers.push(Reader::new(
            name.clone(),
            vec![Field {
                name: "comment",
                expression,
                parts: parts.clone(),
            }],
        ));
        if let [a, b] = parts.as_slice() {
            let split = format!("t{:03}", index - PARTS.len());
            main.push_str(&format!(
                "let {split} = mock.test.resource {{ name = \"{split}\" comment = {} tags = {{ a = {} }} }}\n",
                a.0, b.0,
            ));
            readers.push(Reader::new(
                split,
                vec![
                    Field {
                        name: "comment",
                        expression: a.0.into(),
                        parts: vec![*a],
                    },
                    Field {
                        name: "tags",
                        expression: format!("{{ a = {} }}", b.0),
                        parts: vec![*b],
                    },
                ],
            ));
            if representatives.insert((a.1, b.1)) {
                let child = format!("f{:03}", representatives.len());
                let expression = format!("{name}.comment");
                main.push_str(&format!(
                    "let {child} = mock.test.resource {{ name = \"{child}\" comment = {expression} }}\n"
                ));
                readers.push(Reader::new(
                    child,
                    vec![Field {
                        name: "comment",
                        expression,
                        parts: parts.clone(),
                    }],
                ));
            }
        }
    }
    assert_eq!(readers.len(), 266);
    (main, readers)
}

fn run(project: &Path, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CARINA_MOCK_") {
            command.env_remove(name);
        }
    }
    let output = command
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("CARINA_MOCK_STATE_FILE", project.join("mock-state.json"))
        .env("CARINA_MOCK_OP_LOG", project.join("operations.log"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{args:?}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap()
}

fn snapshot(project: &Path) -> BTreeMap<String, Value> {
    let state: Value =
        serde_json::from_slice(&fs::read(project.join("carina.state.json")).unwrap()).unwrap();
    state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|resource| {
            Some((
                resource["binding"].as_str()?.to_owned(),
                resource["current"]["attributes"].clone(),
            ))
        })
        .collect()
}

#[test]
fn replacement_reach_matrix() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fs::write(project.join("providers.crn"), "provider mock {}\n").unwrap();
    fs::write(
        project.join("backend.crn"),
        "backend local { path = 'carina.state.json' }\n",
    )
    .unwrap();
    fs::write(project.join("exports.crn"), "").unwrap();
    fs::create_dir(project.join("module")).unwrap();
    fs::write(
        project.join("module/main.crn"),
        "arguments { v: String }\nlet d = mock.test.resource { name = 'inner' comment = v }\nattributes { out: String = d.comment }\n",
    )
    .unwrap();
    let (main, mut readers) = configuration();
    fs::write(project.join("main.crn"), &main).unwrap();
    run(project, &["init", "."]);
    fs::write(project.join("operations.log"), "").unwrap();
    run(project, &["apply", ".", "--auto-approve", "--lock=false"]);
    let mut before = snapshot(project);
    fs::write(project.join("main.crn"), main.replace("alpha", "beta")).unwrap();
    for round in 0..3 {
        let plan = run(project, &["plan", "."]);
        let effects = plan
            .split_once("Execution Plan:")
            .map_or("", |(_, body)| body)
            .lines()
            .filter_map(|line| {
                let (_, resource) = line.split_once("mock.test.resource ")?;
                Some(resource.split_whitespace().next()?.to_owned())
            })
            .collect::<BTreeSet<_>>();
        if effects.is_empty() {
            break;
        }
        fs::write(project.join("operations.log"), "").unwrap();
        run(project, &["apply", ".", "--auto-approve", "--lock=false"]);
        let log = fs::read_to_string(project.join("operations.log")).unwrap();
        let mut operations: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for line in log.lines() {
            if let Some((op @ ("create" | "update" | "delete"), resource)) = line.split_once(' ')
                && let Some(binding) = resource.strip_prefix("test.resource.")
            {
                operations.entry(binding).or_default().push(op.to_owned());
            }
        }
        let after = snapshot(project);
        for reader in &mut readers {
            let mut operations = operations
                .remove(reader.binding.as_str())
                .unwrap_or_default();
            operations.sort();
            if operations == ["create", "delete"] {
                operations = vec!["replace".into()];
            }
            let changed = reader
                .fields
                .iter()
                .filter(|field| {
                    before
                        .get(&reader.binding)
                        .and_then(|attrs| attrs.get(field.name))
                        != after
                            .get(&reader.binding)
                            .and_then(|attrs| attrs.get(field.name))
                })
                .map(|field| field.name)
                .collect();
            reader.rounds[round] = Round {
                planned: effects.contains(&reader.binding),
                operations,
                changed,
            };
        }
        before = after;
    }
    let mut violations = Vec::new();
    let final_plan: Value = serde_json::from_str(&run(project, &["plan", ".", "--json"])).unwrap();
    let remaining = final_plan["plan"]["effects"].as_array().unwrap();
    if !remaining.is_empty() {
        violations.push(format!(
            "{} effects remain after three applies",
            remaining.len()
        ));
    }
    let mut main_rows = Vec::new();
    let mut main_descriptions = Vec::new();
    for reader in &readers {
        let parts = reader
            .fields
            .iter()
            .flat_map(|field| &field.parts)
            .collect::<Vec<_>>();
        let main_only = parts.iter().any(|part| part.1 == Kind::Old)
            && parts.iter().any(|part| part.0 == "r.name");
        let mut reasons = Vec::new();
        for (round, result) in reader.rounds.iter().enumerate() {
            if result.planned != !result.operations.is_empty() {
                reasons.push(format!("round {}: plan/apply disagree", round + 1));
            }
            if result.operations.len() > 1 {
                reasons.push(format!("round {}: multiple operations", round + 1));
            }
        }
        if main_only {
            main_rows.push((
                reader.binding.clone(),
                reader.rounds.each_ref().map(|r| r.operations.clone()),
            ));
            main_descriptions.push(reader.describe());
        } else {
            if reader.fields.len() == 1
                && reader
                    .rounds
                    .iter()
                    .filter(|r| !r.operations.is_empty())
                    .count()
                    > 1
            {
                reasons.push("changes in multiple rounds".into());
            }
            for field in &reader.fields {
                let changed = reader
                    .rounds
                    .iter()
                    .enumerate()
                    .filter_map(|(round, result)| {
                        result.changed.contains(field.name).then_some(round + 1)
                    })
                    .collect::<Vec<_>>();
                if changed.len() > 1 {
                    reasons.push(format!("{} changes in multiple rounds", field.name));
                }
                let expected = if field.parts.iter().any(|part| part.1 == Kind::Old) {
                    Some(vec![2])
                } else if field.parts.iter().any(|part| part.1 == Kind::Followed) {
                    Some(vec![1])
                } else {
                    None
                };
                if let Some(expected) = expected
                    && changed != expected
                {
                    reasons.push(format!(
                        "{}: changed in {changed:?}, expected {expected:?}",
                        field.name
                    ));
                }
            }
        }
        if !reasons.is_empty() {
            violations.push(format!("{}\n  {}", reader.describe(), reasons.join("; ")));
        }
    }
    let expected_main = MAIN_OLD_NAME_OPERATIONS
        .iter()
        .map(|(binding, rounds)| {
            (
                binding.to_string(),
                rounds.map(|ops| ops.iter().map(|op| op.to_string()).collect::<Vec<_>>()),
            )
        })
        .collect::<Vec<_>>();
    if main_rows != expected_main {
        violations.push(format!(
            "r.name + Old baseline: expected {expected_main:#?}, observed {main_rows:#?}\n{}",
            main_descriptions.join("\n"),
        ));
    }
    assert!(violations.is_empty(), "{}", violations.join("\n\n"));
}
