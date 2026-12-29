//! Legacy list secrets cross every command through the state-row decoder.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
    sync::OnceLock,
};

use serde_json::{Value, json};
use tempfile::TempDir;

const MARKER: &str = "LEGACY_LIST_SECRET_4469_CANARY";

fn public_rules() -> Value {
    json!([
        {"action": "a", "conditions": [{"value": "seed-zero"}, {"value": "seed-one"}]},
        {"action": "b", "conditions": [{"value": "seed-two"}]},
    ])
}

fn rules_source(reordered: bool) -> &'static str {
    if reordered {
        "rules = [{ action = 'b' conditions = [{ value = 'seed-two' }] }, { action = 'a' conditions = [{ value = 'seed-zero' }, { value = 'seed-one' }] }]"
    } else {
        "rules = [{ action = 'a' conditions = [{ value = 'seed-zero' }, { value = 'seed-one' }] }, { action = 'b' conditions = [{ value = 'seed-two' }] }]"
    }
}

fn configuration(kind: &str) -> String {
    let legacy = match kind {
        "removed-resource" => String::new(),
        "removed-attribute" => "let legacy = mock.test.resource { name = 'legacy' comment = 'after' }\n".into(),
        "reordered" => format!("let legacy = mock.test.resource {{ name = 'legacy' comment = 'after' {} }}\n", rules_source(true)),
        "ignored" => format!("let legacy = mock.test.resource {{ name = 'legacy' comment = 'after' {} directives {{ ignore_changes = [rules] }} }}\n", rules_source(false)),
        "initial" => format!("let legacy = mock.test.resource {{ name = 'legacy' comment = 'before' {} }}\n", rules_source(false)),
        "public" => "let legacy = mock.test.resource { name = 'legacy' comment = 'after' rules = [{ action = 'public' }] }\n".into(),
        _ => panic!("unknown fixture"),
    };
    let comment = if kind == "initial" { "before" } else { "after" };
    format!("{legacy}let anchor = mock.test.resource {{ name = 'anchor' comment = '{comment}' }}\n")
}

fn assert_protected(bytes: &[u8], label: &str) {
    assert!(
        !bytes
            .windows(MARKER.len())
            .any(|window| window.eq_ignore_ascii_case(MARKER.as_bytes())),
        "{label} disclosed legacy list material"
    );
}

fn run(directory: &Path, args: &[&str], fail: bool, reverse_actions: bool) -> Output {
    run_with_update_failure(
        directory,
        args,
        fail.then_some("test.resource.anchor"),
        reverse_actions,
    )
}

fn run_with_update_failure(
    directory: &Path,
    args: &[&str],
    update_failure: Option<&str>,
    reverse_actions: bool,
) -> Output {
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
        .env_remove("CLICOLOR_FORCE")
        .env("CARINA_MOCK_STATE_FILE", directory.join("mock-state.json"))
        .env("LIST_SECRET_REORDER_CANARY", MARKER);
    if let Some(target) = update_failure {
        command.env("CARINA_MOCK_UPDATE_FAIL_FOR", target);
    }
    if reverse_actions {
        command.env("CARINA_MOCK_REVERSE_ACTIONS_ON_READ", "true");
    }
    let output = command.output().unwrap();
    assert_protected(&output.stdout, "stdout");
    assert_protected(&output.stderr, "stderr");
    for file in ["carina.state.json", "plan.json"] {
        if let Ok(bytes) = fs::read(directory.join(file)) {
            assert_protected(&bytes, file);
        }
    }
    output
}

fn succeeds(directory: &Path, args: &[&str]) -> Output {
    let output = run(directory, args, false, false);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn prepared() -> &'static Path {
    static PREPARED: OnceLock<TempDir> = OnceLock::new();
    PREPARED
        .get_or_init(|| {
            let directory = tempfile::tempdir().unwrap();
            fs::write(
                directory.path().join("backend.crn"),
                "backend local { path = 'carina.state.json' }\n",
            )
            .unwrap();
            fs::write(directory.path().join("providers.crn"), "provider mock {}\n").unwrap();
            fs::write(
                directory.path().join("resources.crn"),
                configuration("initial"),
            )
            .unwrap();
            succeeds(directory.path(), &["init", "."]);
            succeeds(directory.path(), &["apply", "--auto-approve", "."]);
            directory
        })
        .path()
}

fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn secret_hash() -> &'static Value {
    static HASH: OnceLock<Value> = OnceLock::new();
    HASH.get_or_init(|| {
        let material: carina_core::resource::ExpandedValue = carina_core::resource::Value::Concrete(
            carina_core::resource::ConcreteValue::String(MARKER.into()),
        );
        let hash = carina_core::resource::SecretPayload::from_observation(material)
            .hash(None)
            .unwrap();
        json!({"$secret": hash.encoded_digest()})
    })
}

fn seeded(variation: &str, deposed: bool) -> TempDir {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared(), directory.path());
    let mut state = read_json(&directory.path().join("carina.state.json"));
    let mut provider = read_json(&directory.path().join("mock-state.json"));
    let row = state["resources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["binding"] == "legacy")
        .unwrap();
    let identifier = row["current"]["identifier"].as_str().unwrap().to_string();
    let mut recorded = public_rules();
    if variation == "same-ordinary-field" {
        recorded[1]["action"] = json!("a");
        recorded[0]["conditions"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
    }
    let mut observed = recorded.clone();
    recorded[0]["conditions"][0]["value"] = secret_hash().clone();
    observed[0]["conditions"][0]["value"] = json!(MARKER);
    let rules = observed.as_array_mut().unwrap();
    match variation {
        "unchanged" => {}
        "reversed" | "same-ordinary-field" => rules.reverse(),
        "prepended" => rules.insert(0, json!({"action": "prepended"})),
        "nested-reversed" => rules[0]["conditions"].as_array_mut().unwrap().reverse(),
        "duplicates" => {
            let secret = rules[0].clone();
            let public = rules[1].clone();
            *rules = vec![public.clone(), public, secret.clone(), secret];
        }
        _ => panic!("unknown read variation"),
    }
    if deposed {
        let old_identifier = format!("{identifier}-old");
        let mut old = provider["states"][&identifier].clone();
        old["rules"] = observed;
        provider["states"][&old_identifier] = old;
        row["deposed"] = json!([{
            "key": "legacy-generation", "identifier": old_identifier,
            "attributes": {"name": "legacy", "rules": recorded},
        }]);
    } else {
        row["current"]["attributes"]["rules"] = recorded;
        provider["states"][&identifier]["rules"] = observed;
    }
    write_json(&directory.path().join("carina.state.json"), &state);
    write_json(&directory.path().join("mock-state.json"), &provider);
    directory
}

fn exercise(variation: &str, deposed: bool) {
    let seeded = seeded(variation, deposed);
    let commands: &[&[&str]] = &[
        &["state", "refresh", "."],
        &["plan", "."],
        &["plan", "--json", "."],
        &["plan", "--out", "plan.json", "."],
        &["apply", "--auto-approve", "."],
        &["apply", "--auto-approve", "."],
        &["destroy", "--auto-approve", "."],
        &["state", "show", "."],
        &["state", "lookup", "legacy.rules", "."],
    ];
    for configuration_kind in [
        "removed-resource",
        "removed-attribute",
        "public",
        "reordered",
        "ignored",
    ] {
        for (index, args) in commands.iter().enumerate() {
            let directory = tempfile::tempdir().unwrap();
            copy_directory(seeded.path(), directory.path());
            fs::write(
                directory.path().join("resources.crn"),
                configuration(configuration_kind),
            )
            .unwrap();
            let fail = index == 5;
            let output = run(directory.path(), args, fail, false);
            assert_eq!(
                output.status.success(),
                !fail,
                "{variation}/{configuration_kind}/{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if fail {
                let rendered = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    rendered.contains("CARINA_MOCK_UPDATE_FAIL_FOR"),
                    "{rendered}"
                );
            }
            if index == 3 {
                succeeds(directory.path(), &["apply", "--auto-approve", "plan.json"]);
            }
        }
    }
}

#[test]
fn reversed_legacy_list_stays_protected_across_commands() {
    exercise("reversed", false);
}

#[test]
fn prepended_legacy_list_stays_protected_across_commands() {
    exercise("prepended", false);
}

#[test]
fn nested_reversed_legacy_list_stays_protected_across_commands() {
    exercise("nested-reversed", false);
}

#[test]
fn duplicate_legacy_elements_stay_protected_across_commands() {
    exercise("duplicates", false);
}

