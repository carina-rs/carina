#[path = "support/credential_defaults.rs"]
mod fixture;
use fixture::*;
#[test]
fn omitted_secret_default_reaches_initialize() {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    let output = fixture.run(&["plan", ".", "--json"], &[("ACME_TOKEN", TOKEN)]);
    success(&output);
    assert!(!text(&output).contains(TOKEN));
    assert!(
        text(&output).contains("initialize saw api_token=(secret)"),
        "{}",
        text(&output)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["provider_configs"][0]["attributes"]["api_token"]["SecretEnv"]["variable"],
        "ACME_TOKEN"
    );
}
#[test]
fn all_defaults_missing_names_ordered_candidates() {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    for value in [None, Some("")] {
        let values = value.map(|v| vec![("ACME_TOKEN", v)]).unwrap_or_default();
        let output = fixture.run(&["plan", "."], &values);
        assert!(!output.status.success(), "{}", text(&output));
        assert!(text(&output).contains("provider acme: secret attribute api_token is required; set one of ACME_TOKEN, ACME_TOKEN_FALLBACK, or write api_token = env(\"NAME\") in the provider block"), "{}", text(&output));
        assert!(!text(&output).contains("initialize saw"));
    }
}
#[test]
fn authored_secret_empty_errors_without_default_fallback() {
    let fixture = Fixture::new("defaults_authored", true);
    fixture.init();
    for attribute in ["api_token", "opt_token"] {
        std::fs::write(fixture.file("providers.crn"), format!("provider acme {{ source = \"file://acme.wasm\" {attribute} = env(\"FOO_TOKEN\") }}\n")).unwrap();
        for value in [None, Some("")] {
            let mut values = vec![("ACME_TOKEN", TOKEN), ("OPT_TOKEN", "private-opt-default")];
            if let Some(value) = value {
                values.push(("FOO_TOKEN", value));
            }
            let output = fixture.run(&["plan", "."], &values);
            assert!(!output.status.success(), "{}", text(&output));
            let reason = if value.is_some() { "empty" } else { "not set" };
            assert!(text(&output).contains(&format!("secret attribute {attribute} reads environment variable FOO_TOKEN, which is {reason}")), "{}", text(&output));
        }
    }
}
#[test]
fn saved_provider_secret_fallback_name_change_rejected_even_for_same_value() {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    success(&fixture.run(&["apply", ".", "--auto-approve"], &[("ACME_TOKEN", TOKEN)]));
    std::fs::write(
        fixture.file("main.crn"),
        r#"let probe = acme.test.widget { name = "probe" }
let next = acme.test.widget { name = "next" }
"#,
    )
    .unwrap();
    success(&fixture.run(
        &["plan", ".", "--out", "plan.json"],
        &[("ACME_TOKEN", TOKEN)],
    ));
    let before = fixture.state();
    assert!(before.is_some());
    let output = fixture.run(
        &["apply", "plan.json", "--auto-approve"],
        &[("ACME_TOKEN_FALLBACK", TOKEN)],
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("saved plan provider acme: secret attribute api_token changed since the plan was created; run carina plan again"), "{}", text(&output));
    assert_eq!(fixture.state(), before);
    assert!(!text(&output).contains("create saw"));
}

