use carina_core::resource::SameContent;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use carina_core::formatter::{self, FormatConfig};
use carina_core::parser::ProviderContext;
use carina_core::paths::PathIdentity;
use carina_core::provider::{self as provider_mod, ProviderFactory};
use carina_core::schema::{CompletionValue, SchemaRegistry};
use carina_provider_resolver::ProviderArtifactFingerprint;
use dashmap::DashMap;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use crate::completion::CompletionProvider;
use crate::diagnostics::DiagnosticEngine;
use crate::document::Document;
use crate::hover::HoverProvider;
use crate::semantic_tokens::{self, SemanticTokensProvider};
use crate::workspace;

/// Calculate the end position (line, character) of a text document.
pub fn document_end_position(text: &str) -> (u32, u32) {
    let end = crate::position::byte_offset_to_position(text, text.len())
        .expect("the end of a string is a UTF-8 boundary");
    (end.line, end.character)
}

/// Schema-dependent providers that are rebuilt when provider configs change.
struct ProviderState {
    diagnostic_engine: DiagnosticEngine,
    completion_provider: CompletionProvider,
    hover_provider: HoverProvider,
    semantic_tokens_provider: SemanticTokensProvider,
    /// Configs and their source directory, retained so a background poller can
    /// re-probe provider installation without re-scanning the workspace.
    configs: Vec<(PathBuf, workspace::DiscoveredProviderConfig)>,
    /// Injected install prober. Kept here so `is_stale()` can recompute the
    /// fingerprint with the same function that built the snapshot.
    prober: Option<ProviderInstallProber>,
    /// Snapshot of the selected artifacts and lock files when this state was
    /// built. Compared against a fresh probe to detect replacements or
    /// `.carina/` deletions the editor's file watcher did not report
    /// (issue #2023 follow-up: VS Code excludes dot-prefixed directories
    /// from its watcher by default).
    install_fingerprint: Vec<(String, ProviderArtifactFingerprint)>,
}

impl ProviderState {
    fn empty(environment: carina_core::EnvironmentSnapshot) -> Self {
        Self::new(vec![], BTreeMap::new(), vec![], None, vec![], environment)
    }

    fn new(
        factories: Vec<Box<dyn ProviderFactory>>,
        mut provider_errors: BTreeMap<String, String>,
        configs: Vec<(PathBuf, workspace::DiscoveredProviderConfig)>,
        prober: Option<ProviderInstallProber>,
        install_fingerprint: Vec<(String, ProviderArtifactFingerprint)>,
        environment: carina_core::EnvironmentSnapshot,
    ) -> Self {
        let use_builtin_mock = carina_provider_mock::uses_builtin_provider(
            configs.iter().map(|(_, config)| config.factory_config()),
            |provider_name| {
                factories
                    .iter()
                    .any(|factory| factory.name() == provider_name)
            },
        );
        let mut provider_names: Vec<String> =
            factories.iter().map(|f| f.name().to_string()).collect();
        let mut known_provider_names = HashSet::new();
        let mut supplemental_schemas = SchemaRegistry::new();
        if use_builtin_mock {
            supplemental_schemas
                .insert_provider_witness(
                    carina_provider_mock::BUILTIN_PROVIDER_NAME,
                    &carina_provider_mock::builtin_schema_witness(),
                )
                .expect("the built-in mock exposes one consistent schema witness");
            provider_names.push(carina_provider_mock::BUILTIN_PROVIDER_NAME.to_string());
            known_provider_names.insert(carina_provider_mock::BUILTIN_PROVIDER_NAME.to_string());
        }
        let region_completions: Vec<CompletionValue> = factories
            .iter()
            .flat_map(|f| f.config_completions().remove("region").unwrap_or_default())
            .collect();
        let factories = Arc::new(factories);
        let loaded_providers = Arc::new(provider_mod::loaded_provider_snapshot_from_factories(
            Arc::clone(&factories),
            supplemental_schemas,
            environment,
        ));
        let schemas = loaded_providers.schemas().schemas_arc();
        let mut diagnostic_engine = DiagnosticEngine::new_with_known_providers(
            loaded_providers,
            provider_names.clone(),
            known_provider_names,
        );
        if use_builtin_mock {
            diagnostic_engine = diagnostic_engine.with_configuration_factory(Box::new(
                carina_provider_mock::ConfiguredBuiltinMock::new(
                    Default::default(),
                    carina_provider_mock::MockScope::memory(),
                ),
            ));
        }
        // Extract custom type names from provider schemas for completion.
        // The structured identities render to their dotted display form
        // (`aws.iam.Role.Arn`, `Ipv4Cidr`), which is also the spelling a
        // user writes in a type annotation.
        let custom_type_names: Vec<String> = provider_mod::collect_custom_type_names(&schemas)
            .iter()
            .map(|id| id.to_string())
            .collect();
        for (_, config) in &configs {
            let provider = config.factory_config().name();
            if config.factory_config().is_default()
                && !provider_names.iter().any(|name| name == provider)
            {
                provider_errors
                    .entry(provider.to_owned())
                    .or_insert_with(|| format!("Provider '{provider}' schemas are unavailable"));
            }
        }
        let mut diagnostic_engine =
            diagnostic_engine.with_provider_errors(provider_errors.into_iter().collect());
        if let Some((directory, _)) = configs.first() {
            diagnostic_engine = diagnostic_engine.with_directory_providers(
                directory.clone(),
                configs
                    .iter()
                    .map(|(_, config)| config.comparison_key().clone())
                    .collect(),
            );
        }
        Self {
            diagnostic_engine,
            completion_provider: CompletionProvider::new(
                Arc::clone(&schemas),
                provider_names,
                region_completions.clone(),
                custom_type_names,
            ),
            semantic_tokens_provider: SemanticTokensProvider::new(&region_completions),
            hover_provider: HoverProvider::new(schemas, region_completions),
            configs,
            prober,
            install_fingerprint,
        }
    }

    fn schema_count(&self) -> usize {
        self.diagnostic_engine.schema_count()
    }

    #[cfg(test)]
    fn schemas(&self) -> &Arc<SchemaRegistry> {
        self.diagnostic_engine.schemas()
    }

    /// True when a fresh probe of the configured providers no longer matches
    /// the fingerprint captured at build time.
    fn is_stale(&self) -> bool {
        let Some(prober) = self.prober.as_ref() else {
            return false;
        };
        probe_install_fingerprint(prober, &self.configs) != self.install_fingerprint
    }
}

/// Captures cheap metadata for a config's selected artifact and lock file.
/// Injected from `main.rs` so the poller and factory builder share resolver
/// path-selection behavior.
pub type ProviderInstallProber = Arc<
    dyn Fn(&Path, &carina_core::parser::ProviderLoadingConfig) -> ProviderArtifactFingerprint
        + Send
        + Sync,
>;

/// Compute `(provider_name, metadata)` pairs for discovered configs.
/// Ordered to match the input so equality comparisons are stable.
fn probe_install_fingerprint(
    prober: &ProviderInstallProber,
    configs: &[(PathBuf, workspace::DiscoveredProviderConfig)],
) -> Vec<(String, ProviderArtifactFingerprint)> {
    configs
        .iter()
        .map(|(dir, cfg)| {
            let cfg = cfg.factory_config();
            (cfg.name().to_owned(), prober(dir, cfg))
        })
        .collect()
}

/// How often the background poller checks for `.carina/` drift. Short enough
/// that replacing an install feels interactive (~seconds), long enough that
/// the poll cost — selected-artifact and lock-file metadata — is negligible.
const PROVIDER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Per-directory provider states keyed by configuration directory.
pub struct ProviderStates {
    discovery_scope: workspace::DiscoveryScope,
    environment: carina_core::EnvironmentSnapshot,
    /// Directory → ProviderState. Each directory with provider declarations
    /// gets its own state with its own schemas.
    by_dir: HashMap<PathIdentity, ProviderState>,
    /// Reverse import map: module directory → sorted set of caller directories.
    /// Used to resolve providers for module files that don't declare their own.
    import_map: workspace::ModuleImportMap,
    /// Fallback state for files that don't belong to any config directory.
    empty: ProviderState,
}

impl ProviderStates {
    #[cfg(feature = "test-utils")]
    pub fn with_replay_discovery(mut self, scope: workspace::DiscoveryScope) -> Self {
        self.discovery_scope = scope;
        self
    }

    pub fn new(environment: carina_core::EnvironmentSnapshot) -> Self {
        Self {
            discovery_scope: workspace::DiscoveryScope::default(),
            by_dir: HashMap::new(),
            import_map: HashMap::new(),
            empty: ProviderState::empty(environment.clone()),
            environment,
        }
    }

    /// Find the ProviderState for a given file path.
    ///
    /// 1. Walk up the directory tree to find the nearest config directory
    /// 2. If not found, check if the file's directory is imported by a caller
    ///    and use the caller's ProviderState
    fn state_for_path(&self, file_path: &Path) -> &ProviderState {
        // Start from file_path itself (which is the file's parent directory),
        // not file_path.parent() — the config dir might be the directory itself.
        let mut dir = Some(file_path);
        while let Some(d) = dir {
            if let Some(state) = self.by_dir.get(&PathIdentity::new(d)) {
                return state;
            }
            dir = d.parent();
        }

        // Check import map for module files
        let canonical = PathIdentity::new(file_path);
        if let Some(callers) = self.import_map.get(&canonical) {
            for caller_dir in callers {
                for identity in caller_dir.ancestors() {
                    if let Some(state) = self.by_dir.get(&identity) {
                        return state;
                    }
                }
            }
        }

        &self.empty
    }
}

