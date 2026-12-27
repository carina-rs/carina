use crate::{
    AcceptedCredentialSources, ConsentedCredentialNames, ProviderLoadIdentity,
    VerifiedCredentialDeclaration, VerifiedLoad, read_declared_secret,
};
use carina_core::{EnvironmentSnapshot, paths::ResolvedPath};
use std::borrow::Cow;
use wasm_encoder::{Component, CustomSection};

const DECLARATION: &[u8] = br#"{"version":1,"attributes":{"api_token":{"env":["ACME_TOKEN","ACME_TOKEN_FALLBACK"]},"opt_token":{"env":["OPT_TOKEN"]}}}"#;

fn load(sections: &[&[u8]]) -> VerifiedLoad {
    let mut component = Component::new();
    for bytes in sections {
        component.section(&CustomSection {
            name: Cow::Borrowed("carina:credentials"),
            data: Cow::Borrowed(bytes),
        });
    }
    VerifiedLoad::for_test(component.finish(), ProviderLoadIdentity::for_test("acme"))
}

#[test]
fn credential_section_round_trip_from_component_bytes() {
    let declaration = VerifiedCredentialDeclaration::read(&load(&[DECLARATION])).unwrap();
    assert_eq!(
        declaration.attributes()["api_token"],
        ["ACME_TOKEN", "ACME_TOKEN_FALLBACK"]
    );
    assert!(
        VerifiedCredentialDeclaration::read(&load(&[]))
            .unwrap()
            .attributes()
            .is_empty()
    );
}

#[test]
fn init_credentials_reads_section_without_guest_execution() {
    // A component without any executable exports suffices for init.
    assert_eq!(
        VerifiedCredentialDeclaration::read(&load(&[DECLARATION]))
            .unwrap()
            .attributes()
            .len(),
        2
    );
}

#[test]
fn invalid_credential_names_rejected_at_init() {
    for names in [vec![""], vec!["A=B"], vec!["A\0B"], vec!["A", "A"], vec![]] {
        let bytes = serde_json::to_vec(
            &serde_json::json!({"version":1,"attributes":{"api_token":{"env":names}}}),
        )
        .unwrap();
        assert!(
            VerifiedCredentialDeclaration::read(&load(&[&bytes])).is_err(),
            "{names:?}"
        );
    }
}

