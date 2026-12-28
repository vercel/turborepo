//! Turbo LSP server
//!
//! This is the main entry point for the LSP server. It is responsible for
//! handling all LSP requests and responses.
//!
//! For more, see the [LSP specification](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/)
//! as well as the architecture documentation in `packages/turbo-vsc`.

#![feature(box_patterns)]
// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]
#![deny(clippy::all)]
#![warn(clippy::unwrap_used)]

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::{self, Write as _},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicI64, Ordering},
    },
};

use itertools::Itertools;
use jsonc_parser::{
    CollectOptions,
    ast::{ObjectPropName, StringLit},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{
        mpsc, oneshot,
        watch::{Receiver, Sender},
    },
};
use turbopath::AbsoluteSystemPathBuf;
use turborepo_daemon::{
    DaemonClient, DaemonConnector, DaemonConnectorError, DaemonError, Paths as DaemonPaths,
};
use turborepo_ecosystems::inference::RepoState;
use turborepo_repository::{
    discovery,
    package_graph::{self, PackageName, RepositoryDiscoverySnapshot},
};
#[cfg(test)]
use turborepo_repository::{
    native_tasks::observation_from_package_json, package_graph::PackageGraph,
    package_json::PackageJson,
};
use url::Url;

const TURBO_EXTENDS: &str = "$TURBO_EXTENDS$";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Position {
    line: u32,
    character: u32,
}

#[cfg(test)]
impl Position {
    fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Range {
    start: Position,
    end: Position,
}

#[derive(Clone, Debug, Serialize)]
struct Location {
    uri: Url,
    range: Range,
}

impl Location {
    fn new(uri: Url, range: Range) -> Self {
        Self { uri, range }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct TextDocumentIdentifier {
    uri: Url,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextDocumentPositionParams {
    text_document: TextDocumentIdentifier,
    position: Position,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReferenceParams {
    text_document_position: TextDocumentPositionParams,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodeLensParams {
    text_document: TextDocumentIdentifier,
}

#[derive(Clone, Debug, Deserialize)]
struct CodeActionParams {
    context: CodeActionContext,
}

#[derive(Clone, Debug, Deserialize)]
struct CodeActionContext {
    diagnostics: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    root_uri: Option<Url>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DidOpenTextDocumentParams {
    text_document: TextDocumentItem,
}

#[derive(Clone, Debug, Deserialize)]
struct TextDocumentItem {
    uri: Url,
    text: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DidChangeTextDocumentParams {
    text_document: VersionedTextDocumentIdentifier,
    content_changes: Vec<TextDocumentContentChangeEvent>,
}

#[derive(Clone, Debug, Deserialize)]
struct VersionedTextDocumentIdentifier {
    uri: Url,
    version: i32,
}

#[derive(Clone, Debug, Deserialize)]
struct TextDocumentContentChangeEvent {
    range: Option<Range>,
    text: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DidSaveTextDocumentParams {
    text_document: TextDocumentIdentifier,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DidCloseTextDocumentParams {
    text_document: TextDocumentIdentifier,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(transparent)]
struct MessageType(u8);

impl MessageType {
    const ERROR: Self = Self(1);
    const WARNING: Self = Self(2);
    const INFO: Self = Self(3);
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(transparent)]
struct DiagnosticSeverity(u8);

impl DiagnosticSeverity {
    const ERROR: Self = Self(1);
    const HINT: Self = Self(4);
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(transparent)]
struct CompletionItemKind(u8);

impl CompletionItemKind {
    const FIELD: Self = Self(5);
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Diagnostic {
    range: Range,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<DiagnosticSeverity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    message: String,
}

#[derive(Clone, Debug, Serialize)]
struct CompletionItem {
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<CompletionItemKind>,
}

#[derive(Clone, Debug, Serialize)]
struct Command {
    title: String,
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<Vec<Value>>,
}

#[derive(Clone, Debug, Serialize)]
struct CodeLens {
    range: Range,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Command>,
}

#[derive(Default, Serialize)]
struct WorkspaceEdit {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PublishDiagnosticsParams {
    uri: Url,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<i32>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Deserialize)]
struct ApplyWorkspaceEditResponse {
    applied: bool,
}

#[derive(Clone, Default)]
struct TextBuffer {
    text: String,
}

impl TextBuffer {
    fn as_str(&self) -> &str {
        &self.text
    }

    fn line_of_byte(&self, byte: usize) -> usize {
        self.text
            .as_bytes()
            .iter()
            .take(byte.min(self.text.len()))
            .filter(|&&byte| byte == b'\n')
            .count()
    }

    fn byte_of_line(&self, line: usize) -> usize {
        if line == 0 {
            return 0;
        }
        let mut current_line = 0;
        for (index, byte) in self.text.bytes().enumerate() {
            if byte == b'\n' {
                current_line += 1;
                if current_line == line {
                    return index + 1;
                }
            }
        }
        self.text.len()
    }

    fn replace(&mut self, range: std::ops::Range<usize>, replacement: String) {
        let len = self.text.len();
        let mut start = range.start.min(len);
        let mut end = range.end.min(len);
        if start > end {
            std::mem::swap(&mut start, &mut end);
        }
        while start > 0 && !self.text.is_char_boundary(start) {
            start -= 1;
        }
        while end < len && !self.text.is_char_boundary(end) {
            end += 1;
        }
        self.text.replace_range(start..end, &replacement);
    }
}

impl From<String> for TextBuffer {
    fn from(text: String) -> Self {
        Self { text }
    }
}

impl From<&str> for TextBuffer {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_string(),
        }
    }
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }

    fn internal_error() -> Self {
        Self {
            code: -32603,
            message: "Internal error".to_string(),
        }
    }

    fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("Method not found: {method}"),
        }
    }

    fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    fn from_json(error: &Value) -> Self {
        Self {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Unknown error")
                .to_string(),
        }
    }
}

fn invalid_params(error: serde_json::Error) -> RpcError {
    RpcError::invalid_params(format!("invalid params: {error}"))
}

fn response_value<T: Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|error| RpcError::internal_error().with_message(error.to_string()))
}

fn write_message(message: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut stdout = turborepo_stdio::stdout().lock();
    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    stdout.write_all(header.as_bytes())?;
    stdout.write_all(&payload)?;
    stdout.flush()
}

type RpcResponse = Result<Value, RpcError>;
type PendingRequests = Arc<Mutex<HashMap<i64, oneshot::Sender<RpcResponse>>>>;

struct Client {
    pending: PendingRequests,
    next_id: AtomicI64,
}

impl Client {
    fn new(pending: PendingRequests) -> Self {
        Self {
            pending,
            next_id: AtomicI64::new(1),
        }
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = write_message(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        lock_or_recover(&self.pending).insert(id, sender);
        if let Err(error) = write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })) {
            lock_or_recover(&self.pending).remove(&id);
            return Err(RpcError::internal_error()
                .with_message(format!("failed to write request: {error}")));
        }
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(RpcError::internal_error().with_message("client connection closed")),
        }
    }

    async fn log_message(&self, message_type: MessageType, message: impl Into<String>) {
        self.notify(
            "window/logMessage",
            json!({ "type": message_type, "message": message.into() }),
        );
    }

    async fn show_message(&self, message_type: MessageType, message: impl Into<String>) {
        self.notify(
            "window/showMessage",
            json!({ "type": message_type, "message": message.into() }),
        );
    }

    async fn publish_diagnostics(
        &self,
        uri: Url,
        diagnostics: Vec<Diagnostic>,
        version: Option<i32>,
    ) {
        self.notify(
            "textDocument/publishDiagnostics",
            json!(PublishDiagnosticsParams {
                uri,
                version,
                diagnostics,
            }),
        );
    }

