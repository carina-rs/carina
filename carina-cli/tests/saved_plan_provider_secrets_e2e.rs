#[path = "support/provider_secrets.rs"]
mod fixture;
use fixture::*;

#[test]
fn json_and_out_keep_public_config_and_only_secret_env_markers() {
    let fixture = Fixture::new("wire_round_trip");
    let output = fixture.run(&["plan", ".", "--json", "--out", "plan.json"], Some(TOKEN));
    success(&output);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let out: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.file("plan.json")).unwrap()).unwrap();
    assert_eq!(json, out);
    let attributes = &json["provider_configs"][0]["attributes"];
    assert_eq!(
        attributes["region"],
        serde_json::json!({"String":"ap-northeast-1"})
    );
    assert_eq!(
        attributes["api_token"]["SecretEnv"]["variable"],
        "FOO_TOKEN"
    );
    assert!(
        attributes["api_token"]["SecretEnv"]["hash"]
            .as_str()
            .unwrap()
            .starts_with("$argon2id$")
    );
    assert!(attributes.get("opt_token").is_none());
    assert!(!json.to_string().contains(TOKEN));
}
fn saved(token: Option<&str>, rename: bool, accepted: bool) {
    let fixture = Fixture::new("direct_env");
    success(&fixture.run(&["apply", ".", "--auto-approve"], Some(TOKEN)));
    std::fs::write(fixture.file("main.crn"), "let probe = acme.test.widget { name = \"probe\" }\nlet next = acme.test.widget { name = \"next\" }\n").unwrap();
    success(&fixture.run(&["plan", ".", "--out", "plan.json"], Some(TOKEN)));
    if rename {
        fixture.providers("provider acme { source = \"file://acme.wasm\" region = \"different-public-region\" api_token = env(\"OTHER_TOKEN\") }\n");
    }
    let before = fixture.state();
    assert!(
        before.is_some(),
        "the failure control must retain an existing state document"
    );
    let output = fixture.run_with(
        &["apply", "plan.json", "--auto-approve"],
        token,
        Some(TOKEN),
    );
    if accepted {
        success(&output);
        redacted(&output);
    } else {
        assert!(!output.status.success(), "{}", text(&output));
        assert_eq!(fixture.state(), before);
        assert!(
            !text(&output).contains("create saw"),
            "mutation ran before secret verification: {}",
            text(&output)
        );
        if token.is_some_and(|token| !token.is_empty()) || rename {
            assert!(text(&output).contains("saved plan provider acme: secret attribute api_token changed since the plan was created; run carina plan again"), "{}", text(&output));
        } else {
            assert!(
                text(&output).contains("reads environment variable FOO_TOKEN, which is"),
                "{}",
                text(&output)
            );
        }
    }
    assert!(!text(&output).contains(TOKEN));
}
#[test]
fn saved_provider_secret_same_name_and_value_applies() {
    saved(Some(TOKEN), false, true);
}
#[test]
fn saved_provider_secret_changed_value_rejected() {
    saved(Some("changed-token"), false, false);
}
#[test]
fn saved_provider_secret_unset_or_empty_rejected() {
    saved(None, false, false);
    saved(Some(""), false, false);
}
#[test]
fn saved_provider_secret_authored_name_change_rejected_even_for_same_value() {
    saved(Some(TOKEN), true, false);
}

#[test]
fn saved_provider_public_config_remains_recorded() {
    let fixture = Fixture::new("direct_env");
    success(&fixture.run(&["plan", ".", "--out", "plan.json"], Some(TOKEN)));
    fixture.providers("provider acme { source = \"file://acme.wasm\" region = \"init_error\" api_token = env(\"FOO_TOKEN\") }\n");
    let output = fixture.run(&["apply", "plan.json", "--auto-approve"], Some(TOKEN));
    success(&output);
    redacted(&output);
}
