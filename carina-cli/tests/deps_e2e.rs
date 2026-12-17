//! The deps command reports metadata-only upstream edges without provider or backend I/O.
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

    fn source_only_project(&self, main: &str) {
        let project = self.root().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(project.join("main.crn"), main).unwrap();

        let upstream = self.root().join("up");
        fs::create_dir(&upstream).unwrap();
        fs::write(
            upstream.join("main.crn"),
            "backend local { path = \"up.json\" }\nprovider mock {}\nexports { s = \"text\" }\n",
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.root(), args)
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(cwd)
            .args(args)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("AWS_ACCESS_KEY_ID")
            .env_remove("AWS_SECRET_ACCESS_KEY")
            .env_remove("AWS_SESSION_TOKEN")
            .env("AWS_CONFIG_FILE", self.root().join("no-aws-config"))
            .env(
                "AWS_SHARED_CREDENTIALS_FILE",
                self.root().join("no-aws-credentials"),
            )
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .env_remove("DEPS_UNUSED_BACKEND")
            .env_remove("DEPS_UNUSED_VALUE")
            .env_remove("PROBE_MISSING")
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
    f.project("dia/a", &[]);
    f.project("dia/b", &[("a", "../a")]);
    f.project("dia/c", &[("a", "../a")]);
    f.project("dia/d", &[("c", "../c"), ("b", "../b")]);
    assert_eq!(
        rows(&f.run(&["deps", "chain/c", "dia/d", "chain/a", "--json"])),
        vec![
            json!({"directory":"chain/c","upstreams":[{"binding":"b","source":"chain/b"}]}),
            json!({"directory":"dia/d","upstreams":[{"binding":"b","source":"dia/b"},{"binding":"c","source":"dia/c"}]}),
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
            json!({"directory":"c","upstreams":[{"binding":"a","source":canonical_a.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/")}]})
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
fn deps_rejects_duplicate_upstream_bindings_across_files() {
    let f = Fixture::new();
    f.source_only_project("");
    for file in ["b.crn", "a.crn"] {
        fs::write(
            f.root().join("project").join(file),
            "let up = upstream_state { source = '../up' }\n",
        )
        .unwrap();
    }
    f.project("down", &[("project", "../project")]);
    for directories in [
        &["project"][..],
        &["down"][..],
        &["project", "down"][..],
        &["down", "project"][..],
    ] {
        let mut args = vec!["deps"];
        args.extend_from_slice(directories);
        args.push("--json");
        f.assert_deps_error(
            &args,
            &["duplicate binding 'up': declared in a.crn and b.crn"],
        );
    }
}

#[test]
fn deps_duplicate_in_upstream_directory_names_that_directory() {
    let f = Fixture::new();
    f.project("r", &[("x", "../b")]);
    let upstream = f.project("b", &[]);
    f.project("up", &[]);
    for file in ["main.crn", "other.crn"] {
        fs::write(
            upstream.join(file),
            "let up = upstream_state { source = '../up' }\n",
        )
        .unwrap();
    }
    f.assert_deps_error(
        &["deps", "--json", "r"],
        &[
            "upstream_state 'x': b/main.crn: duplicate binding 'up': declared in main.crn and other.crn",
        ],
    );
}

#[test]
fn deps_rejects_duplicate_upstream_bindings_in_one_file() {
    let f = Fixture::new();
    f.source_only_project(
        "let up = upstream_state { source = '../up' }\nlet up = upstream_state { source = '../up' }\n",
    );
    f.assert_deps_error(
        &["deps", "project", "--json"],
        &["Duplicate binding at line 2: up"],
    );
}

#[test]
fn deps_rejects_upstream_state_outside_a_top_level_let_value() {
    for (source, line) in [
        ("let up = (upstream_state { source = '../up' })", 1),
        ("let m = { a = upstream_state { source = '../up' } }", 1),
        ("let l = [upstream_state { source = '../up' }]", 1),
        ("exports { x = upstream_state { source = '../up' } }", 1),
        ("fn g() {\n  upstream_state { source = '../up' }\n}", 2),
        ("let up = upstream_state { source = '../up' } ?? 1", 1),
        (
            "fn g() {\n  let up = upstream_state { source = '../up' }\n  1\n}",
            2,
        ),
        (
            "mock.test.Thing {\n  let up = upstream_state { source = '../up' }\n}",
            2,
        ),
        ("let _ = [upstream_state { source = '../up' }]", 1),
        (
            "let up = upstream_state {\n  source = '../up'\n  nested = upstream_state { source = '../up' }\n}",
            3,
        ),
    ] {
        for file in ["main.crn", "other.crn"] {
            let f = Fixture::new();
            f.source_only_project("");
            fs::write(f.root().join("project").join(file), source).unwrap();
            f.assert_deps_error(
                &["deps", "project", "--json"],
                &[&format!(
                    "project/{file}: Invalid expression at line {line}: upstream_state must be the whole value of a top-level let"
                )],
            );
        }
    }
}

#[test]
fn deps_ignores_discarded_upstream_state_bindings() {
    let f = Fixture::new();
    f.source_only_project(
        "let up = upstream_state { source = '../up' }\nlet _ = upstream_state { source = '../missing' }\n",
    );
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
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
    for alias in ["chain/c", "chain/./c"] {
        f.assert_deps_error(
            &["deps", "chain/c", alias, "--json"],
            &["directory 'chain/c' given more than once"],
        );
    }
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
    let p = f.project("sl/p", &[("q", "../q")]);
    f.project("sl/q", &[("pl", "../pl")]);
    std::os::unix::fs::symlink(p, f.root().join("sl/pl")).unwrap();
    f.assert_deps_error(
        &["deps", "sl/p", "--json"],
        &["upstream_state cycle: sl/p → sl/q → sl/p"],
    );
}

#[test]
fn deps_all_arguments_and_errors_are_collected_before_output() {
    let f = Fixture::new();
    f.project("ok", &[]);
    f.project("miss/m", &[("nope", "../nope")]);
    f.project("self/s", &[("me", ".")]);
    f.project("last", &[]);
    f.assert_deps_error(
        &["deps", "ok", "miss/m", "self/s", "last", "--json"],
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
    for directories in [["broken", "down"], ["down", "broken"]] {
        f.assert_deps_error(
            &["deps", directories[0], directories[1], "--json"],
            &["broken/main.crn"],
        );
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
fn deps_non_carina_text_directory_and_missing_argument_keep_loader_messages() {
    let f = Fixture::new();
    fs::create_dir_all(f.root().join("notcrn/txt")).unwrap();
    fs::write(f.root().join("notcrn/txt/readme.txt"), "no configuration").unwrap();
    f.assert_deps_error(
        &["deps", "notcrn/txt", "--json"],
        &["No .crn files found in notcrn/txt"],
    );
    f.assert_deps_error(&["deps", "missing", "--json"], &["Path not found: missing"]);
}

#[test]
fn deps_directory_outside_cwd_and_source_inside_cwd() {
    let f = Fixture::new();
    f.project("chain/a", &[]);
    let outside = f.project("outside/d", &[("a", "../../chain/a")]);
    #[expect(
        clippy::disallowed_methods,
        reason = "Use the filesystem as an independent oracle for the absolute JSON path"
    )]
    let canonical_outside = outside.canonicalize().unwrap();
    assert_eq!(
        rows(&f.run_in(&f.root().join("chain"), &["deps", "../outside/d", "--json"])),
        vec![json!({
            "directory": canonical_outside.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"),
            "upstreams": [{"binding":"a","source":"a"}],
        })]
    );
}

#[test]
fn deps_absolute_directory_and_cwd_argument_are_normalized() {
    let f = Fixture::new();
    let a = f.project("a", &[]);
    assert_eq!(
        rows(&f.run(&["deps", a.to_str().unwrap(), "--json"])),
        vec![json!({"directory":"a","upstreams":[]})]
    );
    assert_eq!(
        rows(&f.run_in(&a, &["deps", ".", "--json"])),
        vec![json!({"directory":".","upstreams":[]})]
    );
}

#[cfg(unix)]
#[test]
fn deps_symlink_argument_prints_real_directory() {
    let f = Fixture::new();
    let real = f.project("lnk/real", &[]);
    std::os::unix::fs::symlink(real, f.root().join("lnk/alias")).unwrap();
    assert_eq!(
        rows(&f.run(&["deps", "lnk/alias", "--json"])),
        vec![json!({"directory":"lnk/real","upstreams":[]})]
    );
}

#[test]
fn deps_upstreams_are_sorted_by_binding_not_declaration_order() {
    let f = Fixture::new();
    f.project("a", &[]);
    f.project("b", &[]);
    let down = f.project("d", &[]);
    fs::write(
        down.join("upstreams.crn"),
        "let z = upstream_state { source = '../a' }\nlet a = upstream_state { source = '../b' }\n",
    )
    .unwrap();
    assert_eq!(
        rows(&f.run(&["deps", "d", "--json"])),
        vec![json!({"directory":"d","upstreams":[
            {"binding":"a","source":"b"},
            {"binding":"z","source":"a"},
        ]})]
    );
}

#[test]
fn deps_cycle_is_normalized_for_every_entry_point() {
    let f = Fixture::new();
    f.cycle();
    for directory in ["cyc/x", "cyc/y", "cyc/z"] {
        f.assert_deps_error(
            &["deps", directory, "--json"],
            &["upstream_state cycle: cyc/x → cyc/y → cyc/z → cyc/x"],
        );
    }
}

#[test]
fn deps_duplicate_self_cycles_are_reported_once() {
    let f = Fixture::new();
    f.project("self/s", &[("a", "."), ("b", ".")]);
    f.assert_deps_error(
        &["deps", "self/s", "--json"],
        &["upstream_state cycle: self/s → self/s"],
    );
}

#[test]
fn deps_no_backend_is_required_on_roots_or_upstreams() {
    let f = Fixture::new();
    for name in ["nob/u", "nob/d"] {
        let edges = if name == "nob/d" {
            &[("u", "../u")][..]
        } else {
            &[]
        };
        let directory = f.project(name, edges);
        fs::remove_file(directory.join("backend.crn")).unwrap();
        fs::remove_file(directory.join("providers.crn")).unwrap();
    }
    assert_eq!(
        rows(&f.run(&["deps", "nob/d", "--json"])),
        vec![json!({"directory":"nob/d","upstreams":[{"binding":"u","source":"nob/u"}]})]
    );
    for directory in ["nob/d", "nob/u"] {
        assert!(!f.root().join(directory).join("carina.state.json").exists());
        assert!(!f.root().join(directory).join(".carina").exists());
    }
}

#[test]
fn deps_s3_backends_are_never_opened() {
    let f = Fixture::new();
    let upstream = f.project("s3/u", &[]);
    let downstream = f.project("s3/d", &[("u", "../u")]);
    for directory in [&upstream, &downstream] {
        fs::write(
            directory.join("backend.crn"),
            "backend s3 { bucket = 'nonexistent-bucket-example' key = 'unused' region = 'us-east-1' }\n",
        ).unwrap();
    }
    assert_eq!(
        rows(&f.run(&["deps", "s3/d", "--json"])),
        vec![json!({"directory":"s3/d","upstreams":[{"binding":"u","source":"s3/u"}]})]
    );
    assert!(!f.root().join("mock-operations.log").exists());
}

#[test]
fn deps_upstream_syntax_error_preserves_loader_diagnostic() {
    let f = Fixture::new();
    let upstream = f.project("bad/u", &[]);
    fs::write(upstream.join("oops.crn"), "let = = broken\n").unwrap();
    f.project("bad/d", &[("u", "../u")]);
    f.assert_deps_error(
        &["deps", "bad/d", "--json"],
        &["upstream_state 'u':", "bad/u/oops.crn", "Syntax error"],
    );
}

// D-decrypt
#[test]
fn deps_skips_provider_call_in_resource_tags() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
mock.test.Thing {
  name = "a"
  tags = { T = secret(mock.kms.decrypt("Y2lwaGVy")) }
}
"#,
    );
    let output = f.run(&["deps", "project", "--json"]);
    assert!(
        !String::from_utf8_lossy(&output.stderr)
            .contains("provider functions are not supported yet"),
        "{}",
        text(&output)
    );
    assert_eq!(
        rows(&output),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-undeffn
#[test]
fn deps_skips_unknown_function_in_resource_attribute() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
mock.test.Thing { name = nofunc("x") }
"#,
    );
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-typeerr
#[test]
fn deps_skips_invalid_arithmetic_in_resource_attribute() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
mock.test.Thing { name = 1 + "x" }
"#,
    );
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-dup-unrelated
#[test]
fn deps_skips_duplicate_unrelated_bindings() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
let z = "a"
let z = "b"
"#,
    );
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

#[test]
fn deps_skips_duplicate_unrelated_functions_and_resources_across_files() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
fn unused() { "a" }
fn unused() { "b" }
let item = mock.test.Thing { name = "a" }
let item = mock.test.Thing { name = "b" }
"#,
    );
    fs::write(
        f.root().join("project/sibling.crn"),
        "fn unused() { nofunc('x') }\nlet item = mock.test.Thing { name = 1 + 'x' }\n",
    )
    .unwrap();
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

#[test]
fn deps_skips_unrelated_evaluation_and_duplicates_in_transitive_directories() {
    let f = Fixture::new();
    f.source_only_project("let up = upstream_state { source = '../up' }\n");
    f.project("leaf", &[]);
    fs::write(
        f.root().join("up/upstream.crn"),
        "let leaf = upstream_state { source = '../leaf' }\n",
    )
    .unwrap();
    for source in [
        "fn unused() { 'a' }\nfn unused() { nofunc('x') }\n",
        "provider unavailable { source = nofunc('x') version = env('DEPS_UNUSED_VALUE') }\n",
        "provider unavailable { region = nofunc('x') }\n",
        "backend local { path = 1 + 'x' }\n",
        "backend local { path = secret(mock.kms.decrypt('Y2lwaGVy')) }\n",
        "let unused = secret('text')\nexports { unused = nofunc('x') }\n",
    ] {
        fs::write(f.root().join("up/unrelated.crn"), source).unwrap();
        assert_eq!(
            rows(&f.run(&["deps", "project", "up", "--json"])),
            vec![
                json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]}),
                json!({"directory":"up","upstreams":[{"binding":"leaf","source":"leaf"}]}),
            ],
            "{source}"
        );
    }
}

#[test]
fn deps_skips_imported_module_directories() {
    let f = Fixture::new();
    f.source_only_project(
        "let up = upstream_state { source = '../up' }\nlet ignored = use { source = './module' }\n",
    );
    fs::create_dir(f.root().join("project/module")).unwrap();
    fs::write(f.root().join("project/module/main.crn"), "let =\n").unwrap();
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-upstream-decrypt
#[test]
fn deps_skips_provider_call_in_upstream_resource_tags() {
    let f = Fixture::new();
    f.source_only_project("let up = upstream_state { source = \"../up\" }\n");
    fs::write(
        f.root().join("up/main.crn"),
        r#"backend local { path = "up.json" }
provider mock {}
exports { s = "text" }
mock.test.Thing { name = "a"
 tags = { T = secret(mock.kms.decrypt("Y2lwaGVy")) } }
"#,
    )
    .unwrap();
    let output = f.run(&["deps", "project", "--json"]);
    assert!(
        !String::from_utf8_lossy(&output.stderr)
            .contains("provider functions are not supported yet"),
        "{}",
        text(&output)
    );
    assert_eq!(
        rows(&output),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-ok
// guard: unchanged by #3920
#[test]
fn deps_reads_upstream_source_with_resource_reference() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
mock.test.Thing { name = up.s }
"#,
    );
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-noup
// guard: unchanged by #3920
#[test]
fn deps_resource_without_upstream_has_no_edges() {
    let f = Fixture::new();
    f.source_only_project("mock.test.Thing { name = \"a\" }\n");
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[]})]
    );
}