#[test]
fn duplicate_and_invalid_credential_sections_fail_closed() {
    for sections in [
        vec![DECLARATION, DECLARATION],
        vec![b"{".as_slice()],
        vec![br#"{"version":2,"attributes":{}}"#.as_slice()],
    ] {
        assert!(VerifiedCredentialDeclaration::read(&load(&sections)).is_err());
    }
}

fn consented() -> ConsentedCredentialNames {
    let declaration = VerifiedCredentialDeclaration::read(&load(&[DECLARATION])).unwrap();
    let mut input = std::io::Cursor::new(b"y\n");
    let given = crate::credentials::prompt_for_consent(&declaration, &mut input, &mut Vec::new())
        .unwrap()
        .unwrap();
    ConsentedCredentialNames::granted(declaration, given).unwrap()
}

#[test]
fn default_secret_selects_first_nonempty_name() {
    let names = consented();
    for (first, selected) in [
        (Some("first-secret"), "ACME_TOKEN"),
        (None, "ACME_TOKEN_FALLBACK"),
        (Some(""), "ACME_TOKEN_FALLBACK"),
    ] {
        let mut values = vec![("ACME_TOKEN_FALLBACK".into(), "fallback-secret".into())];
        if let Some(value) = first {
            values.push(("ACME_TOKEN".into(), value.into()));
        }
        let payload = read_declared_secret(&names, "api_token", &EnvironmentSnapshot::new(values))
            .unwrap()
            .unwrap();
        assert_eq!(payload.selected_variable(), selected);
        assert!(!format!("{payload:?}").contains("first-secret"));
        assert!(!format!("{payload:?}").contains("fallback-secret"));
    }
}

#[test]
fn optional_default_unset_is_omitted() {
    assert!(
        read_declared_secret(&consented(), "opt_token", &EnvironmentSnapshot::empty())
            .unwrap()
            .is_none()
    );
}

fn locked_record(
    declaration: &VerifiedCredentialDeclaration,
    consent: &str,
    version: u32,
) -> (tempfile::TempDir, ResolvedPath, crate::LockFile) {
    let directory = tempfile::tempdir().unwrap();
    let project = ResolvedPath::new(directory.path()).unwrap();
    let attributes = declaration
        .attributes()
        .iter()
        .map(|(attribute, names)| format!("{attribute} = {names:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(directory.path().join("carina-providers.lock"), format!("version = {version}\n[[provider]]\nname = 'acme'\nsource = {:?}\nmode = 'file'\nsha256 = {:?}\n[provider.credentials]\nconsent = {consent:?}\n[provider.credentials.attributes]\n{attributes}\n", declaration.source().to_string(), declaration.sha256().as_str())).unwrap();
    let lock = crate::LockFile::load(&project).unwrap().unwrap();
    (directory, project, lock)
}
#[test]
fn credential_lock_v6_round_trip_preserves_order_and_source() {
    let declaration = VerifiedCredentialDeclaration::read(&load(&[DECLARATION])).unwrap();
    let (directory, project, lock) = locked_record(&declaration, "explicit", 6);
    let entry = lock.locked_credentials(&declaration, &project).unwrap();
    let names =
        ConsentedCredentialNames::from_lock(Some(&entry), declaration.clone(), None).unwrap();
    assert_eq!(names.declaration(), &declaration);
    let encoded = lock.to_toml_string().unwrap();
    std::fs::write(directory.path().join("carina-providers.lock"), encoded).unwrap();
    let reloaded = crate::LockFile::load(&project).unwrap().unwrap();
    let entry = reloaded.locked_credentials(&declaration, &project).unwrap();
    let names =
        ConsentedCredentialNames::from_lock(Some(&entry), declaration.clone(), None).unwrap();
    assert_eq!(names.declaration(), &declaration);
}
#[test]
fn unsigned_lock_cannot_claim_signed_credential_consent() {
    let declaration = VerifiedCredentialDeclaration::read(&load(&[DECLARATION])).unwrap();
    let (_directory, project, lock) = locked_record(&declaration, "carina-rs-signed", 6);
    let entry = lock.locked_credentials(&declaration, &project).unwrap();
    assert!(
        ConsentedCredentialNames::from_lock(Some(&entry), declaration, None)
            .unwrap_err()
            .to_string()
            .contains("signature witness")
    );
}
#[test]
fn format5_lock_with_declared_credentials_is_rejected() {
    let declaration = VerifiedCredentialDeclaration::read(&load(&[DECLARATION])).unwrap();
    let (directory, project, lock) = locked_record(&declaration, "explicit", 6);
    let encoded = lock
        .to_toml_string()
        .unwrap()
        .replacen("version = 6", "version = 5", 1);
    let path = directory.path().join("carina-providers.lock");
    std::fs::write(&path, &encoded).unwrap();
    let error = crate::LockFile::load(&project).unwrap_err();
    assert!(matches!(
        &error,
        crate::LockFileError::UnsupportedVersion { found: 5, .. }
    ));
    let init = carina_core::hint::ProjectCommand::new("init", directory.path());
    assert_eq!(
        error.to_string(),
        format!(
            "Lock file {} uses format version 5, but this Carina reads only version 6. Carina v0.21.0 is the last release that reads format 5. Run `{init}` with Carina v0.21.0 to rewrite it as format 6, then upgrade. If the project declares no provider to install, v0.21.0 leaves the file unchanged. In that case, if the file contains nothing but its `version` line, delete it; `{init}` writes a new one once the project declares a provider to install. Otherwise keep its records: declare one provider temporarily, run `{init}` with Carina v0.21.0, then remove the declaration. The temporary provider's entry stays in the lock file.",
            path.display()
        )
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), encoded);
}
#[test]
fn credential_add_remove_reorder_requires_new_consent() {
    let original = VerifiedCredentialDeclaration::read(&load(&[DECLARATION])).unwrap();
    let (_directory, project, lock) = locked_record(&original, "explicit", 6);
    for names in [
        vec!["ACME_TOKEN_FALLBACK", "ACME_TOKEN"],
        vec!["ACME_TOKEN"],
        vec!["NEW", "ACME_TOKEN"],
        vec!["OPT_TOKEN"],
    ] {
        let bytes = serde_json::to_vec(
            &serde_json::json!({"version":1,"attributes":{"api_token":{"env":names}}}),
        )
        .unwrap();
        let declaration = VerifiedCredentialDeclaration::read(&load(&[&bytes])).unwrap();
        let entry = lock.locked_credentials(&declaration, &project).unwrap();
        assert!(ConsentedCredentialNames::from_lock(Some(&entry), declaration, None).is_err());
    }
}

#[test]
fn credential_consent_grant_is_bound_to_verified_source_and_declaration() {
    let original_load = load(&[DECLARATION]);
    let original = VerifiedCredentialDeclaration::read(&original_load).unwrap();
    let project = ResolvedPath::new("/").unwrap();
    let accepted =
        AcceptedCredentialSources::parse_os(&[original.source().to_string()], None, &project)
            .unwrap();
    let other_load = VerifiedLoad::for_test(
        original_load.bytes().as_bytes(),
        ProviderLoadIdentity::new(
            "acme".into(),
            crate::provider_trust::ProviderTrust::untrusted(),
            crate::ProviderLoadSource::local_file(
                &ResolvedPath::new("/test-providers/other.wasm").unwrap(),
                carina_core::paths::DisplayPath::new("/test-providers/other.wasm").unwrap(),
            ),
        ),
    );
    let changed = br#"{"version":1,"attributes":{"api_token":{"env":["ACME_TOKEN_FALLBACK","ACME_TOKEN"]},"opt_token":{"env":["OPT_TOKEN"]}}}"#;
    for declaration in [
        VerifiedCredentialDeclaration::read(&other_load).unwrap(),
        VerifiedCredentialDeclaration::read(&load(&[changed])).unwrap(),
    ] {
        let given = accepted.accepts(&original).unwrap();
        assert!(
            ConsentedCredentialNames::granted(declaration, given).is_err(),
            "approval for one verified declaration cannot authorize another"
        );
    }
}

pub(crate) fn signed_credential_load() -> VerifiedLoad {
    signed_credential_load_for("github.com/carina-rs/carina-provider-aws", "aws")
}

fn signed_credential_load_for(source: &str, name: &str) -> VerifiedLoad {
    use carina_core::{UserDirs, provider_source::ProviderSource};
    use sha2::{Digest, Sha256};
    let original = load(&[DECLARATION]);
    let bytes = original.bytes().as_bytes();
    let directory = tempfile::tempdir().unwrap();
    let user_dirs = UserDirs::under(directory.path());
    let ProviderSource::Remote(source) = source.parse().unwrap() else {
        unreachable!()
    };
    let source = source.source_key();
    let digest = format!("{:x}", Sha256::digest(bytes));
    crate::verified_artifact::record_test_github_origin_download(
        &user_dirs,
        &source,
        &digest,
        Some(&crate::provider_trust::current_signer_for_test("260157389")),
    )
    .unwrap();
    let verified = crate::user_trust::load_user_verified_identity(&user_dirs, &digest, &source)
        .unwrap()
        .unwrap();
    let trust = crate::ProviderTrust::from_verified_remote(&verified).unwrap();
    let identity = crate::ProviderLoadIdentity::new(
        name.into(),
        trust,
        crate::ProviderLoadSource::Remote { source },
    );
    VerifiedLoad::for_test(bytes, identity)
}

#[test]
fn signed_credential_record_requires_verified_identity() {
    let load = signed_credential_load();
    let declaration = VerifiedCredentialDeclaration::read(&load).unwrap();
    let signed = load.carina_rs_signed().unwrap();
    let record = crate::CredentialLockRecord::record_signed(&declaration, &signed).unwrap();
    assert!(
        toml::to_string(&record)
            .unwrap()
            .contains("carina-rs-signed")
    );
    assert_eq!(record.attributes(), declaration.attributes());
}

#[test]
fn signed_github_load_retains_both_consent_witnesses() {
    let source = "github.com/carina-rs/carina-provider-github";
    let load = signed_credential_load_for(source, "ordinary-provider-name");
    let signed = load
        .carina_rs_signed()
        .expect("verified official source remains signed");
    let credentials = VerifiedCredentialDeclaration::read(&load).unwrap();
    let record = crate::CredentialLockRecord::record_signed(&credentials, &signed).unwrap();
    assert!(
        toml::to_string(&record)
            .unwrap()
            .contains("carina-rs-signed")
    );
    let egress = crate::VerifiedEgressDeclaration::read(&load).unwrap();
    let locked = crate::LockedEgress::new(
        egress.source().clone(),
        egress.sha256().clone(),
        crate::EgressLockRecord::carina_rs_signed(egress.patterns().clone()),
        &ResolvedPath::new(".").unwrap(),
    );
    assert!(crate::ConsentedEgress::from_lock(Some(&locked), egress, Some(signed)).is_ok());
}
