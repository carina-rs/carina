//! A replacement reaches every transitive reader in one apply (#4893).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

const BASE: &str = r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
"#;

struct Case {
    name: &'static str,
    main: &'static str,
    exports: &'static str,
    module: Option<&'static str>,
    new_reader: bool,
    expected: &'static str,
    persisted: Value,
}

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn new(main: &str, exports: &str, module: Option<&str>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
        };
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write("main.crn", main);
        scenario.write("exports.crn", exports);
        if let Some(module) = module {
            scenario.write("m/main.crn", module);
        }
        scenario.write(
            "mock-provider-state.json",
            r#"{"version":3,"states":{},"data_sources":{"iam.Roles.q":{"names_from_name_regex":true}}}"#,
        );
        scenario.ok(&["init", "."]);
        scenario.ok(&["apply", ".", "--auto-approve", "--lock=false"]);
        scenario.assert_converged();
        scenario
    }

    fn changed(case: &Case) -> Self {
        let initial_exports = if case.new_reader {
            "exports { one: String = d.comment }\n"
        } else {
            case.exports
        };
        let scenario = Self::new(case.main, initial_exports, case.module);
        let mut changed = case.main.replace("alpha", "beta");
        if case.new_reader {
            changed.push_str("let e = mock.test.resource { name = \"e\" comment = d.comment }\n");
        }
        scenario.write("main.crn", &changed);
        scenario.write("exports.crn", case.exports);
        scenario
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.project.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn command(&self, args: &[&str], environment: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-provider-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .envs(environment.iter().copied())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run carina")
    }

    fn ok(&self, args: &[&str]) -> String {
        self.ok_with(args, &[])
    }

    fn ok_with(&self, args: &[&str], environment: &[(&str, &str)]) -> String {
        let output = self.command(args, environment);
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn state_bytes(&self) -> Vec<u8> {
        fs::read(self.project.join("carina.state.json")).unwrap()
    }

    fn assert_converged(&self) {
        let plan = self.ok(&["plan", "."]);
        assert!(
            plan.contains("No changes. Infrastructure is up-to-date."),
            "{plan}"
        );
    }
}

fn plan_body(text: &str) -> &str {
    let start = text
        .find("Execution Plan:")
        .unwrap_or_else(|| panic!("missing plan: {text}"));
    let end = text[start..].find("\nPlan:").expect("plan totals") + start;
    let end = text[end + 1..]
        .find('\n')
        .map_or(text.len(), |length| end + 1 + length);
    &text[start..end]
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "updates",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = "e" comment = d.comment }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = e.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource e
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "reversed",
            main: r#"let g = mock.test.resource { name = "g" comment = f.comment }
let f = mock.test.resource { name = "f" comment = e.comment }
let e = mock.test.resource { name = "e" comment = d.comment }
let d = mock.test.resource { name = "d" comment = r.identifier }
let r = mock.test.resource { name = "alpha" }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = e.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        ├─ ~ mock.test.resource e
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        ├─ ~ mock.test.resource f
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource g
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 4 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "interpolation",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = "id/${r.identifier}" }
let e = mock.test.resource { name = "e" comment = "e/${d.comment}" }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = e.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'id/alpha-id' → "id/${r.identifier}"
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource e
              comment: 'e/id/alpha-id' → "e/${"id/${r.identifier}"}"
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'id/alpha-id' → "id/${r.identifier}"
  ~ two: String = 'e/id/alpha-id' → "e/${"id/${r.identifier}"}"

Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "id/beta-id", "two": "e/id/beta-id"}),
        },
        Case {
            name: "module_argument",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let m = use { source = "./m" }
let child = m { v = d.comment }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = child.out }
"#,
            module: Some(
                r#"arguments { v: String }
let e = mock.test.resource { name = "e" comment = v }
attributes { out: String = e.comment }
"#,
            ),
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource child.e
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource d
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "module_output",
            main: r#"let r = mock.test.resource { name = "alpha" }
