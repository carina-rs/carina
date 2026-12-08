//! All upstream graph consumers use directory metadata without transitive state I/O.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn project(&self, name: &str, edges: &[(&str, &str)]) -> PathBuf {
        let dir = self.root().join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(
            dir.join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .unwrap();
        fs::write(
            dir.join("main.crn"),
            "mock.test.resource { name = 'test' }\nexports { n: String = 'x' }\n",
        )
        .unwrap();
        for (binding, source) in edges {
            fs::write(
                dir.join(format!("up_{binding}.crn")),
                format!("let {binding} = upstream_state {{ source = '{source}' }}\n"),
            )
            .unwrap();
        }
        dir
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.root())
            .args(args)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.root().join("mock-state.json"),
            )
            .env(
                "CARINA_MOCK_OP_LOG",
                self.root().join("mock-operations.log"),
            )
            .output()
            .unwrap()
    }

    fn cycle(&self) {
        self.project("cyc/x", &[("y", "../y")]);
        self.project("cyc/y", &[("z", "../z")]);
        self.project("cyc/z", &[("x", "../x")]);
    }

    fn saved_upstream_plan(&self, has_changes: bool) {
        self.project("up", &[]);
        let down = self.project("down", &[("up", "../up")]);
        fs::write(
            down.join("main.crn"),
            if has_changes {
                "mock.test.resource { name = 'down' }\nexports { n: String = up.n }\n"
            } else {
                "exports { n: String = up.n }\n"
            },
        )
        .unwrap();
        for args in [
            vec!["init", "up"],
            vec!["apply", "up", "--auto-approve"],
            vec!["init", "down"],
            vec!["plan", "down", "--out", "down/p.json"],
        ] {
            let output = self.run(&args);
            assert!(output.status.success(), "{}", text(&output));
        }
    }

    fn assert_deps_error(&self, args: &[&str], messages: &[&str]) {
        let output = self.run(args);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert!(output.stdout.is_empty(), "{}", text(&output));
        let stderr = String::from_utf8_lossy(&output.stderr);
        for message in messages {
            assert_eq!(stderr.matches(message).count(), 1, "{stderr}");
        }
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn rows(output: &Output) -> Vec<Value> {
    assert!(output.status.success(), "{}", text(output));
    assert!(output.stderr.is_empty(), "{}", text(output));
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn deps_chain_diamond_and_argument_order() {
    let f = Fixture::new();
    f.project("chain/a", &[]);
    f.project("chain/b", &[("a", "../a")]);
    f.project("chain/c", &[("b", "../b")]);
    f.project("chain/d", &[("c", "../c"), ("b", "../b")]);
    assert_eq!(
        rows(&f.run(&["deps", "chain/c", "chain/d", "chain/a", "--json"])),
        vec![
            json!({"directory":"chain/c","upstreams":[{"binding":"b","source":"chain/b"}]}),
            json!({"directory":"chain/d","upstreams":[{"binding":"b","source":"chain/b"},{"binding":"c","source":"chain/c"}]}),
            json!({"directory":"chain/a","upstreams":[]}),
        ]
    );
    assert!(!f.root().join("mock-operations.log").exists());
    assert!(!f.root().join("chain/a/carina.state.json").exists());
}

#[test]
fn deps_absolute_sources_and_normalized_paths() {
    let f = Fixture::new();
    let a = f.project("chain/a", &[]);
    f.project("chain/c", &[("a", a.to_str().unwrap())]);
    assert_eq!(
        rows(&f.run(&["deps", "chain/./c/../c", "--json"])),
        vec![json!({"directory":"chain/c","upstreams":[{"binding":"a","source":"chain/a"}]})]
    );
}

#[test]
fn deps_source_outside_cwd_is_absolute() {
    let f = Fixture::new();
    let outside = Fixture::new();
    let a = outside.project("a", &[]);
    f.project("c", &[("a", a.to_str().unwrap())]);
    #[expect(
        clippy::disallowed_methods,
        reason = "Use the filesystem as an independent oracle for the absolute JSON path"
    )]
    let canonical_a = a.canonicalize().unwrap();
    assert_eq!(
        rows(&f.run(&["deps", "c", "--json"])),
        vec![
            json!({"directory":"c","upstreams":[{"binding":"a","source":canonical_a.to_str().unwrap()}]})
        ]
    );
}