/// Result of building provider factories: loaded factories, per-provider
/// error messages, and the `(name, metadata)` observations the builder
/// made. The fingerprint is returned here (rather than recomputed) so the
/// stored factories and the drift-poll baseline describe the exact same
/// filesystem snapshot — any later divergence is a real change, not a
/// TOCTOU artifact or a file://-vs-`.carina/` mismatch.
pub type FactoryBuildResult = (
    Vec<Box<dyn ProviderFactory>>,
    BTreeMap<String, String>, // provider name -> error reason
    Vec<(String, ProviderArtifactFingerprint)>, // install fingerprint
);

/// Function type for building provider factories from configs with their source directories.
/// Each tuple is (source_directory, provider_config). The source directory is where the
/// `.crn` file defining the provider was found, used for installing providers in the
/// correct location rather than at the workspace root.
pub type FactoryBuilder = Arc<
    dyn Fn(&[(PathBuf, carina_core::parser::ProviderLoadingConfig)]) -> FactoryBuildResult
        + Send
        + Sync,
>;

pub struct Backend {
    client: Client,
    documents: Arc<DashMap<Url, Document>>,
    providers: Arc<tokio::sync::RwLock<ProviderStates>>,
    published_documents: Arc<DiagnosticPublisher>,
    provider_context: Arc<ProviderContext>,
    workspace_root: Arc<tokio::sync::OnceCell<Option<PathBuf>>>,
    factory_builder: Option<FactoryBuilder>,
    install_prober: Option<ProviderInstallProber>,
    /// Set once `initialized` spawns the background `.carina/` drift poller,
    /// to keep it from double-spawning on clients that re-send `initialized`.
    poller_spawned: std::sync::atomic::AtomicBool,
}

impl Backend {
    pub fn new(
        client: Client,
        provider_context: ProviderContext,
        factory_builder: Option<FactoryBuilder>,
    ) -> Self {
        Self::with_install_prober(client, provider_context, factory_builder, None)
    }

