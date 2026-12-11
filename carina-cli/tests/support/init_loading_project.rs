use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

pub struct Project {
    _temp: tempfile::TempDir,
    pub path: PathBuf,
}

impl Project {
    pub fn new(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("project");
        fs::create_dir(&path).unwrap();
        for (name, source) in files {
            let file = path.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, source).unwrap();
        }
        Self { _temp: temp, path }
    }

    pub fn run(&self, arguments: &[&str]) -> Output {
        self.run_with_env(arguments, &[])
    }

    pub fn run_with_env(&self, arguments: &[&str], variables: &[(&str, &str)]) -> Output {
        let home = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.path)
            .args(arguments)
            .env("HOME", home.path())
            .env("CARINA_TEST_HOME", home.path())
            .env("CARINA_TRUST_RECORD_DIR", home.path().join(".carina/trust"))
            .env(
                "CARINA_PLUGIN_CACHE_DIR",
                home.path().join(".carina/plugin-cache"),
            )
            .env(
                "CARINA_MOCK_STATE_FILE",
                home.path().join("mock-state.json"),
            )
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("AWS_PROFILE")
            .env_remove("PROBE_PATH")
            .env_remove("PROBE_MISSING")
            .env_remove("PROBE_VER")
            .envs(variables.iter().copied())
            .output()
            .expect("run the real carina binary")
    }
}

pub fn output_text(output: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}