#[test]
fn equal_ordinary_fields_do_not_release_legacy_list_secrets() {
    exercise("same-ordinary-field", false);
}

#[test]
fn deposed_legacy_list_stays_protected_across_commands() {
    exercise("reversed", true);
}

#[test]
fn legacy_list_export_explains_whole_list_protection_on_refresh() {
    let directory = seeded("unchanged", false);
    fs::write(
        directory.path().join("resources.crn"),
        configuration("ignored"),
    )
    .unwrap();
    fs::write(
        directory.path().join("exports.crn"),
        "exports { x: String = legacy.rules[1].action }\n",
    )
    .unwrap();
    let output = run(directory.path(), &["state", "refresh", "."], false, false);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("the whole list is protected"), "{error}");
    assert!(error.contains("ignore_changes"), "{error}");
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("$argon2id$"));
    }
}

#[test]
fn cached_legacy_list_plan_can_refuse_until_state_refresh() {
    let directory = seeded("unchanged", false);
    fs::write(
        directory.path().join("resources.crn"),
        configuration("public"),
    )
    .unwrap();
    succeeds(
        directory.path(),
        &["plan", "--refresh=false", "--out", "plan.json", "."],
    );
    let apply = run(
        directory.path(),
        &["apply", "--auto-approve", "plan.json"],
        false,
        false,
    );
    assert!(
        apply.status.code().is_some_and(|code| code != 0),
        "a cached protection marker cannot verify the whole list"
    );
    succeeds(directory.path(), &["state", "refresh", "."]);
    succeeds(
        directory.path(),
        &["plan", "--refresh=false", "--out", "plan.json", "."],
    );
    succeeds(directory.path(), &["apply", "--auto-approve", "plan.json"]);
}

#[test]
fn write_only_list_member_is_accepted_and_hidden_on_reversed_reads() {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared(), directory.path());
    fs::write(directory.path().join("resources.crn"), r#"
let legacy = mock.test.resource {
  name = "legacy"
  actions = [
    { order = 1 type = "oidc" oidc = { issuer = "i" client_secret = secret("write-only-list-canary") } },
    { order = 2 type = "forward" target = "public" },
  ]
}
"#).unwrap();
    let apply = run(
        directory.path(),
        &["apply", "--auto-approve", "."],
        false,
        false,
    );
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    for bytes in [&apply.stdout, &apply.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("write-only-list-canary"));
    }
    let state = read_json(&directory.path().join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "legacy")
        .unwrap();
    assert!(row["current"]["attributes"]["actions"].is_array());
    assert!(row["current"]["nested_write_only"]["actions"].is_array());
    for args in [
        &["state", "refresh", "."][..],
        &["plan", "--out", "plan.json", "."],
        &["state", "show", "."],
    ] {
        let output = run(directory.path(), args, false, true);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("write-only-list-canary"));
        }
    }
    let provider = read_json(&directory.path().join("mock-state.json"));
    assert!(provider.to_string().contains("write-only-list-canary"));
    for file in ["carina.state.json", "plan.json"] {
        assert!(
            !fs::read_to_string(directory.path().join(file))
                .unwrap()
                .contains("write-only-list-canary")
        );
    }
}

fn write_actions_configuration(directory: &Path, reordered: bool) {
    let authenticate = r#"{ order = 1 type = "oidc" oidc = { issuer = "i" scope = "openid" client_secret = secret(env("LIST_SECRET_REORDER_CANARY")) } }"#;
    let forward = r#"{ order = 2 type = "forward" target = "public" forward_config = { stickiness_enabled = false weight = 1 } }"#;
    let actions = if reordered {
        [forward, authenticate]
    } else {
        [authenticate, forward]
    };
    fs::write(
        directory.join("resources.crn"),
        format!(
            "let legacy = mock.test.resource {{ name = 'legacy' actions = [{}, {}] }}\n",
            actions[0], actions[1],
        ),
    )
    .unwrap();
}

fn assert_actions_keep_public_fields(directory: &Path) {
    let state = read_json(&directory.join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "legacy")
        .unwrap();
    let actions = row["current"]["attributes"]["actions"]
        .as_array()
        .expect("write-only field hashes must not collapse the list");
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["order"], 1);
    assert_eq!(actions[0]["type"], "oidc");
    assert_eq!(actions[0]["oidc"]["issuer"], "i");
    assert_eq!(actions[1]["order"], 2);
    assert_eq!(actions[1]["type"], "forward");
    assert_eq!(actions[1]["target"], "public");
}

