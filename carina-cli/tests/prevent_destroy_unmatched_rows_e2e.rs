//! Declaration-level protection must also cover unmatched state rows (#4936, #4937).

use std::fs;
use std::path::Path;
use std::process::Command;

use carina_core::resource::PreventDestroy;
use carina_state::{StateFile, load_state};
use serde_json::Value;
use tempfile::TempDir;

const PLAN: &[&str] = &["plan", "."];
const JSON_PLAN: &[&str] = &["plan", ".", "--json"];
const APPLY: &[&str] = &["apply", ".", "--auto-approve"];
const SAVED_PLAN: &[&str] = &["plan", ".", "--out", "p.json"];
const DESTROY: &[&str] = &["destroy", ".", "--auto-approve"];
const CACHED_DESTROY: &[&str] = &["destroy", ".", "--auto-approve", "--refresh=false"];
const DESTROY_COMMANDS: &[&[&str]] = &[DESTROY, CACHED_DESTROY];
const SOURCE: &str = "let g = mock.test.deferred_source { name = 'g' }\n";
const MODULE_ARGUMENTS: &str = "arguments { marker: String = 'unused' }\n";

#[derive(Clone, Copy)]
enum Declaration {
    Resource { bound: bool },
    KnownFor { bound: bool },
    UnknownFor { bound: bool },
}

impl Declaration {
    fn source(self, directives: &str) -> String {
        let (bound, iterable, producer) = match self {
            Self::Resource { bound } => {
                let binding = if bound { "let a = " } else { "" };
                return format!("{binding}mock.test.resource {{ name = 'a'{directives} }}\n");
            }
            Self::KnownFor { bound } => (bound, "['r']", ""),
            Self::UnknownFor { bound } => (bound, "g.generated_strings", SOURCE),
        };
        let binding = if bound { "let cs = " } else { "" };
        format!(
            "{producer}{binding}for (_, x) in {iterable} {{\n  mock.test.resource {{ name = x{directives} }}\n}}\n"
        )
    }

    fn row_count(self) -> usize {
        if matches!(self, Self::UnknownFor { .. }) {
            2
        } else {
            1
        }
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Root,
    NamedModule,
    AnonymousModule,
}

#[derive(Clone, Copy)]
struct Case {
    label: &'static str,
    declaration: Declaration,
    scope: Scope,
}

impl Case {
    fn configuration(
        self,
        other_instance: bool,
        prevent_destroy: Option<bool>,
    ) -> (String, Option<String>) {
        let mut settings = Vec::new();
        if other_instance {
            settings.push("provider = east".to_owned());
        }
        if let Some(value) = prevent_destroy {
            settings.push(format!("prevent_destroy = {value}"));
        }
        let directives = if settings.is_empty() {
            String::new()
        } else {
            format!(" directives {{ {} }}", settings.join(" "))
        };
        let body = self.declaration.source(&directives);
        match self.scope {
            Scope::Root => (body, None),
            Scope::NamedModule | Scope::AnonymousModule => {
                let binding = if matches!(self.scope, Scope::NamedModule) {
                    "let m = "
                } else {
                    ""
                };
                (
                    format!("let sub = use {{ source = './sub' }}\n{binding}sub {{ p = 'z' }}\n"),
                    Some(format!("arguments {{ p: String }}\n{body}")),
                )
            }
        }
    }

    fn seed(self, variant: &str) -> Fixture {
        let (main, module) = self.configuration(false, None);
        let fixture = Fixture::new(
            format!("{}, {variant}", self.label),
            &main,
            module.as_deref(),
            self.declaration.row_count(),
        );
        let state = fixture.state();
        assert_eq!(
            state
                .resources()
                .iter()
                .filter(|row| row.resource_type() == "test.resource")
                .count(),
            1,
            "{}: exactly one row must be protected by the v2 declaration",
            fixture.label
        );
        fixture
    }

    fn configure(self, fixture: &Fixture, other_instance: bool, prevent_destroy: Option<bool>) {
        let (main, module) = self.configuration(other_instance, prevent_destroy);
        fixture.write("main.crn", main);
        if let Some(module) = module {
            fixture.write("sub/main.crn", module);
        }
    }
}

// Group 1: only the test.resource declaration switches to east; g stays put.
const INSTANCE_CASES: &[Case] = &[
    Case {
        label: "#4936 root let a",
        declaration: Declaration::Resource { bound: true },
        scope: Scope::Root,
    },
    Case {
        label: "#4936 root resource without let",
        declaration: Declaration::Resource { bound: false },
        scope: Scope::Root,
    },
    Case {
        label: "#4936 root let cs known for",
        declaration: Declaration::KnownFor { bound: true },
        scope: Scope::Root,
    },
    Case {
        label: "#4936 root known for without let",
        declaration: Declaration::KnownFor { bound: false },
        scope: Scope::Root,
    },
    Case {
        label: "#4936 root let cs unknown for",
        declaration: Declaration::UnknownFor { bound: true },
        scope: Scope::Root,
    },
    Case {
        label: "#4936 let m module with let a",
        declaration: Declaration::Resource { bound: true },
        scope: Scope::NamedModule,
    },
    Case {
        label: "#4936 let m module with let cs unknown for",
        declaration: Declaration::UnknownFor { bound: true },
        scope: Scope::NamedModule,
    },
    Case {
        label: "#4936 module call without let with let a",
        declaration: Declaration::Resource { bound: true },
        scope: Scope::AnonymousModule,
    },
];

// Group 2: the provider instance is unchanged; only protection is added.
const UNKNOWN_CASES: &[Case] = &[
    Case {
        label: "#4937 root let cs unknown for",
        declaration: Declaration::UnknownFor { bound: true },
        scope: Scope::Root,
    },
    Case {
        label: "#4937 root unknown for without let",
        declaration: Declaration::UnknownFor { bound: false },
        scope: Scope::Root,
    },
    Case {
        label: "#4937 let m module with let cs unknown for",
        declaration: Declaration::UnknownFor { bound: true },
        scope: Scope::NamedModule,
    },
    Case {
        label: "#4937 let m module with unknown for without let",
        declaration: Declaration::UnknownFor { bound: false },
        scope: Scope::NamedModule,
    },
    Case {
        label: "#4937 module call without let with unknown for without let",
        declaration: Declaration::UnknownFor { bound: false },
        scope: Scope::AnonymousModule,
    },
];

struct Fixture {
    project: TempDir,
    label: String,
}

impl Fixture {
    fn new(label: String, main: &str, module: Option<&str>, expected_rows: usize) -> Self {
        let mut files = vec![("main.crn", main)];
        if let Some(module) = module {
            files.push(("sub/main.crn", module));
        }
        Self::with_files(label, &files, expected_rows)
    }

    fn with_files(label: String, files: &[(&str, &str)], expected_rows: usize) -> Self {
        let fixture = Self {
            project: tempfile::tempdir().expect(&label),
            label,
        };
        fixture.write(
            "providers.crn",
            "provider mock {}\nlet east = provider mock {}\n",
        );
        fixture.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        // A sibling export also has to survive any refused operation.
        fixture.write("exports.crn", "exports { ready = true }\n");
        // Init resolves imports, so every module file must exist before it runs.
        for (path, source) in files {
            fixture.write(path, source);
        }
        fixture.assert_success(&["init", "."]);
        fixture.assert_success(APPLY);
        fixture.assert_managed_rows(expected_rows);
        for row in fixture.state().resources() {
            assert_eq!(
                row.provider_instance(),
                None,
                "{}: v1 must use the default provider instance: {}",
                fixture.label,
                row.id()
            );
            assert!(
                !row.directives().explicitly_prevents_destroy(),
                "{}: v1 must not record protection: {}",
                fixture.label,
                row.id()
            );
        }
        fixture.clear_operations();
        fixture
    }

    fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        let path = self.project.path().join(file);
        fs::create_dir_all(path.parent().expect(&self.label))
            .unwrap_or_else(|error| panic!("{}: create parent of {file}: {error}", self.label));
        fs::write(path, contents)
            .unwrap_or_else(|error| panic!("{}: write {file}: {error}", self.label));
    }

    fn read(&self, file: &str) -> Vec<u8> {
        fs::read(self.project.path().join(file))
            .unwrap_or_else(|error| panic!("{}: read {file}: {error}", self.label))
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
        self.run_from(self.project.path(), args)
    }

