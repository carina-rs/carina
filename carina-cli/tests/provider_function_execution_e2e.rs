//! Provider functions execute only through authored secret positions (carina#4759 B).

#[path = "support/provider_functions.rs"]
#[allow(dead_code, unused_imports, unused_macros)]
mod fixtures;
#[path = "support/provider_function_command.rs"]
mod runtime;

use std::fs;
use std::path::Path;
use std::process::Output;

use carina_core::value::PERSISTED_SECRET_KEY;
use fixtures::*;
use runtime::{
    bounded_output, command, initialize, install_empty_function_provider, output_text, run, success,
};
use serde_json::{Value, json};

const CIPHERTEXT: &str = "PF4759_ENCRYPTED_INPUT";
// The offline mock's deterministic transform. The plaintext is never authored.
const PLAINTEXT: &str = "mock-decrypted:PF4759_ENCRYPTED_INPUT";
const CHANGED: &str = "PF4759_CHANGED_PRIVATE_RESULT";
const OTHER_PLAINTEXT: &str = "mock-decrypted:PF4759_OTHER_INPUT";
const BODY: &str = "comment = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT'))";
const TRACE: &str = "warn,carina=trace,carina_cli=trace,carina_core=trace,carina_plugin_host=trace,carina_plugin_sdk=trace,carina_provider_mock=trace,carina_provider_protocol=trace,carina_provider_resolver=trace,carina_state=trace";

fn project(body: &str) -> Fixture {
    let fixture = Fixture::resource(Availability::Installed, "comment = 'ordinary'");
    success(&run(&fixture, &["init", "."]));
    fixture.file("main.crn", &resource(body))
}

fn traced(fixture: &Fixture, args: &[&str], controls: &[(&str, String)]) -> Output {
    let mut cmd = command(fixture);
    cmd.args(args)
        .env("RUST_LOG", TRACE)
        .env("CARINA_WASI_HTTP_TRACE", "1");
    for (name, value) in controls {
        cmd.env(name, value);
    }
    // Use the same bounded child ownership as other secret e2e tests.
    bounded_output(&mut cmd)
}

fn log(fixture: &Fixture) -> String {
    fs::read_to_string(fixture.path().join("mock-operations.log")).unwrap_or_default()
}

fn calls(fixture: &Fixture) -> Vec<String> {
    log(fixture)
        .lines()
        .filter(|line| line.starts_with("call_function "))
        .map(str::to_owned)
        .collect()
}

fn reset_log(fixture: &Fixture) {
    fs::write(fixture.path().join("mock-operations.log"), "").unwrap();
}

fn private_output(fixture: &Fixture, output: &Output) {
    for value in [PLAINTEXT, CHANGED, OTHER_PLAINTEXT] {
        assert!(
            !output_text(output).contains(value),
            "plaintext in command output"
        );
        assert!(
            !log(fixture).contains(value),
            "plaintext in mock operations log"
        );
    }
}

fn private_file(fixture: &Fixture, name: &str) -> Value {
    let bytes = fs::read(fixture.path().join(name)).unwrap();
    for value in [PLAINTEXT, CHANGED, OTHER_PLAINTEXT] {
        assert!(
            !String::from_utf8_lossy(&bytes).contains(value),
            "plaintext in {name}"
        );
    }
    serde_json::from_slice(&bytes).unwrap()
}

fn state_hash(fixture: &Fixture) -> String {
    state_hash_at(fixture, "comment")
}

fn state_hash_at(fixture: &Fixture, attribute: &str) -> String {
    let state = private_file(fixture, "carina.state.json");
    let marker = &state["resources"][0]["current"]["attributes"][attribute];
    assert_eq!(
        marker.as_object().unwrap().len(),
        1,
        "state must retain only the secret hash"
    );
    let hash = marker[PERSISTED_SECRET_KEY].as_str().unwrap();
    assert!(hash.starts_with("$argon2id$"));
    hash.to_owned()
}