// D-undefref
// guard: unchanged by #3920
#[test]
fn deps_skips_undefined_resource_reference() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
mock.test.Thing { name = nope.x }
"#,
    );
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-envmiss
// guard: unchanged by #3920
#[test]
fn deps_skips_missing_env_in_unused_binding_and_resource() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let up = upstream_state { source = "../up" }
let unused = env("PROBE_MISSING")
mock.test.Thing { name = env("PROBE_MISSING") }
"#,
    );
    assert_eq!(
        rows(&f.run(&["deps", "project", "--json"])),
        vec![json!({"directory":"project","upstreams":[{"binding":"up","source":"up"}]})]
    );
}

// D-syntax
// guard: unchanged by #3920
#[test]
fn deps_still_parses_resource_syntax() {
    let f = Fixture::new();
    f.source_only_project(
        "let up = upstream_state { source = \"../up\" }\nmock.test.Thing { name = \"a\" ",
    );
    let output = f.run(&["deps", "project", "--json"]);
    assert!(
        output.status.code().is_some_and(|code| code != 0),
        "{}",
        text(&output)
    );
    assert!(output.stdout.is_empty(), "{}", text(&output));
}

// D-nonlit
// guard: unchanged by #3920
#[test]
fn deps_rejects_nonliteral_upstream_source() {
    let f = Fixture::new();
    f.source_only_project(
        r#"let s = "../up"
let up = upstream_state { source = s }
"#,
    );
    f.assert_deps_error(
        &["deps", "project", "--json"],
        &["upstream_state 'up': 'source' must be a string literal"],
    );
}