    async fn apply_edit(&self, edit: WorkspaceEdit) -> Result<ApplyWorkspaceEditResponse, String> {
        let result = self
            .request("workspace/applyEdit", json!({ "edit": edit }))
            .await
            .map_err(|error| error.message)?;
        serde_json::from_value(result).map_err(|error| error.to_string())
    }
}

async fn read_messages(
    mut reader: BufReader<tokio::io::Stdin>,
    pending: PendingRequests,
    incoming: mpsc::UnboundedSender<Value>,
) {
    loop {
        let mut content_length = None;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("Content-Length")
            {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
        let Some(length) = content_length else {
            continue;
        };
        let mut payload = vec![0u8; length];
        if reader.read_exact(&mut payload).await.is_err() {
            return;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&payload) else {
            continue;
        };
        if message.get("method").is_none() {
            if let Some(id) = message.get("id").and_then(Value::as_i64)
                && let Some(sender) = lock_or_recover(&pending).remove(&id)
            {
                let result = match message.get("error") {
                    Some(error) => Err(RpcError::from_json(error)),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = sender.send(result);
            }
            continue;
        }
        if incoming.send(message).is_err() {
            return;
        }
    }
}

/// Script source joined to identity and paths supplied by `PackageGraph`.
///
/// The parsed manifest remains a payload because LSP features need scripts and
/// source ranges. It is deliberately not consulted for package identity or
/// location after the graph has been built.
#[derive(Debug)]
struct LspPackage {
    /// `None` is a parsed compatibility source that repository knowledge did
    /// not represent (notably an unnamed workspace).
    identity: Option<PackageName>,
    source_path: AbsoluteSystemPathBuf,
    source: Option<String>,
    tasks: Vec<String>,
}

#[cfg(test)]
#[derive(Debug)]
struct PackageSource {
    text: String,
    package_json: PackageJson,
}

#[derive(Debug, Default)]
struct LspPackages {
    packages: Vec<LspPackage>,
    /// Derived once per package snapshot. Every relevant document change
    /// reuses it instead of rebuilding the index from scratch.
    task_index: OnceLock<HashMap<String, Vec<Option<String>>>>,
}

#[cfg(test)]
fn task_names_from_package_json(identity: &PackageName, package_json: &PackageJson) -> Vec<String> {
    observation_from_package_json(identity.as_str(), package_json)
        .tasks
        .into_iter()
        .filter(|task| task.script().is_some())
        .map(|task| task.name().to_string())
        .collect()
}

impl LspPackages {
    #[cfg(test)]
    fn from_graph(
        graph: &PackageGraph,
        mut sources: HashMap<AbsoluteSystemPathBuf, PackageSource>,
    ) -> Self {
        let mut packages = Vec::with_capacity(sources.len());
        for (identity, _) in graph.package_scope_directories() {
            let Some(definition_path) = graph.package_definition_path(&identity) else {
                continue;
            };
            let definition_path = graph.repo_root().resolve(definition_path);
            // Remove every graph-owned source before feature filtering. An
            // aggregate or native package must not reappear as an unscoped JS
            // compatibility package.
            let Some(source) = sources.remove(&definition_path) else {
                continue;
            };
            // Presence in `sources` proves this authoritative definition was
            // parsed as package.json; provenance does not determine LSP
            // package capabilities.
            if graph.is_aggregate_scope(&identity) {
                continue;
            }
            packages.push(LspPackage {
                tasks: task_names_from_package_json(&identity, &source.package_json),
                identity: Some(identity),
                source_path: definition_path,
                source: Some(source.text),
            });
        }

        packages.extend(sources.into_iter().map(|(source_path, source)| LspPackage {
            identity: None,
            source_path,
            tasks: task_names_from_package_json(&PackageName::Root, &source.package_json),
            source: Some(source.text),
        }));
        Self::new(packages)
    }

    #[cfg(test)]
    fn unscoped(sources: HashMap<AbsoluteSystemPathBuf, PackageSource>) -> Self {
        Self::new(
            sources
                .into_iter()
                .map(|(source_path, source)| LspPackage {
                    identity: None,
                    source_path,
                    tasks: task_names_from_package_json(&PackageName::Root, &source.package_json),
                    source: Some(source.text),
                })
                .collect(),
        )
    }

    fn new(mut packages: Vec<LspPackage>) -> Self {
        packages.sort_by(|left, right| {
            package_sort_key(left)
                .cmp(&package_sort_key(right))
                .then_with(|| left.source_path.cmp(&right.source_path))
        });
        Self {
            packages,
            task_index: OnceLock::new(),
        }
    }

    fn from_repository_discovery(response: RepositoryDiscoverySnapshot) -> Self {
        Self::new(
            response
                .scopes
                .into_iter()
                .map(|scope| {
                    let source_path = scope.manifest_path;
                    let identity = scope.name;
                    let source = std::fs::read_to_string(&source_path).ok();
                    LspPackage {
                        identity: Some(identity),
                        source_path,
                        source,
                        tasks: scope.tasks,
                    }
                })
                .collect(),
        )
    }

    fn observed_task_names(package: &LspPackage) -> &[String] {
        &package.tasks
    }

    fn task_index(&self) -> &HashMap<String, Vec<Option<String>>> {
        self.task_index.get_or_init(|| {
            let mut tasks = HashMap::<String, Vec<Option<String>>>::new();
            // Identity membership must be O(1): with P packages sharing S
            // scripts, rescanning the accumulated identities for every
            // observation costs S * P * (P - 1) / 2 comparisons.
            let mut seen = HashSet::<(&str, Option<&str>)>::new();
            for package in &self.packages {
                let identity = package.identity.as_ref().map(PackageName::as_str);
                for script in Self::observed_task_names(package) {
                    if seen.insert((script.as_str(), identity)) {
                        tasks
                            .entry(script.clone())
                            .or_default()
                            .push(identity.map(str::to_string));
                    }
                }
            }
            tasks
        })
    }

    fn completion_labels(&self) -> Vec<String> {
        let qualified = self.packages.iter().flat_map(|package| {
            package.identity.iter().flat_map(|identity| {
                Self::observed_task_names(package)
                    .iter()
                    .map(move |script| format!("{}#{script}", identity.as_str()))
            })
        });
        let tasks = self
            .packages
            .iter()
            .flat_map(Self::observed_task_names)
            .cloned();

        qualified.chain(tasks).unique().collect()
    }

    fn references(&self, referenced_task: &str) -> Vec<Location> {
        let (requested_package, task) = referenced_task
            .rsplit_once('#')
            .map(|(package, task)| (Some(package), task))
            .unwrap_or((None, referenced_task));

        self.packages
            .iter()
            .filter(|package| {
                requested_package.is_none_or(|requested| {
                    package
                        .identity
                        .as_ref()
                        .is_some_and(|identity| requested == identity.as_str())
                }) && Self::observed_task_names(package)
                    .iter()
                    .any(|name| name == task)
            })
            .filter_map(|package| {
                // Native task locations are not yet normalized into repository
                // knowledge. JavaScript source remains optional enrichment.
                let source = package.source.as_deref()?;
                let parse =
                    jsonc_parser::parse_to_ast(source, &Default::default(), &Default::default())
                        .ok()?;
                let range = parse
                    .value
                    .as_ref()?
                    .as_object()?
                    .get_object("scripts")?
                    .properties
                    .iter()
                    .find_map(|property| match &property.name {
                        ObjectPropName::String(name) if name.value.as_ref() == task => {
                            Some(name.range)
                        }
                        _ => None,
                    })?;
                let rope = TextBuffer::from(source);
                let range = convert_ranges(&rope, range);
                let uri = Url::from_file_path(&package.source_path).ok()?;
                Some(Location::new(uri, range))
            })
            .collect()
    }
}

#[derive(Debug, Default)]
struct LspPackageCache(Mutex<Option<Arc<LspPackages>>>);

impl LspPackageCache {
    fn get(&self) -> Option<Arc<LspPackages>> {
        lock_or_recover(&self.0).clone()
    }

    fn set(&self, packages: Arc<LspPackages>) {
        *lock_or_recover(&self.0) = Some(packages);
    }

    fn invalidate(&self) {
        lock_or_recover(&self.0).take();
    }
}

/// Upper bound on remembered glob validations. Typing a new glob adds one
/// entry per keystroke, so the cache is cleared instead of growing past this.
const GLOB_VALIDATION_CACHE_LIMIT: usize = 1024;

/// Remembers whether each glob expression in a `turbo.json` builds.
///
/// Validating a glob builds its matcher, which compiles a regular expression.
/// That dominates re-validating a `turbo.json` on every edit, while the result
/// depends only on the expression, so unchanged globs reuse it.
#[derive(Debug, Default)]
struct GlobValidationCache(Mutex<HashMap<String, Option<String>>>);

impl GlobValidationCache {
    /// Returns the build error for `expression` if it is not a valid glob.
    fn error(&self, expression: &str) -> Option<String> {
        if let Some(error) = lock_or_recover(&self.0).get(expression) {
            return error.clone();
        }
        let error = globwalk::PatternSet::new(&[expression], &[] as &[&str])
            .exact_matcher()
            .err()
            .map(|error| error.to_string());
        let mut cache = lock_or_recover(&self.0);
        if cache.len() >= GLOB_VALIDATION_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(expression.to_string(), error.clone());
        error
    }
}

#[cfg(test)]
fn retain_unique_named(package_jsons: &mut HashMap<AbsoluteSystemPathBuf, PackageJson>) {
    let counts = package_jsons
        .values()
        .filter_map(|package_json| {
            package_json
                .name
                .as_ref()
                .map(|name| name.as_str().to_string())
        })
        .counts();
    package_jsons.retain(|_, package_json| {
        package_json
            .name
            .as_ref()
            .is_some_and(|name| counts.get(name.as_str()) == Some(&1))
    });
}

fn package_sort_key(package: &LspPackage) -> (u8, &str) {
    match package.identity.as_ref() {
        Some(PackageName::Root) => (0, ""),
        Some(PackageName::Other(identity)) => (1, identity),
        None => (2, ""),
    }
}

struct Backend {
    client: Client,
    repo_root: Arc<Mutex<Option<AbsoluteSystemPathBuf>>>,
    files: Mutex<HashMap<Url, TextBuffer>>,
    initializer: Sender<Option<DaemonClient<DaemonConnector>>>,
    daemon: Receiver<Option<DaemonClient<DaemonConnector>>>,
    packages: LspPackageCache,
    glob_validation: GlobValidationCache,

    // this is only used for turbo optimize
    pidlock: Mutex<Option<pidlock::Pidlock>>,
}

pub fn run_lsp_server() {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            turborepo_stdio::stderrln!("failed to build tokio runtime: {err}");
            return;
        }
    };

    runtime.block_on(run_lsp());
}

pub async fn run_lsp() {
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let (incoming, mut messages) = mpsc::unbounded_channel();
    let reader = BufReader::new(tokio::io::stdin());
    tokio::spawn(read_messages(reader, pending.clone(), incoming));

    let backend = Backend::new(Client::new(pending));
    while let Some(message) = messages.recv().await {
        if backend.handle_message(message).await {
            break;
        }
    }
}

impl Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<Value, RpcError> {
        if let Some(uri) = params.root_uri {
            if uri.scheme() != "file" {
                return Err(RpcError::invalid_params("root is not a local file"));
            }

            let repo_root = uri
                .to_file_path()
                .map_err(|_| RpcError::invalid_params("root is not a local file"))?;
            let repo_root = repo_root
                .as_os_str()
                .to_str()
                .ok_or(RpcError::invalid_params("root is not a valid utf-8 path"))?;

            // convert uri file:///absolute-path to AbsoluteSystemPathBuf
            let repo_root = AbsoluteSystemPathBuf::new(repo_root)
                .map_err(|_| RpcError::invalid_params("root is not an absolute path"))?;

            // Walk up from the editor's root_uri to find the actual monorepo
            // root. In multi-root VSCode workspaces the editor can send a
            // subdirectory, which would cause the daemon to start with the
            // wrong root and write cookie files in the wrong location.
            let repo_root = match RepoState::infer(&repo_root) {
                Ok(state) => state.root,
                Err(_) => repo_root,
            };

            self.packages.invalidate();
            lock_or_recover(&self.repo_root).replace(repo_root.clone());

            let paths = DaemonPaths::from_repo_root(&repo_root).map_err(|err| {
                let mut error = RpcError::internal_error();
                error.message = format!("failed to construct daemon paths: {err}");
                error
            })?;

            let daemon = async {
                let mut retries = 0;
                loop {
                    let can_start_server = true;
                    let can_kill_server = true;
                    let result = async {
                        let connector = DaemonConnector::new(
                            can_start_server,
                            can_kill_server,
                            &repo_root,
                            None,
                        )?;
                        connector.connect().await
                    }
                    .await;
                    match result {
                        Ok(daemon) => break Ok(daemon),
                        Err(_) if retries < 5 => {
                            retries += 1;
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                        Err(err) => break Err(err),
                    }
                }
            };
            let (_, daemon) = tokio::join!(
                self.client
                    .log_message(MessageType::INFO, format!("root uri: {}", paths.sock_file),),
                daemon
            );

            let daemon = match daemon {
                Ok(daemon) => daemon,
                Err(DaemonConnectorError::Handshake(box DaemonError::VersionMismatch(message))) => {
                    self.client
                        .show_message(
                            MessageType::ERROR,
                            "Pre-2.0 versions of turborepo are not compatible with 2.0 or later \
                             of the extension. If you do not plan to update to turbo 2.0, please \
                             ensure you install the latest 1.0 version of the extension in this \
                             workspace.",
                        )
                        .await;
                    self.client
                        .log_message(
                            MessageType::ERROR,
                            format!("version mismatch when connecting to daemon: {message}"),
                        )
                        .await;

                    // in this case, just say we don't support any features
                    return Ok(json!({ "capabilities": {} }));
                }
                Err(e) => {
                    self.client
                        .show_message(
                            MessageType::ERROR,
                            "Turborepo language server failed to connect to the daemon. See the \
                             output for details.",
                        )
                        .await;
                    self.client
                        .log_message(
                            MessageType::ERROR,
                            format!("failed to connect to daemon: {e}"),
                        )
                        .await;
                    return Ok(json!({ "capabilities": {} }));
                }
            };

            self.initializer
                .send(Some(daemon))
                .map_err(|_| RpcError::internal_error())?;

            let mut lock = pidlock::Pidlock::new(paths.lsp_pid_file.as_std_path().to_owned());

            match lock.acquire() {
                Ok(()) => {
                    *lock_or_recover(&self.pidlock) = Some(lock);
                }
                Err(pidlock::PidlockError::AlreadyOwned) => {
                    // Another LSP instance (e.g., another VSCode window) already holds the lock.
                    // This lock is only used for exclusive optimize features, so proceed without
                    // it.
                    self.client
                        .log_message(
                            MessageType::INFO,
                            "another LSP instance holds lock; continuing without exclusive \
                             optimize features.",
                        )
                        .await;
                }
                Err(e) => {
                    self.client
                        .show_message(
                            MessageType::ERROR,
                            "Turborepo language server failed to initialize. See the output for \
                             details.",
                        )
                        .await;
                    self.client
                        .log_message(
                            MessageType::ERROR,
                            format!("Failed to acquire pidlock: {e}"),
                        )
                        .await;
                    return Ok(json!({ "capabilities": {} }));
                }
            }
        }

        Ok(json!({
            "capabilities": {
                "textDocumentSync": 2,
                "completionProvider": {
                    "resolveProvider": false,
                    "triggerCharacters": ["."],
                },
                "executeCommandProvider": {
                    "commands": [],
                },
                "workspace": {
                    "workspaceFolders": {
                        "supported": true,
                        "changeNotifications": true,
                    },
                },
                "codeLensProvider": {},
                "codeActionProvider": {
                    "codeActionKinds": ["quickfix"],
                },
                "referencesProvider": {},
            },
        }))
    }

