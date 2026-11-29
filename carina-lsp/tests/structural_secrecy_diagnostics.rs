//! Preserve source ownership, publication, UTF-16, and ordinary diagnostics with the new judge.

mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use carina_core::{EnvironmentSnapshot, parser::ProviderContext, schema::SchemaRegistry};
use carina_lsp::{diagnostics::DiagnosticEngine, document::Document};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

struct Fixture {
    directory: tempfile::TempDir,
    payload: String,
}

impl Fixture {
    fn new(private: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let payload = format!(
            "routing-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let fixture = Self { directory, payload };
        std::fs::create_dir_all(fixture.path("component")).unwrap();
        fixture.write("main.crn", "provider mock {}\nlet component = use { source = \"./component\" }\nlet instance = component {}\n");
        let value = if private {
            format!("secret({:?})", fixture.payload)
        } else {
            "\"public\"".into()
        };
        fixture.write("component/main.crn", &format!("attributes {{ ready: Bool = true }}\nlet src = mock.test.resource {{ name = \"source\" comment = {value} }}\nlet sink = mock.test.resource {{ name = \"reader\" comment = src.comment }}\n"));
        fixture
    }

    fn with_deferred_secret_reference() -> Self {
        let fixture = Self::new(true);
        let source = std::fs::read_to_string(fixture.path("component/main.crn")).unwrap();
        let source = source.replace("comment = src.comment", "comment = \"public\"")
            + "fn read_comment(): String { src.comment }\n";
        fixture.write("component/main.crn", &source);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn write(&self, name: &str, source: &str) {
        std::fs::write(self.path(name), source).unwrap();
    }

    fn document(&self, name: &str) -> Document {
        document(
            &self.path(name),
            std::fs::read_to_string(self.path(name)).unwrap(),
        )
    }

    fn assert_private(&self, diagnostics: &[Diagnostic]) {
        assert!(
            !serde_json::to_string(diagnostics)
                .unwrap()
                .contains(&self.payload)
        );
    }
}

fn document(path: &Path, source: String) -> Document {
    Document::new_with_path(
        source,
        path.to_path_buf(),
        Arc::new(ProviderContext::new(EnvironmentSnapshot::empty())),
    )
}

fn schemas() -> SchemaRegistry {
    let mut schemas = SchemaRegistry::new();
    for schema in carina_provider_mock::builtin_schemas() {
        schemas.insert("mock", schema);
    }
    schemas
}

fn engine() -> DiagnosticEngine {
    support::fixture::engine_with_schemas(schemas())
}

fn secret_findings(diagnostics: &[Diagnostic]) -> Vec<&Diagnostic> {
    diagnostics.iter().filter(|diagnostic| {
        matches!(&diagnostic.code, Some(NumberOrString::String(code)) if code == "secret-position" || code == "secret-reference")
    }).collect()
}

fn reference_range(source: &str) -> Range {
    let offset = source.rfind("src.comment").unwrap();
    let prefix = &source[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32;
    let column = prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
    Range::new(
        Position::new(line, column),
        Position::new(line, column + 11),
    )
}

#[test]
fn secret_position_and_default_tag_diagnostics_are_both_reported() {
    let fixture = Fixture::new(false);
    fixture.write(
        "main.crn",
        &format!(
            "let seed = mock.test.resource {{ name = \"seed\" comment = secret({0:?}) }}\nfn read_comment(): String {{ seed.comment }}\n",
            fixture.payload
        ),
    );
    fixture.write(
        "providers.crn",
        "provider mock { default_tags = { Owner = seed.identifier } }",
    );
    let engine = engine();
    let diagnostics = ["main.crn", "providers.crn"]
        .into_iter()
        .flat_map(|name| {
            let path = fixture.path(name);
            engine.analyze(&fixture.document(name), Some(&path))
        })
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .collect::<Vec<_>>();
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    assert_eq!(secret_findings(&diagnostics).len(), 1);
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.message.contains("default_tags"))
            .count(),
        1
    );
    fixture.assert_private(&diagnostics);
}

#[test]
fn ordinary_root_errors_still_collect_module_secret_reference_findings() {
    let fixture = Fixture::with_deferred_secret_reference();
    let path = fixture.path("main.crn");
    let source = std::fs::read_to_string(&path).unwrap()
        + "let root = mock.test.resource { name = \"root\" unexpected_attribute = true }\n";
    fixture.write("main.crn", &source);
    let report = engine().analyze_document_set(&fixture.document("main.crn"), Some(&path), &[]);
    assert!(
        report[&path]
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unexpected_attribute"))
    );
    let child = &report[&fixture.path("component/main.crn")];
    assert_eq!(secret_findings(child).len(), 1);
    fixture.assert_private(child);
}

#[test]
fn public_module_instance_remains_valid() {
    let fixture = Fixture::new(false);
    let path = fixture.path("main.crn");
    let report = engine().analyze_document_set(&fixture.document("main.crn"), Some(&path), &[]);
    assert!(
        report
            .values()
            .flatten()
            .all(|diagnostic| diagnostic.severity != Some(DiagnosticSeverity::ERROR))
    );
}

#[test]
fn dirty_sibling_findings_are_owned_only_by_the_siblings_buffer_analysis() {
    let fixture = Fixture::new(true);
    fixture.write("main.crn", "provider mock {}\n");
    let root_path = fixture.path("main.crn");
    let sibling_path = fixture.path("sibling.crn");
    let root = fixture.document("main.crn");
    let source = std::fs::read_to_string(fixture.path("component/main.crn")).unwrap();
    fixture.write("sibling.crn", &source.replace("src.comment", "src.name"));
    for (access, expected) in [("src.name", 0), ("src.comment", 1)] {
        let edited = source
            .replace("\"reader\"", "\"🦀reader\"")
            .replace("src.comment", access);
        let sibling = document(&sibling_path, edited.clone());
        let engine = engine();
        let root_report = engine.analyze_document_set(&root, Some(&root_path), &[&sibling]);
        assert_eq!(root_report.keys().collect::<Vec<_>>(), vec![&root_path]);
        let sibling_report = engine.analyze_document_set(&sibling, Some(&sibling_path), &[&root]);
        let findings = secret_findings(&sibling_report[&sibling_path]);
        assert_eq!(findings.len(), expected);
        if expected == 1 {
            assert_eq!(findings[0].range, reference_range(&edited));
        }
        fixture.assert_private(&sibling_report[&sibling_path]);
    }
}

#[test]
fn dirty_module_buffer_is_not_routed_until_the_analyzed_text_matches() {
    let fixture = Fixture::with_deferred_secret_reference();
    let root_path = fixture.path("main.crn");
    let module_path = fixture.path("component/main.crn");
    let root = fixture.document("main.crn");
    let edited = std::fs::read_to_string(&module_path)
        .unwrap()
        .replace("{ src.comment }", "{ /* 🦀 reader */ src.comment }");
    let module = document(&module_path, edited.clone());
    let engine = engine();
    let dirty = engine.analyze_document_set(&root, Some(&root_path), &[&module]);
    assert!(!dirty.contains_key(&module_path));
    fixture.write("component/main.crn", &edited);
    let saved = engine.analyze_document_set(&root, Some(&root_path), &[&module]);
    let findings = secret_findings(&saved[&module_path]);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].range, reference_range(&edited));
    fixture.assert_private(&saved[&module_path]);
}

