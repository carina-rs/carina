#![allow(dead_code)]

use std::{
    fs,
    process::{Command, ExitStatus},
};

use carina_cli::commands::plan::PlanFile;
use carina_core::effect::{EffectGeneration, UnresolvedSavedEffect as Effect};
use serde_json::{Value, json};
use tempfile::TempDir;

pub const APPLY: &[&str] = &["apply", ".", "--auto-approve"];
pub const APPLY_PLAN: &[&str] = &["apply", "p.plan", "--auto-approve"];
pub const SHARED: &str = "let n = mock.test.resource { name = 'a' }\n\
    let d = mock.test.resource { name = 'd' comment = n.identifier }\n";
pub const UPDATE_FAILURE: &[(&str, &str)] = &[("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.d")];
pub const PENDING: &[(&str, &str)] = &[
    ("CARINA_MOCK_CREATE_MODE", "pending"),
    ("CARINA_MOCK_RESUME_MODE", "unchanged"),
];
const STATE: &str = "carina.state.json";
const MOCK: &str = "mock-provider-state.json";
const OPS: &str = "operations.log";

pub struct Project(TempDir);

impl Project {
    pub fn applied(main: &str) -> Self {
        let project = Self(tempfile::tempdir().expect("create temporary project"));
        project.write("providers.crn", "provider mock {}\n");
        project.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        project.write("main.crn", main);
        project.ok(&["init", "."]);
        project.ok(APPLY);
        project.clear_operations();
        project
    }

    pub fn replacement(failure: &[(&str, &str)]) -> (Self, Value) {
        let project = Self::applied(
            "let a = mock.test.resource { name = 'a' }\n\
             let d = mock.test.resource { name = 'd' comment = a.identifier }\n",
        );
        let original = row(&project.state(), "a").clone();
        project.write(
            "main.crn",
            "let a = mock.test.resource { name = 'a2' }\n\
             let d = mock.test.resource { name = 'd' comment = a.identifier }\n",
        );
        let text = project.run(APPLY, failure, false);
        let update_failed = failure == UPDATE_FAILURE;
        assert!(
            text.contains(if update_failed {
                "CARINA_MOCK_UPDATE_FAIL_FOR requested update failure"
            } else {
                "unfinished create recorded in state;"
            }),
            "replacement must fail for the injected reason:\n{text}"
        );
        let state = project.state();
        let a = row(&state, "a");
        assert_eq!(
            a["current"]["kind"],
            if update_failed {
                "applied"
            } else {
                "create_in_flight"
            }
        );
        assert_eq!(a["deposed"].as_array().unwrap().len(), 1);
        assert_eq!(a["deposed"][0]["identifier"], identifier(&original));
        assert_eq!(
            row(&state, "d")["current"]["attributes"]["comment"],
            original["current"]["attributes"]["identifier"]
        );
        project.assert_object(identifier(&original), true);
        if update_failed {
            assert_ne!(identifier(a), identifier(&original));
            project.assert_object(identifier(a), true);
        }
        project.assert_no_deletes();
        (project, original)
    }

    pub fn shared() -> (Self, String) {
        let (project, original) = Self::replacement(PENDING);
        let id = identifier(&original).to_owned();
        let mut state = project.state();
        // v0.27.0 and older write this shape: a deposed-only row and a
        // separate row currently owning the same object. Construct it without
        // importing, so this regression is independent of old-generation import policy.
        let deposed = row(&state, "a")["deposed"].clone();
        *row_mut(&mut state, "a") = json!({
            "resource_type": "test.resource",
            "identity": "a",
            "provider": "mock",
            "current": { "kind": "none" },
            "protected": false,
            "directives": {
                "force_delete": false,
                "create_before_destroy": false,
                "prevent_destroy": { "kind": "unspecified" }
            },
            "prefixes": {},
            "binding": null,
            "dependency_bindings": [],
            "deposed": deposed
        });
        state["resources"]
            .as_array_mut()
            .unwrap()
            .push(rebound(&original, "n"));
        project.write_state(&state);
        project.write("main.crn", SHARED);
        assert_eq!(rows(&state).len(), 3);
        assert_eq!(row(&state, "a")["deposed"][0]["identifier"], id);
        assert_eq!(identifier(row(&state, "n")), id);
        (project, id)
    }

