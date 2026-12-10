//! Deferred-for child takeover (#4575, #4671), removed collisions (#4674),
//! and convergence after apply-time expansion (#3563).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const GENERATED_STRINGS: &str = r#"["a","b"]"#;
const REMOVED_COLLISION: &str = "removed block from mock.test.resource rs[0] collides with desired resource mock.test.resource rs[0]: applying this plan would both upsert and clean up the same resource id";

#[derive(Clone, Copy)]
enum LoopShape {
    Positional,
    ValueKeyed,
    Module,
}

impl LoopShape {
    fn binding(self) -> &'static str {
        match self {
            Self::Positional | Self::ValueKeyed => "rs",
            Self::Module => "r.rs",
        }
    }

    fn child(self, index: usize) -> String {
        match self {
            Self::Positional | Self::Module => format!("{}[{index}]", self.binding()),
            Self::ValueKeyed => format!("rs.{}", ["a", "b"][index]),
        }
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Move,
    Import,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Import => "import",
        }
    }

    fn applied_line(self, target: &str) -> String {
        match self {
            Self::Move => {
                format!("-> Moving mock.test.resource.old -> mock.test.resource.{target}")
            }
            Self::Import => format!("✓ Imported mock.test.resource.{target}"),
        }
    }
}

#[derive(Clone, Copy)]
enum ApplyMode {
    Live,
    SavedPlan,
}

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
    operation_log: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create deferred-child state-op fixture");
        let project = temp.path().to_path_buf();
        let scenario = Self {
            mock_state: project.join("mock-provider-state.json"),
            operation_log: project.join("mock-provider-operations.log"),
            project,
            _temp: temp,
        };
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write("main.crn", "");
        assert_success("carina init", &scenario.carina(&["init", "."]));
        scenario
    }

    fn write(&self, relative: &str, source: &str) {
        let path = self.project.join(relative);
        fs::create_dir_all(path.parent().expect("fixture file parent"))
            .expect("create fixture directory");
        fs::write(path, source).expect("write fixture configuration");
    }

    fn carina(&self, args: &[&str]) -> Output {
        self.carina_with_strings(args, GENERATED_STRINGS)
    }

    fn carina_with_strings(&self, args: &[&str], strings: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env("CARINA_MOCK_GENERATED_STRINGS", strings)
            .args(args)
            .output()
            .expect("run carina")
    }

    fn deferred_loop(&self, shape: LoopShape) {
        self.producer("producer");
        let main = match shape {
            LoopShape::Positional => {
                "let rs = for (_, x) in producer.generated_strings { mock.test.resource { name = x } }\n"
            }
            LoopShape::ValueKeyed => {
                "let rs = for x in producer.generated_strings { mock.test.resource { name = x } }\n"
            }
            LoopShape::Module => {
                self.write("mod/arguments.crn", "arguments { items: list(String) }\n");
                self.write(
                    "mod/main.crn",
                    "let rs = for (_, x) in items { mock.test.resource { name = x } }\n",
                );
                "let m = use { source = './mod' }\nlet r = m { items = producer.generated_strings }\n"
            }
        };
        self.write("main.crn", main);
    }

    fn producer(&self, name: &str) {
        self.write(
            "producer.crn",
            &format!("let producer = mock.test.deferred_source {{ name = '{name}' }}\n"),
        );
    }

    fn prepare_object(&self, operation: Operation) -> String {
        match operation {
            Operation::Move => {
                self.write("main.crn", "let old = mock.test.resource { name = 'a' }\n");
                assert_success(
                    "create moved-from object",
                    &self.carina(&["apply", ".", "--auto-approve"]),
                );
                identifier(row(&self.state(), "old")).to_owned()
            }
            Operation::Import => self.prepare_external_object("a"),
        }
    }

    fn prepare_external_object(&self, name: &str) -> String {
        // Create a real external object with the same mock store, then
        // discard its managing state without deleting the object.
        let mut seed = Self::new();
        seed.mock_state = self.mock_state.clone();
        seed.write(
            "main.crn",
            &format!("let external = mock.test.resource {{ name = '{name}' }}\n"),
        );
        assert_success(
            "create external object to import",
            &seed.carina(&["apply", ".", "--auto-approve"]),
        );
        let identifier = identifier(row(&seed.state(), "external")).to_owned();
        fs::remove_file(seed.project.join("carina.state.json"))
            .expect("discard external object's managing state");
        identifier
    }

    fn state_op(&self, operation: Operation, target: &str, identifier: &str) {
        match operation {
            Operation::Move => self.write(
                "moved.crn",
                &format!(
                    "moved {{ from = mock.test.resource 'old' to = mock.test.resource '{target}' }}\n"
                ),
            ),
            Operation::Import => self.write(
                "import.crn",
                &format!(
                    "import {{ to = mock.test.resource '{target}' id = '{identifier}' }}\n"
                ),
            ),
        }
    }

    fn plan(&self, mode: ApplyMode, strings: &str) -> Output {
        let args: &[&str] = match mode {
            ApplyMode::Live => &["plan", "."],
            ApplyMode::SavedPlan => &["plan", ".", "--out", "p.json"],
        };
        self.carina_with_strings(args, strings)
    }

    fn apply(&self, mode: ApplyMode, strings: &str) -> Output {
        let path = match mode {
            ApplyMode::Live => ".",
            ApplyMode::SavedPlan => "p.json",
        };
        self.carina_with_strings(&["apply", path, "--auto-approve"], strings)
    }

    fn state(&self) -> Value {
        read_json(&self.project.join("carina.state.json"))
    }

    fn objects(&self) -> serde_json::Map<String, Value> {
        read_json(&self.mock_state)["states"]
            .as_object()
            .expect("mock provider states object")
            .clone()
    }

    fn clear_operations(&self) {
        fs::write(&self.operation_log, "").expect("clear mock operation log");
    }

    fn operations(&self) -> Vec<String> {
        fs::read_to_string(&self.operation_log)
            .expect("read mock operation log")
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(
        &fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
    )
    .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(label: &str, output: &Output) -> String {
    let text = output_text(output);
    assert!(output.status.success(), "{label} failed:\n{text}");
    text
}

fn rows(state: &Value) -> &[Value] {
    state["resources"].as_array().expect("state resources")
}

fn find_row<'a>(state: &'a Value, address: &str) -> Option<&'a Value> {
    rows(state).iter().find(|row| row["identity"] == address)
}