#[test]
fn failed_write_only_list_reorder_keeps_fields_readable_after_refresh() {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared(), directory.path());
    write_actions_configuration(directory.path(), false);
    succeeds(directory.path(), &["apply", "--auto-approve", "."]);
    succeeds(directory.path(), &["plan", "--out", "plan.json", "."]);
    assert_actions_keep_public_fields(directory.path());

    write_actions_configuration(directory.path(), true);
    let failed = run_with_update_failure(
        directory.path(),
        &["apply", "--auto-approve", "."],
        Some("test.resource.legacy"),
        false,
    );
    assert!(failed.status.code().is_some_and(|code| code != 0));
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        rendered.contains("CARINA_MOCK_UPDATE_FAIL_FOR"),
        "{rendered}"
    );
    assert_actions_keep_public_fields(directory.path());

    succeeds(directory.path(), &["state", "refresh", "."]);
    assert_actions_keep_public_fields(directory.path());
    write_actions_configuration(directory.path(), false);
    let restored = succeeds(directory.path(), &["apply", "--auto-approve", "."]);
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&restored.stdout),
        String::from_utf8_lossy(&restored.stderr)
    );
    assert!(rendered.contains("No changes needed"), "{rendered}");
    assert_actions_keep_public_fields(directory.path());
    let plan = succeeds(directory.path(), &["plan", "."]);
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&plan.stdout),
        String::from_utf8_lossy(&plan.stderr)
    );
    assert!(rendered.contains("No changes"), "{rendered}");
    assert_actions_keep_public_fields(directory.path());
}

fn pending_actions_configuration(secret: &str, directives: &str, comment: &str) -> String {
    format!(
        r#"let r = mock.test.resource {{
  name = 'pending-list'
  comment = '{comment}'
  actions = [
    {{ order = 1 type = 'oidc' oidc = {{ issuer = 'i' scope = 'openid' {secret} }} }},
    {{ order = 2 type = 'forward' target = 'public' forward_config = {{ stickiness_enabled = false weight = 1 }} }},
  ]
  {directives}
}}
"#
    )
}

fn prepared_pending_actions() -> &'static Path {
    static PREPARED: OnceLock<TempDir> = OnceLock::new();
    PREPARED
        .get_or_init(|| {
            let directory = tempfile::tempdir().unwrap();
            copy_directory(prepared(), directory.path());
            fs::write(
                directory.path().join("resources.crn"),
                pending_actions_configuration("", "", "before"),
            )
            .unwrap();
            fs::write(
                directory.path().join("exports.crn"),
                "exports { x: String = r.actions[1].target }\n",
            )
            .unwrap();
            succeeds(directory.path(), &["apply", "--auto-approve", "."]);
            directory
        })
        .path()
}

fn assert_pending_actions(directory: &Path) {
    let state = read_json(&directory.join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "r")
        .unwrap();
    let actions = &row["current"]["attributes"]["actions"];
    assert!(
        actions.is_array(),
        "unaccepted secrets must leave the observed list public"
    );
    assert_eq!(actions[1]["target"], "public");
    assert!(!actions.to_string().contains("client_secret"));
    assert!(
        !row["current"]["nested_write_only"]["actions"]
            .to_string()
            .contains("client_secret")
    );
    assert_eq!(state["exports"]["x"], "public");
}

#[derive(Clone, Copy)]
enum PendingListSetup {
    Refresh,
    FailedAdd,
    Import,
}