    pub fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
        let path = self.0.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).expect("create fixture directory");
        fs::write(path, contents).expect("write fixture file");
    }

    pub fn shared_with_address_metadata() -> (Self, String) {
        let (project, id) = Self::shared();
        let mut state = project.state();
        let old = row_mut(&mut state, "a");
        old["binding"] = json!("a");
        old["explicit"] = json!({
            "kind": "struct", "children": { "name": { "kind": "leaf" } }
        });
        assert_eq!(old["current"], json!({ "kind": "none" }));
        project.write_state(&state);
        (project, id)
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.0.path().join(file)).expect("read fixture JSON"))
            .expect("decode fixture JSON")
    }

    pub fn state(&self) -> Value {
        self.json(STATE)
    }

    pub fn write_state(&self, state: &Value) {
        self.write(STATE, serde_json::to_vec_pretty(state).unwrap());
    }

    fn output(&self, args: &[&str], env: &[(&str, &str)]) -> (ExitStatus, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.0.path())
            .env("PWD", self.0.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", self.0.path().join(MOCK))
            .env("CARINA_MOCK_OP_LOG", self.0.path().join(OPS))
            .env("CARINA_MOCK_CREATE_MODE", "success")
            .env("CARINA_MOCK_RESUME_MODE", "unchanged")
            .env_remove("CARINA_MOCK_UPDATE_FAIL_FOR")
            .env_remove("CARINA_MOCK_DELETE_FAIL_FOR")
            .env_remove("CARINA_MOCK_CREATE_FAIL_FOR")
            .envs(env.iter().copied())
            .args(args)
            .output()
            .expect("run carina");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status, text)
    }

    pub fn run(&self, args: &[&str], env: &[(&str, &str)], success: bool) -> String {
        let (status, text) = self.output(args, env);
        assert_eq!(
            status.success(),
            success,
            "{args:?}: {:?}\n{text}",
            status.code()
        );
        assert!(status.code().is_some(), "carina must exit normally: {text}");
        text
    }

    pub fn ok(&self, args: &[&str]) -> String {
        self.run(args, &[], true)
    }

    pub fn assert_import_rejected(&self, id: &str, message: &str) -> Vec<String> {
        let state = fs::read(self.0.path().join(STATE)).unwrap();
        let mock = fs::read(self.0.path().join(MOCK)).unwrap();
        [vec!["plan", "."], APPLY.to_vec()]
            .into_iter()
            .map(|args| {
                self.clear_operations();
                let (status, text) = self.output(&args, &[]);
                assert_eq!(status.code(), Some(1), "{args:?}: {text}");
                assert!(text.contains(message), "missing {message:?}:\n{text}");
                assert!(
                    self.writes().is_empty(),
                    "provider writes: {:?}\n{text}",
                    self.writes()
                );
                assert_eq!(
                    fs::read(self.0.path().join(STATE)).unwrap(),
                    state,
                    "state changed: {text}"
                );
                assert_eq!(
                    fs::read(self.0.path().join(MOCK)).unwrap(),
                    mock,
                    "provider objects changed: {text}"
                );
                self.assert_object(id, true);
                text
            })
            .collect()
    }

    pub fn save_plan(&self) -> (String, PlanFile) {
        let before = self.state();
        let text = self.ok(&["plan", ".", "--out", "p.plan"]);
        let plan = serde_json::from_slice(
            &fs::read(self.0.path().join("p.plan")).expect("read saved plan"),
        )
        .expect("decode saved plan");
        assert_eq!(self.state(), before, "plan must not change state");
        (text, plan)
    }

    // Keep d's planned value equal to its observed value. Its failed update
    // must not make an unrelated drift check reject the stale plan first.
    pub fn stabilize_dependent(&self) {
        let state = self.state();
        let comment = &row(&state, "d")["current"]["attributes"]["comment"];
        assert!(comment.is_string());
        self.write(
            "main.crn",
            format!(
                "let a = mock.test.resource {{ name = 'a2' }}\n\
             let d = mock.test.resource {{ name = 'd' comment = {comment} }}\n"
            ),
        );
    }

    pub fn clear_operations(&self) {
        self.write(OPS, "");
    }

    pub fn writes(&self) -> Vec<String> {
        self.operations()
            .into_iter()
            .filter(|line| {
                ["create ", "update ", "delete "]
                    .iter()
                    .any(|&op| line.starts_with(op))
            })
            .collect()
    }

    pub fn operations(&self) -> Vec<String> {
        fs::read_to_string(self.0.path().join(OPS))
            .expect("read mock operation log")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn assert_no_deletes(&self) {
        let writes = self.writes();
        assert!(
            !writes.iter().any(|line| line.starts_with("delete ")),
            "{writes:?}"
        );
    }

    pub fn assert_object(&self, id: &str, exists: bool) {
        let mock = self.json(MOCK);
        assert_eq!(
            mock["states"].as_object().unwrap().contains_key(id),
            exists,
            "object {id}: {mock:#}"
        );
    }

    pub fn assert_kept(&self, id: &str) {
        self.assert_no_deletes();
        self.assert_object(id, true);
        let state = self.state();
        assert_eq!(rows(&state).len(), 2, "{state:#}");
        assert!(find_row(&state, "a").is_none(), "{state:#}");
        let n = row(&state, "n");
        assert_eq!(n["binding"], "n");
        assert_eq!(n["current"]["kind"], "applied");
        assert_eq!(identifier(n), id);
        assert!(n["deposed"].as_array().is_none_or(Vec::is_empty));
        assert_eq!(
            row(&state, "d")["current"]["attributes"]["comment"],
            n["current"]["attributes"]["identifier"]
        );
    }

    pub fn assert_converged(&self) {
        let text = self.ok(&["plan", "."]);
        assert!(
            text.contains("No changes. Infrastructure is up-to-date."),
            "{text}"
        );
    }

    pub fn assert_stale_plan_rejected(&self, id: &str) -> String {
        let state = self.state();
        let mock = self.json(MOCK);
        self.clear_operations();
        let (status, text) = self.output(APPLY_PLAN, &[]);
        assert_eq!(status.code(), Some(1), "{text}");
        assert!(
            text.to_lowercase().contains("new plan"),
            "stale plan must ask for a new plan:\n{text}"
        );
        assert!(
            self.writes().is_empty(),
            "must reject before any provider write: {:?}\n{text}",
            self.writes()
        );
        assert_eq!(
            self.json(MOCK),
            mock,
            "rejected plan must preserve provider objects"
        );
        assert_eq!(self.state(), state, "rejected plan must preserve state");
        self.assert_object(id, true);
        text
    }
}