fn row<'a>(state: &'a Value, address: &str) -> &'a Value {
    find_row(state, address).unwrap_or_else(|| panic!("missing state row {address}: {state:#}"))
}

fn identifier(row: &Value) -> &str {
    row["current"]["identifier"]
        .as_str()
        .expect("state row provider identifier")
}

fn assert_line_ends_with(text: &str, expected: &str) {
    assert!(
        text.lines().any(|line| line.trim_end().ends_with(expected)),
        "missing line ending in {expected:?}:\n{text}",
    );
}

fn assert_pending(text: &str, shape: LoopShape) {
    assert_line_ends_with(
        text,
        &format!(
            "+ mock.test.resource {}[*] (N records after producer applies)",
            shape.binding(),
        ),
    );
}

fn assert_no_changes(scenario: &Scenario) {
    let plan = assert_success("second carina plan", &scenario.carina(&["plan", "."]));
    assert_line_ends_with(&plan, "No changes. Infrastructure is up-to-date.");
}

fn assert_serialized_takeover(plan: &Value, operation: Operation, target: &str) {
    assert_eq!(plan["version"], 51);
    let effects = plan["plan"]["effects"].as_array().expect("saved effects");
    assert!(
        effects
            .iter()
            .all(|effect| effect.get("Move").is_none() && effect.get("Import").is_none()),
        "owned operations must not be top-level: {plan:#}"
    );
    let payload = effects
        .iter()
        .find_map(|effect| {
            effect
                .get("DeferredCreate")
                .or_else(|| effect.get("DeferredReplace"))
        })
        .expect("deferred owner");
    let takeovers = payload["takeovers"]
        .as_array()
        .expect("serialized takeovers");
    assert_eq!(takeovers.len(), 1);
    let (variant, id) = match operation {
        Operation::Move => ("Move", "to"),
        Operation::Import => ("Import", "id"),
    };
    assert_eq!(takeovers[0][variant][id]["identity"], target);
}

