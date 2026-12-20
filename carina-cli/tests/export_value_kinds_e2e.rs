//! Directory-shaped export compatibility cases for carina#4704.
//!
//! WASM cases use the built mock provider fixture, copied into each temporary
//! project so the baseline CLI needs no new built-in schemas.
//! Step two is stored below `steps/`: directory loading reads every root .crn
//! file, so a root main.step2.crn would also execute during the first apply.
//! Expected files pin the post-apply writeback contract. The
//! `provider_deferred_normalization` case needed a second apply on base v0.20.0.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::Deserialize;
use serde_json::{Value, value::RawValue};

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CARINA_MOCK_STATE_FILE")
        .env("CARINA_MOCK_OP_LOG", project.join("mock-operations.log"))
        .args(args)
        .output()
        .expect("run carina")
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn copy_directory(source: &Path, target: &Path) {
    fs::create_dir_all(target).expect("create fixture directory");
    for entry in fs::read_dir(source).expect("read fixture directory") {
        let entry = entry.expect("read fixture entry");
        let target = target.join(entry.file_name());
        if entry.file_type().expect("fixture file type").is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy fixture file");
        }
    }
}

fn wasm_mock_path() -> PathBuf {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("carina-cli is in the workspace root");
    ["carina_provider_mock.wasm", "carina-provider-mock.wasm"]
        .into_iter()
        .map(|name| workspace.join("target/wasm32-wasip2/debug").join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| {
            panic!("build the e2e provider fixture first: scripts/verify.sh wasm-fixtures")
        })
}

fn compare_exports(project: &Path, expected_file: &str) -> Result<(), String> {
    let state = fs::read(project.join("carina.state.json")).expect("state must be written");
    let expected_bytes = fs::read(project.join(expected_file)).expect("read expected exports");
    let state_value: Value = serde_json::from_slice(&state).expect("valid state JSON");
    let expected: Value = serde_json::from_slice(&expected_bytes).expect("valid expected JSON");
    #[derive(Deserialize)]
    struct StateExports<'a> {
        #[serde(borrow)]
        exports: &'a RawValue,
    }
    let raw: StateExports<'_> = serde_json::from_slice(&state).expect("read raw state exports");
    // Expected files contain the exact state substring, plus a POSIX newline.
    // Do not reserialize either side: that hides number, escaping and order changes.
    let expected_raw = expected_bytes
        .strip_suffix(b"\n")
        .unwrap_or(&expected_bytes);
    let values_equal = state_value["exports"] == expected;
    let bytes_equal = raw.exports.get().as_bytes() == expected_raw;
    if values_equal && bytes_equal {
        Ok(())
    } else {
        Err(format!(
            "{expected_file}: baseline export comparison failed \
             (values_equal={values_equal}, bytes_equal={bytes_equal})\nexpected:\n{}\nactual:\n{}",
            String::from_utf8_lossy(expected_raw),
            raw.exports.get(),
        ))
    }
}

fn apply_and_check(project: &Path, case: &str, expected_file: &str) {
    let apply = run(project, &["apply", ".", "--auto-approve", "--lock=false"]);
    let apply_text = output_text(&apply);
    assert!(
        apply.status.success(),
        "{case}: apply failed:\n{apply_text}"
    );
    assert!(
        !apply_text.contains("not written"),
        "{case}: apply skipped an export:\n{apply_text}",
    );
    let exports = compare_exports(project, expected_file);

    // The process mock replays lifecycle controls, but not arbitrary inputs,
    // from its identifiers across CLI invocations. For the WASM cases compare
    // against the saved observations; the built-in mock has a persistent store.
    let plan = if project.join("provider.wasm").is_file() {
        run(project, &["plan", ".", "--refresh=false"])
    } else {
        run(project, &["plan", "."])
    };
    let plan_text = output_text(&plan);
    exports.unwrap_or_else(|error| panic!("{case}: {error}\nsubsequent plan:\n{plan_text}"));
    assert!(plan.status.success(), "{case}: plan failed:\n{plan_text}");
    if case == "ignore_changes_update" && expected_file == "expected_exports.step2.json" {
        assert!(
            !plan_text.contains("Exports:"),
            "{case}: ignored attributes must not produce an export diff:\n{plan_text}",
        );
        assert!(
            plan_text.contains("0 to add, 0 to change, 0 to destroy"),
            "{case}: apply did not converge:\n{plan_text}",
        );
    } else {
        assert!(
            plan_text.contains("No changes"),
            "{case}: apply did not converge:\n{plan_text}",
        );
    }
}

fn check_case(case: &str) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/export_value_kinds")
        .join(case);
    let project = tempfile::tempdir().expect("temporary project");
    copy_directory(&source, project.path());
    let backend = fs::read_to_string(project.path().join("backend.crn"))
        .expect("read fixture provider configuration");
    if backend.contains("file://provider.wasm") {
        fs::copy(wasm_mock_path(), project.path().join("provider.wasm"))
            .expect("copy mock provider fixture");
    }
    let init = run(project.path(), &["init", "."]);
    assert!(
        init.status.success(),
        "{case}: init failed:\n{}",
        output_text(&init),
    );
    let validate = run(project.path(), &["validate", "."]);
    assert!(
        validate.status.success(),
        "{case}: validate failed:\n{}",
        output_text(&validate),
    );
    apply_and_check(project.path(), case, "expected_exports.json");

    let second_step = project.path().join("steps/main.step2.crn");
    if second_step.is_file() {
        let operations_path = project.path().join("mock-operations.log");
        let before = fs::read_to_string(&operations_path).expect("initial mock operations");
        fs::copy(second_step, project.path().join("main.crn")).expect("install step two");
        if case == "ignore_changes_update" {
            let plan = run(project.path(), &["plan", "."]);
            let text = output_text(&plan);
            assert!(
                plan.status.success(),
                "{case}: step two plan failed:\n{text}"
            );
            assert!(
                !text.contains("Exports:"),
                "{case}: ignored attributes must not produce an export diff before apply:\n{text}",
            );
            assert!(
                text.contains("0 to add, 1 to change, 0 to destroy"),
                "{case}: the non-ignored tag update must still be planned:\n{text}",
            );
        }
        apply_and_check(project.path(), case, "expected_exports.step2.json");
        let after = fs::read_to_string(operations_path).expect("updated mock operations");
        let mutations: Vec<_> = after[before.len()..]
            .lines()
            .filter(|line| !line.starts_with("read "))
            .collect();
        assert_eq!(
            mutations.len(),
            1,
            "{case}: one update must run: {mutations:?}"
        );
        assert!(
            mutations[0].starts_with("update "),
            "{case}: step two must use an update permit: {mutations:?}",
        );
        if case == "ignore_changes_update" {
            let state: Value = serde_json::from_slice(
                &fs::read(project.path().join("carina.state.json")).expect("updated state"),
            )
            .expect("valid updated state");
            let attributes = &state["resources"][0]["current"]["attributes"];
            assert_eq!(
                attributes["comment"], "original",
                "ignored value must stay observed"
            );
            assert_eq!(attributes["tags"]["revision"], "two");
        }
    }
}

macro_rules! cases {
    ($($case:ident),+ $(,)?) => {
        $(
            #[test]
            fn $case() {
                check_case(stringify!($case));
            }
        )+
    };
}

cases!(
    string,
    list,
    map,
    structure,
    block_alias,
    reference_plan_time,
    reference_apply_time,
    secret_sibling,
    update,
    ignore_changes_update,
    provider_value_kinds,
    enumeration,
    schema_default,
    provider_normalization,
    provider_deferred_normalization,
);
