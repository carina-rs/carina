//! Built-in backend admission uses the resolved directory, without providers.

use carina_core::parser::ProviderContext;
use carina_core::validation::admission::configuration::backend::{self, BackendKind};

fn directory(
    source: &str,
    values: &str,
    context: &ProviderContext,
) -> Result<
    carina_core::validation::admission::configuration::AdmittedConfiguration<
        carina_core::validation::admission::kind::BackendAttribute,
    >,
    backend::BackendConfigError,
> {
    let root = carina_core::test_utils::configuration::ConfigurationDirectory::new(&[
        ("backend.crn", source),
        ("values.crn", values),
    ]);
    let loaded = root.load(context);
    backend::admit(loaded.parsed.backend.as_ref().unwrap())
}

#[test]
fn undeclared_configuration_keys_in_backends_are_already_rejected() {
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    for source in [
        "backend local { zzz = 'ignored' aaa = 'ignored' }",
        "backend s3 { bucket = 'state' key = 'state.json' zzz = 'ignored' aaa = 'ignored' }",
    ] {
        let error = directory(source, "let sibling = 'value'", &context).unwrap_err();
        let text = error.to_string();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].contains("Unknown attribute 'aaa'"), "{text}");
        assert!(lines[1].contains("Unknown attribute 'zzz'"), "{text}");
    }
}

#[test]
fn backend_config_directory_admits_before_concrete_extraction() {
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let admitted = directory(
        "backend s3 { bucket = state_bucket key = 'state.json' region = aws.Region.not_a_region }",
        "let state_bucket = 'state'",
        &context,
    )
    .unwrap();
    assert_eq!(admitted.backend_kind(), BackendKind::S3);
    assert_eq!(admitted.attributes().len(), 3);
    assert!(
        directory("backend local {}", "", &context)
            .unwrap()
            .attributes()
            .is_empty()
    );

    let error = directory(
        "backend s3 { auto_create = 'yes' encrypt = 1 region = true typo = false }",
        "",
        &context,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string().lines().collect::<Vec<_>>(),
        [
            "Invalid attribute 'auto_create' for backend type 's3': Type mismatch: expected Bool, got String",
            "Missing required attribute: bucket",
            "Invalid attribute 'encrypt' for backend type 's3': Type mismatch: expected Bool, got Int",
            "Missing required attribute: key",
            "Invalid attribute 'region' for backend type 's3': Type mismatch: expected Region, got Bool",
            "Unknown attribute 'typo' for backend type 's3'",
        ]
    );
    for (source, expected) in [
        ("backend local { path = true }", "expected String, got Bool"),
        (
            "backend local { typo = 'state.json' }",
            "Unknown attribute 'typo'",
        ),
        (
            "backend s3 { bucket = 'b' key = 'k' region = awscc.Region.us_east_1 }",
            "awscc.Region.us_east_1",
        ),
        ("backend gcs {}", "Unsupported backend type: gcs"),
        ("backend local { path = missing.path }", "Type mismatch"),
        (
            "backend local { path = secret('do-not-show') }",
            "Type mismatch",
        ),
        (
            "backend s3 { bucket = 'b' key = 'k' encrypt = missing.flag region = missing.region }",
            "Type mismatch",
        ),
    ] {
        let root = carina_core::test_utils::configuration::ConfigurationDirectory::new(&[
            ("backend.crn", source),
            ("values.crn", "let ordinary_value = 'value'\n"),
        ]);
        // Exercise raw-candidate admission too: the directory resolver already
        // rejects secret-derived fields before this boundary can see them.
        let path = root.path().join("backend.crn");
        let parsed = carina_core::parser::parse_file(
            &std::fs::read_to_string(&path).unwrap(),
            &path,
            &context,
        )
        .unwrap();
        let error = backend::admit(parsed.backend.as_ref().unwrap()).unwrap_err();
        let rendered = format!("{error:?} {error}");
        assert!(error.to_string().contains(expected), "{source}: {rendered}");
        assert!(!rendered.contains("do-not-show"));
    }
}

#[test]
fn backend_config_directory_preserves_region_defaults_and_shows_env_strings() {
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::new([(
        "CARINA_BACKEND_BUCKET".into(),
        "protected-bucket".into(),
    )]));
    let admitted = directory(
        "backend s3 { bucket = env('CARINA_BACKEND_BUCKET') key = 'state.json' region = 'us-west-2' encrypt = false }",
        "",
        &context,
    )
    .unwrap();
    assert!(format!("{admitted:?}").contains("protected-bucket"));
    assert!(!admitted.attributes().contains_key("auto_create"));
    assert_eq!(
        admitted.attributes()["encrypt"],
        carina_core::resource::Value::Concrete(carina_core::resource::ConcreteValue::Bool(false))
    );
    let region = &admitted.attributes()["region"];
    let carina_core::resource::Value::Concrete(
        carina_core::resource::ConcreteValue::CanonicalEnum(region),
    ) = region
    else {
        panic!("canonical region")
    };
    assert_eq!(region.api_value(), "us-west-2");
}