    fn run_from(&self, directory: &Path, args: &[&str]) -> (Option<i32>, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(directory)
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
            .env("CARINA_MOCK_GENERATED_STRINGS", r#"["r"]"#)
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

    fn assert_success(&self, args: &[&str]) {
        let (code, text) = self.run(args);
        assert_eq!(code, Some(0), "{}: {args:?}\n{text}", self.label);
    }

    fn state(&self) -> StateFile {
        load_state(&String::from_utf8(self.read("carina.state.json")).expect(&self.label))
            .expect(&self.label)
    }

    fn mock_objects(&self) -> Value {
        let mock: Value = serde_json::from_slice(&self.read("mock-state.json")).expect(&self.label);
        assert!(
            mock["states"].is_object(),
            "{}: missing mock objects: {mock}",
            self.label
        );
        mock["states"].clone()
    }

    fn assert_managed_rows(&self, expected: usize) {
        let state = self.state();
        assert_eq!(
            state.resources().len(),
            expected,
            "{}: managed row count",
            self.label
        );
        assert_eq!(state.exports.len(), 1, "{}: managed exports", self.label);
        let objects = self.mock_objects();
        let objects = objects.as_object().expect(&self.label);
        assert_eq!(objects.len(), expected, "{}: mock object count", self.label);
        let mut identifiers = Vec::new();
        for row in state.resources() {
            let identifier = row.identifier().expect(&self.label).as_str();
            assert!(
                objects.contains_key(identifier),
                "{}: missing mock object {identifier} for {}",
                self.label,
                row.id()
            );
            identifiers.push(identifier);
        }
        identifiers.sort_unstable();
        identifiers.dedup();
        assert_eq!(
            identifiers.len(),
            expected,
            "{}: each state row must own a distinct mock object",
            self.label
        );
    }

    fn clear_operations(&self) {
        self.write("operations.log", "");
    }

    fn deletes(&self) -> Vec<String> {
        String::from_utf8(self.read("operations.log"))
            .expect(&self.label)
            .lines()
            .filter(|line| line.starts_with("delete "))
            .map(str::to_owned)
            .collect()
    }

    fn assert_stopped(&self, args: &[&str]) {
        self.assert_stopped_for_type(args, "test.resource");
    }

    fn assert_stopped_for_type(&self, args: &[&str], resource_type: &str) -> String {
        let state = self.state();
        let row = state
            .resources()
            .iter()
            .find(|row| row.resource_type() == resource_type)
            .expect(&self.label);
        self.assert_stopped_for_address(args, row.id().to_string())
    }

    fn assert_stopped_for_address(&self, args: &[&str], address: String) -> String {
        let before = self.read("carina.state.json");
        let mock_before = self.mock_objects();
        let saving_plan = args.contains(&"--out");
        if saving_plan {
            assert!(
                !self.project.path().join("p.json").exists(),
                "{}: {args:?}: saved-plan path must start absent",
                self.label
            );
        }
        self.clear_operations();
        let (code, text) = self.run(args);
        let context = format!("{}: {args:?}\n{text}", self.label);
        assert_eq!(code, Some(1), "{context}: must refuse to delete {address}");
        let deletes = self.deletes();
        assert!(
            deletes.is_empty(),
            "{context}: provider deletes: {deletes:?}"
        );
        assert_eq!(
            self.read("carina.state.json"),
            before,
            "{context}: state rows, exports, or metadata changed"
        );
        assert_eq!(
            self.mock_objects(),
            mock_before,
            "{context}: mock objects changed (including the unprotected producer g)"
        );
        assert!(
            text.contains(&address),
            "{context}: diagnostic must name the existing row {address}"
        );
        assert!(
            text.contains("prevent_destroy"),
            "{context}: diagnostic must explain prevent_destroy"
        );
        if saving_plan {
            assert!(
                !self.project.path().join("p.json").exists(),
                "{context}: a refused plan must not write p.json"
            );
        }
        text
    }

    fn assert_deleted(&self, args: &[&str]) {
        let before = self.state();
        self.clear_operations();
        let (code, text) = self.run(args);
        let context = format!("{}: {args:?}\n{text}", self.label);
        assert_eq!(code, Some(0), "{context}");
        let state = self.state();
        assert!(state.resources().is_empty(), "{context}: state rows remain");
        assert!(state.exports.is_empty(), "{context}: exports remain");
        let objects = self.mock_objects();
        assert!(
            objects.as_object().expect(&context).is_empty(),
            "{context}: mock objects remain: {objects}"
        );
        let mut deletes = self.deletes();
        let mut expected: Vec<_> = before
            .resources()
            .iter()
            .map(|row| format!("delete {}.{}", row.resource_type(), row.identity()))
            .collect();
        deletes.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            deletes, expected,
            "{context}: each persisted row, including g, must be deleted exactly once"
        );
    }
}

fn nested_loop_fixture(call: &str) -> Fixture {
    Fixture::with_files(
        format!("nested let-less loop, {call}"),
        &[
            (
                "main.crn",
                &format!("let outer = use {{ source = './outer' }}\n{call}\n"),
            ),
            (
                "outer/main.crn",
                "let inner = use { source = '../inner' }\nlet i = inner {}\n",
            ),
            // Modules need a signature even when their calls have no arguments.
            ("outer/arguments.crn", MODULE_ARGUMENTS),
            ("inner/arguments.crn", MODULE_ARGUMENTS),
            ("inner/main.crn", &per_element_source(false, "g", None)),
        ],
        2,
    )
}

#[test]
fn nested_unknown_loops_protect_anonymous_rows_before_and_after_adding_let() {
    for call in [
        "let o = outer {}",
        "outer {}",
        "let m = for (_, x) in ['a'] { outer {} }",
        "let m = for k, x in ({ 'a.b' = 'a' }) { outer {} }",
    ] {
        for bound in [false, true] {
            for args in [DESTROY, CACHED_DESTROY, PLAN, APPLY] {
                let fixture = nested_loop_fixture(call);
                let state = fixture.state();
                let child = state
                    .resources()
                    .iter()
                    .find(|row| row.resource_type() == "test.resource")
                    .expect(&fixture.label);
                assert!(child.binding.is_none(), "{}", fixture.label);
                assert!(
                    child.identity().as_str().starts_with("o.")
                        || child.identity().as_str().starts_with("m[0].")
                        || child.identity().as_str().starts_with("m['a.b'].")
                        || child.identity().as_str().starts_with("m[\"a.b\"].")
                        || child.identity().as_str().starts_with("outer_"),
                    "{}: {}",
                    fixture.label,
                    child.id()
                );
                // Replacing g keeps the list unknown even during plan/apply.
                let producer = if args == PLAN || args == APPLY {
                    "g2"
                } else {
                    "g"
                };
                fixture.write(
                    "inner/main.crn",
                    per_element_source(bound, producer, Some("true")),
                );
                let text = fixture.assert_stopped_for_type(args, "test.resource");
                assert!(
                    text.contains("cannot tell whether the for created this resource"),
                    "{text}"
                );
                assert!(text.contains("may protect it"), "{text}");
                assert!(!text.contains("moves it to the new name"), "{text}");
            }
        }
    }
}

#[test]
fn a_protected_sibling_top_level_module_does_not_adopt_nested_anonymous_rows() {
    for destroy in DESTROY_COMMANDS {
        let fixture = nested_loop_fixture("let o = outer {}");
        fixture.write("inner/main.crn", SOURCE);
        fixture.write("p/arguments.crn", MODULE_ARGUMENTS);
        fixture.write("p/main.crn", per_element_source(false, "p-g", Some("true")));
        fixture.write("main.crn", "let outer = use { source = './outer' }\nlet other = use { source = './p' }\nlet o = outer {}\nlet p = other {}\n");
        fixture.assert_deleted(destroy);
    }
}

#[test]
fn a_removed_nested_sibling_anonymous_row_is_protected_until_apply() {
    const OUTER: &str = "let inner = use { source = '../inner' }\nlet i = inner {}\n";
    for destroy in DESTROY_COMMANDS {
        let fixture = nested_loop_fixture("let o = outer {}");
        let initial = fixture.state();
        let child_address = initial
            .resources()
            .iter()
            .find(|row| row.resource_type() == "test.resource")
            .expect(&fixture.label)
            .id()
            .to_string();
        fixture.write("sibling/arguments.crn", MODULE_ARGUMENTS);
        fixture.write(
            "sibling/main.crn",
            "mock.test.resource { name = 'sibling' }\n",
        );
        fixture.write(
            "outer/main.crn",
            format!("{OUTER}let sibling = use {{ source = '../sibling' }}\nlet j = sibling {{}}\n"),
        );
        fixture.assert_success(APPLY);
        fixture.assert_managed_rows(3);
        let before = fixture.state();
        let sibling = before
            .resources()
            .iter()
            .find(|row| !initial.resources().iter().any(|old| old.id() == row.id()))
            .expect(&fixture.label);
        assert_eq!(
            sibling.resource_type(),
            "test.resource",
            "{}",
            fixture.label
        );
        assert!(sibling.binding.is_none(), "{}", fixture.label);
        assert!(
            sibling.identity().as_str().starts_with("o."),
            "{}",
            fixture.label
        );
        assert_eq!(
            sibling.directives().prevent_destroy_setting(),
            PreventDestroy::Unspecified,
            "{}: j must not record protection",
            fixture.label,
        );
        let sibling_id = sibling.id();
        let mut expected_objects = fixture.mock_objects();
        expected_objects
            .as_object_mut()
            .expect(&fixture.label)
            .remove(sibling.identifier().expect(&fixture.label).as_str())
            .expect(&fixture.label);
        fixture.write(
            "inner/main.crn",
            per_element_source(false, "g", Some("true")),
        );

        let declared = fixture.assert_stopped_for_address(destroy, child_address.clone());
        let (_, protected) = declared
            .split_once("Error: the following resources are protected from destruction:")
            .expect(&declared);
        assert!(protected.contains(&child_address), "{declared}");
        assert!(
            !protected.contains(&sibling_id.to_string()),
            "j is still declared and must not be listed as protected: {declared}",
        );
        assert!(
            declared.contains("Plan: 2 to destroy, 1 protected."),
            "{declared}"
        );

        // Anonymous rows retain only o's scope, so the leftover could belong to i's for.
        fixture.write("outer/main.crn", OUTER);
        let removed = fixture.assert_stopped_for_address(destroy, sibling_id.to_string());
        assert!(
            removed.contains(&format!(
                "Cannot delete {sibling_id} (provider instance `default`)"
            )),
            "{removed}",
        );
        assert!(
            removed.contains("cannot tell whether the for created this resource"),
            "{removed}"
        );
        assert!(removed.contains("may protect it"), "{removed}");
        assert!(
            removed.contains("one that nothing declares any more is deleted by that apply"),
            "{removed}"
        );
        assert!(
            removed.contains("Plan: 1 to destroy, 2 protected."),
            "{removed}"
        );

        fixture.clear_operations();
        fixture.assert_success(APPLY);
        assert_eq!(
            fixture.deletes(),
            [format!("delete test.resource.{}", sibling.identity())],
            "{}: apply must delete only j's leftover row",
            fixture.label,
        );
        assert_eq!(
            fixture.mock_objects(),
            expected_objects,
            "{}",
            fixture.label
        );
        fixture.assert_managed_rows(2);
        let after = fixture.state();
        for old in initial.resources() {
            let kept = after
                .resources()
                .iter()
                .find(|row| row.id() == old.id())
                .expect(&fixture.label);
            assert_eq!(kept.identifier(), old.identifier(), "{}", fixture.label);
            if kept.resource_type() == "test.resource" {
                assert!(kept.binding.is_none(), "{}", fixture.label);
                assert!(
                    kept.directives().explicitly_prevents_destroy(),
                    "{}",
                    fixture.label
                );
            }
        }
    }
}

#[test]
fn undeclared_move_destinations_do_not_exempt_unknown_loop_children_from_destroy_protection() {
    for (bound, destination) in [(true, "cz[0]"), (false, "nothing")] {
        for destroy in DESTROY_COMMANDS {
            let before = UNKNOWN_CASES[1];
            let fixture = before.seed(&format!(
                "undeclared destination {destination}, {destroy:?}"
            ));
            let state = fixture.state();
            let child = state
                .resources()
                .iter()
                .find(|row| row.resource_type() == "test.resource")
                .expect(&fixture.label);
            assert!(child.binding.is_none(), "{}", fixture.label);
            let after = Case {
                declaration: Declaration::UnknownFor { bound },
                ..before
            };
            after.configure(&fixture, false, Some(true));
            fixture.write(
                "moved.crn",
                format!(
                    "moved {{ from = mock.test.resource '{}' to = mock.test.resource '{destination}' }}\n",
                    child.identity(),
                ),
            );

            let state_before = fixture.read("carina.state.json");
            let objects_before = fixture.mock_objects();
            let (code, plan) = fixture.run(PLAN);
            assert_eq!(code, Some(1), "{plan}");
            assert!(plan.contains("Undeclared `moved.to` destination"), "{plan}");
            assert!(plan.contains(destination), "{plan}");
            assert!(fixture.deletes().is_empty(), "{plan}");
            assert_eq!(fixture.read("carina.state.json"), state_before, "{plan}");
            assert_eq!(fixture.mock_objects(), objects_before, "{plan}");

            let text = fixture.assert_stopped_for_address(destroy, child.id().to_string());
            assert!(
                text.contains("cannot tell whether the for created this resource"),
                "{text}",
            );
            assert!(text.contains("may protect it"), "{text}");
            assert!(text.contains("Plan: 1 to destroy, 1 protected."), "{text}");
            fixture.assert_managed_rows(2);
        }
    }
}

#[test]
fn binding_the_other_unprotected_unknown_loop_removes_only_its_child_from_destroy_protection() {
    const PROTECTED: &str =
        "for (_, x) in g.generated_strings { mock.test.resource { name = 'protected' } }\n";
    const OTHER: &str =
        "for (_, x) in g.generated_strings { mock.test.resource { name = 'other' } }\n";
    for protected_bound in [false, true] {
        for destroy in DESTROY_COMMANDS {
            let fixture = Fixture::new(
                format!("two unknown loops, protected bound={protected_bound}, {destroy:?}"),
                &format!("{SOURCE}{PROTECTED}{OTHER}"),
                None,
                3,
            );
            let original = fixture.state();
            let objects = fixture.mock_objects();
            let binding = if protected_bound { "let cs = " } else { "" };
            let protected = PROTECTED.replace(
                "name = 'protected'",
                "name = 'protected' directives { prevent_destroy = true }",
            );
            fixture.write("main.crn", format!("{SOURCE}{binding}{protected}{OTHER}"));
            let text = fixture.assert_stopped_for_type(destroy, "test.resource");
            let (_, blocked) = text
                .split_once("Error: the following resources are protected from destruction:")
                .expect(&text);
            for child in original
                .resources()
                .iter()
                .filter(|row| row.resource_type() == "test.resource")
            {
                assert!(blocked.contains(&child.id().to_string()), "{text}");
            }
            assert!(text.contains("Plan: 1 to destroy, 2 protected."), "{text}");
            assert!(text.contains("if the for at "), "{text}");
            assert!(
                text.contains("main.crn:3 created it instead, put `let` on that for and apply"),
                "{text}",
            );

            fixture.write(
                "main.crn",
                format!("{SOURCE}{binding}{protected}let zs = {OTHER}"),
            );
            fixture.clear_operations();
            fixture.assert_success(APPLY);
            assert!(fixture.deletes().is_empty(), "{}", fixture.label);
            assert_eq!(fixture.mock_objects(), objects, "{}", fixture.label);
            fixture.assert_managed_rows(3);
            let state = fixture.state();
            for row in state.resources() {
                assert!(
                    original
                        .resources()
                        .iter()
                        .any(|old| old.identifier() == row.identifier()),
                    "{}: apply must preserve every provider object: {}",
                    fixture.label,
                    row.id(),
                );
            }
            let protected_child = state
                .resources()
                .iter()
                .find(|row| row.directives().explicitly_prevents_destroy())
                .expect(&fixture.label);
            let other_child = state
                .resources()
                .iter()
                .find(|row| {
                    row.binding
                        .as_ref()
                        .is_some_and(|binding| binding.as_str() == "zs[0]")
                })
                .expect(&fixture.label);
            assert!(
                !other_child.directives().explicitly_prevents_destroy(),
                "{}",
                fixture.label
            );
            let text =
                fixture.assert_stopped_for_address(destroy, protected_child.id().to_string());
            let (_, blocked) = text
                .split_once("Error: the following resources are protected from destruction:")
                .expect(&text);
            assert!(
                blocked.contains(&protected_child.id().to_string()),
                "{text}"
            );
            assert!(!blocked.contains(&other_child.id().to_string()), "{text}");
            assert!(text.contains("Plan: 2 to destroy, 1 protected."), "{text}");
        }
    }
}

#[test]
fn protected_deferred_move_destinations_stop_destroy_and_allow_noncolliding_moves() {
    for chain in [false, true] {
        for setting in ["true", TRUE_ELEMENT_SETTING, FALSE_ELEMENT_SETTING] {
            let fixture = Fixture::new(
                format!("protected deferred move destination, chain={chain}, setting={setting}"),
                if chain {
                    "let old = mock.test.resource { name = 'a' }\nlet middle = mock.test.resource { name = 'r' }\n"
                } else {
                    "let old = mock.test.resource { name = 'r' }\n"
                },
                None,
                if chain { 2 } else { 1 },
            );
            let before = fixture.state();
            let target_source = if chain { "middle" } else { "old" };
            let original = before
                .resources()
                .iter()
                .find(|row| row.identity().as_str() == target_source)
                .expect(&fixture.label)
                .identifier()
                .expect(&fixture.label)
                .as_str()
                .to_owned();
            let middle = if chain {
                "let middle = mock.test.resource { name = 'a' }\nmoved { from = mock.test.resource 'old' to = mock.test.resource 'middle' }\n"
            } else {
                ""
            };
            fixture.write("main.crn", format!("{middle}{}moved {{ from = mock.test.resource '{target_source}' to = mock.test.resource 'cs[0]' }}\n", per_element_source(true, "g", Some(setting))));
            for destroy in DESTROY_COMMANDS {
                let text = fixture.assert_stopped_for_type(destroy, "test.resource");
                assert!(text.contains("`moved` block"), "{text}");
                assert!(text.contains("mock.test.resource.cs[0]"), "{text}");
                if setting != "true" {
                    assert_unknown_element_message(&text, true);
                }
            }
            let (code, plan) = fixture.run(PLAN);
            if chain {
                assert_eq!(code, Some(1), "{plan}");
                assert!(plan.contains("collides with a desired resource"), "{plan}");
                continue;
            }
            assert_eq!(code, Some(0), "{plan}");
            assert!(plan.contains("1 to move"), "{plan}");
            assert!(plan.contains("0 to destroy"), "{plan}");
            // g is new: the move destination must remain deferred at plan.
            assert!(plan.contains("(N records after g applies)"), "{plan}");
            fixture.assert_success(SAVED_PLAN);
            fixture.clear_operations();
            fixture.assert_success(APPLY);
            assert!(
                fixture.deletes().is_empty(),
                "{}: {:?}",
                fixture.label,
                fixture.deletes()
            );
            fixture.assert_managed_rows(2);
            let state = fixture.state();
            let child = state
                .resources()
                .iter()
                .find(|row| row.identity().as_str() == "cs[0]")
                .expect(&fixture.label);
            assert_eq!(
                child.identifier().expect(&fixture.label).as_str(),
                original,
                "{}",
                fixture.label
            );
            assert_eq!(
                child.directives().prevent_destroy_setting(),
                PreventDestroy::Explicit(setting != FALSE_ELEMENT_SETTING),
                "{}",
                fixture.label
            );
            for row in before.resources() {
                assert!(
                    fixture
                        .mock_objects()
                        .get(row.identifier().expect(&fixture.label).as_str())
                        .is_some(),
                    "{}: preserve {}",
                    fixture.label,
                    row.id()
                );
            }
        }
    }
}

#[test]
fn a_protected_other_instance_at_a_move_address_explains_the_declaration() {
    let fixture = Fixture::new(
        "protected declaration reuses the move source address on east".to_owned(),
        "let old = mock.test.resource { name = 'a' }\n",
        None,
        1,
    );
    fixture.write("main.crn", "let new = mock.test.resource { name = 'a' }\nlet old = mock.test.resource { name = 'b' directives { provider = east prevent_destroy = true } }\nmoved { from = mock.test.resource 'old' to = mock.test.resource 'new' }\n");
    let (code, plan) = fixture.run(PLAN);
    assert_eq!(code, Some(1), "{plan}");
    assert!(
        plan.contains(
            "moved/rename pair from mock.test.resource old collides with a desired resource"
        ),
        "{plan}"
    );
    assert!(
        plan.contains("First apply the moved block without a definition of that resource"),
        "{plan}"
    );
    for destroy in DESTROY_COMMANDS {
        let text = fixture.assert_stopped_for_type(destroy, "test.resource");
        assert!(text.contains("the address is also declared by mock.test.resource.old (provider instance `east`), which has prevent_destroy"), "{text}");
        assert!(
            text.contains("To delete it on purpose: remove prevent_destroy on that declaration."),
            "{text}"
        );
        assert!(
            !text.contains("continuing would delete") && !text.contains("creates a new one"),
            "{text}"
        );
    }
}

fn assert_refused(cases: &[Case], other_instance: bool, args: &[&str]) {
    for case in cases {
        // Never reuse a fixture across commands: today's apply/destroy deletes it.
        let fixture = case.seed(&format!("{args:?}"));
        case.configure(&fixture, other_instance, Some(true));
        fixture.assert_stopped(args);
    }
}

fn assert_unprotected_destroy(cases: &[Case], other_instance: bool, protection: Option<bool>) {
    for case in cases {
        for args in DESTROY_COMMANDS {
            let fixture = case.seed(&format!("prevent_destroy {protection:?}, {args:?}"));
            case.configure(&fixture, other_instance, protection);
            fixture.assert_deleted(args);
        }
    }
}

fn assert_forced_destroy(cases: &[Case], other_instance: bool) {
    for case in cases {
        for args in DESTROY_COMMANDS {
            let mut args = args.to_vec();
            args.push("--force");
            let fixture = case.seed(&format!("{args:?}"));
            case.configure(&fixture, other_instance, Some(true));
            fixture.assert_deleted(&args);
        }
    }
}

// Groups 1 and 2 are regressions: these must fail on the current implementation.
// Separate commands let nextest exercise every refusal path in parallel.
#[test]
fn other_provider_instance_plan_preserves_protected_rows() {
    assert_refused(INSTANCE_CASES, true, PLAN);
}

#[test]
fn other_provider_instance_apply_preserves_protected_rows() {
    assert_refused(INSTANCE_CASES, true, APPLY);
}

#[test]
fn other_provider_instance_saved_plan_preserves_protected_rows() {
    assert_refused(INSTANCE_CASES, true, SAVED_PLAN);
}

#[test]
fn other_provider_instance_destroy_preserves_protected_rows() {
    assert_refused(INSTANCE_CASES, true, DESTROY);
}

#[test]
fn other_provider_instance_cached_destroy_preserves_protected_rows() {
    assert_refused(INSTANCE_CASES, true, CACHED_DESTROY);
}

#[test]
fn unknown_for_destroy_preserves_protected_children_and_producer() {
    assert_refused(UNKNOWN_CASES, false, DESTROY);
}

#[test]
fn unknown_for_cached_destroy_preserves_protected_children_and_producer() {
    assert_refused(UNKNOWN_CASES, false, CACHED_DESTROY);
}

// Group 3 already passes: protection must have explicit, bounded scope.
#[test]
fn other_provider_instance_without_protection_allows_destroy() {
    assert_unprotected_destroy(INSTANCE_CASES, true, None);
}

#[test]
fn other_provider_instance_with_false_protection_allows_destroy() {
    assert_unprotected_destroy(INSTANCE_CASES, true, Some(false));
}

#[test]
fn unknown_for_without_protection_allows_destroy() {
    assert_unprotected_destroy(UNKNOWN_CASES, false, None);
}

#[test]
fn unknown_for_with_false_protection_allows_destroy() {
    assert_unprotected_destroy(UNKNOWN_CASES, false, Some(false));
}

#[test]
fn force_overrides_other_provider_instance_protection() {
    assert_forced_destroy(&INSTANCE_CASES[..1], true);
}

#[test]
fn force_overrides_unknown_for_protection() {
    assert_forced_destroy(UNKNOWN_CASES, false);
}

#[test]
fn removed_other_provider_instance_protected_row_is_only_forgotten() {
    for args in DESTROY_COMMANDS {
        let case = INSTANCE_CASES[0];
        let fixture = case.seed(&format!("removed block, {args:?}"));
        case.configure(&fixture, true, Some(true));
        fixture.write("removed.crn", "removed { from = mock.test.resource 'a' }\n");
        let objects = fixture.mock_objects();
        fixture.clear_operations();
        let (code, text) = fixture.run(args);
        let context = format!("{}: {args:?}\n{text}", fixture.label);
        assert_eq!(code, Some(0), "{context}");
        assert!(
            fixture.state().resources().is_empty(),
            "{context}: removed row must be forgotten"
        );
        assert!(
            fixture.deletes().is_empty(),
            "{context}: removed must not call provider delete"
        );
        assert_eq!(
            fixture.mock_objects(),
            objects,
            "{context}: removed must leave the mock object intact"
        );
    }
}

#[test]
fn protected_unknown_for_without_let_does_not_protect_another_resource_type() {
    for args in DESTROY_COMMANDS {
        // There are no test.resource rows; only the differently typed g exists.
        let fixture = Fixture::new(
            format!("#4937 unknown for without let, other resource type, {args:?}"),
            SOURCE,
            None,
            1,
        );
        UNKNOWN_CASES[1].configure(&fixture, false, Some(true));
        fixture.assert_deleted(args);
    }
}

#[test]
fn protected_unknown_for_without_let_does_not_protect_another_module_scope() {
    for args in DESTROY_COMMANDS {
        let (main, module) = UNKNOWN_CASES[3].configuration(false, None);
        let main = format!("let g = mock.test.deferred_source {{ name = 'root-g' }}\n{main}");
        let fixture = Fixture::new(
            format!("#4937 protected root for versus m rows, {args:?}"),
            &main,
            module.as_deref(),
            3,
        );
        let state = fixture.state();
        let child = state
            .resources()
            .iter()
            .find(|row| row.resource_type() == "test.resource")
            .expect(&fixture.label);
        assert!(
            child.identity().as_str().starts_with("m."),
            "{}: the existing child must belong to m: {}",
            fixture.label,
            child.id()
        );
        // Adding a root template must not adopt m's unprotected child.
        fixture.write(
            "main.crn",
            format!(
                "{main}for (_, x) in g.generated_strings {{\n  mock.test.resource {{ name = x directives {{ prevent_destroy = true }} }}\n}}\n"
            ),
        );
        fixture.assert_deleted(args);
    }
}

// Group 4 is a regression too: the initial refusal currently does not happen.
#[test]
fn other_provider_instance_can_be_applied_unprotected_then_protected_in_state() {
    for case in INSTANCE_CASES {
        for destroy in DESTROY_COMMANDS {
            let fixture = case.seed(&format!("remove protection, apply, restore, {destroy:?}"));
            case.configure(&fixture, true, Some(true));
            fixture.assert_stopped(PLAN);

            case.configure(&fixture, true, None);
            fixture.assert_success(APPLY);
            fixture.assert_managed_rows(case.declaration.row_count());
            for row in fixture
                .state()
                .resources()
                .iter()
                .filter(|row| row.resource_type() == "test.resource")
            {
                assert_eq!(
                    row.provider_instance(),
                    Some("east"),
                    "{}: unprotected apply must migrate {} to east",
                    fixture.label,
                    row.id()
                );
                assert!(
                    !row.directives().explicitly_prevents_destroy(),
                    "{}: unprotected apply must not record protection for {}",
                    fixture.label,
                    row.id()
                );
            }

            case.configure(&fixture, true, Some(true));
            fixture.assert_success(APPLY);
            fixture.assert_managed_rows(case.declaration.row_count());
            for row in fixture
                .state()
                .resources()
                .iter()
                .filter(|row| row.resource_type() == "test.resource")
            {
                assert_eq!(
                    row.provider_instance(),
                    Some("east"),
                    "{}: protected apply must keep {} on east",
                    fixture.label,
                    row.id()
                );
                assert!(
                    row.directives().explicitly_prevents_destroy(),
                    "{}: protected apply must record protection for {}",
                    fixture.label,
                    row.id()
                );
            }
            fixture.assert_stopped(destroy);

            // With declarations gone, only the protection saved in state can stop it.
            fixture.write("main.crn", "");
            fixture.assert_stopped(destroy);
        }
    }
}

// Group 5: replacing the producer keeps the list unknown during planning too.
fn assert_unknown_list_plan_refused(args: &[&str]) {
    for case in &UNKNOWN_CASES[..2] {
        for other_instance in [false, true] {
            let fixture = case.seed(&format!(
                "unknown list at plan, east={other_instance}, {args:?}"
            ));
            let (main, module) = case.configuration(other_instance, Some(true));
            assert!(module.is_none());
            fixture.write("main.crn", main.replace("name = 'g'", "name = 'g2'"));
            let text = fixture.assert_stopped_for_type(args, "test.resource");
            let note = if other_instance {
                " and, if the `for` itself changed its provider instance, change it back to `default`"
            } else {
                ""
            };
            assert!(
                text.contains(&format!("to keep the resource, undo the change that makes the list unknown{note}; to allow the deletion, remove prevent_destroy in the for body")),
                "{text}"
            );
        }
    }
}

#[test]
fn unknown_list_plan_preserves_protected_children_and_producer() {
    assert_unknown_list_plan_refused(PLAN);
}

#[test]
fn unknown_list_apply_preserves_protected_children_and_producer() {
    assert_unknown_list_plan_refused(APPLY);
}

#[test]
fn unknown_list_saved_plan_preserves_protected_children_and_producer() {
    assert_unknown_list_plan_refused(SAVED_PLAN);
}

#[test]
fn unknown_list_json_plan_preserves_protected_children_and_producer() {
    assert_unknown_list_plan_refused(JSON_PLAN);
}

#[test]
fn unknown_list_without_protection_still_applies() {
    for case in &UNKNOWN_CASES[..2] {
        for other_instance in [false, true] {
            for protection in [None, Some(false)] {
                let fixture = case.seed(&format!(
                    "unknown list at plan, east={other_instance}, {protection:?}"
                ));
                let (main, module) = case.configuration(other_instance, protection);
                assert!(module.is_none());
                fixture.write("main.crn", main.replace("name = 'g'", "name = 'g2'"));
                fixture.assert_success(PLAN);
                fixture.assert_success(APPLY);
                fixture.assert_managed_rows(2);
            }
        }
    }
}

#[test]
fn unknown_for_without_let_protects_children_across_provider_instances() {
    let case = UNKNOWN_CASES[1];
    for other_instance in [false, true] {
        for destroy in DESTROY_COMMANDS {
            let fixture = case.seed(&format!("let-less for, east={other_instance}, {destroy:?}"));
            case.configure(&fixture, other_instance, Some(true));
            fixture.assert_stopped(destroy);
        }
    }
}

#[test]
fn unknown_for_can_restore_its_provider_instance_and_apply_without_removing_protection() {
    for (before_bound, bound) in [(false, false), (true, true), (false, true)] {
        for destroy in DESTROY_COMMANDS {
            let before = Case {
                label: "restore the unknown for's provider instance before apply",
                declaration: Declaration::UnknownFor {
                    bound: before_bound,
                },
                scope: Scope::Root,
            };
            let fixture = before.seed(&format!("bound={before_bound} -> {bound}, {destroy:?}"));
            let objects = fixture.mock_objects();
            let after = Case {
                declaration: Declaration::UnknownFor { bound },
                ..before
            };
            after.configure(&fixture, true, Some(true));
            let text = fixture.assert_stopped_for_type(destroy, "test.resource");
            if !before_bound {
                assert!(
                    text.contains("To continue: if the `for` itself changed its provider instance, change it back to `default`; then run `carina apply`: "),
                    "{text}",
                );
            }
            if before_bound == bound {
                // Applying with the changed instance is the dead end in the old advice.
                fixture.assert_stopped(APPLY);
            }

            after.configure(&fixture, false, Some(true));
            fixture.clear_operations();
            fixture.assert_success(APPLY);
            assert!(fixture.deletes().is_empty(), "{}", fixture.label);
            assert_eq!(fixture.mock_objects(), objects, "{}", fixture.label);
            fixture.assert_managed_rows(2);
            assert_child_setting(&fixture, bound, PreventDestroy::Explicit(true));
            for row in fixture.state().resources() {
                assert_eq!(
                    row.provider_instance(),
                    None,
                    "{}: restoring the instance must preserve {} on default",
                    fixture.label,
                    row.id(),
                );
            }
        }
    }
}

#[test]
fn unknown_for_without_let_restores_east_before_apply_records_protection() {
    let case = UNKNOWN_CASES[1];
    let fixture = Fixture::new(
        "restore east on a let-less unknown for before applying protection".to_owned(),
        SOURCE,
        None,
        1,
    );
    case.configure(&fixture, true, None);
    fixture.assert_success(APPLY);
    fixture.assert_managed_rows(2);
    assert_child_setting(&fixture, false, PreventDestroy::Unspecified);
    let before = fixture.state();
    let child = before
        .resources()
        .iter()
        .find(|row| row.resource_type() == "test.resource")
        .expect(&fixture.label);
    assert_eq!(child.provider_instance(), Some("east"), "{}", fixture.label);
    let objects = fixture.mock_objects();

    case.configure(&fixture, false, Some(true));
    let text = fixture.assert_stopped_for_type(DESTROY, "test.resource");
    assert!(
        text.contains("To continue: if the `for` itself changed its provider instance, change it back to `east`; then run `carina apply`: "),
        "{text}",
    );
    assert!(
        text.contains("; or put `let` on the `for` and apply, with the same effect; or remove prevent_destroy in the for body"),
        "{text}",
    );

    case.configure(&fixture, true, Some(true));
    fixture.clear_operations();
    fixture.assert_success(APPLY);
    assert!(fixture.deletes().is_empty(), "{}", fixture.label);
    assert_eq!(fixture.mock_objects(), objects, "{}", fixture.label);
    fixture.assert_managed_rows(2);
    assert_child_setting(&fixture, false, PreventDestroy::Explicit(true));
    let after = fixture.state();
    let protected_child = after
        .resources()
        .iter()
        .find(|row| row.id() == child.id())
        .expect(&fixture.label);
    assert_eq!(
        protected_child.provider_instance(),
        Some("east"),
        "{}",
        fixture.label,
    );
    assert_eq!(
        protected_child.identifier(),
        child.identifier(),
        "{}",
        fixture.label
    );
    let text = fixture.assert_stopped_for_address(DESTROY, child.id().to_string());
    assert!(
        text.contains("At least one resource has `prevent_destroy = true`."),
        "{text}",
    );
    assert!(!text.contains("Cannot delete"), "{text}");
}

#[test]
fn unknown_for_without_let_uses_ordinary_destroy_output_after_apply_records_protection() {
    for case in UNKNOWN_CASES
        .iter()
        .filter(|case| matches!(case.declaration, Declaration::UnknownFor { bound: false }))
    {
        for destroy in DESTROY_COMMANDS {
            let fixture = case.seed(&format!("let-less for before and after apply, {destroy:?}"));
            case.configure(&fixture, false, Some(true));
            let before = fixture.assert_stopped_for_type(destroy, "test.resource");
            assert!(before.contains("run `carina apply` first"), "{before}");
            assert!(before.contains("first: a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply"), "{before}");
            assert!(before.contains("put `let` on the `for` and apply, with the same effect; or remove prevent_destroy in the for body"), "{before}");

            let project_dir = fixture.project.path().to_str().expect(&fixture.label);
            let mut args = destroy.to_vec();
            args[1] = project_dir;
            let (code, text) = fixture.run_from(
                fixture.project.path().parent().expect(&fixture.label),
                &args,
            );
            assert_eq!(code, Some(1), "{text}");
            assert!(
                text.contains(&format!("run `carina apply {project_dir}` first")),
                "{text}"
            );

            fixture.assert_success(APPLY);
            fixture.assert_managed_rows(case.declaration.row_count());
            let state = fixture.state();
            let child = state
                .resources()
                .iter()
                .find(|row| row.resource_type() == "test.resource")
                .expect(&fixture.label);
            assert!(
                child.binding.is_none(),
                "{}: the for still has no let",
                fixture.label
            );
            assert!(
                child.directives().explicitly_prevents_destroy(),
                "{}: apply must record the protection",
                fixture.label
            );

            let after = fixture.assert_stopped_for_type(destroy, "test.resource");
            assert!(
                after.contains("Error: the following resources are protected from destruction:"),
                "{after}"
            );
            assert!(
                after.contains("At least one resource has `prevent_destroy = true`."),
                "{after}"
            );
            assert!(!after.contains("Cannot delete"), "{after}");
            assert!(!after.contains("run `carina apply` first"), "{after}");
            assert!(!after.contains("put `let`"), "{after}");
        }
    }
}

#[test]
fn schema_default_on_another_instance_protects_a_row_with_a_recorded_opt_out() {
    let fixture = Fixture::new(
        "schema default restored while switching provider instance".to_owned(),
        "let account = mock.test.default_prevent_destroy { name = 'account' directives { prevent_destroy = false } }\n",
        None,
        1,
    );
    let state = fixture.state();
    let row = &state.resources()[0];
    assert_eq!(
        serde_json::to_value(row.directives()).unwrap()["prevent_destroy"],
        serde_json::json!({ "kind": "explicit", "value": false }),
        "the initial apply must persist the opt-out",
    );
    fixture.write(
        "main.crn",
        "let account = mock.test.default_prevent_destroy { name = 'account' directives { provider = east } }\n",
    );
    for args in [PLAN, JSON_PLAN, SAVED_PLAN, APPLY, DESTROY, CACHED_DESTROY] {
        let text = fixture.assert_stopped_for_type(args, "test.default_prevent_destroy");
        assert!(
            text.contains("resource type is protected from destruction by default"),
            "{text}"
        );
        assert!(
            text.contains("set prevent_destroy = false and apply"),
            "{text}"
        );
        assert!(
            text.contains("then remove `prevent_destroy = false` again"),
            "{text}"
        );
        assert!(!text.contains("has prevent_destroy"), "{text}");
        assert!(!text.contains("add prevent_destroy again"), "{text}");
        assert!(
            !text.contains("change the provider instance back"),
            "{text}"
        );
    }
}

// Group 6: retained templates guard direct destroy, but known automatic moves
// during plan/apply must carry the row to its new name without a delete.
#[test]
fn adding_or_dropping_let_allows_known_automatic_moves_under_new_protection() {
    for add_let in [true, false] {
        for destroy in DESTROY_COMMANDS {
            let before = Case {
                label: "add/drop let on an unknown for with an unchanged producer",
                declaration: Declaration::UnknownFor { bound: !add_let },
                scope: Scope::Root,
            };
            let fixture = before.seed(&format!("add let={add_let}, {destroy:?}"));
            let original = fixture.state();
            let child = original
                .resources()
                .iter()
                .find(|row| row.resource_type() == "test.resource")
                .expect(&fixture.label);
            assert_eq!(
                child.binding.is_some(),
                !add_let,
                "{}: v1 binding",
                fixture.label
            );
            let identifier = child
                .identifier()
                .expect(&fixture.label)
                .as_str()
                .to_owned();
            let after = Case {
                declaration: Declaration::UnknownFor { bound: add_let },
                ..before
            };
            after.configure(&fixture, false, Some(true));
            fixture.assert_stopped(destroy);
            fixture.clear_operations();
            fixture.assert_success(PLAN);
            fixture.assert_success(SAVED_PLAN);
            let saved: Value =
                serde_json::from_slice(&fixture.read("p.json")).expect(&fixture.label);
            assert!(
                saved["plan"].is_object(),
                "{}: saved plan effects",
                fixture.label
            );
            assert!(
                saved["plan"].get("errors").is_none(),
                "{}: successful saved plans must omit errors",
                fixture.label
            );
            fixture.assert_success(APPLY);
            assert!(
                fixture.deletes().is_empty(),
                "{}: an automatic move must never delete the child or its producer",
                fixture.label
            );
            fixture.assert_managed_rows(2);
            let state = fixture.state();
            let child = state
                .resources()
                .iter()
                .find(|row| row.resource_type() == "test.resource")
                .expect(&fixture.label);
            assert_eq!(
                child.identifier().expect(&fixture.label).as_str(),
                identifier,
                "{}: preserve the provider object",
                fixture.label
            );
            assert_eq!(
                child.binding.is_some(),
                add_let,
                "{}: v2 binding",
                fixture.label
            );
            if add_let {
                assert_eq!(
                    child.identity().as_str(),
                    "cs[0]",
                    "{}: move to the bound name",
                    fixture.label
                );
                assert_eq!(
                    child.binding.as_ref().map(|binding| binding.as_str()),
                    Some("cs[0]"),
                    "{}: persist the bound name",
                    fixture.label
                );
            } else {
                assert_ne!(
                    child.identity(),
                    original
                        .resources()
                        .iter()
                        .find(|row| row.resource_type() == "test.resource")
                        .unwrap()
                        .identity(),
                    "{}: move away from the bound name",
                    fixture.label
                );
            }
            fixture.assert_stopped(destroy);
        }
    }
}

#[test]
fn a_known_loop_does_not_keep_an_unrelated_removed_declaration() {
    let case = UNKNOWN_CASES[1];
    let (main, module) = case.configuration(false, None);
    assert!(module.is_none());
    let fixture = Fixture::new(
        "unrelated old declaration beside a let-less for".to_owned(),
        &format!("let old = mock.test.resource {{ name = 'old' }}\n{main}"),
        None,
        3,
    );
    case.configure(&fixture, false, Some(true));
    fixture.assert_success(PLAN);
    fixture.assert_success(APPLY);
    assert_eq!(
        fixture.deletes(),
        ["delete test.resource.old"],
        "{}: only old may be deleted",
        fixture.label
    );
    fixture.assert_managed_rows(2);
    fixture.assert_stopped(DESTROY);
}

#[test]
fn an_unchanged_east_loop_allows_plain_apply_to_delete_only_an_unrelated_default_row() {
    const OLD: &str = "let old = mock.test.resource { name = 'old' }\n";
    let case = UNKNOWN_CASES[1];
    for destroy in DESTROY_COMMANDS {
        let fixture = Fixture::new(
            format!("unrelated default row beside an unchanged east for, {destroy:?}"),
            &format!("{OLD}{SOURCE}"),
            None,
            2,
        );
        let (main, module) = case.configuration(true, Some(true));
        assert!(module.is_none());
        fixture.write("main.crn", format!("{OLD}{main}"));
        // The loop's children are created on east and never change instance.
        fixture.assert_success(APPLY);
        fixture.assert_managed_rows(3);
        assert!(fixture.deletes().is_empty(), "{}", fixture.label);
        let state = fixture.state();
        let old = state
            .resources()
            .iter()
            .find(|row| row.identity().as_str() == "old")
            .expect(&fixture.label);
        assert_eq!(old.provider_instance(), None, "{}", fixture.label);
        let child = state
            .resources()
            .iter()
            .find(|row| row.resource_type() == "test.resource" && row.binding.is_none())
            .expect(&fixture.label);
        assert_eq!(child.provider_instance(), Some("east"), "{}", fixture.label);
        assert!(
            child.directives().explicitly_prevents_destroy(),
            "{}: the child must be protected from its first apply on east",
            fixture.label,
        );
        let child_identifier = child
            .identifier()
            .expect(&fixture.label)
            .as_str()
            .to_owned();
        let mut expected_objects = fixture.mock_objects();
        expected_objects
            .as_object_mut()
            .expect(&fixture.label)
            .remove(old.identifier().expect(&fixture.label).as_str())
            .expect(&fixture.label);

        case.configure(&fixture, true, Some(true));
        let text = fixture.assert_stopped_for_type(destroy, "test.resource");
        assert!(
            text.contains("Cannot delete mock.test.resource.old (provider instance `default`)"),
            "{text}",
        );
        assert!(text.contains("a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply"), "{text}");
        assert!(
            text.contains("To continue: if the `for` itself changed its provider instance, change it back to `default`; then run `carina apply`: "),
            "{text}",
        );
        // No instance changed: removing old from the configuration only needs apply.
        fixture.assert_success(APPLY);
        assert_eq!(
            fixture.deletes(),
            ["delete test.resource.old"],
            "{}: only old may be deleted",
            fixture.label,
        );
        assert_eq!(
            fixture.mock_objects(),
            expected_objects,
            "{}",
            fixture.label
        );
        fixture.assert_managed_rows(2);
        assert_child_setting(&fixture, false, PreventDestroy::Explicit(true));
        let state = fixture.state();
        let child = state
            .resources()
            .iter()
            .find(|row| row.resource_type() == "test.resource")
            .expect(&fixture.label);
        assert_eq!(child.provider_instance(), Some("east"), "{}", fixture.label);
        assert_eq!(
            child.identifier().expect(&fixture.label).as_str(),
            child_identifier,
            "{}: preserve the existing child on east",
            fixture.label,
        );
    }
}

#[test]
fn shrinking_a_known_list_still_deletes_the_removed_unprotected_element() {
    let fixture = Fixture::new(
        "known list shrink while adding protection".to_owned(),
        "let cs = for (_, x) in ['a', 'b'] { mock.test.resource { name = x } }\n",
        None,
        2,
    );
    fixture.write("main.crn", "let cs = for (_, x) in ['a'] { mock.test.resource { name = x directives { prevent_destroy = true } } }\n");
    fixture.assert_success(PLAN);
    fixture.assert_success(APPLY);
    assert_eq!(
        fixture.deletes(),
        ["delete test.resource.cs[1]"],
        "{}: remove only the element that left the known list",
        fixture.label
    );
    fixture.assert_managed_rows(1);
    fixture.assert_stopped(DESTROY);
}

fn rename_case(bound: bool, loop_kind: Option<bool>) -> Case {
    Case {
        label: "name and provider instance change together",
        declaration: match loop_kind {
            None => Declaration::Resource { bound },
            Some(false) => Declaration::KnownFor { bound },
            Some(true) => Declaration::UnknownFor { bound },
        },
        scope: Scope::Root,
    }
}

fn assert_name_and_instance_message(text: &str) {
    assert!(!text.contains("1 to move"), "{text}");
    assert!(text.contains("has prevent_destroy and looks like the same resource under a new name and another provider instance (`east`, was `default`)"), "{text}");
    assert!(text.contains("To keep it: change the provider instance back to `default`, undo any other change that would replace it, and apply; carina then moves it to the new name."), "{text}");
    assert!(text.contains("To delete it, because you want to move it or because it is a different resource: remove prevent_destroy and apply (this deletes the existing resource and creates a new one), then add prevent_destroy again."), "{text}");
}

#[test]
fn adding_or_removing_let_with_an_instance_change_and_protection_stops_every_command() {
    for add_let in [false, true] {
        let fixture = rename_case(!add_let, None).seed(&format!("add let={add_let}"));
        rename_case(add_let, None).configure(&fixture, true, Some(true));
        for args in [PLAN, APPLY, SAVED_PLAN]
            .into_iter()
            .chain(DESTROY_COMMANDS.iter().copied())
        {
            assert_name_and_instance_message(
                &fixture.assert_stopped_for_type(args, "test.resource"),
            );
        }
    }
}

#[test]
fn known_for_lists_are_matched_after_expansion_for_name_and_instance_protection() {
    for loop_kind in [Some(false), Some(true)] {
        let fixture = rename_case(false, loop_kind).seed(&format!("known list {loop_kind:?}"));
        rename_case(true, loop_kind).configure(&fixture, true, Some(true));
        for args in [PLAN, APPLY] {
            assert_name_and_instance_message(
                &fixture.assert_stopped_for_type(args, "test.resource"),
            );
        }
    }
}

#[test]
fn growing_a_list_or_adding_an_unprotected_resource_does_not_cancel_protection() {
    for (before, after) in [
        (
            "let cs = for (_, x) in ['r'] { mock.test.resource { name = x replacement_key = 'v' directives { prevent_destroy = false } } }",
            "for (_, x) in ['r','s'] { mock.test.resource { name = x replacement_key = 'v' directives { provider = east prevent_destroy = true } } }",
        ),
        (
            "let a = mock.test.resource { name = 'a' replacement_key = 'v' directives { prevent_destroy = false } }",
            "mock.test.resource { name = 'a' replacement_key = 'v' directives { provider = east prevent_destroy = true } }\nmock.test.resource { name = 'b' replacement_key = 'v' directives { provider = east } }",
        ),
    ] {
        for reverse in [false, true] {
            let after = if reverse {
                after
                    .lines()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n")
                    .replace("['r','s']", "['s','r']")
            } else {
                after.to_owned()
            };
            let fixture = Fixture::new(format!("growth, reverse={reverse}"), before, None, 1);
            fixture.write("main.crn", after);
            for args in [PLAN, APPLY]
                .into_iter()
                .chain(DESTROY_COMMANDS.iter().copied())
            {
                assert_name_and_instance_message(
                    &fixture.assert_stopped_for_type(args, "test.resource"),
                );
            }
        }
    }
}

#[test]
fn name_and_instance_changes_without_protection_still_delete_the_orphan() {
    for add_let in [false, true] {
        for loop_kind in [None, Some(false), Some(true)] {
            for setting in [None, Some(false)] {
                let fixture = rename_case(!add_let, loop_kind)
                    .seed(&format!("add let={add_let}, setting={setting:?}"));
                rename_case(add_let, loop_kind).configure(&fixture, true, setting);
                let (code, text) = fixture.run(PLAN);
                assert_eq!(code, Some(0), "{}: {text}", fixture.label);
                assert!(
                    text.contains("1 to add") && text.contains("1 to destroy"),
                    "{text}"
                );
                assert!(!text.contains("1 to move"), "{text}");
                fixture.assert_success(APPLY);
                assert_eq!(fixture.deletes().len(), 1, "{}", fixture.label);
                fixture
                    .assert_managed_rows(rename_case(add_let, loop_kind).declaration.row_count());
            }
        }
    }
}

#[test]
fn changing_only_let_with_protection_remains_an_automatic_move() {
    for add_let in [false, true] {
        for loop_kind in [None, Some(false), Some(true)] {
            let fixture =
                rename_case(!add_let, loop_kind).seed(&format!("same instance, add let={add_let}"));
            let objects = fixture.mock_objects();
            rename_case(add_let, loop_kind).configure(&fixture, false, Some(true));
            let (code, text) = fixture.run(PLAN);
            assert_eq!(code, Some(0), "{}: {text}", fixture.label);
            assert!(
                text.contains("1 to move") && text.contains("0 to destroy"),
                "{text}"
            );
            fixture.assert_success(APPLY);
            assert!(fixture.deletes().is_empty(), "{}", fixture.label);
            assert_eq!(fixture.mock_objects(), objects, "{}", fixture.label);
        }
    }
}

#[test]
fn a_protected_other_instance_declaration_does_not_keep_an_unrelated_orphan() {
    let fixture = Fixture::new(
        "unrelated content on another instance".to_owned(),
        "mock.test.resource { name = 'other' }\n",
        None,
        1,
    );
    rename_case(true, None).configure(&fixture, true, Some(true));
    let (code, text) = fixture.run(PLAN);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("1 to destroy"), "{text}");
    fixture.assert_success(APPLY);
    assert_eq!(fixture.deletes().len(), 1, "{}", fixture.label);
    fixture.assert_managed_rows(1);
}

