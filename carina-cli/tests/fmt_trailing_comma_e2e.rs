use std::fs;
use std::path::Path;
use std::process::Command;

fn run(project: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .args(args)
        .output()
        .expect("run carina");
    let context = format!(
        "carina {}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.status.success(), "{context}");
    context
}

#[test]
fn fmt_preserves_body_result_list_commas_in_a_multifile_directory() {
    let fixture = tempfile::tempdir().unwrap();
    let files = [
        (
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        ),
        ("providers.crn", "provider mock {}\n"),
        (
            "main.crn",
            "let from_fn=f([2])\nlet from_if=if true {\nlet b=from_fn\n[1,]\n} else { [0] }\n",
        ),
        ("functions.crn", "fn f(xs) {\n  let b=xs\n  [1,]\n}\n"),
        (
            "exports.crn",
            "exports {\nfunction_result: list(Int) = from_fn\nbranch_result: list(Int) = from_if\n}\n",
        ),
    ];
    for (name, source) in &files {
        fs::write(fixture.path().join(name), source).unwrap();
    }

    run(fixture.path(), &["validate", "."]);
    let output = run(fixture.path(), &["fmt", "."]);
    for (name, expected) in [
        (
            "main.crn",
            "let from_fn = f([2])\n\nlet from_if = if true {\n  let b = from_fn\n  [1,]\n} else {\n  [0]\n}\n",
        ),
        ("functions.crn", "fn f(xs) {\n  let b = xs\n  [1,]\n}\n"),
    ] {
        assert_eq!(
            fs::read_to_string(fixture.path().join(name)).unwrap(),
            expected,
            "{name}\n{output}"
        );
    }
    run(fixture.path(), &["validate", "."]);

    let before: Vec<_> = files
        .iter()
        .map(|(name, _)| (*name, fs::read(fixture.path().join(name)).unwrap()))
        .collect();
    let output = run(fixture.path(), &["fmt", "."]);
    for (name, contents) in before {
        assert_eq!(
            fs::read(fixture.path().join(name)).unwrap(),
            contents,
            "{name} changed on the second formatting pass\n{output}"
        );
    }
    run(fixture.path(), &["fmt", "--check", "."]);
}
