#[path = "support/init_loading_project.rs"]
mod fixture;

use fixture::{Project, output_text};

#[test]
fn removed_provider_trust_flag_is_an_unexpected_argument() {
    let project = Project::new(&[]);
    let output = project.run(&["--trust-local-provider", "/x.wasm=aws", "plan", "."]);
    assert_eq!(output.status.code(), Some(2), "{}", output_text(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("unexpected argument '--trust-local-provider'"),
        "{}",
        output_text(&output)
    );
}

#[test]
fn obsolete_provider_trust_environment_is_silently_ignored_when_loading() {
    let project = Project::new(&[
        (
            "providers.crn",
            "provider mock { source = \"file://mock.wasm\" }\n",
        ),
        ("main.crn", "let project_marker = true\n"),
    ]);
    let wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-wasip2/debug/carina-provider-mock.wasm");
    std::fs::copy(wasm, project.path.join("mock.wasm")).expect("build the mock WASM fixture");
    let initialized = project.run(&["init", "."]);
    assert!(
        initialized.status.success(),
        "{}",
        output_text(&initialized)
    );

    let output = project.run_with_env(
        &["plan", "."],
        &[
            ("CARINA_TRUST_LOCAL_PROVIDER", "garbage"),
            ("RUST_LOG", "warn"),
        ],
    );
    assert!(output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(!text.contains("CARINA_TRUST_LOCAL_PROVIDER"), "{text}");
    assert!(
        !text.to_lowercase().contains("trusting local provider"),
        "{text}"
    );
}