#[test]
fn name_and_instance_changes_can_be_undone_or_applied_after_removing_protection() {
    for (add_let, name) in [(false, "a"), (true, "a"), (false, "b")] {
        for keep in [false, true] {
            let binding = if add_let { "let a = " } else { "" };
            let old_binding = if add_let { "" } else { "let a = " };
            let fixture = Fixture::new(
                format!("add let={add_let}, name={name}, keep={keep}"),
                &format!("{old_binding}mock.test.resource {{ name = 'a' replacement_key = 'v' }}"),
                None,
                1,
            );
            let objects = fixture.mock_objects();
            let after = format!(
                "{binding}mock.test.resource {{ name = '{name}' replacement_key = 'v' directives {{ provider = east prevent_destroy = true }} }}"
            );
            fixture.write("main.crn", &after);
            for args in [PLAN, APPLY]
                .into_iter()
                .chain(DESTROY_COMMANDS.iter().copied())
            {
                assert_name_and_instance_message(
                    &fixture.assert_stopped_for_type(args, "test.resource"),
                );
            }
            let objects = if keep {
                fixture.write(
                    "main.crn",
                    after
                        .replace("provider = east", "")
                        .replace("name = 'b'", "name = 'a'"),
                );
                let (code, text) = fixture.run(PLAN);
                assert_eq!(code, Some(0), "{text}");
                assert!(
                    text.contains("1 to move") && text.contains("0 to destroy"),
                    "{text}"
                );
                objects
            } else {
                fixture.write("main.crn", after.replace("prevent_destroy = true", ""));
                fixture.assert_success(APPLY);
                assert_eq!(fixture.deletes().len(), 1, "{}", fixture.label);
                assert_eq!(
                    fixture.state().resources()[0].provider_instance(),
                    Some("east")
                );
                fixture.clear_operations();
                fixture.write("main.crn", after);
                fixture.mock_objects()
            };
            fixture.assert_success(APPLY);
            assert!(fixture.deletes().is_empty(), "{}", fixture.label);
            assert_eq!(fixture.mock_objects(), objects, "{}", fixture.label);
            fixture.assert_managed_rows(1);
            let state = fixture.state();
            let row = &state.resources()[0];
            assert_eq!(row.binding.is_some(), add_let, "{}", fixture.label);
            assert!(row.directives().explicitly_prevents_destroy());
        }
    }
}

