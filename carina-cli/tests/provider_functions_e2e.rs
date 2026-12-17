//! carina#4759 part A through the real binary and multi-file projects.

#[path = "support/provider_functions.rs"]
mod fixtures;

use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

use fixtures::*;

fn command(fixture: &Fixture) -> Command {
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    for (name, _) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        if name_text.starts_with("AWS_") || name_text.starts_with("CARINA_MOCK_") {
            command.env_remove(name);
        }
    }
    command
        .current_dir(fixture.path())
        .env("HOME", &home)
        .env("CARINA_TEST_HOME", &home)
        .env("CARINA_TRUST_RECORD_DIR", home.join(".carina/trust"))
        .env("CARINA_PLUGIN_CACHE_DIR", home.join(".carina/plugin-cache"))
        .env(
            "CARINA_MOCK_STATE_FILE",
            fixture.path().join("mock-state.json"),
        )
        .env(
            "CARINA_MOCK_OP_LOG",
            fixture.path().join("mock-operations.log"),
        )
        .env("CARINA_4759_CIPHERTEXT", "AQID")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_CONFIG_FILE", home.join("missing-config"))
        .env(
            "AWS_SHARED_CREDENTIALS_FILE",
            home.join("missing-credentials"),
        )
        .env("AWS_ENDPOINT_URL", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE");
    command
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_report(fixture: &Fixture, output: &Output) {
    let text = output_text(output);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("validate must produce JSON: {error}: {text}"));
    // Successful reports omit the empty errors field.
    let errors = report["errors"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    match &fixture.expected {
        Expected::Accept => {
            match fixture.availability {
                Availability::Installed => {
                    assert!(output.status.success(), "{text}");
                    assert!(errors.is_empty(), "{text}");
                }
                Availability::Missing => {
                    // Syntax/configuration accepts this call. The CLI's existing
                    // installation gate remains separate from function checks.
                    assert_eq!(output.status.code(), Some(1), "{text}");
                    assert_eq!(errors.len(), 1, "{text}");
                    assert_eq!(
                        errors[0]["message"], "Provider 'absent' not installed. Run `carina init`",
                        "syntax-valid calls must introduce no other errors: {text}"
                    );
                }
            }
        }
        Expected::Message(expected) => {
            assert_eq!(output.status.code(), Some(1), "{text}");
            let finding = errors
                .iter()
                .find(|finding| finding["message"].as_str() == Some(expected.as_str()))
                .unwrap_or_else(|| panic!("expected full message {expected:?}: {text}"));
            if let Some((file, line, column)) = fixture.expected_start() {
                let relative = file.strip_prefix(fixture.path()).unwrap();
                let actual_file = finding["location"]["file"].as_str().unwrap();
                assert!(Path::new(actual_file).ends_with(relative), "{text}");
                assert_eq!(
                    finding["location"]["range"]["start"]["line"], line,
                    "{text}"
                );
                assert_eq!(
                    finding["location"]["range"]["start"]["column"], column,
                    "{text}"
                );
            }
        }
        Expected::SyntaxError => {
            assert_eq!(output.status.code(), Some(1), "{text}");
            assert!(
                errors.iter().any(|finding| finding["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("Syntax error"))),
                "expected a syntax error: {text}"
            );
        }
    }
    assert!(
        std::fs::read_to_string(fixture.path().join("mock-operations.log"))
            .unwrap_or_default()
            .is_empty(),
        "validate must not invoke provider operations"
    );
}

fn assert_validate(fixture: Fixture) {
    let output = command(&fixture)
        .args(["validate", "--json", "."])
        .output()
        .unwrap();
    assert_report(&fixture, &output);
}

macro_rules! case {
    ($name:ident, $builder:expr) => {
        mod $name {
            use super::*;

            #[test]
            fn installed() {
                let build_fixture: fn(Availability) -> Fixture = $builder;
                assert_validate(build_fixture(Availability::Installed));
            }

            #[test]
            fn missing() {
                let build_fixture: fn(Availability) -> Fixture = $builder;
                assert_validate(build_fixture(Availability::Missing));
            }
        }
    };
}

mod provider_functions {
    use super::*;

    fixtures::provider_function_cases!(case);

    #[test]
    fn row01_row02_anonymous_resource_goal_forms() {
        assert_validate(Fixture::new(
            Availability::Installed,
            "mock.test.resource { name = 'dst' comment = secret(mock.kms.decrypt('AQID')) tags = { k = secret(mock.kms.decrypt('AQID')) } }\n",
        ));
    }

    fn module_provider_function(instance: &str) -> Fixture {
        let routing = if instance == "us" {
            "directives { provider = us }"
        } else {
            ""
        };
        Fixture::new(
            Availability::Installed,
            "let m = use { source = './m' }\nlet child = m { name = 'dst' }\n",
        )
        .file("providers.crn", "provider mock {}\nlet us = provider mock {}\n")
        .file("m/arguments.crn", "arguments { name: String }\n")
        .file(
            "m/main.crn",
            &format!(
                "let dst = mock.test.resource {{ name = name comment = secret({instance}.kms.decrypt('AQID')) {routing} }}\n"
            ),
        )
    }

    #[test]
    fn module_default_instance_follows_existing_resource_routing() {
        assert_validate(module_provider_function("mock"));
    }

    #[test]
    fn module_alias_instance_follows_existing_resource_routing() {
        assert_validate(module_provider_function("us"));
    }

    #[test]
    fn row09_missing_awscc_declaration_is_deferred_to_b() {
        let fixture = Fixture::new(
            Availability::Installed,
            "let dst = awscc.ec2.Vpc { cidr_block = '10.0.0.0/16' tags = { k = secret(awscc.kms.decrypt('AQID')) } }\n",
        )
        .file(
            "providers.crn",
            "provider awscc { source = 'github.com/carina-rs/carina-provider-awscc' version = '=0.1.0' region = 'ap-northeast-1' }\n",
        )
        .reject("Provider 'awscc' not installed. Run `carina init`");
        assert_validate(fixture);
    }

    case!(row47_resource_spelling_keeps_existing_behavior, |a| {
        let fixture = Fixture::new(a, "let dst = mock.kms.decrypt { name = 'dst' }\n");
        match a {
            Availability::Installed => fixture.reject("Unknown resource type: mock.kms.decrypt"),
            Availability::Missing => fixture,
        }
    });

    #[test]
    fn old_decrypt_without_aws_environment_reports_full_migration_message() {
        // The isolated HOME has no AWS config or credentials, inherited AWS_*
        // variables are cleared, and IMDS is disabled by command(). Rejection
        // must come from the spelling, before the credential/network machinery.
        assert_validate(
            Fixture::resource(Availability::Installed, "comment = decrypt('AQID')")
                .reject(OLD_DECRYPT_MESSAGE),
        );
    }

    #[test]
    fn old_decrypt_without_credentials_makes_no_network_call() {
        // All service endpoints are loopback. A request would fail this test
        // without contacting AWS, including during the pre-implementation run.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let fixture = Fixture::resource(Availability::Installed, "comment = decrypt('AQID')")
            .reject(OLD_DECRYPT_MESSAGE);
        let output = command(&fixture)
            .env("AWS_ENDPOINT_URL", &endpoint)
            .env("HTTP_PROXY", &endpoint)
            .env("HTTPS_PROXY", &endpoint)
            .args(["validate", "--json", "."])
            .output()
            .unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "old spelling must be rejected before opening any service connection"
        );
        assert!(!OLD_DECRYPT_MESSAGE.contains("aws"));
        assert_report(&fixture, &output);
    }

    #[test]
    fn row41_loaded_upstream_export_is_still_rejected() {
        let fixture = upstream_argument(Availability::Installed);
        let mut state = serde_json::to_value(carina_state::StateFile::new()).unwrap();
        state["exports"] = serde_json::json!({ "ciphertext": "AQID" });
        std::fs::write(
            fixture.path().join("up/carina.state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        assert_validate(fixture);
    }

    #[test]
    fn row41_loaded_data_source_attribute_is_still_rejected() {
        let fixture = Fixture::resource(
            Availability::Installed,
            "comment = secret(mock.kms.decrypt(roles.names[0]))",
        )
        .file(
            "data.crn",
            "let roles = read mock.iam.Roles { name_regex = 'x' }\n",
        )
        .reject(DATA_ARGUMENT_MESSAGE);
        std::fs::write(
            fixture.path().join("mock-state.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 3,
                "states": {},
                "data_sources": { "iam.Roles.roles": { "name_regex": "x", "names": ["AQID"] } }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_validate(fixture);
    }

    #[test]
    fn valid_provider_function_plan_and_apply_fail_with_temporary_message() {
        // Initialize the built-in mock before adding the new syntax, so this
        // test isolates the execution gate from init's loading slice.
        for args in [
            vec!["plan", "."],
            vec!["plan", "--json", "."],
            vec!["plan", "--out", "plan.json", "."],
            vec!["apply", "--auto-approve", "."],
        ] {
            let fixture = Fixture::resource(Availability::Installed, "comment = 'ordinary'");
            let init = command(&fixture).args(["init", "."]).output().unwrap();
            assert!(init.status.success(), "{}", output_text(&init));
            let fixture = fixture.file(
                "main.crn",
                &resource("comment = secret(mock.kms.decrypt('AQID'))"),
            );
            let output = command(&fixture).args(&args).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(1),
                "{args:?}: {}",
                output_text(&output)
            );
            assert!(
                output_text(&output).contains("provider functions are not supported yet"),
                "{args:?}: {}",
                output_text(&output)
            );
            assert!(
                std::fs::read_to_string(fixture.path().join("mock-operations.log"))
                    .unwrap_or_default()
                    .is_empty(),
                "plan/apply must reject provider calls before provider operations: {args:?}"
            );
            assert!(!fixture.path().join("carina.state.json").exists());
            assert!(!fixture.path().join("plan.json").exists());
        }
    }

    #[test]
    fn formatter_round_trips_provider_function_goal_forms() {
        let fixture = Fixture::new(
            Availability::Installed,
            "let p = 'AQ'\nmock.test.resource {\n  name = 'dst'\n  comment = secret(mock.kms.decrypt('AQID'))\n  tags = {\n    A = secret(mock.kms.decrypt(\"AQID\"))\n    B = secret(us.kms.decrypt(\"${p}ID\", 'alias/k'))\n    C = secret(mock.decrypt(env('CARINA_4759_CIPHERTEXT')))\n    D = secret(mock.kms.Key('AQID'))\n  }\n}\n",
        )
        .file("providers.crn", "provider mock {}\nlet us = provider mock {}\n");
        let mut first_pass = None;
        for _ in 0..2 {
            let output = command(&fixture).args(["fmt", "."]).output().unwrap();
            assert!(output.status.success(), "{}", output_text(&output));
            let actual = std::fs::read_to_string(fixture.path().join("main.crn")).unwrap();
            for expression in [
                "secret(mock.kms.decrypt('AQID'))",
                "secret(us.kms.decrypt(\"${p}ID\", 'alias/k'))",
                "secret(mock.decrypt(env('CARINA_4759_CIPHERTEXT')))",
                "secret(mock.kms.Key('AQID'))",
            ] {
                assert!(
                    actual.contains(expression),
                    "formatter lost {expression}: {actual}"
                );
            }
            if let Some(first) = &first_pass {
                assert_eq!(&actual, first, "formatting must be idempotent");
            } else {
                first_pass = Some(actual);
            }
        }
    }
}
