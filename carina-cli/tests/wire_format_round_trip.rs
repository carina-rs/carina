//! Wire compatibility guards for phase-typed binding addresses.

use std::collections::BTreeSet;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use carina_cli::commands::plan::PlanFile;
use carina_core::effect::UnresolvedSavedEffect;
use carina_state::{StateFile, load_state};

#[path = "support/command_output.rs"]
mod command_output;

#[test]
fn current_provider_secret_env_plan_round_trips_without_plaintext() {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/provider_secrets/wire_round_trip");
    let fixture = include_str!("fixtures/provider_secrets/wire_round_trip/carina.v56.plan.json")
        .replace("<SOURCE>", source.to_str().unwrap())
        .replace("<TIMESTAMP>", "2026-12-13T00:00:00Z")
        .replace("<VERSION>", env!("CARGO_PKG_VERSION"));
    let wire = assert_json_value_round_trip::<PlanFile>(&fixture);
    assert_eq!(PlanFile::CURRENT_VERSION, 56);
    assert_eq!(
        wire["provider_configs"][0]["attributes"]["region"],
        serde_json::json!({"String":"ap-northeast-1"})
    );
    assert_eq!(
        wire["provider_configs"][0]["attributes"]["api_token"]["SecretEnv"]["variable"],
        "FOO_TOKEN"
    );
    assert!(!wire.to_string().contains("tok-PLAINTEXT-123"));
}

#[test]
fn previous_saved_plan_version_rejected_before_secret_decode() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("previous.plan.json");
    let mut wire: Value = serde_json::from_str(include_str!(
        "fixtures/module_binding_wire_compat/carina.v56.plan.json"
    ))
    .unwrap();
    wire["version"] = serde_json::json!(55);
    wire["provider_configs"] =
        serde_json::json!([{"name":"acme", "attributes":{"api_token":{"SecretEnv":"invalid"}}}]);
    std::fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
    let output = command_output::output(
        std::process::Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(directory.path())
            .env("NO_COLOR", "1")
            .args(["apply", "--auto-approve", "--lock=false"])
            .arg(&path),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a format-55 plan must not apply");
    assert!(
        stderr.contains("Unsupported plan file version: 55 (expected 56)"),
        "{stderr}"
    );
    assert!(stderr.contains("Re-run `carina plan --out"), "{stderr}");
    assert!(!stderr.contains("corrupted"), "{stderr}");
}

fn assert_json_value_round_trip<T>(fixture: &str) -> Value
where
    T: DeserializeOwned + Serialize,
{
    let original: Value = serde_json::from_str(fixture).expect("fixture must contain valid JSON");
    let decoded: T = serde_json::from_str(fixture).expect("fixture must deserialize");
    assert_eq!(
        carina_core::utils::pretty_with_newline(&decoded).expect("current writer"),
        fixture,
        "the current format must retain the exact fixture bytes",
    );
    let reserialized = serde_json::to_value(decoded).expect("fixture must re-serialize");

    assert_eq!(reserialized, original);
    reserialized
}

fn assert_module_prefixed_addresses(addresses: BTreeSet<String>) {
    for expected in [
        "direct.seed",
        "direct.consumer",
        "direct.nested.leaf",
        "looped[0].seed",
        "looped[0].consumer",
        "looped[0].nested.leaf",
    ] {
        assert!(
            addresses.contains(expected),
            "decoded fixture is missing absolute address {expected:?}: {addresses:?}",
        );
    }
}

// Keep current fixture payloads and field order while supplying this checkout's
// source spelling and identity. Historical versions are checked at the header.
fn current_plan_fixture(fixture: &str) -> String {
    let mut wire: Value = serde_json::from_str(fixture).unwrap();
    assert_eq!(wire["version"], PlanFile::CURRENT_VERSION);
    let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/module_binding_wire_compat");
    wire["source_path"] =
        serde_json::to_value(carina_core::paths::PersistedPath::new(&source_root).unwrap())
            .unwrap();
    wire["source_identity"] =
        serde_json::to_value(carina_core::paths::CanonicalPath::new(&source_root).unwrap())
            .unwrap();
    carina_core::utils::pretty_with_newline(&wire).unwrap()
}