fn unaccepted_list_secret_keeps_exports_readable(setup: PendingListSetup, directives: &str) {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared_pending_actions(), directory.path());
    let comment = if matches!(setup, PendingListSetup::FailedAdd) {
        "after"
    } else {
        "before"
    };
    fs::write(
        directory.path().join("resources.crn"),
        pending_actions_configuration(
            "client_secret = secret(env('LIST_SECRET_REORDER_CANARY'))",
            directives,
            comment,
        ),
    )
    .unwrap();
    match setup {
        PendingListSetup::Refresh => {
            for _ in 0..2 {
                succeeds(directory.path(), &["state", "refresh", "."]);
                assert_pending_actions(directory.path());
            }
        }
        PendingListSetup::FailedAdd => {
            let failed = run_with_update_failure(
                directory.path(),
                &["apply", "--auto-approve", "."],
                Some("*"),
                false,
            );
            assert_eq!(failed.status.code(), Some(1));
            let rendered = format!(
                "{}{}",
                String::from_utf8_lossy(&failed.stdout),
                String::from_utf8_lossy(&failed.stderr)
            );
            assert!(
                rendered.contains("CARINA_MOCK_UPDATE_FAIL_FOR"),
                "{rendered}"
            );
            assert_pending_actions(directory.path());
            succeeds(directory.path(), &["state", "refresh", "."]);
            assert_pending_actions(directory.path());
        }
        PendingListSetup::Import => {
            let state = read_json(&directory.path().join("carina.state.json"));
            let row = &state["resources"][0];
            let identity = row["identity"].as_str().unwrap();
            let identifier = row["current"]["identifier"].as_str().unwrap();
            fs::remove_file(directory.path().join("carina.state.json")).unwrap();
            fs::write(
                directory.path().join("import.crn"),
                format!("import {{ to = mock.test.resource '{identity}' id = '{identifier}' }}\n"),
            )
            .unwrap();
            succeeds(directory.path(), &["apply", "--auto-approve", "."]);
            fs::remove_file(directory.path().join("import.crn")).unwrap();
            assert_pending_actions(directory.path());
        }
    }
    succeeds(directory.path(), &["plan", "--out", "plan.json", "."]);
    assert_pending_actions(directory.path());
    let apply = succeeds(directory.path(), &["apply", "--auto-approve", "."]);
    if directives.is_empty() {
        let rendered = String::from_utf8_lossy(&apply.stdout);
        assert!(
            rendered.contains("Plan: 0 to add, 1 to change, 0 to destroy."),
            "{rendered}"
        );
    }
    if directives.is_empty() || matches!(setup, PendingListSetup::FailedAdd) {
        let state = read_json(&directory.path().join("carina.state.json"));
        let row = &state["resources"][0]["current"];
        assert!(row["attributes"]["actions"][0]["oidc"]["client_secret"]["$secret"].is_string());
        let leaves = row["nested_write_only"]["actions"].as_array().unwrap();
        assert_eq!(leaves.len(), 1);
        assert_eq!(
            leaves[0][0],
            json!([
                {"kind": "list_index", "value": 0},
                {"kind": "struct_field", "value": "oidc"},
                {"kind": "struct_field", "value": "client_secret"},
            ])
        );
        assert!(leaves[0][1]["$secret"].is_string());
    } else {
        assert_pending_actions(directory.path());
    }
    let plan = succeeds(directory.path(), &["plan", "."]);
    let rendered = String::from_utf8_lossy(&plan.stdout);
    if directives.is_empty() {
        assert!(rendered.contains("No changes"), "{rendered}");
    } else {
        assert!(
            rendered.contains("1 ignored attribute(s) differ"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Plan: 0 to add, 0 to change, 0 to destroy."),
            "{rendered}"
        );
    }
    succeeds(directory.path(), &["state", "refresh", "."]);
}

#[test]
fn refresh_before_first_list_secret_apply_keeps_exports_readable() {
    unaccepted_list_secret_keeps_exports_readable(PendingListSetup::Refresh, "");
}

#[test]
fn ignored_list_refresh_before_first_secret_apply_keeps_exports_readable() {
    unaccepted_list_secret_keeps_exports_readable(
        PendingListSetup::Refresh,
        "directives { ignore_changes = [actions] }",
    );
}

#[test]
fn failed_first_list_secret_add_then_refresh_keeps_exports_readable() {
    unaccepted_list_secret_keeps_exports_readable(PendingListSetup::FailedAdd, "");
}

#[test]
fn ignored_list_failed_first_secret_add_then_refresh_keeps_exports_readable() {
    unaccepted_list_secret_keeps_exports_readable(
        PendingListSetup::FailedAdd,
        "directives { ignore_changes = [actions] }",
    );
}

#[test]
fn import_before_first_list_secret_apply_keeps_exports_readable() {
    unaccepted_list_secret_keeps_exports_readable(PendingListSetup::Import, "");
}