    /// Find which projects / scripts are affected by a given pipeline item
    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>, RpcError> {
        self.client
            .log_message(MessageType::INFO, "references!")
            .await;

        let Some(referenced_task) = ({
            let rope = {
                let map = lock_or_recover(&self.files);
                match map.get(&params.text_document_position.text_document.uri) {
                    Some(files) => files,
                    None => return Ok(None),
                }
                .to_owned() // cloning is cheap
            };

            let text = rope.as_str();
            let parse = jsonc_parser::parse_to_ast(
                text,
                &CollectOptions {
                    comments: true,
                    tokens: true,
                },
                &Default::default(),
            );

            // iterate pipeline items, and see if any of their ranges intersect
            // with the reference request's position
            let parse = match parse {
                Ok(parse) => parse,
                Err(_err) => {
                    // if it is not a valid json, then there are no references
                    return Ok(None);
                }
            };

            parse
                .value
                .as_ref()
                .and_then(|v| v.as_object())
                .and_then(|o| o.get_object("tasks"))
                .map(|p| p.properties.iter())
                .into_iter()
                .flatten()
                .find_map(|task| {
                    let mut range = task.range;
                    range.start += 1; // account for quote
                    let key_range = range.start + task.name.as_str().len();
                    range.end = key_range;

                    // convert ast range to lsp range
                    let lsp_range = convert_ranges(&rope, range);

                    if lsp_range.start < params.text_document_position.position
                        && lsp_range.end > params.text_document_position.position
                    {
                        Some(task.name.as_str().to_string())
                    } else {
                        None
                    }
                })
        }) else {
            // no overlap with any task definitions, exit
            return Ok(None);
        };

        self.client
            .log_message(
                MessageType::INFO,
                format!("finding references for {referenced_task:?}"),
            )
            .await;

        let packages = match self.package_discovery().await {
            Ok(packages) => packages,
            Err(e) => {
                self.client
                    .log_message(MessageType::WARNING, e.to_string())
                    .await;

                // there aren't really any other errors we can return here, other than
                // an internal error
                let mut error = RpcError::internal_error();
                error.message = "failed to get package list from the daemon".to_string();
                return Err(error);
            }
        };

        Ok(Some(packages.references(&referenced_task)))
    }