#[test]
fn current_state_binding_addresses_and_resolved_dependencies_round_trip() {
    assert_eq!(StateFile::CURRENT_VERSION, 23);
    let fixture = include_str!("fixtures/module_binding_wire_compat/carina.state.json");
    let original: Value = serde_json::from_str(fixture).expect("fixture must contain valid JSON");
    let decoded: StateFile = load_state(fixture).expect("fixture must pass the state version gate");
    let addresses = decoded
        .resources()
        .iter()
        .flat_map(|resource| resource.binding.iter())
        .map(|address| address.as_str().to_string())
        .collect();
    assert_eq!(
        carina_core::utils::pretty_with_newline(&decoded).unwrap(),
        fixture,
        "format 23 must retain the exact state fixture bytes"
    );
    let reserialized = serde_json::to_value(&decoded).expect("fixture must re-serialize");

    assert_eq!(reserialized, original);
    assert_module_prefixed_addresses(addresses);
}

#[test]
fn current_saved_plan_binding_addresses_and_resolved_dependencies_round_trip() {
    let fixture = current_plan_fixture(include_str!(
        "fixtures/module_binding_wire_compat/carina.v56.plan.json"
    ));
    assert_json_value_round_trip::<PlanFile>(&fixture);

    let decoded: PlanFile = serde_json::from_str(&fixture).expect("fixture must deserialize");
    let addresses = decoded
        .plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            UnresolvedSavedEffect::Create(resource) => Some(resource),
            _ => None,
        })
        .flat_map(|resource| resource.as_resource().binding.iter())
        .map(|address| address.as_str().to_string())
        .collect();

    assert_module_prefixed_addresses(addresses);
}

