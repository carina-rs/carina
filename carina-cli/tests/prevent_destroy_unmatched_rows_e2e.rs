//! Declaration-level protection must also cover unmatched state rows (#4936, #4937).

use std::fs;
use std::process::Command;

use carina_state::{StateFile, load_state};
use serde_json::Value;
use tempfile::TempDir;

const PLAN: &[&str] = &["plan", "."];
const APPLY: &[&str] = &["apply", ".", "--auto-approve"];
const SAVED_PLAN: &[&str] = &["plan", ".", "--out", "p.json"];
const DESTROY: &[&str] = &["destroy", ".", "--auto-approve"];
const CACHED_DESTROY: &[&str] = &["destroy", ".", "--auto-approve", "--refresh=false"];
const DESTROY_COMMANDS: &[&[&str]] = &[DESTROY, CACHED_DESTROY];
const SOURCE: &str = "let g = mock.test.deferred_source { name = 'g' }\n";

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
        fixture.write("main.crn", main);
        if let Some(module) = module {
            fixture.write("sub/main.crn", module);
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
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.project.path())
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
        let before = self.read("carina.state.json");
        let mock_before = self.mock_objects();
        let state = self.state();
        let row = state
            .resources()
            .iter()
            .find(|row| row.resource_type() == "test.resource")
            .expect(&self.label);
        let address = row.id().to_string();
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
