//! Configuration-plus-state admission of version-21 temporary-name records.
use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

const REAL: &str = "a-9774f418";
const E2: &str = "Error: mock.test.resource.r: the state records that \"name\" was given the temporary name\n  'a-9774f418' by an earlier create-before-destroy replacement (the configuration says \"a\").\n  Carina no longer renames resources automatically. Write the real name to keep this resource:\n      name = \"a-9774f418\"\n  or write name_prefix = \"a-\" or another name to replace it in the next apply.";

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn new(case: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/issue_4677_name_admission")
            .join(case);
        for entry in fs::read_dir(fixture).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), project.join(entry.file_name())).unwrap();
        }
        let scenario = Self {
            _temp: temp,
            project,
        };
        success(&scenario.run(&["init", "."]));
        scenario
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-provider-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn state(&self) -> Value {
        read_json(&self.project.join("carina.state.json"))
    }
    fn write_state(&self, value: &Value) {
        write_json(&self.project.join("carina.state.json"), value);
    }
    fn operations(&self) -> String {
        fs::read_to_string(self.project.join("operations.log")).unwrap_or_default()
    }
    fn clear_operations(&self) {
        fs::write(self.project.join("operations.log"), "").unwrap();
    }
    fn row(&self, identity: &str) -> Value {
        self.state()["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == identity)
            .unwrap()
            .clone()
    }
    fn attrs(&self, identity: &str) -> Value {
        self.row(identity)["current"]["attributes"].clone()
    }
    fn assert_clean(&self) {
        let output = self.run(&["plan", "."]);
        success(&output);
        assert!(
            render(&output).contains("No changes. Infrastructure is up-to-date."),
            "{}",
            render(&output)
        );
    }
    fn assert_records_removed(&self) {
        let state = self.state();
        assert_eq!(state["version"], 21);
        for row in state["resources"].as_array().unwrap() {
            assert!(
                row.get("name_overrides").is_none(),
                "empty records must be omitted, including reconstructed rows: {row:#}"
            );
        }
    }
    fn apply(&self, saved: bool) -> Output {
        self.run(&[
            "apply",
            "--auto-approve",
            if saved { "admitted.plan.json" } else { "." },
        ])
    }
    fn save(&self) -> Value {
        success(&self.run(&["plan", "--out", "admitted.plan.json", "."]));
        read_json(&self.project.join("admitted.plan.json"))
    }
    // Save authored input before introducing a compatibility record. Current
    // locked records, rather than the plan's embedded state, must decide E2.
    fn save_without_records(&self) {
        let original = self.state();
        let mut state = original.clone();
        for row in state["resources"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("name_overrides");
        }
        self.write_state(&state);
        self.save();
        self.write_state(&original);
    }
    fn rejection(&self, exact: bool, known: bool) {
        self.save_without_records();
        let state = fs::read(self.project.join("carina.state.json")).unwrap();
        let provider = fs::read(self.project.join("mock-provider-state.json")).unwrap();
        let mut failures = Vec::new();
        for args in [
            vec!["plan", "."],
            vec!["plan", "--json", "."],
            vec!["plan", "--out", "rejected.plan.json", "."],
            vec!["apply", "--auto-approve", "."],
            vec!["apply", "--auto-approve", "admitted.plan.json"],
        ] {
            self.clear_operations();
            let output = self.run(&args);
            let text = render(&output);
            let family = text
                .contains("the state records that \"name\" was given the temporary name")
                && text.contains("Carina no longer renames resources automatically.")
                && text.contains("name = \"a-9774f418\"")
                && text.contains("name_prefix = \"a-\"");
            if output.status.success()
                || !family
                || (exact && !text.contains(E2))
                || (!known && text.contains("(the configuration says"))
                || text.contains("--accept-legacy-name-overrides")
            {
                failures.push(format!(
                    "{args:?}: expected E2{}:\n{text}",
                    if exact { " verbatim" } else { "" }
                ));
            }
            if self.project.join("rejected.plan.json").exists()
                || fs::read(self.project.join("carina.state.json")).unwrap() != state
                || fs::read(self.project.join("mock-provider-state.json")).unwrap() != provider
                || self.operations().lines().any(is_mutation)
            {
                failures.push(format!(
                    "{args:?}: E2 rewrote state, saved a plan, or mutated the provider:\n{}",
                    self.operations()
                ));
            }
            // Keep RED paths independent even when a pre-fix apply mutated state.
            fs::write(self.project.join("carina.state.json"), &state).unwrap();
            fs::write(self.project.join("mock-provider-state.json"), &provider).unwrap();
        }
        assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}
fn render(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        output.status,
        render(output)
    );
}
fn is_mutation(line: &str) -> bool {
    line.starts_with("create ") || line.starts_with("update ") || line.starts_with("delete ")
}
fn effects(plan: &Value) -> &[Value] {
    plan["plan"]["effects"].as_array().unwrap()
}