    /// Add code lens items for running a particular task in the turbo.json
    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>, RpcError> {
        self.client
            .log_message(MessageType::INFO, "code lens!")
            .await;

        let rope = {
            let map = lock_or_recover(&self.files);
            match map.get(&params.text_document.uri) {
                Some(files) => files,
                None => return Ok(None),
            }
            .to_owned() // cloning is cheap
        };

        let text = rope.as_str();
        let parse = jsonc_parser::parse_to_ast(
            text,
            &CollectOptions {
                comments: true,
                tokens: true,
            },
            &Default::default(),
        );

        let parse = match parse {
            Ok(parse) => parse,
            Err(_err) => {
                // todo: do we error here?
                // self.client
                //     .log_message(MessageType::ERROR, format!("{:?}", err))
                //     .await;
                return Ok(None);
            }
        };

        let pipeline = parse
            .value
            .as_ref()
            .and_then(|v| v.as_object())
            .and_then(|o| o.get_object("tasks"))
            .map(|p| p.properties.iter())
            .into_iter()
            .flatten();

        let mut tasks = vec![];
        for task in pipeline {
            let mut range = task.range;
            range.start += 1; // account for quote
            let key_range = range.start + task.name.as_str().len();
            range.end = key_range;

            tasks.push(CodeLens {
                command: Some(Command {
                    title: format!("Run {}", task.name.as_str()),
                    command: "turbo.run".to_string(),
                    arguments: Some(vec![Value::String(task.name.as_str().to_string())]),
                }),
                range: convert_ranges(&rope, range),
            });
        }

        Ok(Some(tasks))
    }

    /// Given a list of diagnistics that we previously reported, produce code
    /// actions that the user can run
    async fn code_action(&self, params: CodeActionParams) -> Result<Option<Vec<Value>>, RpcError> {
        self.client
            .log_message(MessageType::INFO, format!("{params:#?}"))
            .await;

        let mut code_actions = vec![];

        for diag in params.context.diagnostics {
            if diag.get("code").and_then(Value::as_str) != Some("deprecated:env-var") {
                continue;
            }
            code_actions.push(json!({
                "title": "Apply codemod",
                "command": {
                    "title": "Apply codemod",
                    "command": "turbo.codemod",
                    "arguments": ["migrate-env-var-dependencies"],
                },
                "diagnostics": [diag],
                "kind": "quickfix",
                "isPreferred": true,
            }));
        }

        Ok(Some(code_actions))
    }

    async fn initialized(&self) {
        self.client
            .log_message(MessageType::INFO, "initialized!")
            .await;
    }

    async fn shutdown(&self) -> Result<(), RpcError> {
        Ok(())
    }

    async fn did_change_workspace_folders(&self) {
        self.packages.invalidate();
        self.client
            .log_message(MessageType::INFO, "workspace folders changed!")
            .await;
    }

    async fn did_change_configuration(&self) {
        self.packages.invalidate();
        self.client
            .log_message(MessageType::INFO, "configuration changed!")
            .await;
    }

    async fn did_change_watched_files(&self) {
        self.packages.invalidate();
        self.client
            .log_message(MessageType::INFO, "watched files have changed!")
            .await;
    }

    async fn execute_command(&self) -> Result<Option<Value>, RpcError> {
        self.client
            .log_message(MessageType::INFO, "command executed!")
            .await;

        match self.client.apply_edit(WorkspaceEdit::default()).await {
            Ok(res) if res.applied => self.client.log_message(MessageType::INFO, "applied").await,
            Ok(_) => self.client.log_message(MessageType::INFO, "rejected").await,
            Err(err) => self.client.log_message(MessageType::ERROR, err).await,
        }

        Ok(None)
    }

    /// Add an entry to the list of ropes for a newly opened file
    async fn did_open(&self, document: DidOpenTextDocumentParams) {
        self.client
            .log_message(
                MessageType::INFO,
                format!("file opened: {}", document.text_document.uri),
            )
            .await;

        let rope = TextBuffer::from(document.text_document.text);

        {
            let mut map = lock_or_recover(&self.files);
            map.insert(document.text_document.uri.clone(), rope.clone());
        }

        self.handle_file_update(document.text_document.uri, Some(rope), None)
            .await;
    }

    /// Modify the rope that we have in memory to reflect the changes that were
    /// made to the buffer in the editor
    async fn did_change(&self, document: DidChangeTextDocumentParams) {
        self.client
            .log_message(
                MessageType::INFO,
                format!("file changed: {}", document.text_document.uri),
            )
            .await;

        let updated_rope = {
            let mut map = lock_or_recover(&self.files);
            let rope = map.entry(document.text_document.uri.clone()).or_default();

            for change in document.content_changes {
                match change.range {
                    Some(range) => {
                        let start_offset = rope.byte_of_line(range.start.line as usize)
                            + range.start.character as usize;
                        let end_offset = rope.byte_of_line(range.end.line as usize)
                            + range.end.character as usize;

                        rope.replace(start_offset..end_offset, change.text);
                    }
                    None => *rope = TextBuffer::from(change.text),
                }
            }

            rope.clone()
        };

        self.handle_file_update(
            document.text_document.uri,
            Some(updated_rope),
            Some(document.text_document.version),
        )
        .await;
    }

    async fn did_save(&self, document: DidSaveTextDocumentParams) {
        self.packages.invalidate();
        self.client
            .log_message(
                MessageType::INFO,
                format!("file saved: {}", document.text_document.uri),
            )
            .await;
    }

    async fn did_close(&self, document: DidCloseTextDocumentParams) {
        self.client
            .log_message(
                MessageType::INFO,
                format!("file closed: {}", document.text_document.uri),
            )
            .await;
    }

    /// Provide intellisense completions for package / task names
    ///
    /// - get all packages
    /// - get all package jsons
    /// - produce all unique script names
    /// - flatmap producing all package#script combos
    /// - chain them
    async fn completion(&self) -> Result<Option<Vec<CompletionItem>>, RpcError> {
        let packages = self
            .package_discovery()
            .await
            .map_err(|_e| RpcError::internal_error())?;

        let items = packages
            .completion_labels()
            .into_iter()
            .map(|label| CompletionItem {
                label,
                kind: Some(CompletionItemKind::FIELD),
            })
            .collect();

        Ok(Some(items))
    }

