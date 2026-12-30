//! Wait output must redact secret leaves without hiding public attributes (#4929).

use std::{fs, process::Command, thread};

const RESOURCE: &str = "let r2 = mock.test.resource {\n\
  name = 'r2'\n\
  comment = secret('EXAMPLE')\n\
}\n";
const WAIT: &str = "\nlet w = wait r2 {\n\
  timeout = 1s\n\
  until = r2.computed == 'never'\n\
}\n\
let c = mock.test.resource {\n\
  name = 'c'\n\
  comment = w.name\n\
}\n";
const MODULE: &str = r#"arguments {
  n: String
}
let r = mock.test.resource {
  name = "m-${n}"
  comment = secret('EXAMPLE')
}
let w = wait r {
  timeout = 1s
  until = r.parent == 'never'
}
let c = mock.test.resource {
  name = "c-${n}"
  comment = w.name
}
"#;
const SECRET_ATTRIBUTES: &str = "comment=(secret), identifier=r2-id, name=r2";
const PLAIN_ATTRIBUTES: &str = "comment=plain, identifier=r2-id, name=r2";
const UPDATED_ATTRIBUTES: &str = "comment=(secret), computed=b, identifier=r2-id, name=r2";

struct Case {
    name: &'static str,
    providers: Option<&'static str>,
    setup: Option<String>,
    main: String,
    target: &'static str,
    // Progress suffix and timeout attributes; an empty timeout means success.
    expected: &'static [(&'static str, &'static str)],
    also_saved: bool,
    module: bool,
}

impl Default for Case {
    fn default() -> Self {
        Self {
            name: "",
            providers: None,
            setup: None,
            main: String::new(),
            target: "r2",
            expected: &[("comment=(secret)", SECRET_ATTRIBUTES)],
            also_saved: false,
            module: false,
        }
    }
}

fn run_cases(cases: &[Case]) {
    let mut jobs = Vec::new();
    for case in cases {
        jobs.push((case, false));
        if case.also_saved {
            jobs.push((case, true));
        }
    }
    let mut failures = Vec::new();
    for batch in jobs.chunks(4) {
        thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|&(case, saved)| {
                    let label = format!("{} ({})", case.name, if saved { "saved" } else { "live" });
                    let failed_label = label.clone();
                    let handle = scope.spawn(move || {
                        let dir = tempfile::tempdir()
                            .unwrap_or_else(|e| panic!("{label}: create temporary project: {e}"));
                        let write = |name: &str, text: &str| {
                            fs::write(dir.path().join(name), text)
                                .unwrap_or_else(|e| panic!("{label}: write {name}: {e}"));
                        };
                        let read = |name: &str| {
                            fs::read_to_string(dir.path().join(name))
                                .unwrap_or_else(|e| panic!("{label}: read {name}: {e}"))
                        };
                        write(
                            "providers.crn",
                            case.providers.unwrap_or("provider mock {}\n"),
                        );
                        write(
                            "backend.crn",
                            "backend local { path = 'carina.state.json' }\n",
                        );
                        if case.module {
                            fs::create_dir(dir.path().join("mod")).unwrap_or_else(|e| {
                                panic!("{label}: create module directory: {e}")
                            });
                            write("mod/main.crn", MODULE);
                        }
                        let run = |args: &[&str], code: i32| {
                            let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
                            for (name, _) in std::env::vars_os() {
                                if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                                    command.env_remove(name);
                                }
                            }
                            let output = command
                                .current_dir(dir.path())
                                .env("CARINA_MOCK_STATE_FILE", dir.path().join("mock.json"))
                                .env("NO_COLOR", "1")
                                .env_remove("CLICOLOR_FORCE")
                                .args(args)
                                .output()
                                .unwrap_or_else(|e| panic!("{label}: run {args:?}: {e}"));
                            let text = format!(
                                "{}\n{}",
                                String::from_utf8_lossy(&output.stdout),
                                String::from_utf8_lossy(&output.stderr),
                            );
                            assert_eq!(
                                output.status.code(),
                                Some(code),
                                "{label}: carina {args:?}\n{text}",
                            );
                            text
                        };
                        let mut transcript = String::new();
                        let mut artifacts = Vec::new();
                        if let Some(setup) = &case.setup {
                            write("main.crn", setup);
                            transcript.push_str(&run(&["init", "."], 0));
                            transcript.push_str(&run(&["apply", ".", "--auto-approve"], 0));
                            artifacts.push(("setup state", read("carina.state.json")));
                        }
                        write("main.crn", &case.main);
                        transcript.push_str(&run(&["init", "."], 0));
                        let mut applies = Vec::new();
                        // Finish repeated applies before checking output from either one.
                        for &(_, observed) in case.expected {
                            if saved {
                                transcript.push_str(&run(&["plan", ".", "--out", "p.json"], 0));
                                artifacts.push(("saved plan", read("p.json")));
                            }
                            let text = run(
                                &[
                                    "apply",
                                    if saved { "p.json" } else { "." },
                                    "--auto-approve",
                                ],
                                i32::from(!observed.is_empty()),
                            );
                            transcript.push_str(&text);
                            applies.push(text);
                            artifacts.push(("applied state", read("carina.state.json")));
                        }
                        artifacts.push(("stdout/stderr", transcript));
                        for (kind, text) in artifacts {
                            for marker in ["EXAMPLE", "EXAMPLE-s-id"] {
                                assert!(
                                    !text.contains(marker),
                                    "{label}: plaintext {marker:?} leaked into {kind}\n{text}",
                                );
                            }
                        }
                        for (index, (text, &(progress, observed))) in
                            applies.iter().zip(case.expected).enumerate()
                        {
                            let prefix = format!("~ {}: waited ", case.target);
                            let lines: Vec<_> = text
                                .lines()
                                .filter_map(|line| line.trim_start().strip_prefix(&prefix))
                                .collect();
                            assert!(
                                !lines.is_empty(),
                                "{label}: apply {index}: no progress\n{text}"
                            );
                            for line in lines {
                                assert_eq!(
                                    line.split_once(", ").map(|(_, attributes)| attributes),
                                    Some(progress),
                                    "{label}: apply {index}: progress attributes\n{text}",
                                );
                            }
                            let last: Vec<_> = text
                                .lines()
                                .filter_map(|line| line.split_once("(last observed attributes: "))
                                .map(|(_, attributes)| attributes.trim_end().strip_suffix(')'))
                                .collect();
                            if observed.is_empty() {
                                assert!(last.is_empty(), "{label}: unexpected timeout\n{text}");
                            } else {
                                assert!(
                                    text.contains(&format!(
                                        "wait on mock.test.resource.{} timed out after ",
                                        case.target,
                                    )),
                                    "{label}: apply {index}: missing timeout\n{text}",
                                );
                                assert_eq!(
                                    last,
                                    vec![Some(observed)],
                                    "{label}: apply {index}: last observed attributes\n{text}",
                                );
                            }
                        }
                    });
                    (failed_label, handle)
                })
                .collect();
            for (label, handle) in handles {
                if handle.join().is_err() {
                    failures.push(label);
                }
            }
        });
    }
    assert!(
        failures.is_empty(),
        "failing cases: {}",
        failures.join(", ")
    );
}