#[test]
fn default_secret_selects_first_nonempty_name() {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    for (first, selected) in [
        (Some(TOKEN), "ACME_TOKEN"),
        (None, "ACME_TOKEN_FALLBACK"),
        (Some(""), "ACME_TOKEN_FALLBACK"),
    ] {
        let mut values = vec![("ACME_TOKEN_FALLBACK", TOKEN)];
        if let Some(first) = first {
            values.push(("ACME_TOKEN", first));
        }
        let output = fixture.run(&["plan", ".", "--json"], &values);
        success(&output);
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            json["provider_configs"][0]["attributes"]["api_token"]["SecretEnv"]["variable"],
            selected
        );
    }
}
#[test]
fn optional_default_unset_is_omitted() {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    let output = fixture.run(&["plan", ".", "--json"], &[("ACME_TOKEN", TOKEN)]);
    success(&output);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        json["provider_configs"][0]["attributes"]
            .get("opt_token")
            .is_none()
    );
}
#[test]
fn authored_env_name_needs_no_additional_consent() {
    let fixture = Fixture::new("defaults_authored", true);
    fixture.init();
    let output = fixture.run(&["plan", ".", "--json"], &[("FOO_TOKEN", TOKEN)]);
    success(&output);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        json["provider_configs"][0]["attributes"]["api_token"]["SecretEnv"]["variable"],
        "FOO_TOKEN"
    );
    assert!(
        !String::from_utf8(fixture.lock())
            .unwrap()
            .contains("FOO_TOKEN")
    );
}
#[test]
fn named_instances_share_consent_and_keep_separate_secret_sources() {
    let fixture = Fixture::new("defaults_named", true);
    fixture.init();
    let output = fixture.run(
        &["plan", ".", "--json"],
        &[("ACME_TOKEN", TOKEN), ("FOO_TOKEN", "private-staging")],
    );
    success(&output);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let configs = json["provider_configs"].as_array().unwrap();
    assert_eq!(configs.len(), 2);
    for config in configs {
        assert_eq!(
            config["attributes"]["api_token"]["SecretEnv"]["variable"],
            if config["binding"].as_str() == Some("staging") {
                "FOO_TOKEN"
            } else {
                "ACME_TOKEN"
            }
        );
    }
    assert!(!text(&output).contains("private-staging"));
    let applied = fixture.run(
        &["apply", ".", "--auto-approve"],
        &[("ACME_TOKEN", TOKEN), ("FOO_TOKEN", "private-staging")],
    );
    success(&applied);
    let state: serde_json::Value = serde_json::from_slice(&fixture.state().unwrap()).unwrap();
    let resources = state["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);
    for resource in resources {
        let receipt = &resource["current"]["attributes"];
        assert_eq!(receipt["received"], receipt["name"] == "probe", "{state}");
        assert_eq!(receipt["guest_env_absent"], true, "{state}");
    }
}
#[test]
fn declared_defaults_use_secret_env_markers_and_host_masking() {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    let output = fixture.run(
        &["plan", ".", "--json", "--out", "plan.json"],
        &[
            ("ACME_TOKEN", TOKEN),
            ("OPT_TOKEN", "private-optional"),
            ("CARINA_WASI_HTTP_TRACE", "1"),
            (
                "RUST_LOG",
                "warn,carina=trace,carina_cli=trace,carina_core=trace,carina_plugin_host=trace",
            ),
        ],
    );
    success(&output);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.file("plan.json")).unwrap()).unwrap();
    assert_eq!(json, saved);
    for attribute in ["api_token", "opt_token"] {
        assert!(
            json["provider_configs"][0]["attributes"][attribute]["SecretEnv"]["hash"]
                .as_str()
                .unwrap()
                .starts_with("$argon2id$")
        );
    }
    assert!(!text(&output).contains(TOKEN));
    assert!(!text(&output).contains("private-optional"));
    assert!(text(&output).contains("(secret)"));
    assert!(text(&output).contains("secret-config-trace"));
}
fn saved_default(candidate: Option<&str>, accepted: bool) {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    success(&fixture.run(&["apply", ".", "--auto-approve"], &[("ACME_TOKEN", TOKEN)]));
    std::fs::write(
        fixture.file("main.crn"),
        r#"let probe = acme.test.widget { name = "probe" }
let next = acme.test.widget { name = "next" }
"#,
    )
    .unwrap();
    success(&fixture.run(
        &["plan", ".", "--out", "plan.json"],
        &[("ACME_TOKEN", TOKEN)],
    ));
    let before = fixture.state();
    assert!(before.is_some());
    let values = candidate
        .map(|value| vec![("ACME_TOKEN", value)])
        .unwrap_or_default();
    let output = fixture.run(&["apply", "plan.json", "--auto-approve"], &values);
    if accepted {
        success(&output);
    } else {
        assert!(!output.status.success(), "{}", text(&output));
        assert_eq!(fixture.state(), before);
        assert!(!text(&output).contains("create saw"));
    }
}
#[test]
fn saved_provider_default_same_name_and_value_applies() {
    saved_default(Some(TOKEN), true);
}
#[test]
fn saved_provider_default_changed_or_unset_rejected() {
    for value in [None, Some(""), Some("changed-private")] {
        saved_default(value, false);
    }
}
#[test]
fn read_only_commands_receive_preread_defaults() {
    for args in [
        vec!["state", "refresh", "."],
        vec!["destroy", ".", "--auto-approve"],
    ] {
        let fixture = Fixture::new("defaults", true);
        fixture.init();
        for optional in [false, true] {
            for value in [None, Some(""), Some(TOKEN)] {
                success(&fixture.run(&["apply", ".", "--auto-approve"], &[("ACME_TOKEN", TOKEN)]));
                let before = fixture.state();
                let mut values = if optional {
                    vec![("ACME_TOKEN", TOKEN)]
                } else {
                    vec![]
                };
                if let Some(value) = value {
                    values.push((if optional { "OPT_TOKEN" } else { "ACME_TOKEN" }, value));
                }
                let output = fixture.run(&args, &values);
                if optional || value == Some(TOKEN) {
                    success(&output);
                } else {
                    assert!(!output.status.success(), "{}", text(&output));
                    assert_eq!(fixture.state(), before);
                    assert!(
                        text(&output).contains("secret attribute api_token is required"),
                        "{}",
                        text(&output)
                    );
                }
                assert!(!text(&output).contains(TOKEN));
            }
        }
    }
}

