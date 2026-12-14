#![allow(dead_code)]
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[path = "command_output.rs"]
pub(crate) mod command_output;
pub use command_output::output as bounded_output;

pub const TRACE_FILTER: &str = "warn,carina=trace,carina_cli=trace,carina_core=trace,carina_plugin_host=trace,carina_provider_protocol=trace,carina_provider_resolver=trace,cranelift=warn,wasmtime=warn,regalloc2=warn,winch=warn";

pub const TOKEN: &str = "tok-PLAINTEXT-123";
pub struct Fixture {
    root: tempfile::TempDir,
}
impl Fixture {
    pub fn new(case: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/provider_secrets")
            .join(case);
        fn copy(source: &Path, target: &Path) {
            std::fs::create_dir_all(target).unwrap();
            for entry in std::fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                if entry.path().is_dir() {
                    copy(&entry.path(), &target.join(entry.file_name()));
                } else {
                    std::fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
                }
            }
        }
        copy(&source, root.path());
        let wasm = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/wasm32-wasip2/debug/carina-provider-mock-http-secret-explicit.wasm");
        assert!(
            wasm.is_file(),
            "build the required secret-explicit WASM fixture: {}",
            wasm.display()
        );
        std::fs::copy(wasm, root.path().join("acme.wasm")).unwrap();
        let fixture = Self { root };
        // Install from a valid declaration, then restore the authored case so
        // init's existing secret-position rejection does not replace validate.
        let authored = std::fs::read(fixture.file("providers.crn")).unwrap();
        fixture.providers(include_str!(
            "../fixtures/provider_secrets/direct_env/providers.crn"
        ));
        let output = fixture.run(&["init", "."], None);
        std::fs::write(fixture.file("providers.crn"), authored).unwrap();
        assert!(output.status.success(), "{}", text(&output));
        fixture
    }
    pub fn path(&self) -> &Path {
        self.root.path()
    }
    pub fn file(&self, name: &str) -> PathBuf {
        self.path().join(name)
    }
    pub fn providers(&self, text: &str) {
        std::fs::write(self.file("providers.crn"), text).unwrap();
    }
    pub fn replace_sources(&self, case: &str) {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/provider_secrets")
            .join(case);
        for name in ["main.crn", "providers.crn", "backend.crn"] {
            std::fs::copy(source.join(name), self.file(name)).unwrap();
        }
    }
    pub fn run(&self, args: &[&str], token: Option<&str>) -> Output {
        self.run_with(args, token, None)
    }
    pub fn run_with(&self, args: &[&str], token: Option<&str>, other: Option<&str>) -> Output {
        self.run_with_trace(args, token, other, false)
    }
    pub fn run_traced(&self, args: &[&str], token: Option<&str>) -> Output {
        self.run_with_trace(args, token, None, true)
    }
    fn run_with_trace(
        &self,
        args: &[&str],
        token: Option<&str>,
        other: Option<&str>,
        trace: bool,
    ) -> Output {
        let home = std::env::var_os("CARINA_TEST_HOME")
            .expect("provider secret tests require the isolated nextest HOME");
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(self.path())
            .args(args)
            .env("HOME", &home)
            .env("CARINA_TEST_HOME", &home)
            .env("NO_COLOR", "1")
            .env_remove("CARINA_WASI_HTTP_TRACE")
            .env_remove("RUST_LOG")
            .env_remove("FOO_TOKEN")
            .env_remove("OTHER_TOKEN")
            .env_remove("ABSENT_PROVIDER_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("AWS_ACCESS_KEY_ID")
            .env_remove("AWS_SECRET_ACCESS_KEY");
        if let Some(token) = token {
            command.env("FOO_TOKEN", token);
        }
        if let Some(token) = other {
            command.env("OTHER_TOKEN", token);
        }
        if trace {
            command
                .env("CARINA_WASI_HTTP_TRACE", "1")
                .env("RUST_LOG", TRACE_FILTER);
        }
        bounded_output(&mut command)
    }
    pub fn state(&self) -> Option<Vec<u8>> {
        std::fs::read(self.file("carina.state.json")).ok()
    }
}
pub fn text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
pub fn success(output: &Output) {
    assert!(output.status.success(), "{}", text(output));
}
pub fn redacted(output: &Output) {
    let text = text(output);
    assert!(!text.contains(TOKEN), "{text}");
    assert!(text.contains("(secret)"), "{text}");
}