fn assert_takeover(shape: LoopShape, operation: Operation, mode: ApplyMode) {
    let scenario = Scenario::new();
    let original_identifier = scenario.prepare_object(operation);
    scenario.deferred_loop(shape);
    let target = shape.child(0);
    let sibling = shape.child(1);
    scenario.state_op(operation, &target, &original_identifier);

    let plan = assert_success(
        "plan child takeover",
        &scenario.plan(mode, GENERATED_STRINGS),
    );
    assert_pending(&plan, shape);
    match operation {
        Operation::Move => {
            assert!(plan.contains("1 to move"), "{plan}");
            assert_line_ends_with(
                &plan,
                &format!("-> mock.test.resource {target} (moved from: old)"),
            );
        }
        Operation::Import => {
            assert!(plan.contains("1 to import"), "{plan}");
            assert_line_ends_with(
                &plan,
                &format!("<- mock.test.resource {target} (import: {original_identifier})"),
            );
        }
    }

    let serialized = match mode {
        ApplyMode::SavedPlan => read_json(&scenario.project.join("p.json")),
        ApplyMode::Live => {
            let output = scenario.carina(&["plan", ".", "--json"]);
            assert_success("JSON plan child takeover", &output);
            serde_json::from_slice(&output.stdout).expect("JSON plan document")
        }
    };
    assert_serialized_takeover(&serialized, operation, &target);

    scenario.clear_operations();
    let apply = assert_success(
        "apply child takeover",
        &scenario.apply(mode, GENERATED_STRINGS),
    );
    let operations = scenario.operations();
    assert!(
        !operations.contains(&format!("create test.resource.{target}")),
        "{} must consume {target} instead of creating it again; operations: {operations:?}\n{apply}",
        operation.name(),
    );
    assert!(
        !apply.contains(&format!("Create mock.test.resource {target}")),
        "apply must not report a create for the taken-over child:\n{apply}",
    );

    let state = scenario.state();
    assert_eq!(
        rows(&state).len(),
        3,
        "producer and two children: {state:#}"
    );
    assert_eq!(identifier(row(&state, &target)), original_identifier);
    assert!(find_row(&state, "old").is_none(), "{state:#}");
    assert_eq!(row(&state, &target)["current"]["attributes"]["name"], "a");
    assert_eq!(row(&state, &sibling)["current"]["attributes"]["name"], "b");

    let objects = scenario.objects();
    assert_eq!(objects.len(), 3, "no duplicate or orphan: {objects:#?}");
    let owned = rows(&state).iter().map(identifier).collect::<BTreeSet<_>>();
    assert_eq!(owned, objects.keys().map(String::as_str).collect());
    assert_eq!(
        objects
            .values()
            .filter(|object| object["name"] == "a")
            .count(),
        1,
        "the taken-over object must be the only a: {objects:#?}",
    );

    assert_line_ends_with(&apply, "Apply complete! 3 changes applied.");
    let applied_line = operation.applied_line(&target);
    assert_line_ends_with(&apply, &applied_line);
    let producer = apply
        .find("✓ Create mock.test.deferred_source producer")
        .expect(&apply);
    if let Operation::Import = operation {
        let importing =
            format!("<- Importing mock.test.resource.{target} (id: {original_identifier})...");
        assert_line_ends_with(&apply, &importing);
        assert!(
            producer < apply.find(&importing).expect(&apply),
            "the import must not start before the producer applies:\n{apply}",
        );
    }
    let takeover = apply.find(&applied_line).expect(&apply);
    let sibling_progress = apply
        .lines()
        .find(|line| line.contains(&format!("✓ Create mock.test.resource {sibling}")))
        .expect(&apply);
    assert!(sibling_progress.contains("3/3"), "{apply}");
    let remaining = apply
        .find(&format!("✓ Create mock.test.resource {sibling}"))
        .expect(&apply);
    assert!(
        producer < takeover && takeover < remaining,
        "producer must apply before the takeover, then the remaining child:\n{apply}",
    );
    let creates = operations
        .iter()
        .filter(|line| line.starts_with("create "))
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(
        creates,
        [
            "create test.deferred_source.producer",
            &format!("create test.resource.{sibling}")
        ],
        "only the producer and the remaining child may be created",
    );

    assert_no_changes(&scenario);
}

