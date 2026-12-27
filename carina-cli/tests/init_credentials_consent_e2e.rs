#[path = "support/command_output.rs"]
mod command_output;
#[path = "support/credential_defaults.rs"]
mod fixture;
use fixture::*;

#[test]
#[cfg(unix)]
fn credential_decline_preserves_existing_lock() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    fixture.declare(&["ACME_TOKEN_FALLBACK", "ACME_TOKEN"]);
    let before = fixture.lock();
    let output = fixture.prompt("n\n");
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains(
            "provider source file://acme.wasm was not allowed to read environment variables"
        ),
        "{}",
        text(&output)
    );
    assert_eq!(fixture.lock(), before);
}

#[test]
#[cfg(unix)]
fn terminal_accepts_initial_and_renewed_credential_consent() {
    let fixture = Fixture::new("defaults", false);
    success(&fixture.prompt("y\n"));
    fixture.declare(&["ACME_API_TOKEN", "ACME_TOKEN"]);
    let output = fixture.prompt("y\n");
    success(&output);
    assert!(
        text(&output).contains("ACME_TOKEN, ACME_TOKEN_FALLBACK -> ACME_API_TOKEN, ACME_TOKEN"),
        "{}",
        text(&output)
    );
    assert!(
        String::from_utf8(fixture.lock())
            .unwrap()
            .contains("ACME_API_TOKEN")
    );
}

#[test]
fn init_credentials_reads_section_without_guest_execution() {
    let fixture = Fixture::new("defaults", false);
    // Instantiating this component traps in its core start function. Init must
    // inspect its retained bytes without running the guest.
    let mut bytes = wat::parse_str(
        "(component (core module $trap (func $start unreachable) (start $start)) (core instance (instantiate $trap)))",
    ).unwrap();
    append(
        &mut bytes,
        "carina:credentials",
        br#"{"version":1,"attributes":{"api_token":{"env":["ACME_TOKEN","ACME_TOKEN_FALLBACK"]}}}"#,
    );
    std::fs::write(fixture.file("acme.wasm"), bytes).unwrap();
    fixture.init();
    assert!(
        String::from_utf8(fixture.lock())
            .unwrap()
            .contains("ACME_TOKEN_FALLBACK")
    );
}
#[test]
fn credential_acceptance_writes_only_names() {
    let fixture = Fixture::new("defaults", false);
    success(&fixture.run(
        &["init", ".", "--accept-credentials", "file://acme.wasm"],
        &[("ACME_TOKEN", TOKEN)],
    ));
    let lock = String::from_utf8(fixture.lock()).unwrap();
    assert!(lock.starts_with("version = 6"), "{lock}");
    assert!(lock.contains("[provider.credentials]"));
    assert!(!lock.contains(TOKEN));
    assert!(!lock.contains("argon2"));
}
#[test]
fn nonterminal_credentials_require_separate_consent() {
    let fixture = Fixture::new("defaults", false);
    let output = fixture.run(&["init", ".", "--accept-egress", "file://acme.wasm"], &[]);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("provider source file://acme.wasm requires explicit consent to read environment variables, but stdin is not a terminal; re-run with `--accept-credentials file://acme.wasm` or add the source to the comma-separated CARINA_ACCEPT_CREDENTIALS list"), "{}", text(&output));
    assert!(!fixture.file("carina-providers.lock").exists());
    assert_eq!(
        text(&output)
            .matches("requires explicit consent to read environment variables")
            .count(),
        1,
        "{}",
        text(&output)
    );
}
#[test]
fn locked_credentials_accept_exact_declaration() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    success(&fixture.run(&["init", ".", "--locked"], &[]));
}
#[test]
fn locked_credentials_reject_missing_or_stale_record() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    fixture.declare(&["ACME_TOKEN_FALLBACK", "ACME_TOKEN"]);
    let before = fixture.lock();
    let output = fixture.run(
        &["init", ".", "--locked"],
        &[("CARINA_ACCEPT_CREDENTIALS", "file://acme.wasm")],
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("locked credential consent is missing or stale: the provider's credential declaration differs from the lock"), "{}", text(&output));
    assert_eq!(fixture.lock(), before);
}
#[test]
fn locked_init_never_prompts_or_reconsents() {
    let fixture = Fixture::new("defaults", false);
    let output = fixture.run(
        &[
            "init",
            ".",
            "--locked",
            "--accept-credentials",
            "file://acme.wasm",
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert!(
        text(&output).contains("cannot be used with"),
        "{}",
        text(&output)
    );
}
#[test]
fn credential_add_remove_reorder_requires_new_consent() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    for names in [
        vec!["ACME_TOKEN_FALLBACK", "ACME_TOKEN"],
        vec!["ACME_TOKEN"],
        vec!["ACME_TOKEN", "NEW_TOKEN"],
    ] {
        fixture.declare(&names);
        let before = fixture.lock();
        let output = fixture.run(&["init", "."], &[]);
        assert!(!output.status.success(), "{}", text(&output));
        assert!(
            text(&output).contains("credential variables changed"),
            "{}",
            text(&output)
        );
        assert_eq!(fixture.lock(), before);
    }
}
#[test]
fn unchanged_declaration_reuses_consent() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    success(&fixture.run(&["init", "."], &[]));
}
#[test]
fn locked_init_on_format5_lock_is_rejected_without_rewriting() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    let mut lock: toml::Value =
        toml::from_str(&String::from_utf8(fixture.lock()).unwrap()).unwrap();
    lock["version"] = toml::Value::Integer(5);
    for provider in lock["provider"].as_array_mut().unwrap() {
        provider.as_table_mut().unwrap().remove("credentials");
    }
    std::fs::write(
        fixture.file("carina-providers.lock"),
        toml::to_string(&lock).unwrap(),
    )
    .unwrap();
    let before = fixture.lock();
    let output = fixture.run(&["init", ".", "--locked"], &[]);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("uses format version 5, but this Carina reads only version 6"),
        "{}",
        text(&output)
    );
    assert!(
        text(&output).contains("with Carina v0.21.0 to rewrite it as format 6, then upgrade. If the project declares no provider to install, v0.21.0 leaves the file unchanged. In that case, if the file contains nothing but its `version` line, delete it;"),
        "{}",
        text(&output)
    );
    assert_eq!(fixture.lock(), before);
}