#[cfg(unix)]
#[test]
fn deps_symlink_source_prints_real_directory() {
    let f = Fixture::new();
    let a = f.project("real/a", &[]);
    std::os::unix::fs::symlink(a, f.root().join("alias")).unwrap();
    f.project("c", &[("a", "../alias")]);
    assert_eq!(
        rows(&f.run(&["deps", "c", "--json"])),
        vec![json!({"directory":"c","upstreams":[{"binding":"a","source":"real/a"}]})]
    );
}

#[test]
fn deps_two_bindings_keep_the_same_source() {
    let f = Fixture::new();
    f.project("a", &[]);
    f.project("c", &[("second", "../a"), ("first", "../a")]);
    assert_eq!(
        rows(&f.run(&["deps", "c", "--json"])),
        vec![
            json!({"directory":"c","upstreams":[{"binding":"first","source":"a"},{"binding":"second","source":"a"}]})
        ]
    );
}

#[test]
fn deps_module_directory_has_no_upstreams() {
    let f = Fixture::new();
    let module = f.root().join("module");
    fs::create_dir(&module).unwrap();
    fs::write(module.join("arguments.crn"), "arguments { name: String }\n").unwrap();
    fs::write(
        module.join("main.crn"),
        "mock.test.resource { name = name }\n",
    )
    .unwrap();
    assert_eq!(
        rows(&f.run(&["deps", "module", "--json"])),
        vec![json!({"directory":"module","upstreams":[]})]
    );
}

#[test]
fn deps_duplicate_canonical_argument_is_rejected() {
    let f = Fixture::new();
    f.project("chain/c", &[]);
    f.assert_deps_error(
        &["deps", "chain/c", "chain/./c", "--json"],
        &["directory 'chain/c' given more than once"],
    );
}

#[cfg(unix)]
#[test]
fn deps_duplicate_symlink_argument_is_rejected() {
    let f = Fixture::new();
    let c = f.project("chain/c", &[]);
    std::os::unix::fs::symlink(c, f.root().join("alias")).unwrap();
    f.assert_deps_error(
        &["deps", "chain/c", "alias", "--json"],
        &["directory 'chain/c' given more than once"],
    );
}

#[test]
fn deps_non_carina_directory_keeps_loader_message() {
    let f = Fixture::new();
    fs::create_dir(f.root().join("empty")).unwrap();
    f.assert_deps_error(
        &["deps", "empty", "--json"],
        &["No .crn files found in empty"],
    );
}

#[test]
fn deps_missing_direct_and_transitive_sources() {
    let f = Fixture::new();
    f.project("miss/m", &[("nope", "../nope")]);
    f.project("down", &[("m", "../miss/m")]);
    for directory in ["miss/m", "down"] {
        f.assert_deps_error(
            &["deps", directory, "--json"],
            &["upstream_state 'nope' in miss/m: source '../nope' does not exist"],
        );
    }
}

#[test]
fn deps_non_directory_and_url_sources_are_missing() {
    let f = Fixture::new();
    fs::write(f.root().join("file"), "not a directory").unwrap();
    for (source, message) in [
        (
            "../file",
            "upstream_state 'nope' in m: source '../file' does not exist",
        ),
        (
            "s3://bucket/key",
            "upstream_state 'nope' in m: source 's3://bucket/key' does not exist",
        ),
    ] {
        f.project("m", &[("nope", source)]);
        f.assert_deps_error(&["deps", "m", "--json"], &[message]);
    }
}

#[test]
fn deps_cycle_excludes_lead_in() {
    let f = Fixture::new();
    f.cycle();
    f.project("tcyc/d", &[("x", "../../cyc/x")]);
    f.assert_deps_error(
        &["deps", "tcyc/d", "--json"],
        &["upstream_state cycle: cyc/x → cyc/y → cyc/z → cyc/x"],
    );
}

#[test]
fn deps_self_edge() {
    let f = Fixture::new();
    f.project("self/s", &[("me", ".")]);
    f.assert_deps_error(
        &["deps", "self/s", "--json"],
        &["upstream_state cycle: self/s → self/s"],
    );
}