fn assert_missing_target(shape: LoopShape, operation: Operation, mode: ApplyMode) {
    let scenario = Scenario::new();
    let original_identifier = scenario.prepare_object(operation);
    let old = match operation {
        Operation::Move => Some(row(&scenario.state(), "old").clone()),
        Operation::Import => None,
    };
    scenario.deferred_loop(shape);
    // The positional case loses index 1; the value-keyed case loses key a
    // even though the producer still returns a non-empty list.
    let (target, strings) = match shape {
        LoopShape::Positional | LoopShape::Module => (shape.child(1), r#"["a"]"#),
        LoopShape::ValueKeyed => (shape.child(0), r#"["b"]"#),
    };
    scenario.state_op(operation, &target, &original_identifier);
    let plan = assert_success("plan missing child takeover", &scenario.plan(mode, strings));
    assert_pending(&plan, shape);
    scenario.clear_operations();

    let apply = scenario.apply(mode, strings);
    let text = output_text(&apply);
    let state = scenario.state();
    let sibling = match shape {
        LoopShape::Positional | LoopShape::Module => shape.child(0),
        LoopShape::ValueKeyed => shape.child(1),
    };
    assert!(
        find_row(&state, &sibling).is_some(),
        "successful sibling must be persisted: {state:#}\n{text}"
    );
    assert!(
        scenario
            .operations()
            .contains(&format!("create test.resource.{sibling}")),
        "successful sibling must be created: {:?}\n{text}",
        scenario.operations()
    );
    assert!(
        find_row(&state, &target).is_none(),
        "{} must not be applied to non-existent child {target}; state: {state:#}\n{text}",
        operation.name(),
    );
    if let Some(old) = old {
        assert_eq!(
            row(&state, "old"),
            &old,
            "failed move must preserve its source row"
        );
    } else {
        assert!(
            rows(&state)
                .iter()
                .all(|row| identifier(row) != original_identifier),
            "failed import must not take ownership of the external identifier: {state:#}",
        );
        assert!(
            !scenario
                .operations()
                .contains(&format!("read test.resource.{target}")),
            "an absent target must not even dispatch the import read",
        );
    }
    assert!(
        !apply.status.success(),
        "{} to missing child {target} must fail:\n{text}",
        operation.name(),
    );
    let error = String::from_utf8_lossy(&apply.stderr);
    assert!(
        error.contains(&target) && error.to_ascii_lowercase().contains(operation.name()),
        "error must name the child and unapplied {}:\n{text}",
        operation.name(),
    );
    assert!(
        !text.contains(&operation.applied_line(&target)),
        "missing child takeover must not be reported as applied:\n{text}",
    );
    let objects = scenario.objects();
    assert_eq!(objects[&original_identifier]["name"], "a");
    let mut owned = rows(&state).iter().map(identifier).collect::<BTreeSet<_>>();
    if let Operation::Import = operation {
        owned.insert(&original_identifier);
    }
    assert_eq!(
        owned,
        objects.keys().map(String::as_str).collect(),
        "partial failure must persist every created object without taking over the absent child",
    );
}

fn assert_removed_collision(apply: bool) {
    let scenario = Scenario::new();
    scenario.deferred_loop(LoopShape::Positional);
    assert_success(
        "initial deferred-loop apply",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let state_before =
        fs::read(scenario.project.join("carina.state.json")).expect("state before collision");
    let objects_before = fs::read(&scenario.mock_state).expect("objects before collision");
    scenario.producer("producer2");
    let pending = assert_success(
        "plan producer replacement",
        &scenario.carina(&["plan", "."]),
    );
    assert_pending(&pending, LoopShape::Positional);
    scenario.write(
        "removed.crn",
        "removed { from = mock.test.resource 'rs[0]' }\n",
    );
    scenario.clear_operations();

    let output = if apply {
        scenario.apply(ApplyMode::Live, GENERATED_STRINGS)
    } else {
        scenario.carina(&["plan", "."])
    };
    let text = output_text(&output);
    assert!(
        !output.status.success(),
        "removed collision with a deferred child must be rejected:\n{text}",
    );
    assert!(
        text.contains(REMOVED_COLLISION),
        "expected existing collision wording:\n{text}"
    );
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).expect("state after collision"),
        state_before,
        "collision must leave state byte-for-byte unchanged",
    );
    assert_eq!(
        fs::read(&scenario.mock_state).expect("objects after collision"),
        objects_before
    );
    if apply {
        assert!(
            scenario.operations().iter().all(|line| {
                !line.starts_with("create ")
                    && !line.starts_with("update ")
                    && !line.starts_with("delete ")
            }),
            "live apply must reject the collision before any provider mutation: {:?}",
            scenario.operations(),
        );
    }
}

fn assert_moved_source_collision(original_shape: LoopShape, target: &str, apply: bool) {
    let scenario = Scenario::new();
    scenario.deferred_loop(original_shape);
    assert_success(
        "initial deferred-loop apply",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let source = original_shape.child(0);
    row(&scenario.state(), &source);
    let state_before =
        fs::read(scenario.project.join("carina.state.json")).expect("state before collision");
    let objects_before = fs::read(&scenario.mock_state).expect("objects before collision");
    scenario.deferred_loop(LoopShape::Positional);
    scenario.producer("producer2");
    let pending = assert_success(
        "plan producer replacement",
        &scenario.carina(&["plan", "."]),
    );
    assert_pending(&pending, LoopShape::Positional);
    scenario.write(
        "moved.crn",
        &format!(
            "moved {{ from = mock.test.resource '{source}' to = mock.test.resource '{target}' }}\n"
        ),
    );
    scenario.clear_operations();

    let output = if apply {
        scenario.apply(ApplyMode::Live, GENERATED_STRINGS)
    } else {
        scenario.carina(&["plan", "."])
    };
    let text = output_text(&output);
    assert!(
        !output.status.success(),
        "moved source collision with a deferred child must be rejected:\n{text}",
    );
    assert!(
        text.contains(&format!(
            "moved/rename pair from mock.test.resource {source} collides with a desired resource: applying this plan would both upsert and clean up the same resource id"
        )),
        "expected existing collision wording:\n{text}",
    );
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).expect("state after collision"),
        state_before,
        "collision must leave state byte-for-byte unchanged",
    );
    assert_eq!(
        fs::read(&scenario.mock_state).expect("objects after collision"),
        objects_before,
    );
    let operations = scenario.operations();
    assert!(
        operations.iter().all(|line| {
            !line.starts_with("create ")
                && !line.starts_with("update ")
                && !line.starts_with("delete ")
        }),
        "collision must be rejected before any provider mutation: {operations:?}",
    );
}

