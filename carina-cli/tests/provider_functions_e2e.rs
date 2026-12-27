//! Provider-call syntax and declarations through the real binary and multi-file projects.

#[path = "support/provider_functions.rs"]
mod fixtures;

use carina_core::test_utils::loopback::LoopbackListener;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

#[path = "support/provider_function_command.rs"]
mod runtime;
use runtime::{command, install_empty_function_provider, output_text};

use fixtures::*;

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
        Expected::AnonymousFunctionCollision => {
            assert_eq!(output.status.code(), Some(1), "{text}");
            let message = errors
                .iter()
                .find_map(|finding| {
                    finding["message"]
                        .as_str()
                        .filter(|message| message.starts_with(ANONYMOUS_FUNCTION_COLLISION_PREFIX))
                })
                .unwrap_or_else(|| panic!("expected the anonymous identity collision: {text}"));
            assert_anonymous_function_collision(message);
        }
        Expected::Accept | Expected::MissingResourceSchema(_) => {
            if let Expected::MissingResourceSchema(instance) = &fixture.expected {
                assert!(
                    !text.contains(&format!(
                        "{instance}.kms.decrypt is a function, not a resource type"
                    )),
                    "an unavailable schema must not classify the name as a declared function: {text}"
                );
            }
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
        Expected::Message(expected) | Expected::SingleMessage(expected) => {
            assert_eq!(output.status.code(), Some(1), "{text}");
            if matches!(fixture.expected, Expected::SingleMessage(_)) {
                assert_eq!(errors.len(), 1, "{text}");
            }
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
    install_empty_function_provider(&fixture);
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
    fixtures::provider_module_declaration_cases!(case);

    #[test]
    fn anonymous_alias_function_block_has_only_its_role_diagnostic() {
        assert_validate(Fixture::new(Availability::Installed, "us.kms.decrypt { name = 'dst' }\n")
            .file("aliases.crn", "let us = provider mock {}\n")
            .reject_resource_when_schema_available("us.kms.decrypt is a function, not a resource type; write it as secret(us.kms.decrypt(...)) in an attribute value", "us"));
    }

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
    fn row09_uninstalled_provider_defers_declaration_check() {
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
        let listener = LoopbackListener::bind().unwrap();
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
            listener.accept_within(Duration::ZERO).unwrap_err().kind(),
            ErrorKind::TimedOut,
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
    fn valid_provider_function_plan_and_apply_execute_as_secrets() {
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
            assert!(
                output.status.success(),
                "{args:?}: {}",
                output_text(&output)
            );
            assert!(!output_text(&output).contains("mock-decrypted:AQID"));
            let operations =
                std::fs::read_to_string(fixture.path().join("mock-operations.log")).unwrap();
            assert_eq!(
                operations
                    .lines()
                    .filter(|line| line.starts_with("call_function "))
                    .collect::<Vec<_>>(),
                ["call_function mock.kms.decrypt"]
            );
            assert_eq!(
                fixture.path().join("carina.state.json").exists(),
                args[0] == "apply"
            );
            assert_eq!(
                fixture.path().join("plan.json").exists(),
                args.contains(&"--out")
            );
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