#[test]
fn recorded_protection_requires_the_original_instance_before_opting_out_of_a_rename() {
    for add_let in [false, true] {
        let before = rename_case(!add_let, None);
        let fixture = before.seed(&format!("recorded protection, add let={add_let}"));
        before.configure(&fixture, false, Some(true));
        fixture.assert_success(APPLY);
        let after = rename_case(add_let, None);
        after.configure(&fixture, true, Some(true));
        let text = fixture.assert_stopped_for_type(APPLY, "test.resource");
        assert!(text.contains("To delete it, because you want to move it or because it is a different resource: change the provider instance back to `default`, remove prevent_destroy and apply; then change the provider instance and apply; then add prevent_destroy again."), "{text}");
        after.configure(&fixture, true, None);
        fixture.assert_stopped(APPLY);

        after.configure(&fixture, false, None);
        fixture.assert_success(APPLY);
        assert!(fixture.deletes().is_empty(), "{}", fixture.label);
        after.configure(&fixture, true, None);
        fixture.assert_success(APPLY);
        assert_eq!(fixture.deletes().len(), 1, "{}", fixture.label);
        fixture.clear_operations();
        after.configure(&fixture, true, Some(true));
        fixture.assert_success(APPLY);
        assert!(fixture.deletes().is_empty(), "{}", fixture.label);
        fixture.assert_managed_rows(1);
    }
}