#[test]
fn ignored_list_import_before_first_secret_apply_keeps_exports_readable() {
    unaccepted_list_secret_keeps_exports_readable(
        PendingListSetup::Import,
        "directives { ignore_changes = [actions] }",
    );
}

const RELEASE_WRITE_ONLY_MARKER: &str = "LIST_RELEASE_WRITE_ONLY_4469_CANARY";

fn seed_protected_list_leaf(directory: &Path, attribute: &str, pointer: &str) {
    let mut state = read_json(&directory.join("carina.state.json"));
    let row = state["resources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["binding"] == "r")
        .unwrap();
    let identifier = row["current"]["identifier"].as_str().unwrap().to_owned();
    *row["current"]["attributes"][attribute]
        .pointer_mut(pointer)
        .unwrap() = secret_hash().clone();
    let mut provider = read_json(&directory.join("mock-state.json"));
    *provider["states"][&identifier][attribute]
        .pointer_mut(pointer)
        .unwrap() = json!(MARKER);
    write_json(&directory.join("carina.state.json"), &state);
    write_json(&directory.join("mock-state.json"), &provider);
}

fn assert_list_is_one_hash(directory: &Path, binding: &str, attribute: &str) {
    let state = read_json(&directory.join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == binding)
        .unwrap();
    let value = &row["current"]["attributes"][attribute];
    assert_eq!(value.as_object().unwrap().len(), 1);
    assert!(value["$secret"].is_string());
}

fn keyed_release_configuration(include_old: bool, sibling: &str, description: &str) -> String {
    let old = if include_old {
        "{ key = 'a' value = 'marker-free-seed' },"
    } else {
        ""
    };
    format!(
        r#"let r = mock.test.keyed_partial_update_list {{
  name = 'list-release'
  description = '{description}'
  target_group_attributes = [
    {old}
    {{ key = 'b' value = '{sibling}' }},
    {{ key = 'stickiness.type' value = 'lb_cookie' }},
    {{ key = 'load_balancing.algorithm.type' value = 'round_robin' }},
  ]
}}
"#
    )
}

fn prepared_keyed_release() -> &'static Path {
    static PREPARED: OnceLock<TempDir> = OnceLock::new();
    PREPARED
        .get_or_init(|| {
            let directory = tempfile::tempdir().unwrap();
            copy_directory(prepared(), directory.path());
            fs::write(
                directory.path().join("resources.crn"),
                keyed_release_configuration(true, "before", "before"),
            )
            .unwrap();
            succeeds(directory.path(), &["apply", "--auto-approve", "."]);
            directory
        })
        .path()
}

fn retained_key_keeps_whole_list_protected(sibling: &str) {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared_keyed_release(), directory.path());
    seed_protected_list_leaf(directory.path(), "target_group_attributes", "/0/value");
    fs::write(
        directory.path().join("resources.crn"),
        keyed_release_configuration(false, sibling, "after"),
    )
    .unwrap();
    for args in [
        &["apply", "--auto-approve", "."][..],
        &["state", "show", "."],
        &["plan", "."],
        &["plan", "--json", "."],
        &["state", "refresh", "."],
    ] {
        // Apply may refuse the key release; protection must still hold.
        run(directory.path(), args, false, false);
        assert_list_is_one_hash(directory.path(), "r", "target_group_attributes");
    }
    let state = read_json(&directory.path().join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "r")
        .unwrap();
    let identifier = row["current"]["identifier"].as_str().unwrap();
    let provider = read_json(&directory.path().join("mock-state.json"));
    assert_eq!(provider["states"][identifier]["description"], "after");
    let items = provider["states"][identifier]["target_group_attributes"]
        .as_array()
        .unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["key"] == "a" && item["value"] == MARKER)
    );
    assert!(
        items
            .iter()
            .any(|item| item["key"] == "b" && item["value"] == sibling)
    );
}

#[test]
fn retained_keyed_secret_element_keeps_whole_list_protected() {
    retained_key_keeps_whole_list_protected("before");
}

#[test]
fn retained_keyed_secret_element_keeps_whole_list_protected_when_sibling_changes() {
    retained_key_keeps_whole_list_protected("after");
}

fn release_actions_configuration(issuer: &str, comment: &str) -> String {
    pending_actions_configuration(
        &format!("client_secret = secret('{RELEASE_WRITE_ONLY_MARKER}')"),
        "",
        comment,
    )
    .replace(
        "issuer = 'i'",
        &format!("issuer = {}", serde_json::to_string(issuer).unwrap()),
    )
}