let m = use { source = "./m" }
let child = m { v = r.identifier }
let e = mock.test.resource { name = "e" comment = child.out }
"#,
            exports: r#"exports { one: String = child.out
 two: String = e.comment }
"#,
            module: Some(
                r#"arguments { v: String }
let d = mock.test.resource { name = "d" comment = v }
attributes { out: String = d.comment }
"#,
            ),
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        └─ ~ mock.test.resource child.d
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)
              │
              └─ ~ mock.test.resource e
                    comment: 'alpha-id' → child.out
                    # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "map",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" tags = { k = r.identifier, z = "z" } }
let e = mock.test.resource { name = "e" comment = d.tags["k"] }
let f = mock.test.resource { name = "f" comment = d.tags["z"] }
"#,
            exports: r#"exports { one: String = d.tags["k"]
 two: String = e.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     tags:
        │       ~ k: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource e
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "list",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let es = for (_, n) in ["e1", "e2"] { mock.test.resource { name = n comment = d.comment } }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = es[1].comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        ├─ ~ mock.test.resource es[0]
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource es[1]
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 3 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "two_dependencies",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = "e" parent = r.identifier comment = d.comment }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = e.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource e
              comment: 'alpha-id' → r.identifier
              parent: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "replacement",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = d.comment }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = e.name }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ -/+ mock.test.resource e (must be replaced)
              name: 'alpha-id' → r.identifier (forces replacement, known after apply)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id' → r.identifier

Plan: 0 to add, 1 to change, 2 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "replacement_chain",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = d.comment }
let f = mock.test.resource { name = "f" comment = e.identifier }
let g = mock.test.resource { name = "g" comment = f.comment }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = g.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ +/- mock.test.resource e (must be replaced, create before destroy)
              name: 'alpha-id' → r.identifier (forces replacement, known after apply)
              │
              ├─ ~ mock.test.resource f
              │     comment: 'alpha-id-id' → e.identifier
              │     # (1 unchanged attribute hidden)
              │
              └─ ~ mock.test.resource g
                    comment: 'alpha-id-id' → e.identifier
                    # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  ~ two: String = 'alpha-id-id' → e.identifier

Plan: 0 to add, 3 to change, 2 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id-id"}),
        },
        Case {
            name: "two_replacements",
            main: r#"let r = mock.test.resource { name = "alpha" }
let r2 = mock.test.resource { name = "alpha-2" }
let d = mock.test.resource { name = "d" comment = "${r.identifier}/${r2.identifier}" }
let e = mock.test.resource { name = "e" comment = d.comment }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = e.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  ~ mock.test.resource d
      comment: 'alpha-id/alpha-2-id' → "${r.identifier}/${r2.identifier}"
      # (1 unchanged attribute hidden)
        │
        ├─ ~ mock.test.resource e
        │     comment: 'alpha-id/alpha-2-id' → "${r.identifier}/${r2.identifier}"
        │     # (1 unchanged attribute hidden)
        │
        ├─ +/- mock.test.resource r (must be replaced, create before destroy)
        │     name: 'alpha' → 'beta' (forces replacement)
        │
        └─ +/- mock.test.resource r2 (must be replaced, create before destroy)
              name: 'alpha-2' → 'beta-2' (forces replacement)

Exports:

  ~ one: String = 'alpha-id/alpha-2-id' → "${r.identifier}/${r2.identifier}"
  ~ two: String = 'alpha-id/alpha-2-id' → "${r.identifier}/${r2.identifier}"

Plan: 0 to add, 2 to change, 2 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id/beta-2-id", "two": "beta-id/beta-2-id"}),
        },
        Case {
            name: "new",
            main: BASE,
            exports: r#"exports { one: String = d.comment
 two: String = e.comment }
"#,
            module: None,
            new_reader: true,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ + mock.test.resource e
              comment: r.identifier
              name: 'e'
              identifier: (known after apply)