#[test]
fn two_equal_other_instance_candidates_still_allow_deletion_as_before() {
    for add_let in [false, true] {
        let before = if add_let {
            "let sub = use { source = './sub' }\nlet left = sub { p = 'left' }\nlet right = sub { p = 'right' }\n"
        } else {
            "let old = mock.test.resource { name = 'a' tags = { side = 'left' } }\nlet other = mock.test.resource { name = 'a' tags = { side = 'right' } }\n"
        };
        let module = add_let.then_some(
            "arguments { p: String }\nmock.test.resource { name = 'a' tags = { side = p } }\n",
        );
        let fixture = Fixture::new(
            format!("two equal candidates, add let={add_let}"),
            before,
            module,
            2,
        );
        rename_case(add_let, None).configure(&fixture, true, Some(true));
        let (code, text) = fixture.run(PLAN);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("2 to destroy"), "{text}");
        fixture.assert_success(APPLY);
        assert_eq!(fixture.deletes().len(), 2, "{}", fixture.label);
        fixture.assert_managed_rows(1);
    }
}

// The mock has no Bool in generated_rules. A Bool-valued lookup depends on
// each generated String instead; the fixture's ["r"] makes these false/true.
const FALSE_ELEMENT_SETTING: &str = "lookup({ keep = true }, x, false)";
const TRUE_ELEMENT_SETTING: &str = "lookup({ r = true }, x, false)";