fn assert_deferred_replan(shape: LoopShape) {
    let scenario = Scenario::new();
    scenario.deferred_loop(shape);
    let plan = assert_success("initial deferred plan", &scenario.carina(&["plan", "."]));
    assert_pending(&plan, shape);
    assert_success(
        "apply deferred loop",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let before = scenario.state();
    assert_eq!(rows(&before).len(), 3);
    row(&before, &shape.child(0));
    row(&before, &shape.child(1));
    assert_eq!(scenario.objects().len(), 3);
    scenario.clear_operations();
    assert_no_changes(&scenario);
    assert_eq!(scenario.state(), before);
    assert!(
        scenario
            .operations()
            .iter()
            .all(|line| !line.starts_with("create ")),
        "a no-op re-plan must not re-create synthesized children",
    );
}

#[test]
fn plan_reads_and_deferred_child_takeovers_remain_separate() {
    for operation in [Operation::Move, Operation::Import] {
        let scenario = Scenario::new();
        let identifier = scenario.prepare_object(operation);
        scenario.deferred_loop(LoopShape::Positional);
        scenario.state_op(operation, "rs[0]", &identifier);
        scenario.write(
            "data.crn",
            "let q = read mock.iam.Roles { name_regex = 'a' }\n",
        );
        let mut seed = read_json(&scenario.mock_state);
        seed["data_sources"] = serde_json::json!({"iam.Roles.q": {"names": ["n1"]}});
        fs::write(&scenario.mock_state, serde_json::to_vec(&seed).unwrap()).unwrap();

        let text = assert_success(
            "plan completed read and child takeover",
            &scenario.carina(&["plan", ".", "--out", "p.json", "--image", "plan.svg"]),
        );
        let (actions, reads) = text
            .split_once("Data sources read during plan:")
            .expect(&text);
        assert_pending(actions, LoopShape::Positional);
        let takeover = match operation {
            Operation::Move => "  -> mock.test.resource rs[0] (moved from: old)".to_string(),
            Operation::Import => {
                format!("  <- mock.test.resource rs[0] (import: {identifier})")
            }
        };
        assert!(
            actions.lines().any(|line| line.trim_end() == takeover),
            "{text}"
        );
        assert!(!actions.contains("<= mock.iam.Roles q"), "{text}");
        assert_line_ends_with(reads, "<= mock.iam.Roles q");
        assert!(reads.contains("n1"), "{text}");
        assert!(!text.contains("to read"), "{text}");
        assert!(
            text.contains(&format!("1 to {}", operation.name())),
            "{text}"
        );
        assert_serialized_takeover(
            &read_json(&scenario.project.join("p.json")),
            operation,
            "rs[0]",
        );

        let image = fs::read_to_string(scenario.project.join("plan.svg")).unwrap();
        let takeover_node = image
            .split("<g>")
            .filter_map(|group| group.split_once("</g>").map(|(node, _)| node))
            .find(|node| node.contains(">rs[0]</text>"))
            .expect("image must contain the takeover's own node");
        match operation {
            Operation::Move => {
                assert!(takeover_node.contains(">move</text>"), "{takeover_node}");
                assert!(
                    takeover_node.contains(">from mock.test.resource.old</text>"),
                    "{takeover_node}"
                );
            }
            Operation::Import => {
                assert!(takeover_node.contains(">import</text>"), "{takeover_node}");
            }
        }
        assert!(image.contains("Data sources read during plan:"), "{image}");
        assert!(image.contains("n1"), "{image}");

        let saved = assert_success(
            "apply saved read and child takeover plan",
            &scenario.apply(ApplyMode::SavedPlan, GENERATED_STRINGS),
        );
        let (actions, reads) = saved
            .split_once("Data sources read during plan:")
            .expect(&saved);
        assert!(
            actions.lines().any(|line| line.trim_end() == takeover),
            "{saved}"
        );
        assert_line_ends_with(reads, "<= mock.iam.Roles q");
        assert!(!saved.contains("to read"), "{saved}");
    }
}

#[test]
fn moved_takes_over_positional_deferred_child() {
    assert_takeover(LoopShape::Positional, Operation::Move, ApplyMode::Live);
}

#[test]
fn import_takes_over_positional_deferred_child() {
    assert_takeover(LoopShape::Positional, Operation::Import, ApplyMode::Live);
}

#[test]
fn moved_takes_over_value_keyed_deferred_child() {
    assert_takeover(LoopShape::ValueKeyed, Operation::Move, ApplyMode::Live);
}

#[test]
fn import_takes_over_value_keyed_deferred_child() {
    assert_takeover(LoopShape::ValueKeyed, Operation::Import, ApplyMode::Live);
}

#[test]
fn moved_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Move, ApplyMode::Live);
}