    /// Construct a backend with a custom install prober. `main.rs` injects the
    /// shared `carina_provider_resolver::provider_artifact_fingerprint` so the
    /// factory snapshot and background poll use the same probe.
    pub fn with_install_prober(
        client: Client,
        provider_context: ProviderContext,
        factory_builder: Option<FactoryBuilder>,
        install_prober: Option<ProviderInstallProber>,
    ) -> Self {
        let provider_context = Arc::new(provider_context);

        Self {
            client,
            documents: Arc::new(DashMap::new()),
            published_documents: Arc::default(),
            providers: Arc::new(tokio::sync::RwLock::new(ProviderStates::new(
                provider_context.environment.clone(),
            ))),
            provider_context,
            workspace_root: Arc::new(tokio::sync::OnceCell::new()),
            factory_builder,
            install_prober,
            poller_spawned: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Returns the workspace root path, if available.
    pub fn workspace_root(&self) -> Option<&PathBuf> {
        self.workspace_root.get().and_then(|opt| opt.as_ref())
    }

    async fn update_diagnostics(&self, uri: Url) {
        publish_diagnostics_for(
            &self.client,
            &self.documents,
            &self.providers,
            &self.published_documents,
            Some(&uri),
        )
        .await;
    }

    /// Spawn a background task that polls the on-disk install state for
    /// every loaded provider and triggers a reload when it diverges from the
    /// snapshot the LSP built from. This closes the gap that
    /// `workspace/didChangeWatchedFiles` leaves when the client excludes
    /// dot-prefixed directories like `.carina/` from its file watcher (the
    /// default in VS Code): deleting `.carina/` fires no event, so the
    /// factory stays live and the `not installed` diagnostic never returns.
    ///
    /// Called once from `initialized`. Subsequent calls are no-ops.
    fn spawn_provider_drift_poller(&self) {
        use std::sync::atomic::Ordering;
        if self.poller_spawned.swap(true, Ordering::AcqRel) {
            return;
        }
        let providers = Arc::clone(&self.providers);
        let documents = Arc::clone(&self.documents);
        let published_documents = Arc::clone(&self.published_documents);
        let workspace_root = Arc::clone(&self.workspace_root);
        let factory_builder = self.factory_builder.as_ref().map(Arc::clone);
        let install_prober = self.install_prober.as_ref().map(Arc::clone);
        let client = self.client.clone();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PROVIDER_POLL_INTERVAL);
            // Skip the initial tick — `initialize` already loaded schemas.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let any_stale = {
                    let guard = providers.read().await;
                    guard.by_dir.values().any(|s| s.is_stale())
                };
                if any_stale {
                    load_schemas_impl(
                        &client,
                        workspace_root.as_ref(),
                        factory_builder.as_ref(),
                        install_prober.as_ref(),
                        providers.as_ref(),
                        documents.as_ref(),
                        published_documents.as_ref(),
                    )
                    .await;
                }
            }
        });
    }

    /// Load or reload provider schemas from workspace .crn files.
    async fn load_schemas(&self) {
        load_schemas_impl(
            &self.client,
            self.workspace_root.as_ref(),
            self.factory_builder.as_ref(),
            self.install_prober.as_ref(),
            self.providers.as_ref(),
            self.documents.as_ref(),
            self.published_documents.as_ref(),
        )
        .await;
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let root = params
            .root_uri
            .as_ref()
            .and_then(|uri| uri.to_file_path().ok())
            .or_else(|| {
                params
                    .workspace_folders
                    .as_ref()
                    .and_then(|folders| folders.first())
                    .and_then(|f| f.uri.to_file_path().ok())
            });
        let _ = self.workspace_root.set(root);

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                        ..Default::default()
                    },
                )),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![
                        ".".to_string(),
                        "=".to_string(),
                        " ".to_string(),
                        // `/` re-triggers path completion inside `use { source = '...' }`
                        // so typing `../` fetches the parent dir's entries without
                        // requiring a manual Ctrl-Space. Harmless outside import paths:
                        // other contexts return nothing for a bare `/`.
                        "/".to_string(),
                        // `{` opens an interpolation expression (`${`) inside a
                        // double-quoted string. Without it the editor never asks the
                        // server for completion at the empty interpolation position,
                        // so in-scope binding names (`orgs`, `bucket`, …) wouldn't
                        // surface until the user typed an identifier char or hit
                        // Ctrl-Space manually.
                        "{".to_string(),
                    ]),
                    ..Default::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            legend: semantic_tokens::legend(),
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                            range: None,
                            work_done_progress_options: Default::default(),
                        },
                    ),
                ),
                document_formatting_provider: Some(OneOf::Left(true)),
                // Declare `code_action_kinds` explicitly so editors that
                // gate on `only` (`CodeActionContext.only`) can avoid
                // probing this server for kinds it never emits. Carina
                // only ships QUICKFIX actions for #2309 today; add more
                // kinds here when other features start emitting actions.
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                        resolve_provider: None,
                        work_done_progress_options: Default::default(),
                    },
                )),
                ..Default::default()
            },
            ..Default::default()
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        // Register file watchers for .crn files, provider WASMs, and lock files
        let registration = Registration {
            id: "crn-watcher".to_string(),
            method: "workspace/didChangeWatchedFiles".to_string(),
            register_options: Some(
                serde_json::to_value(DidChangeWatchedFilesRegistrationOptions {
                    watchers: vec![
                        FileSystemWatcher {
                            glob_pattern: GlobPattern::String("**/*.crn".to_string()),
                            kind: Some(WatchKind::all()),
                        },
                        FileSystemWatcher {
                            glob_pattern: GlobPattern::String(
                                "**/.carina/providers/**/*.wasm".to_string(),
                            ),
                            kind: Some(WatchKind::all()),
                        },
                        FileSystemWatcher {
                            glob_pattern: GlobPattern::String(
                                "**/carina-providers.lock".to_string(),
                            ),
                            kind: Some(WatchKind::all()),
                        },
                    ],
                })
                .unwrap(),
            ),
        };
        let _ = self.client.register_capability(vec![registration]).await;

        self.client
            .log_message(MessageType::INFO, "Carina LSP server initialized")
            .await;

        // Load provider schemas asynchronously (doesn't block the event loop)
        self.load_schemas().await;

        // Start polling for `.carina/` drift so a user deleting it mid-session
        // is noticed without any editor interaction.
        self.spawn_provider_drift_poller();
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let Ok(source_file) = uri.to_file_path() else {
            self.client
                .log_message(
                    MessageType::WARNING,
                    format!("Cannot analyze non-file document URI: {uri}"),
                )
                .await;
            return;
        };
        let doc = Document::new_with_path(
            params.text_document.text,
            source_file,
            Arc::clone(&self.provider_context),
        );
        self.documents.insert(uri.clone(), doc);
        self.update_diagnostics(uri).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let version = params.text_document.version;
        if let Some(mut doc) = self.documents.get_mut(&uri) {
            // Skip stale changes (older version than current)
            if version <= doc.version() {
                return;
            }
            for change in params.content_changes {
                doc.apply_change(change);
            }
            doc.set_version(version);
        }
        self.update_diagnostics(uri).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.documents.remove(&params.text_document.uri);
        self.update_diagnostics(params.text_document.uri).await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        self.update_diagnostics(params.text_document.uri).await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        if should_reload_providers(&params.changes) {
            self.load_schemas().await;
        }
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;

        if let Some(doc) = self.documents.get(uri) {
            let base_path = uri
                .to_file_path()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()));

            let providers = self.providers.read().await;
            let state = base_path
                .as_ref()
                .map(|p| providers.state_for_path(p))
                .unwrap_or(&providers.empty);
            let completions = state.completion_provider.complete(
                &doc,
                position,
                base_path.as_deref(),
                &state
                    .diagnostic_engine
                    .catalog_for_document(&doc, uri.to_file_path().ok().as_deref()),
            );
            return Ok(Some(CompletionResponse::Array(completions)));
        }
        Ok(None)
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        if let Some(doc) = self.documents.get(uri) {
            let base_path = uri
                .to_file_path()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()));
            let current_file_name: Option<String> = uri
                .to_file_path()
                .ok()
                .and_then(|p| p.file_name().and_then(|n| n.to_str().map(String::from)));
            let providers = self.providers.read().await;
            let state = base_path
                .as_ref()
                .map(|p| providers.state_for_path(p))
                .unwrap_or(&providers.empty);
            return Ok(state.hover_provider.hover_with_context(
                &doc,
                position,
                base_path.as_deref(),
                current_file_name.as_deref(),
            ));
        }
        Ok(None)
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let uri = &params.text_document.uri;

        if let Some(doc) = self.documents.get(uri) {
            let base_path = uri
                .to_file_path()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()));
            let providers = self.providers.read().await;
            let state = base_path
                .as_ref()
                .map(|p| providers.state_for_path(p))
                .unwrap_or(&providers.empty);
            let tokens = state.semantic_tokens_provider.tokenize(&doc.text());
            return Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
                result_id: None,
                data: tokens,
            })));
        }
        Ok(None)
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = &params.text_document.uri;

        if let Some(doc) = self.documents.get(uri) {
            let text = doc.text();
            let config = FormatConfig::default();

            match formatter::format(&text, &config) {
                Ok(formatted) => {
                    if formatted == text {
                        return Ok(None);
                    }

                    let (last_line, last_char) = document_end_position(&text);

                    let edit = TextEdit {
                        range: Range {
                            start: Position {
                                line: 0,
                                character: 0,
                            },
                            end: Position {
                                line: last_line,
                                character: last_char,
                            },
                        },
                        new_text: formatted,
                    };

                    return Ok(Some(vec![edit]));
                }
                Err(_) => {
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        // The handler is purely diagnostic-driven: the editor passes the
        // diagnostics it currently shows in `params.context.diagnostics`,
        // each one carrying its `Diagnostic.data` payload unchanged. We
        // read the structured `EnumDiagnosticData` off matching
        // diagnostics and emit one `CodeAction` per remaining candidate.
        // Diagnostics without an enum payload (or from other features)
        // produce no actions here.
        let uri = &params.text_document.uri;
        let mut actions: Vec<CodeActionOrCommand> = Vec::new();
        for diag in &params.context.diagnostics {
            for action in crate::code_action::code_actions_for_diagnostic(uri, diag) {
                actions.push(CodeActionOrCommand::CodeAction(action));
            }
        }
        if actions.is_empty() {
            Ok(None)
        } else {
            Ok(Some(actions))
        }
    }
}

/// Cached contributions are owned by the document analysis that produced them.
/// The update gate orders notifications; the state lock never covers analysis
/// or client I/O.
#[derive(Default)]
struct DiagnosticPublisher {
    update: tokio::sync::Mutex<()>,
    state: std::sync::Mutex<BTreeMap<Url, crate::diagnostics::DocumentDiagnostics>>,
}

async fn publish_diagnostics_for(
    client: &Client,
    documents: &DashMap<Url, Document>,
    providers: &tokio::sync::RwLock<ProviderStates>,
    published_documents: &DiagnosticPublisher,
    changed: Option<&Url>,
) {
    let _update = published_documents.update.lock().await;
    let open_uris = documents
        .iter()
        .map(|entry| entry.key().clone())
        .collect::<BTreeSet<_>>();
    let targets = {
        let state = published_documents.state.lock().unwrap();
        match changed
            .and_then(|uri| uri.to_file_path().ok())
            .and_then(|path| path.parent().map(PathIdentity::new))
        {
            Some(directory) => {
                let mut affected = BTreeSet::from([directory.clone()]);
                for (uri, result) in state.iter() {
                    if result.imported_directories.contains(&directory)
                        && let Some(root) = uri
                            .to_file_path()
                            .ok()
                            .and_then(|path| path.parent().map(PathIdentity::new))
                    {
                        affected.insert(root);
                    }
                }
                open_uris
                    .iter()
                    .filter(|uri| {
                        uri.to_file_path()
                            .ok()
                            .and_then(|path| path.parent().map(PathIdentity::new))
                            .is_some_and(|directory| affected.contains(&directory))
                    })
                    .cloned()
                    .collect::<BTreeSet<_>>()
            }
            // Provider/schema reloads explicitly invalidate every analysis.
            None if changed.is_none() => open_uris.clone(),
            None => BTreeSet::new(),
        }
    };
    let open_sources = open_uris
        .iter()
        .filter_map(|uri| documents.get(uri))
        .map(|entry| (entry.source_file().to_path_buf(), entry.source_snapshot()))
        .collect::<Vec<_>>();
    let guard = providers.read().await;
    let mut results = Vec::new();
    for uri in &targets {
        let Some(entry) = documents.get(uri) else {
            continue;
        };
        let path = uri.to_file_path().ok();
        let state = path
            .as_deref()
            .and_then(Path::parent)
            .map(|path| guard.state_for_path(path))
            .unwrap_or(&guard.empty);
        results.push((
            uri.clone(),
            state.diagnostic_engine.analyze_document_snapshot(
                &entry,
                path.as_deref(),
                &open_sources,
            ),
        ));
    }
    drop(guard);
    let report = {
        let mut state = published_documents.state.lock().unwrap();
        let mut touched = BTreeSet::new();
        let paths = |result: &crate::diagnostics::DocumentDiagnostics| {
            result
                .documents
                .keys()
                .filter_map(|path| Url::from_file_path(path).ok())
                .collect::<Vec<_>>()
        };
        state.retain(|uri, result| {
            if open_uris.contains(uri) {
                true
            } else {
                touched.extend(paths(result));
                touched.insert(uri.clone());
                false
            }
        });
        for (uri, result) in results {
            touched.extend(paths(&result));
            if let Some(previous) = state.insert(uri, result) {
                touched.extend(paths(&previous));
            }
        }
        if let Some(uri) = changed {
            touched.insert(uri.clone());
        }
        let mut report = touched
            .iter()
            .map(|uri| (uri.clone(), Vec::new()))
            .collect::<BTreeMap<_, _>>();
        for result in state.values() {
            for (file, diagnostics) in &result.documents {
                let Ok(uri) = Url::from_file_path(file) else {
                    continue;
                };
                let Some(combined) = report.get_mut(&uri) else {
                    continue;
                };
                for diagnostic in diagnostics {
                    if !combined.iter().any(|existing| {
                        crate::diagnostics::AnalyzedDiagnostic::same(existing, diagnostic)
                    }) {
                        combined.push(diagnostic.clone());
                    }
                }
            }
        }
        report
    };
    for (uri, diagnostics) in report {
        client
            .publish_diagnostics(
                uri,
                diagnostics
                    .into_iter()
                    .map(|finding| finding.diagnostic)
                    .collect(),
                None,
            )
            .await;
    }
}

/// Workspace-wide schema load/reload. Free function so the drift poller can
/// invoke it without holding `&Backend`.
async fn load_schemas_impl(
    client: &Client,
    workspace_root: &tokio::sync::OnceCell<Option<PathBuf>>,
    factory_builder: Option<&FactoryBuilder>,
    install_prober: Option<&ProviderInstallProber>,
    providers: &tokio::sync::RwLock<ProviderStates>,
    documents: &DashMap<Url, Document>,
    published_documents: &DiagnosticPublisher,
) {
    let Some(Some(root)) = workspace_root.get() else {
        return;
    };
    let workspace_root = root.clone();

    let Some(factory_builder) = factory_builder else {
        return;
    };

    let result =
        reload_provider_states(&workspace_root, factory_builder, install_prober, providers).await;
    for warning in result.warnings {
        client
            .log_message(
                MessageType::WARNING,
                format!(
                    "Provider '{}' not loaded in {}: {}",
                    warning.provider,
                    warning.directory.display(),
                    warning.reason,
                ),
            )
            .await;
    }
    // Empty discovery historically installs its fallback without an INFO log.
    if result.reloaded && result.directories > 0 {
        client
            .log_message(
                MessageType::INFO,
                format!(
                    "Loaded providers for {} directory(s), {} resource type schema(s) total",
                    result.directories, result.schemas,
                ),
            )
            .await;
    }
    if result.reloaded || result.import_map_changed {
        publish_diagnostics_for(client, documents, providers, published_documents, None).await;
    }
}

/// Analyze one opened document using the same nearest-directory/import-map
/// selection as publication. Only this document supplies a buffer override.
pub fn analyze_document(
    states: &ProviderStates,
    document: &Document,
    current_file_path: Option<&Path>,
) -> Vec<Diagnostic> {
    analyze_document_with_open_sources(states, document, current_file_path, &[])
}

fn analyze_document_with_open_sources(
    states: &ProviderStates,
    document: &Document,
    current_file_path: Option<&Path>,
    open_sources: &[(PathBuf, Arc<str>)],
) -> Vec<Diagnostic> {
    let state = current_file_path
        .and_then(Path::parent)
        .map(|path| states.state_for_path(path))
        .unwrap_or(&states.empty);
    state
        .diagnostic_engine
        .analyze_with_open_sources(document, current_file_path, open_sources)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProviderLoadWarning {
    pub directory: PathBuf,
    pub provider: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct ProviderReload {
    pub warnings: Vec<ProviderLoadWarning>,
    pub directories: usize,
    pub schemas: usize,
    pub reloaded: bool,
    pub import_map_changed: bool,
}

/// Discover, reuse/build, and install workspace provider states without a
/// transport. The drain and installation locks match the server's reload path.
pub async fn reload_provider_states(
    workspace_root: &Path,
    factory_builder: &FactoryBuilder,
    install_prober: Option<&ProviderInstallProber>,
    providers: &tokio::sync::RwLock<ProviderStates>,
) -> ProviderReload {
    let mut warnings = Vec::new();
    let (environment, scope) = {
        let states = providers.read().await;
        (states.environment.clone(), states.discovery_scope.clone())
    };
    let mut dir_providers = BTreeMap::new();
    #[allow(clippy::iter_over_hash_type)]
    // keyed rebuild: canonical groups select the minimum display path from unique discovery keys
    for (dir, configs) in
        workspace::discover_providers_in_scope(workspace_root, &environment, &scope)
    {
        let entry = dir_providers
            .entry(PathIdentity::new(&dir))
            .or_insert_with(|| (dir.clone(), configs.clone()));
        // Discovery visits aliases separately; retain one stable display spelling.
        if dir < entry.0 {
            *entry = (dir, configs);
        }
    }
    let import_map = workspace::discover_imports_in_scope(workspace_root, &environment, &scope);

    // Drain the current states up-front so matching per-dir entries can
    // be reused without re-running the factory builder. Anything left in
    // `old_states` at the end is dropped (e.g. a directory whose
    // provider block was deleted in this save). Reusing factories is the
    // fix for the RSS-grows-per-save pathology in #2136: every `.crn`
    // save fires this code, but the only work that must actually happen
    // is re-parsing when the provider configuration changed.
    let (mut old_states, old_import_map) = {
        let mut guard = providers.write().await;
        (
            std::mem::take(&mut guard.by_dir),
            std::mem::take(&mut guard.import_map),
        )
    };

    let mut by_dir = HashMap::new();
    let mut total_schemas = 0;
    // Track whether any dir was freshly rebuilt (or whether the set of
    // known dirs changed). When every dir was reused and the import map
    // hasn't changed either, the whole load is a no-op and we can skip
    // the per-document diagnostic re-publish — that is the hot path for
    // the `.crn`-save → save-save-save loop in #2136.
    let mut any_work = false;

    for (identity, (dir, configs)) in dir_providers {
        let dir_configs: Vec<(PathBuf, workspace::DiscoveredProviderConfig)> =
            configs.iter().map(|c| (dir.clone(), c.clone())).collect();

        // Reuse the existing state when its cached configs are still the
        // current truth. Skips the WASM parse and all downstream schema /
        // completion / diagnostic scaffolding.
        if let Some(existing) = old_states.remove(&identity)
            && configs_match(&existing.configs, &dir_configs)
        {
            total_schemas += existing.schema_count();
            by_dir.insert(identity, existing);
            continue;
        }

        any_work = true;
        let (dir_factories, dir_errors, dir_fingerprint) = tokio::task::spawn_blocking({
            let configs = dir_configs
                .iter()
                .map(|(dir, config)| (dir.clone(), config.factory_config().clone()))
                .collect::<Vec<_>>();
            let builder = Arc::clone(factory_builder);
            move || builder(&configs)
        })
        .await
        .unwrap_or_default();

        warnings.extend(dir_errors.iter().map(|(name, reason)| ProviderLoadWarning {
            directory: dir.clone(),
            provider: name.clone(),
            reason: reason.clone(),
        }));

        let state = ProviderState::new(
            dir_factories,
            dir_errors,
            dir_configs,
            install_prober.cloned(),
            dir_fingerprint,
            environment.clone(),
        );
        total_schemas += state.schema_count();
        by_dir.insert(identity, state);
    }

    // `old_states` was drained by `remove()` above; anything left is a
    // directory whose provider block was deleted, which counts as work
    // too (downstream diagnostics depend on it being gone).
    any_work |= !old_states.is_empty();
    // Import map changes don't affect factories but do shift which
    // `ProviderState` applies to module files; republish diagnostics in
    // that case even when factories were all reused.
    let import_map_changed = old_import_map != import_map;
    let dir_count = by_dir.len();
    {
        let mut states = providers.write().await;
        // Reload only the provider data. Environment and discovery scope stay
        // attached to the workspace even when no provider directories remain.
        states.by_dir = by_dir;
        states.import_map = import_map;
    }

    warnings.sort_by(|a, b| (&a.directory, &a.provider).cmp(&(&b.directory, &b.provider)));
    ProviderReload {
        warnings,
        directories: dir_count,
        schemas: total_schemas,
        reloaded: any_work,
        import_map_changed,
    }
}

/// True when the two config lists describe the same set of providers
/// per directory, including parser-stage attribute values and default tags.
/// [`load_schemas_impl`] uses the retained discovery key, not the filtered
/// factory config, so a mid-edit placeholder still invalidates the cache.
/// `VersionConstraint` compares its raw DSL form, so two configs parsed from
/// the same source text compare equal even when their internal
/// `semver::VersionReq` representation differs.
fn configs_match(
    a: &[(PathBuf, workspace::DiscoveredProviderConfig)],
    b: &[(PathBuf, workspace::DiscoveredProviderConfig)],
) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((a_dir, a_config), (b_dir, b_config))| {
                PathIdentity::new(a_dir) == PathIdentity::new(b_dir)
                    && a_config
                        .comparison_key()
                        .same_content(b_config.comparison_key())
            })
}

/// Decide whether a batch of watched-file events requires rebuilding provider
/// factories. Split out so it can be unit tested without an LSP client.
fn should_reload_providers(changes: &[FileEvent]) -> bool {
    changes.iter().any(should_reload_for_event)
}

fn should_reload_for_event(event: &FileEvent) -> bool {
    let uri = event.uri.as_str();

    // A provider binary, its lock file, or any `.crn` file changing — create,
    // change, or delete — triggers a reload. Gating `.crn` changes on "file
    // currently declares a provider block" misses the removal case: editing a
    // file to delete its `provider NAME {}` block silently keeps the stale
    // factory live, because the post-save content no longer matches.
    // `didChangeWatchedFiles` fires on save / delete (not on `did_change`
    // keystrokes), so an unconditional reload cost is bounded and matches the
    // existing wasm / lock-file behavior.
    uri.ends_with(".wasm") || uri.ends_with("carina-providers.lock") || uri.ends_with(".crn")
}

#[cfg(test)]
#[path = "backend/tests/prefix_publication.rs"]
mod prefix_publication_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use carina_core::provider::{BoxFuture, ProviderResult};
    use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, StructField};

    #[tokio::test]
    async fn formatting_block_comment_fixture_matches_core_formatter() {
        assert_formatting_fixture("block-comments").await;
    }

    #[tokio::test]
    async fn formatting_trailing_comment_fixture_matches_core_formatter() {
        assert_formatting_fixture("trailing-comments").await;
    }

    async fn assert_formatting_fixture(name: &str) {
        let (service, socket) = tower_lsp::LspService::new(|client| {
            Backend::new(
                client,
                ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                None,
            )
        });
        drop(socket);
        let backend = service.inner();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../carina-core/tests/fixtures/fmt_smoke")
            .join(name);
        for file in [
            "main.crn",
            "exports.crn",
            "providers.crn",
            "backend.crn",
            "module/arguments.crn",
            "module/attributes.crn",
        ] {
            let canonical = std::fs::read_to_string(root.join(file)).unwrap();
            let messy = canonical
                .lines()
                .map(|line| {
                    line.trim_start()
                        .replace(" = ", "=")
                        .replace("  #", " #")
                        .replace("  //", " //")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let uri = Url::from_file_path(root.join(file)).unwrap();
            backend.documents.insert(
                uri.clone(),
                crate::document::Document::new(
                    messy.clone(),
                    Arc::new(ProviderContext::new(
                        carina_core::EnvironmentSnapshot::empty(),
                    )),
                ),
            );
            let params = || DocumentFormattingParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            };
            let edits = backend.formatting(params()).await.unwrap().unwrap();
            assert_eq!(edits.len(), 1);
            assert_eq!(
                edits[0].new_text,
                formatter::format(&messy, &FormatConfig::default()).unwrap()
            );
            assert_eq!(edits[0].new_text, canonical, "fixture: {file}");
            assert_eq!(edits[0].range.start, Position::new(0, 0));
            let (line, character) = document_end_position(&messy);
            assert_eq!(edits[0].range.end, Position::new(line, character));
            backend.documents.insert(
                uri.clone(),
                crate::document::Document::new(
                    canonical,
                    Arc::new(ProviderContext::new(
                        carina_core::EnvironmentSnapshot::empty(),
                    )),
                ),
            );
            assert!(backend.formatting(params()).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn changes_reanalyse_only_the_directory_and_its_last_module_importers_including_close() {
        let fixture = tempfile::tempdir().unwrap();
        for directory in ["caller", "module", "unrelated"] {
            std::fs::create_dir(fixture.path().join(directory)).unwrap();
        }
        let files = [
            (
                "caller/main.crn",
                "let child = use { source = '../module' }\nlet instance = child {}\n",
            ),
            ("caller/providers.crn", "provider mock {}\n"),
            (
                "module/main.crn",
                "arguments { value: String = 'public' }\nattributes { result: String = value }\n",
            ),
            ("unrelated/main.crn", "provider mock {}\n"),
        ];
        for (file, text) in files {
            std::fs::write(fixture.path().join(file), text).unwrap();
        }
        let (service, socket) = tower_lsp::LspService::new(|client| {
            Backend::new(
                client,
                ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                None,
            )
        });
        drop(socket);
        let backend = service.inner();
        for (file, text) in files {
            backend
                .did_open(DidOpenTextDocumentParams {
                    text_document: TextDocumentItem::new(
                        Url::from_file_path(fixture.path().join(file)).unwrap(),
                        "carina".into(),
                        0,
                        text.into(),
                    ),
                })
                .await;
        }
        let take = || {
            crate::diagnostics::ANALYZED_DOCUMENTS.with(|paths| {
                std::mem::take(&mut *paths.borrow_mut())
                    .into_iter()
                    .collect::<BTreeSet<_>>()
            })
        };
        take();
        let module_uri = Url::from_file_path(fixture.path().join("module/main.crn")).unwrap();
        backend.update_diagnostics(module_uri.clone()).await;
        let expected = files[..3]
            .iter()
            .map(|(file, _)| fixture.path().join(file))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            take(),
            expected,
            "unrelated open directories must not be analyzed"
        );
        backend
            .did_save(DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier::new(module_uri.clone()),
                text: None,
            })
            .await;
        assert_eq!(
            take(),
            expected,
            "saving uses the same cached import dependencies"
        );
        backend
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier::new(module_uri.clone()),
            })
            .await;
        assert_eq!(
            take(),
            files[..2]
                .iter()
                .map(|(file, _)| fixture.path().join(file))
                .collect()
        );
        let caller_uri = Url::from_file_path(fixture.path().join("caller/main.crn")).unwrap();
        std::fs::write(
            fixture.path().join("caller/main.crn"),
            "let local = 'public'\n",
        )
        .unwrap();
        backend
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier::new(caller_uri, 1),
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "let local = 'public'\n".into(),
                }],
            })
            .await;
        assert_eq!(
            take(),
            files[..2]
                .iter()
                .map(|(file, _)| fixture.path().join(file))
                .collect()
        );
        backend.update_diagnostics(module_uri).await;
        assert!(
            take().is_empty(),
            "removing an import must remove the cached dependency"
        );
        backend
            .update_diagnostics(Url::parse("untitled:closed").unwrap())
            .await;
        assert!(
            take().is_empty(),
            "a non-file notification must not trigger a full sweep"
        );
    }

    struct BlockSchemaFactory {
        block_name: &'static str,
    }

    impl ProviderFactory for BlockSchemaFactory {
        fn name(&self) -> &str {
            "mock"
        }

        fn display_name(&self) -> &str {
            "Mock"
        }

        fn validate_config(
            &self,
            _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
            _session: &carina_core::provider::ProviderValidationInputs,
        ) -> carina_core::provider::ProviderResult<()> {
            Ok(())
        }

        fn create_provider(
            &self,
            _config: &carina_core::provider::ProviderSession,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
            Box::pin(async { unreachable!("caller-selection tests do not instantiate providers") })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            let rules = AttributeType::list(AttributeType::struct_(
                "Rule",
                vec![StructField::optional("action", AttributeType::string()).build()],
            ));
            vec![
                ResourceSchema::new("test.resource")
                    .attribute(
                        AttributeSchema::optional("rules", rules)
                            .with_block_name(self.block_name)
                            .build(),
                    )
                    .validate()
                    .expect("caller-selection test schema must be valid"),
            ]
        }
    }

    fn provider_state(block_name: &'static str) -> ProviderState {
        let config = carina_core::parser::parse_file(
            "provider mock {}\n",
            std::path::Path::new("providers.crn"),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap()
        .providers
        .into_iter()
        .next()
        .unwrap();
        let config = workspace::DiscoveredProviderConfig::from_parser(config);
        ProviderState::new(
            vec![Box::new(BlockSchemaFactory { block_name })],
            BTreeMap::new(),
            vec![(PathBuf::new(), config)],
            None,
            vec![],
            carina_core::EnvironmentSnapshot::empty(),
        )
    }

    #[test]
    fn deferred_prefix_publication_uses_the_open_directory_context() {
        let sources: serde_json::Value = serde_json::from_str(include_str!(
            "../../carina-cli/tests/fixtures/deferred_prefix/c/inputs.json"
        ))
        .unwrap();
        let callers: serde_json::Value = serde_json::from_str(include_str!(
            "../../carina-cli/tests/fixtures/deferred_prefix/c/caller_prefix_publications.json"
        ))
        .unwrap();
        let standalone: serde_json::Value = serde_json::from_str(include_str!(
            "../../carina-cli/tests/fixtures/deferred_prefix/c/standalone_prefix_publications.json"
        ))
        .unwrap();
        for case in [
            "b3_direct",
            "b3_interpolation",
            "b3_alias",
            "b3_nested",
            "b1_three_modules",
            "b2_hop_deferred",
            "b2_hop_literal",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let files = sources[case].as_object().unwrap();
            for (file, text) in files {
                let path = directory.path().join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text.as_str().unwrap()).unwrap();
            }
            let state = builtin_mock_provider_state(directory.path());
            let prefix_inventory = |inventory: &serde_json::Value| {
                inventory
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter_map(|(file, findings)| {
                        let prefixes = findings
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|finding| {
                                finding["message"]
                                    .as_str()
                                    .unwrap()
                                    .starts_with("'name_prefix' must be known")
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        (!prefixes.is_empty())
                            .then(|| (file.clone(), serde_json::Value::Array(prefixes)))
                    })
                    .collect::<serde_json::Map<_, _>>()
            };
            for (file, text) in files {
                let path = directory.path().join(file);
                let document = Document::new_with_path(
                    text.as_str().unwrap().into(),
                    path.clone(),
                    Arc::new(ProviderContext::new(
                        carina_core::EnvironmentSnapshot::empty(),
                    )),
                );
                let result =
                    state
                        .diagnostic_engine
                        .analyze_document_snapshot(&document, Some(&path), &[]);
                let inventory = result.documents.into_iter().map(|(path, findings)| {
                    let file = path.strip_prefix(directory.path()).unwrap().to_string_lossy().into_owned();
                    let findings = findings.into_iter().map(|finding| {
                        let diagnostic = finding.diagnostic;
                        assert!(!diagnostic.message.contains("Required attribute 'name' is missing")
                            && !diagnostic.message.contains("Unknown attribute 'name_prefix'"), "{case}/{file}: {diagnostic:?}");
                        serde_json::json!({"message":diagnostic.message,"range":diagnostic.range,"severity":diagnostic.severity})
                    }).collect::<Vec<_>>();
                    (file, serde_json::json!(findings))
                }).collect::<serde_json::Map<_, _>>();
                assert_eq!(
                    prefix_inventory(&serde_json::Value::Object(inventory)),
                    standalone[case]
                        .get(
                            std::path::Path::new(file)
                                .parent()
                                .unwrap()
                                .to_str()
                                .unwrap()
                        )
                        .unwrap_or(&callers[case])
                        .as_object()
                        .unwrap()
                        .clone(),
                    "{case}, only {file} open: own standalone module or unchanged caller context"
                );
            }
        }
    }

    fn builtin_mock_provider_state(directory: &std::path::Path) -> ProviderState {
        let discovered = workspace::discover_providers_by_dir(
            directory,
            &carina_core::EnvironmentSnapshot::empty(),
        );
        let configs = discovered[directory]
            .iter()
            .cloned()
            .map(|config| (directory.to_path_buf(), config))
            .collect();
        ProviderState::new(
            vec![],
            BTreeMap::new(),
            configs,
            None,
            vec![("mock".to_string(), ProviderArtifactFingerprint::default())],
            carina_core::EnvironmentSnapshot::empty(),
        )
    }

    #[test]
    fn builtin_mock_diagnostics_match_validate_across_sibling_files() {
        let temp = tempfile::tempdir().unwrap();
        let providers = "provider mock {}\n";
        let main = r#"mock.unknown.Widget {}

mock.test.resource {}

mock.test.Thing {
  name = "alpha"
}

mock.test.Thing {
  name = "beta"
}
"#;
        std::fs::write(temp.path().join("providers.crn"), providers).unwrap();
        std::fs::write(temp.path().join("main.crn"), main).unwrap();

        let discovered = workspace::discover_providers_by_dir(
            temp.path(),
            &carina_core::EnvironmentSnapshot::empty(),
        );
        let configs = discovered[temp.path()]
            .iter()
            .cloned()
            .map(|config| (temp.path().to_path_buf(), config))
            .collect();
        let state = ProviderState::new(
            vec![],
            BTreeMap::new(),
            configs,
            None,
            vec![("mock".to_string(), ProviderArtifactFingerprint::default())],
            carina_core::EnvironmentSnapshot::empty(),
        );
        let document = Document::new_with_path(
            main.to_string(),
            temp.path().join("main.crn"),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );

        let diagnostics = state
            .diagnostic_engine
            .analyze(&document, Some(&temp.path().join("main.crn")));
        let messages = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();

        assert!(
            messages.contains(&"Unknown resource type: mock.unknown.Widget"),
            "LSP must report the same unknown mock resource type as `carina validate`: {messages:#?}",
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("Required attribute 'name' is missing")),
            "LSP must validate required attributes from the built-in mock catalog: {messages:#?}",
        );
        assert!(
            messages.iter().any(|message| {
                message.contains("multiple 'mock.test.Thing' declarations")
                    && message.contains("Use `let` bindings")
            }),
            "LSP must run attribute-derived identity conflict checks with mock schemas: {messages:#?}",
        );
    }

    #[test]
    fn equal_nested_identity_diagnostic_matches_validate_across_sibling_files() {
        let temp = tempfile::tempdir().unwrap();
        let providers = "provider mock {}\n";
        let budget = r#"mock.budgets.Budget {
  budget = {
    budget_name = "shared-budget"
    budget_type = "COST"
    time_unit = "MONTHLY"
  }
}
"#;
        std::fs::write(temp.path().join("providers.crn"), providers).unwrap();
        std::fs::write(temp.path().join("a.crn"), budget).unwrap();
        std::fs::write(temp.path().join("b.crn"), budget).unwrap();

        let discovered = workspace::discover_providers_by_dir(
            temp.path(),
            &carina_core::EnvironmentSnapshot::empty(),
        );
        let configs = discovered[temp.path()]
            .iter()
            .cloned()
            .map(|config| (temp.path().to_path_buf(), config))
            .collect();
        let state = ProviderState::new(
            vec![],
            BTreeMap::new(),
            configs,
            None,
            vec![("mock".to_string(), ProviderArtifactFingerprint::default())],
            carina_core::EnvironmentSnapshot::empty(),
        );
        let path = temp.path().join("a.crn");
        let document = Document::new_with_path(
            budget.to_string(),
            path.clone(),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );

        let diagnostics = state.diagnostic_engine.analyze(&document, Some(&path));
        let matching = diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic
                    .message
                    .contains("equal declared identity values")
            })
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "diagnostics: {diagnostics:#?}");
        assert_eq!(
            matching[0].message,
            "Anonymous resources of type 'mock.budgets.Budget' on the same provider route have \
             equal declared identity values and produce address \
             'mock_budgets_budget_d96fb606'. Give one of them a name with `let`."
        );
    }

    const INCOMPLETE_BUDGET_IDENTITY_ERROR: &str = "Anonymous resource of type \
        'mock.budgets.Budget' cannot derive an address because identity value \
        'budget.budget_name' is not available as a written value or authored expression at plan \
        time. Write the identity value or give the resource a name with `let`.";

    fn incomplete_budget_diagnostics(
        sibling_files: &[(&str, &str)],
        budget: &str,
    ) -> Vec<tower_lsp::lsp_types::Diagnostic> {
        let temp = tempfile::tempdir().expect("multi-file identity fixture");
        std::fs::write(temp.path().join("providers.crn"), "provider mock {}\n").unwrap();
        std::fs::write(
            temp.path().join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        for (name, source) in sibling_files {
            std::fs::write(temp.path().join(name), source).unwrap();
        }
        let path = temp.path().join("budget.crn");
        std::fs::write(&path, budget).unwrap();
        let state = builtin_mock_provider_state(temp.path());
        let document = Document::new_with_path(
            budget.to_string(),
            path.clone(),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );
        state.diagnostic_engine.analyze(&document, Some(&path))
    }

    #[test]
    fn omitted_identity_value_lsp_error_matches_validate_and_plan_in_multi_file_directory() {
        let budget = r#"mock.budgets.Budget {
  budget = {
    budget_type = "COST"
    time_unit = "MONTHLY"
  }
}
"#;

        let diagnostics = incomplete_budget_diagnostics(&[], budget);
        let matching = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.message == INCOMPLETE_BUDGET_IDENTITY_ERROR)
            .collect::<Vec<_>>();

        assert_eq!(matching.len(), 1, "diagnostics: {diagnostics:#?}");
        assert_eq!(
            matching[0].severity,
            Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)
        );
        assert_eq!(matching[0].range.start.line, 0);
        assert_eq!(matching[0].range.start.character, 0);
    }

    #[test]
    fn apply_time_reference_has_no_incomplete_identity_lsp_error() {
        let source = r#"let source = mock.test.resource {
  name = "identity-source"
}
"#;
        let budget = r#"mock.budgets.Budget {
  budget = {
    budget_name = source.identifier
    budget_type = "COST"
    time_unit = "MONTHLY"
  }
}
"#;

        let diagnostics = incomplete_budget_diagnostics(&[("source.crn", source)], budget);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.message != INCOMPLETE_BUDGET_IDENTITY_ERROR),
            "an authored resource reference is a complete identity value: {diagnostics:#?}",
        );
    }

    #[test]
    fn route53_reference_identity_directory_has_no_lsp_errors() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../carina-cli/tests/fixtures/anonymous_reference_identity");
        let path = fixture.join("records.crn");
        let records = std::fs::read_to_string(&path).expect("read shared RecordSet fixture");
        let state = builtin_mock_provider_state(&fixture);
        let document = Document::new_with_path(
            records,
            path.clone(),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );

        let diagnostics = state.diagnostic_engine.analyze(&document, Some(&path));

        assert!(
            diagnostics.iter().all(|diagnostic| {
                diagnostic.severity != Some(tower_lsp::lsp_types::DiagnosticSeverity::ERROR)
            }),
            "the shared multi-file reference-identity fixture must be LSP-valid: {diagnostics:#?}",
        );
    }

    #[test]
    fn plan_time_module_argument_has_no_incomplete_identity_lsp_error() {
        let temp = tempfile::tempdir().expect("multi-file module identity fixture");
        let module = temp.path().join("budget_module");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(temp.path().join("providers.crn"), "provider mock {}\n").unwrap();
        std::fs::write(
            temp.path().join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        std::fs::write(
            module.join("arguments.crn"),
            "arguments {\n  budget_name: String\n}\n",
        )
        .unwrap();
        std::fs::write(
            module.join("budget.crn"),
            r#"mock.budgets.Budget {
  budget = {
    budget_name = budget_name
    budget_type = "COST"
    time_unit = "MONTHLY"
  }
}
"#,
        )
        .unwrap();
        let modules = r#"let budget_module = use { source = "./budget_module" }

budget_module {
  budget_name = "module-budget"
}
"#;
        let path = temp.path().join("modules.crn");
        std::fs::write(&path, modules).unwrap();
        let state = builtin_mock_provider_state(temp.path());
        let document = Document::new_with_path(
            modules.to_string(),
            path.clone(),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );

        let diagnostics = state.diagnostic_engine.analyze(&document, Some(&path));

        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.message != INCOMPLETE_BUDGET_IDENTITY_ERROR),
            "a concrete module argument is known at plan time: {diagnostics:#?}",
        );
    }

    #[test]
    fn ignore_changes_validation_matches_core_in_directory_scoped_diagnostics() {
        let temp = tempfile::tempdir().unwrap();
        let providers = "provider mock {}\n";
        let backend = "backend local { path = \"carina.state.json\" }\n";
        let main = r#"let missing = mock.test.resource {
  name = "missing"
  directives { ignore_changes = [does_not_exist] }
}

