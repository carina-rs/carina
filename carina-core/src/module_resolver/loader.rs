//! Filesystem loading helpers for modules.
//!
//! Modules are directory-scoped: every helper here treats a module as a
//! directory containing one or more `.crn` files, never as a single file.

use crate::paths::ResolvedPath;
#[cfg(test)]
use std::fs;
use std::path::PathBuf;

use crate::parser::{ParsedFile, ProviderContext};

use super::error::ModuleError;

/// A parsed module plus non-blocking diagnostics discovered while its sibling
/// files were still separate.
pub struct LoadedModule {
    parsed: ParsedFile,
    pub duplicate_declarations: Vec<crate::config_loader::DuplicateDeclaration>,
}

/// A preflight copy can originate only from a loader-produced module without
/// upstream declarations. Its mutable operations resolve declarations without
/// replacing its syntax.
pub struct ModuleTemplate {
    parsed: ParsedFile,
}

/// Judgement evidence for the separate module-template preflight boundary.
/// Root configuration judgements cannot enter this boundary.
pub struct ModuleTemplatePreflight<'a> {
    configuration: crate::identifier::PrefixCanonicalized<
        'a,
        crate::parser::retained::JudgedFile<
            'a,
            crate::parser::ParsedExportParam,
            crate::parser::ParsedDeferredForPhase<
                crate::resource::ParserPlaceholder,
                crate::resource::RelativeBindingName,
            >,
        >,
    >,
}

impl LoadedModule {
    pub fn parsed(&self) -> &ParsedFile {
        &self.parsed
    }

    pub fn preflight(&self) -> Result<ModuleTemplate, ModuleError> {
        // Illegal module upstreams belong to the loader's placement rejection,
        // never to resource admission's missing root-discovery evidence.
        if !self.parsed.upstream_states.is_empty() {
            return Err(ModuleError::UpstreamStateInModule);
        }
        Ok(ModuleTemplate {
            parsed: self.parsed.clone(),
        })
    }
}

impl ModuleTemplate {
    pub fn parsed(&self) -> &ParsedFile {
        &self.parsed
    }

    pub fn resolve_type_exprs(
        &mut self,
        context: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<
        Vec<crate::parser::Located<crate::validation::TypeResolutionDiagnostic>>,
        crate::parser::AnalysisTreeError,
    > {
        crate::validation::resolve_file_type_exprs(&mut self.parsed, context)
    }

    pub fn judge<'a>(
        &self,
        schemas: &'a crate::schema::SchemaRegistry,
        context: &ProviderContext,
    ) -> ModuleTemplatePreflight<'a> {
        ModuleTemplatePreflight {
            configuration: crate::identifier::canonicalize_file_prefixes(
                self.parsed.clone(),
                schemas,
                crate::identifier::SuffixSource::Preview,
            )
            .judge(
                context,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            ),
        }
    }
}

impl<'a> ModuleTemplatePreflight<'a> {
    pub fn judged(
        &self,
    ) -> &crate::identifier::PrefixCanonicalized<
        'a,
        crate::parser::retained::JudgedFile<
            'a,
            crate::parser::ParsedExportParam,
            crate::parser::ParsedDeferredForPhase<
                crate::resource::ParserPlaceholder,
                crate::resource::RelativeBindingName,
            >,
        >,
    > {
        &self.configuration
    }
}

/// Get parsed file info for display (supports both module definitions and root configs)
pub fn get_parsed_file(
    path: &ResolvedPath,
    config: &ProviderContext,
) -> Result<ParsedFile, ModuleError> {
    let path = path.clone();
    let content = path.read_to_string()?;
    let parsed = crate::parser::parse_file(&content, &path.source_label(), config)?;
    Ok(parsed)
}

/// Load a module from a directory path.
///
/// Modules are directory-scoped: all `.crn` files in the directory are merged
/// uniformly, with no file name (including `main.crn`) treated as privileged.
///
/// Returns `None` if `path` is not a directory, cannot be read/parsed, or
/// contains no module definitions (no inputs or outputs).
pub fn load_module(path: &ResolvedPath, config: &ProviderContext) -> Option<ParsedFile> {
    load_module_with_diagnostics(path, config).map(|loaded| loaded.parsed)
}

