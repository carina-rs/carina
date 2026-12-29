use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use carina_core::formatter::{FormatConfig, format};
use carina_core::parser::ProviderContext;
use carina_core::provider::{BoxFuture, ProviderFactory, ProviderResult};
use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, StructField};
use carina_lsp::Backend;
use carina_lsp::backend::FactoryBuilder;
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower_lsp::{LspService, Server};

const UNAVAILABLE_PROVIDER: &str = r#"provider absent {
  source = 'github.com/example/carina-provider-absent'
  version = '=1.0.0'
}
"#;

const MODULE_RESOURCE: &str = r#"mock.test.resource {
  name = name
  rules = [{ action = 'allow' }]
}
"#;

#[derive(Clone, Copy)]
struct Callers {
    name: &'static str,
    a: bool,
    b: bool,
    swapped: bool,
}

const CALLERS: [Callers; 4] = [
    Callers {
        name: "a only",
        a: true,
        b: false,
        swapped: false,
    },
    Callers {
        name: "b only",
        a: false,
        b: true,
        swapped: false,
    },
    Callers {
        name: "a and b, installed caller first",
        a: true,
        b: true,
        swapped: false,
    },
    Callers {
        name: "b and a, unavailable caller first",
        a: true,
        b: true,
        swapped: true,
    },
];

struct Project {
    directory: tempfile::TempDir,
    files: BTreeMap<PathBuf, String>,
}

impl Project {
    fn new(callers: Callers) -> Self {
        let mut project = Self {
            directory: tempfile::tempdir().unwrap(),
            files: BTreeMap::new(),
        };
        project.write("modules/m/arguments.crn", "arguments { name: String }\n");
        project.write("modules/m/resource.crn", MODULE_RESOURCE);

        // Keep both directories present for the direct-directory invocations;
        // the table controls which directories actually import the module.
        for (name, imports_module, installed) in [
            ("a", callers.a, !callers.swapped),
            ("b", callers.b, callers.swapped),
        ] {
            project.write(
                &format!("envs/{name}/providers.crn"),
                if installed {
                    "provider mock {}\n"
                } else {
                    UNAVAILABLE_PROVIDER
                },
            );
            let mut main = String::new();
            if imports_module {
                main.push_str(&format!(
                    "let m = use {{ source = '../../modules/m' }}\n\
                     let child = m {{ name = '{name}' }}\n"
                ));
            }
            if installed {
                main.push_str(&format!(
                    "mock.test.resource {{ name = '{name}' rules = [{{ action = 'allow' }}] }}\n"
                ));
            } else if !imports_module {
                main.push_str("let label = 'no module caller'\n");
            }
            project.write(&format!("envs/{name}/main.crn"), &main);
        }
        project
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn write(&mut self, relative: &str, source: &str) {
        let expected = format(source, &FormatConfig::default()).unwrap();
        let path = self.root().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &expected).unwrap();
        self.files.insert(PathBuf::from(relative), expected);
    }

    fn changed_files(&self) -> Vec<String> {
        self.files
            .iter()
            .filter_map(|(relative, expected)| {
                let actual = std::fs::read(self.root().join(relative)).unwrap();
                let text = String::from_utf8_lossy(&actual);
                let lost_list = expected.contains("rules = [")
                    && (!text.contains("rules = [") || text.contains("rule {"));
                (actual != expected.as_bytes() || lost_list).then(|| {
                    format!(
                        "{} changed\nexpected:\n{expected}\nactual:\n{text}",
                        relative.display()
                    )
                })
            })
            .collect()
    }
}

fn run_fmt(project: &Project, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project.root())
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .arg("fmt")
        .args(args)
        .output()
        .expect("run carina fmt")
}