#[test]
fn completed_read_mixed_base_saved_plan_round_trips_every_byte() {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/plan_display/reads_mixed");
    let fixture = include_str!("fixtures/plan_display/reads_mixed/carina.v56.plan.json")
        .replace("<TIMESTAMP>", "2026-12-07T00:00:00Z")
        .replace("<SOURCE>", source.to_str().unwrap())
        .replace("<VERSION>", env!("CARGO_PKG_VERSION"));
    let wire = assert_json_value_round_trip::<PlanFile>(&fixture);
    assert_eq!(wire["version"], 56);
    assert_eq!(
        wire["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect.get("Read").is_some())
            .count(),
        2
    );
    let outcomes = wire["data_source_values"].as_array().unwrap();
    assert_eq!(outcomes[0]["value"]["kind"], "read");
    assert_eq!(outcomes[1]["value"]["kind"], "deferred_to_apply");
}

#[test]
fn v47_saved_plan_is_rejected_before_removed_unknown_tags_are_decoded() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("v47.plan.json");
    let wire = serde_json::json!({
        "version": 47,
        "timestamp": "2026-12-06T00:00:00Z",
        "source_path": directory.path(),
        "plan": {"Unknown": {"UpstreamRef": {"path": {
            "binding": "up", "attribute": "name"
        }}}}
    });
    std::fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
    let output = command_output::output(
        std::process::Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(directory.path())
            .env("NO_COLOR", "1")
            .args(["apply", "--auto-approve", "--lock=false"])
            .arg(&path),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a format-47 plan must not apply");
    assert!(
        stderr.contains("Unsupported plan file version: 47 (expected 56)"),
        "{stderr}"
    );
    assert!(stderr.contains("Re-run `carina plan --out"), "{stderr}");
    assert!(!stderr.contains("unknown variant"), "{stderr}");
    assert!(!stderr.contains("corrupted"), "{stderr}");
}

#[test]
fn non_current_saved_plans_require_regeneration_before_payload_decode() {
    assert_eq!(PlanFile::CURRENT_VERSION, 56);
    for found in [45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 57] {
        let wire = serde_json::json!({
            "version": found,
            "timestamp": "2026-01-01T00:00:00Z",
            "source_path": ".",
            "source_identity": {"invalid": true},
            "plan": "invalid payload"
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stale.plan.json");
        std::fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        let output = command_output::output(
            std::process::Command::new(env!("CARGO_BIN_EXE_carina"))
                .current_dir(directory.path())
                .env("NO_COLOR", "1")
                .args(["apply", "--auto-approve", "--lock=false"])
                .arg(&path),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "a non-current plan must not apply"
        );
        assert!(
            stderr.contains(&format!(
                "Unsupported plan file version: {found} (expected 56)"
            )),
            "{stderr}"
        );
        assert!(stderr.contains("Re-run `carina plan --out"), "{stderr}");
    }
}

#[test]
fn current_deferred_replacement_admission_requests_round_trip() {
    let fixture = current_plan_fixture(include_str!(
        "fixtures/module_binding_wire_compat/carina.update-delete.v56.plan.json"
    ));
    let wire = assert_json_value_round_trip::<PlanFile>(&fixture);
    let snapshots = wire["plan"]["replacement_inputs"]["old_instances"]
        .as_array()
        .unwrap();
    assert_eq!(snapshots.len(), 4);
    for snapshot in snapshots {
        assert_eq!(snapshot["instance"]["generation"], "Current");
        assert!(snapshot["instance"]["identifier"].is_string());
        assert!(snapshot["attributes"]["name"].is_object());
    }
    let decoded: PlanFile = serde_json::from_str(&fixture).unwrap();
    let replacements = decoded
        .plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            UnresolvedSavedEffect::DeferredReplace(payload) => Some(payload),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(replacements.len(), 2);
    for payload in replacements {
        let dependent = payload
            .required_by()
            .expect("fixture retains its dependency requirement");
        assert_eq!(dependent.iter().len(), 1);
        assert!(
            dependent
                .iter()
                .next()
                .unwrap()
                .render()
                .ends_with(".consumer")
        );
        assert_eq!(payload.deletes().len(), 1);
        assert!(
            payload.deletes()[0]
                .previous_attributes
                .contains_key("name")
        );
        assert_eq!(
            payload.display_glyph(),
            "~",
            "wire intents are not admitted previews"
        );
    }
    for effect in wire["plan"]["effects"].as_array().unwrap() {
        if let Some(payload) = effect.get("DeferredReplace") {
            assert_eq!(payload["required_children"].as_array().unwrap().len(), 1);
            assert_eq!(
                payload["required_children"][0][0],
                payload["deletes"][0]["id"]
            );
            assert_eq!(payload["required_children"][0][1], payload["required_by"]);
        }
    }
}

#[test]
fn current_plans_accept_resolved_scalar_template_directives() {
    use carina_core::resource::LoopDirective;

    assert_eq!(PlanFile::CURRENT_VERSION, 56);
    for fixture in [
        include_str!("fixtures/module_binding_wire_compat/carina.v56.plan.json"),
        include_str!("fixtures/module_binding_wire_compat/carina.update-delete.v56.plan.json"),
    ] {
        // Current plans retain the scalar loop-directive encoding accepted by
        // main format 38 alongside complete dependency addresses.
        let wire: Value = serde_json::from_str(&current_plan_fixture(fixture)).unwrap();
        let plan: PlanFile = serde_json::from_value(wire.clone()).unwrap();
        let mut templates = 0;
        for effect in plan.plan.effects() {
            let template = match effect {
                UnresolvedSavedEffect::DeferredCreate(payload) => payload.template(),
                UnresolvedSavedEffect::DeferredReplace(payload) => payload.template(),
                UnresolvedSavedEffect::Read { .. }
                | UnresolvedSavedEffect::Create(_)
                | UnresolvedSavedEffect::ResumeCreate { .. }
                | UnresolvedSavedEffect::Update { .. }
                | UnresolvedSavedEffect::Delete { .. }
                | UnresolvedSavedEffect::Import { .. }
                | UnresolvedSavedEffect::Remove { .. }
                | UnresolvedSavedEffect::Move(_)
                | UnresolvedSavedEffect::ReleaseListKeys { .. }
                | UnresolvedSavedEffect::Wait { .. } => continue,
            };
            templates += 1;
            assert!(matches!(
                template.template_resource().directives().force_delete,
                LoopDirective::Resolved(_)
            ));
            assert!(matches!(
                template
                    .template_resource()
                    .directives()
                    .create_before_destroy,
                LoopDirective::Resolved(_)
            ));
        }
        assert_eq!(templates, 2);
        assert_eq!(serde_json::to_value(plan).unwrap(), wire);
    }
}

#[test]
fn current_saved_plan_dependency_addresses_keep_module_prefixes() {
    let fixture = current_plan_fixture(include_str!(
        "fixtures/module_binding_wire_compat/carina.v56.plan.json"
    ));
    assert_json_value_round_trip::<PlanFile>(&fixture);

    let decoded: PlanFile = serde_json::from_str(&fixture).expect("fixture must deserialize");
    let addresses = decoded
        .plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            UnresolvedSavedEffect::Create(resource) => Some(resource),
            _ => None,
        })
        .flat_map(|resource| {
            resource
                .value_dependencies()
                .iter()
                .chain(resource.explicit_dependencies().iter())
        })
        .map(|dependency| dependency.identity_str().to_owned())
        .collect::<BTreeSet<_>>();

    assert_eq!(
        addresses,
        BTreeSet::from([
            "direct.seed".to_string(),
            "direct.consumer".to_string(),
            "looped[0].seed".to_string(),
            "looped[0].consumer".to_string(),
            "root".to_string(),
        ]),
    );
}

#[test]
fn current_saved_plan_pending_prefix_and_consumer_reference_round_trip() {
    let fixture = current_plan_fixture(include_str!(
        "fixtures/issue_4677_pending_prefix/pending.v56.plan.json"
    ));
    let wire = assert_json_value_round_trip::<PlanFile>(&fixture);
    assert_eq!(wire["version"], 56);
    let marker = serde_json::json!({"Unknown":{"PendingPrefixName":{"prefix":"a-"}}});
    let reference = serde_json::json!({"ResourceRef":{"path":{"binding":"r","attribute":"name"}}});
    assert_eq!(
        wire["plan"]["effects"][0]["Create"]["attributes"]["name"],
        marker
    );
    assert_eq!(
        wire["plan"]["effects"][0]["Create"]["prefixes"]["name"],
        "a-"
    );
    assert_eq!(
        wire["plan"]["effects"][1]["Create"]["attributes"]["comment"],
        reference
    );
    assert_eq!(wire["sorted_resources"][0]["attributes"]["name"], marker);
    assert_eq!(
        wire["sorted_resources"][1]["attributes"]["comment"],
        reference
    );
    assert_eq!(
        wire["unresolved_resources"][0]["attributes"]["name_prefix"],
        serde_json::json!({"String":"a-"})
    );
    assert_eq!(
        wire["unresolved_resources"][1]["attributes"]["comment"],
        reference
    );
}

fn json_dependency_identities(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .expect("resolved-dependency slot must be a JSON array")
        .iter()
        .map(|value| {
            assert!(
                value["provider"].is_string(),
                "dependency includes provider routing: {value}"
            );
            assert!(
                value["resource_type"].is_string(),
                "dependency includes resource type: {value}"
            );
            value["identity"]
                .as_str()
                .expect("dependency includes resolved identity")
                .to_owned()
        })
        .collect()
}

#[test]
fn current_deferred_effects_keep_bound_wire_ids_and_typed_template_addresses() {
    for (fixture, variant) in [
        (
            include_str!("fixtures/module_binding_wire_compat/carina.v56.plan.json"),
            "DeferredCreate",
        ),
        (
            include_str!("fixtures/module_binding_wire_compat/carina.update-delete.v56.plan.json"),
            "DeferredReplace",
        ),
    ] {
        let round_tripped =
            assert_json_value_round_trip::<PlanFile>(&current_plan_fixture(fixture));
        assert_eq!(round_tripped["version"], PlanFile::CURRENT_VERSION);
        let deferred = round_tripped["plan"]["effects"]
            .as_array()
            .expect("saved effects")
            .iter()
            .filter_map(|effect| effect.get(variant))
            .collect::<Vec<_>>();
        assert_eq!(deferred.len(), 2, "fixture must exercise {variant}");
        let mut bindings = BTreeSet::new();
        for effect in deferred {
            let binding = effect["template"]["target"]["binding"]
                .as_str()
                .expect("bound loop");
            bindings.insert(binding.to_owned());
            assert_eq!(
                effect["id"]["identity"], binding,
                "bound wire identity remains the bound spelling"
            );
            assert_eq!(
                effect["template"]["template_resource"]["id"]["identity"],
                format!("{binding}[?]")
            );
            assert_eq!(
                effect["template"]["template_resource"]["binding"],
                format!("{binding}[?]")
            );
        }
        assert_eq!(
            bindings,
            BTreeSet::from([
                "direct.children".to_owned(),
                "looped[0].children".to_owned()
            ])
        );
    }
}

#[test]
fn current_update_delete_plan_keeps_prefixed_wait_and_dependency_slots() {
    let fixture =
        include_str!("fixtures/module_binding_wire_compat/carina.update-delete.v56.plan.json");
    let round_tripped = assert_json_value_round_trip::<PlanFile>(&current_plan_fixture(fixture));

    let wait_bindings = round_tripped["wait_bindings"]
        .as_array()
        .expect("saved plan must contain wait bindings")
        .iter()
        .map(|wait| {
            (
                wait["binding"].as_str().expect("wait binding").to_string(),
                wait["target"].as_str().expect("wait target").to_string(),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        wait_bindings,
        BTreeSet::from([
            (
                "direct.consumer_ready".to_string(),
                "direct.consumer".to_string(),
            ),
            (
                "looped[0].consumer_ready".to_string(),
                "looped[0].consumer".to_string(),
            ),
        ]),
    );

    let effects = round_tripped["plan"]["effects"]
        .as_array()
        .expect("saved plan effects");
    let read_bindings = effects
        .iter()
        .filter_map(|effect| effect.get("Read"))
        .map(|read| {
            read["resource"]["binding"]
                .as_str()
                .expect("data-source binding")
                .to_string()
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        read_bindings,
        BTreeSet::from(["direct.lookup".to_string(), "looped[0].lookup".to_string(),]),
    );

    let waits = effects
        .iter()
        .filter_map(|effect| effect.get("Wait"))
        .collect::<Vec<_>>();
    assert_eq!(waits.len(), 2, "fixture must exercise Wait effects");
    for wait in waits {
        let identity = wait["id"]["identity"].as_str().expect("wait identity");
        let prefix = identity
            .strip_suffix(".consumer_ready")
            .expect("module-prefixed wait identity");
        let expected_target = format!("{prefix}.consumer");
        assert_eq!(
            wait["target_id"]["identity"].as_str(),
            Some(expected_target.as_str()),
            "Wait target must retain its absolute spelling",
        );
        assert_eq!(
            json_dependency_identities(&wait["explicit_dependencies"]),
            BTreeSet::from([format!("{prefix}.seed")]),
            "Wait dependencies must retain absolute spellings",
        );
    }

    let updates = effects
        .iter()
        .filter_map(|effect| effect.get("Update"))
        .collect::<Vec<_>>();
    assert_eq!(updates.len(), 2, "fixture must exercise Update effects");
    for update in updates {
        let binding = update["to"]["binding"].as_str().expect("update binding");
        let prefix = binding
            .strip_suffix(".consumer")
            .expect("module-prefixed consumer update");
        assert_eq!(
            json_dependency_identities(&update["from"]["dependency_bindings"]),
            BTreeSet::from([format!("{prefix}.seed"), "root".to_string()]),
            "Update.from dependency bindings must retain absolute spellings",
        );
        assert_eq!(
            json_dependency_identities(&update["to"]["explicit_dependencies"]),
            BTreeSet::from([format!("{prefix}.seed"), "root".to_string()]),
            "Update.to directive dependencies must retain absolute spellings",
        );
    }

    let deletes = effects
        .iter()
        .filter_map(|effect| effect.get("Delete"))
        .collect::<Vec<_>>();
    assert_eq!(
        deletes.len(),
        4,
        "nested removals and deferred-source replacements"
    );
    let nested_deletes = deletes
        .iter()
        .copied()
        .filter(|delete| {
            delete["binding"]
                .as_str()
                .expect("delete binding")
                .ends_with(".nested.leaf")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        nested_deletes.len(),
        2,
        "fixture must retain both nested Delete effects"
    );
    let source_deletes = deletes
        .iter()
        .copied()
        .filter(|delete| {
            delete["binding"]
                .as_str()
                .expect("delete binding")
                .ends_with(".deferred_source")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        source_deletes.len(),
        2,
        "both deferred sources must be replaced"
    );
    for delete in source_deletes {
        assert_eq!(delete["id"]["identity"], delete["binding"]);
        assert!(json_dependency_identities(&delete["dependencies"]).is_empty());
        assert!(json_dependency_identities(&delete["explicit_dependencies"]).is_empty());
    }
    for delete in nested_deletes {
        let binding = delete["binding"].as_str().expect("delete binding");
        let prefix = binding
            .strip_suffix(".nested.leaf")
            .expect("module-prefixed nested delete");
        let expected = BTreeSet::from([format!("{prefix}.consumer")]);
        assert_eq!(
            json_dependency_identities(&delete["dependencies"]),
            expected,
            "Delete dependencies must retain absolute spellings",
        );
        assert_eq!(
            json_dependency_identities(&delete["explicit_dependencies"]),
            expected,
            "Delete explicit dependencies must retain absolute spellings",
        );
        assert!(
            delete["directives"].get("depends_on").is_none(),
            "authored dependency operands cannot reappear on a resolved delete"
        );
    }
}

#[test]
fn current_plan_fixtures_record_current_schema_fingerprints() {
    use carina_cli::commands::plan::TypeSchemaFingerprint;
    use carina_core::schema::SchemaRegistry;
    let mut registry = SchemaRegistry::new();
    registry
        .insert_provider_witness("mock", &carina_provider_mock::builtin_schema_witness())
        .unwrap();
    for fixture in [
        include_str!("fixtures/module_binding_wire_compat/carina.v56.plan.json"),
        include_str!("fixtures/module_binding_wire_compat/carina.update-delete.v56.plan.json"),
    ] {
        let plan: PlanFile = serde_json::from_str(fixture).unwrap();
        let mut expected = std::collections::BTreeMap::new();
        let mut actual = std::collections::BTreeMap::new();
        for (provider, fingerprint) in &plan.schema_fingerprints().providers {
            for schema in &fingerprint.schemas {
                let TypeSchemaFingerprint::Present(recorded) = &schema.fingerprint else {
                    panic!("fixture schemas are present");
                };
                let key = format!("{provider}:{:?}:{}", schema.kind, schema.resource_type);
                expected.insert(key.clone(), recorded.clone());
                actual.insert(
                    key,
                    registry
                        .get(provider, &schema.resource_type, schema.kind)
                        .unwrap()
                        .semantic_fingerprint(),
                );
            }
        }
        assert_eq!(
            actual, expected,
            "format 56 fixtures must carry current fingerprints"
        );
    }
}

#[test]
fn current_saved_plan_dependency_reference_hints_round_trip_symmetrically() {
    let fixture = current_plan_fixture(include_str!(
        "fixtures/module_binding_wire_compat/carina.v56.plan.json"
    ));
    let mut wire: Value = serde_json::from_str(&fixture).unwrap();
    let dependency = serde_json::json!({"provider": "mock", "resource_type": "test.resource", "identity": "direct.seed"});
    let resource = &mut wire["plan"]["effects"][0]["Read"]["resource"];
    resource["value_dependencies"] = serde_json::json!([dependency]);
    resource["value_dependency_reads"] = serde_json::json!([{
        "id": dependency, "read": "Unknown", "references": {"name_regex": "direct.rid"}
    }]);
    let decoded: PlanFile = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        wire,
        "nonempty reference hints must survive a saved plan"
    );
    wire["plan"]["effects"][0]["Read"]["resource"]["value_dependency_reads"][0]["references"] =
        serde_json::json!({});
    let decoded: PlanFile = serde_json::from_value(wire).unwrap();
    let encoded = serde_json::to_value(decoded).unwrap();
    let entry = &encoded["plan"]["effects"][0]["Read"]["resource"]["value_dependency_reads"][0];
    assert!(
        entry.get("references").is_none(),
        "empty reference maps must be omitted"
    );
    let decoded: PlanFile = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
}

#[test]
fn current_saved_plan_through_wait_dependency_route_round_trips() {
    let fixture = current_plan_fixture(include_str!(
        "fixtures/module_binding_wire_compat/carina.v56.plan.json"
    ));
    let mut wire: Value = serde_json::from_str(&fixture).unwrap();
    let dependency = serde_json::json!({"provider": "mock", "resource_type": "test.resource", "identity": "direct.seed"});
    let resource = &mut wire["plan"]["effects"][0]["Read"]["resource"];
    resource["value_dependencies"] = serde_json::json!([dependency]);
    resource["value_dependency_reads"] = serde_json::json!([{
        "id": dependency, "read": "Unknown", "references": {"name_regex": "direct.ready.identifier"},
        "route": "ThroughWait"
    }]);
    let decoded: PlanFile = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);

    wire["plan"]["effects"][0]["Read"]["resource"]["value_dependency_reads"][0]["route"] =
        serde_json::json!("Direct");
    let decoded: PlanFile = serde_json::from_value(wire).unwrap();
    let encoded = serde_json::to_value(decoded).unwrap();
    assert!(
        encoded["plan"]["effects"][0]["Read"]["resource"]["value_dependency_reads"][0]
            .get("route")
            .is_none()
    );
    let decoded: PlanFile = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
}
