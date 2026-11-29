use std::path::Path;
use std::process::Command;

fn command(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(root)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .args(args)
        .output()
        .unwrap()
}

fn fixture() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir(root.join("mod")).unwrap();
    for (name, contents) in [
        ("providers.crn", "provider mock {}\n"),
        (
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        ),
        (
            "main.crn",
            "let m = use { source = './mod' }\nlet mi = m { value = 'q' }\n",
        ),
        ("mod/arguments.crn", "arguments { value: String }\n"),
        ("mod/main.crn", ""),
    ] {
        std::fs::write(root.join(name), contents).unwrap();
    }
    let init = command(root, &["init", "."]);
    assert!(init.status.success(), "{init:?}");
    directory
}

fn errors(root: &Path) -> Vec<serde_json::Value> {
    let output = command(root, &["validate", ".", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)));
    let errors = match report.get("errors") {
        Some(serde_json::Value::Array(errors)) => errors.clone(),
        None | Some(serde_json::Value::Null) if output.status.success() => Vec::new(),
        _ => panic!("unexpected validation report: {report}; {output:?}"),
    };
    assert_eq!(output.status.success(), errors.is_empty(), "{report}");
    errors
}

#[test]
fn fn_body_dot_rejected_helper_in_omitted_default_has_one_owner() {
    let directory = fixture();
    let root = directory.path();
    let declarations = "let children = for (i, item) in ['a'] { mock.test.resource { name = item } }\nfn bad(): String { children.a.name }\nfn pick(value: String = bad()): String { value }\n";
    std::fs::write(
        root.join("mod/main.crn"),
        format!("{declarations}let r = mock.test.resource {{ name = pick() }}\n"),
    )
    .unwrap();
    let actual = errors(root);
    assert_eq!(actual.len(), 1, "{actual:#?}");
    assert_eq!(
        actual[0]["message"],
        "cannot apply access .a to list(mock.test.resource)"
    );
    assert_eq!(actual[0]["location"]["file"], "mod/main.crn");
    assert_eq!(actual[0]["location"]["range"]["start"]["line"], 2);
    assert_eq!(actual[0]["location"]["range"]["start"]["column"], 20);

    std::fs::write(
        root.join("mod/main.crn"),
        format!("{declarations}let r = mock.test.resource {{ name = pick('provided') }}\n"),
    )
    .unwrap();
    assert!(
        errors(root).is_empty(),
        "an explicit argument keeps the body dormant"
    );
}

#[test]
fn fn_body_dot_module_scope_failure_keeps_unrelated_admission_error() {
    let directory = fixture();
    let root = directory.path();
    let declarations = "let children = for k, v in ({ a = 'x' }) { mock.test.resource { name = v } }\nfn pick(): String { children.zzz.name }\n";
    std::fs::write(root.join("mod/main.crn"), declarations).unwrap();
    std::fs::write(
        root.join("mod/independent.crn"),
        "let source = mock.test.resource { name = 'source' }\nlet independent = mock.test.resource { name = source.no_such_attribute }\n",
    )
    .unwrap();
    let baseline = errors(root);
    assert!(
        !baseline.is_empty(),
        "the independent error must be exercised"
    );

    std::fs::write(
        root.join("mod/main.crn"),
        format!("{declarations}let r = mock.test.resource {{ name = pick() }}\n"),
    )
    .unwrap();
    let actual = errors(root);
    let scope = |error: &serde_json::Value| {
        error["message"]
            .as_str()
            .unwrap()
            .starts_with("Undefined identifier `children.zzz`")
    };
    assert_eq!(
        actual.iter().filter(|error| scope(error)).count(),
        1,
        "{actual:#?}"
    );
    assert_eq!(
        actual
            .into_iter()
            .filter(|error| !scope(error))
            .collect::<Vec<_>>(),
        baseline,
        "a body scope failure must preserve every independent admission finding"
    );
}