fn failure_context(callers: Callers, args: &[&str], output: &Output) -> String {
    format!(
        "{}: carina fmt {}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        callers.name,
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

#[test]
fn check_accepts_plain_formatting_for_every_caller_order_and_scope() {
    let mut failures = Vec::new();
    for callers in CALLERS {
        for args in [
            ["-rc", "."],
            ["-c", "modules/m"],
            ["-c", "envs/a"],
            ["-rc", "envs"],
            ["-rc", "modules"],
        ] {
            let project = Project::new(callers);
            let output = run_fmt(&project, &args);
            if !output.status.success()
                || !String::from_utf8_lossy(&output.stdout)
                    .contains("All files are properly formatted.")
            {
                failures.push(failure_context(callers, &args, &output));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn diff_is_empty_for_every_caller_order() {
    let mut failures = Vec::new();
    let args = ["-r", "--diff", "."];
    for callers in CALLERS {
        let project = Project::new(callers);
        let output = run_fmt(&project, &args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success()
            || !stdout.contains("All files are already properly formatted.")
            || stdout.contains("Diff for")
            || stdout.contains("would be reformatted")
        {
            failures.push(failure_context(callers, &args, &output));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn write_keeps_plain_lists_for_every_caller_order_and_scope() {
    let mut failures = Vec::new();
    for callers in CALLERS {
        for args in [&["-r", "."][..], &["modules/m"][..], &["envs/a"][..]] {
            let project = Project::new(callers);
            let output = run_fmt(&project, args);
            let changed = project.changed_files();
            if !output.status.success() || !changed.is_empty() {
                failures.push(format!(
                    "{}\n{}",
                    failure_context(callers, args, &output),
                    changed.join("\n")
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn write_reformats_plain_lists_for_every_caller_order() {
    let mut failures = Vec::new();
    for callers in CALLERS {
        let project = Project::new(callers);
        let installed_caller = if callers.swapped {
            "envs/b/main.crn"
        } else {
            "envs/a/main.crn"
        };
        for relative in ["modules/m/resource.crn", installed_caller] {
            let expected = &project.files[Path::new(relative)];
            let unformatted = expected
                .replace("rules = [", "rules=[")
                .replace("action = 'allow'", "action=\"allow\"");
            assert_ne!(&unformatted, expected, "{relative} must need formatting");
            std::fs::write(project.root().join(relative), unformatted).unwrap();
        }

        let args = ["-r", "."];
        let output = run_fmt(&project, &args);
        let changed = project.changed_files();
        if !output.status.success() || !changed.is_empty() {
            failures.push(format!(
                "{}\n{}",
                failure_context(callers, &args, &output),
                changed.join("\n")
            ));
        }

        let args = ["-rc", "."];
        let output = run_fmt(&project, &args);
        if output.status.code() != Some(0)
            || !String::from_utf8_lossy(&output.stdout)
                .contains("All files are properly formatted.")
        {
            failures.push(failure_context(callers, &args, &output));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

struct FormattingFactory;

impl ProviderFactory for FormattingFactory {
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
    ) -> ProviderResult<()> {
        Ok(())
    }

    fn create_provider(
        &self,
        _config: &carina_core::provider::ProviderSession,
    ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UnboundProvider>> {
        Box::pin(async { unreachable!("formatting does not instantiate providers") })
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
                        .with_block_name("rule")
                        .build(),
                )
                .validate()
                .expect("factory test schema must be valid"),
        ]
    }
}

fn formatting_factory_builder() -> FactoryBuilder {
    Arc::new(|configs| {
        let factories: Vec<Box<dyn ProviderFactory>> = vec![Box::new(FormattingFactory)];
        let fingerprint = configs
            .iter()
            .map(|(_, config)| {
                (
                    config.name().to_owned(),
                    carina_provider_resolver::ProviderArtifactFingerprint::default(),
                )
            })
            .collect();
        (factories, BTreeMap::new(), fingerprint)
    })
}

struct FormattingClient {
    writer: tokio::io::DuplexStream,
    reader: tokio::io::DuplexStream,
    buffer: Vec<u8>,
    next_id: i64,
}

impl FormattingClient {
    fn new() -> Self {
        let (client_writer, server_reader) = tokio::io::duplex(1024 * 1024);
        let (server_writer, client_reader) = tokio::io::duplex(1024 * 1024);
        let factory_builder = formatting_factory_builder();
        let (service, socket) = LspService::new(move |client| {
            Backend::new(
                client,
                ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                Some(Arc::clone(&factory_builder)),
            )
        });
        tokio::spawn(async move {
            Server::new(server_reader, server_writer, socket)
                .serve(service)
                .await;
        });
        Self {
            writer: client_writer,
            reader: client_reader,
            buffer: Vec::new(),
            next_id: 1,
        }
    }

    async fn send(&mut self, message: JsonValue) {
        let body = serde_json::to_string(&message).unwrap();
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        self.writer.write_all(header.as_bytes()).await.unwrap();
        self.writer.write_all(body.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    fn try_parse_message(&mut self) -> Option<JsonValue> {
        let header_end = self
            .buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")?;
        let header = std::str::from_utf8(&self.buffer[..header_end]).ok()?;
        let content_length = header.lines().find_map(|line| {
            line.strip_prefix("Content-Length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })?;
        let body_start = header_end + 4;
        let body_end = body_start + content_length;
        if self.buffer.len() < body_end {
            return None;
        }
        let message = serde_json::from_slice(&self.buffer[body_start..body_end]).unwrap();
        self.buffer.drain(..body_end);
        Some(message)
    }

    async fn read_non_request(&mut self) -> JsonValue {
        // wall-clock-ok: hang guard for LSP protocol traffic, not a timing assertion.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(message) = self.try_parse_message() {
                    if message.get("method").is_some()
                        && let Some(id) = message.get("id")
                    {
                        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": null }))
                            .await;
                        continue;
                    }
                    return message;
                }
                let mut bytes = [0_u8; 4096];
                let count = self.reader.read(&mut bytes).await.unwrap();
                assert!(count > 0, "LSP server closed the connection");
                self.buffer.extend_from_slice(&bytes[..count]);
            }
        })
        .await
        .expect("LSP message timed out")
    }

    async fn request(&mut self, method: &str, params: JsonValue) -> JsonValue {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        loop {
            let message = self.read_non_request().await;
            if message.get("id").and_then(JsonValue::as_i64) == Some(id) {
                assert!(message.get("error").is_none(), "{method}: {message}");
                return message["result"].clone();
            }
        }
    }

    async fn initialize(&mut self, root: &Path) {
        let root_uri = tower_lsp::lsp_types::Url::from_directory_path(root).unwrap();
        self.request(
            "initialize",
            json!({ "processId": null, "capabilities": {}, "rootUri": root_uri }),
        )
        .await;
        self.send(json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))
            .await;
        loop {
            let message = self.read_non_request().await;
            if message["method"] == "window/logMessage"
                && message["params"]["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("Loaded providers for"))
            {
                break;
            }
        }
    }

    async fn format_document(&mut self, path: &Path, text: &str) -> String {
        let uri = tower_lsp::lsp_types::Url::from_file_path(path).unwrap();
        self.send(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": uri, "languageId": "carina", "version": 1, "text": text }
            }
        }))
        .await;
        loop {
            let message = self.read_non_request().await;
            if message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri.as_str()
            {
                break;
            }
        }
        let result = self
            .request(
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": uri },
                    "options": { "tabSize": 2, "insertSpaces": true }
                }),
            )
            .await;
        // Already canonical documents legitimately return null or an empty edit list.
        if result.is_null() || result.as_array().is_some_and(Vec::is_empty) {
            return text.to_owned();
        }
        let edits = result
            .as_array()
            .expect("formatting edits must be an array");
        assert_eq!(edits.len(), 1, "expected one full-document edit: {result}");
        edits[0]["newText"].as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn lsp_format_document_preserves_discard_bindings() {
    let project = Project::new(CALLERS[0]);
    let mut client = FormattingClient::new();
    client.initialize(project.root()).await;
    let actual = client
        .format_document(
            &project.root().join("envs/a/discard.crn"),
            "let   _='x'\nlet _=mock.test.resource{rules=[]}\n",
        )
        .await;
    assert_eq!(
        actual,
        "let _ = 'x'\n\nlet _ = mock.test.resource {\n  rules = []\n}\n"
    );
}

#[tokio::test]
async fn lsp_format_document_preserves_keyword_names_without_changing_edits() {
    let project = Project::new(CALLERS[0]);
    let mut client = FormattingClient::new();
    client.initialize(project.root()).await;
    let mut failures = Vec::new();
    for (case, source) in [
        ("let", "let let = 'x'\n"),
        (
            "for",
            "for for in [] { mock.test.resource { name = 'r' } }\n",
        ),
        ("fn-name", "fn fn(a: String) { 'x' }\n"),
        ("fn-parameter", "fn f(true: String) { 'x' }\n"),
        ("arguments", "arguments {\n  require: String\n}\n"),
        ("attributes", "attributes {\n  attributes = 'x'\n}\n"),
        ("exports", "exports {\n  false = 'x'\n}\n"),
    ] {
        let path = project.root().join(format!("envs/a/keyword-{case}.crn"));
        let actual = client.format_document(&path, source).await;
        if actual != source {
            failures.push(format!(
                "{case}: invalid keyword name must not receive a changing edit\nbefore: {source:?}\nafter: {actual:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test]
async fn lsp_format_document_preserves_map_comments() {
    let project = Project::new(CALLERS[0]);
    let mut client = FormattingClient::new();
    client.initialize(project.root()).await;
    let actual = client
        .format_document(
            &project.root().join("envs/a/map-comments.crn"),
            r#"mock.test.resource {
policy = {
Name = 'x' # why
statement { sid = 'Read' } # brace
id = # explanation
'PolicyId'
}
}
"#,
        )
        .await;
    assert_eq!(
        actual,
        r#"mock.test.resource {
  policy = {
    Name = 'x'  # why
    statement {
      sid = 'Read'
    }       # brace
    id   =  # explanation
      'PolicyId'
  }
}
"#
    );
}

#[tokio::test]
async fn lsp_format_document_keeps_plain_lists_with_schemas_loaded() {
    let project = Project::new(CALLERS[0]);
    let mut client = FormattingClient::new();
    client.initialize(project.root()).await;
    let mut failures = Vec::new();
    for relative in ["modules/m/resource.crn", "envs/a/main.crn"] {
        let expected = &project.files[Path::new(relative)];
        let actual = client
            .format_document(&project.root().join(relative), expected)
            .await;
        if actual.as_bytes() != expected.as_bytes()
            || !actual.contains("rules = [")
            || actual.contains("rule {")
        {
            failures.push(format!(
                "{relative}\nexpected plain formatting:\n{expected}\nLSP formatting:\n{actual}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