    async fn handle_message(&self, message: Value) -> bool {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return false;
        };
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if let Some(id) = id {
            let response = match self.handle_request(method, params).await {
                Ok(result) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }),
                Err(error) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": error.code,
                        "message": error.message,
                    },
                }),
            };
            let _ = write_message(&response);
            false
        } else {
            self.handle_notification(method, params).await
        }
    }

    async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => {
                let params: InitializeParams =
                    serde_json::from_value(params).map_err(invalid_params)?;
                self.initialize(params).await
            }
            "shutdown" => {
                self.shutdown().await?;
                Ok(Value::Null)
            }
            "textDocument/references" => {
                let params: ReferenceParams =
                    serde_json::from_value(params).map_err(invalid_params)?;
                response_value(self.references(params).await?)
            }
            "textDocument/codeLens" => {
                let params: CodeLensParams =
                    serde_json::from_value(params).map_err(invalid_params)?;
                response_value(self.code_lens(params).await?)
            }
            "textDocument/codeAction" => {
                let params: CodeActionParams =
                    serde_json::from_value(params).map_err(invalid_params)?;
                response_value(self.code_action(params).await?)
            }
            "textDocument/completion" => response_value(self.completion().await?),
            "workspace/executeCommand" => response_value(self.execute_command().await?),
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    async fn handle_notification(&self, method: &str, params: Value) -> bool {
        match method {
            "exit" => return true,
            "initialized" => self.initialized().await,
            "workspace/didChangeWorkspaceFolders" => self.did_change_workspace_folders().await,
            "workspace/didChangeConfiguration" => self.did_change_configuration().await,
            "workspace/didChangeWatchedFiles" => self.did_change_watched_files().await,
            "textDocument/didOpen" => {
                if let Ok(params) = serde_json::from_value(params) {
                    self.did_open(params).await;
                }
            }
            "textDocument/didChange" => {
                if let Ok(params) = serde_json::from_value(params) {
                    self.did_change(params).await;
                }
            }
            "textDocument/didSave" => {
                if let Ok(params) = serde_json::from_value(params) {
                    self.did_save(params).await;
                }
            }
            "textDocument/didClose" => {
                if let Ok(params) = serde_json::from_value(params) {
                    self.did_close(params).await;
                }
            }
            _ => {}
        }
        false
    }
}

impl Backend {
    fn new(client: Client) -> Self {
        let (rx, tx) = tokio::sync::watch::channel(None);

        Self {
            client,
            repo_root: Arc::new(Mutex::new(None)),
            files: Mutex::new(HashMap::new()),
            initializer: rx,
            daemon: tx,
            packages: LspPackageCache::default(),
            glob_validation: GlobValidationCache::default(),

            pidlock: Mutex::new(None),
        }
    }

    #[expect(
        clippy::result_large_err,
        reason = "retain structured repository discovery errors for LSP"
    )]
    async fn package_discovery(&self) -> Result<Arc<LspPackages>, package_graph::Error> {
        if let Some(packages) = self.packages.get() {
            return Ok(packages);
        }
        if lock_or_recover(&self.repo_root).is_none() {
            return Err(package_graph::Error::Discovery(
                discovery::Error::Unavailable,
            ));
        }
        let daemon = {
            let mut daemon = self.daemon.clone();
            let daemon = daemon
                .wait_for(|d| d.is_some())
                .await
                .map_err(|_| package_graph::Error::Discovery(discovery::Error::Unavailable))?;
            let Some(daemon) = daemon.as_ref() else {
                return Err(package_graph::Error::Discovery(
                    discovery::Error::Unavailable,
                ));
            };
            daemon.clone()
        };

        let mut daemon = daemon;
        let response = daemon
            .discover_repository_blocking()
            .await
            .map_err(|error| {
                package_graph::Error::Discovery(discovery::Error::Failed(Box::new(error)))
            })?;
        let packages = Arc::new(LspPackages::from_repository_discovery(response));
        self.packages.set(packages.clone());
        Ok(packages)
    }

    /// Handle a file update to a rope, emitting diagnostics if necessary.
    async fn handle_file_update(&self, uri: Url, rope: Option<TextBuffer>, version: Option<i32>) {
        let rope = match rope {
            Some(rope) => rope,
            None => match lock_or_recover(&self.files).get(&uri) {
                Some(files) => files,
                None => return,
            }
            .clone(),
        };

        let contents = rope.as_str();

        let packages = self.package_discovery().await;
        let tasks = packages.as_ref().map(|packages| packages.task_index());

        // we still want to emit diagnostics if we can't infer tasks
        let tasks_and_packages = tasks.map(|tasks| {
            (
                tasks,
                tasks
                    .values()
                    .flatten()
                    .flatten()
                    .map(|s| s.as_str())
                    .unique()
                    .collect::<HashSet<_>>(),
            )
        });

        let mut diagnostics = vec![];

        // ParseResult cannot be sent across threads, so we must ensure it is dropped
        // before we send the diagnostics. easiest way is just to scope it
        {
            let parse =
                jsonc_parser::parse_to_ast(contents, &Default::default(), &Default::default());

            let parse = match parse {
                Ok(parse) => parse,
                Err(_) => return, // if it is not a valid json, then there are no diagnostics
            };

            let object = parse.value.as_ref().and_then(|v| v.as_object());

            let mut globs = vec![];

            globs.extend(
                object
                    .and_then(|o| o.get_array("globalDependencies"))
                    .map(|d| &d.elements)
                    .into_iter()
                    .flatten(),
            );

            let tasks_object = object.and_then(|o| o.get_object("tasks"));

            let pipeline = tasks_object.map(|p| p.properties.iter());

            let transit_nodes = tasks_object
                .map(collect_transit_node_tasks)
                .unwrap_or_default();

            for property in pipeline.into_iter().flatten() {
                let mut object_range = property.range;
                object_range.start += 1; // account for quote
                let object_key_range = object_range.start + property.name.as_str().len();
                object_range.end = object_key_range;

                if let (Ok((tasks, packages)), ObjectPropName::String(name)) =
                    (&tasks_and_packages, &property.name)
                {
                    report_invalid_packages_and_tasks(
                        tasks,
                        &transit_nodes,
                        packages,
                        &rope,
                        &mut diagnostics,
                        name,
                    );
                }

                // inputs, outputs
                globs.extend(
                    ["inputs", "outputs"]
                        .iter()
                        .filter_map(|s| {
                            property
                                .value
                                .as_object()
                                .and_then(|o| o.get_array(s))
                                .map(|a| &a.elements)
                        })
                        .flatten(),
                );

                // dependsOn
                if let Some(array) = property
                    .value
                    .as_object()
                    .and_then(|o| o.get_array("dependsOn"))
                {
                    for depends_on in &array.elements {
                        if let Some(string) = depends_on.as_string_lit().cloned() {
                            if is_turbo_extends_sentinel(&string) {
                                continue;
                            }

                            let suffix = if let Some(suffix) = strip_lit_prefix(&string, "^") {
                                diagnostics.push(Diagnostic {
                                    message: format!(
                                        "The '^' means \"run the `{}` task in the package's \
                                         dependencies before this one\"",
                                        suffix.value,
                                    ),
                                    range: convert_ranges(
                                        &rope,
                                        collapse_string_range(string.range),
                                    ),
                                    severity: Some(DiagnosticSeverity::HINT),
                                    ..Default::default()
                                });
                                suffix
                            } else {
                                // prevent task from depending on itself, if it is not a '^' task
                                if string.value == property.name.as_str() {
                                    diagnostics.push(Diagnostic {
                                        message: "A task cannot depend on itself.".to_string(),
                                        range: convert_ranges(&rope, string.range),
                                        severity: Some(DiagnosticSeverity::ERROR),
                                        code: Some("turbo:self-dependency".to_string()),
                                        ..Default::default()
                                    });
                                    continue;
                                }

                                string
                            };

                            let suffix = if let Some(suffix) = strip_lit_prefix(&suffix, "$") {
                                diagnostics.push(Diagnostic {
                                    message: "The $ syntax is deprecated. Please apply the \
                                              codemod."
                                        .to_string(),
                                    range: convert_ranges(
                                        &rope,
                                        collapse_string_range(suffix.range),
                                    ),
                                    severity: Some(DiagnosticSeverity::ERROR),
                                    code: Some("deprecated:env-var".to_string()),
                                    ..Default::default()
                                });
                                suffix
                            } else {
                                suffix
                            };

                            if let Ok((tasks, packages)) = &tasks_and_packages {
                                report_invalid_packages_and_tasks(
                                    tasks,
                                    &transit_nodes,
                                    packages,
                                    &rope,
                                    &mut diagnostics,
                                    &suffix,
                                );
                            }
                        }
                    }
                }
            }

            for glob in globs {
                // read string and parse glob
                if let Some(string) = glob.as_string_lit() {
                    let expression = string.value.strip_prefix('!').unwrap_or(&string.value); // strip the negation
                    if let Some(error) = self.glob_validation.error(expression) {
                        diagnostics.push(Diagnostic {
                            message: format!("Invalid glob: {error}"),
                            range: convert_ranges(&rope, collapse_string_range(string.range)),
                            severity: Some(DiagnosticSeverity::ERROR),
                            ..Default::default()
                        });
                    }
                }
            }
        }

        self.client
            .publish_diagnostics(uri, diagnostics, version)
            .await;
    }
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn convert_ranges(rope: &TextBuffer, range: jsonc_parser::common::Range) -> Range {
    let start_line = rope.line_of_byte(range.start);
    let end_line = rope.line_of_byte(range.end);

    Range {
        start: Position {
            line: start_line as u32,
            character: (range.start - rope.byte_of_line(start_line)) as u32,
        },
        end: Position {
            line: end_line as u32,
            character: (range.end - rope.byte_of_line(end_line)) as u32,
        },
    }
}

