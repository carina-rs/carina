//! Keep diagnostic collection and public module controls after retiring the old judge.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Output};

fn validate(root: &Path, json: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    command
        .current_dir(root)
        .args(["validate", "."])
        .env("CARINA_BUILTIN_MOCK", "1")
        .env_remove("CARINA_MOCK_UNKNOWN_ATTRS");
    if json {
        command.arg("--json");
    }
    command.output().unwrap()
}

fn assert_private_output(output: &Output, payload: &str) {
    assert!(!String::from_utf8_lossy(&output.stdout).contains(payload));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(payload));
}

#[test]
fn secret_position_does_not_hide_default_tag_diagnostics_or_duplicate_findings() {
    let fixture = tempfile::tempdir().unwrap();
    let payload = format!(
        "routing-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    std::fs::write(
        fixture.path().join("providers.crn"),
        "provider mock { default_tags = { Owner = seed.identifier } }",
    )
    .unwrap();
    std::fs::write(
        fixture.path().join("main.crn"),
        format!(
            "let seed = mock.test.resource {{ name = \"seed\" comment = secret({payload:?}) }}\nfn read_comment(): String {{ seed.comment }}\n"
        ),
    )
    .unwrap();
    for json in [false, true] {
        let output = validate(fixture.path(), json);
        assert_eq!(output.status.code(), Some(1));
        assert_private_output(&output, &payload);
        if json {
            assert!(output.stderr.is_empty());
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let errors = report["errors"].as_array().unwrap();
            assert_eq!(errors.len(), 2);
            assert_eq!(
                errors
                    .iter()
                    .filter(|error| error["code"] == "secret-reference")
                    .count(),
                1
            );
            assert_eq!(
                errors
                    .iter()
                    .filter(|error| error["message"].as_str().unwrap().contains("default_tags"))
                    .count(),
                1
            );
            assert_eq!(
                errors
                    .iter()
                    .map(serde_json::to_string)
                    .collect::<Result<HashSet<_>, _>>()
                    .unwrap()
                    .len(),
                errors.len()
            );
        } else {
            let text = String::from_utf8(output.stderr).unwrap();
            assert!(text.contains(
                carina_core::validation::secret_uses::SecretUseCode::SecretReference.message()
            ));
            assert!(text.contains("default_tags"));
        }
    }
}

#[test]
fn ordinary_root_errors_still_collect_module_secret_reference_findings() {
    let fixture = tempfile::tempdir().unwrap();
    let payload = format!(
        "routing-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    std::fs::create_dir_all(fixture.path().join("component")).unwrap();
    std::fs::write(
        fixture.path().join("main.crn"),
        "provider mock {}\nlet component = use { source = \"./component\" }\nlet instance = component {}\nlet root = mock.test.resource { name = \"root\" unexpected_attribute = true }\n",
    )
    .unwrap();
    std::fs::write(
        fixture.path().join("component/main.crn"),
        format!("attributes {{ ready: Bool = true }}\nlet src = mock.test.resource {{ name = \"source\" comment = secret({payload:?}) }}\nlet sink = mock.test.resource {{ name = \"reader\" comment = \"public\" }}\nfn read_comment(): String {{ src.comment }}\n"),
    )
    .unwrap();
    let output = validate(fixture.path(), true);
    assert_eq!(output.status.code(), Some(1));
    assert_private_output(&output, &payload);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(
        errors
            .iter()
            .filter(|error| error["code"] == "secret-reference")
            .count(),
        1
    );
    assert!(errors.iter().any(|error| {
        error["message"]
            .as_str()
            .unwrap()
            .contains("unexpected_attribute")
    }));
}

#[test]
fn public_module_instance_remains_valid() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(fixture.path().join("component")).unwrap();
    std::fs::write(
        fixture.path().join("main.crn"),
        "provider mock {}\nlet component = use { source = \"./component\" }\nlet instance = component {}\n",
    )
    .unwrap();
    std::fs::write(
        fixture.path().join("component/main.crn"),
        "attributes { ready: Bool = true }\nlet src = mock.test.resource { name = \"source\" comment = \"public\" }\nlet sink = mock.test.resource { name = \"reader\" comment = src.comment }\n",
    )
    .unwrap();
    assert!(validate(fixture.path(), false).status.success());
    assert!(validate(fixture.path(), true).status.success());
}