fn per_element_source(bound: bool, producer_name: &str, setting: Option<&str>) -> String {
    let binding = if bound { "let cs = " } else { "" };
    let directives = setting
        .map(|setting| format!(" directives {{ prevent_destroy = {setting} }}"))
        .unwrap_or_default();
    format!(
        "let g = mock.test.deferred_source {{ name = '{producer_name}' }}\n{binding}for (_, x) in g.generated_strings {{\n  mock.test.resource {{ name = x{directives} }}\n}}\n"
    )
}

fn per_element_fixture(bound: bool, label: &str) -> Fixture {
    let fixture = Fixture::new(
        format!("unknown per-element prevent_destroy, bound={bound}, {label}"),
        &per_element_source(bound, "g", None),
        None,
        2,
    );
    assert_child_setting(&fixture, bound, PreventDestroy::Unspecified);
    fixture
}

fn assert_child_setting(fixture: &Fixture, bound: bool, expected: PreventDestroy) {
    let state = fixture.state();
    let children: Vec<_> = state
        .resources()
        .iter()
        .filter(|row| row.resource_type() == "test.resource")
        .collect();
    assert_eq!(children.len(), 1, "{}: one child", fixture.label);
    let child = children[0];
    assert_eq!(
        child.directives().prevent_destroy_setting(),
        expected,
        "{}: recorded setting for {}",
        fixture.label,
        child.id(),
    );
    assert_eq!(child.binding.is_some(), bound, "{}", fixture.label);
}