Exports:

  ~ one: String = 'alpha-id' → r.identifier
  + two: String = r.identifier

Plan: 1 to add, 1 to change, 1 to replace, 0 to destroy, 2 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "beta-id"}),
        },
        Case {
            name: "decided",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = "e" comment = d.name }
let f = mock.test.resource { name = "f" comment = d.identifier }
"#,
            exports: r#"exports { one: String = d.comment
 two: String = e.comment }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        └─ ~ mock.test.resource d
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Exports:

  ~ one: String = 'alpha-id' → r.identifier

Plan: 0 to add, 1 to change, 1 to replace, 0 to destroy, 1 export change(s)."#,
            persisted: json!({"one": "beta-id", "two": "d"}),
        },
        Case {
            name: "decided_with_read",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let q = read mock.iam.Roles { name_regex = "x" }
let e = mock.test.resource { name = "e" comment = "${d.name}-${q.names[0]}" }
"#,
            exports: "",
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        └─ ~ mock.test.resource d
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Data sources read during plan:

  <= mock.iam.Roles q
      name_regex: 'x'
      names: ['x']

Plan: 0 to add, 1 to change, 1 to replace, 0 to destroy."#,
            persisted: Value::Null,
        },
        Case {
            name: "own_replacement",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = "e-alpha" comment = d.comment }
"#,
            exports: "",
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ -/+ mock.test.resource e (must be replaced)
              comment: 'alpha-id' → r.identifier
              name: 'e-alpha' → 'e-beta' (forces replacement)

Plan: 0 to add, 1 to change, 2 to replace, 0 to destroy."#,
            persisted: Value::Null,
        },
        Case {
            name: "nested",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = "e" comment = "${d.comment}-${r.name}" tags = { a = r.identifier, b = d.comment, c = "c" } }
let f = mock.test.resource { name = "f" comment = e.tags["c"] tags = { x = e.tags["b"], y = e.comment } }
"#,
            exports: r#"exports { x: String = f.tags["y"] }
"#,
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ ~ mock.test.resource d
        │     comment: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        ├─ ~ mock.test.resource e
        │     comment: 'alpha-id-alpha' → "${r.identifier}-beta"
        │     tags:
        │       ~ a: 'alpha-id' → r.identifier
        │       ~ b: 'alpha-id' → r.identifier
        │     # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource f
              tags:
                ~ x: 'alpha-id' → r.identifier
                ~ y: 'alpha-id-alpha' → "${r.identifier}-beta"
              # (2 unchanged attributes hidden)

Exports:

  ~ x: String = 'alpha-id-alpha' → "${r.identifier}-beta"

Plan: 0 to add, 3 to change, 1 to replace, 0 to destroy, 1 export change(s)."#,
            persisted: json!({"x": "beta-id-beta"}),
        },
        Case {
            name: "through_replaced_middle",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = r.identifier comment = r.identifier tags = { z = "z" } }
let e = mock.test.resource { name = "e" comment = d.comment }
let f = mock.test.resource { name = "f" comment = e.comment }
let g = mock.test.resource { name = "g" comment = d.tags["z"] }
"#,
            exports: "",
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        ├─ +/- mock.test.resource d (must be replaced, create before destroy)
        │     comment: 'alpha-id' → r.identifier
        │     name: 'alpha-id' → r.identifier (forces replacement, known after apply)
        │     # (1 unchanged attribute hidden)
        │     │
        │     └─ ~ mock.test.resource e
        │           comment: 'alpha-id' → d.comment
        │           # (1 unchanged attribute hidden)
        │
        └─ ~ mock.test.resource f
              comment: 'alpha-id' → r.identifier
              # (1 unchanged attribute hidden)

Plan: 0 to add, 2 to change, 2 to replace, 0 to destroy."#,
            persisted: Value::Null,
        },
        Case {
            name: "decided_through_middle",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.name }
