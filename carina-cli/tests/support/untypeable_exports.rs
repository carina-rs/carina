//! Offline, directory-scoped fixtures shared by CLI and LSP regressions.

use carina_core::provider::*;
use carina_provider_mock::{ConfiguredBuiltinMock, MockScope};
use std::fs;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

pub const SITES: &[(&str, &str)] = &[
    ("S1", "mock.example.consumer { plain = up.x }\n"),
    (
        "S2",
        "let child = use { source = './child' }\nlet c = child { a = up.x }\n",
    ),
    ("S3", "fn f(v: Int): Int { v }\nexports { y = f(up.x) }\n"),
    ("S4", "exports { y: Int = up.x }\n"),
    ("S5", "mock.example.consumer { plain = \"v-${up.x}\" }\n"),
    (
        "S6",
        "let c = for v in up.x { mock.example.consumer { plain = v } }\n",
    ),
    (
        "S7-left",
        "mock.iam.Role { role_name = 'd' max_session_duration = up.x ?? 1 }\n",
    ),
    (
        "S7-right",
        "mock.iam.Role { role_name = 'd' max_session_duration = 1 ?? up.x }\n",
    ),
    ("S8", "exports { y = up.x }\n"),
    (
        "builtin",
        "mock.example.consumer { plain = join('-', [up.x]) }\n",
    ),
];

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Reexport,
    MissingProvider,
}

impl Kind {
    pub fn message(self, export: &str) -> String {
        match self {
            Self::Reexport => format!(
                "upstream_state 'up': export '{export}' forwards 'base.x' from another upstream_state, so its type cannot be checked here. Declare its type in the upstream, for example '{export}: Int = base.x'."
            ),
            Self::MissingProvider => format!(
                "upstream_state 'up': export '{export}' comes from provider 'mock', which this configuration does not declare, so its type cannot be checked here. Declare its type in the upstream."
            ),
        }
    }
}

pub struct Fixture {
    pub root: tempfile::TempDir,
    pub down: PathBuf,
    pub source: String,
}

impl Fixture {
    pub fn declared_module_argument(argument: &str) -> Self {
        let fixture = Self::new(
            Kind::Reexport,
            &format!(
                "let child = use {{ source = './child' }}\nlet c = child {{ a = {argument} }}\n"
            ),
        );
        fs::write(
            fixture.root.path().join("up/exports.crn"),
            "exports { x: String = 'value' }\n",
        )
        .unwrap();
        fs::write(
            fixture.down.join("child/arguments.crn"),
            "arguments { a: String }\n",
        )
        .unwrap();
        fs::write(
            fixture.down.join("child/main.crn"),
            "mock.example.consumer { plain = a }\n",
        )
        .unwrap();
        fixture
    }

    pub fn new(kind: Kind, source: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let down = root.path().join("down");
        for name in ["base", "up", "down", "down/child"] {
            let directory = root.path().join(name);
            fs::create_dir_all(&directory).unwrap();
            if name != "down/child" {
                fs::write(
                    directory.join("backend.crn"),
                    "backend local { path = 'carina.state.json' }\n",
                )
                .unwrap();
            }
        }
        fs::write(root.path().join("base/providers.crn"), "provider mock {}\n").unwrap();
        fs::write(root.path().join("base/exports.crn"), "exports { x = 5 }\n").unwrap();
        fs::write(root.path().join("up/providers.crn"), "provider mock {}\n").unwrap();
        let (main, exports) = match kind {
            Kind::Reexport => (
                "let base = upstream_state { source = '../base' }\n",
                "exports { x = base.x }\n",
            ),
            Kind::MissingProvider => (
                "let r = mock.test.resource { name = 'n' }\n",
                "exports { x = r.name i = 5 }\n",
            ),
        };
        fs::write(root.path().join("up/main.crn"), main).unwrap();
        fs::write(root.path().join("up/exports.crn"), exports).unwrap();
        let provider = match kind {
            Kind::Reexport => "mock",
            Kind::MissingProvider => "consumer",
        };
        fs::write(
            down.join("providers.crn"),
            format!("provider {provider} {{}}\n"),
        )
        .unwrap();
        fs::write(
            down.join("upstream.crn"),
            "let up = upstream_state { source = '../up' }\n",
        )
        .unwrap();
        let source = source.replace("mock.", &format!("{provider}."));
        fs::write(down.join("main.crn"), &source).unwrap();
        fs::write(down.join("child/arguments.crn"), "arguments { a: Int }\n").unwrap();
        fs::write(
            down.join("child/main.crn"),
            format!("{provider}.iam.Role {{ role_name = 'child' max_session_duration = a }}\n"),
        )
        .unwrap();
        Self { root, down, source }
    }
}

/// The built-in mock under a different owner. No plugin, AWS SDK or network is
/// involved; the consumer catalog deliberately has no provider named `mock`.
pub struct OfflineConsumer(pub Arc<AtomicUsize>);

impl ProviderFactory for OfflineConsumer {
    fn name(&self) -> &str {
        "consumer"
    }
    fn display_name(&self) -> &str {
        "Offline consumer"
    }
    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        carina_provider_mock::builtin_schemas()
    }
    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        carina_provider_mock::builtin_schema_witness()
    }
    fn validate_config(
        &self,
        _: &CanonicalProviderConfigAttributes,
        _: &ProviderValidationInputs,
    ) -> ProviderResult<()> {
        Ok(())
    }
    fn create_provider(
        &self,
        _: &ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let provider = ConfiguredBuiltinMock::new(Default::default(), MockScope::memory())
            .create_provider()
            .into_inner_for_test();
        Box::pin(async move {
            Ok(carina_core::provider::UnboundProvider::new(
                Box::new(provider) as Box<dyn carina_core::provider::Provider>,
            ))
        })
    }
}