#[test]
fn credential_flags_and_environment_accept_sources_independently_of_egress() {
    let fixture = Fixture::new("defaults", false);
    success(&fixture.run(
        &["init", "."],
        &[("CARINA_ACCEPT_CREDENTIALS", "file://acme.wasm")],
    ));
    let lock = String::from_utf8(fixture.lock()).unwrap();
    assert!(lock.contains("[provider.credentials]"));
    assert!(!lock.contains("[provider.egress]"));
}
#[test]
fn removed_declaration_displays_previous_names() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    std::fs::write(fixture.file("acme.wasm"), b"\0asm\x0d\0\x01\0").unwrap();
    let output = fixture.run(&["init", "."], &[]);
    success(&output);
    assert!(
        text(&output).contains("Provider source file://acme.wasm: credential variables changed\n  api_token: ACME_TOKEN, ACME_TOKEN_FALLBACK -> \n"),
        "{}",
        text(&output)
    );
    assert!(!text(&output).contains("Allow?"), "{}", text(&output));
    assert!(
        !String::from_utf8(fixture.lock())
            .unwrap()
            .contains("[provider.credentials]")
    );
}
#[test]
fn shared_variable_displays_other_source_but_requires_each_consent() {
    let fixture = Fixture::new("defaults", false);
    fixture.declare(&["SHARED_TOKEN"]);
    std::fs::copy(fixture.file("acme.wasm"), fixture.file("other.wasm")).unwrap();
    std::fs::write(fixture.file("providers.crn"), "provider acme { source = \"file://acme.wasm\" }\nprovider other { source = \"file://other.wasm\" }\n").unwrap();
    let output = fixture.run(
        &["init", ".", "--accept-credentials", "file://acme.wasm"],
        &[],
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("(also read by file://other.wasm)"),
        "{}",
        text(&output)
    );
    assert!(
        text(&output).contains("provider source file://other.wasm requires explicit consent"),
        "{}",
        text(&output)
    );
    assert_eq!(
        text(&output)
            .lines()
            .filter(|line| line.trim_start().starts_with("api_token: SHARED_TOKEN"))
            .count(),
        2,
        "each source should display one annotated attribute line: {}",
        text(&output)
    );
    assert!(!fixture.file("carina-providers.lock").exists());
    success(&fixture.run(
        &[
            "init",
            ".",
            "--accept-credentials",
            "file://acme.wasm",
            "--accept-credentials",
            "file://other.wasm",
        ],
        &[],
    ));
}

