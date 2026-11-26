//! Executable form of the #4589 authored-position and reference case table.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

use super::{
    AnalyzedDiagnostic, DiagnosticEngine, DiagnosticProviderContext, Document, ProviderContext,
    SchemaRegistry, analyzed_position, create_document_at, loaded_providers_from_factories,
    render_secret_use,
};

#[test]
fn secret_use_positions_reject_invalid_coordinates_and_preserve_utf16() {
    for (line, column) in [(0, 1), (1, 0), (0, 0), (2, 1)] {
        assert_eq!(analyzed_position("text", line, column), None);
    }
    assert_eq!(
        analyzed_position("😀 text", 1, 3),
        Some(Position::new(0, 3))
    );
}

#[test]
fn routed_secret_use_identity_keeps_range_message_and_code() {
    let first = AnalyzedDiagnostic {
        diagnostic: Diagnostic {
            message: "authored secret use".into(),
            code: Some(NumberOrString::String("secret-position".into())),
            severity: Some(DiagnosticSeverity::ERROR),
            ..Default::default()
        },
    };
    assert!(first.same(&first.clone()));
    let mut different = first.clone();
    different.diagnostic.code = Some(NumberOrString::String("secret-reference".into()));
    assert!(!first.same(&different));
    different = first.clone();
    different.diagnostic.range.end.character += 1;
    assert!(!first.same(&different));
    different = first.clone();
    different.diagnostic.message.push_str(" changed");
    assert!(!first.same(&different));
}

#[test]
fn secret_use_ranges_require_their_own_analyzed_source_and_suppress_stale_buffers() {
    let directory = tempfile::tempdir().unwrap();
    let module = directory.path().join("component/main.crn");
    std::fs::create_dir(module.parent().unwrap()).unwrap();
    let root = directory.path().join("main.crn");
    std::fs::write(&root, "").unwrap();
    let source = concat!(
        "let src = mock.Resource { comment = secret(env(\"SOURCE_TEST_TOKEN\")) }\n",
        "mock.Resource { name = \"😀\" comment = src.comment }\n",
    );
    std::fs::write(&module, source).unwrap();
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::new([(
        "SOURCE_TEST_TOKEN".into(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string()
            .into(),
    )]));
    let parsed = carina_core::parser::parse_file(source, &module, &context).unwrap();
    let schemas = SchemaRegistry::new();
    let configuration =
        carina_core::config_loader::load_buffer_configuration(&parsed, &schemas, &context);
    let finding = configuration
        .judged()
        .secret_uses()
        .findings()
        .first()
        .unwrap();
    assert_eq!(finding.code(), "secret-reference");
    let document = create_document_at("", root);
    let doc = document.for_diagnostics().unwrap();
    let sources = carina_core::config_loader::SourceOverrides::single(
        carina_core::paths::ResolvedPath::new(&module).unwrap(),
        source.into(),
    );
    let (owner, original) = render_secret_use(&doc, finding, &[], &sources).unwrap();
    assert_eq!(owner, module);
    let line = source.lines().nth(1).unwrap();
    let start = line[..line.find("src.comment").unwrap()]
        .encode_utf16()
        .count() as u32;
    assert_eq!(
        original.range,
        Range::new(Position::new(1, start), Position::new(1, start + 11))
    );
    assert!(
        render_secret_use(&doc, finding, &[(module.clone(), Arc::from(""))], &sources).is_none()
    );
    std::fs::remove_file(&module).unwrap();
    let pinned = render_secret_use(&doc, finding, &[], &sources).unwrap().1;
    assert_eq!(pinned, original, "ranges must use the analyzed snapshot");
    assert!(
        render_secret_use(
            &doc,
            finding,
            &[],
            &carina_core::config_loader::SourceOverrides::new()
        )
        .is_none()
    );
    std::fs::write(&module, "").unwrap();
    let empty = carina_core::config_loader::SourceOverrides::single(
        carina_core::paths::ResolvedPath::new(&module).unwrap(),
        String::new(),
    );
    assert!(render_secret_use(&doc, finding, &[], &empty).is_none());
}

const SECRET_TOKEN: &str = "PXold9";

