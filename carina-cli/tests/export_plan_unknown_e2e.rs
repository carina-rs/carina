use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn run(project: &Path, args: &[&str], input: &str) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    command
        .current_dir(project)
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CARINA_MOCK_STATE_FILE")
        .args(args);
    let mock_state = project.join("mock-provider-state.json");
    if mock_state.exists() {
        command.env("CARINA_MOCK_STATE_FILE", mock_state);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run carina");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("wait for carina");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "carina {args:?} failed:\n{text}");
    text
}

fn write_file(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).expect("create fixture directory");
    fs::write(path, contents).expect("write fixture file");
}

fn assert_export_changes(text: &str, expected: &[&str]) {
    let mut names = BTreeSet::new();
    if let Some((_, exports)) = text.split_once("Exports:") {
        for line in exports.lines().skip_while(|line| line.trim().is_empty()) {
            let Some((sigil, row)) = line.trim().split_once(' ') else {
                break;
            };
            if !matches!(sigil, "+" | "~" | "-") {
                break;
            }
            names.insert(row.split([':', ' ', '=']).next().unwrap());
        }
    }
    assert_eq!(names, expected.iter().copied().collect(), "{text}");
    let counts: Vec<_> = text
        .match_indices(" export change(s)")
        .map(|(index, _)| {
            text[..index]
                .split_whitespace()
                .last()
                .unwrap()
                .parse::<usize>()
                .unwrap()
        })
        .collect();
    assert_eq!(
        counts,
        if expected.is_empty() {
            vec![]
        } else {
            vec![expected.len()]
        },
        "{text}"
    );
}

