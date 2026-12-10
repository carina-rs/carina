//! Every uncheckable upstream reference owns one error, including expressions.

use super::*;
use carina_provider_mock::{ConfiguredBuiltinMock, MockScope};
use tower_lsp::lsp_types::{DiagnosticSeverity, Position, Range};

#[path = "../../../../carina-cli/tests/support/untypeable_exports.rs"]
mod support;
use support::{Fixture, Kind, OfflineConsumer, SITES};

#[test]
fn upstream_untypeable_exports_locate_each_reference() {
    let mut failures = Vec::new();
    for kind in [Kind::Reexport, Kind::MissingProvider] {
        for (site, source) in SITES {
            let fixture = Fixture::new(kind, source);
            // Keep the fixture alive through sibling-file and upstream reads.
            assert!(fixture.root.path().join("up/exports.crn").exists());
            let provider: Box<dyn ProviderFactory> = match kind {
                Kind::Reexport => Box::new(ConfiguredBuiltinMock::new(
                    Default::default(),
                    MockScope::memory(),
                )),
                Kind::MissingProvider => Box::new(OfflineConsumer(Arc::default())),
            };
            let name = provider.name().to_string();
            let engine =
                DiagnosticEngine::new(loaded_providers_from_factories(vec![provider]), vec![name]);
            let path = fixture.down.join("main.crn");
            let diagnostics = engine.analyze(
                &create_document_at(&fixture.source, path.clone()),
                Some(&path),
            );
            let errors: Vec<_> = diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            let offset = fixture.source.find("up.x").unwrap();
            let prefix = &fixture.source[..offset];
            let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32;
            let column = prefix.rsplit('\n').next().unwrap().len() as u32;
            let expected_range =
                Range::new(Position::new(line, column), Position::new(line, column + 4));
            if errors.len() != 1
                || diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.message.contains("type cannot be checked here"))
                    .count()
                    != 1
                || errors[0].message != kind.message("x")
                || errors[0].range != expected_range
            {
                failures.push(format!("{kind:?} {site}: {diagnostics:#?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
