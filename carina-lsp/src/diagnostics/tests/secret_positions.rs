//! Executable form of the #4589 case table confirmed 2026-11-22; reject rows fail until the position rule lands.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use carina_provider_mock::{ConfiguredBuiltinMock, MockBehavior, MockScope};
use tower_lsp::lsp_types::DiagnosticSeverity;

use super::{
    DiagnosticEngine, DiagnosticProviderContext, Document, loaded_providers_from_factories,
};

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
    if !accepts {
        // Run 1 retains the existing evaluator. Record its calls to distinguish
        // syntax-only judgement from any earlier parser-side decryption.
        eprintln!(
            "{name}: misplaced-decrypt test decryptor calls = {}",
            decrypt_calls.load(Ordering::SeqCst)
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