fn strip_lit_prefix<'a>(s: &'a StringLit<'a>, prefix: &str) -> Option<StringLit<'a>> {
    s.value
        .strip_prefix(prefix)
        .map(Cow::Borrowed)
        .map(|stripped| StringLit {
            value: stripped,
            range: jsonc_parser::common::Range {
                start: s.range.start + prefix.len(),
                end: s.range.end,
            },
        })
}

fn is_turbo_extends_sentinel(string: &StringLit<'_>) -> bool {
    string.value == TURBO_EXTENDS
}

fn collect_transit_node_tasks(tasks: &jsonc_parser::ast::Object<'_>) -> HashSet<String> {
    tasks
        .properties
        .iter()
        .filter_map(|property| {
            let task = property.name.as_str();
            let dependency = format!("^{task}");
            let depends_on = property.value.as_object()?.get_array("dependsOn")?;

            depends_on
                .elements
                .iter()
                .filter_map(|value| value.as_string_lit())
                .any(|value| value.value == dependency)
                .then(|| task.to_string())
        })
        .collect()
}

/// remove quotes from a string range
fn collapse_string_range(range: jsonc_parser::common::Range) -> jsonc_parser::common::Range {
    jsonc_parser::common::Range {
        start: range.start + 1,
        end: range.end - 1,
    }
}