#[test]
fn invalid_credential_names_rejected_at_init() {
    for names in [vec![""], vec!["A=B"], vec!["A\0B"], vec!["A", "A"], vec![]] {
        let fixture = Fixture::new("defaults", false);
        fixture.declare(&names);
        let output = fixture.run(&["init", "."], &[]);
        assert!(!output.status.success(), "{}", text(&output));
        assert!(
            text(&output).contains("invalid credential environment variable names"),
            "{}",
            text(&output)
        );
        assert!(!fixture.file("carina-providers.lock").exists());
    }
}
#[test]
fn duplicate_and_invalid_credential_sections_fail_closed() {
    for (payload, expected) in [
        (b"{".as_slice(), "malformed credential declaration JSON"),
        (
            br#"{"version":2,"attributes":{}}"#.as_slice(),
            "unknown credential declaration version 2",
        ),
    ] {
        let fixture = Fixture::new("defaults", false);
        let mut bytes = b"\0asm\x0d\0\x01\0".to_vec();
        append(&mut bytes, "carina:credentials", payload);
        std::fs::write(fixture.file("acme.wasm"), bytes).unwrap();
        let output = fixture.run(&["init", "."], &[]);
        assert!(!output.status.success(), "{}", text(&output));
        assert!(text(&output).contains(expected), "{}", text(&output));
    }
    let fixture = Fixture::new("defaults", false);
    let mut bytes = std::fs::read(fixture.file("acme.wasm")).unwrap();
    append(
        &mut bytes,
        "carina:credentials",
        br#"{"version":1,"attributes":{}}"#,
    );
    std::fs::write(fixture.file("acme.wasm"), bytes).unwrap();
    let output = fixture.run(&["init", "."], &[]);
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("duplicate carina:credentials sections"),
        "{}",
        text(&output)
    );
}

#[test]
fn init_rejects_format5_lock_without_rewriting() {
    let fixture = Fixture::new("defaults", false);
    fixture.init();
    let mut lock: toml::Value =
        toml::from_str(&String::from_utf8(fixture.lock()).unwrap()).unwrap();
    lock["version"] = toml::Value::Integer(5);
    for provider in lock["provider"].as_array_mut().unwrap() {
        provider.as_table_mut().unwrap().remove("credentials");
    }
    std::fs::write(
        fixture.file("carina-providers.lock"),
        toml::to_string(&lock).unwrap(),
    )
    .unwrap();
    let before = fixture.lock();
    let output = fixture.run(
        &["init", ".", "--accept-credentials", "file://acme.wasm"],
        &[],
    );
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        text(&output).contains("uses format version 5, but this Carina reads only version 6"),
        "{}",
        text(&output)
    );
    assert!(
        text(&output).contains("with Carina v0.21.0 to rewrite it as format 6, then upgrade. If the project declares no provider to install, v0.21.0 leaves the file unchanged. In that case, if the file contains nothing but its `version` line, delete it;"),
        "{}",
        text(&output)
    );
    assert_eq!(fixture.lock(), before);
}