/// Diagnostic-preserving variant of [`load_module`].
pub fn load_module_with_diagnostics(
    path: &ResolvedPath,
    config: &ProviderContext,
) -> Option<LoadedModule> {
    load_module_with_diagnostics_and_schemas(path, config, &crate::schema::SchemaRegistry::new())
}

pub fn load_module_with_diagnostics_and_schemas(
    path: &ResolvedPath,
    config: &ProviderContext,
    schemas: &crate::schema::SchemaRegistry,
) -> Option<LoadedModule> {
    let path = path.clone();
    if !path.is_dir() {
        return None;
    }
    load_directory_module_with_diagnostics_and_config(&path, config, &Default::default(), schemas)
}

/// Collect `.crn` file paths directly inside `dir_path`, sorted by path.
///
/// Sorting is load-bearing: merged `ParsedFile` vectors inherit this order,
/// and downstream consumers (LSP first-match-wins lookups, CLI diagnostic
/// ordering) must not depend on filesystem iteration order, which varies
/// across ext4/APFS/tmpfs.
pub(super) fn sorted_crn_paths_in(dir_path: &ResolvedPath) -> std::io::Result<Vec<ResolvedPath>> {
    crate::config_loader::DirectoryFiles::discover(dir_path, &Default::default())
        .map(crate::config_loader::DirectoryFiles::into_paths)
}

/// Load all `.crn` files from a directory and merge them into a single `ParsedFile`.
///
/// Returns `None` if the directory cannot be read or contains no module
/// definitions (no arguments/attributes).
///
/// Routed through [`crate::config_loader::parse_directory_files`] so
/// every file's `ParseContext` is seeded with the binding-name union
/// from sibling `.crn` files (#2817).
pub fn load_directory_module(
    dir_path: &ResolvedPath,
    config: &ProviderContext,
) -> Option<ParsedFile> {
    load_directory_module_with_diagnostics_and_config(
        dir_path,
        config,
        &Default::default(),
        &crate::schema::SchemaRegistry::new(),
    )
    .map(|loaded| loaded.parsed)
}

/// Load a module signature using the caller's provider catalog.
///
/// A dotted argument type is intentionally ambiguous during bootstrap: it can
/// name either a provider value type or a managed-resource handle. Signature
/// consumers that already own an enriched provider context must therefore use
/// that context while parsing, or a valid bare handle in `depends_on` can be
/// rejected before the signature is available to diagnose its call site.
pub(crate) fn load_module_with_overrides(
    path: &ResolvedPath,
    config: &ProviderContext,
    overrides: &crate::config_loader::SourceOverrides,
) -> Option<ParsedFile> {
    overrides.record_module_directory(path);
    if !path.is_dir() {
        return None;
    }
    load_directory_module_with_diagnostics_and_config(
        path,
        config,
        overrides,
        &crate::schema::SchemaRegistry::new(),
    )
    .map(|loaded| loaded.parsed)
}

pub(super) fn source_paths_with_overrides(
    dir: &ResolvedPath,
    overrides: &crate::config_loader::SourceOverrides,
) -> std::io::Result<Vec<ResolvedPath>> {
    overrides.record_module_directory(dir);
    crate::config_loader::DirectoryFiles::discover(dir, overrides)
        .map(crate::config_loader::DirectoryFiles::into_paths)
}

fn load_directory_module_with_diagnostics_and_config(
    dir_path: &ResolvedPath,
    config: &ProviderContext,
    overrides: &crate::config_loader::SourceOverrides,
    schemas: &crate::schema::SchemaRegistry,
) -> Option<LoadedModule> {
    let paths = source_paths_with_overrides(dir_path, overrides).ok()?;
    let mut files: Vec<(PathBuf, String)> = Vec::with_capacity(paths.len());
    for path in paths {
        if let Ok(content) = crate::config_loader::read_source_with_overrides(&path, overrides) {
            files.push((path.source_label(), content));
        }
    }
    let parsed_files = crate::config_loader::parse_directory_files(&files, config).ok()?;
    let duplicate_declarations =
        crate::config_loader::find_duplicate_declarations(&dir_path.source_label(), &parsed_files);

    let mut merged = ParsedFile::default();
    for (_, parsed) in parsed_files {
        crate::config_loader::merge_parsed_file(&mut merged, parsed.into_inner());
    }

    crate::parser::retained::judge_configuration(
        &mut merged,
        schemas,
        config,
        crate::upstream_exports::UpstreamTypeSource::Unavailable,
    );
    if merged.arguments.is_empty() && merged.attribute_params.is_empty() {
        None
    } else {
        Some(LoadedModule {
            parsed: merged,
            duplicate_declarations,
        })
    }
}