#[test]
fn unrelated_open_buffers_do_not_override_directory_checks() {
    let fixture = Fixture::new(true);
    let root_path = fixture.path("main.crn");
    let root = fixture.document("main.crn");
    let engine = engine();
    let baseline = engine.analyze_document_set(&root, Some(&root_path), &[]);
    let other = tempfile::tempdir().unwrap();
    let unrelated = document(&other.path().join("main.crn"), "provider mock {}\n".into());
    let current = engine.analyze_document_set(&root, Some(&root_path), &[&unrelated]);
    assert_eq!(current, baseline);
}

#[test]
fn dirty_root_buffers_share_module_findings_from_the_current_snapshot() {
    let fixture = Fixture::with_deferred_secret_reference();
    let calls = std::fs::read_to_string(fixture.path("main.crn"))
        .unwrap()
        .replacen("provider mock {}\n", "", 1);
    fixture.write("main.crn", "provider mock {}\n");
    fixture.write("calls.crn", &calls);
    let root_path = fixture.path("main.crn");
    let caller_path = fixture.path("calls.crn");
    let module_path = fixture.path("component/main.crn");
    let root = document(&root_path, "provider mock {}\nlet marker = true\n".into());
    let caller = document(&caller_path, format!("\n{calls}"));
    let engine = engine();
    let root_report = engine.analyze_document_set(&root, Some(&root_path), &[&caller]);
    let caller_report = engine.analyze_document_set(&caller, Some(&caller_path), &[&root]);
    assert_eq!(secret_findings(&root_report[&module_path]).len(), 1);
    assert_eq!(root_report[&module_path], caller_report[&module_path]);
    fixture.assert_private(&root_report[&module_path]);
    assert_eq!(std::fs::read_to_string(caller_path).unwrap(), calls);
}