#[test]
fn provider_functions_plan_calls_once_and_displays_a_secret() {
    let fixture = project(BODY);
    let output = traced(&fixture, &["plan", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    let text = output_text(&output);
    assert!(
        text.contains("comment") && text.contains("(secret)"),
        "{text}"
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    assert!(!fixture.path().join("carina.state.json").exists());
}

#[test]
fn provider_functions_json_plan_calls_once_without_plaintext() {
    let fixture = project(BODY);
    let output = traced(&fixture, &["plan", "--json", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    let plan: Value = serde_json::from_slice(&output.stdout).expect("plan --json is valid JSON");
    assert!(
        plan["sorted_resources"][0]["attributes"]["comment"]["RedactedSecret"]["hash"]
            .as_str()
            .unwrap()
            .starts_with("$argon2id$")
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
}

#[test]
fn provider_functions_saved_apply_recalls_and_preserves_the_secret_hash() {
    let fixture = project(BODY);
    let output = traced(&fixture, &["plan", "--out", "plan.json", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    let plan = private_file(&fixture, "plan.json");
    let hash = plan["sorted_resources"][0]["attributes"]["comment"]["RedactedSecret"]["hash"]
        .as_str()
        .expect("saved plan carries a typed secret digest")
        .to_owned();
    reset_log(&fixture);
    let output = traced(&fixture, &["apply", "plan.json", "--auto-approve"], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    assert_eq!(
        state_hash(&fixture),
        hash,
        "verification must reuse the verified plan digest"
    );
    let operations = log(&fixture);
    assert!(operations.find("call_function ").unwrap() < operations.find("create ").unwrap());
    // The canary really reached the mock backend; masking an unresolved value is insufficient.
    assert!(
        fs::read_to_string(fixture.path().join("mock-state.json"))
            .unwrap()
            .contains(PLAINTEXT)
    );
}

#[test]
fn provider_functions_saved_apply_rejects_changed_result_before_mutation() {
    let fixture = project(BODY);
    success(&run(&fixture, &["plan", "--out", "plan.json", "."]));
    let state_before = fs::read(fixture.path().join("carina.state.json")).ok();
    let provider_before = fs::read(fixture.path().join("mock-state.json")).ok();
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["apply", "plan.json", "--auto-approve"],
        &[(
            "CARINA_MOCK_FUNCTION_RESULT_JSON",
            json!(CHANGED).to_string(),
        )],
    );
    private_output(&fixture, &output);
    assert!(!output.status.success());
    let text = output_text(&output);
    let reason = "the secret changed since the plan was created";
    assert_eq!(text.matches(reason).count(), 1, "{text}");
    assert!(text.contains("carina plan"), "{text}");
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    assert!(
        !log(&fixture).lines().any(|line| line.starts_with("create ")
            || line.starts_with("update ")
            || line.starts_with("delete "))
    );
    assert_eq!(
        fs::read(fixture.path().join("carina.state.json")).ok(),
        state_before
    );
    assert_eq!(
        fs::read(fixture.path().join("mock-state.json")).ok(),
        provider_before
    );
}

#[test]
fn provider_functions_live_apply_calls_once_and_persists_only_the_hash() {
    let fixture = project(BODY);
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    state_hash(&fixture);
    assert!(
        fs::read_to_string(fixture.path().join("mock-state.json"))
            .unwrap()
            .contains(PLAINTEXT)
    );
}

#[test]
fn row62_reencrypting_an_anonymous_function_preserves_its_address() {
    let fixture = project(BODY).file(
        "main.crn",
        "mock.test.resource { name = secret(mock.kms.decrypt('C1')) }\n",
    );
    let controls = [(
        "CARINA_MOCK_FUNCTION_RESULT_JSON",
        json!(PLAINTEXT).to_string(),
    )];
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &controls);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    // Check the authored secret position independently of the mock's
    // name-derived identifier output, whose sensitivity is a separate policy.
    let state_before: Value =
        serde_json::from_slice(&fs::read(fixture.path().join("carina.state.json")).unwrap())
            .unwrap();
    let identity = state_before["resources"][0]["identity"].as_str().unwrap();
    assert!(identity.starts_with("mock_test_resource_"));
    let name = &state_before["resources"][0]["current"]["attributes"]["name"];
    assert_eq!(name.as_object().unwrap().len(), 1);
    assert!(
        name[PERSISTED_SECRET_KEY]
            .as_str()
            .unwrap()
            .starts_with("$argon2id$")
    );
    let fixture = fixture.file(
        "main.crn",
        "mock.test.resource { name = secret(mock.kms.decrypt('C2')) }\n",
    );
    reset_log(&fixture);
    let output = traced(&fixture, &["plan", "--out", "plan.json", "."], &controls);
    private_output(&fixture, &output);
    success(&output);
    let text = output_text(&output);
    assert!(
        text.contains("No changes. Infrastructure is up-to-date."),
        "{text}"
    );
    assert!(
        !text.contains("moved from:"),
        "an unchanged address needs no reconciliation: {text}"
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    let plan: Value =
        serde_json::from_slice(&fs::read(fixture.path().join("plan.json")).unwrap()).unwrap();
    assert_eq!(
        plan["sorted_resources"][0]["id"]["identity"], identity,
        "re-encryption must preserve the authored anonymous address"
    );
    assert!(
        plan["sorted_resources"][0]["attributes"]["name"]["RedactedSecret"]["hash"]
            .as_str()
            .unwrap()
            .starts_with("$argon2id$")
    );
    for line in text
        .lines()
        .filter(|line| line.contains("No changes") || line.starts_with("Plan:"))
    {
        eprintln!("Measured re-encryption plan: {line}");
    }
}

#[test]
fn provider_functions_map_literal_value_is_secret() {
    let fixture = project("tags = { k = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT')) }");
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    let state = private_file(&fixture, "carina.state.json");
    assert!(
        state["resources"][0]["current"]["attributes"]["tags"]["k"][PERSISTED_SECRET_KEY]
            .as_str()
            .unwrap()
            .starts_with("$argon2id$")
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
}

#[test]
fn provider_functions_one_word_and_optional_argument_dispatch() {
    for expression in [
        "mock.decrypt('PF4759_ENCRYPTED_INPUT')",
        "mock.kms.decrypt('PF4759_ENCRYPTED_INPUT', 'alias/test')",
    ] {
        let fixture = project(&format!("comment = secret({expression})"));
        let output = traced(&fixture, &["plan", "."], &[]);
        private_output(&fixture, &output);
        success(&output);
        assert_eq!(calls(&fixture).len(), 1);
    }
}

#[test]
fn provider_functions_validate_does_not_call() {
    let fixture = project(BODY);
    let output = traced(
        &fixture,
        &["validate", "--json", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    success(&output);
    assert!(calls(&fixture).is_empty());
    assert!(
        log(&fixture).is_empty(),
        "validation must perform no provider operations"
    );
}

#[test]
fn provider_functions_resolves_public_expression_arguments_before_dispatch() {
    for expression in [
        "p",
        "env('CARINA_4759_CIPHERTEXT')",
        "\"${prefix}INPUT\"",
        "ciphertext('pf4759_encrypted_input')",
    ] {
        let fixture = project(&format!("comment = secret(mock.kms.decrypt({expression}))"))
            .file(
                "locals.crn",
                "let p = 'PF4759_ENCRYPTED_INPUT'\nlet prefix = 'PF4759_ENCRYPTED_'\n",
            )
            .file(
                "functions.crn",
                "fn ciphertext(c: String): String { upper(c) }\n",
            );
        let output = traced(
            &fixture,
            &["apply", "--auto-approve", "."],
            &[("CARINA_4759_CIPHERTEXT", CIPHERTEXT.into())],
        );
        private_output(&fixture, &output);
        success(&output);
        assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
        state_hash(&fixture);
        assert!(
            fs::read_to_string(fixture.path().join("mock-state.json"))
                .unwrap()
                .contains(PLAINTEXT)
        );
    }
}

fn readonly_does_not_call(args: &[&str]) -> Fixture {
    let fixture = project(BODY);
    let seed = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &seed);
    success(&seed);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    state_hash(&fixture);
    assert!(
        fs::read_to_string(fixture.path().join("mock-state.json"))
            .unwrap()
            .contains(PLAINTEXT)
    );
    reset_log(&fixture);
    let output = traced(
        &fixture,
        args,
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    private_output(&fixture, &output);
    success(&output);
    assert!(
        calls(&fixture).is_empty(),
        "read-only desired configuration must not execute functions"
    );
    assert!(!log(&fixture).contains("normalize_desired "));
    fixture
}

#[test]
fn provider_functions_destroy_does_not_call() {
    let fixture = readonly_does_not_call(&["destroy", "--auto-approve", "."]);
    let state = private_file(&fixture, "carina.state.json");
    assert!(state["resources"].as_array().unwrap().is_empty(), "{state}");
}

#[test]
fn provider_functions_state_refresh_does_not_call() {
    let fixture = readonly_does_not_call(&["state", "refresh", "."]);
    state_hash(&fixture);
}

const REFRESHED_COMPUTED_VALUE: &str = "REFRESHED_DURING_DATA_SOURCE_SKIP";
const FUNCTION_INPUT_REFRESH_NOTICE: &str = "Warning: skipped refreshing data source mock.iam.Roles.roles because its inputs depend on missing or deferred state bindings: unknown(provider function call)";

fn data_source_refresh_fixture() -> Fixture {
    let fixture = project(BODY);
    fs::write(fixture.path().join("mock-state.json"), json!({"version": 3, "states": {}, "data_sources": {"iam.Roles.roles": {"names": ["example"]}}}).to_string()).unwrap();
    let seed = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &seed);
    success(&seed);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    state_hash(&fixture);
    let path = fixture.path().join("mock-state.json");
    let mut backend: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut updated = 0;
    for attributes in backend["states"].as_object_mut().unwrap().values_mut() {
        if attributes["name"] == "dst" {
            attributes["computed"] = json!(REFRESHED_COMPUTED_VALUE);
            updated += 1;
        }
    }
    assert_eq!(updated, 1);
    fs::write(path, serde_json::to_vec(&backend).unwrap()).unwrap();
    fixture
}

fn assert_managed_data_source_fixture_refreshed(fixture: &Fixture, original_hash: &str) {
    let state = private_file(fixture, "carina.state.json");
    let dst = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["resource_type"] == "test.resource" && row["identity"] == "dst")
        .expect("the managed resource survives refresh");
    assert_eq!(
        dst["current"]["attributes"]["computed"],
        REFRESHED_COMPUTED_VALUE
    );
    assert_eq!(state_hash(fixture), original_hash);
    assert!(
        log(fixture)
            .lines()
            .any(|line| line == "read test.resource.dst")
    );
    assert!(calls(fixture).is_empty());
}

#[test]
fn round6_data_source_refresh_defers_provider_function_input_without_calling() {
    let fixture = data_source_refresh_fixture()
        .file("data.crn", "let roles = read mock.iam.Roles { name_regex = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT')) }\n");
    let hash = state_hash(&fixture);
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["state", "refresh", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    private_output(&fixture, &output);
    success(&output);
    let text = output_text(&output);
    let notices = text
        .lines()
        .filter(|line| line.starts_with("Warning: skipped refreshing data source"))
        .collect::<Vec<_>>();
    assert_eq!(notices, [FUNCTION_INPUT_REFRESH_NOTICE], "{text}");
    assert!(
        !log(&fixture)
            .lines()
            .any(|line| line == "read iam.Roles.roles")
    );
    assert_managed_data_source_fixture_refreshed(&fixture, &hash);
    eprintln!("Measured provider-call deferral notice: {FUNCTION_INPUT_REFRESH_NOTICE}");
}

#[test]
fn round6_data_source_refresh_reads_literal_inputs() {
    let fixture = data_source_refresh_fixture().file(
        "data.crn",
        "let roles = read mock.iam.Roles { name_regex = 'public-query' }\n",
    );
    let hash = state_hash(&fixture);
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["state", "refresh", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    private_output(&fixture, &output);
    success(&output);
    assert!(!output_text(&output).contains("skipped refreshing data source"));
    assert!(
        log(&fixture)
            .lines()
            .any(|line| line == "read iam.Roles.roles"),
        "{}",
        log(&fixture)
    );
    assert_managed_data_source_fixture_refreshed(&fixture, &hash);
}

#[test]
fn round6_data_source_refresh_keeps_apply_time_deferral_notice() {
    let fixture = data_source_refresh_fixture()
        .file(
            "producer.crn",
            "let producer = mock.test.resource { name = 'producer' }\n",
        )
        .file(
            "data.crn",
            "let roles = read mock.iam.Roles { name_regex = producer.identifier }\n",
        );
    let hash = state_hash(&fixture);
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["state", "refresh", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    private_output(&fixture, &output);
    success(&output);
    let text = output_text(&output);
    let notices = text
        .lines()
        .filter(|line| line.starts_with("Warning: skipped refreshing data source"))
        .collect::<Vec<_>>();
    assert_eq!(
        notices,
        [
            "Warning: skipped refreshing data source mock.iam.Roles.roles because its inputs depend on missing or deferred state bindings: producer.identifier"
        ],
        "{text}"
    );
    assert!(
        !log(&fixture)
            .lines()
            .any(|line| line == "read iam.Roles.roles")
    );
    assert_managed_data_source_fixture_refreshed(&fixture, &hash);
}

#[test]
fn round6_resolved_data_source_provider_input_is_read_at_plan_and_apply() {
    for args in [vec!["plan", "."], vec!["apply", "--auto-approve", "."]] {
        let fixture = data_source_refresh_fixture()
            .file("data.crn", "let roles = read mock.iam.Roles { name_regex = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT')) }\n");
        reset_log(&fixture);
        let output = traced(&fixture, &args, &[]);
        private_output(&fixture, &output);
        success(&output);
        assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
        assert!(
            log(&fixture)
                .lines()
                .any(|line| line == "read iam.Roles.roles"),
            "{}",
            log(&fixture)
        );
        assert!(!output_text(&output).contains("skipped refreshing data source"));
        state_hash(&fixture);
    }
}

fn unbound_function_loop(source: &str, ciphertext: &str) -> String {
    format!(
        "for x in {source} {{ mock.test.resource {{ name = secret(mock.kms.decrypt('{ciphertext}')) }} }}\n"
    )
}

fn unbound_function_project(source: &str, ciphertext: &str) -> Fixture {
    project(BODY)
        .file(
            "producer.crn",
            "let producer = mock.test.deferred_source { name = 'producer' }\n",
        )
        .file("main.crn", &unbound_function_loop(source, ciphertext))
}

fn unbound_controls() -> [(&'static str, String); 2] {
    [
        ("CARINA_MOCK_GENERATED_STRINGS", json!(["only"]).to_string()),
        (
            "CARINA_MOCK_FUNCTION_RESULT_JSON",
            json!(PLAINTEXT).to_string(),
        ),
    ]
}

fn unbound_child_identity(fixture: &Fixture) -> String {
    // The mock's name-derived identifier is independent of this identity test.
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.path().join("carina.state.json")).unwrap())
            .unwrap();
    let children = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["resource_type"] == "test.resource")
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 1, "{state}");
    let name = &children[0]["current"]["attributes"]["name"];
    assert_eq!(name.as_object().unwrap().len(), 1);
    assert!(
        name[PERSISTED_SECRET_KEY]
            .as_str()
            .unwrap()
            .starts_with("$argon2id$")
    );
    children[0]["identity"].as_str().unwrap().to_owned()
}

#[test]
fn round5_unbound_deferred_function_reencryption_has_no_changes() {
    let fixture = unbound_function_project("producer.generated_strings", "C1");
    let output = traced(
        &fixture,
        &["apply", "--auto-approve", "."],
        &unbound_controls(),
    );
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    let identity = unbound_child_identity(&fixture);
    let fixture = fixture.file(
        "main.crn",
        &unbound_function_loop("producer.generated_strings", "C2"),
    );
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["plan", "--out", "plan.json", "."],
        &unbound_controls(),
    );
    private_output(&fixture, &output);
    success(&output);
    let text = output_text(&output);
    assert!(
        text.contains("No changes. Infrastructure is up-to-date."),
        "{text}"
    );
    assert!(!text.contains("moved from:"), "{text}");
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    let plan: Value =
        serde_json::from_slice(&fs::read(fixture.path().join("plan.json")).unwrap()).unwrap();
    let child = plan["sorted_resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"]["resource_type"] == "test.resource")
        .unwrap();
    assert_eq!(child["id"]["identity"], identity);
    eprintln!("Measured unbound deferred re-encryption: No changes. Infrastructure is up-to-date.");
}

#[test]
fn round5_known_and_deferred_loops_use_the_same_function_identity() {
    let mut identities = Vec::new();
    for source in ["['only']", "producer.generated_strings"] {
        let fixture = unbound_function_project(source, "C1");
        let output = traced(
            &fixture,
            &["apply", "--auto-approve", "."],
            &unbound_controls(),
        );
        private_output(&fixture, &output);
        success(&output);
        assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
        identities.push(unbound_child_identity(&fixture));
    }
    assert_eq!(
        identities[0], identities[1],
        "resolution timing must not change identity"
    );
    assert_eq!(identities[0], "mock_test_resource_131c7347");
}

#[test]
fn round5_deferred_children_with_different_ciphertexts_collide() {
    let fixture = unbound_function_project("producer.generated_strings", "C1").file("main.crn", "");
    success(&traced(
        &fixture,
        &["apply", "--auto-approve", "."],
        &unbound_controls(),
    ));
    let fixture = fixture.file(
        "main.crn",
        &(unbound_function_loop("producer.generated_strings", "C1")
            + &unbound_function_loop("producer.generated_strings", "C2")),
    );
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["plan", "."],
        &[("CARINA_MOCK_GENERATED_STRINGS", json!(["only"]).to_string())],
    );
    assert!(!output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(text.contains("unbound `for`"), "{text}");
    assert_eq!(
        text.matches("have identical stable identity inputs.")
            .count(),
        2,
        "{text}"
    );
    assert!(
        !text.contains("mock-decrypted:C1") && !text.contains("mock-decrypted:C2"),
        "{text}"
    );
    assert_eq!(
        calls(&fixture).len(),
        2,
        "distinct arguments must not share an execution cache entry"
    );
}

#[test]
fn round5_simhash_rename_uses_provider_function_identity_label() {
    let expression = |ciphertext: &str| {
        format!("mock.example.thing {{ name = secret(mock.kms.decrypt('{ciphertext}')) }}\n")
    };
    let fixture = project(BODY).file("main.crn", &expression("C1"));
    let controls = [(
        "CARINA_MOCK_FUNCTION_RESULT_JSON",
        json!(PLAINTEXT).to_string(),
    )];
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &controls);
    private_output(&fixture, &output);
    success(&output);
    let before = private_file(&fixture, "carina.state.json");
    let identity = before["resources"][0]["identity"].as_str().unwrap();
    assert_eq!(
        identity.rsplit('_').next().unwrap().len(),
        16,
        "the fixture must exercise SimHash"
    );
    let fixture = fixture.file("main.crn", &format!("let renamed = {}", expression("C2")));
    reset_log(&fixture);
    let output = traced(&fixture, &["plan", "--out", "plan.json", "."], &controls);
    private_output(&fixture, &output);
    success(&output);
    let text = output_text(&output);
    assert!(
        text.contains("Plan: 0 to add, 0 to change, 0 to destroy, 1 to move."),
        "{text}"
    );
    assert!(
        text.contains(identity) && text.contains("moved from:"),
        "{text}"
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    private_file(&fixture, "plan.json");
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["apply", "plan.json", "--auto-approve"],
        &controls,
    );
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    assert!(
        !log(&fixture).lines().any(|line| line.starts_with("create ")
            || line.starts_with("update ")
            || line.starts_with("delete "))
    );
    let after = private_file(&fixture, "carina.state.json");
    assert_eq!(after["resources"][0]["identity"], "renamed");
    state_hash_at(&fixture, "name");
    eprintln!(
        "Measured function SimHash rename: Plan: 0 to add, 0 to change, 0 to destroy, 1 to move."
    );
}

#[test]
fn provider_functions_alias_routes_independently_of_resource_instance() {
    let fixture = project("comment = secret(us.kms.decrypt('PF4759_ENCRYPTED_INPUT'))")
        .file("aliases.crn", "let us = provider mock {}\n");
    for args in [
        vec!["plan", "--out", "plan.json", "."],
        vec!["apply", "plan.json", "--auto-approve"],
    ] {
        reset_log(&fixture);
        let output = traced(&fixture, &args, &[]);
        private_output(&fixture, &output);
        success(&output);
        assert_eq!(calls(&fixture), ["call_function us.kms.decrypt"]);
        private_file(&fixture, "plan.json");
    }
    state_hash(&fixture);
}

#[test]
fn provider_functions_default_and_alias_are_distinct_call_instances() {
    let fixture = project("comment = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT')) tags = { k = secret(us.kms.decrypt('PF4759_ENCRYPTED_INPUT')) }")
        .file("aliases.crn", "let us = provider mock {}\n");
    let output = traced(&fixture, &["plan", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    let mut recorded = calls(&fixture);
    recorded.sort();
    assert_eq!(
        recorded,
        [
            "call_function mock.kms.decrypt",
            "call_function us.kms.decrypt"
        ]
    );
}

#[test]
fn provider_functions_distinct_arguments_do_not_share_a_cached_result() {
    let fixture = project(
        "comment = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT')) tags = { k = secret(mock.kms.decrypt('PF4759_OTHER_INPUT')) }",
    );
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(
        calls(&fixture),
        [
            "call_function mock.kms.decrypt",
            "call_function mock.kms.decrypt"
        ]
    );
    state_hash(&fixture);
    let backend = fs::read_to_string(fixture.path().join("mock-state.json")).unwrap();
    assert!(backend.contains(PLAINTEXT) && backend.contains(OTHER_PLAINTEXT));
}

fn module_routes(instance: &str) {
    let fixture = project("comment = 'root'")
        .file("aliases.crn", "let us = provider mock {}\n")
        .file(
            "main.crn",
            "let m = use { source = './m' }\nlet child = m {}\n",
        )
        .file(
            "m/main.crn",
            &resource(&format!(
                "comment = secret({instance}.kms.decrypt('PF4759_ENCRYPTED_INPUT'))"
            )),
        )
        .file(
            "m/attributes.crn",
            "attributes { label: String = 'child' }\n",
        );
    for args in [
        vec!["plan", "--out", "plan.json", "."],
        vec!["apply", "plan.json", "--auto-approve"],
    ] {
        reset_log(&fixture);
        let output = traced(&fixture, &args, &[]);
        private_output(&fixture, &output);
        success(&output);
        assert_eq!(
            calls(&fixture),
            [format!("call_function {instance}.kms.decrypt")]
        );
        private_file(&fixture, "plan.json");
    }
    state_hash(&fixture);
}

#[test]
fn provider_functions_module_routes_default_instance() {
    module_routes("mock");
}

#[test]
fn provider_functions_module_routes_alias_instance() {
    module_routes("us");
}

#[test]
fn provider_functions_create_error_preserves_public_arguments_and_masks_the_result() {
    // The argument 'pf4791_arg' deliberately matches the resource name because the
    // mock's create failure echoes the resource address, exposing the argument text.
    // Renaming only one would make this visibility check vacuous.
    let fixture = project(BODY).file(
        "main.crn",
        "let pf4791_arg = mock.test.resource {\n  name = 'pf4791_arg'\n  comment = secret(mock.kms.decrypt('pf4791_arg'))\n}\n",
    );
    let output = traced(
        &fixture,
        &["apply", "--auto-approve", "."],
        &[(
            "CARINA_MOCK_CREATE_FAIL_FOR",
            "test.resource.pf4791_arg".into(),
        )],
    );
    private_output(&fixture, &output);
    assert!(!output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(
        !text.contains("mock-decrypted:pf4791_arg"),
        "plaintext in command output"
    );
    assert!(
        text.contains("requested create failure for test.resource.pf4791_arg"),
        "{text}"
    );
}

#[test]
fn provider_functions_mock_error_without_echoed_arguments_is_rendered_once() {
    let fixture = project(BODY);
    let output = traced(
        &fixture,
        &["plan", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    private_output(&fixture, &output);
    assert!(!output.status.success());
    let text = output_text(&output);
    assert_eq!(
        text.matches("intentional mock function failure").count(),
        1,
        "{text}"
    );
    assert!(
        !text.contains(CIPHERTEXT),
        "provider error echoed function arguments"
    );
    assert!(
        !log(&fixture).contains(CIPHERTEXT),
        "operation log echoed function arguments"
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    assert!(!fixture.path().join("carina.state.json").exists());
}

#[test]
fn round3_provider_collection_results_violate_the_return_declaration() {
    for value in [
        json!(["X"]),
        json!({"private": PLAINTEXT}),
        json!([PLAINTEXT]),
    ] {
        let fixture = project(BODY);
        let output = traced(
            &fixture,
            &["plan", "."],
            &[("CARINA_MOCK_FUNCTION_RESULT_JSON", value.to_string())],
        );
        private_output(&fixture, &output);
        assert!(!output.status.success());
        let text = output_text(&output);
        assert_eq!(
            text.matches("provider function returned a value outside its declared return type")
                .count(),
            1,
            "{text}"
        );
        assert!(!text.contains(COLLECTION_MESSAGE), "{text}");
        assert!(text.contains("mock.test.resource.dst.comment"), "{text}");
        assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
        assert!(!fixture.path().join("carina.state.json").exists());
    }
}

#[test]
fn round3_provider_functions_init_does_not_call() {
    let fixture = Fixture::resource(Availability::Installed, BODY);
    let output = traced(
        &fixture,
        &["init", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    private_output(&fixture, &output);
    success(&output);
    assert!(
        log(&fixture).is_empty(),
        "init must perform no provider operations"
    );
}

#[test]
fn round3_provider_functions_deps_does_not_call() {
    let fixture = project(BODY);
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["deps", "--json", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL", "true".into())],
    );
    private_output(&fixture, &output);
    success(&output);
    assert!(
        log(&fixture).is_empty(),
        "deps must perform no provider operations"
    );
}

fn saved_apply_matches_create_only_function_move(instance: &str, in_module: bool) {
    let routing = if instance == "us" {
        "directives { provider = us }"
    } else {
        ""
    };
    let expression = format!(
        "mock.test.deferred_source {{ name = 'function-move' replacement_options = {{ ciphertext = secret({instance}.kms.decrypt('{CIPHERTEXT}')) }} {routing} }}\n"
    );
    let mut fixture = project(BODY).file("aliases.crn", "let us = provider mock {}\n");
    let resource_file = if in_module {
        fixture = fixture
            .file(
                "main.crn",
                "let m = use { source = './m' }\nlet child = m {}\n",
            )
            .file(
                "m/attributes.crn",
                "attributes { label: String = 'child' }\n",
            );
        "m/main.crn"
    } else {
        "main.crn"
    };
    fixture = fixture.file(resource_file, &expression);
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(
        calls(&fixture),
        [format!("call_function {instance}.kms.decrypt")]
    );
    let before = private_file(&fixture, "carina.state.json");
    assert_eq!(before["resources"].as_array().unwrap().len(), 1);
    // Do not pin the anonymous hash: only the resolved create-only values
    // and their existing move matching behavior matter to verification.
    fixture = fixture.file(resource_file, &format!("let renamed = {expression}"));
    reset_log(&fixture);
    let output = traced(&fixture, &["plan", "--out", "plan.json", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert!(
        output_text(&output).contains("moved from:"),
        "{}",
        output_text(&output)
    );
    assert_eq!(
        calls(&fixture),
        [format!("call_function {instance}.kms.decrypt")]
    );
    private_file(&fixture, "plan.json");
    reset_log(&fixture);
    let output = traced(&fixture, &["apply", "plan.json", "--auto-approve"], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(
        calls(&fixture),
        [format!("call_function {instance}.kms.decrypt")]
    );
    let after = private_file(&fixture, "carina.state.json");
    assert_eq!(after["resources"].as_array().unwrap().len(), 1);
    let identity = after["resources"][0]["identity"].as_str().unwrap();
    assert!(
        identity.ends_with("renamed"),
        "unexpected moved address: {identity}"
    );
    assert!(
        !log(&fixture).lines().any(|line| line.starts_with("create ")
            || line.starts_with("update ")
            || line.starts_with("delete ")),
        "a verified address move must preserve the provider object"
    );
}

#[test]
fn round3_saved_apply_matches_create_only_function_move() {
    saved_apply_matches_create_only_function_move("mock", false);
}

#[test]
fn round3_saved_apply_matches_module_create_only_function_move() {
    saved_apply_matches_create_only_function_move("mock", true);
}

#[test]
fn round3_saved_apply_matches_alias_create_only_function_move() {
    saved_apply_matches_create_only_function_move("us", false);
}

#[test]
fn round3_saved_apply_verifies_scalar_function_result_before_explicit_move() {
    let expression = format!(
        "mock.test.unique_identity {{ name = 'scalar-move' replacement_key = secret(mock.kms.decrypt('{CIPHERTEXT}')) }}\n"
    );
    let fixture = project(BODY).file("main.crn", &format!("let before = {expression}"));
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    let fixture = fixture
        .file("main.crn", &format!("let after = {expression}"))
        .file("moved.crn", "moved { from = mock.test.unique_identity 'before' to = mock.test.unique_identity 'after' }\n");
    reset_log(&fixture);
    let output = traced(&fixture, &["plan", "--out", "plan.json", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert!(
        output_text(&output).contains("moved from:"),
        "{}",
        output_text(&output)
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    private_file(&fixture, "plan.json");
    let state_before = fs::read(fixture.path().join("carina.state.json")).unwrap();
    let provider_before = fs::read(fixture.path().join("mock-state.json")).unwrap();
    reset_log(&fixture);
    let output = traced(
        &fixture,
        &["apply", "plan.json", "--auto-approve"],
        &[(
            "CARINA_MOCK_FUNCTION_RESULT_JSON",
            json!(CHANGED).to_string(),
        )],
    );
    private_output(&fixture, &output);
    assert!(!output.status.success(), "{}", output_text(&output));
    assert_eq!(
        output_text(&output)
            .matches("the secret changed since the plan was created")
            .count(),
        1
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    assert_eq!(
        fs::read(fixture.path().join("carina.state.json")).unwrap(),
        state_before
    );
    assert_eq!(
        fs::read(fixture.path().join("mock-state.json")).unwrap(),
        provider_before
    );
    assert!(
        !log(&fixture).lines().any(|line| line.starts_with("create ")
            || line.starts_with("update ")
            || line.starts_with("delete "))
    );
    reset_log(&fixture);
    let output = traced(&fixture, &["apply", "plan.json", "--auto-approve"], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    state_hash_at(&fixture, "replacement_key");
    let state = private_file(&fixture, "carina.state.json");
    assert_eq!(state["resources"].as_array().unwrap().len(), 1);
    assert_eq!(state["resources"][0]["identity"], "after");
}

fn wasm_project() -> Fixture {
    let fixture = Fixture::new(
        Availability::Installed,
        "let initialization_fixture = true\n",
    );
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-wasip2/debug/carina-provider-mock.wasm");
    fs::copy(wasm, fixture.path().join("functions.wasm")).expect("build offline WASM fixture");
    let fixture = fixture.file(
        "providers.crn",
        "provider mock { source = 'file://functions.wasm' }\nlet crypto = provider mock {}\n",
    );
    success(&run(
        &fixture,
        &["init", ".", "--accept-egress", "file://functions.wasm"],
    ));
    fixture.file(
        "main.crn",
        "let dst = mock.test.unique_identity { name = 'dst' replacement_key = 'fixed' description = secret(crypto.kms.decrypt('PF4759_ENCRYPTED_INPUT')) }\n",
    )
}

#[test]
fn provider_functions_wasm_live_apply_seals_the_result() {
    let fixture = wasm_project();
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    state_hash_at(&fixture, "description");
}

#[test]
fn provider_functions_wasm_result_is_secret_in_plan_json_saved_plan_and_state() {
    let fixture = wasm_project();
    for args in [
        vec!["plan", "."],
        vec!["plan", "--json", "."],
        vec!["plan", "--out", "plan.json", "."],
    ] {
        let output = traced(&fixture, &args, &[]);
        private_output(&fixture, &output);
        success(&output);
        if args.contains(&"--json") {
            serde_json::from_slice::<Value>(&output.stdout).unwrap();
        } else {
            assert!(output_text(&output).contains("(secret)"));
        }
    }
    let plan = private_file(&fixture, "plan.json");
    assert_eq!(plan["provider_artifacts"]["mock"]["kind"], "wasm");
    let output = traced(&fixture, &["apply", "plan.json", "--auto-approve"], &[]);
    private_output(&fixture, &output);
    success(&output);
    state_hash_at(&fixture, "description");
}

mod declarations_at_plan {
    use super::*;

    macro_rules! case {
        ($name:ident, $builder:expr) => {
            #[test]
            fn $name() {
                let builder: fn(Availability) -> Fixture = $builder;
                let fixture = builder(Availability::Installed);
                install_empty_function_provider(&fixture);
                if !fixture.no_function_provider {
                    initialize(&fixture, &[]);
                }
                let output = run(&fixture, &["plan", "."]);
                let (Expected::Message(expected) | Expected::SingleMessage(expected)) =
                    &fixture.expected
                else {
                    panic!("declaration fixture needs a message")
                };
                assert!(!output.status.success());
                assert!(
                    output_text(&output).contains(expected),
                    "expected {expected:?}: {}",
                    output_text(&output)
                );
                assert!(
                    calls(&fixture).is_empty(),
                    "invalid calls must fail before dispatch"
                );
            }
        };
    }

    fixtures::provider_declaration_cases!(case);
}

fn deferred_function_project() -> Fixture {
    project(BODY)
        .file("producer.crn", "let producer = mock.test.deferred_source { name = 'producer' }\n")
        .file("main.crn", "let rs = for x in producer.generated_strings { mock.test.resource { name = x comment = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT')) } }\n")
}

fn deferred_traced(fixture: &Fixture, args: &[&str], controls: &[(&str, String)]) -> Output {
    let mut controls = controls.to_vec();
    controls.push((
        "CARINA_MOCK_GENERATED_STRINGS",
        json!(["a", "b"]).to_string(),
    ));
    traced(fixture, args, &controls)
}

fn deferred_secret_hashes(fixture: &Fixture) {
    let state = private_file(fixture, "carina.state.json");
    let hashes = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|resource| {
            resource["current"]["attributes"]["comment"][PERSISTED_SECRET_KEY].as_str()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        hashes.len(),
        2,
        "both deferred children must be persisted: {state}"
    );
    assert!(hashes.iter().all(|hash| hash.starts_with("$argon2id$")));
}

#[test]
fn round2_deferred_template_saved_apply_recalls_and_verifies_before_mutation() {
    let fixture = deferred_function_project();
    let output = deferred_traced(&fixture, &["plan", "--out", "plan.json", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    let plan = private_file(&fixture, "plan.json");
    let encoded = serde_json::to_string(&plan).unwrap();
    assert!(
        encoded.contains("RedactedSecret"),
        "template must hold a secret digest"
    );
    reset_log(&fixture);
    let output = deferred_traced(&fixture, &["apply", "plan.json", "--auto-approve"], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    deferred_secret_hashes(&fixture);
    let operations = log(&fixture);
    assert!(operations.find("call_function ").unwrap() < operations.find("create ").unwrap());
}

#[test]
fn round2_deferred_template_saved_apply_rejects_changed_result_before_mutation() {
    let fixture = deferred_function_project();
    let output = deferred_traced(&fixture, &["plan", "--out", "plan.json", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    private_file(&fixture, "plan.json");
    reset_log(&fixture);
    let output = deferred_traced(
        &fixture,
        &["apply", "plan.json", "--auto-approve"],
        &[(
            "CARINA_MOCK_FUNCTION_RESULT_JSON",
            json!(CHANGED).to_string(),
        )],
    );
    private_output(&fixture, &output);
    assert!(!output.status.success());
    assert_eq!(
        output_text(&output)
            .matches("the secret changed since the plan was created")
            .count(),
        1,
        "{}",
        output_text(&output)
    );
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    assert!(
        !log(&fixture).lines().any(|line| line.starts_with("create ")
            || line.starts_with("update ")
            || line.starts_with("delete "))
    );
    assert!(!fixture.path().join("carina.state.json").exists());
    assert!(!fixture.path().join("mock-state.json").exists());
}

#[test]
fn round2_deferred_template_live_apply_calls_once_and_persists_only_hashes() {
    let fixture = deferred_function_project();
    let output = deferred_traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    deferred_secret_hashes(&fixture);
}

#[test]
fn round2_provider_failure_identifies_the_failing_resource_and_attribute() {
    let fixture = project(BODY)
        .file("main.crn", "let ok = mock.test.resource { name = 'ok' comment = secret(mock.decrypt('PF4759_ENCRYPTED_INPUT')) }\nlet failing = mock.test.resource { name = 'failing' comment = secret(mock.kms.decrypt('PF4759_OTHER_INPUT')) }\n");
    let output = traced(
        &fixture,
        &["plan", "."],
        &[("CARINA_MOCK_FUNCTION_FAIL_FOR", "kms.decrypt".into())],
    );
    private_output(&fixture, &output);
    assert!(!output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert_eq!(
        text.matches("intentional mock function failure").count(),
        1,
        "{text}"
    );
    assert!(
        text.contains("mock.test.resource.failing.comment"),
        "{text}"
    );
    assert!(
        !text.contains(CIPHERTEXT) && !text.contains("PF4759_OTHER_INPUT"),
        "mock error echoed function arguments: {text}"
    );
    assert_eq!(
        calls(&fixture),
        [
            "call_function mock.decrypt",
            "call_function mock.kms.decrypt"
        ]
    );
}

#[test]
fn round2_data_source_attribute_executes_once_at_plan_and_live_apply() {
    for args in [vec!["plan", "."], vec!["apply", "--auto-approve", "."]] {
        let fixture = project(BODY)
            .file("producer.crn", "let producer = mock.test.deferred_source { name = 'producer' }\n")
            .file("main.crn", "let roles = read mock.iam.Roles { name_regex = secret(mock.kms.decrypt('PF4759_ENCRYPTED_INPUT')) names = producer.generated_strings }\n");
        fs::write(fixture.path().join("mock-state.json"), json!({"version": 3, "states": {}, "data_sources": {"iam.Roles.roles": {"names": ["example"]}}}).to_string()).unwrap();
        let output = traced(
            &fixture,
            &args,
            &[("CARINA_MOCK_GENERATED_STRINGS", json!(["a"]).to_string())],
        );
        private_output(&fixture, &output);
        success(&output);
        assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
        let text = output_text(&output);
        assert!(text.contains("(secret)"), "{text}");
        if fixture.path().join("carina.state.json").exists() {
            private_file(&fixture, "carina.state.json");
        }
    }
}

#[test]
fn round2_persisted_export_rejects_provider_function_result_end_to_end() {
    let fixture = project(BODY);
    let output = traced(&fixture, &["apply", "--auto-approve", "."], &[]);
    private_output(&fixture, &output);
    success(&output);
    assert_eq!(calls(&fixture), ["call_function mock.kms.decrypt"]);
    state_hash(&fixture);
    let state_before = fs::read(fixture.path().join("carina.state.json")).unwrap();
    let provider_before = fs::read(fixture.path().join("mock-state.json")).unwrap();
    // Removing the authored secret moves this assertion past syntax judgement:
    // the export encoder sees the provider-function result retained in state.
    let fixture = fixture
        .file("main.crn", &resource(""))
        .file("exports.crn", "exports { leaked: String = dst.comment }\n");
    for args in [
        vec!["plan", "--out", "plan.json", "."],
        vec!["apply", "--auto-approve", "."],
    ] {
        reset_log(&fixture);
        let output = traced(&fixture, &args, &[]);
        private_output(&fixture, &output);
        assert!(!output.status.success());
        assert!(
            output_text(&output).contains("export 'leaked' cannot hold a secret value"),
            "{}",
            output_text(&output)
        );
        assert!(
            calls(&fixture).is_empty(),
            "retained state requires no function call"
        );
        assert!(!fixture.path().join("plan.json").exists());
        assert_eq!(
            fs::read(fixture.path().join("carina.state.json")).unwrap(),
            state_before
        );
        assert_eq!(
            fs::read(fixture.path().join("mock-state.json")).unwrap(),
            provider_before
        );
        private_file(&fixture, "carina.state.json");
    }
}