#[cfg(unix)]
#[test]
fn deps_symlink_cycle_uses_canonical_identity() {
    let f = Fixture::new();
    let s = f.project("self/s", &[("me", "../../alias")]);
    std::os::unix::fs::symlink(s, f.root().join("alias")).unwrap();
    f.assert_deps_error(
        &["deps", "self/s", "--json"],
        &["upstream_state cycle: self/s → self/s"],
    );
}

#[test]
fn deps_all_arguments_and_errors_are_collected_before_output() {
    let f = Fixture::new();
    f.project("ok", &[]);
    f.project("miss/m", &[("nope", "../nope")]);
    f.project("self/s", &[("me", ".")]);
    f.assert_deps_error(
        &["deps", "ok", "miss/m", "self/s", "--json"],
        &[
            "upstream_state 'nope' in miss/m: source '../nope' does not exist",
            "upstream_state cycle: self/s → self/s",
        ],
    );
}

#[test]
fn deps_metadata_needs_no_provider_or_backend_values() {
    let f = Fixture::new();
    let a = f.project("a", &[]);
    fs::write(
        a.join("providers.crn"),
        "provider unavailable { source = 'file:///missing/provider.wasm' }\n",
    )
    .unwrap();
    fs::write(
        a.join("backend.crn"),
        "backend local { path = env('DEPS_UNUSED_BACKEND') }\n",
    )
    .unwrap();
    fs::write(
        a.join("main.crn"),
        "let unused = env('DEPS_UNUSED_VALUE')\n",
    )
    .unwrap();
    f.project("c", &[("a", "../a")]);
    assert_eq!(
        rows(&f.run(&["deps", "c", "a", "--json"])),
        vec![
            json!({"directory":"c","upstreams":[{"binding":"a","source":"a"}]}),
            json!({"directory":"a","upstreams":[]}),
        ]
    );
}

#[test]
fn deps_parse_failure_prevents_all_output() {
    let f = Fixture::new();
    f.project("ok", &[]);
    let broken = f.project("broken", &[]);
    fs::write(broken.join("main.crn"), "let =\n").unwrap();
    f.assert_deps_error(&["deps", "ok", "broken", "--json"], &["broken/main.crn"]);
}

#[test]
fn deps_failed_directory_is_reported_once_in_both_argument_orders() {
    let f = Fixture::new();
    let broken = f.project("broken", &[]);
    fs::write(broken.join("main.crn"), "let =\n").unwrap();
    f.project("down", &[("x", "../broken")]);
    let mut messages = Vec::new();
    for directories in [["broken", "down"], ["down", "broken"]] {
        let output = f.run(&["deps", directories[0], directories[1], "--json"]);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert!(output.stdout.is_empty(), "{}", text(&output));
        let message = String::from_utf8(output.stderr).unwrap();
        assert_eq!(message.matches("broken/main.crn").count(), 1, "{message}");
        messages.push(message);
    }
    assert_eq!(
        messages[0], messages[1],
        "root order must not change a finding"
    );
}

