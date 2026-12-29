//! Unknown upstream payload types must be checked before any provider mutation.
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(directory: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CARINA_MOCK_") {
            command.env_remove(name);
        }
    }
    command
        .current_dir(directory)
        .args(args)
        .env("NO_COLOR", "1")
        .env("CARINA_MOCK_STATE_FILE", directory.join("mock-state.json"))
        .env_remove("CLICOLOR_FORCE")
        .output()
        .unwrap()
}

fn write_export(directory: &Path, payload: serde_json::Value) {
    let mut state = serde_json::to_value(carina_state::StateFile::new()).unwrap();
    state["exports"] = serde_json::json!({ "payload": payload });
    fs::write(
        directory.join("carina.state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
}

fn unknown_collection_stops_before_apply(payload: serde_json::Value) {
    let root = tempfile::tempdir().unwrap();
    let upstream = root.path().join("upstream");
    let downstream = root.path().join("downstream");
    for path in [&upstream, &downstream] {
        fs::create_dir(path).unwrap();
        fs::write(
            path.join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .unwrap();
    }
    // Unannotated upstream exports have InferenceNotRun at downstream validate.
    fs::write(
        upstream.join("main.crn"),
        "exports { payload = 'public' }\n",
    )
    .unwrap();
    fs::write(downstream.join("providers.crn"), "provider mock {}\n").unwrap();
    fs::write(downstream.join("main.crn"), "let up = upstream_state { source = '../upstream' }\nmock.test.resource { name = 'consumer' comment = secret(up.payload) }\n").unwrap();
    write_export(&upstream, serde_json::json!("public"));
    for args in [
        &["init", "."][..],
        &["validate", "."],
        &["plan", "--out", "saved.plan", "."],
    ] {
        assert!(
            run(&downstream, args).status.success(),
            "initial scalar setup failed"
        );
    }
    write_export(&upstream, payload);
    assert!(
        run(&downstream, &["validate", "."]).status.success(),
        "unknown upstream type must pass validate"
    );
    let state_before = fs::read(downstream.join("carina.state.json")).ok();
    let provider_before = fs::read(downstream.join("mock-state.json")).ok();
    for args in [
        &["plan", "."][..],
        &["apply", "--auto-approve", "."],
        &["apply", "--auto-approve", "saved.plan"],
    ] {
        let output = run(&downstream, args);
        assert!(
            !output.status.success(),
            "collection payload must stop before apply"
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            text.contains("secret-position"),
            "missing collection rejection diagnostic"
        );
        assert!(
            !text.contains("COLLECTION_PAYLOAD_CANARY"),
            "payload disclosed"
        );
        assert_eq!(
            fs::read(downstream.join("carina.state.json")).ok(),
            state_before
        );
        assert_eq!(
            fs::read(downstream.join("mock-state.json")).ok(),
            provider_before
        );
    }
}

#[test]
fn unknown_upstream_map_payload_is_rejected_before_live_or_saved_apply() {
    unknown_collection_stops_before_apply(serde_json::json!({ "k": "COLLECTION_PAYLOAD_CANARY" }));
}

#[test]
fn unknown_upstream_list_payload_is_rejected_before_live_or_saved_apply() {
    unknown_collection_stops_before_apply(serde_json::json!(["COLLECTION_PAYLOAD_CANARY"]));
}

#[test]
fn allowed_attribute_secrets_hide_plaintext_and_rehydrate_for_the_provider() {
    const TOKEN: &str = "ATTRIBUTE_SEAM_CANARY";
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("backend.crn"),
        "backend local { path = 'carina.state.json' }\n",
    )
    .unwrap();
    fs::write(project.path().join("providers.crn"), "provider mock {}\n").unwrap();
    fs::write(
        project.path().join("main.crn"),
        r#"
let root = mock.test.resource {
  name = "root"
  comment = secret(upper(env("ATTRIBUTE_SEAM_INPUT")))
  tags = { private = secret(env("ATTRIBUTE_SEAM_INPUT")) pub = "public" }
  lifecycle_configuration = { transition = { storage_class = secret(env("ATTRIBUTE_SEAM_INPUT")) } }
}
let m = use { source = "./m" }
let inst = m { label = "module" }
"#,
    )
    .unwrap();
    fs::create_dir(project.path().join("m")).unwrap();
    fs::write(
        project.path().join("m/main.crn"),
        r#"
arguments { label: String }
mock.test.resource { name = label comment = secret(env("ATTRIBUTE_SEAM_INPUT")) }
"#,
    )
    .unwrap();
    for args in [
        &["init", "."][..],
        &["validate", "."],
        &["plan", "--out", "saved.plan", "."],
        &["apply", "--auto-approve", "saved.plan"],
        &["plan", "."],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(project.path())
            .args(args)
            .env("ATTRIBUTE_SEAM_INPUT", TOKEN)
            .env(
                "CARINA_MOCK_STATE_FILE",
                project.path().join("mock-state.json"),
            )
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .output()
            .unwrap();
        assert!(output.status.success(), "valid attribute fixture failed");
        for bytes in [&output.stdout, &output.stderr] {
            assert!(
                !String::from_utf8_lossy(bytes)
                    .to_ascii_lowercase()
                    .contains(&TOKEN.to_ascii_lowercase()),
                "plaintext disclosed"
            );
        }
    }
    for name in ["carina.state.json", "saved.plan"] {
        let text = fs::read_to_string(project.path().join(name)).unwrap();
        assert!(
            !text.contains(TOKEN),
            "plaintext persisted outside provider transport"
        );
        assert!(
            text.contains("$secret") || text.contains("RedactedSecret"),
            "secret hashes missing"
        );
    }
    let provider: serde_json::Value =
        serde_json::from_slice(&fs::read(project.path().join("mock-state.json")).unwrap()).unwrap();
    let root = provider["states"]
        .as_object()
        .unwrap()
        .values()
        .find(|row| row["name"] == "root")
        .unwrap();
    assert_eq!(root["comment"].as_str(), Some(TOKEN));
    assert_eq!(root["tags"]["private"].as_str(), Some(TOKEN));
    assert_eq!(root["tags"]["pub"], "public");
    assert_eq!(
        root["lifecycle_configuration"]["transition"]["storage_class"].as_str(),
        Some(TOKEN)
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(project.path().join("carina.state.json")).unwrap())
            .unwrap();
    let root = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "root")
        .unwrap();
    for pointer in [
        "/comment/$secret",
        "/tags/private/$secret",
        "/lifecycle_configuration/transition/storage_class/$secret",
    ] {
        assert!(
            root["current"]["attributes"]
                .pointer(pointer)
                .unwrap()
                .is_string()
        );
    }
}