let e = mock.test.resource { name = d.comment }
"#,
            exports: "",
            module: None,
            new_reader: false,
            expected: r#"Execution Plan:

  +/- mock.test.resource r (must be replaced, create before destroy)
      name: 'alpha' → 'beta' (forces replacement)
        │
        └─ ~ mock.test.resource d
              comment: 'alpha' → 'beta'
              # (1 unchanged attribute hidden)
              │
              └─ -/+ mock.test.resource e (must be replaced)
                    name: 'alpha' → 'beta' (forces replacement)

Plan: 0 to add, 1 to change, 2 to replace, 0 to destroy."#,
            persisted: Value::Null,
        },
    ]
}

#[test]
fn replacement_chains_plan_every_reader_and_converge_in_one_apply() {
    for case in cases() {
        let scenario = Scenario::changed(&case);
        let plan = scenario.ok(&["plan", "."]);
        assert_eq!(plan_body(&plan), case.expected, "{}", case.name);
        scenario.ok(&["apply", ".", "--auto-approve", "--lock=false"]);
        let state: Value = serde_json::from_slice(&scenario.state_bytes()).unwrap();
        assert_eq!(state["exports"], case.persisted, "{}", case.name);
        scenario.assert_converged();
    }
}

#[test]
fn prevent_destroy_rejects_a_second_hop_replacement_without_changing_state() {
    let main = format!(
        "{BASE}let e = mock.test.resource {{ name = d.comment directives {{ prevent_destroy = true }} }}\n"
    );
    let scenario = Scenario::new(&main, "", None);
    let before = scenario.state_bytes();
    scenario.write("main.crn", &main.replace("alpha", "beta"));
    for args in [
        vec!["plan", "."],
        vec!["apply", ".", "--auto-approve", "--lock=false"],
    ] {
        let output = scenario.command(&args, &[]);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(!output.status.success(), "{args:?}: {text}");
        assert!(text.contains("resource has prevent_destroy set"), "{text}");
        assert_eq!(scenario.state_bytes(), before, "{args:?} changed state");
    }
}

#[test]
fn saved_plan_applies_update_and_replacement_second_hops_without_a_format_change() {
    for name in ["updates", "replacement"] {
        let mut case = cases().into_iter().find(|case| case.name == name).unwrap();
        case.exports = "";
        let scenario = Scenario::changed(&case);
        let plan = scenario.ok(&["plan", ".", "--out", "p.json"]);
        assert!(plan_body(&plan).contains("mock.test.resource e"), "{plan}");
        let saved: Value =
            serde_json::from_slice(&fs::read(scenario.project.join("p.json")).unwrap()).unwrap();
        assert_eq!(saved["version"], 56);
        scenario.ok(&["apply", "p.json", "--auto-approve", "--lock=false"]);
        scenario.assert_converged();
    }
}

#[test]
fn old_replacement_is_deleted_after_every_transitive_update_finishes() {
    let case = cases()
        .into_iter()
        .find(|case| case.name == "reversed")
        .unwrap();
    let scenario = Scenario::changed(&case);
    scenario.write("operations.log", "");
    scenario.ok_with(
        &[
            "apply",
            ".",
            "--auto-approve",
            "--lock=false",
            "--parallelism",
            "8",
        ],
        &[("CARINA_MOCK_UPDATE_DELAY_MS", "200")],
    );
    let log = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    let mutations = log
        .lines()
        .filter(|line| !line.starts_with("read "))
        .collect::<Vec<_>>();
    assert_eq!(
        mutations,
        [
            "create test.resource.r",
            "update test.resource.d",
            "update test.resource.e",
            "update test.resource.f",
            "update test.resource.g",
            "delete test.resource.r",
        ],
        "{log}",
    );
    scenario.assert_converged();
}