#[test]
fn import_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Import, ApplyMode::Live);
}

#[test]
fn saved_plan_moved_takes_over_deferred_child() {
    assert_takeover(LoopShape::Positional, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_import_takes_over_deferred_child() {
    assert_takeover(
        LoopShape::Positional,
        Operation::Import,
        ApplyMode::SavedPlan,
    );
}

#[test]
fn saved_plan_moved_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_import_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Import, ApplyMode::SavedPlan);
}

#[test]
fn conflicting_move_and_import_keep_move_and_report_unapplied_import() {
    let scenario = Scenario::new();
    let moved_identifier = scenario.prepare_object(Operation::Move);
    let imported_identifier = scenario.prepare_object(Operation::Import);
    scenario.deferred_loop(LoopShape::Positional);
    scenario.state_op(Operation::Move, "rs[0]", &moved_identifier);
    scenario.state_op(Operation::Import, "rs[0]", &imported_identifier);
    let plan = assert_success(
        "plan conflicting child takeovers",
        &scenario.plan(ApplyMode::Live, GENERATED_STRINGS),
    );
    assert_pending(&plan, LoopShape::Positional);
    scenario.clear_operations();

    let apply = scenario.apply(ApplyMode::Live, GENERATED_STRINGS);
    let text = output_text(&apply);
    assert!(!apply.status.success(), "{text}");
    let state = scenario.state();
    assert_eq!(rows(&state).len(), 3, "{state:#}\n{text}");
    assert_eq!(identifier(row(&state, "rs[0]")), moved_identifier);
    assert_eq!(row(&state, "rs[1]")["current"]["attributes"]["name"], "b");
    assert!(find_row(&state, "old").is_none(), "{state:#}");
    let objects = scenario.objects();
    assert_eq!(objects.len(), 4, "{objects:#?}");
    assert_eq!(objects[&imported_identifier]["name"], "a");
    let mut owned = rows(&state).iter().map(identifier).collect::<BTreeSet<_>>();
    owned.insert(&imported_identifier);
    assert_eq!(owned, objects.keys().map(String::as_str).collect());
    let operations = scenario.operations();
    assert!(
        !operations.contains(&"create test.resource.rs[0]".into()),
        "{operations:?}"
    );
    assert!(
        !operations.contains(&"read test.resource.rs[0]".into()),
        "{operations:?}"
    );
    assert_line_ends_with(&text, &Operation::Move.applied_line("rs[0]"));
    assert!(
        text.contains("child mock.test.resource.rs[0] already has a move")
            && text.contains("import was not applied")
            && !text.contains("did not produce child"),
        "the produced child has conflicting takeovers:\n{text}",
    );
}

