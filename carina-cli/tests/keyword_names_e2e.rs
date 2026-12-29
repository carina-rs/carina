use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use carina_core::formatter::{FormatConfig, format};

struct Project {
    directory: tempfile::TempDir,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

impl Project {
    fn new() -> Self {
        let mut project = Self {
            directory: tempfile::tempdir().unwrap(),
            files: BTreeMap::new(),
        };
        for (name, source) in [
            (
                "main.crn",
                "let m = use { source = './m' }\nlet child = m {}\n",
            ),
            ("exports.crn", "exports { result = 'x' }\n"),
            ("providers.crn", "provider mock {}\n"),
            ("m/main.crn", "attributes { value = 'x' }\n"),
        ] {
            // Unrelated files are canonical so a failed fmt cannot change them.
            let canonical = format(source, &FormatConfig::default()).unwrap();
            project.write(name, &canonical);
        }
        project
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn write(&mut self, name: &str, source: &str) {
        let path = self.root().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
        self.files
            .insert(PathBuf::from(name), source.as_bytes().to_vec());
    }

    fn collect_changes(&self, case: &str, failures: &mut Vec<String>) {
        for (name, expected) in &self.files {
            let actual = fs::read(self.root().join(name)).unwrap();
            if &actual != expected {
                failures.push(format!(
                    "{case}: {} changed\nbefore: {:?}\nafter: {:?}",
                    name.display(),
                    String::from_utf8_lossy(expected),
                    String::from_utf8_lossy(&actual),
                ));
            }
        }
    }
}

fn run(project: &Project, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project.root())
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .args(args)
        .output()
        .expect("run carina")
}

fn context(case: &str, args: &[&str], output: &Output) -> String {
    format!(
        "{case}: carina {}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

#[test]
fn keyword_names_fail_validate_and_fmt_without_changing_any_file() {
    let mut failures = Vec::new();
    for (case, file, source, word) in [
        ("main binding", "main.crn", "let let = 'x'\n", "let"),
        (
            "use binding before exports block",
            "main.crn",
            "let exports = use { source = './m' }\nexports { a = 'x' }\n",
            "exports",
        ),
        (
            "sibling binding",
            "exports.crn",
            "let let = 'x'\nexports { result = 'x' }\n",
            "let",
        ),
        (
            "module binding",
            "m/main.crn",
            "let let = 'x'\nattributes { value = 'x' }\n",
            "let",
        ),
    ] {
        // Each command gets the original bytes even if another command corrupts its copy.
        for args in [
            &["validate", "."][..],
            &["fmt", "."][..],
            &["fmt", "--check", "."][..],
        ] {
            let mut project = Project::new();
            project.write(file, source);
            let actual_args = if file.starts_with("m/") && args[0] == "fmt" {
                // Formatting traverses modules only when explicitly recursive.
                let mut recursive = args.to_vec();
                recursive.insert(1, "--recursive");
                recursive
            } else {
                args.to_vec()
            };
            let output = run(&project, &actual_args);
            let message = format!("`{word}` is a keyword and cannot be used as a name");
            let stderr = String::from_utf8_lossy(&output.stderr);
            if output.status.success() || !stderr.contains(&message) || !stderr.contains(file) {
                failures.push(format!(
                    "{}\nexpected failure for {file} with {message:?}",
                    context(case, &actual_args, &output),
                ));
            }
            project.collect_changes(&context(case, &actual_args, &output), &mut failures);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn struct_named_struct_field_survives_fmt_and_keeps_validation_result() {
    let mut project = Project::new();
    project.write(
        "m/arguments.crn",
        "arguments { cfg: struct { struct: String } = { struct = 'x' } }\n",
    );
    project.write(
        "m/main.crn",
        &format(
            "attributes { value = cfg.struct }\n",
            &FormatConfig::default(),
        )
        .unwrap(),
    );
    let before = run(&project, &["validate", "."]);
    let formatted = run(&project, &["fmt", "--recursive", "."]);
    let after = run(&project, &["validate", "."]);
    let source = std::str::from_utf8(&project.files[Path::new("m/arguments.crn")]).unwrap();
    let actual = fs::read_to_string(project.root().join("m/arguments.crn")).unwrap();
    let compact = |text: &str| {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    let mut failures = Vec::new();
    for (args, output) in [
        (&["validate", "."][..], &before),
        (&["fmt", "--recursive", "."][..], &formatted),
        (&["validate", "."][..], &after),
    ] {
        if !output.status.success() {
            failures.push(context("struct field", args, output));
        }
    }
    if before.status.code() != after.status.code()
        || before.stdout != after.stdout
        || before.stderr != after.stderr
    {
        failures.push(format!(
            "validation changed after formatting\nbefore:\n{}\nafter:\n{}",
            context("struct field", &["validate", "."], &before),
            context("struct field", &["validate", "."], &after),
        ));
    }
    if compact(source) != compact(&actual) {
        failures.push(format!(
            "struct field changed\nbefore: {source:?}\nafter: {actual:?}"
        ));
    }
    let before_second: BTreeMap<_, _> = project
        .files
        .keys()
        .map(|name| (name.clone(), fs::read(project.root().join(name)).unwrap()))
        .collect();
    let second = run(&project, &["fmt", "--recursive", "."]);
    if !second.status.success() {
        failures.push(context(
            "second format",
            &["fmt", "--recursive", "."],
            &second,
        ));
    }
    project.files = before_second;
    project.collect_changes("second format", &mut failures);
    let checked = run(&project, &["fmt", "--recursive", "--check", "."]);
    if !checked.status.success() {
        failures.push(context(
            "struct field",
            &["fmt", "--recursive", "--check", "."],
            &checked,
        ));
    }
    project.collect_changes("format check", &mut failures);
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