#[test]
fn existing_expression_forms_keep_their_projected_values() {
    let cases = [
        (
            "mock.test.resource { name = \"e\" comment = d.comment }\n",
            "comment: 'alpha-id' → r.identifier",
            "Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy.",
        ),
        (
            "let e = mock.test.resource { name = \"e\" comment = d.comment ?? \"none\" }\n",
            "comment: 'alpha-id' → r.identifier ?? 'none'",
            "Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy.",
        ),
        (
            "fn wrap(x: String): String { \"w-${x}\" }\nlet e = mock.test.resource { name = \"e\" comment = wrap(d.comment) }\n",
            "comment: 'w-alpha-id' → \"w-${r.identifier}\"",
            "Plan: 0 to add, 2 to change, 1 to replace, 0 to destroy.",
        ),
        (
            "let q = read mock.iam.Roles { name_regex = d.comment }\nlet e = mock.test.resource { name = \"e\" comment = q.names[0] }\n",
            "comment: 'alpha-id' → q.names[0]",
            "Plan: 1 to read, 0 to add, 2 to change, 1 to replace, 0 to destroy.",
        ),
    ];
    for (reader, line, totals) in cases {
        let main = format!("{BASE}{reader}");
        let scenario = Scenario::new(&main, "", None);
        scenario.write("main.crn", &main.replace("alpha", "beta"));
        let plan = scenario.ok(&["plan", "."]);
        assert!(
            plan.lines().any(|row| row.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '│' | '├' | '└' | '─')
            }) == line),
            "{plan}"
        );
        assert!(plan.lines().any(|line| line == totals), "{plan}");
        if reader.contains("let q") {
            assert!(plan.contains("<= mock.iam.Roles q (data source)"), "{plan}");
            assert!(plan.contains("name_regex: r.identifier"), "{plan}");
            assert!(plan.contains("~ mock.test.resource e"), "{plan}");
        }
        scenario.ok(&["apply", ".", "--auto-approve", "--lock=false"]);
        scenario.assert_converged();
    }
}

#[test]
fn old_producer_outlives_a_consumer_replaced_for_its_own_reason() {
    let case = cases()
        .into_iter()
        .find(|case| case.name == "own_replacement")
        .unwrap();
    let scenario = Scenario::changed(&case);
    scenario.write("operations.log", "");
    scenario.ok_with(
        &[
            "apply",
            ".",
            "--auto-approve",
            "--lock=false",
            "--parallelism",
            "8",
        ],
        &[
            ("CARINA_MOCK_UPDATE_DELAY_MS", "200"),
            ("CARINA_MOCK_CREATE_DELAY_MS_FOR", "test.resource.e"),
            ("CARINA_MOCK_CREATE_DELAY_MS", "400"),
        ],
    );
    let log = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    let operations = log.lines().collect::<Vec<_>>();
    let position = |operation: &str| {
        operations
            .iter()
            .position(|line| *line == operation)
            .unwrap_or_else(|| panic!("missing {operation}: {log}"))
    };
    assert!(
        position("create test.resource.e") < position("delete test.resource.r"),
        "{log}"
    );
    scenario.assert_converged();
}