/// Derive the module name from a file or directory path.
///
/// Examples:
/// - `modules/web_tier/` → `web_tier` (directory)
/// - `modules/web_tier/main.crn` → `web_tier` (directory-based)
/// - `modules/web_tier.crn` → `web_tier` (file-based)
/// - `web_tier.crn` → `web_tier`
pub fn derive_module_name(path: &ResolvedPath) -> String {
    let label = path.source_label();
    if path.is_dir() {
        return label
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();
    }

    let file_stem = label
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");

    // If file is named main.crn, use the parent directory name
    if file_stem == "main"
        && let Some(parent) = label.parent()
        && let Some(parent_name) = parent.file_name()
        && let Some(name) = parent_name.to_str()
    {
        return name.to_string();
    }

    file_stem.to_string()
}

/// Load a module from a directory by reading all `.crn` files.
///
/// Unlike [`load_directory_module`], this returns a `Result` with descriptive
/// error messages and does not check for module definitions (inputs/outputs).
///
/// Routed through [`crate::config_loader::parse_directory_files`] for
/// directory-aware parse (#2817).
pub fn load_module_from_directory(
    dir: &ResolvedPath,
    config: &ProviderContext,
) -> Result<ParsedFile, String> {
    let dir = dir.clone();
    let paths = sorted_crn_paths_in(&dir)
        .map_err(|e| format!("Failed to read directory {}: {}", dir.display(), e))?;

    let mut files: Vec<(PathBuf, String)> = Vec::with_capacity(paths.len());
    for path in paths {
        let content = path
            .read_to_string()
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
        files.push((path.source_label(), content));
    }

    let parsed_files = crate::config_loader::parse_directory_files(&files, config)
        .map_err(|e| format!("Failed to parse directory {}: {}", dir.display(), e))?;

    let mut merged = ParsedFile::default();
    for (_, parsed) in parsed_files {
        crate::config_loader::merge_parsed_file(&mut merged, parsed.into_inner());
    }

    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn module_upstream_rejection_precedes_resource_preflight() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("arguments.crn"),
            "arguments { x: String }\n",
        )
        .unwrap();
        fs::write(
            directory.path().join("main.crn"),
            "mock.example.consumer { plain = x }\n",
        )
        .unwrap();
        let upstream = directory.path().join("upstream.crn");
        fs::write(&upstream, "let up = upstream_state { source = '../up' }\n").unwrap();
        let path = ResolvedPath::new(directory.path()).unwrap();
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let loaded = load_module_with_diagnostics(&path, &config).unwrap();
        assert!(matches!(
            loaded.preflight(),
            Err(ModuleError::UpstreamStateInModule)
        ));
        // Retaining the parsed module lets placement diagnostics keep their
        // import path while no rejected snapshot can become a preflight.
        assert_eq!(loaded.parsed().upstream_states.len(), 1);
        fs::remove_file(upstream).unwrap();
        let valid = load_module_with_diagnostics(&path, &config).unwrap();
        assert!(valid.preflight().is_ok());
        assert!(matches!(
            loaded.preflight(),
            Err(ModuleError::UpstreamStateInModule)
        ));
    }

    #[test]
    fn load_module_from_directory_preserves_pest_syntax_diagnostic() {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("broken.crn"), "let =\n").unwrap();

        let error = load_module_from_directory(
            &crate::paths::ResolvedPath::new(tmp.path()).unwrap(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect_err("invalid module syntax must fail to load");

        assert!(error.contains("Syntax error"), "{error}");
        assert!(error.contains("--> 1:"), "missing pest location: {error}");
        assert_eq!(
            error.matches("--> 1:").count(),
            1,
            "pest location must appear exactly once: {error}"
        );
        assert!(
            error.contains("expected"),
            "missing pest expectation: {error}"
        );
    }

    /// Loader is directory-scoped. Multi-file fixture asserts that sibling
    /// `.crn` files in the same module directory are merged into the
    /// returned `ParsedFile` — never read in isolation.
    #[test]
    fn load_module_merges_sibling_crn_files() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();

        fs::write(dir.join("main.crn"), "# main module file\n").unwrap();
        fs::write(dir.join("arguments.crn"), "arguments {\n  env: String\n}\n").unwrap();
        fs::write(
            dir.join("exports.crn"),
            "exports {\n  region = \"ap-northeast-1\"\n}\n",
        )
        .unwrap();

        let parsed = load_module(
            &crate::paths::ResolvedPath::new(dir).unwrap(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("module should load when arguments are declared");
        assert_eq!(parsed.arguments.len(), 1);
        assert_eq!(parsed.arguments[0].name, "env");
        assert_eq!(parsed.export_params.len(), 1);
        assert_eq!(parsed.export_params[0].name, "region");
    }

    /// Sibling `.crn` files must be merged in sorted filename order so that
    /// downstream first-match-wins lookups (LSP hover/completion, CLI
    /// diagnostic ordering) are deterministic across filesystems.
    #[test]
    fn load_module_directory_merge_order_is_deterministic() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();

        fs::write(dir.join("z_last.crn"), "arguments {\n  c: String\n}\n").unwrap();
        fs::write(dir.join("a_first.crn"), "arguments {\n  a: String\n}\n").unwrap();
        fs::write(dir.join("m_middle.crn"), "arguments {\n  b: String\n}\n").unwrap();

        let parsed = load_module(
            &crate::paths::ResolvedPath::new(dir).unwrap(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("module should load");
        let names: Vec<&str> = parsed.arguments.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
    }

    #[test]
    fn load_module_diagnostics_cover_arguments_and_internal_bindings() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();

        fs::write(
            dir.join("a.crn"),
            "arguments {\n  input: String\n}\nlet internal = \"a\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("b.crn"),
            "arguments {\n  input: String\n}\nlet internal = \"b\"\n",
        )
        .unwrap();

        let loaded = load_module_with_diagnostics(
            &crate::paths::ResolvedPath::new(dir).unwrap(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("module should load");
        let messages: Vec<String> = loaded
            .duplicate_declarations
            .iter()
            .map(ToString::to_string)
            .collect();

        assert_eq!(
            messages,
            vec![
                "duplicate argument 'input': declared in a.crn and b.crn",
                "duplicate binding 'internal': declared in a.crn and b.crn",
            ]
        );
    }

    #[test]
    fn load_module_returns_none_for_file_path() {
        let tmp = tempdir().unwrap();
        let single = tmp.path().join("solo.crn");
        fs::write(&single, "arguments {\n  x: String\n}\n").unwrap();
        assert!(
            load_module(
                &crate::paths::ResolvedPath::new(&single).unwrap(),
                &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
            )
            .is_none()
        );
    }

    #[test]
    fn load_module_from_directory_merges_multiple_files() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();

        fs::write(dir.join("a.crn"), "arguments {\n  a: String\n}\n").unwrap();
        fs::write(dir.join("b.crn"), "arguments {\n  b: String\n}\n").unwrap();

        let parsed = load_module_from_directory(
            &crate::paths::ResolvedPath::new(dir).unwrap(),
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("dir should load");
        assert_eq!(parsed.arguments.len(), 2);
    }

    #[test]
    fn derive_module_name_uses_directory_name_for_directory() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("web_tier");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            derive_module_name(&crate::paths::ResolvedPath::new(&dir).unwrap()),
            "web_tier"
        );
    }

    #[test]
    fn derive_module_name_uses_parent_for_main_crn() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("web_tier");
        fs::create_dir_all(&dir).unwrap();
        let main = dir.join("main.crn");
        fs::write(&main, "").unwrap();
        assert_eq!(
            derive_module_name(&crate::paths::ResolvedPath::new(&main).unwrap()),
            "web_tier"
        );
    }

    #[test]
    fn derive_module_name_uses_file_stem_for_other_files() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("custom.crn");
        fs::write(&path, "").unwrap();
        assert_eq!(
            derive_module_name(&crate::paths::ResolvedPath::new(&path).unwrap()),
            "custom"
        );
    }
}