fn assert_unknown_element_message(text: &str, destroy: bool) {
    assert!(
        text.contains(
            "the list and the value of prevent_destroy in its body are not known until apply"
        ),
        "{text}",
    );
    assert!(
        text.contains("write `prevent_destroy = false` directly in the for body"),
        "{text}",
    );
    assert!(!text.contains("remove prevent_destroy"), "{text}");
    assert!(!text.contains("put `let`"), "{text}");
    assert!(
        !text.contains("At least one resource has `prevent_destroy = true`."),
        "an unknown value must not be displayed as resolved true: {text}",
    );
    if destroy {
        assert!(text.contains("run `carina apply` first"), "{text}");
        assert!(text.contains("or use --force"), "{text}");
    } else {
        assert!(
            text.contains("undo the change that makes the list unknown and apply first"),
            "{text}",
        );
        assert!(!text.contains("run `carina apply` first"), "{text}");
        assert!(!text.contains("--force"), "{text}");
    }
}

#[test]
fn unknown_per_element_destroy_preserves_children_and_producer() {
    for bound in [false, true] {
        let fixture = per_element_fixture(bound, "destroy refusal");
        fixture.write(
            "main.crn",
            per_element_source(bound, "g", Some(FALSE_ELEMENT_SETTING)),
        );
        fixture.assert_success(&["validate", "."]);
        for destroy in DESTROY_COMMANDS {
            let text = fixture.assert_stopped_for_type(destroy, "test.resource");
            assert_unknown_element_message(&text, true);
        }
    }
}

