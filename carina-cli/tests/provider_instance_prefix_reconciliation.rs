//! Prefix reconciliation must select the complete provider route, including
//! when different instances have the same resource type and identity.
use std::fs;
use std::process::{Command, Output};

use carina_core::resource::{ConcreteValue, Resource, Value};
use carina_state::StateFile;
use serde_json::{Value as Json, json};

fn row(instance: Option<&str>, name: &str) -> Json {
    json!({
        "provider": "mock",
        "resource_type": "test.resource",
        "identity": "r",
        "directives": {"provider_instance": instance},
        "prefixes": {"name": "shared-"},
        "current": {
            "kind": "applied",
            "identifier": name,
            "attributes": {"name": name},
            "nested_write_only": {},
        },
    })
}

fn document(rows: Vec<Json>) -> Json {
    json!({
        "version": StateFile::CURRENT_VERSION,
        "exports_version": 1,
        "carina_version": "0.17.0",
        "lineage": "provider-instance-prefix-regression",
        "serial": 1,
        "resources": rows,
    })
}

fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

#[test]
fn provider_instance_prefix_reconciliation_applied_rows_cli() {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("backend.crn"),
        "backend local { path = 'carina.state.json' }\n",
    )
    .unwrap();
    fs::write(
        project.path().join("providers.crn"),
        "provider mock {}\nlet second = provider mock {}\n",
    )
    .unwrap();
    fs::write(
        project.path().join("carina.state.json"),
        serde_json::to_vec_pretty(&document(vec![row(None, "shared-default")])).unwrap(),
    )
    .unwrap();
    let run = |args: &[&str]| {
        success(
            Command::new(env!("CARGO_BIN_EXE_carina"))
                .current_dir(project.path())
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE")
                .args(args)
                .output()
                .unwrap(),
        )
    };
    // The loader rejects equal provider/type/identity rows even across routes.
    // Check a same-route match and a different-route miss through the CLI.
    for (directive, instance, expected) in [
        ("", Json::Null, "shared-default"),
        ("directives { provider = second }", json!("second"), ""),
    ] {
        fs::write(
            project.path().join("main.crn"),
            format!("let r = mock.test.resource {{ name_prefix = 'shared-' {directive} }}\n"),
        )
        .unwrap();
        run(&["init", "."]);
        let output = run(&["plan", "--refresh=false", "--json", "."]);
        let plan: Json = serde_json::from_slice(&output.stdout).unwrap();
        let resources = plan["sorted_resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1, "{plan:#}");
        assert_eq!(resources[0]["id"]["identity"], "r");
        assert_eq!(resources[0]["id"]["provider_instance"], instance);
        if expected.is_empty() {
            assert_eq!(
                resources[0]["attributes"]["name"],
                json!({"Unknown": {"PendingPrefixName": {"prefix": "shared-"}}}),
                "prefix reconciliation selected another provider instance's applied row",
            );
        } else {
            assert_eq!(
                resources[0]["attributes"]["name"],
                json!({"String": expected})
            );
        }
    }
}

#[test]
fn provider_instance_prefix_reconciliation_issued_names_lookup() {
    let mut pending = row(None, "unused");
    pending["current"] = json!({
        "kind": "create_in_flight",
        "envelope": {
            "token": "pending-default",
            "write_only": {},
            "secrets": {},
            "issued_names": {"name": "shared-issued-default"},
        },
        "started_at": "2026-10-23T08:00:00Z",
    });
    let state =
        carina_state::load_state_bytes(&serde_json::to_vec(&document(vec![pending])).unwrap())
            .unwrap();
    let mut resources: Vec<Resource> = [None, Some("second")]
        .into_iter()
        .map(|instance| {
            let mut resource =
                Resource::with_provider("mock", "test.resource", "r", instance.map(str::to_string));
            resource.prefixes.insert("name".into(), "shared-".into());
            resource.set_attr(
                "name",
                Value::Concrete(ConcreteValue::String("unreconciled".into())),
            );
            resource
        })
        .collect();

    let _ = carina_cli::wiring::reconcile_prefixed_names(&mut resources, &Some(state));

    for (resource, expected) in resources
        .iter()
        .zip(["shared-issued-default", "unreconciled"])
    {
        assert!(
            matches!(resource.get_attr("name"), Some(Value::Concrete(ConcreteValue::String(name))) if name == expected),
            "provider_instance {:?}: expected {expected}, got {:?}",
            resource.id.provider_instance,
            resource.get_attr("name"),
        );
    }
}
