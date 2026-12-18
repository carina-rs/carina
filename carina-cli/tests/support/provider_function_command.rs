#![allow(dead_code)]

use std::path::Path;
use std::process::{Command, Output};

use crate::fixtures::{Availability, Fixture};

#[path = "command_output.rs"]
mod command_output;
pub use command_output::output as bounded_output;

pub fn command(fixture: &Fixture) -> Command {
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    for (name, _) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        if name_text.starts_with("AWS_")
            || name_text.starts_with("CARINA_MOCK_")
            || name_text.ends_with("_TOKEN")
        {
            command.env_remove(name);
        }
    }
    command
        .current_dir(fixture.path())
        .env("HOME", &home)
        .env("CARINA_TEST_HOME", &home)
        .env("CARINA_TRUST_RECORD_DIR", home.join(".carina/trust"))
        .env("CARINA_PLUGIN_CACHE_DIR", home.join(".carina/plugin-cache"))
        .env(
            "CARINA_MOCK_STATE_FILE",
            fixture.path().join("mock-state.json"),
        )
        .env(
            "CARINA_MOCK_OP_LOG",
            fixture.path().join("mock-operations.log"),
        )
        .env("CARINA_4759_CIPHERTEXT", "AQID")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_CONFIG_FILE", home.join("missing-config"))
        .env(
            "AWS_SHARED_CREDENTIALS_FILE",
            home.join("missing-credentials"),
        )
        .env("AWS_ENDPOINT_URL", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("RUST_LOG")
        .env_remove("CARINA_WASI_HTTP_TRACE");
    command
}

pub fn run(fixture: &Fixture, args: &[&str]) -> Output {
    bounded_output(command(fixture).args(args))
}

pub fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn success(output: &Output) {
    assert!(output.status.success(), "{}", output_text(output));
}

pub fn initialize(fixture: &Fixture, extra: &[&str]) {
    // Install from a valid desired program, then judge the authored case only
    // through validate/plan. Init's treatment of invalid desired code is separate.
    let main = fixture.path().join("main.crn");
    let authored = std::fs::read(&main).unwrap();
    std::fs::write(&main, "let initialization_fixture = true\n").unwrap();
    let mut args = vec!["init", "."];
    args.extend_from_slice(extra);
    let output = run(fixture, &args);
    std::fs::write(main, authored).unwrap();
    success(&output);
}

pub fn install_empty_function_provider(fixture: &Fixture) {
    if fixture.no_function_provider && matches!(fixture.availability, Availability::Installed) {
        let wasm = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/wasm32-wasip2/debug/carina-provider-mock-http.wasm");
        std::fs::copy(&wasm, fixture.path().join("no-functions.wasm"))
            .expect("build the offline mock HTTP WASM fixture");
        initialize(fixture, &["--accept-egress", "file://no-functions.wasm"]);
    }
}