#[test]
fn github_admission_accepts_concrete_directory_expressions() {
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::new([(
        "STATE_REPOSITORY".into(),
        "owner/repo".into(),
    )]));
    let admitted = directory(
        "backend github { repository = env('STATE_REPOSITORY') branch = state_branch path = 'states/prod.json' }",
        "let state_branch = 'states/prod'", &context,
    ).unwrap();
    assert_eq!(admitted.backend_kind().name(), "github");
    assert_eq!(
        admitted.string("branch").unwrap().expose_plaintext(),
        "states/prod"
    );
}

#[test]
fn github_admission_rejects_missing_invalid_secret_and_unresolved_fields() {
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    for (fields, expected) in [
        ("", "Missing required attribute: branch"),
        (
            "repository = 'owner' branch = 'b' path = 's.json'",
            "repository",
        ),
        (
            "repository = 'owner/repo/extra' branch = 'b' path = 's.json'",
            "repository",
        ),
        (
            "repository = 'owner/repo' branch = '' path = 's.json'",
            "branch",
        ),
        (
            "repository = 'owner/repo' branch = 'b' path = '../s.json'",
            "path",
        ),
        (
            "repository = 'owner/repo' branch = 'b' path = 'a//s.json'",
            "path",
        ),
        (
            "repository = 'owner/repo' branch = 'b' path = '/s.json'",
            "path",
        ),
        (
            "repository = 'owner/repo' branch = 'b' path = 's.json.lock'",
            "path",
        ),
        (
            "repository = pending.repo branch = 'b' path = 's.json'",
            "repository",
        ),
        (
            "repository = 'owner/repo' branch = 'b' path = 's.json' typo = true",
            "Unknown attribute 'typo'",
        ),
    ] {
        let source = format!("backend github {{ {fields} }}");
        let parsed =
            carina_core::parser::parse_file(&source, std::path::Path::new("backend.crn"), &context)
                .unwrap();
        let error = backend::admit(parsed.backend.as_ref().unwrap()).unwrap_err();
        assert!(error.to_string().contains(expected), "{source}: {error}");
        assert!(!format!("{error:?} {error}").contains("never-print-token"));
    }
    let source =
        "backend github { repository = secret('never-print-token') branch = 'b' path = 's.json' }";
    let error =
        carina_core::parser::parse_file(source, std::path::Path::new("backend.crn"), &context)
            .unwrap_err();
    assert!(error.is_secret_position_failure());
    let report = error
        .protected_failure()
        .unwrap()
        .secret_position_report()
        .unwrap();
    let [finding] = report.findings() else {
        panic!("expected one typed secret-position finding: {report:?}");
    };
    assert_eq!(finding.code(), "secret-position");
    assert_eq!(
        finding.position_kind(),
        Some(carina_core::validation::secret_uses::SecretPositionKind::ConfigurationAttribute)
    );
    assert!(!format!("{error:?} {error}").contains("never-print-token"));
}

#[test]
fn github_round1_admission_carries_typed_settings_from_declared_fields() {
    use backend::BackendSettings;
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let admitted = directory(
        "backend github { repository = state_repo branch = state_branch path = state_path }",
        "let state_repo = 'owner/repo'\nlet state_branch = 'states/prod'\nlet state_path = 'states/prod.json'",
        &context,
    ).unwrap();
    let BackendSettings::GitHub(settings) = admitted.backend_settings() else {
        panic!("typed GitHub settings")
    };
    assert_eq!(settings.repository().as_str(), "owner/repo");
    assert_eq!(settings.branch().as_str(), "states/prod");
    assert_eq!(settings.path().as_str(), "states/prod.json");
    assert_eq!(
        settings.path().lock_path().as_str(),
        "states/prod.json.lock"
    );
    assert!(matches!(
        directory("backend local {}", "", &context)
            .unwrap()
            .backend_settings(),
        BackendSettings::Local
    ));
    assert!(matches!(
        directory("backend s3 { bucket = 'b' key = 'k' }", "", &context)
            .unwrap()
            .backend_settings(),
        BackendSettings::S3
    ));
}

#[test]
fn github_round1_state_paths_reject_lease_paths_and_mint_a_distinct_lease_type() {
    use backend::{GitHubDestinationError, LeasePath, StatePath};
    let path = StatePath::parse("states/prod.json").unwrap();
    let lease: LeasePath = path.lock_path();
    assert_eq!(lease.as_str(), "states/prod.json.lock");
    assert_eq!(
        StatePath::parse(lease.as_str()),
        Err(GitHubDestinationError::LockPath)
    );
    for invalid in ["", "/state.json", "a//b", "a/../b", "./state.json"] {
        assert!(StatePath::parse(invalid).is_err(), "{invalid}");
    }
}
