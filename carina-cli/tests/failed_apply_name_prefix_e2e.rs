//! Prefix metadata must describe the values actually applied (#4982).

use std::{fs, process::Command};

use serde_json::Value;
use tempfile::TempDir;

const STATE: &str = "carina.state.json";
const MOCK: &str = "mock-state.json";
const CREATE: &str = "CARINA_MOCK_CREATE_FAIL_FOR";
const UPDATE: &str = "CARINA_MOCK_UPDATE_FAIL_FOR";
const DELETE: &str = "CARINA_MOCK_DELETE_FAIL_FOR";
const APPLY: &[&str] = &["apply", ".", "--auto-approve"];

fn config(name: &str, next: bool, create_first: bool) -> String {
    let source = if next { "n" } else { "a" };
    let directives = if create_first {
        "directives { create_before_destroy = true }"
    } else {
        ""
    };
    format!(
        "let {source} = mock.test.resource {{ name = '{source}' }}\n\
         let d = mock.test.resource {{ {name} comment = {source}.identifier {directives} }}\n"
    )
}

struct Scenario(TempDir);

impl Scenario {
    fn new(main: &str) -> Self {
        let s = Self(tempfile::tempdir().unwrap());
        s.write("providers.crn", "provider mock {}\n");
        s.write(
            "backend.crn",
            format!("backend local {{ path = '{STATE}' }}\n"),
        );
        s.write("main.crn", main);
        s.run(&["init", "."], None, 0);
        s.apply(false, None);
        s
    }

    fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.0.path().join(file), contents).unwrap();
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.0.path().join(file)).unwrap()).unwrap()
    }

    fn row(&self) -> Value {
        let state = self.json(STATE);
        let row = state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == "d")
            .unwrap_or_else(|| panic!("missing d: {state}"));
        let id = row["current"]["identifier"].as_str().unwrap();
        assert_eq!(self.json(MOCK)["states"][id], row["current"]["attributes"]);
        row.clone()
    }

    fn run(&self, args: &[&str], failure: Option<(&str, &str)>, code: i32) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.0.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", self.0.path().join(MOCK))
            .env("CARINA_MOCK_GENERATED_STRINGS", r#"["x","y"]"#)
            .env_remove(CREATE)
            .env_remove(UPDATE)
            .env_remove(DELETE)
            .envs(failure)
            .args(args)
            .output()
            .expect("run carina");
        let status = output.status.code();
        let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
        assert_eq!(status, Some(code), "{args:?} {failure:?}\n{text}");
        text
    }

    fn apply(&self, saved: bool, failure: Option<(&str, &str)>) {
        let args = if saved {
            self.run(&["plan", ".", "--out", "f.plan"], None, 0);
            &["apply", "f.plan", "--auto-approve"][..]
        } else {
            APPLY
        };
        let text = self.run(args, failure, i32::from(failure.is_some()));
        if let Some((key, _)) = failure {
            assert!(text.contains(&format!("{key} requested")), "{text}");
        } else {
            self.no_changes();
        }
    }

    fn plan(&self) -> String {
        self.run(&["plan", "."], None, 0)
    }

    fn no_changes(&self) {
        let text = self.plan();
        assert!(text.contains("No changes"), "{text}");
    }

    fn replaces_d(&self, create_first: bool) {
        let text = self.plan();
        let symbol = if create_first { "+/-" } else { "-/+" };
        assert!(
            text.contains(&format!("{symbol} mock.test.resource d")),
            "{text}"
        );
    }

    fn kept(&self, before: &Value) {
        let row = self.row();
        assert_eq!(
            row["current"]["attributes"]["name"],
            before["current"]["attributes"]["name"]
        );
        assert_eq!(row["prefixes"], before["prefixes"]);
    }

    fn prefixed(&self, attribute: &str, prefix: &str) {
        let row = self.row();
        assert!(
            row["current"]["attributes"][attribute]
                .as_str()
                .unwrap()
                .starts_with(prefix),
            "{row}"
        );
        assert_eq!(row["prefixes"][attribute], prefix);
    }
}

#[test]
fn failed_replacements_keep_applied_prefixes_including_saved_plans() {
    for (create_first, key, target) in [
        (false, CREATE, "test.resource.n"),
        (true, CREATE, "test.resource.n"),
        (true, CREATE, "test.resource.d"),
        (false, DELETE, "test.resource.d"),
    ] {
        for saved in [false, true] {
            let old = config("name_prefix = 'p-'", false, create_first);
            let next = config("name_prefix = 'q-'", true, create_first);
            let s = Scenario::new(&old);
            s.prefixed("name", "p-");
            let before = s.row();
            s.write("main.crn", &next);
            s.apply(saved, Some((key, target)));
            s.kept(&before);
            s.replaces_d(create_first);
            if target == "test.resource.n" {
                s.write("main.crn", &old);
                s.no_changes();
                s.write("main.crn", &next);
            }
            s.run(&["state", "refresh", "."], None, 0);
            s.kept(&before);
            s.replaces_d(create_first);
            s.apply(saved, None);
            s.prefixed("name", "q-");
        }
    }
}

