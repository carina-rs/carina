#![allow(dead_code)]
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
#[path = "command_output.rs"]
mod command_output;
pub const TOKEN: &str = "tok-PLAINTEXT-123";
pub struct Fixture {
    root: tempfile::TempDir,
}
impl Fixture {
    pub fn new(case: &str, executable: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/provider_secrets")
            .join(case);
        fn copy_directory(source: &Path, destination: &Path) {
            fs::create_dir_all(destination).unwrap();
            for entry in fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                if entry.path().is_dir() {
                    copy_directory(&entry.path(), &destination.join(entry.file_name()));
                } else {
                    fs::copy(entry.path(), destination.join(entry.file_name())).unwrap();
                }
            }
        }
        copy_directory(&source, root.path());
        let fixture = Self { root };
        if executable {
            fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR")).join(
                    "../target/wasm32-wasip2/debug/carina-provider-mock-http-secret-defaults.wasm",
                ),
                fixture.file("acme.wasm"),
            )
            .expect("build secret-defaults WASM fixture first");
        } else {
            fixture.declare(&["ACME_TOKEN", "ACME_TOKEN_FALLBACK"]);
        }
        fixture
    }
    pub fn file(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }
    pub fn declare(&self, names: &[&str]) {
        let payload = serde_json::to_vec(
            &serde_json::json!({"version":1,"attributes":{"api_token":{"env":names}}}),
        )
        .unwrap();
        let mut bytes = b"\0asm\x0d\0\x01\0".to_vec();
        append(&mut bytes, "carina:credentials", &payload);
        fs::write(self.file("acme.wasm"), bytes).unwrap();
    }
    pub fn rewrite_declaration(&self, attributes: serde_json::Value) {
        const ORIGINAL: &[u8] = br#"{"version":1,"attributes":{"api_token":{"env":["ACME_TOKEN","ACME_TOKEN_FALLBACK"]},"opt_token":{"env":["OPT_TOKEN"]}}}"#;
        let mut bytes = fs::read(self.file("acme.wasm")).unwrap();
        let mut replacement =
            serde_json::to_vec(&serde_json::json!({"version":1,"attributes":attributes})).unwrap();
        assert!(replacement.len() <= ORIGINAL.len());
        replacement.resize(ORIGINAL.len(), b' ');
        let offsets: Vec<_> = bytes
            .windows(ORIGINAL.len())
            .enumerate()
            .filter_map(|(offset, value)| (value == ORIGINAL).then_some(offset))
            .collect();
        assert!(!offsets.is_empty(), "fixture contains its declaration");
        for offset in offsets {
            bytes[offset..offset + ORIGINAL.len()].copy_from_slice(&replacement);
        }
        fs::write(self.file("acme.wasm"), bytes).unwrap();
    }
    pub fn run(&self, args: &[&str], values: &[(&str, &str)]) -> Output {
        command_output::output(&mut self.command(args, values))
    }
    fn command(&self, args: &[&str], values: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(self.root.path())
            .args(args)
            .env("NO_COLOR", "1")
            .env(
                "HOME",
                std::env::var_os("CARINA_TEST_HOME").expect("isolated nextest HOME"),
            );
        for key in [
            "ACME_TOKEN",
            "ACME_TOKEN_FALLBACK",
            "OPT_TOKEN",
            "FOO_TOKEN",
            "CARINA_ACCEPT_CREDENTIALS",
            "CARINA_ACCEPT_EGRESS",
            "RUST_LOG",
            "GITHUB_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            command.env_remove(key);
        }
        for (key, value) in values {
            command.env(key, value);
        }
        command
    }
    #[cfg(unix)]
    pub fn prompt(&self, answer: &str) -> Output {
        use std::{ffi::CStr, io::Write, process::Stdio};
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let fd = pair.master.as_raw_fd().unwrap();
        // SAFETY: the master descriptor remains live for the terminal query.
        let terminal = unsafe { libc::ptsname(fd) };
        assert!(!terminal.is_null(), "the PTY has a slave terminal");
        // SAFETY: ptsname returned a non-null C string; copy it before another query.
        let path = unsafe { CStr::from_ptr(terminal) }
            .to_str()
            .unwrap()
            .to_owned();
        let input = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let mut command = self.command(&["init", "."], &[]);
        command.stdin(Stdio::from(input));
        let child = command_output::CapturedChild::spawn_with_stdin(&mut command);
        pair.master
            .take_writer()
            .unwrap()
            .write_all(answer.as_bytes())
            .unwrap();
        child.wait_with_deadline(std::time::Duration::from_secs(300))
    }
    pub fn init(&self) {
        success(&self.run(
            &["init", ".", "--accept-credentials", "file://acme.wasm"],
            &[],
        ));
    }
    pub fn lock(&self) -> Vec<u8> {
        fs::read(self.file("carina-providers.lock")).unwrap()
    }
    pub fn state(&self) -> Option<Vec<u8>> {
        fs::read(self.file("carina.state.json")).ok()
    }
}
pub fn append(bytes: &mut Vec<u8>, name: &str, data: &[u8]) {
    fn leb(bytes: &mut Vec<u8>, mut n: usize) {
        loop {
            let byte = (n & 127) as u8;
            n >>= 7;
            bytes.push(byte | if n == 0 { 0 } else { 128 });
            if n == 0 {
                break;
            }
        }
    }
    let mut section = Vec::new();
    leb(&mut section, name.len());
    section.extend_from_slice(name.as_bytes());
    section.extend_from_slice(data);
    bytes.push(0);
    leb(bytes, section.len());
    bytes.extend(section);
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