#[test]
fn unknown_per_element_plan_and_apply_stop_when_the_producer_is_replaced() {
    for bound in [false, true] {
        let fixture = per_element_fixture(bound, "producer replacement refusal");
        fixture.write(
            "main.crn",
            per_element_source(bound, "g2", Some(FALSE_ELEMENT_SETTING)),
        );
        fixture.assert_success(&["validate", "."]);
        for args in [PLAN, JSON_PLAN, SAVED_PLAN, APPLY] {
            let text = fixture.assert_stopped_for_type(args, "test.resource");
            assert_unknown_element_message(&text, false);
        }
    }
}

#[test]
fn unknown_per_element_apply_records_false_or_true_for_subsequent_destroy() {
    for bound in [false, true] {
        for (setting, value) in [(FALSE_ELEMENT_SETTING, false), (TRUE_ELEMENT_SETTING, true)] {
            for destroy in DESTROY_COMMANDS {
                let fixture =
                    per_element_fixture(bound, &format!("apply first, value={value}, {destroy:?}"));
                fixture.write("main.crn", per_element_source(bound, "g", Some(setting)));
                fixture.assert_success(&["validate", "."]);
                let text = fixture.assert_stopped_for_type(destroy, "test.resource");
                assert_unknown_element_message(&text, true);

                let objects = fixture.mock_objects();
                fixture.assert_success(PLAN);
                fixture.assert_success(APPLY);
                assert!(fixture.deletes().is_empty(), "{}", fixture.label);
                assert_eq!(fixture.mock_objects(), objects, "{}", fixture.label);
                fixture.assert_managed_rows(2);
                assert_child_setting(&fixture, bound, PreventDestroy::Explicit(value));
                if value {
                    let text = fixture.assert_stopped_for_type(destroy, "test.resource");
                    assert!(
                        text.contains("At least one resource has `prevent_destroy = true`."),
                        "{text}",
                    );
                    assert!(!text.contains("Cannot delete"), "{text}");
                    assert!(!text.contains("not known until apply"), "{text}");
                    assert!(!text.contains("run `carina apply` first"), "{text}");
                } else {
                    // Destroy still retains the unknown template: state must
                    // supply the explicit false that makes "apply first" work.
                    fixture.assert_deleted(destroy);
                }
            }
        }
    }
}

#[test]
fn unknown_per_element_literal_false_allows_destroy_without_an_apply() {
    for bound in [false, true] {
        for destroy in DESTROY_COMMANDS {
            let fixture = per_element_fixture(bound, &format!("literal false, {destroy:?}"));
            fixture.write(
                "main.crn",
                per_element_source(bound, "g", Some(FALSE_ELEMENT_SETTING)),
            );
            let text = fixture.assert_stopped_for_type(destroy, "test.resource");
            assert_unknown_element_message(&text, true);
            fixture.write("main.crn", per_element_source(bound, "g", Some("false")));
            fixture.assert_success(&["validate", "."]);
            assert_child_setting(&fixture, bound, PreventDestroy::Unspecified);
            fixture.assert_deleted(destroy);
        }
    }
}

#[test]
fn force_overrides_unknown_per_element_destroy_protection() {
    for bound in [false, true] {
        for destroy in DESTROY_COMMANDS {
            let fixture = per_element_fixture(bound, &format!("force, {destroy:?}"));
            fixture.write(
                "main.crn",
                per_element_source(bound, "g", Some(FALSE_ELEMENT_SETTING)),
            );
            let text = fixture.assert_stopped_for_type(destroy, "test.resource");
            assert_unknown_element_message(&text, true);
            let mut forced = destroy.to_vec();
            forced.push("--force");
            fixture.assert_deleted(&forced);
        }
    }
}

#[test]
fn unknown_per_element_literal_false_allows_plan_and_apply_of_a_replacement() {
    for bound in [false, true] {
        let fixture = per_element_fixture(bound, "plan/apply literal false escape");
        fixture.write(
            "main.crn",
            per_element_source(bound, "g2", Some(FALSE_ELEMENT_SETTING)),
        );
        for args in [PLAN, APPLY] {
            let text = fixture.assert_stopped_for_type(args, "test.resource");
            assert_unknown_element_message(&text, false);
        }
        fixture.write("main.crn", per_element_source(bound, "g2", Some("false")));
        fixture.assert_success(&["validate", "."]);
        fixture.assert_success(PLAN);
        fixture.assert_success(APPLY);
        fixture.assert_managed_rows(2);
        assert_child_setting(&fixture, bound, PreventDestroy::Explicit(false));
        fixture.assert_deleted(DESTROY);
    }
}

#[test]
fn unknown_per_element_plan_and_apply_can_restore_the_source_and_apply_first() {
    for bound in [false, true] {
        let fixture = per_element_fixture(bound, "plan/apply undo then apply escape");
        fixture.write(
            "main.crn",
            per_element_source(bound, "g2", Some(FALSE_ELEMENT_SETTING)),
        );
        for args in [PLAN, APPLY] {
            let text = fixture.assert_stopped_for_type(args, "test.resource");
            assert_unknown_element_message(&text, false);
        }

        // Undo just the producer replacement, apply the element's false, then
        // restore the replacement that keeps the list unknown during planning.
        fixture.write(
            "main.crn",
            per_element_source(bound, "g", Some(FALSE_ELEMENT_SETTING)),
        );
        fixture.assert_success(PLAN);
        fixture.assert_success(APPLY);
        assert!(fixture.deletes().is_empty(), "{}", fixture.label);
        assert_child_setting(&fixture, bound, PreventDestroy::Explicit(false));

        fixture.write(
            "main.crn",
            per_element_source(bound, "g2", Some(FALSE_ELEMENT_SETTING)),
        );
        fixture.assert_success(PLAN);
        fixture.assert_success(APPLY);
        fixture.assert_managed_rows(2);
        assert_child_setting(&fixture, bound, PreventDestroy::Explicit(false));
        fixture.assert_deleted(DESTROY);
    }
}