pub fn rows(state: &Value) -> &[Value] {
    state["resources"].as_array().expect("state resources")
}

pub fn find_row<'a>(state: &'a Value, identity: &str) -> Option<&'a Value> {
    rows(state).iter().find(|row| row["identity"] == identity)
}

pub fn row<'a>(state: &'a Value, identity: &str) -> &'a Value {
    find_row(state, identity).unwrap_or_else(|| panic!("missing row {identity}: {state:#}"))
}

pub fn row_mut<'a>(state: &'a mut Value, identity: &str) -> &'a mut Value {
    state["resources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["identity"] == identity)
        .expect("find fixture row")
}

pub fn identifier(row: &Value) -> &str {
    row["current"]["identifier"]
        .as_str()
        .expect("applied identifier")
}

pub fn rebound(applied: &Value, identity: &str) -> Value {
    let mut owner = applied.clone();
    owner["identity"] = json!(identity);
    owner["binding"] = json!(identity);
    owner["deposed"] = json!([]);
    owner
}

pub fn assert_forget_plan(text: &str, state: &Value, id: &str, removals: usize) {
    assert!(text.contains("0 to destroy"), "{text}");
    assert!(
        text.contains(&format!("{removals} to remove from state")),
        "{text}"
    );
    let key = row(state, "a")["deposed"][0]["key"].as_str().unwrap();
    let standalone = format!(
        "mock.test.resource a (deposed generation {key}) (remove from state; the same object is recorded as the current object of another resource)"
    );
    assert!(
        text.contains("mock.test.resource a (remove from state)") || text.contains(&standalone),
        "{text}"
    );
    assert!(
        (text.contains("deposed") || text.contains("old generation"))
            && (text.contains(key) || text.contains(id)),
        "must identify the old generation being forgotten:\n{text}"
    );
    assert!(
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("- ") && line.contains(id)),
        "must not delete {id}:\n{text}"
    );
}

pub fn assert_delete(plan: &PlanFile, id: &str, generation: EffectGeneration) {
    let deletes: Vec<_> = plan
        .plan
        .effects()
        .iter()
        .filter_map(|effect| match effect {
            Effect::Delete {
                id: address,
                identifier,
                generation,
                ..
            } if identifier.as_str() == id => {
                assert_eq!(address.provider, "mock");
                assert_eq!(address.resource_type, "test.resource");
                assert_eq!(address.identity_str(), "a");
                assert!(address.provider_instance.is_none());
                Some(generation)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        deletes,
        vec![&generation],
        "plan must delete exactly the expected generation of {id}"
    );
}

pub fn deposed_generation(state: &Value) -> EffectGeneration {
    EffectGeneration::Deposed(
        serde_json::from_value(row(state, "a")["deposed"][0]["key"].clone()).unwrap(),
    )
}

pub fn assert_no_saved_deletes(plan: &PlanFile) {
    assert!(
        plan.plan
            .effects()
            .iter()
            .all(|effect| !matches!(effect, Effect::Delete { .. })),
        "shared object must have no saved Delete effect"
    );
}