#[test]
fn issue_4677_s_a_unchanged_original_e2() {
    Scenario::new("s_a_unchanged_original_e2").rejection(true, true);
}

#[test]
fn issue_4677_s_b_adopt_recorded_real_name() {
    for saved in [false, true] {
        let s = Scenario::new("s_b_adopt_recorded_real_name");
        let plan = s.save();
        assert_eq!(
            effects(&plan).len(),
            1,
            "only the stale consumer changes: {plan:#}"
        );
        assert_eq!(
            effects(&plan)[0]["Update"]["to"]["id"]["identity"],
            "d",
            "{plan:#}"
        );
        s.clear_operations();
        success(&s.apply(saved));
        let mutations: Vec<_> = s
            .operations()
            .lines()
            .filter(|line| is_mutation(line))
            .map(str::to_owned)
            .collect();
        assert_eq!(mutations, ["update test.resource.d"]);
        assert_eq!(s.row("r")["current"]["identifier"], "legacy-r-id");
        assert_eq!(s.attrs("r")["name"], REAL);
        assert_eq!(s.attrs("d")["comment"], REAL);
        s.assert_records_removed();
        s.assert_clean();
    }
}

#[test]
fn issue_4677_s_c_switch_to_prefix() {
    let mut pending_failures = Vec::new();
    for saved in [false, true] {
        let s = Scenario::new("s_c_switch_to_prefix");
        let text = s.run(&["plan", "."]);
        success(&text);
        let pending_name = render(&text).lines().any(|line| {
            line.trim_start().starts_with("name:")
                && line.contains(REAL)
                && line.contains("known after apply")
        });
        if !pending_name {
            pending_failures.push(format!(
                "saved={saved}: prefix destination must be pending: {}",
                render(&text)
            ));
        }
        let plan = s.save();
        let planned_name = &plan["sorted_resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|resource| resource["id"]["identity"] == "r")
            .unwrap()["attributes"]["name"];
        if planned_name.get("Unknown").is_none() {
            pending_failures.push(format!("saved={saved}: saved prefix destination must contain the pending marker: {planned_name}"));
        }
        s.clear_operations();
        success(&s.apply(saved));
        let name = s.attrs("r")["name"].as_str().unwrap().to_owned();
        assert!(name.starts_with("a-") && name != REAL, "{name}");
        assert_eq!(s.attrs("d")["comment"], name);
        let ops = s.operations();
        assert!(
            ops.find("create test.resource.r").unwrap()
                < ops.find("delete test.resource.r").unwrap(),
            "{ops}"
        );
        s.assert_records_removed();
        s.assert_clean();
    }
    assert!(
        pending_failures.is_empty(),
        "{}",
        pending_failures.join("\n")
    );
}

#[test]
fn issue_4677_s_d_change_literal() {
    for saved in [false, true] {
        let s = Scenario::new("s_d_change_literal");
        let plan = s.save();
        assert!(
            effects(&plan)
                .iter()
                .any(|effect| effect.get("Create").is_some()),
            "{plan:#}"
        );
        s.clear_operations();
        success(&s.apply(saved));
        assert_eq!(s.attrs("r")["name"], "b");
        assert_eq!(s.attrs("d")["comment"], "b");
        let ops = s.operations();
        assert!(
            ops.find("create test.resource.r").unwrap()
                < ops.find("update test.resource.d").unwrap(),
            "{ops}"
        );
        assert!(
            ops.find("update test.resource.d").unwrap()
                < ops.find("delete test.resource.r").unwrap(),
            "{ops}"
        );
        s.assert_records_removed();
        s.assert_clean();
    }
}

#[test]
fn issue_4677_s_e_legacy_original_e2() {
    Scenario::new("s_e_legacy_original_e2").rejection(false, true);
}

#[test]
fn issue_4677_s_f_legacy_real_name_e2() {
    for bare_string in [false, true] {
        let s = Scenario::new("s_f_legacy_real_name_e2");
        if bare_string {
            let mut state = s.state();
            state["resources"][0]["name_overrides"]["name"] = json!(REAL);
            s.write_state(&state);
        }
        s.rejection(false, true);
    }
}

#[test]
fn issue_4677_s_g_apply_time_reference_e2() {
    Scenario::new("s_g_apply_time_reference_e2").rejection(false, false);
}

#[test]
fn issue_4677_s_h_orphan_delete() {
    for saved in [false, true] {
        let s = Scenario::new("s_h_orphan_delete");
        let plan = s.save();
        assert_eq!(effects(&plan).len(), 1, "{plan:#}");
        assert!(effects(&plan)[0].get("Delete").is_some(), "{plan:#}");
        s.clear_operations();
        success(&s.apply(saved));
        assert!(
            s.operations()
                .lines()
                .any(|line| line == "delete test.resource.r")
        );
        assert!(s.state()["resources"].as_array().unwrap().is_empty());
        assert!(
            read_json(&s.project.join("mock-provider-state.json"))["states"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        s.assert_clean();
    }
}

#[test]
fn issue_4677_s_i_refresh_preserves_record() {
    let s = Scenario::new("s_i_refresh_preserves_record");
    let records = s.row("r")["name_overrides"].clone();
    s.clear_operations();
    success(&s.run(&["state", "refresh"]));
    assert_eq!(s.row("r")["name_overrides"], records);
    assert!(!s.operations().lines().any(is_mutation));
    success(&s.apply(false));
    s.assert_records_removed();
    s.assert_clean();
}

fn empty_adoption(case: &str, saved: bool) {
    let s = Scenario::new(case);
    let plan = s.save();
    assert!(effects(&plan).is_empty(), "{plan:#}");
    let before = s.row("r")["current"].clone();
    s.clear_operations();
    success(&s.apply(saved));
    assert_eq!(s.row("r")["current"], before);
    assert!(!s.operations().lines().any(is_mutation));
    s.assert_records_removed();
    assert!(
        s.state()["serial"].as_u64().unwrap() > 1,
        "cleanup needs a committed save"
    );
    s.assert_clean();
}

#[test]
fn issue_4677_adoption_empty_live_apply() {
    empty_adoption("adoption_empty_live_apply", false);
}
#[test]
fn issue_4677_adoption_empty_saved_apply() {
    empty_adoption("adoption_empty_saved_apply", true);
}

#[test]
fn issue_4677_saved_apply_checks_current_locked_records() {
    let s = Scenario::new("saved_apply_checks_current_locked_records");
    s.save_without_records();
    let before = fs::read(s.project.join("carina.state.json")).unwrap();
    let provider = fs::read(s.project.join("mock-provider-state.json")).unwrap();
    s.clear_operations();
    let output = s.apply(true);
    assert!(
        !output.status.success() && render(&output).contains(E2),
        "{}",
        render(&output)
    );
    assert_eq!(
        fs::read(s.project.join("carina.state.json")).unwrap(),
        before
    );
    assert_eq!(
        fs::read(s.project.join("mock-provider-state.json")).unwrap(),
        provider
    );
    assert!(!s.operations().lines().any(is_mutation));
}

#[test]
fn issue_4677_anonymous_legacy_address_adoption() {
    for saved in [false, true] {
        let s = Scenario::new("anonymous_legacy_address_adoption");
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for (key, value) in BTreeMap::from([
            ("name", "String(\"role\")"),
            ("replacement_key", "String(\"v2\")"),
        ]) {
            key.hash(&mut hasher);
            value.hash(&mut hasher);
        }
        let legacy = format!(
            "mock_test_unique_identity_{:08x}",
            hasher.finish() & 0xffff_ffff
        );
        let mut state = s.state();
        state["resources"][0]["identity"] = json!(legacy);
        s.write_state(&state);
        let before = state["resources"][0]["current"].clone();
        let provider = fs::read(s.project.join("mock-provider-state.json")).unwrap();
        let plan = s.save();
        assert_eq!(effects(&plan).len(), 1, "{plan:#}");
        let moved = &effects(&plan)[0]["Move"];
        assert_eq!(moved["from"]["identity"], legacy, "{plan:#}");
        assert_ne!(moved["to"]["identity"], legacy);
        s.clear_operations();
        success(&s.apply(saved));
        assert_eq!(
            s.state()["resources"][0]["identity"],
            moved["to"]["identity"]
        );
        assert_eq!(s.state()["resources"][0]["current"], before);
        assert_eq!(
            fs::read(s.project.join("mock-provider-state.json")).unwrap(),
            provider
        );
        assert!(!s.operations().lines().any(is_mutation));
        s.assert_records_removed();
        s.assert_clean();
    }
}

#[test]
fn issue_4677_cleanup_survives_writeback_reconstruction() {
    for saved in [false, true] {
        let s = Scenario::new("cleanup_survives_writeback_reconstruction");
        s.save();
        s.clear_operations();
        let output = s
            .command(&[
                "apply",
                "--auto-approve",
                if saved { "admitted.plan.json" } else { "." },
            ])
            .env("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.d")
            .output()
            .unwrap();
        assert!(
            !output.status.success() && render(&output).contains("requested update failure"),
            "{}",
            render(&output)
        );
        assert!(
            s.operations()
                .lines()
                .any(|line| line == "create test.resource.r"),
            "{}",
            s.operations()
        );
        s.assert_records_removed();
        assert_eq!(s.attrs("r")["name"], "b");
        let row = s.row("r");
        assert!(
            row["deposed"].as_array().is_some_and(|old| !old.is_empty()),
            "old generation must survive the failed consumer update: {row:#}"
        );
        success(&s.apply(false));
        s.assert_records_removed();
        assert!(s.row("r")["deposed"].as_array().is_none_or(Vec::is_empty));
        assert_eq!(s.attrs("d")["comment"], "b");
        s.assert_clean();
    }
}

#[test]
fn issue_4677_anonymous_legacy_record_without_original_e2() {
    let mut failures = Vec::new();
    for bare_string in [false, true] {
        let s = Scenario::new("anonymous_legacy_address_adoption");
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for (key, value) in BTreeMap::from([
            ("name", "String(\"role\")"),
            ("replacement_key", "String(\"v2\")"),
        ]) {
            key.hash(&mut hasher);
            value.hash(&mut hasher);
        }
        let mut state = s.state();
        state["resources"][0]["identity"] = json!(format!(
            "mock_test_unique_identity_{:08x}",
            hasher.finish() & 0xffff_ffff,
        ));
        state["resources"][0]["name_overrides"]["name"] = if bare_string {
            json!("role-9774f418")
        } else {
            json!({"temp_value": "role-9774f418"})
        };
        s.write_state(&state);
        s.save_without_records();
        let state_before = fs::read(s.project.join("carina.state.json")).unwrap();
        let provider_before = fs::read(s.project.join("mock-provider-state.json")).unwrap();
        for args in [
            vec!["plan", "."],
            vec!["apply", "--auto-approve", "."],
            vec!["apply", "--auto-approve", "admitted.plan.json"],
        ] {
            s.clear_operations();
            let output = s.run(&args);
            let text = render(&output);
            if output.status.success()
                || !text.contains("the state records that \"name\" was given the temporary name")
                || !text.contains("role-9774f418")
                || !text.contains("configuration changes alone cannot admit this record")
            {
                failures.push(format!("bare_string={bare_string}, {args:?}: expected E2 after associating the real-name row:\n{text}"));
            }
            if fs::read(s.project.join("carina.state.json")).unwrap() != state_before
                || fs::read(s.project.join("mock-provider-state.json")).unwrap() != provider_before
                || s.operations().lines().any(is_mutation)
            {
                failures.push(format!(
                    "{args:?}: anonymous E2 must preserve state and provider resources"
                ));
            }
            fs::write(s.project.join("carina.state.json"), &state_before).unwrap();
            fs::write(s.project.join("mock-provider-state.json"), &provider_before).unwrap();
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn fix1_saved_apply_checks_lineage_before_name_admission() {
    let s = Scenario::new("s_a_unchanged_original_e2");
    s.save_without_records();
    let mut state = s.state();
    state["lineage"] = json!("recreated-state");
    s.write_state(&state);
    let before = fs::read(s.project.join("carina.state.json")).unwrap();
    s.clear_operations();
    let output = s.apply(true);
    assert!(!output.status.success(), "{}", render(&output));
    assert!(
        render(&output).contains("State lineage mismatch"),
        "{}",
        render(&output)
    );
    assert!(
        !render(&output).contains("Carina no longer renames resources automatically"),
        "{}",
        render(&output)
    );
    assert_eq!(
        fs::read(s.project.join("carina.state.json")).unwrap(),
        before
    );
    assert!(!s.operations().lines().any(is_mutation));
}

#[test]
fn fix1_refresh_blocking_record_computes_secret_hashes() {
    let s = Scenario::new("s_a_unchanged_original_e2");
    let records = s.row("r")["name_overrides"].clone();
    fs::write(s.project.join("main.crn"),
        "let r = mock.test.resource { name = 'a-9774f418' replacement_key = 'k1' comment = secret('previous-secret') computed = secret('previous-computed') }\n"
    ).unwrap();
    success(&s.apply(false));
    let previous_hash = s.attrs("r")["computed"].clone();
    assert!(previous_hash["$secret"].as_str().is_some());
    fs::write(s.project.join("main.crn"),
        "let r = mock.test.resource { name = 'a' replacement_key = 'k1' comment = 'public' computed = secret('refresh-secret') }\n"
    ).unwrap();
    let mut state = s.state();
    state["resources"][0]["name_overrides"] = records.clone();
    s.write_state(&state);
    let mut provider = read_json(&s.project.join("mock-provider-state.json"));
    provider["states"]["legacy-r-id"]["comment"] = json!("public");
    provider["states"]["legacy-r-id"]["computed"] = json!("refresh-secret");
    write_json(&s.project.join("mock-provider-state.json"), &provider);
    s.clear_operations();
    let output = s.run(&["state", "refresh"]);
    success(&output);
    assert_eq!(s.row("r")["name_overrides"], records);
    assert_eq!(
        s.attrs("r")["comment"],
        json!("public"),
        "refresh must release the old hash of an equal public value even when E2 blocks apply: {}",
        render(&output)
    );
    let computed = s.attrs("r")["computed"].clone();
    assert!(
        computed["$secret"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("$argon2id$")),
        "refresh must hash the configured secret normally: {computed:#}; {}",
        render(&output)
    );
    assert_ne!(
        computed, previous_hash,
        "refresh must compute the changed secret hash"
    );
    let digest = carina_core::resource::RedactedSecretHash::from_encoded_digest(
        computed["$secret"].as_str().unwrap(),
    )
    .unwrap();
    let snapshot = carina_core::resource::SnapshotValue::redacted(digest);
    let secret: carina_core::resource::Value = carina_core::resource::Value::Concrete(
        carina_core::resource::ConcreteValue::String("refresh-secret".into()),
    );
    assert!(snapshot.verify_secret(&secret).unwrap());
    assert!(
        !render(&output).contains("refresh-secret"),
        "{}",
        render(&output)
    );
    assert!(!s.operations().lines().any(is_mutation));
    let again = s.run(&["state", "refresh"]);
    success(&again);
    assert_eq!(
        s.attrs("r")["computed"],
        computed,
        "refresh must reuse a matching hash"
    );
    assert_eq!(s.row("r")["name_overrides"], records);
    let plan = s.run(&["plan", "."]);
    assert!(
        !plan.status.success() && render(&plan).contains(E2),
        "{}",
        render(&plan)
    );
}

const CLEANUP_NOTE: &str = "Note: mock.test.resource.r no longer records the temporary name 'a-9774f418' for \"name\"; this apply removes the record.";

#[test]
fn fix1_plan_reports_name_record_cleanup() {
    let s = Scenario::new("adoption_empty_live_apply");
    let before = fs::read(s.project.join("carina.state.json")).unwrap();
    let output = s.run(&["plan", "."]);
    success(&output);
    assert_eq!(
        render(&output).matches(CLEANUP_NOTE).count(),
        1,
        "{}",
        render(&output)
    );
    assert_eq!(
        fs::read(s.project.join("carina.state.json")).unwrap(),
        before
    );
}

fn cleanup_preview_before_confirmation(saved: bool) {
    use std::io::Write;
    use std::process::Stdio;
    let s = Scenario::new("adoption_empty_live_apply");
    if saved {
        s.save();
    }
    let before = fs::read(s.project.join("carina.state.json")).unwrap();
    let mut child = s
        .command(&["apply", if saved { "admitted.plan.json" } else { "." }])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"no\n").unwrap();
    let output = child.wait_with_output().unwrap();
    success(&output);
    let text = render(&output);
    let note = text
        .find(CLEANUP_NOTE)
        .unwrap_or_else(|| panic!("missing cleanup note: {text}"));
    assert_eq!(text.matches(CLEANUP_NOTE).count(), 1, "{text}");
    let prompt = text
        .find("Do you want to perform these actions?")
        .expect("apply confirmation");
    assert!(note < prompt, "{text}");
    assert_eq!(
        fs::read(s.project.join("carina.state.json")).unwrap(),
        before
    );
    s.clear_operations();
    let applied = s.apply(saved);
    success(&applied);
    assert_eq!(
        render(&applied).matches(CLEANUP_NOTE).count(),
        1,
        "{}",
        render(&applied)
    );
    s.assert_records_removed();
    assert!(!s.operations().lines().any(is_mutation));
}

#[test]
fn fix1_live_apply_reports_name_record_cleanup_before_confirmation() {
    cleanup_preview_before_confirmation(false);
}

#[test]
fn fix1_saved_apply_reports_name_record_cleanup_before_confirmation() {
    cleanup_preview_before_confirmation(true);
}
