//! Measure nested write-only convergence inside ordered lists (carina#4714).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

const FORWARD_ACTION: &str = r#"{
      order = 2
      type = "forward"
      target = "tg"
    }"#;

fn oidc_action(client_secret: &str, explicit_scope: bool) -> String {
    let scope = if explicit_scope {
        "        scope = \"openid\"\n"
    } else {
        ""
    };
    format!(
        r#"{{
      order = 1
      type = "authenticate_oidc"
      oidc = {{
        issuer = "https://issuer.example.com"
        client_secret = {client_secret}
{scope}      }}
    }}"#
    )
}

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    provider_state: PathBuf,
    reverse_actions_on_read: bool,
}

impl Scenario {
    fn applied(actions: &[&str]) -> Self {
        Self::applied_with_read_reversal(actions, false)
    }

    fn applied_with_read_reversal(actions: &[&str], reverse_actions_on_read: bool) -> Self {
        let temp = tempfile::tempdir().expect("temporary project");
        let project = temp.path().to_path_buf();
        fs::write(
            project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("write backend configuration");
        fs::write(project.join("providers.crn"), "provider mock {}\n")
            .expect("write provider configuration");
        let scenario = Self {
            provider_state: project.join("mock-state.json"),
            reverse_actions_on_read,
            project,
            _temp: temp,
        };
        scenario.write_config(actions, "before");
        scenario.success(&["init", "."]);
        scenario.success(&["apply", ".", "--auto-approve"]);
        scenario
    }

    fn write_config(&self, actions: &[&str], comment: &str) {
        let actions = actions.join(",\n    ");
        fs::write(
            self.project.join("main.crn"),
            format!(
                r#"let r1 = mock.test.resource {{
  name = "r1"
  comment = "{comment}"
  actions = [
    {actions}
  ]
}}
"#
            ),
        )
        .expect("write action configuration");
    }

    fn success(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        if self.reverse_actions_on_read {
            command.env("CARINA_MOCK_REVERSE_ACTIONS_ON_READ", "true");
        }
        let output = command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.provider_state)
            .args(args)
            .output()
            .expect("run carina");
        assert!(
            output.status.success(),
            "{args:?} failed\n{}",
            output_text(&output)
        );
        output
    }

    fn plan(&self) -> Output {
        self.success(&["plan", "."])
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "stdout:\n{}stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn has_no_changes(output: &Output) -> bool {
    String::from_utf8_lossy(&output.stdout).contains("No changes")
}

fn assert_no_changes(output: &Output) {
    assert!(
        has_no_changes(output),
        "second plan must print No changes\n{}",
        output_text(output)
    );
}

#[test]
fn a_one_action_plain_client_secret() {
    let oidc = oidc_action(r#""lit""#, false);
    let scenario = Scenario::applied(&[&oidc]);
    assert_no_changes(&scenario.plan());
}

#[test]
fn b_one_action_secret_client_secret() {
    let oidc = oidc_action(r#"secret("lit")"#, false);
    let scenario = Scenario::applied(&[&oidc]);
    assert_no_changes(&scenario.plan());
}

#[test]
fn c_two_actions_secret_client_secret() {
    let oidc = oidc_action(r#"secret("lit")"#, false);
    let scenario = Scenario::applied(&[&oidc, FORWARD_ACTION]);
    assert_no_changes(&scenario.plan());
}

#[test]
fn d_two_actions_reversed() {
    let oidc = oidc_action(r#"secret("lit")"#, false);
    let scenario = Scenario::applied(&[FORWARD_ACTION, &oidc]);
    assert_no_changes(&scenario.plan());
}

#[test]
fn e_two_actions_after_comment_update() {
    let oidc = oidc_action(r#"secret("lit")"#, false);
    let actions = [oidc.as_str(), FORWARD_ACTION];
    let scenario = Scenario::applied(&actions);
    let after_create = scenario.plan();

    // Complete the comment-only update even if the first measurement has drift.
    scenario.write_config(&actions, "after");
    scenario.success(&["apply", ".", "--auto-approve"]);
    let after_comment = scenario.plan();
    assert!(
        has_no_changes(&after_create) && has_no_changes(&after_comment),
        "plans must print No changes\nafter initial apply:\n{}\nafter comment apply:\n{}",
        output_text(&after_create),
        output_text(&after_comment)
    );
}

#[test]
fn f_two_actions_explicit_scope() {
    let oidc = oidc_action(r#"secret("lit")"#, true);
    let scenario = Scenario::applied(&[&oidc, FORWARD_ACTION]);
    assert_no_changes(&scenario.plan());
}

#[test]
fn c_rev_two_actions_secret_client_secret() {
    let oidc = oidc_action(r#"secret("lit")"#, false);
    let scenario = Scenario::applied_with_read_reversal(&[&oidc, FORWARD_ACTION], true);
    assert_no_changes(&scenario.plan());
}

#[test]
fn d_rev_two_actions_reversed() {
    let oidc = oidc_action(r#"secret("lit")"#, false);
    let scenario = Scenario::applied_with_read_reversal(&[FORWARD_ACTION, &oidc], true);
    assert_no_changes(&scenario.plan());
}

#[test]
fn e_rev_two_actions_after_comment_update() {
    let oidc = oidc_action(r#"secret("lit")"#, false);
    let actions = [oidc.as_str(), FORWARD_ACTION];
    let scenario = Scenario::applied_with_read_reversal(&actions, true);
    let after_create = scenario.plan();
    println!("after initial apply:\n{}", output_text(&after_create));

    scenario.write_config(&actions, "after");
    scenario.success(&["apply", ".", "--auto-approve"]);
    let after_comment = scenario.plan();
    assert!(
        has_no_changes(&after_create) && has_no_changes(&after_comment),
        "plans must print No changes\nafter initial apply:\n{}\nafter comment apply:\n{}",
        output_text(&after_create),
        output_text(&after_comment)
    );
}