fn assert_write_only_release_marker_is_hidden(directory: &Path, output: &Output) {
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains(RELEASE_WRITE_ONLY_MARKER));
    }
    assert!(
        !fs::read_to_string(directory.join("carina.state.json"))
            .unwrap()
            .contains(RELEASE_WRITE_ONLY_MARKER)
    );
}

fn prepared_release_actions() -> &'static Path {
    static PREPARED: OnceLock<TempDir> = OnceLock::new();
    PREPARED
        .get_or_init(|| {
            let directory = tempfile::tempdir().unwrap();
            copy_directory(prepared_pending_actions(), directory.path());
            fs::write(
                directory.path().join("resources.crn"),
                release_actions_configuration("i", "before"),
            )
            .unwrap();
            let apply = succeeds(directory.path(), &["apply", "--auto-approve", "."]);
            assert_write_only_release_marker_is_hidden(directory.path(), &apply);
            directory
        })
        .path()
}

fn assert_released_actions(directory: &Path, issuer: &str) {
    let state = read_json(&directory.join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "r")
        .unwrap();
    let mut actions = row["current"]["attributes"]["actions"].clone();
    let secret = actions[0]["oidc"]
        .as_object_mut()
        .unwrap()
        .remove("client_secret")
        .unwrap();
    assert_eq!(secret.as_object().unwrap().len(), 1);
    assert!(secret["$secret"].is_string());
    assert_eq!(
        actions,
        json!([
            {"order": 1, "type": "oidc", "oidc": {"issuer": issuer, "scope": "openid"}},
            {"order": 2, "type": "forward", "target": "public",
             "forward_config": {"stickiness_enabled": false, "weight": 1}},
        ])
    );
    assert_eq!(
        row["current"]["nested_write_only"]["actions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(state["exports"]["x"], "public");
}

#[test]
fn equal_actions_after_public_issuer_write_release_beside_write_only_secret() {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared_pending_actions(), directory.path());
    seed_protected_list_leaf(directory.path(), "actions", "/0/oidc/issuer");
    fs::write(
        directory.path().join("resources.crn"),
        release_actions_configuration("new-public-issuer", "after"),
    )
    .unwrap();
    for args in [
        &["apply", "--auto-approve", "."][..],
        &["state", "refresh", "."],
        &["plan", "."],
    ] {
        let output = succeeds(directory.path(), args);
        assert_write_only_release_marker_is_hidden(directory.path(), &output);
        assert_released_actions(directory.path(), "new-public-issuer");
        if args[0] == "plan" {
            assert!(String::from_utf8_lossy(&output.stdout).contains("No changes"));
        }
    }
}

#[test]
fn equal_actions_refresh_releases_public_issuer_beside_write_only_secret() {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared_release_actions(), directory.path());
    seed_protected_list_leaf(directory.path(), "actions", "/0/oidc/issuer");
    fs::write(
        directory.path().join("resources.crn"),
        release_actions_configuration(MARKER, "before"),
    )
    .unwrap();
    for args in [&["state", "refresh", "."][..], &["plan", "."]] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        // The issuer is explicitly public; the write-only canary stays protected.
        let output = command
            .current_dir(directory.path())
            .args(args)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                directory.path().join("mock-state.json"),
            )
            .output()
            .unwrap();
        assert_write_only_release_marker_is_hidden(directory.path(), &output);
        assert!(output.status.success(), "{args:?} failed");
        assert_released_actions(directory.path(), MARKER);
        if args[0] == "plan" {
            assert!(String::from_utf8_lossy(&output.stdout).contains("No changes"));
        }
    }
}

#[test]
fn equal_public_list_returned_after_apply_releases_whole_list_hash() {
    let directory = seeded("unchanged", false);
    fs::write(
        directory.path().join("resources.crn"),
        configuration("public"),
    )
    .unwrap();
    succeeds(directory.path(), &["apply", "--auto-approve", "."]);
    let state = read_json(&directory.path().join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "legacy")
        .unwrap();
    assert_eq!(
        row["current"]["attributes"]["rules"],
        json!([{"action": "public"}])
    );
    let plan = succeeds(directory.path(), &["plan", "."]);
    assert!(String::from_utf8_lossy(&plan.stdout).contains("No changes"));
}