#[test]
fn an_ignored_attribute_is_not_carried_further() {
    let middle = r#"let d = mock.test.resource { name = "d" comment = r.identifier }"#;
    let ignored_comment = r#"let d = mock.test.resource { name = "d" comment = r.identifier directives { ignore_changes = [comment] } }"#;
    let ignored_tag = r#"let d = mock.test.resource { name = "d" tags = { k = r.identifier, z = "z" } directives { ignore_changes = [tags["k"]] } }"#;
    let cases = [
        (
            "name",
            middle,
            "let e = mock.test.resource { name = d.comment directives { ignore_changes = [name] } }\n",
            false,
        ),
        (
            "protected_name",
            middle,
            "let e = mock.test.resource { name = d.comment directives { ignore_changes = [name] prevent_destroy = true } }\n",
            false,
        ),
        (
            "comment",
            middle,
            "let e = mock.test.resource { name = \"e\" comment = d.comment directives { ignore_changes = [comment] } }\n",
            false,
        ),
        (
            "middle_comment_to_name",
            ignored_comment,
            "let e = mock.test.resource { name = d.comment }\n",
            false,
        ),
        (
            "middle_comment_to_comment",
            ignored_comment,
            "let e = mock.test.resource { name = \"e\" comment = d.comment }\n",
            false,
        ),
        (
            "middle_tag_to_comment",
            ignored_tag,
            "let e = mock.test.resource { name = \"e\" comment = d.tags[\"k\"] }\n",
            false,
        ),
        (
            "middle_tag_to_name",
            ignored_tag,
            "let e = mock.test.resource { name = d.tags[\"k\"] }\n",
            false,
        ),
        (
            "middle_tags_to_tags",
            ignored_tag,
            "let e = mock.test.resource { name = \"e\" tags = d.tags }\n",
            false,
        ),
        (
            "comment_with_tags",
            middle,
            "let e = mock.test.resource { name = \"e\" comment = d.comment tags = { a = d.comment } directives { ignore_changes = [comment] } }\n",
            true,
        ),
    ];
    for (name, middle, reader, updates_tags) in cases {
        let main = format!("let r = mock.test.resource {{ name = \"alpha\" }}\n{middle}\n{reader}");
        let scenario = Scenario::new(&main, "", None);
        scenario.write("main.crn", &main.replace("alpha", "beta"));
        let planned = scenario.command(&["plan", "."], &[]);
        let text = String::from_utf8(planned.stdout).unwrap();
        assert_eq!(
            planned.status.code(),
            Some(0),
            "{name}: {text}\n{}",
            String::from_utf8_lossy(&planned.stderr),
        );
        let plan = plan_body(&text);
        if updates_tags {
            assert!(plan.contains("~ mock.test.resource e"), "{name}: {plan}");
            let details = plan
                .split_once("~ mock.test.resource e")
                .unwrap()
                .1
                .split("\n\n")
                .next()
                .unwrap();
            assert!(
                details.contains("~ a: 'alpha-id' → r.identifier"),
                "{name}: {plan}"
            );
            assert!(!details.contains("comment:"), "{name}: {plan}");
        } else {
            assert!(!plan.contains("mock.test.resource e"), "{name}: {plan}");
        }
        scenario.write("operations.log", "");
        let applied = scenario.command(&["apply", ".", "--auto-approve", "--lock=false"], &[]);
        assert_eq!(
            applied.status.code(),
            Some(0),
            "{name}: {}\n{}",
            String::from_utf8_lossy(&applied.stdout),
            String::from_utf8_lossy(&applied.stderr),
        );
        let log = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
        let mutations = log
            .lines()
            .filter(|line| {
                line.starts_with("create ")
                    || line.starts_with("update ")
                    || line.starts_with("delete ")
            })
            .filter(|line| line.ends_with(" test.resource.e"))
            .collect::<Vec<_>>();
        assert_eq!(
            mutations,
            if updates_tags {
                vec!["update test.resource.e"]
            } else {
                vec![]
            },
            "{name}: {log}",
        );
        if updates_tags {
            let settled: Value =
                serde_json::from_str(&scenario.ok(&["plan", ".", "--json"])).unwrap();
            assert_eq!(settled["plan"]["effects"], json!([]), "{name}: {settled:#}");
        }
    }
}

#[test]
fn two_producers_create_only_converges_in_one_apply() {
    let main = r#"let r = mock.test.resource { name = "alpha" }
let r2 = mock.test.resource { name = "alpha-2" }
let d = mock.test.resource { name = "d" comment = "${r.identifier}/${r2.identifier}" }
let e = mock.test.resource { name = d.comment }
"#;
    let scenario = Scenario::new(main, "", None);
    scenario.write("main.crn", &main.replace("alpha", "beta"));
    let plan = scenario.ok(&["plan", "."]);
    assert!(plan.contains("-/+ mock.test.resource e"), "{plan}");
    scenario.ok(&["apply", ".", "--auto-approve", "--lock=false"]);
    scenario.assert_converged();
}
