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
fn fmt_preserves_discard_bindings_in_a_multifile_directory() {
    let fixture = tempfile::tempdir().unwrap();
    fs::create_dir(fixture.path().join("net")).unwrap();
    let files = [
        (
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        ),
        ("providers.crn", "provider mock {}\n"),
        (
            "main.crn",
            "let   _='x'\nlet  _=mock.test.resource{name='r'}\nlet _=read mock.iam.Roles{name_regex='x'}\n",
        ),
        (
            "modules.crn",
            "let net=use{source='./net'}\nlet   _=net{name='n'}\nlet _=use{source='./net'}\n",
        ),
        ("net/arguments.crn", "arguments {\n  name: String\n}\n"),
        ("net/main.crn", "mock.test.resource {\n  name = name\n}\n"),
    ];
    for (name, source) in &files {
        fs::write(fixture.path().join(name), source).unwrap();
    }

    run(fixture.path(), &["validate", "."]);
    let output = run(fixture.path(), &["fmt", "."]);
    for (name, expected) in [
        (
            "main.crn",
            "let _ = 'x'\n\nlet _ = mock.test.resource {\n  name = 'r'\n}\n\nlet _ = read mock.iam.Roles {\n  name_regex = 'x'\n}\n",
        ),
        (
            "modules.crn",
            "let net = use {\n  source = './net'\n}\n\nlet _ = net {\n  name = 'n'\n}\n\nlet _ = use {\n  source = './net'\n}\n",
        ),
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