#[test]
fn misplaced_module_arguments_are_owned_by_the_callers_current_buffer() {
    let fixture = Fixture::new(false);
    fixture.write("main.crn", "provider mock {}\n");
    fixture.write(
        "component/main.crn",
        "arguments { value: String }\nlet item = mock.test.resource { name = \"item\" comment = secret(value) }\n",
    );
    let calls = "let component = use { source = \"./component\" }\nlet instance = component { value = \"public\" }\n";
    fixture.write("calls.crn", calls);
    let root_path = fixture.path("main.crn");
    let caller_path = fixture.path("calls.crn");
    let module_path = fixture.path("component/main.crn");
    let root = fixture.document("main.crn");
    let edited = calls.replace("\"public\"", &format!("secret({:?})", fixture.payload));
    let caller = document(&caller_path, edited);
    let engine = engine();
    let root_report = engine.analyze_document_set(&root, Some(&root_path), &[&caller]);
    assert!(secret_findings(&root_report[&root_path]).is_empty());
    assert!(!root_report.contains_key(&caller_path));
    assert!(!root_report.contains_key(&module_path));
    let caller_report = engine.analyze_document_set(&caller, Some(&caller_path), &[&root]);
    let findings = secret_findings(&caller_report[&caller_path]);
    assert_eq!(findings.len(), 1);
    assert_eq!(
        findings[0].code,
        Some(NumberOrString::String("secret-position".into()))
    );
    fixture.assert_private(&caller_report[&caller_path]);
    assert!(
        secret_findings(&engine.analyze(&fixture.document("calls.crn"), Some(&caller_path)))
            .is_empty()
    );
}

#[test]
fn reference_findings_use_the_current_buffer_instead_of_disk() {
    let fixture = Fixture::new(true);
    let path = fixture.path("main.crn");
    let edited = "provider mock {}\n".to_owned()
        + &std::fs::read_to_string(fixture.path("component/main.crn"))
            .unwrap()
            .replace("\"reader\"", "\"🦀reader\"");
    fixture.write("main.crn", &edited.replace("src.comment", "src.name"));
    let engine = engine();
    let diagnostics = engine.analyze(&document(&path, edited.clone()), Some(&path));
    let findings = secret_findings(&diagnostics);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].range, reference_range(&edited));
    fixture.assert_private(&diagnostics);
    assert!(
        secret_findings(&engine.analyze(&fixture.document("main.crn"), Some(&path))).is_empty()
    );
}

#[tokio::test]
async fn publication_routes_module_findings_and_clears_the_last_callers_context() {
    use tower_lsp::lsp_types::{PublishDiagnosticsParams, Url};
    let fixture = Fixture::with_deferred_secret_reference();
    let root_path = fixture.path("main.crn");
    let module_path = fixture.path("component/main.crn");
    let root_uri = Url::from_file_path(&root_path).unwrap();
    let module_uri = Url::from_file_path(&module_path).unwrap();
    let mut client = support::TestClient::with_schemas(fixture.directory.path(), schemas()).await;
    client
        .open_document(
            root_uri.as_str(),
            &std::fs::read_to_string(&root_path).unwrap(),
        )
        .await;
    let mut publications = HashMap::new();
    for _ in 0..2 {
        let notification = client
            ._read_notification(
                "textDocument/publishDiagnostics",
                std::time::Duration::from_secs(5),
            )
            .await
            .unwrap();
        let params: PublishDiagnosticsParams =
            serde_json::from_value(notification["params"].clone()).unwrap();
        publications.insert(params.uri, params.diagnostics);
    }
    assert!(secret_findings(&publications[&root_uri]).is_empty());
    assert_eq!(secret_findings(&publications[&module_uri]).len(), 1);
    fixture.assert_private(&publications[&module_uri]);
    client.close_document(root_uri.as_str()).await;
    let notification = client.wait_for_diagnostics(module_uri.as_str()).await;
    let cleared: PublishDiagnosticsParams =
        serde_json::from_value(notification["params"].clone()).unwrap();
    assert!(cleared.diagnostics.is_empty());
    client.shutdown().await;
}