#[test]
fn successful_create_first_replacement_records_prefix_before_old_delete_succeeds() {
    for saved in [false, true] {
        let s = Scenario::new(&config("name_prefix = 'p-'", false, true));
        s.write("main.crn", config("name_prefix = 'q-'", true, true));
        s.apply(saved, Some((DELETE, "test.resource.d")));
        s.prefixed("name", "q-");
        let text = s.plan();
        assert!(!text.contains("-/+ mock.test.resource d"), "{text}");
        assert!(!text.contains("+/- mock.test.resource d"), "{text}");
        s.apply(saved, None);
        s.prefixed("name", "q-");
    }
}

#[test]
fn failed_replacements_preserve_prefix_presence_when_switching_literal_names() {
    for (old_name, next_name) in [
        ("name = 'lit'", "name_prefix = 'q-'"),
        ("name_prefix = 'p-'", "name = 'lit'"),
    ] {
        for create_first in [false, true] {
            for saved in [false, true] {
                let old = config(old_name, false, create_first);
                let next = config(next_name, true, create_first);
                let s = Scenario::new(&old);
                let before = s.row();
                s.write("main.crn", &next);
                s.apply(saved, Some((CREATE, "test.resource.n")));
                s.kept(&before);
                s.replaces_d(create_first);
                s.write("main.crn", &old);
                s.no_changes();
                s.write("main.crn", &next);
                s.apply(saved, None);
                if next_name.contains("name_prefix") {
                    s.prefixed("name", "q-");
                } else {
                    assert_eq!(s.row()["current"]["attributes"]["name"], "lit");
                    assert!(s.row()["prefixes"].as_object().unwrap().is_empty());
                }
            }
        }
    }
}

#[test]
fn refresh_does_not_record_an_unapplied_prefix_edit() {
    for create_first in [false, true] {
        let s = Scenario::new(&config("name_prefix = 'p-'", false, create_first));
        let before = s.row();
        s.write(
            "main.crn",
            config("name_prefix = 'q-'", false, create_first),
        );
        s.run(&["state", "refresh", "."], None, 0);
        s.kept(&before);
        s.replaces_d(create_first);
        s.apply(false, None);
        s.prefixed("name", "q-");
    }
}

#[test]
fn refresh_and_failed_apply_remove_stale_prefixes_after_literal_drift() {
    let prefixed = "let d = mock.test.resource { name = 'd' comment_prefix = 'p-' }\n";
    for failed_apply in [false, true] {
        let s = Scenario::new(prefixed);
        s.prefixed("comment", "p-");
        let before = s.row();
        let identifier = before["current"]["identifier"].as_str().unwrap();
        s.write(
            "main.crn",
            if failed_apply {
                "let n = mock.test.resource { name = 'n' }\n\
                 let d = mock.test.resource { name = 'd' comment = 'lit' parent = n.identifier }\n"
            } else {
                "let d = mock.test.resource { name = 'd' comment = 'lit' }\n"
            },
        );
        let mut mock = s.json(MOCK);
        mock["states"][identifier]["comment"] = "lit".into();
        s.write(MOCK, serde_json::to_vec_pretty(&mock).unwrap());

        if failed_apply {
            s.apply(false, Some((CREATE, "test.resource.n")));
        } else {
            s.run(&["state", "refresh", "."], None, 0);
        }
        let row = s.row();
        assert_eq!(row["current"]["attributes"]["comment"], "lit");
        assert!(row["prefixes"].get("comment").is_none(), "{row}");
        s.write("main.crn", prefixed);
        let text = s.plan();
        assert!(text.contains("~ mock.test.resource d"), "{text}");
        s.apply(false, None);
        s.prefixed("comment", "p-");
        s.no_changes();
    }
}

#[test]
fn failed_updates_keep_the_prefix_of_the_stored_attribute() {
    for saved in [false, true] {
        let config = |prefix| {
            format!("let d = mock.test.resource {{ name = 'd' comment_prefix = '{prefix}' }}\n")
        };
        let s = Scenario::new(&config("p-"));
        let before = s.row();
        s.write("main.crn", config("q-"));
        s.apply(saved, Some((UPDATE, "test.resource.d")));
        s.kept(&before);
        assert_eq!(
            s.row()["current"]["attributes"]["comment"],
            before["current"]["attributes"]["comment"]
        );
        s.prefixed("comment", "p-");
        let text = s.plan();
        assert!(text.contains("~ mock.test.resource d"), "{text}");
        s.apply(saved, None);
        s.prefixed("comment", "q-");
    }
}
