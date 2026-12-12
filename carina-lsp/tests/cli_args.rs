use std::process::{Command, Output, Stdio};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina-lsp"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("carina-lsp should run")
}

#[test]
fn version_prints_shared_version() {
    let output = run(&["--version"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        format!("carina-lsp {}\n", env!("CARINA_VERSION_STRING")).as_bytes()
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn help_prints_usage() {
    let output = run(&["--help"]);

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).expect("help should be UTF-8");
    assert!(stdout.contains("Usage"));
    assert!(stdout.contains("--version"));
    assert!(stdout.contains("carina-lsp [--version | --help]"));
    assert!(stdout.contains("stdin/stdout"));
    assert!(output.stderr.is_empty());
}

#[test]
fn unknown_argument_is_rejected() {
    for arg in ["--bogus", "extra", "-h", "-V", "--"] {
        let output = run(&[arg]);

        assert_eq!(output.status.code(), Some(2), "argument: {arg}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).expect("error should be UTF-8");
        assert!(stderr.contains(arg));
        assert!(stderr.contains("--help"));
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_is_rejected() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let output = Command::new(env!("CARGO_BIN_EXE_carina-lsp"))
        .arg(OsStr::from_bytes(b"\xff"))
        .stdin(Stdio::null())
        .output()
        .expect("carina-lsp should run");

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("error should be UTF-8");
    assert!(stderr.contains("unexpected argument"));
    assert!(stderr.contains("--help"));
}

#[test]
fn extra_argument_is_rejected() {
    for args in [
        ["--version", "extra"],
        ["--help", "extra"],
        ["--version", "--help"],
        ["--help", "--version"],
        ["--version", "--version"],
        ["--help", "--help"],
    ] {
        let output = run(&args);

        assert_eq!(output.status.code(), Some(2), "arguments: {args:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).expect("error should be UTF-8");
        assert!(stderr.contains(args[1]));
        assert!(stderr.contains("--help"));
    }
}

#[test]
fn no_arguments_with_closed_stdin_exits_cleanly() {
    let output = run(&[]);

    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
}
