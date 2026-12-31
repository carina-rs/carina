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
fn fmt_preserves_heredocs_in_a_multifile_directory() {
    let fixture = tempfile::tempdir().unwrap();
    let files = [
        (
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        ),
        ("providers.crn", "provider mock {}\n"),
        (
            "main.crn",
            "let xs=[<<EOT\nline1\nline2\nEOT\n,'b']\nlet r=mock.test.resource{name=upper(<<EOT\nline1\nline2\nEOT\n)}\nlet body=<<EOT\nbody text\nEOT\n",
        ),
        (
            "exports.crn",
            "exports { xs=xs resource=r.name body=body }\n",
        ),
        (
            "comment.crn",
            "let comment_body = /* see http://a.b */\n<<E\none\ntwo\nE\n",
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
            "let xs = [\n  <<EOT\nline1\nline2\nEOT\n  ,\n  'b',\n]\n\nlet r = mock.test.resource {\n  name = upper(<<EOT\nline1\nline2\nEOT\n  )\n}\n\nlet body = <<EOT\nbody text\nEOT\n",
        ),
        (
            "exports.crn",
            "exports {\n  xs       = xs\n  resource = r.name\n  body     = body\n}\n",
        ),
        (
            "comment.crn",
            "let comment_body = /* see http://a.b */\n  <<E\none\ntwo\nE\n",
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