#[cfg(unix)]
#[test]
fn upstream_graph_findings_have_identical_messages_across_commands() {
    for layout in [
        "missing-direct",
        "missing-transitive",
        "cycle",
        "eloop",
        "unparsable-direct",
        "unparsable-transitive",
    ] {
        let f = Fixture::new();
        f.saved_upstream_plan(false);
        let (expected, located) = match layout {
            "missing-direct" => {
                fs::remove_dir_all(f.root().join("up")).unwrap();
                (
                    "upstream_state 'up' in down: source '../up' does not exist".to_owned(),
                    true,
                )
            }
            "missing-transitive" => {
                fs::write(
                    f.root().join("up/up_b.crn"),
                    "let b = upstream_state { source = '../missing' }\n",
                )
                .unwrap();
                (
                    "upstream_state 'b' in up: source '../missing' does not exist".to_owned(),
                    false,
                )
            }
            "cycle" => {
                fs::write(
                    f.root().join("up/up_down.crn"),
                    "let d = upstream_state { source = '../down' }\n",
                )
                .unwrap();
                ("upstream_state cycle: down → up → down".to_owned(), false)
            }
            "eloop" => {
                let up = f.root().join("up");
                fs::remove_dir_all(&up).unwrap();
                std::os::unix::fs::symlink("up", &up).unwrap();
                let reason = fs::metadata(up).unwrap_err();
                (
                    format!("upstream_state 'up' in down: cannot resolve source '../up': {reason}"),
                    true,
                )
            }
            "unparsable-direct" => {
                fs::write(f.root().join("up/main.crn"), "let =\n").unwrap();
                ("upstream_state 'up' in down: up/main.crn:".to_owned(), true)
            }
            "unparsable-transitive" => {
                let broken = f.project("broken", &[]);
                fs::write(broken.join("main.crn"), "let =\n").unwrap();
                fs::write(
                    f.root().join("up/up_b.crn"),
                    "let b = upstream_state { source = '../broken' }\n",
                )
                .unwrap();
                (
                    "upstream_state 'b' in up: broken/main.crn:".to_owned(),
                    false,
                )
            }
            _ => unreachable!(),
        };
        let output = f.run(&["validate", "down", "--json"]);
        assert_eq!(output.status.code(), Some(1), "{layout}: {}", text(&output));
        assert!(output.stderr.is_empty(), "{layout}: {}", text(&output));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let findings = report["errors"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{layout}: {report}");
        let message = findings[0]["message"].as_str().unwrap();
        if layout.starts_with("unparsable") {
            assert!(message.starts_with(&expected), "{layout}: {report}");
            assert_eq!(message.matches("let =").count(), 1, "{layout}: {report}");
        } else {
            assert_eq!(message, expected, "{layout}: {report}");
        }
        let parse_file = match layout {
            "unparsable-direct" => Some("up/main.crn"),
            "unparsable-transitive" => Some("broken/main.crn"),
            _ => None,
        };
        if let Some(file) = parse_file {
            assert_eq!(findings[0]["location"]["file"], file, "{layout}: {report}");
            assert_eq!(
                findings[0]["location"]["range"]["start"]["line"], 1,
                "{layout}: {report}"
            );
        } else if located {
            assert_eq!(
                findings[0]["location"]["file"], "down/up_up.crn",
                "{layout}: {report}"
            );
            assert_eq!(
                findings[0]["location"]["range"]["start"]["line"], 1,
                "{layout}: {report}"
            );
            assert_eq!(
                findings[0]["location"]["range"]["start"]["column"], 36,
                "{layout}: {report}"
            );
        } else {
            assert!(findings[0]["location"].is_null(), "{layout}: {report}");
        }
        for args in [
            vec!["validate", "down"],
            vec!["plan", "down"],
            vec!["apply", "down", "--auto-approve"],
            vec!["apply", "down/p.json"],
            vec!["deps", "down", "--json"],
        ] {
            let output = f.run(&args);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{layout}, {args:?}: {}",
                text(&output)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            let rendered = stderr
                .lines()
                .map(|line| {
                    line.strip_prefix("Error: ")
                        .expect("each diagnostic line has the CLI error prefix")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let prefix = "down/up_up.crn:1:36: ";
            if located && args[0] != "deps" && args != ["apply", "down/p.json"] {
                assert!(
                    rendered.starts_with(prefix),
                    "{layout}, {args:?}: {rendered}"
                );
            }
            assert_eq!(
                rendered.strip_prefix(prefix).unwrap_or(&rendered),
                message,
                "{layout}, {args:?}"
            );
            assert!(
                !text(&output).contains("Do you want to"),
                "{}",
                text(&output)
            );
        }
        assert!(!f.root().join("down/carina.state.json").exists());
    }
}

#[test]
fn deps_multiple_upstream_parse_failures_keep_each_snippet() {
    let f = Fixture::new();
    for name in ["first", "second"] {
        let broken = f.project(name, &[]);
        fs::write(broken.join("main.crn"), "let =\n").unwrap();
    }
    f.project("down", &[("first", "../first"), ("second", "../second")]);
    let output = f.run(&["deps", "down", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(output.stdout.is_empty(), "{}", text(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    for name in ["first", "second"] {
        assert_eq!(
            stderr.matches(&format!("{name}/main.crn")).count(),
            1,
            "{stderr}"
        );
    }
    assert_eq!(stderr.matches("let =").count(), 2, "{stderr}");
    assert_eq!(stderr.matches("^---").count(), 2, "{stderr}");
}

#[test]
fn deps_requires_json_and_at_least_one_directory() {
    let f = Fixture::new();
    f.project("a", &[]);
    for args in [&["deps", "a"][..], &["deps", "--json"][..]] {
        let output = f.run(args);
        assert_eq!(output.status.code(), Some(2), "{}", text(&output));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage:"));
    }
}

#[test]
fn validate_upstream_graph_cycle_text_and_json() {
    let f = Fixture::new();
    f.cycle();
    for json in [false, true] {
        let mut args = vec!["validate", "cyc/x"];
        if json {
            args.push("--json");
        }
        let output = f.run(&args);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        let message = "upstream_state cycle: cyc/x → cyc/y → cyc/z → cyc/x";
        if json {
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                report["errors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|e| e["message"] == message)
                    .count(),
                1,
                "{report}"
            );
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches(message).count(), 1, "{stderr}");
        }
    }
}

#[test]
fn validate_upstream_graph_transitive_missing_source() {
    let f = Fixture::new();
    f.project("miss/m", &[("nope", "../nope")]);
    f.project("down", &[("m", "../miss/m")]);
    for json in [false, true] {
        let mut args = vec!["validate", "down"];
        if json {
            args.push("--json");
        }
        let output = f.run(&args);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert!(
            text(&output)
                .contains("upstream_state 'nope' in miss/m: source '../nope' does not exist"),
            "{}",
            text(&output)
        );
    }
}

#[test]
fn validate_upstream_graph_direct_missing_keeps_location_once() {
    let f = Fixture::new();
    f.project("miss/m", &[("nope", "../nope")]);
    let output = f.run(&["validate", "miss/m", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(
        errors[0]["message"],
        "upstream_state 'nope' in miss/m: source '../nope' does not exist"
    );
    assert!(
        errors[0]["location"]["file"]
            .as_str()
            .unwrap()
            .ends_with("up_nope.crn"),
        "{report}"
    );
    assert_eq!(
        errors[0]["location"]["range"]["start"]["line"], 1,
        "{report}"
    );
}

#[cfg(unix)]
#[test]
fn validate_upstream_graph_direct_resolution_keeps_location_once() {
    let f = Fixture::new();
    f.project("down", &[("orgs", "./loop")]);
    let source = f.root().join("down/loop");
    std::os::unix::fs::symlink("loop", &source).unwrap();
    let reason = fs::metadata(&source).unwrap_err().to_string();
    let output = f.run(&["validate", "down", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(
        errors[0]["message"]
            .as_str()
            .unwrap()
            .matches(&reason)
            .count(),
        1,
        "{report}"
    );
    assert!(
        errors[0]["location"]["file"]
            .as_str()
            .unwrap()
            .ends_with("up_orgs.crn"),
        "{report}"
    );
    assert_eq!(
        errors[0]["location"]["range"]["start"]["line"], 1,
        "{report}"
    );
    let human = f.run(&["validate", "down"]);
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert_eq!(stderr.matches(&reason).count(), 1, "{stderr}");
    assert!(stderr.contains("up_orgs.crn:1:"), "{stderr}");
}

#[test]
fn validate_upstream_graph_direct_parse_failure_keeps_authored_location_once() {
    let f = Fixture::new();
    f.project("broken", &[]);
    fs::write(
        f.root().join("broken/main.crn"),
        "let hidden = secret('private-parse-value') ???\n",
    )
    .unwrap();
    f.project("down", &[("broken", "../broken")]);
    let output = f.run(&["validate", "down", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{report}");
    assert!(
        errors[0]["location"]["file"]
            .as_str()
            .unwrap()
            .ends_with("broken/main.crn"),
        "{report}"
    );
    assert_eq!(
        errors[0]["location"]["range"]["start"]["line"], 1,
        "{report}"
    );
    assert!(
        !report.to_string().contains("private-parse-value"),
        "{report}"
    );
    let human = f.run(&["validate", "down"]);
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(stderr.contains("up_broken.crn:1:"), "{stderr}");
}

#[test]
fn validate_upstream_graph_direct_parse_failure_keeps_authored_location_once_per_declaration() {
    let f = Fixture::new();
    f.project("broken", &[]);
    fs::write(f.root().join("broken/main.crn"), "let =\n").unwrap();
    f.project("down", &[("first", "../broken"), ("second", "../broken")]);
    let output = f.run(&["validate", "down", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(
        errors.len(),
        2,
        "each direct declaration must retain its authored failure: {report}"
    );
    for error in errors {
        assert!(
            error["location"]["file"]
                .as_str()
                .unwrap()
                .ends_with("broken/main.crn"),
            "{report}"
        );
        assert_eq!(error["location"]["range"]["start"]["line"], 1, "{report}");
    }
    let human = f.run(&["validate", "down"]);
    let stderr = String::from_utf8_lossy(&human.stderr);
    for binding in ["first", "second"] {
        assert_eq!(
            stderr.matches(&format!("up_{binding}.crn:1:")).count(),
            1,
            "{stderr}"
        );
    }
}

#[test]
fn validate_upstream_graph_errors_keep_declaration_order() {
    let f = Fixture::new();
    let down = f.project("down", &[]);
    fs::write(down.join("upstreams.crn"), "let z_first = upstream_state { source = '../missing-z' }\nlet a_second = upstream_state { source = '../missing-a' }\n").unwrap();
    let output = f.run(&["validate", "down", "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{report}");
    assert!(
        errors[0]["message"].as_str().unwrap().contains("z_first"),
        "{report}"
    );
    assert!(
        errors[1]["message"].as_str().unwrap().contains("a_second"),
        "{report}"
    );
}

#[test]
fn plan_upstream_graph_cycle_after_init() {
    let f = Fixture::new();
    f.cycle();
    let init = f.run(&["init", "cyc/x"]);
    assert!(init.status.success(), "{}", text(&init));
    let output = f.run(&["plan", "cyc/x"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("upstream_state cycle: cyc/x → cyc/y → cyc/z → cyc/x")
            .count(),
        1,
        "{stderr}"
    );
}

#[test]
fn duplicate_self_cycles_are_reported_once_on_every_surface() {
    let f = Fixture::new();
    f.project("self/s", &[("a", "."), ("b", ".")]);
    f.assert_deps_error(
        &["deps", "self/s", "--json"],
        &["upstream_state cycle: self/s → self/s"],
    );
    let init = f.run(&["init", "self/s"]);
    assert!(init.status.success(), "{}", text(&init));
    for command in ["validate", "plan"] {
        let output = f.run(&[command, "self/s"]);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr
                .matches("upstream_state cycle: self/s → self/s")
                .count(),
            1,
            "{stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn source_resolution_errors_keep_the_io_cause_on_every_surface() {
    let f = Fixture::new();
    f.project("chain/c", &[("b", "../b")]);
    let source = f.root().join("chain/b");
    std::os::unix::fs::symlink("b", &source).unwrap();
    let cause = fs::metadata(&source).unwrap_err().to_string();
    let message = "upstream_state 'b' in chain/c: cannot resolve source '../b'";
    let init = f.run(&["init", "chain/c"]);
    assert!(init.status.success(), "{}", text(&init));
    for args in [
        vec!["deps", "chain/c", "--json"],
        vec!["validate", "chain/c"],
        vec!["validate", "chain/c", "--json"],
        vec!["plan", "chain/c"],
        vec!["apply", "chain/c", "--auto-approve"],
    ] {
        let output = f.run(&args);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        if args[0] == "deps" {
            assert!(output.stdout.is_empty(), "{}", text(&output));
        }
        if args == ["validate", "chain/c", "--json"] {
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(
                report["errors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|error| error["message"] == format!("{message}: {cause}")),
                "{report}"
            );
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches(message).count(), 1, "{stderr}");
            assert!(stderr.contains(&cause), "{stderr}");
            if args[0] != "deps" {
                assert_eq!(
                    stderr.matches("chain/c/up_b.crn:1:35:").count(),
                    1,
                    "{stderr}"
                );
            }
        }
    }
}

#[test]
fn graph_load_errors_keep_declaration_locations_on_validate_and_plan() {
    let f = Fixture::new();
    let broken = f.project("broken", &[]);
    fs::write(broken.join("main.crn"), "let =\n").unwrap();
    f.project("down", &[("prior", "../broken")]);
    let init = f.run(&["init", "down"]);
    assert!(init.status.success(), "{}", text(&init));
    for command in ["validate", "plan"] {
        let output = f.run(&[command, "down"]);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("down/up_prior.crn:1:39: upstream_state 'prior' in down:"),
            "{command}: {stderr}",
        );
        assert_eq!(stderr.matches("broken/main.crn").count(), 1, "{stderr}");
        assert_eq!(stderr.matches("let =").count(), 1, "{stderr}");
    }
}

#[test]
fn plan_upstream_graph_missing_source_after_init() {
    let f = Fixture::new();
    f.project("miss/m", &[("nope", "../nope")]);
    let init = f.run(&["init", "miss/m"]);
    assert!(init.status.success(), "{}", text(&init));
    let output = f.run(&["plan", "miss/m"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("upstream_state 'nope' in miss/m: source '../nope' does not exist"),
        "{}",
        text(&output)
    );
}

#[test]
fn apply_upstream_graph_cycle_before_state_writes() {
    let f = Fixture::new();
    f.cycle();
    let init = f.run(&["init", "cyc/x"]);
    assert!(init.status.success(), "{}", text(&init));
    let output = f.run(&["apply", "cyc/x", "--auto-approve"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("upstream_state cycle: cyc/x → cyc/y → cyc/z → cyc/x")
            .count(),
        1,
        "{stderr}"
    );
    assert!(!f.root().join("cyc/x/carina.state.json").exists());
}

#[test]
fn saved_plan_apply_upstream_graph_cycle_before_confirmation_even_without_changes() {
    for has_changes in [false, true] {
        let f = Fixture::new();
        f.saved_upstream_plan(has_changes);
        fs::write(
            f.root().join("up/up_down.crn"),
            "let d = upstream_state { source = '../down' }\n",
        )
        .unwrap();
        let message = "upstream_state cycle: down → up → down";
        for args in [
            vec!["validate", "down"],
            vec!["plan", "down"],
            vec!["apply", "down", "--auto-approve"],
            vec!["apply", "down/p.json"],
        ] {
            let output = f.run(&args);
            assert_eq!(output.status.code(), Some(1), "{}", text(&output));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches(message).count(), 1, "{args:?}: {stderr}");
            assert!(
                !text(&output).contains("Do you want to"),
                "{}",
                text(&output)
            );
        }
        assert!(!f.root().join("down/carina.state.json").exists());
    }
}

#[test]
fn saved_plan_apply_upstream_graph_missing_source_before_confirmation_even_without_changes() {
    for has_changes in [false, true] {
        let f = Fixture::new();
        f.saved_upstream_plan(has_changes);
        fs::remove_dir_all(f.root().join("up")).unwrap();
        let message = "upstream_state 'up' in down: source '../up' does not exist";
        for args in [
            vec!["validate", "down"],
            vec!["plan", "down"],
            vec!["apply", "down", "--auto-approve"],
            vec!["apply", "down/p.json"],
        ] {
            let output = f.run(&args);
            assert_eq!(output.status.code(), Some(1), "{}", text(&output));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.matches(message).count(), 1, "{args:?}: {stderr}");
            assert!(
                !text(&output).contains("Do you want to"),
                "{}",
                text(&output)
            );
        }
        assert!(!f.root().join("down/carina.state.json").exists());
    }
}

#[test]
fn graph_load_errors_use_same_wording_with_and_without_declaration_location() {
    let f = Fixture::new();
    let broken = f.project("broken", &[]);
    fs::write(broken.join("main.crn"), "let =\n").unwrap();
    f.project("down", &[("prior", "../broken")]);
    let init = f.run(&["init", "down"]);
    assert!(init.status.success(), "{}", text(&init));
    let deps = f.run(&["deps", "down", "--json"]);
    assert_eq!(deps.status.code(), Some(1), "{}", text(&deps));
    let unlocated = String::from_utf8_lossy(&deps.stderr);
    let message = unlocated
        .lines()
        .find_map(|line| {
            line.find("upstream_state 'prior' in down:")
                .map(|start| &line[start..])
        })
        .expect("the graph walk names the upstream binding");
    for command in ["validate", "plan"] {
        let output = f.run(&[command, "down"]);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("down/up_prior.crn:1:39: {message}")),
            "{command}: {stderr}"
        );
    }
}