#[test]
fn plan_and_apply_preview_list_exports_that_depend_on_unavailable_attributes() {
    struct Case {
        name: &'static str,
        main: &'static str,
        exports: &'static str,
        edits: &'static [(&'static str, &'static str, &'static str)],
        listed: &'static [&'static str],
        persisted: serde_json::Value,
    }
    let cases = [
        Case {
            name: "replacement",
            main: r#"let r = mock.test.resource { name = "alpha" comment = "same" }
let a = r.identifier
let b = a
let d = mock.test.resource { name = "d" comment = r.identifier }
"#,
            exports: r#"exports {
  direct: String = r.identifier
  alias: String = b
  list: list(String) = ["fixed", r.identifier]
  map: map(String) = { fixed = "f", id = r.identifier }
  interpolation: String = "id/${r.identifier}"
  dependent: String = d.comment
  dependent_list: list(String) = ["fixed", d.comment]
  constant: String = "const"
  authored: String = r.comment
  name: String = r.name
}
"#,
            edits: &[("main.crn", "alpha", "beta")],
            listed: &[
                "direct",
                "alias",
                "list",
                "map",
                "interpolation",
                "dependent",
                "dependent_list",
                "name",
            ],
            persisted: serde_json::json!({
                "direct": "beta-id", "alias": "beta-id", "list": ["fixed", "beta-id"],
                "map": { "fixed": "f", "id": "beta-id" }, "interpolation": "id/beta-id",
                "dependent": "beta-id", "dependent_list": ["fixed", "beta-id"],
                "constant": "const", "authored": "same", "name": "beta",
            }),
        },
        Case {
            name: "two_hop",
            main: r#"let r = mock.test.resource { name = "alpha" }
let d = mock.test.resource { name = "d" comment = r.identifier }
let e = mock.test.resource { name = "e" comment = d.comment }
"#,
            exports: r#"exports {
  one: String = d.comment
  two: String = e.comment
}
"#,
            edits: &[("main.crn", "alpha", "beta")],
            listed: &["one", "two"],
            persisted: serde_json::json!({ "one": "beta-id", "two": "beta-id" }),
        },
        Case {
            name: "new_resource",
            main: "let r = mock.test.resource { name = 'alpha' }\n",
            exports: "exports { x: String = r.identifier }\n",
            edits: &[
                (
                    "main.crn",
                    "let r = mock.test.resource { name = 'alpha' }",
                    "let r = mock.test.resource { name = 'alpha' }\nlet r2 = mock.test.resource { name = 'beta' }",
                ),
                ("exports.crn", "r.identifier", "r2.identifier"),
            ],
            listed: &["x"],
            persisted: serde_json::json!({ "x": "beta-id" }),
        },
        Case {
            name: "created_reader_of_replaced",
            main: "let r = mock.test.resource { name = \"alpha\" }\n",
            exports: "exports { keep: String = \"const\" }\n",
            edits: &[
                (
                    "main.crn",
                    "let r = mock.test.resource { name = \"alpha\" }",
                    "let r = mock.test.resource { name = \"beta\" }\nlet n = mock.test.resource { name = \"n\" comment = r.identifier }",
                ),
                (
                    "exports.crn",
                    "keep: String = \"const\"",
                    "keep: String = \"const\"\n b: String = n.comment",
                ),
            ],
            listed: &["b"],
            persisted: serde_json::json!({ "keep": "const", "b": "beta-id" }),
        },
        Case {
            name: "coalesce",
            main: "let r = mock.test.resource { name = 'alpha' }\n",
            exports: "exports { x: String = r.identifier ?? \"none\" }\n",
            edits: &[("main.crn", "alpha", "beta")],
            listed: &["x"],
            persisted: serde_json::json!({ "x": "beta-id" }),
        },
        Case {
            name: "data_source",
            main: "let r = mock.test.resource { name = 'alpha' }\nlet q = read mock.iam.Roles { name_regex = r.identifier }\n",
            exports: "exports { x: String = q.names[0] }\n",
            edits: &[("main.crn", "alpha", "beta")],
            listed: &["x"],
            persisted: serde_json::json!({ "x": "beta-id" }),
        },
        Case {
            name: "module",
            main: "let m = use { source = './m' }\nlet i = m { n = 'alpha' }\n",
            exports: "exports { x: String = i.id }\n",
            edits: &[("main.crn", "alpha", "beta")],
            listed: &["x"],
            persisted: serde_json::json!({ "x": "beta-id" }),
        },
        Case {
            name: "list_children",
            main: "let rs = for (_, n) in [\"a\", \"b\"] { mock.test.resource { name = n } }\n",
            exports: r#"exports {
  x: String = rs[1].identifier
  retained: String = rs[0].identifier
  combined: list(String) = [rs[0].identifier, rs[1].identifier]
}
"#,
            edits: &[("main.crn", "\"b\"", "\"c\"")],
            listed: &["x", "combined"],
            persisted: serde_json::json!({ "x": "c-id", "retained": "a-id", "combined": ["a-id", "c-id"] }),
        },
        Case {
            name: "map_children",
            main: "let mp = { p = \"a\", q = \"b\" }\nlet rs = for _, n in mp { mock.test.resource { name = n } }\n",
            exports: "exports { x: String = rs[\"q\"].identifier }\n",
            edits: &[("main.crn", "\"b\"", "\"c\"")],
            listed: &["x"],
            persisted: serde_json::json!({ "x": "c-id" }),
        },
        Case {
            name: "wait_alias",
            main: "let r = mock.test.resource { name = 'alpha' }\nlet w = wait r { until = r.name == 'alpha' }\n",
            exports: "exports { x: String = w.identifier }\n",
            edits: &[("main.crn", "alpha", "beta")],
            listed: &["x"],
            persisted: serde_json::json!({ "x": "beta-id" }),
        },
        Case {
            name: "update",
            main: "let r = mock.test.resource { name = 'alpha' comment = 'old' }\n",
            exports: "exports { name: String = r.name\n id: String = r.identifier\n comment: String = r.comment }\n",
            edits: &[("main.crn", "old", "new")],
            listed: &["comment"],
            persisted: serde_json::json!({ "name": "alpha", "id": "alpha-id", "comment": "new" }),
        },
        Case {
            name: "ignored_update",
            main: "let r = mock.test.resource { name = 'alpha' comment = 'old' tags = { revision = 'old' } directives { ignore_changes = [comment] } }\n",
            exports: "exports { x: String = r.comment }\n",
            edits: &[("main.crn", "old", "new")],
            listed: &[],
            persisted: serde_json::json!({ "x": "old" }),
        },
    ];
    for case in cases {
        let fixture = tempfile::tempdir().expect("tempdir");
        let project = fixture.path();
        write_file(
            project,
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        write_file(project, "providers.crn", "provider mock {}\n");
        write_file(project, "main.crn", case.main);
        write_file(project, "exports.crn", case.exports);
        if case.name == "module" {
            write_file(
                project,
                "m/main.crn",
                "arguments { n: String }\nlet r = mock.test.resource { name = n }\nattributes { id: String = r.identifier }\n",
            );
        }
        if case.name == "data_source" {
            write_file(
                project,
                "mock-provider-state.json",
                r#"{"version":3,"states":{},"data_sources":{"iam.Roles.q":{"names_from_name_regex":true}}}"#,
            );
        }
        run(project, &["init", "."], "");
        run(
            project,
            &["apply", ".", "--auto-approve", "--lock=false"],
            "",
        );
        for &(file, from, to) in case.edits {
            let contents = fs::read_to_string(project.join(file)).expect("read fixture file");
            write_file(project, file, &contents.replace(from, to));
        }
        let plan = run(project, &["plan", "."], "");
        let preview = run(project, &["apply", ".", "--lock=false"], "no\n");
        for text in [&plan, &preview] {
            assert_export_changes(text, case.listed);
            if case.name == "ignored_update" {
                assert!(
                    text.contains("Plan: 0 to add, 1 to change, 0 to destroy."),
                    "{text}"
                );
            }
        }
        run(
            project,
            &["apply", ".", "--auto-approve", "--lock=false"],
            "",
        );
        let state: serde_json::Value = serde_json::from_slice(
            &fs::read(project.join("carina.state.json")).expect("read state"),
        )
        .expect("valid state JSON");
        assert_eq!(state["exports"], case.persisted, "{}", case.name);
    }
}