let read_only = mock.test.resource {
  name = "read-only"
  directives { ignore_changes = [identifier] }
}

let indexed = mock.test.resource {
  name = "indexed"
  rule { action = "allow" }
  directives { ignore_changes = [rule[0].action] }
}

let union_path = mock.test.resource {
  name = "union"
  choice = { value = "selected" }
  directives { ignore_changes = [choice.value] }
}

let unwritten = mock.test.resource {
  name = "unwritten"
  directives { ignore_changes = [comment] }
}

let duplicate = mock.test.resource {
  name = "duplicate"
  comment = "recorded"
  directives { ignore_changes = [comment, comment] }
}
"#;
        std::fs::write(temp.path().join("providers.crn"), providers).unwrap();
        std::fs::write(temp.path().join("backend.crn"), backend).unwrap();
        std::fs::write(temp.path().join("main.crn"), main).unwrap();

        let discovered = workspace::discover_providers_by_dir(
            temp.path(),
            &carina_core::EnvironmentSnapshot::empty(),
        );
        let configs = discovered[temp.path()]
            .iter()
            .cloned()
            .map(|config| (temp.path().to_path_buf(), config))
            .collect();
        let state = ProviderState::new(
            vec![],
            BTreeMap::new(),
            configs,
            None,
            vec![("mock".to_string(), ProviderArtifactFingerprint::default())],
            carina_core::EnvironmentSnapshot::empty(),
        );
        let main_path = temp.path().join("main.crn");
        let document = Document::new_with_path(
            main.to_string(),
            main_path.clone(),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );
        let messages = state
            .diagnostic_engine
            .analyze(&document, Some(&main_path))
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>();

        for expected in [
            "ignore_changes path `does_not_exist` does not exist in the resource schema",
            "ignore_changes path `identifier` reaches a read-only or provider-populated node",
            "ignore_changes path `rule[0].action` contains a list index, which is not supported",
            "ignore_changes path `choice.value` passes through a union",
            "ignore_changes path `comment` is not written in this resource block",
            "ignore_changes path `comment` is listed more than once",
        ] {
            assert!(
                messages.iter().any(|message| message.ends_with(expected)),
                "missing `{expected}` from {messages:#?}",
            );
        }
    }

    #[test]
    fn sourced_mock_load_failure_does_not_activate_builtin_catalog_across_sibling_files() {
        let temp = tempfile::tempdir().unwrap();
        let providers = r#"provider mock {
  source = "file:///definitely-missing/mock.wasm"
}
"#;
        let main = "mock.test.resource {}\n";
        std::fs::write(temp.path().join("providers.crn"), providers).unwrap();
        std::fs::write(temp.path().join("main.crn"), main).unwrap();

        let discovered = workspace::discover_providers_by_dir(
            temp.path(),
            &carina_core::EnvironmentSnapshot::empty(),
        );
        let configs = discovered[temp.path()]
            .iter()
            .cloned()
            .map(|config| (temp.path().to_path_buf(), config))
            .collect();
        let state = ProviderState::new(
            vec![],
            BTreeMap::from([(
                "mock".to_string(),
                "provider artifact is missing".to_string(),
            )]),
            configs,
            None,
            vec![("mock".to_string(), ProviderArtifactFingerprint::default())],
            carina_core::EnvironmentSnapshot::empty(),
        );
        let document = Document::new_with_path(
            main.to_string(),
            temp.path().join("main.crn"),
            Arc::new(carina_core::parser::ProviderContext::new(
                carina_core::EnvironmentSnapshot::empty(),
            )),
        );

        let diagnostics = state
            .diagnostic_engine
            .analyze(&document, Some(&temp.path().join("main.crn")));
        let messages = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();

        assert!(
            !state.schemas().has_managed("mock", "test.resource"),
            "a sourced mock whose plugin failed to load must not silently receive the built-in catalog",
        );
        assert!(
            messages.iter().any(|message| {
                message.contains("Provider 'mock' is not loaded")
                    && message.contains("provider artifact is missing")
            }),
            "LSP must report the provider load failure, matching CLI's failure outcome: {messages:#?}",
        );
        assert!(
            !messages
                .iter()
                .any(|message| message.contains("Required attribute 'name' is missing")),
            "the built-in schema must not validate a sourced provider that failed to load: {messages:#?}",
        );
    }

    #[test]
    fn imported_module_uses_lexicographically_first_caller_state() {
        let tmp = tempfile::tempdir().unwrap();
        let first_caller = tmp.path().join("a-caller");
        let last_caller = tmp.path().join("z-caller");
        let module = tmp.path().join("module");
        std::fs::create_dir_all(&first_caller).unwrap();
        std::fs::create_dir_all(&last_caller).unwrap();
        std::fs::create_dir_all(&module).unwrap();

        let mut states = ProviderStates::new(carina_core::EnvironmentSnapshot::empty());
        states.by_dir.insert(
            PathIdentity::new(&first_caller),
            provider_state("first_rule"),
        );
        states
            .by_dir
            .insert(PathIdentity::new(&last_caller), provider_state("last_rule"));
        states.import_map.insert(
            PathIdentity::new(&module),
            std::collections::BTreeSet::from([
                PathIdentity::new(&last_caller),
                PathIdentity::new(&first_caller),
            ]),
        );

        let state = states.state_for_path(&module);
        let schema = state
            .schemas()
            .get(
                "mock",
                "test.resource",
                carina_core::schema::SchemaKind::Resource,
            )
            .unwrap();

        assert_eq!(
            schema.as_schema().attributes()["rules"].block_name(),
            Some("first_rule")
        );
    }

    fn file_event(path: &std::path::Path, typ: FileChangeType) -> FileEvent {
        FileEvent {
            uri: Url::from_file_path(path).unwrap(),
            typ,
        }
    }

    #[test]
    fn reload_for_wasm_change_including_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let wasm = tmp.path().join("awscc.wasm");
        for typ in [
            FileChangeType::CREATED,
            FileChangeType::CHANGED,
            FileChangeType::DELETED,
        ] {
            assert!(
                should_reload_providers(&[file_event(&wasm, typ)]),
                "wasm {typ:?} must trigger reload"
            );
        }
    }

    #[test]
    fn reload_for_lock_file_change_including_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("carina-providers.lock");
        for typ in [
            FileChangeType::CREATED,
            FileChangeType::CHANGED,
            FileChangeType::DELETED,
        ] {
            assert!(
                should_reload_providers(&[file_event(&lock, typ)]),
                "lock {typ:?} must trigger reload"
            );
        }
    }

    #[test]
    fn reload_for_any_crn_change_including_removed_provider_block() {
        // Covers three scenarios in one:
        // - .crn that declares a provider block (adding `source = ...`)
        // - .crn whose previously-declared provider block was deleted on save
        //   (reviewer-spotted regression: gating on current content misses it)
        // - .crn that never declared a provider (`main.crn` edits).
        // All three must reload: we can't reliably detect the middle case
        // from the post-save content alone, and the reload cost is bounded
        // since `didChangeWatchedFiles` fires on save, not per-keystroke.
        let tmp = tempfile::tempdir().unwrap();
        for (name, content) in [
            (
                "with_block.crn",
                "provider awscc {\n  source = 'github.com/carina-rs/carina-provider-awscc'\n}\n",
            ),
            ("block_removed.crn", "# provider block removed\n"),
            ("main.crn", "awscc.s3.Bucket { bucket_name = 'ex' }\n"),
        ] {
            let path = tmp.path().join(name);
            std::fs::write(&path, content).unwrap();
            for typ in [FileChangeType::CREATED, FileChangeType::CHANGED] {
                assert!(
                    should_reload_providers(&[file_event(&path, typ)]),
                    "{name} {typ:?} must trigger reload"
                );
            }
        }
    }

    #[test]
    fn reload_when_crn_file_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("gone.crn");
        assert!(should_reload_providers(&[file_event(
            &path,
            FileChangeType::DELETED
        )]));
    }

    #[test]
    fn no_reload_for_unrelated_files() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["README.md", "Cargo.toml", "notes.txt"] {
            let path = tmp.path().join(name);
            assert!(
                !should_reload_providers(&[file_event(&path, FileChangeType::CHANGED)]),
                "{name} should not trigger reload"
            );
        }
    }

    fn test_file_fingerprint(
        path: &Path,
    ) -> Option<carina_provider_resolver::FileMetadataFingerprint> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::metadata(path).ok()?;
        Some(carina_provider_resolver::FileMetadataFingerprint {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
        })
    }

    /// Stub prober for tests: records the same cheap metadata shape as the
    /// production resolver without smuggling resolver inputs through provider
    /// configuration attributes.
    fn test_prober(installed_at: Option<PathBuf>) -> ProviderInstallProber {
        Arc::new(move |dir, _cfg| {
            let artifact = installed_at.as_deref().and_then(test_file_fingerprint);
            ProviderArtifactFingerprint {
                artifact,
                lock_file: test_file_fingerprint(&dir.join("carina-providers.lock")),
            }
        })
    }

    /// The background drift poller relies on this flipping when `.carina/`
    /// is deleted out from under the LSP. Tests the invariant directly:
    /// build an install, probe (installed), delete it, probe again (not
    /// installed). If these two results are equal the poller will never
    /// fire and a VS Code user deleting `.carina/` mid-session will keep
    /// seeing stale diagnostics until they save a `.crn`.
    #[test]
    fn install_fingerprint_flips_when_local_wasm_is_deleted() {
        use carina_core::parser::ProviderConfig;
        use carina_core::resource::ParserPlaceholder;

        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("carina-provider-foo.wasm");
        std::fs::write(&installed, b"fake").unwrap();

        let config =
            workspace::DiscoveredProviderConfig::from_parser(ProviderConfig::<ParserPlaceholder> {
                name: "foo".into(),
                source: Some("github.com/carina-rs/stub".parse().unwrap()),
                version: None,
                revision: None,
                unresolved_attributes: Default::default(),
                binding: None,
                attributes: Default::default(),
                default_tags: Default::default(),
            });
        let configs = vec![(tmp.path().to_path_buf(), config)];
        let prober = test_prober(Some(installed.clone()));

        let before = probe_install_fingerprint(&prober, &configs);
        assert!(
            before[0].1.artifact.is_some(),
            "initial probe should see the installed binary metadata"
        );

        std::fs::remove_file(&installed).unwrap();
        let after = probe_install_fingerprint(&prober, &configs);
        assert!(
            after[0].1.artifact.is_none(),
            "probe after delete must record missing artifact metadata"
        );
        assert_ne!(before, after);
    }

    #[test]
    fn install_fingerprint_stable_when_nothing_changes() {
        use carina_core::parser::ProviderConfig;
        use carina_core::resource::ParserPlaceholder;
        let tmp = tempfile::tempdir().unwrap();
        let config =
            workspace::DiscoveredProviderConfig::from_parser(ProviderConfig::<ParserPlaceholder> {
                name: "missing".into(),
                source: None,
                version: None,
                revision: None,
                unresolved_attributes: Default::default(),
                binding: None,
                attributes: Default::default(),
                default_tags: Default::default(),
            });
        let configs = vec![(tmp.path().to_path_buf(), config)];
        let prober = test_prober(None);
        assert_eq!(
            probe_install_fingerprint(&prober, &configs),
            probe_install_fingerprint(&prober, &configs),
            "two back-to-back probes with no fs change must agree"
        );
    }
}

