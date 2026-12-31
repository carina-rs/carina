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
    let stderr = String::from_utf8_lossy(&output.stderr);
    let context = format!(
        "carina {}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        stderr,
    );
    assert!(!output.status.success(), "{context}");
    assert!(stderr.contains("main.crn"), "{context}");
    context
}

#[test]
fn fmt_preserves_a_syntax_error_in_a_multifile_directory() {
    let fixture = tempfile::tempdir().unwrap();
    let main = "fn f(input String) { 'x' }\n";
    for (name, source) in [
        ("main.crn", main),
        ("exports.crn", "exports { value: String = 'x' }\n"),
        ("providers.crn", "provider mock {}\n"),
        (
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        ),
    ] {
        fs::write(fixture.path().join(name), source).unwrap();
    }

    for args in [
        &["validate", "."][..],
        &["fmt", "."][..],
        &["fmt", "--check", "."][..],
        &["fmt", "--diff", "."][..],
    ] {
        let context = run(fixture.path(), args);
        assert_eq!(
            fs::read(fixture.path().join("main.crn")).unwrap(),
            main.as_bytes(),
            "main.crn changed\n{context}"
        );
    }
}