#[test]
fn wait_redacts_fresh_secret_leaves() {
    let tags = RESOURCE.replace(
        "comment = secret('EXAMPLE')",
        "tags = {\n  k = secret('EXAMPLE')\n  p = 'visible'\n}\n",
    );
    run_cases(&[
        Case {
            name: "scalar secret",
            main: format!("{RESOURCE}{WAIT}"),
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "secret interpolation of a resource identifier",
            main: format!(
                "let s = mock.test.resource {{\n  name = 's'\n}}\n{}{WAIT}",
                RESOURCE.replace("secret('EXAMPLE')", r#"secret("EXAMPLE-${s.identifier}")"#),
            ),
            ..Case::default()
        },
        Case {
            name: "secret map entry",
            main: format!("{tags}{WAIT}"),
            expected: &[(
                "identifier=r2-id",
                "identifier=r2-id, name=r2, tags={k: (secret), p: 'visible'}",
            )],
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "public sibling of a secret map entry",
            main: format!("{tags}{}", WAIT.replace("r2.computed", "r2.tags.p")),
            expected: &[(
                "tags.p=visible",
                "identifier=r2-id, name=r2, tags={k: (secret), p: 'visible'}",
            )],
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "secret struct field",
            main: format!(
                "{}{WAIT}",
                RESOURCE.replace(
                    "comment = secret('EXAMPLE')",
                    "choice = {\n  value = secret('EXAMPLE')\n}",
                ),
            ),
            expected: &[(
                "choice={value: (secret)}",
                "choice={value: (secret)}, identifier=r2-id, name=r2",
            )],
            ..Case::default()
        },
    ]);
}

#[test]
fn wait_redacts_secrets_on_named_provider_instances() {
    let providers = Some("provider mock {}\nlet second = provider mock {}\n");
    let resource = RESOURCE.replace(
        "comment = secret('EXAMPLE')",
        "comment = secret('EXAMPLE')\ndirectives {\n  provider = second\n}",
    );
    let ignored = resource.replace("secret('EXAMPLE')", "'n'").replace(
        "provider = second",
        "provider = second\n  ignore_changes = [comment]",
    );
    let wait = WAIT.replace("r2.computed", "r2.parent");
    run_cases(&[
        Case {
            name: "scalar secret on a named provider instance",
            providers,
            main: format!("{resource}{wait}"),
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "ignored secret on a named provider instance",
            providers,
            setup: Some(resource),
            main: format!("{ignored}{wait}"),
            also_saved: true,
            ..Case::default()
        },
    ]);
}

#[test]
fn wait_redacts_secrets_retained_in_state() {
    let wait = WAIT.replace("r2.computed", "r2.parent");
    let seed = RESOURCE.replace("name =", "computed = 'a'\nname =");
    let ignored = RESOURCE.replace(
        "comment = secret('EXAMPLE')",
        "comment = 'n'\ndirectives {\n  ignore_changes = [comment]\n}",
    );
    let updated = ignored.replace("name =", "computed = 'b'\nname =");
    run_cases(&[
        Case {
            name: "unchanged target keeps its secret with a newly added wait",
            setup: Some(RESOURCE.into()),
            main: format!("{RESOURCE}{wait}"),
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "ignored secret with a public attribute update",
            setup: Some(seed.clone()),
            main: format!("{updated}{wait}"),
            expected: &[("comment=(secret)", UPDATED_ATTRIBUTES)],
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "ignored secret on an unchanged target",
            setup: Some(RESOURCE.into()),
            main: format!("{ignored}{wait}"),
            ..Case::default()
        },
        Case {
            name: "ignored secret on an anonymous target renamed to r2",
            setup: Some(RESOURCE.replace("let r2 = ", "")),
            main: format!("{ignored}{wait}"),
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "ignored secret moved from r1 to r2",
            setup: Some(seed.replace("let r2", "let r1")),
            main: format!(
                "moved {{\n  from = mock.test.resource 'r1'\n  to = mock.test.resource 'r2'\n}}\n{updated}{wait}",
            ),
            expected: &[("comment=(secret)", UPDATED_ATTRIBUTES)],
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "until reads the ignored secret",
            setup: Some(seed),
            main: format!("{updated}{}", wait.replace("r2.parent", "r2.comment")),
            expected: &[("comment=(secret)", UPDATED_ATTRIBUTES)],
            ..Case::default()
        },
    ]);
}

#[test]
fn wait_retains_the_secret_mask_only_for_the_updating_apply() {
    let plain = RESOURCE.replace("secret('EXAMPLE')", "'plain'");
    let expected: &[(&str, &str)] = &[
        ("comment=(secret)", SECRET_ATTRIBUTES),
        ("comment=plain", PLAIN_ATTRIBUTES),
    ];
    run_cases(&[
        Case {
            name: "secret changed to plain across two applies",
            setup: Some(RESOURCE.into()),
            main: format!("{plain}{}", WAIT.replace("r2.computed", "r2.parent")),
            expected,
            ..Case::default()
        },
        Case {
            name: "until reads the former secret across two applies",
            setup: Some(RESOURCE.into()),
            main: format!("{plain}{}", WAIT.replace("r2.computed", "r2.comment")),
            expected,
            ..Case::default()
        },
    ]);
}

#[test]
fn wait_redacts_secrets_in_expanded_resource_paths() {
    let module_for = "let ks = {\n  a = 'x'\n}\n\
        let mod = use { source = './mod' }\n\
        let ms = for k, _ in ks {\n  mod {\n    n = k\n  }\n}\n";
    run_cases(&[
        Case {
            name: "if target",
            main: format!(
                "let r = if true {{\n  mock.test.resource {{\n    name = 'one'\n    comment = secret('EXAMPLE')\n  }}\n}}\n{}",
                WAIT.replace("r2", "r").replace("r.computed", "r.parent"),
            ),
            target: "r",
            expected: &[("comment=(secret)", "comment=(secret), identifier=one-id, name=one")],
            also_saved: true,
            ..Case::default()
        },
        Case {
            name: "module-internal wait",
            main: "let mod = use { source = './mod' }\nlet m = mod {\n  n = 'one'\n}\n".into(),
            target: "m.r",
            expected: &[("comment=(secret)", "comment=(secret), identifier=m-one-id, name=m-one")],
            also_saved: true,
            module: true,
            ..Case::default()
        },
        Case {
            name: "module called in a for",
            main: module_for.into(),
            target: "ms.a.r",
            expected: &[("comment=(secret)", "comment=(secret), identifier=m-a-id, name=m-a")],
            also_saved: true,
            module: true,
            ..Case::default()
        },
        Case {
            name: "moved into a module child in a for",
            setup: Some("let old = mock.test.resource {\n  name = 'm-a'\n  comment = secret('EXAMPLE')\n}\n".into()),
            main: format!(
                "moved {{\n  from = mock.test.resource 'old'\n  to = mock.test.resource \"ms.a.r\"\n}}\n{module_for}",
            ),
            target: "ms.a.r",
            expected: &[("comment=(secret)", "comment=(secret), identifier=m-a-id, name=m-a")],
            also_saved: true,
            module: true,
            ..Case::default()
        },
    ]);
}

#[test]
fn wait_preserves_public_progress_and_immediate_success() {
    run_cases(&[
        Case {
            name: "resource without secrets",
            main: format!("{}{WAIT}", RESOURCE.replace("secret('EXAMPLE')", "'plain'")),
            expected: &[("comment=plain", PLAIN_ATTRIBUTES)],
            ..Case::default()
        },
        Case {
            name: "first read satisfies until",
            main: format!(
                "{RESOURCE}{}",
                WAIT.replace("r2.computed == 'never'", "r2.name == 'r2'"),
            ),
            expected: &[("name=r2", "")],
            ..Case::default()
        },
    ]);
}