#[test]
fn required_default_unset_names_variable() {
    let fixture = Fixture::new("defaults", true);
    fixture.rewrite_declaration(serde_json::json!({"api_token":{"env":["ACME_TOKEN"]}}));
    fixture.init();
    let output = fixture.run(&["plan", "."], &[]);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("provider acme: secret attribute api_token is required; set ACME_TOKEN, or write api_token = env(\"NAME\") in the provider block"), "{}", text(&output));
}
#[test]
fn secret_form_suggestion_includes_declared_default() {
    let fixture = Fixture::new("defaults_literal", true);
    fixture.rewrite_declaration(serde_json::json!({"api_token":{"env":["ACME_TOKEN"]}}));
    fixture.init();
    let output = fixture.run(&["validate", ".", "--json"], &[]);
    assert!(!output.status.success(), "{}", text(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["errors"][0]["code"], "provider-secret-form");
    assert_eq!(
        json["errors"][0]["message"],
        "api_token is a secret attribute of provider acme; write env(\"NAME\") directly, or omit it to read ACME_TOKEN."
    );
}
#[test]
fn runtime_load_rejects_missing_or_stale_credential_consent_before_env_read() {
    let fixture = Fixture::new("defaults", true);
    fixture.init();
    success(&fixture.run(
        &["plan", ".", "--out", "plan.json"],
        &[("ACME_TOKEN", TOKEN)],
    ));
    let original: toml::Value =
        toml::from_str(&String::from_utf8(fixture.lock()).unwrap()).unwrap();
    for stale in [false, true] {
        let mut lock = original.clone();
        if stale {
            lock["provider"][0]["credentials"]["attributes"]["api_token"] =
                toml::Value::try_from(vec!["ACME_TOKEN_FALLBACK", "ACME_TOKEN"]).unwrap();
        } else {
            lock["provider"][0]
                .as_table_mut()
                .unwrap()
                .remove("credentials");
        }
        std::fs::write(
            fixture.file("carina-providers.lock"),
            toml::to_string(&lock).unwrap(),
        )
        .unwrap();
        success(&fixture.run(&["validate", "."], &[]));
        for args in [
            vec!["plan", "."],
            vec!["apply", ".", "--auto-approve"],
            vec!["apply", "plan.json", "--auto-approve"],
        ] {
            let output = fixture.run(&args, &[("ACME_TOKEN", TOKEN)]);
            assert!(!output.status.success(), "{}", text(&output));
            assert!(
                text(&output).contains("credential declaration differs from the lock"),
                "{}",
                text(&output)
            );
            assert!(text(&output).contains("carina init"), "{}", text(&output));
            assert!(!text(&output).contains(TOKEN));
            assert!(!text(&output).contains("initialize saw"));
        }
    }
}
#[test]
fn module_resources_use_root_secret_defaults() {
    let fixture = Fixture::new("defaults_module", true);
    fixture.init();
    let output = fixture.run(&["apply", ".", "--auto-approve"], &[("ACME_TOKEN", TOKEN)]);
    success(&output);
    assert!(!text(&output).contains(TOKEN));
    assert!(
        text(&output).contains("create saw api_token=(secret)"),
        "{}",
        text(&output)
    );
}

#[test]
fn credential_section_unknown_attribute_is_load_error() {
    let fixture = Fixture::new("defaults", true);
    fixture.rewrite_declaration(serde_json::json!({"api_tokn":{"env":["ACME_TOKEN"]}}));
    fixture.init();
    for args in [
        vec!["validate", "."],
        vec!["plan", "."],
        vec!["apply", ".", "--auto-approve"],
    ] {
        let output = fixture.run(&args, &[("ACME_TOKEN", TOKEN)]);
        assert!(!output.status.success(), "{}", text(&output));
        assert!(text(&output).contains("provider acme declares a default environment variable for api_tokn, which is not in its configuration schema"), "{}", text(&output));
    }
    assert_lsp_load_error(
        &fixture,
        "provider acme declares a default environment variable for api_tokn, which is not in its configuration schema",
    );
}
#[test]
fn credential_section_public_attribute_is_load_error() {
    let fixture = Fixture::new("defaults", true);
    fixture.rewrite_declaration(serde_json::json!({"region":{"env":["ACME_TOKEN"]}}));
    fixture.init();
    for args in [
        vec!["validate", "."],
        vec!["plan", "."],
        vec!["apply", ".", "--auto-approve"],
    ] {
        let output = fixture.run(&args, &[("ACME_TOKEN", TOKEN)]);
        assert!(!output.status.success(), "{}", text(&output));
        assert!(text(&output).contains("provider acme declares a default environment variable for region, which is not a secret configuration attribute"), "{}", text(&output));
    }
    assert_lsp_load_error(
        &fixture,
        "provider acme declares a default environment variable for region, which is not a secret configuration attribute",
    );
}

fn assert_lsp_load_error(fixture: &Fixture, expected: &str) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let root = carina_core::paths::ResolvedPath::new(fixture.file(".")).unwrap();
        let selector = format!("file://{}", fixture.file("acme.wasm").display());
        let configs = carina_core::parser::parse_provider_factory_declarations(
            &format!("provider acme {{ source = {selector:?} }}"),
            &fixture.file("providers.crn"),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::new([])),
        )
        .unwrap();
        let providers: Vec<_> = configs
            .into_iter()
            .map(|config| (root.source_label(), config))
            .collect();
        let dirs = carina_core::UserDirs::under(&std::path::PathBuf::from(
            std::env::var_os("CARINA_TEST_HOME").unwrap(),
        ));
        let (factories, errors, _) = carina_lsp::factories::build_factories(
            Ok(&dirs),
            &providers,
            &carina_provider_resolver::TrustedLocalGrants::default(),
        );
        assert!(factories.is_empty());
        assert!(errors["acme"].contains(expected), "{errors:?}");
    });
}