// The injection seam is private to diagnostics unit tests. Never send these
// fixtures to the CLI binary, whose decryptor calls real AWS KMS.
fn assert_decrypt_position(name: &str, main: &str, module: bool, accepts: bool) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let mut files = vec!["backend.crn", "providers.crn", "main.crn"];
    std::fs::write(
        root.join("backend.crn"),
        "backend local { path = \"carina.state.json\" }\n",
    )
    .unwrap();
    std::fs::write(root.join("providers.crn"), "provider mock {}\n").unwrap();
    std::fs::write(root.join("main.crn"), main).unwrap();
    if module {
        std::fs::create_dir(root.join("m")).unwrap();
        std::fs::write(
            root.join("m/arguments.crn"),
            "arguments {\n  pw: String\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("m/resources.crn"),
            "mock.test.resource {\n  name = \"dst\"\n  comment = pw\n}\n",
        )
        .unwrap();
        files.extend(["m/arguments.crn", "m/resources.crn"]);
    }

    let providers = loaded_providers_from_factories(vec![Box::new(ConfiguredBuiltinMock::new(
        MockBehavior::default(),
        MockScope::memory(),
    ))]);
    // Detach the runtime hooks so the test setter owns an unshared context.
    let context = providers
        .provider_context()
        .with_runtime(providers.provider_context());
    let mut engine = DiagnosticEngine::new(providers, vec!["mock".into()]);
    engine.provider_context = DiagnosticProviderContext::Loaded(context);
    let decrypt_calls = Arc::new(AtomicUsize::new(0));
    let recorded_calls = Arc::clone(&decrypt_calls);
    engine
        .provider_context
        .set_decryptor_for_test(Arc::new(move |ciphertext, key| {
            recorded_calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(ciphertext, "AQICAHh");
            assert!(key.is_none());
            Ok(SECRET_TOKEN.to_string())
        }));
    let context = Arc::new((*engine.provider_context).clone());
    let mut diagnostics = Vec::new();
    for name in files {
        let path = root.join(name);
        let document = Document::new_with_path(
            std::fs::read_to_string(&path).unwrap(),
            path.clone(),
            Arc::clone(&context),
        );
        diagnostics.extend(
            engine
                .analyze_document_set(&document, Some(&path), &[])
                .into_values()
                .flatten(),
        );
    }
    let rendered = serde_json::to_string(&diagnostics).unwrap();
    assert!(
        !rendered
            .to_ascii_lowercase()
            .contains(&SECRET_TOKEN.to_ascii_lowercase()),
        "LSP diagnostics disclosed the decrypted secret token (case-insensitive)"
    );
    let has_error = diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR));
    assert_eq!(
        has_error, !accepts,
        "LSP must report an Error exactly for reject rows: {rendered}"
    );
    if accepts {
        assert!(
            decrypt_calls.load(Ordering::SeqCst) > 0,
            "valid attribute decrypt must execute"
        );
    }
    if !accepts {
        assert_eq!(
            decrypt_calls.load(Ordering::SeqCst),
            0,
            "{name}: misplaced decrypt must never execute"
        );
    }
}

macro_rules! case {
    ($name:ident, $accepts:literal, $module:literal, $main:literal) => {
        #[test]
        fn $name() {
            assert_decrypt_position(stringify!($name), $main, $module, $accepts);
        }
    };
}

case!(
    decrypt_attr,
    true,
    false,
    "mock.test.resource {\n  name = \"dst\"\n  comment = decrypt(\"AQICAHh\")\n}\n"
);
case!(
    decrypt_let_rhs,
    false,
    false,
    "let pw = decrypt(\"AQICAHh\")\nmock.test.resource {\n  name = \"dst\"\n  comment = pw\n}\n"
);
case!(
    decrypt_module_arg,
    false,
    true,
    "let m = use { source = \"./m\" }\nlet inst = m { pw = decrypt(\"AQICAHh\") }\n"
);
case!(
    nested_secret_decrypt,
    false,
    false,
    "mock.test.resource {\n  name = \"dst\"\n  comment = secret(decrypt(\"AQICAHh\"))\n}\n"
);

case!(
    decrypt_function_default,
    false,
    false,
    "fn f(x = decrypt(\"AQICAHh\")) { x }\nmock.test.resource { name = \"dst\" }\n"
);
case!(
    decrypt_unused_function_body,
    false,
    false,
    "fn f(x) { decrypt(\"AQICAHh\") }\nmock.test.resource { name = \"dst\" }\n"
);
case!(
    decrypt_unused_let,
    false,
    false,
    "let unused = decrypt(\"AQICAHh\")\nmock.test.resource { name = \"dst\" }\n"
);