fn transition_list_release_configuration(transitions: Option<&str>) -> String {
    let transitions = transitions
        .map(|value| format!("transitions = {value}"))
        .unwrap_or_default();
    format!(
        r#"let r = mock.test.resource {{
  name = 'empty-transitions'
  lifecycle_configuration = {{
    {transitions}
    transition = {{ storage_class = 'z' }}
  }}
}}
"#
    )
}

fn prepared_transition_list_release() -> &'static Path {
    static PREPARED: OnceLock<TempDir> = OnceLock::new();
    PREPARED
        .get_or_init(|| {
            let directory = tempfile::tempdir().unwrap();
            copy_directory(prepared(), directory.path());
            fs::write(
                directory.path().join("resources.crn"),
                transition_list_release_configuration(Some("[{ storage_class = 'public-seed' }]")),
            )
            .unwrap();
            succeeds(directory.path(), &["apply", "--auto-approve", "."]);
            directory
        })
        .path()
}

fn empty_transition_list_matches_missing_field(configured_list: bool) {
    let directory = tempfile::tempdir().unwrap();
    copy_directory(prepared_transition_list_release(), directory.path());
    seed_protected_list_leaf(
        directory.path(),
        "lifecycle_configuration",
        "/transitions/0/storage_class",
    );
    let state = read_json(&directory.path().join("carina.state.json"));
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "r")
        .unwrap();
    let identifier = row["current"]["identifier"].as_str().unwrap();
    let mut provider = read_json(&directory.path().join("mock-state.json"));
    let lifecycle = provider["states"][identifier]["lifecycle_configuration"]
        .as_object_mut()
        .unwrap();
    if configured_list {
        lifecycle.remove("transitions");
    } else {
        lifecycle.insert("transitions".into(), json!([]));
    }
    write_json(&directory.path().join("mock-state.json"), &provider);
    fs::write(
        directory.path().join("resources.crn"),
        transition_list_release_configuration(configured_list.then_some("[]")),
    )
    .unwrap();
    succeeds(directory.path(), &["state", "refresh", "."]);
    let refreshed = read_json(&directory.path().join("carina.state.json"));
    let row = refreshed["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == "r")
        .unwrap();
    let lifecycle = &row["current"]["attributes"]["lifecycle_configuration"];
    assert!(!lifecycle.to_string().contains("\"$secret\""));
    assert_eq!(lifecycle["transition"]["storage_class"], "z");
    let plan = succeeds(directory.path(), &["plan", "--refresh=false", "."]);
    assert!(String::from_utf8_lossy(&plan.stdout).contains("No changes"));
}

#[test]
fn empty_transition_list_releases_when_provider_omits_field() {
    empty_transition_list_matches_missing_field(true);
}

#[test]
fn omitted_transition_list_releases_when_provider_returns_empty_list() {
    empty_transition_list_matches_missing_field(false);
}

#[test]
fn empty_lifecycle_struct_refresh_handles_canonical_absence_without_secrets() {
    for (configured, provider, unchanged) in [
        ("{}", json!({}), true),
        ("{}", json!({"transitions": []}), false),
        ("{ transitions = [] }", json!({}), false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        copy_directory(prepared_transition_list_release(), directory.path());
        let state = read_json(&directory.path().join("carina.state.json"));
        let row = state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["binding"] == "r")
            .unwrap();
        let identifier = row["current"]["identifier"].as_str().unwrap();
        let mut observed = read_json(&directory.path().join("mock-state.json"));
        observed["states"][identifier]["lifecycle_configuration"] = provider;
        write_json(&directory.path().join("mock-state.json"), &observed);
        fs::write(
            directory.path().join("resources.crn"),
            format!(
                "let r = mock.test.resource {{ name = 'empty-transitions' lifecycle_configuration = {configured} }}\n"
            ),
        )
        .unwrap();
        for _ in 0..2 {
            succeeds(directory.path(), &["state", "refresh", "."]);
        }
        let plan = succeeds(directory.path(), &["plan", "--refresh=false", "."]);
        if unchanged {
            assert!(String::from_utf8_lossy(&plan.stdout).contains("No changes"));
        }
        assert!(
            !fs::read_to_string(directory.path().join("carina.state.json"))
                .unwrap()
                .contains("\"$secret\"")
        );
    }
}