#[test]
fn failed_takeover_import_reports_interpolated_identifier() {
    let scenario = Scenario::new();
    scenario.deferred_loop(LoopShape::Positional);
    scenario.write(
        "import.crn",
        r#"import {
  to = mock.test.resource 'rs[0]'
  id = "${producer.generated_strings[0]}-id"
}
"#,
    );
    let plan = assert_success(
        "plan interpolated child import",
        &scenario.plan(ApplyMode::Live, GENERATED_STRINGS),
    );
    assert_pending(&plan, LoopShape::Positional);
    scenario.clear_operations();

    let apply = scenario.apply(ApplyMode::Live, GENERATED_STRINGS);
    let text = output_text(&apply);
    assert!(!apply.status.success(), "{text}");
    assert_line_ends_with(&text, "<- Importing mock.test.resource.rs[0] (id: a-id)...");
    assert!(
        scenario
            .operations()
            .contains(&"read test.resource.rs[0]".into())
    );
    assert!(
        !scenario
            .operations()
            .contains(&"create test.resource.rs[0]".into())
    );
    let state = scenario.state();
    row(&state, "producer");
    assert!(find_row(&state, "rs[0]").is_none(), "{state:#}");
    assert_eq!(
        rows(&state).iter().map(identifier).collect::<BTreeSet<_>>(),
        scenario.objects().keys().map(String::as_str).collect(),
        "partial failure must persist every created object",
    );
    let failure = text
        .lines()
        .find(|line| line.trim_start().starts_with("✗ Import "))
        .expect(&text);
    assert!(
        failure
            .trim_start()
            .starts_with("✗ Import mock.test.resource rs[0] (id: a-id) took ")
            && !failure.contains("producer.generated_strings"),
        "the failure must use the ordinary import format with the resolved identifier:\n{text}",
    );
}