fn report_invalid_packages_and_tasks(
    tasks: &HashMap<String, Vec<Option<String>>>,
    transit_nodes: &HashSet<String>,
    packages: &HashSet<&str>,
    rope: &TextBuffer,
    diagnostics: &mut Vec<Diagnostic>,
    package_task: &StringLit,
) {
    let (package, task) = package_task
        .value
        .split_once('#') // turbo packages may not have # in them
        .map(|(p, t)| (Some(p), t))
        .unwrap_or((None, &package_task.value));

    let range = convert_ranges(rope, collapse_string_range(package_task.range));

    match (tasks.get(task), package) {
        // we specified a package, but that package doesn't exist
        (_, Some(package)) if !packages.contains(&package) => {
            diagnostics.push(Diagnostic {
                message: format!("The package `{package}` does not exist in {packages:?}"),
                range,
                severity: Some(DiagnosticSeverity::ERROR),
                code: Some("turbo:no-such-package".to_string()),
                ..Default::default()
            });
        }
        // that task exists, and we have a package defined, but the task
        // doesn't exist in that
        // package
        (Some(list), Some(package))
            if !list
                .iter()
                .filter_map(|s| s.as_ref().map(|s| s.as_str()))
                .contains(&package) =>
        {
            diagnostics.push(Diagnostic {
                message: format!("The task `{task}` does not exist in the package `{package}`."),
                range,
                severity: Some(DiagnosticSeverity::ERROR),
                code: Some("turbo:no-such-task-in-package".to_string()),
                ..Default::default()
            });
        }
        // transit nodes are configured tasks that intentionally do not have a
        // matching package script.
        (None, None) if transit_nodes.contains(task) => {}
        // the task doesn't exist anywhere, so we have a problem
        (None, None) => {
            diagnostics.push(Diagnostic {
                message: format!("The task `{task}` does not exist."),
                range,
                severity: Some(DiagnosticSeverity::ERROR),
                code: Some("turbo:no-such-task".to_string()),
                ..Default::default()
            });
        }
        // we have specified a package, but the task doesn't exist at
        // all
        (None, Some(package)) => {
            diagnostics.push(Diagnostic {
                message: format!("The task `{task}` does not exist in the package `{package}`."),
                range,
                severity: Some(DiagnosticSeverity::ERROR),
                code: Some("turbo:no-such-task".to_string()),
                ..Default::default()
            });
        }
        // task exists in a given package, so we're good
        (Some(_), Some(_)) => {}
        // the task exists and we haven't specified a package, so we're
        // good
        (Some(_), None) => {}
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::{
        borrow::Cow,
        collections::{HashMap, HashSet},
        sync::Arc,
    };

    use jsonc_parser::{ast::StringLit, common::Range};
    use serde_json::json;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_repository::{
        package_graph::PackageName, package_json::PackageJson, package_manager::JsPackageManager,
    };

    use super::{
        Diagnostic, GLOB_VALIDATION_CACHE_LIMIT, GlobValidationCache, LspPackageCache, LspPackages,
        PackageSource, Position, TextBuffer, collect_transit_node_tasks, is_turbo_extends_sentinel,
        report_invalid_packages_and_tasks, retain_unique_named,
    };

    struct TestRepository {
        _temp_dir: tempfile::TempDir,
        root: AbsoluteSystemPathBuf,
    }

    impl TestRepository {
        fn new() -> Self {
            let temp_dir = tempfile::tempdir().expect("temp directory");
            let root =
                AbsoluteSystemPathBuf::new(temp_dir.path().to_str().expect("UTF-8 temp directory"))
                    .expect("absolute temp directory");
            Self {
                _temp_dir: temp_dir,
                root,
            }
        }

        async fn lsp_packages(
            &self,
            root_source: &str,
            workspaces: &[(&str, &str)],
        ) -> LspPackages {
            let root_path = self.root.join_component("package.json");
            let root_package_json = parse_package_json(root_source, &root_path);
            let mut package_jsons = HashMap::new();
            let mut sources = HashMap::from([(
                root_path,
                PackageSource {
                    text: root_source.to_string(),
                    package_json: root_package_json.clone(),
                },
            )]);

            for (relative_path, source) in workspaces {
                let components = relative_path.split('/').collect::<Vec<_>>();
                let path = self.root.join_components(&components);
                let package_json = parse_package_json(source, &path);
                package_jsons.insert(path.clone(), package_json.clone());
                sources.insert(
                    path,
                    PackageSource {
                        text: source.to_string(),
                        package_json,
                    },
                );
            }
            retain_unique_named(&mut package_jsons);

            let graph = turborepo_javascript::graph_builder(&self.root, root_package_json)
                .with_package_manager(JsPackageManager::npm())
                .with_package_jsons(Some(package_jsons))
                .build()
                .await
                .expect("package graph");
            LspPackages::from_graph(&graph, sources)
        }
    }

    fn parse_package_json(source: &str, path: &AbsoluteSystemPathBuf) -> PackageJson {
        PackageJson::load_from_str(source, path.as_str()).expect("valid package.json")
    }

    fn string_lit(value: &'static str) -> StringLit<'static> {
        StringLit {
            value: Cow::Borrowed(value),
            range: Range {
                start: 0,
                end: value.len() + 2,
            },
        }
    }

    #[test]
    fn detects_turbo_extends_sentinel() {
        assert!(is_turbo_extends_sentinel(&string_lit("$TURBO_EXTENDS$")));
    }

    #[test]
    fn does_not_treat_other_dollar_syntax_as_turbo_extends_sentinel() {
        assert!(!is_turbo_extends_sentinel(&string_lit("$FOO")));
        assert!(!is_turbo_extends_sentinel(&string_lit("^$TURBO_EXTENDS$")));
    }

    #[test]
    fn detects_transit_node_tasks() {
        let parsed = jsonc_parser::parse_to_ast(
            r#"{
              "tasks": {
                "topology": { "dependsOn": ["^topology"] },
                "build": { "dependsOn": ["^topology"] }
              }
            }"#,
            &Default::default(),
            &Default::default(),
        )
        .expect("valid json");

        let tasks = parsed
            .value
            .as_ref()
            .and_then(|value| value.as_object())
            .and_then(|object| object.get_object("tasks"))
            .expect("tasks object");

        let transit_nodes = collect_transit_node_tasks(tasks);

        assert!(transit_nodes.contains("topology"));
        assert!(!transit_nodes.contains("build"));
    }

    #[test]
    fn does_not_report_missing_task_for_transit_node() {
        let rope = TextBuffer::from(r#""topology""#);
        let mut diagnostics = Vec::new();
        let transit_nodes = HashSet::from(["topology".to_string()]);
        let tasks = HashMap::new();
        let packages = Default::default();

        report_invalid_packages_and_tasks(
            &tasks,
            &transit_nodes,
            &packages,
            &rope,
            &mut diagnostics,
            &string_lit("topology"),
        );

        assert!(diagnostics.is_empty());
    }

    #[test]
    fn reports_missing_task_when_not_a_transit_node() {
        let rope = TextBuffer::from(r#""topology""#);
        let mut diagnostics = Vec::new();

        report_invalid_packages_and_tasks(
            &HashMap::new(),
            &Default::default(),
            &Default::default(),
            &rope,
            &mut diagnostics,
            &string_lit("topology"),
        );

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostic_code(&diagnostics[0]), Some("turbo:no-such-task"));
    }

    #[tokio::test]
    async fn root_scope_uses_graph_identity_when_named_or_unnamed() {
        for root_source in [
            r#"{"name":"repository","scripts":{"build":"named"}}"#,
            r#"{"scripts":{"build":"unnamed"}}"#,
        ] {
            let repository = TestRepository::new();
            let packages = repository.lsp_packages(root_source, &[]).await;

            assert_eq!(packages.packages.len(), 1);
            assert_eq!(packages.packages[0].identity, Some(PackageName::Root));
            assert!(
                packages
                    .completion_labels()
                    .contains(&"//#build".to_string())
            );
        }
    }

    #[tokio::test]
    async fn nested_package_definition_path_is_graph_backed() {
        let repository = TestRepository::new();
        let packages = repository
            .lsp_packages(
                r#"{"scripts":{}}"#,
                &[(
                    "apps/nested/web/package.json",
                    r#"{"name":"web","scripts":{"dev":"next dev"}}"#,
                )],
            )
            .await;
        let web = packages
            .packages
            .iter()
            .find(|package| {
                package
                    .identity
                    .as_ref()
                    .is_some_and(|identity| identity.as_str() == "web")
            })
            .expect("web package");

        assert_eq!(
            web.source_path,
            repository
                .root
                .join_components(&["apps", "nested", "web", "package.json"])
        );
    }

    #[tokio::test]
    async fn stale_source_name_cannot_change_identity_or_reference_path() {
        let repository = TestRepository::new();
        let definition_path = repository
            .root
            .join_components(&["packages", "app", "package.json"]);
        let authoritative = PackageJson::from_value(json!({
            "name": "authoritative",
            "scripts": { "stale-task": "old command" }
        }))
        .expect("package json");
        let graph = turborepo_javascript::graph_builder(
            &repository.root,
            PackageJson::from_value(json!({})).expect("root package json"),
        )
        .with_package_manager(JsPackageManager::npm())
        .with_package_jsons(Some(HashMap::from([(
            definition_path.clone(),
            authoritative,
        )])))
        .build()
        .await
        .expect("package graph");
        // Identity and definition path belong to graph knowledge, while the
        // current source payload owns scripts until native task APIs exist.
        let stale_source = r#"{"name":"stale","metadata":"\"source-task\"","scripts":{"source-task":"new command"}}"#;
        let packages = LspPackages::from_graph(
            &graph,
            HashMap::from([(
                definition_path.clone(),
                PackageSource {
                    text: stale_source.to_string(),
                    package_json: parse_package_json(stale_source, &definition_path),
                },
            )]),
        );

        assert!(
            packages
                .completion_labels()
                .contains(&"authoritative#source-task".to_string())
        );
        assert!(
            !packages
                .completion_labels()
                .contains(&"stale#source-task".to_string())
        );
        assert!(
            !packages
                .completion_labels()
                .contains(&"authoritative#stale-task".to_string())
        );
        let references = packages.references("authoritative#source-task");
        assert_eq!(references.len(), 1);
        let key_start = stale_source.rfind("\"source-task\"").unwrap();
        assert_eq!(
            references[0].range.start,
            Position::new(0, key_start as u32)
        );
        assert_eq!(
            references[0].range.end,
            Position::new(0, (key_start + "\"source-task\"".len()) as u32)
        );
        assert_eq!(
            references[0].uri.to_file_path().ok(),
            Some(definition_path.into())
        );
        assert!(packages.references("stale#source-task").is_empty());
    }

    #[tokio::test]
    async fn unnamed_workspace_is_unscoped_compatibility_payload() {
        let repository = TestRepository::new();
        let packages = repository
            .lsp_packages(
                r#"{"scripts":{}}"#,
                &[(
                    "packages/unnamed/package.json",
                    r#"{"scripts":{"build":"build unnamed"}}"#,
                )],
            )
            .await;
        let unnamed = packages
            .packages
            .iter()
            .find(|package| package.identity.is_none())
            .expect("unscoped package source");

        assert!(
            unnamed
                .source_path
                .ends_with("packages/unnamed/package.json")
        );
        assert_eq!(packages.completion_labels(), vec!["build"]);
        assert_eq!(packages.references("build").len(), 1);
        assert!(packages.references("#build").is_empty());
        assert_eq!(packages.task_index().get("build"), Some(&vec![None]));
    }

    #[test]
    fn task_index_deduplicates_identities_and_is_built_once() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let root = AbsoluteSystemPathBuf::new(temp_dir.path().to_str().expect("UTF-8 temp dir"))
            .expect("absolute temp dir");
        let pkg_a = root.join_components(&["a", "package.json"]);
        let pkg_b = root.join_components(&["b", "package.json"]);
        let sources = HashMap::from([
            (
                pkg_a.clone(),
                PackageSource {
                    text: r#"{"scripts":{"build":"a","test":"a"}}"#.to_string(),
                    package_json: parse_package_json(
                        r#"{"scripts":{"build":"a","test":"a"}}"#,
                        &pkg_a,
                    ),
                },
            ),
            (
                pkg_b.clone(),
                PackageSource {
                    text: r#"{"scripts":{"build":"b","test":"b"}}"#.to_string(),
                    package_json: parse_package_json(
                        r#"{"scripts":{"build":"b","test":"b"}}"#,
                        &pkg_b,
                    ),
                },
            ),
        ]);
        let packages = LspPackages::unscoped(sources);

        // Both unscoped packages share `build` and `test`, but each script
        // records the unscoped identity only once.
        let index = packages.task_index();
        assert_eq!(index.get("build"), Some(&vec![None]));
        assert_eq!(index.get("test"), Some(&vec![None]));

        // The index is derived once per package snapshot and reused for
        // every later document change instead of being rebuilt.
        assert!(std::ptr::eq(index, packages.task_index()));
    }

    #[tokio::test]
    async fn duplicate_names_remain_unscoped_without_hiding_valid_packages() {
        let repository = TestRepository::new();
        let packages = repository
            .lsp_packages(
                r#"{"scripts":{"root":"root"}}"#,
                &[
                    (
                        "unique/package.json",
                        r#"{"name":"unique","scripts":{"unique":"unique"}}"#,
                    ),
                    (
                        "first/package.json",
                        r#"{"name":"duplicate","scripts":{"shared":"first"}}"#,
                    ),
                    (
                        "second/package.json",
                        r#"{"name":"duplicate","scripts":{"shared":"second"}}"#,
                    ),
                ],
            )
            .await;

        let labels = packages.completion_labels();
        assert!(labels.contains(&"//#root".to_string()));
        assert!(labels.contains(&"unique#unique".to_string()));
        assert!(!labels.iter().any(|label| label == "duplicate#shared"));
        assert_eq!(packages.references("shared").len(), 2);
        assert_eq!(packages.task_index().get("shared"), Some(&vec![None]));
    }

    #[test]
    fn package_cache_survives_changes_until_save_invalidation() {
        let cache = LspPackageCache::default();
        let packages = Arc::new(LspPackages::default());
        cache.set(packages.clone());
        assert!(Arc::ptr_eq(
            &cache.get().expect("cached packages"),
            &packages
        ));
        assert!(Arc::ptr_eq(
            &cache.get().expect("cache survives another document change"),
            &packages
        ));
        cache.invalidate();
        assert!(cache.get().is_none());
    }

    #[test]
    fn source_insertion_order_does_not_affect_lsp_results() {
        let repository = TestRepository::new();
        let first_path = repository.root.join_component("a-package.json");
        let second_path = repository.root.join_component("b-package.json");
        let first_source = r#"{"scripts":{"build":"first","alpha":"alpha"}}"#;
        let second_source = r#"{"scripts":{"build":"second","beta":"beta"}}"#;
        let source = |text: &str, path: &AbsoluteSystemPathBuf| PackageSource {
            text: text.to_string(),
            package_json: parse_package_json(text, path),
        };
        let forward = LspPackages::unscoped(HashMap::from([
            (first_path.clone(), source(first_source, &first_path)),
            (second_path.clone(), source(second_source, &second_path)),
        ]));
        let reverse = LspPackages::unscoped(HashMap::from([
            (second_path.clone(), source(second_source, &second_path)),
            (first_path.clone(), source(first_source, &first_path)),
        ]));

        assert_eq!(forward.completion_labels(), reverse.completion_labels());
        assert_eq!(forward.task_index(), reverse.task_index());
        assert_eq!(
            forward
                .references("build")
                .into_iter()
                .map(|reference| reference.uri)
                .collect::<Vec<_>>(),
            reverse
                .references("build")
                .into_iter()
                .map(|reference| reference.uri)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn completion_references_and_file_update_index_include_root_and_packages() {
        let repository = TestRepository::new();
        let packages = repository
            .lsp_packages(
                r#"{"name":"ignored-root-name","scripts":{"lint":"root lint"}}"#,
                &[(
                    "packages/ui/package.json",
                    r#"{"name":"@repo/ui","scripts":{"lint":"eslint","test":"vitest"}}"#,
                )],
            )
            .await;

        let labels = packages.completion_labels();
        assert!(labels.contains(&"//#lint".to_string()));
        assert!(labels.contains(&"@repo/ui#test".to_string()));
        assert_eq!(labels.iter().filter(|label| *label == "lint").count(), 1);
        assert_eq!(packages.references("lint").len(), 2);
        assert_eq!(packages.references("//#lint").len(), 1);

        let tasks = packages.task_index();
        assert_eq!(
            tasks.get("lint"),
            Some(&vec![Some("//".to_string()), Some("@repo/ui".to_string())])
        );
        assert_eq!(tasks.get("test"), Some(&vec![Some("@repo/ui".to_string())]));
    }

    #[test]
    fn repository_discovery_indexes_tasks_from_every_toolchain() {
        let repository = TestRepository::new();
        let js_manifest = repository.root.join_component("package.json");
        js_manifest
            .create_with_contents(r#"{"scripts":{"lint":"eslint"}}"#)
            .expect("JavaScript manifest");
        let rust_manifest = repository.root.join_component("Cargo.toml");
        rust_manifest
            .create_with_contents("[package]\nname = \"api\"\nversion = \"0.1.0\"\n")
            .expect("Rust manifest");
        let packages = LspPackages::from_repository_discovery(
            turborepo_repository::package_graph::RepositoryDiscoverySnapshot {
                scopes: vec![
                    turborepo_repository::package_graph::RepositoryDiscoveryScope {
                        name: PackageName::Root,
                        toolchain: turborepo_repository::toolchain::ToolchainId::JAVASCRIPT,
                        manifest_path: js_manifest,
                        tasks: vec!["lint".to_string()],
                    },
                    turborepo_repository::package_graph::RepositoryDiscoveryScope {
                        name: PackageName::from("api"),
                        toolchain: turborepo_repository::toolchain::ToolchainId::RUST,
                        manifest_path: rust_manifest,
                        tasks: vec!["build".to_string(), "test".to_string()],
                    },
                ],
                workspace_roots: Vec::new(),
            },
        );

        let labels = packages.completion_labels();
        assert!(labels.contains(&"//#lint".to_string()));
        assert!(labels.contains(&"api#build".to_string()));
        assert!(labels.contains(&"api#test".to_string()));
        assert_eq!(
            packages.task_index().get("build"),
            Some(&vec![Some("api".to_string())])
        );
        assert_eq!(packages.references("api#build").len(), 0);
    }

    #[tokio::test]
    async fn pure_cargo_graph_does_not_invent_javascript_packages() {
        let repository = TestRepository::new();
        let graph = turborepo_javascript::graph_builder_optional(&repository.root, None)
            .build()
            .await
            .expect("pure Cargo graph");
        let packages = LspPackages::from_graph(&graph, HashMap::new());

        assert!(packages.packages.is_empty());
        assert!(packages.completion_labels().is_empty());
        assert!(packages.task_index().is_empty());
    }

    #[test]
    fn glob_validation_cache_matches_building_the_glob() {
        let cache = GlobValidationCache::default();
        for expression in ["dist/**", "src/**/*.{ts,tsx}", "**/[", "a/**b", "{a,b"] {
            let expected = globwalk::PatternSet::new(&[expression], &[] as &[&str])
                .exact_matcher()
                .err()
                .map(|error| error.to_string());
            // The first call builds the glob and the second reuses the result.
            assert_eq!(cache.error(expression), expected, "{expression}");
            assert_eq!(cache.error(expression), expected, "{expression}");
        }
        assert!(cache.error("**/[").is_some());
        assert!(cache.error("dist/**").is_none());
    }

    #[test]
    fn glob_validation_rejects_deeply_nested_expressions() {
        // Validating a contributor's globs must report an error for an
        // expression whose nesting would exhaust the stack instead of crashing.
        let cache = GlobValidationCache::default();
        let expression = format!("{}a{}", "{a,".repeat(10_000), "}".repeat(10_000));
        assert!(cache.error(&expression).is_some());
    }

    #[test]
    fn glob_validation_rejects_oversized_repetition_bounds() {
        let cache = GlobValidationCache::default();
        let over_u32 = u64::from(u32::MAX) + 1;
        for expression in [
            format!("<?:{over_u32}>"),
            format!("<?:{over_u32},>"),
            format!("<?:1,{over_u32}>"),
        ] {
            assert!(cache.error(&expression).is_some(), "{expression}");
        }
    }

    #[test]
    fn glob_validation_cache_is_bounded() {
        let cache = GlobValidationCache::default();
        for i in 0..GLOB_VALIDATION_CACHE_LIMIT + 10 {
            assert!(cache.error(&format!("dist{i}/**")).is_none());
        }
        assert!(cache.0.lock().expect("lock").len() <= GLOB_VALIDATION_CACHE_LIMIT);
    }

    fn diagnostic_code(diagnostic: &Diagnostic) -> Option<&str> {
        diagnostic.code.as_deref()
    }
}