#[cfg(test)]
mod reload_skip_tests {
    use super::*;
    use carina_core::parser::ProviderConfig;
    use carina_core::resource::{ConcreteValue, ParserPlaceholder, Value};

    fn mk_config(name: &str, source: Option<&str>) -> ProviderConfig<ParserPlaceholder> {
        ProviderConfig {
            name: name.into(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: source.map(|source| source.parse().unwrap()),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        }
    }

    fn discovered(
        config: ProviderConfig<ParserPlaceholder>,
    ) -> workspace::DiscoveredProviderConfig {
        workspace::DiscoveredProviderConfig::from_parser(config)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reload_characterizes_disk_configs_cache_deletion_and_module_inheritance() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let caller = temp.path().join("caller");
        let module = temp.path().join("module");
        std::fs::create_dir(&caller).unwrap();
        std::fs::create_dir(&module).unwrap();
        let provider_file = caller.join("providers.crn");
        std::fs::write(&provider_file, "provider mock {}\n").unwrap();
        std::fs::write(
            caller.join("main.crn"),
            "let child = use { source = '../module' }\n",
        )
        .unwrap();
        std::fs::write(caller.join("exports.crn"), "exports {}\n").unwrap();
        std::fs::write(caller.join("backend.crn"), "backend local {}\n").unwrap();
        std::fs::write(
            module.join("main.crn"),
            "mock.test.resource { name = 'module' }\n",
        )
        .unwrap();
        let builds = Arc::new(AtomicUsize::new(0));
        let builder: FactoryBuilder = Arc::new({
            let builds = Arc::clone(&builds);
            move |_| {
                builds.fetch_add(1, Ordering::SeqCst);
                (vec![], BTreeMap::new(), vec![])
            }
        });
        let (service, socket) = tower_lsp::LspService::new(|client| {
            Backend::new(
                client,
                ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                Some(builder),
            )
        });
        drop(socket);
        let backend = service.inner();
        backend
            .workspace_root
            .set(Some(temp.path().to_path_buf()))
            .unwrap();
        backend.load_schemas().await;
        let schemas = Arc::clone(
            backend
                .providers
                .read()
                .await
                .state_for_path(&module)
                .schemas(),
        );
        assert!(
            !schemas.is_empty(),
            "module inherits the caller's builtin schemas"
        );
        backend.load_schemas().await;
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(
            &schemas,
            backend
                .providers
                .read()
                .await
                .state_for_path(&caller)
                .schemas()
        ));
        std::fs::write(&provider_file, "provider mock { region = 'changed' }\n").unwrap();
        backend.load_schemas().await;
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        assert!(!Arc::ptr_eq(
            &schemas,
            backend
                .providers
                .read()
                .await
                .state_for_path(&caller)
                .schemas()
        ));
        std::fs::remove_file(provider_file).unwrap();
        backend.load_schemas().await;
        assert!(backend.providers.read().await.by_dir.is_empty());
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    // #2136: save of a non-provider `.crn` must not trigger a
    // FactoryBuilder rebuild. `configs_match` is the gate that keeps
    // `load_schemas_impl` from re-running the expensive WASM parse when
    // the on-disk provider config didn't actually change.
    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_provider_directories_reuse_factories_on_reload() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("providers.crn"), "provider mock {}\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let builds = Arc::new(AtomicUsize::new(0));
        let builder: FactoryBuilder = Arc::new({
            let builds = Arc::clone(&builds);
            move |configs| {
                assert_eq!(configs.len(), 1);
                builds.fetch_add(1, Ordering::SeqCst);
                (vec![], BTreeMap::new(), vec![])
            }
        });
        let (service, socket) = tower_lsp::LspService::new(|client| {
            Backend::new(
                client,
                ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                Some(builder),
            )
        });
        drop(socket);
        let backend = service.inner();
        backend
            .workspace_root
            .set(Some(temp.path().to_path_buf()))
            .unwrap();
        backend.load_schemas().await;
        assert_eq!(builds.load(Ordering::SeqCst), 1, "aliases must load once");
        let schemas = Arc::clone(
            backend
                .providers
                .read()
                .await
                .state_for_path(&real)
                .schemas(),
        );
        backend.load_schemas().await;
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "reload must reuse the factory"
        );
        assert!(Arc::ptr_eq(
            &schemas,
            backend
                .providers
                .read()
                .await
                .state_for_path(&link)
                .schemas(),
        ));
        // A new preferred alias changes display spelling, not configuration.
        std::os::unix::fs::symlink(&real, temp.path().join("alias")).unwrap();
        backend.load_schemas().await;
        assert_eq!(builds.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn configs_match_returns_true_for_identical_lists() {
        let dir = std::path::PathBuf::from("/tmp/x");
        let a = vec![(
            dir.clone(),
            discovered(mk_config(
                "awscc",
                Some("github.com/carina-rs/carina-provider-awscc"),
            )),
        )];
        let b = vec![(
            dir,
            discovered(mk_config(
                "awscc",
                Some("github.com/carina-rs/carina-provider-awscc"),
            )),
        )];
        assert!(configs_match(&a, &b));
    }

    #[test]
    fn configs_match_returns_false_when_source_changes() {
        let dir = std::path::PathBuf::from("/tmp/x");
        let a = vec![(
            dir.clone(),
            discovered(mk_config(
                "awscc",
                Some("github.com/carina-rs/carina-provider-awscc"),
            )),
        )];
        let b = vec![(
            dir,
            discovered(mk_config("awscc", Some("file:///local/awscc"))),
        )];
        assert!(!configs_match(&a, &b));
    }

    #[test]
    fn configs_match_returns_false_when_provider_added() {
        let dir = std::path::PathBuf::from("/tmp/x");
        let a = vec![(
            dir.clone(),
            discovered(mk_config(
                "awscc",
                Some("github.com/carina-rs/carina-provider-awscc"),
            )),
        )];
        let b = vec![
            (
                dir.clone(),
                discovered(mk_config(
                    "awscc",
                    Some("github.com/carina-rs/carina-provider-awscc"),
                )),
            ),
            (
                dir,
                discovered(mk_config(
                    "aws",
                    Some("github.com/carina-rs/carina-provider-aws"),
                )),
            ),
        ];
        assert!(!configs_match(&a, &b));
    }

    #[test]
    fn configs_match_returns_false_when_attributes_change() {
        let dir = std::path::PathBuf::from("/tmp/x");
        let mut cfg_a = mk_config("awscc", Some("github.com/carina-rs/carina-provider-awscc"));
        cfg_a.attributes.insert(
            "region",
            carina_core::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "us-east-1".into(),
            )))
            .unwrap()
            .into(),
        );
        let mut cfg_b = mk_config("awscc", Some("github.com/carina-rs/carina-provider-awscc"));
        cfg_b.attributes.insert(
            "region",
            carina_core::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "ap-northeast-1".into(),
            )))
            .unwrap()
            .into(),
        );
        let a = vec![(dir.clone(), discovered(cfg_a))];
        let b = vec![(dir, discovered(cfg_b))];
        assert!(!configs_match(&a, &b));
    }

    #[test]
    fn discovered_configs_match_detects_region_changes() {
        let fixture = tempfile::tempdir().unwrap();
        let provider_file = fixture.path().join("provider.crn");
        std::fs::write(&provider_file, "provider awscc { region = 'us-east-1' }\n").unwrap();
        let first = workspace::discover_providers_by_dir(
            fixture.path(),
            &carina_core::EnvironmentSnapshot::empty(),
        )
        .remove(fixture.path())
        .unwrap()
        .into_iter()
        .map(|config| (fixture.path().to_path_buf(), config))
        .collect::<Vec<_>>();

        std::fs::write(
            &provider_file,
            "provider awscc { region = 'ap-northeast-1' }\n",
        )
        .unwrap();
        let second = workspace::discover_providers_by_dir(
            fixture.path(),
            &carina_core::EnvironmentSnapshot::empty(),
        )
        .remove(fixture.path())
        .unwrap()
        .into_iter()
        .map(|config| (fixture.path().to_path_buf(), config))
        .collect::<Vec<_>>();

        assert!(!configs_match(&first, &second));
    }

    #[test]
    fn discovered_provider_factory_projection_is_attribute_free() {
        let fixture = tempfile::tempdir().unwrap();
        let provider_file = fixture.path().join("provider.crn");
        let discover = || {
            workspace::discover_providers_by_dir(
                fixture.path(),
                &carina_core::EnvironmentSnapshot::empty(),
            )
            .remove(fixture.path())
            .unwrap()
            .into_iter()
            .map(|config| (fixture.path().to_path_buf(), config))
            .collect::<Vec<_>>()
        };

        std::fs::write(&provider_file, "provider awscc {}\n").unwrap();
        let missing = discover();

        std::fs::write(
            &provider_file,
            "provider awscc { region = 'ap-northeast-1' profile = \"${}\" }\n",
        )
        .unwrap();
        let placeholder = discover();
        assert!(
            placeholder[0]
                .1
                .comparison_key()
                .attributes
                .contains_key("profile"),
            "the discovery key must retain the parser-stage placeholder",
        );
        assert!(
            placeholder[0]
                .1
                .comparison_key()
                .attributes
                .contains_key("region"),
            "the discovery key must retain concrete attributes too",
        );
        let loading: &carina_core::parser::ProviderLoadingConfig =
            placeholder[0].1.factory_config();
        assert_eq!(loading.name(), "awscc");
        assert!(loading.is_default());

        std::fs::write(
            &provider_file,
            "provider awscc { region = 'ap-northeast-1' }\n",
        )
        .unwrap();
        let concrete = discover();

        assert!(
            !configs_match(&missing, &placeholder),
            "a mid-edit placeholder must not collapse to a missing attribute",
        );
        assert!(
            !configs_match(&placeholder, &concrete),
            "a placeholder and concrete region must produce different discovery keys",
        );
    }

    #[test]
    fn configs_match_true_regardless_of_attribute_insertion_order() {
        // HashMap iteration order is unspecified; configs_match must not
        // depend on the order in which attributes were inserted.
        let dir = std::path::PathBuf::from("/tmp/x");
        let mut cfg_a = mk_config("awscc", Some("github.com/carina-rs/carina-provider-awscc"));
        cfg_a.attributes.insert(
            "region",
            carina_core::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "us-east-1".into(),
            )))
            .unwrap()
            .into(),
        );
        cfg_a.attributes.insert(
            "profile",
            carina_core::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "dev".into(),
            )))
            .unwrap()
            .into(),
        );
        let mut cfg_b = mk_config("awscc", Some("github.com/carina-rs/carina-provider-awscc"));
        cfg_b.attributes.insert(
            "profile",
            carina_core::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "dev".into(),
            )))
            .unwrap()
            .into(),
        );
        cfg_b.attributes.insert(
            "region",
            carina_core::resource::PublicValue::admit(Value::Concrete(ConcreteValue::String(
                "us-east-1".into(),
            )))
            .unwrap()
            .into(),
        );
        let a = vec![(dir.clone(), discovered(cfg_a))];
        let b = vec![(dir, discovered(cfg_b))];
        assert!(configs_match(&a, &b));
    }
}
