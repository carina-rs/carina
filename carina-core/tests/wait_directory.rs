//! Directory-scoped acceptance test for the `wait` construct (#2825).
//!
//! Per the CLAUDE.md "Directory-scoped, never single-file" rule, every
//! feature that reads DSL source must be exercised against a multi-file
//! fixture. This test fails if `wait` declared in one `.crn` file
//! cannot resolve to a target / depends_on binding declared in a
//! sibling file.

use std::path::PathBuf;

use carina_core::config_loader::parse_directory;
use carina_core::parser::ProviderContext;
use carina_core::resource::{ConcreteValue, Value};

#[test]
fn wait_resolves_target_and_depends_on_across_sibling_files() {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dir.push("tests/fixtures/wait/cert_issued");

    let parsed = parse_directory(
        &carina_core::paths::ResolvedPath::new(&dir).unwrap(),
        &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
    )
    .expect("parse_directory should succeed for valid fixture");

    // The wait binding lives in wait.crn; cert / validation_record are
    // in main.crn. Cross-file visibility is the load-bearing assertion.
    assert_eq!(
        parsed.wait_bindings.len(),
        1,
        "expected exactly one wait binding, got {}",
        parsed.wait_bindings.len()
    );
    let wait = &parsed.wait_bindings[0];
    assert_eq!(wait.binding, "cert_issued");
    assert_eq!(wait.target, "cert");
    assert_eq!(
        wait.until_raw,
        "cert.status == aws.acm.Certificate.Status.Issued"
    );
    assert_eq!(wait.timeout_secs, Some(75 * 60));
    assert_eq!(
        wait.depends_on
            .iter()
            .map(|operand| operand.binding_reference().to_string())
            .collect::<Vec<_>>(),
        ["validation_record"]
    );
    let dependencies = wait.depends_on.iter().cloned().collect::<Vec<_>>();
    assert!(matches!(
        dependencies.as_slice(),
        [carina_core::parser::UnexpandedDependencyOperand::Handle(handle)]
            if handle.resource_type() == &carina_core::parser::ResourceTypePath::new("aws", "route53.RecordSet")
    ));
    assert_eq!(wait.until_predicate.root, "cert");
    assert_eq!(wait.until_predicate.attribute_segments, vec!["status"]);
    carina_core::assert_differ_eq!(
        wait.until_predicate.rhs.to_value(),
        Value::Concrete(ConcreteValue::String(
            "aws.acm.Certificate.Status.Issued".into()
        ))
    );

    // Sanity: the target binding really lives in a sibling file.
    let cert = parsed
        .resources
        .iter()
        .find(|r| r.id.identity_str().expect("resolved identity") == "cert")
        .expect("cert binding should be present from main.crn");
    assert_eq!(cert.id.resource_type, "acm.Certificate");
}