#[test]
fn saved_plan_import_takes_over_deferred_replacement_child() {
    let scenario = Scenario::new();
    scenario.deferred_loop(LoopShape::Positional);
    assert_success(
        "initial deferred-loop apply",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let imported_identifier = scenario.prepare_external_object("c");
    scenario.producer("producer2");
    scenario.state_op(Operation::Import, "rs[2]", &imported_identifier);
    let strings = r#"["a","b","c"]"#;
    let plan = assert_success(
        "plan deferred replacement takeover",
        &scenario.plan(ApplyMode::SavedPlan, strings),
    );
    assert_pending(&plan, LoopShape::Positional);
    let serialized = read_json(&scenario.project.join("p.json"));
    assert_serialized_takeover(&serialized, Operation::Import, "rs[2]");
    assert!(
        serialized["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect.get("DeferredReplace").is_some()),
        "the existing loop must be deferred for replacement: {serialized:#}",
    );
    scenario.clear_operations();

    let apply = assert_success(
        "apply deferred replacement takeover",
        &scenario.apply(ApplyMode::SavedPlan, strings),
    );
    let operations = scenario.operations();
    assert!(
        !operations.contains(&"create test.resource.rs[2]".into()),
        "{operations:?}\n{apply}"
    );
    assert_line_ends_with(&apply, &Operation::Import.applied_line("rs[2]"));
    let state = scenario.state();
    assert_eq!(rows(&state).len(), 4, "{state:#}");
    assert_eq!(identifier(row(&state, "rs[2]")), imported_identifier);
    assert_eq!(
        row(&state, "producer")["current"]["attributes"]["name"],
        "producer2"
    );
    for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
        assert_eq!(
            row(&state, &format!("rs[{index}]"))["current"]["attributes"]["name"],
            name
        );
    }
    let objects = scenario.objects();
    assert_eq!(objects.len(), 4, "{objects:#?}");
    assert_eq!(
        rows(&state).iter().map(identifier).collect::<BTreeSet<_>>(),
        objects.keys().map(String::as_str).collect()
    );
    assert_no_changes(&scenario);
}

#[test]
fn missing_positional_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::Positional, Operation::Move, ApplyMode::Live);
}

#[test]
fn missing_positional_child_leaves_import_unapplied() {
    assert_missing_target(LoopShape::Positional, Operation::Import, ApplyMode::Live);
}

#[test]
fn missing_module_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Move, ApplyMode::Live);
}

#[test]
fn missing_module_child_leaves_import_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Import, ApplyMode::Live);
}

#[test]
fn saved_plan_missing_module_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_missing_module_child_leaves_import_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Import, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_missing_value_keyed_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::ValueKeyed, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_missing_value_keyed_child_leaves_import_unapplied() {
    assert_missing_target(
        LoopShape::ValueKeyed,
        Operation::Import,
        ApplyMode::SavedPlan,
    );
}

#[test]
fn removed_deferred_child_collision_is_rejected_by_plan() {
    assert_removed_collision(false);
}

#[test]
fn removed_deferred_child_collision_is_rejected_before_live_apply() {
    assert_removed_collision(true);
}

#[test]
fn moved_deferred_child_source_collision_is_rejected_by_plan() {
    assert_moved_source_collision(LoopShape::Positional, "keep", false);
}

#[test]
fn moved_deferred_child_source_collision_is_rejected_before_live_apply() {
    assert_moved_source_collision(LoopShape::Positional, "keep", true);
}

#[test]
fn moved_value_keyed_to_positional_deferred_child_collision_is_rejected_by_plan() {
    assert_moved_source_collision(LoopShape::ValueKeyed, "rs[0]", false);
}

#[test]
fn positional_deferred_children_are_noop_on_second_plan() {
    assert_deferred_replan(LoopShape::Positional);
}

#[test]
fn value_keyed_deferred_children_are_noop_on_second_plan() {
    assert_deferred_replan(LoopShape::ValueKeyed);
}

#[test]
fn module_deferred_children_are_noop_on_second_plan() {
    assert_deferred_replan(LoopShape::Module);
}
