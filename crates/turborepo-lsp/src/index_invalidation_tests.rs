#![allow(clippy::expect_used)]

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use jsonc_parser::{ast::StringLit, common::Range as JsonRange};
use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence},
};
use serde_json::json;
use tower_lsp::{
    LanguageServer, LspService,
    lsp_types::{
        CodeActionContext, CodeActionParams, CodeLensParams, CompletionParams, CompletionResponse,
        Diagnostic, DidChangeConfigurationParams, DidChangeTextDocumentParams,
        DidChangeWatchedFilesParams, DidChangeWorkspaceFoldersParams, DidCloseTextDocumentParams,
        DidOpenTextDocumentParams, DidSaveTextDocumentParams, NumberOrString, Position, Range,
        ReferenceContext, ReferenceParams, TextDocumentContentChangeEvent, TextDocumentIdentifier,
        TextDocumentItem, TextDocumentPositionParams, Url, VersionedTextDocumentIdentifier,
        WorkDoneProgressParams, WorkspaceFoldersChangeEvent,
    },
};
use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::{
    discovery,
    package_graph::{self, PackageName, RepositoryDiscoveryScope, RepositoryDiscoverySnapshot},
    package_json::PackageJson,
    package_manager::JsPackageManager,
    toolchain::ToolchainId,
};

use super::{
    Backend, LspPackageCache, LspPackages, PackageSource, report_invalid_packages_and_tasks,
    retain_unique_named,
};

const DEFAULT_DISCOVERY_CASES: u32 = 64;
const EXTENDED_DISCOVERY_CASES: u32 = 512;
const DEFAULT_GRAPH_CASES: u32 = 32;
const EXTENDED_GRAPH_CASES: u32 = 256;

const PACKAGE_SLOTS: &[&str] = &[
    "apps/web",
    "apps/docs",
    "packages/ui",
    "packages/api",
    "crates/worker",
];
const PACKAGE_NAMES: &[&str] = &["web", "docs", "@repo/ui", "api", "worker"];
const TASK_NAMES: &[&str] = &["build", "lint", "test", "dev", "typecheck"];

const PKG_DOCS: usize = 1;
const PKG_UI: usize = 2;
const PKG_API: usize = 3;
const PKG_WORKER: usize = 4;

const TASK_TEST: usize = 2;
const TASK_DEV: usize = 3;
const TASK_TYPECHECK: usize = 4;

fn proptest_config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn block_on_current_thread<T, F: std::future::Future<Output = T>>(future: F) -> T {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("current-thread tokio runtime");
    }
    RUNTIME.with(|rt| rt.block_on(future))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolchainKind {
    JavaScript,
    Rust,
}

impl ToolchainKind {
    fn toolchain_id(self) -> ToolchainId {
        match self {
            Self::JavaScript => ToolchainId::JAVASCRIPT,
            Self::Rust => ToolchainId::RUST,
        }
    }

    fn manifest_file(self) -> &'static str {
        match self {
            Self::JavaScript => "package.json",
            Self::Rust => "Cargo.toml",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskManifestState {
    Valid,
    Malformed,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoveryHealth {
    Healthy,
    TransientFailure,
}

#[derive(Debug, Clone)]
struct PackageEntry {
    name: String,
    toolchain: ToolchainKind,
    tasks: Vec<String>,
    disk_state: DiskManifestState,
}

#[derive(Debug, Clone)]
struct RootEntry {
    name: Option<String>,
    tasks: Vec<String>,
    disk_state: DiskManifestState,
}

#[derive(Debug, Clone)]
enum WorkspaceOp {
    RenamePackage {
        slot: usize,
        new_name: usize,
    },
    MovePackage {
        from_slot: usize,
        to_slot: usize,
    },
    DeletePackage {
        slot: usize,
    },
    ReplacePackageConfig {
        slot: usize,
        name: usize,
        toolchain: ToolchainKind,
        tasks: Vec<usize>,
    },
    ReplaceRootConfig {
        name: Option<usize>,
        tasks: Vec<usize>,
    },
    CorruptOrRemoveManifest {
        slot: usize,
        missing: bool,
    },
    RecoverManifest {
        slot: usize,
    },
    SetDiscoveryHealth(DiscoveryHealth),
    Invalidate,
    DirectSet,
    Query,
}

struct WorkspaceHarness {
    _temp_dir: tempfile::TempDir,
    root: AbsoluteSystemPathBuf,
    root_entry: RootEntry,
    packages: BTreeMap<usize, PackageEntry>,
    health: DiscoveryHealth,
}

impl WorkspaceHarness {
    fn new(root_entry: RootEntry, packages: BTreeMap<usize, PackageEntry>) -> Self {
        let temp_dir = tempfile::tempdir().expect("temp directory");
        let root =
            AbsoluteSystemPathBuf::new(temp_dir.path().to_str().expect("UTF-8 temp directory"))
                .expect("absolute temp directory");
        let harness = Self {
            _temp_dir: temp_dir,
            root,
            root_entry,
            packages,
            health: DiscoveryHealth::Healthy,
        };
        harness.sync_all_manifests();
        harness
    }

    fn manifest_path(&self, slot: usize, toolchain: ToolchainKind) -> AbsoluteSystemPathBuf {
        let mut components: Vec<&str> = PACKAGE_SLOTS[slot].split('/').collect();
        components.push(toolchain.manifest_file());
        self.root.join_components(&components)
    }

    fn root_manifest_path(&self) -> AbsoluteSystemPathBuf {
        self.root.join_component("package.json")
    }

    fn render_js_manifest(name: Option<&str>, tasks: &[String]) -> String {
        let scripts: serde_json::Map<String, serde_json::Value> = tasks
            .iter()
            .map(|task| (task.clone(), json!(format!("run {task}"))))
            .collect();
        match name {
            Some(name) => json!({ "name": name, "scripts": scripts }).to_string(),
            None => json!({ "scripts": scripts }).to_string(),
        }
    }

    fn render_rust_manifest(name: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n")
    }

    fn write_manifest(path: &AbsoluteSystemPathBuf, state: DiskManifestState, valid_body: &str) {
        match state {
            DiskManifestState::Valid => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).expect("create manifest parent");
                }
                std::fs::write(path, valid_body).expect("write manifest");
            }
            DiskManifestState::Malformed => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).expect("create manifest parent");
                }
                std::fs::write(path, "{ broken json").expect("write malformed manifest");
            }
            DiskManifestState::Missing => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn remove_slot_files(&self, slot: usize) {
        for toolchain in [ToolchainKind::JavaScript, ToolchainKind::Rust] {
            let _ = std::fs::remove_file(self.manifest_path(slot, toolchain));
        }
    }

    fn sync_root(&self) {
        let body =
            Self::render_js_manifest(self.root_entry.name.as_deref(), &self.root_entry.tasks);
        Self::write_manifest(
            &self.root_manifest_path(),
            self.root_entry.disk_state,
            &body,
        );
    }

    fn sync_slot(&self, slot: usize) {
        self.remove_slot_files(slot);
        if let Some(entry) = self.packages.get(&slot) {
            let path = self.manifest_path(slot, entry.toolchain);
            let body = match entry.toolchain {
                ToolchainKind::JavaScript => {
                    Self::render_js_manifest(Some(&entry.name), &entry.tasks)
                }
                ToolchainKind::Rust => Self::render_rust_manifest(&entry.name),
            };
            Self::write_manifest(&path, entry.disk_state, &body);
        }
    }

    fn sync_all_manifests(&self) {
        self.sync_root();
        for slot in 0..PACKAGE_SLOTS.len() {
            self.sync_slot(slot);
        }
    }

    fn apply_mutation(&mut self, op: &WorkspaceOp) {
        match op {
            WorkspaceOp::RenamePackage { slot, new_name } => {
                if let Some(entry) = self.packages.get_mut(slot) {
                    entry.name = PACKAGE_NAMES[*new_name].to_string();
                    self.sync_slot(*slot);
                }
            }
            WorkspaceOp::MovePackage { from_slot, to_slot } => {
                if from_slot != to_slot
                    && let Some(entry) = self.packages.remove(from_slot)
                {
                    self.packages.insert(*to_slot, entry);
                    self.sync_slot(*from_slot);
                    self.sync_slot(*to_slot);
                }
            }
            WorkspaceOp::DeletePackage { slot } => {
                self.packages.remove(slot);
                self.sync_slot(*slot);
            }
            WorkspaceOp::ReplacePackageConfig {
                slot,
                name,
                toolchain,
                tasks,
            } => {
                self.packages.insert(
                    *slot,
                    PackageEntry {
                        name: PACKAGE_NAMES[*name].to_string(),
                        toolchain: *toolchain,
                        tasks: dedup_tasks(tasks),
                        disk_state: DiskManifestState::Valid,
                    },
                );
                self.sync_slot(*slot);
            }
            WorkspaceOp::ReplaceRootConfig { name, tasks } => {
                self.root_entry = RootEntry {
                    name: name.map(|idx| PACKAGE_NAMES[idx].to_string()),
                    tasks: dedup_tasks(tasks),
                    disk_state: DiskManifestState::Valid,
                };
                self.sync_root();
            }
            WorkspaceOp::CorruptOrRemoveManifest { slot, missing } => {
                if let Some(entry) = self.packages.get_mut(slot) {
                    entry.disk_state = if *missing {
                        DiskManifestState::Missing
                    } else {
                        DiskManifestState::Malformed
                    };
                    self.sync_slot(*slot);
                }
            }
            WorkspaceOp::RecoverManifest { slot } => {
                if let Some(entry) = self.packages.get_mut(slot) {
                    entry.disk_state = DiskManifestState::Valid;
                    self.sync_slot(*slot);
                }
            }
            WorkspaceOp::SetDiscoveryHealth(health) => {
                self.health = *health;
            }
            WorkspaceOp::Invalidate | WorkspaceOp::DirectSet | WorkspaceOp::Query => {}
        }
    }

    fn discovery_snapshot(&self) -> RepositoryDiscoverySnapshot {
        let mut scopes = vec![RepositoryDiscoveryScope {
            name: PackageName::Root,
            toolchain: ToolchainId::JAVASCRIPT,
            manifest_path: self.root_manifest_path(),
            tasks: self.root_entry.tasks.clone(),
        }];
        for (&slot, entry) in &self.packages {
            scopes.push(RepositoryDiscoveryScope {
                name: PackageName::from(entry.name.clone()),
                toolchain: entry.toolchain.toolchain_id(),
                manifest_path: self.manifest_path(slot, entry.toolchain),
                tasks: entry.tasks.clone(),
            });
        }
        RepositoryDiscoverySnapshot {
            scopes,
            workspace_roots: Vec::new(),
        }
    }
}

fn dedup_tasks(indices: &[usize]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut tasks = Vec::new();
    for &idx in indices {
        let task = TASK_NAMES[idx];
        if seen.insert(task) {
            tasks.push(task.to_string());
        }
    }
    tasks
}

fn independent_oracle(
    snapshot: &RepositoryDiscoverySnapshot,
) -> (Vec<String>, HashMap<String, Vec<Option<String>>>) {
    fn sort_key(name: &PackageName) -> (u8, &str) {
        match name {
            PackageName::Root => (0, ""),
            PackageName::Other(other) => (1, other.as_str()),
        }
    }
    let mut sorted_scopes = snapshot.scopes.clone();
    sorted_scopes.sort_by(|left, right| {
        sort_key(&left.name)
            .cmp(&sort_key(&right.name))
            .then_with(|| left.manifest_path.cmp(&right.manifest_path))
    });

    let mut labels = Vec::new();
    let mut seen_labels = HashSet::new();
    for scope in &sorted_scopes {
        for task in &scope.tasks {
            let label = format!("{}#{task}", scope.name.as_str());
            if seen_labels.insert(label.clone()) {
                labels.push(label);
            }
        }
    }
    for scope in &sorted_scopes {
        for task in &scope.tasks {
            if seen_labels.insert(task.clone()) {
                labels.push(task.clone());
            }
        }
    }

    let mut index = HashMap::<String, Vec<Option<String>>>::new();
    for scope in &sorted_scopes {
        let identity = Some(scope.name.as_str().to_string());
        for task in &scope.tasks {
            let entries = index.entry(task.clone()).or_default();
            if !entries.contains(&identity) {
                entries.push(identity.clone());
            }
        }
    }

    (labels, index)
}

fn probe_queries() -> Vec<String> {
    let mut queries: Vec<String> = TASK_NAMES.iter().map(|t| (*t).to_string()).collect();
    queries.push("missing-task".to_string());
    for pkg in std::iter::once("//")
        .chain(PACKAGE_NAMES.iter().copied())
        .chain(std::iter::once("missing-pkg"))
    {
        for task in TASK_NAMES
            .iter()
            .copied()
            .chain(std::iter::once("missing-task"))
        {
            queries.push(format!("{pkg}#{task}"));
        }
    }
    queries
}

fn diagnostic_codes_for_query(
    index: &HashMap<String, Vec<Option<String>>>,
    query: &str,
) -> Vec<Option<String>> {
    let quoted = format!("\"{query}\"");
    let rope = crop::Rope::from(quoted.as_str());
    let packages: HashSet<&str> = index
        .values()
        .flatten()
        .flatten()
        .map(String::as_str)
        .collect();
    let literal = StringLit {
        value: Cow::Borrowed(query),
        range: JsonRange {
            start: 0,
            end: quoted.len(),
        },
    };
    let mut diagnostics = Vec::new();
    report_invalid_packages_and_tasks(
        index,
        &HashSet::new(),
        &packages,
        &rope,
        &mut diagnostics,
        &literal,
    );
    diagnostics
        .into_iter()
        .map(|diag| match diag.code {
            Some(NumberOrString::String(code)) => Some(code),
            _ => None,
        })
        .collect()
}

fn assert_matches_fresh_snapshot(
    observed: &LspPackages,
    snapshot: &RepositoryDiscoverySnapshot,
    context: &str,
) {
    let fresh = LspPackages::from_repository_discovery(snapshot.clone());
    let mut reversed_snapshot = snapshot.clone();
    reversed_snapshot.scopes.reverse();
    let reversed_fresh = LspPackages::from_repository_discovery(reversed_snapshot);

    let (oracle_labels, oracle_index) = independent_oracle(snapshot);

    assert_eq!(
        observed.completion_labels(),
        fresh.completion_labels(),
        "{context}: completion_labels diverged from fresh index"
    );
    assert_eq!(
        observed.completion_labels(),
        reversed_fresh.completion_labels(),
        "{context}: completion_labels depended on scope order"
    );
    assert_eq!(
        observed.completion_labels(),
        oracle_labels,
        "{context}: completion_labels diverged from independent oracle"
    );

    let observed_index = observed.task_index();
    assert!(
        std::ptr::eq(observed_index, observed.task_index()),
        "{context}: task_index was rebuilt instead of memoized"
    );
    assert_eq!(
        observed_index,
        fresh.task_index(),
        "{context}: task_index diverged from fresh index"
    );
    assert_eq!(
        observed_index,
        reversed_fresh.task_index(),
        "{context}: task_index depended on scope order"
    );
    assert_eq!(
        observed_index, &oracle_index,
        "{context}: task_index diverged from independent oracle"
    );

    for query in probe_queries() {
        assert_eq!(
            observed.references(&query),
            fresh.references(&query),
            "{context}: references({query:?}) diverged from fresh index"
        );
        assert_eq!(
            observed.references(&query),
            reversed_fresh.references(&query),
            "{context}: references({query:?}) depended on scope order"
        );
        assert_eq!(
            diagnostic_codes_for_query(observed_index, &query),
            diagnostic_codes_for_query(fresh.task_index(), &query),
            "{context}: diagnostics({query:?}) diverged from fresh index"
        );
    }
}

fn run_discovery_history(
    root_entry: RootEntry,
    initial_packages: BTreeMap<usize, PackageEntry>,
    ops: Vec<WorkspaceOp>,
) -> Arc<LspPackages> {
    block_on_current_thread(async move {
        let mut workspace = WorkspaceHarness::new(root_entry, initial_packages);
        let cache = LspPackageCache::default();
        let mut expected_cached: Option<(Arc<LspPackages>, RepositoryDiscoverySnapshot)> = None;

        for (step, op) in ops.iter().enumerate() {
            match op {
                WorkspaceOp::Invalidate => {
                    cache.invalidate();
                    expected_cached = None;
                    assert!(
                        cache.get().is_none(),
                        "step {step}: cache must be empty immediately after invalidate"
                    );
                }
                WorkspaceOp::DirectSet => {
                    let snapshot = workspace.discovery_snapshot();
                    let packages =
                        Arc::new(LspPackages::from_repository_discovery(snapshot.clone()));
                    cache.set(packages.clone());
                    expected_cached = Some((packages.clone(), snapshot.clone()));
                    let cached = cache.get().expect("cache populated after direct set");
                    assert!(
                        Arc::ptr_eq(&cached, &packages),
                        "step {step}: get after set must return same Arc"
                    );
                    assert_matches_fresh_snapshot(&cached, &snapshot, &format!("step {step} set"));
                }
                WorkspaceOp::Query => {
                    let discover_calls = Arc::new(AtomicUsize::new(0));
                    let calls_ref = discover_calls.clone();
                    let health = workspace.health;
                    let current_snapshot = workspace.discovery_snapshot();

                    let result = cache
                        .get_or_try_discover(|| async move {
                            calls_ref.fetch_add(1, Ordering::SeqCst);
                            match health {
                                DiscoveryHealth::Healthy => Ok(current_snapshot),
                                DiscoveryHealth::TransientFailure => Err("daemon unavailable"),
                            }
                        })
                        .await;

                    if let Some((prior_arc, prior_snapshot)) = &expected_cached {
                        let observed = result.expect("warm cache must succeed without discovery");
                        assert_eq!(
                            discover_calls.load(Ordering::SeqCst),
                            0,
                            "step {step}: warm cache must not invoke discovery"
                        );
                        assert!(
                            Arc::ptr_eq(&observed, prior_arc),
                            "step {step}: warm cache must return identical Arc"
                        );
                        assert_eq!(
                            observed.completion_labels(),
                            prior_arc.completion_labels(),
                            "step {step}: cached snapshot completions must stay stable"
                        );
                        assert_eq!(
                            observed.task_index(),
                            prior_arc.task_index(),
                            "step {step}: cached snapshot task_index must stay stable"
                        );
                        let (oracle_labels, oracle_index) = independent_oracle(prior_snapshot);
                        assert_eq!(observed.completion_labels(), oracle_labels);
                        assert_eq!(observed.task_index(), &oracle_index);
                    } else {
                        assert_eq!(
                            discover_calls.load(Ordering::SeqCst),
                            1,
                            "step {step}: cold cache must invoke discovery once"
                        );
                        match workspace.health {
                            DiscoveryHealth::TransientFailure => {
                                assert!(
                                    result.is_err(),
                                    "step {step}: failed discovery must propagate error"
                                );
                                assert!(
                                    cache.get().is_none(),
                                    "step {step}: failed discovery must leave cache empty"
                                );
                            }
                            DiscoveryHealth::Healthy => {
                                let observed = result.expect("healthy discovery succeeds");
                                let cached = cache.get().expect("cache populated after load");
                                assert!(
                                    Arc::ptr_eq(&observed, &cached),
                                    "step {step}: returned Arc must match cached Arc"
                                );
                                let snapshot = workspace.discovery_snapshot();
                                assert_matches_fresh_snapshot(
                                    &observed,
                                    &snapshot,
                                    &format!("step {step} reload"),
                                );
                                expected_cached = Some((observed, snapshot));
                            }
                        }
                    }
                }
                mutation => workspace.apply_mutation(mutation),
            }
        }

        workspace.health = DiscoveryHealth::Healthy;
        cache.invalidate();
        assert!(cache.get().is_none());

        let final_snapshot = workspace.discovery_snapshot();
        let observed = cache
            .get_or_try_discover(|| async { Ok::<_, &'static str>(final_snapshot.clone()) })
            .await
            .expect("final recovered discovery succeeds");
        assert_matches_fresh_snapshot(&observed, &final_snapshot, "final workspace");
        observed
    })
}

fn arb_toolchain() -> impl Strategy<Value = ToolchainKind> {
    prop_oneof![Just(ToolchainKind::JavaScript), Just(ToolchainKind::Rust)]
}

fn arb_task_indices() -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0..TASK_NAMES.len(), 0..=4)
}

fn arb_root_entry() -> impl Strategy<Value = RootEntry> {
    (prop::option::of(0..PACKAGE_NAMES.len()), arb_task_indices()).prop_map(|(name, tasks)| {
        RootEntry {
            name: name.map(|idx| PACKAGE_NAMES[idx].to_string()),
            tasks: dedup_tasks(&tasks),
            disk_state: DiskManifestState::Valid,
        }
    })
}

fn arb_initial_packages() -> impl Strategy<Value = BTreeMap<usize, PackageEntry>> {
    prop::collection::btree_map(
        0..PACKAGE_SLOTS.len(),
        (0..PACKAGE_NAMES.len(), arb_toolchain(), arb_task_indices()).prop_map(
            |(name, toolchain, tasks)| PackageEntry {
                name: PACKAGE_NAMES[name].to_string(),
                toolchain,
                tasks: dedup_tasks(&tasks),
                disk_state: DiskManifestState::Valid,
            },
        ),
        0..=4,
    )
}

fn arb_workspace_op() -> impl Strategy<Value = WorkspaceOp> {
    prop_oneof![
        2 => (0..PACKAGE_SLOTS.len(), 0..PACKAGE_NAMES.len())
            .prop_map(|(slot, new_name)| WorkspaceOp::RenamePackage { slot, new_name }),
        2 => (0..PACKAGE_SLOTS.len(), 0..PACKAGE_SLOTS.len())
            .prop_map(|(from_slot, to_slot)| WorkspaceOp::MovePackage { from_slot, to_slot }),
        2 => (0..PACKAGE_SLOTS.len()).prop_map(|slot| WorkspaceOp::DeletePackage { slot }),
        3 => (0..PACKAGE_SLOTS.len(), 0..PACKAGE_NAMES.len(), arb_toolchain(), arb_task_indices())
            .prop_map(|(slot, name, toolchain, tasks)| WorkspaceOp::ReplacePackageConfig {
                slot,
                name,
                toolchain,
                tasks,
            }),
        2 => (prop::option::of(0..PACKAGE_NAMES.len()), arb_task_indices())
            .prop_map(|(name, tasks)| WorkspaceOp::ReplaceRootConfig { name, tasks }),
        1 => (0..PACKAGE_SLOTS.len(), any::<bool>())
            .prop_map(|(slot, missing)| WorkspaceOp::CorruptOrRemoveManifest { slot, missing }),
        1 => (0..PACKAGE_SLOTS.len()).prop_map(|slot| WorkspaceOp::RecoverManifest { slot }),
        2 => prop_oneof![
            Just(WorkspaceOp::SetDiscoveryHealth(DiscoveryHealth::Healthy)),
            Just(WorkspaceOp::SetDiscoveryHealth(DiscoveryHealth::TransientFailure)),
        ],
        3 => Just(WorkspaceOp::Invalidate),
        1 => Just(WorkspaceOp::DirectSet),
        4 => Just(WorkspaceOp::Query),
    ]
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_DISCOVERY_CASES))]

    #[test]
    fn repository_discovery_cache_invalidation_matches_fresh_index(
        root in arb_root_entry(),
        packages in arb_initial_packages(),
        ops in prop::collection::vec(arb_workspace_op(), 1..=10),
    ) {
        run_discovery_history(root, packages, ops);
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_DISCOVERY_CASES))]

    #[test]
    #[ignore = "extended proptest exploration; run explicitly with -- --ignored"]
    fn extended_repository_discovery_cache_invalidation_matches_fresh_index(
        root in arb_root_entry(),
        packages in arb_initial_packages(),
        ops in prop::collection::vec(arb_workspace_op(), 1..=16),
    ) {
        run_discovery_history(root, packages, ops);
    }
}

#[derive(Debug, Clone)]
struct GraphPackageSpec {
    name: Option<String>,
    tasks: Vec<String>,
}

#[derive(Debug, Clone)]
enum GraphWorkspaceOp {
    Rename {
        slot: usize,
        name: Option<usize>,
    },
    Delete {
        slot: usize,
    },
    ReplaceConfig {
        slot: usize,
        name: Option<usize>,
        tasks: Vec<usize>,
    },
    ReplaceRoot {
        name: Option<usize>,
        tasks: Vec<usize>,
    },
    Invalidate,
    Query,
}

async fn build_graph_packages(
    root: &AbsoluteSystemPathBuf,
    root_spec: &GraphPackageSpec,
    packages: &BTreeMap<usize, GraphPackageSpec>,
    reverse_sources: bool,
) -> LspPackages {
    let root_path = root.join_component("package.json");
    let root_text =
        WorkspaceHarness::render_js_manifest(root_spec.name.as_deref(), &root_spec.tasks);
    let root_package_json =
        PackageJson::load_from_str(&root_text, root_path.as_str()).expect("root package.json");

    let mut entries: Vec<(usize, &GraphPackageSpec)> =
        packages.iter().map(|(&slot, spec)| (slot, spec)).collect();
    if reverse_sources {
        entries.reverse();
    }

    let mut package_jsons = HashMap::new();
    let mut sources = HashMap::from([(
        root_path,
        PackageSource {
            text: root_text,
            package_json: root_package_json.clone(),
        },
    )]);

    for (slot, spec) in entries {
        let mut components: Vec<&str> = PACKAGE_SLOTS[slot].split('/').collect();
        components.push("package.json");
        let path = root.join_components(&components);
        let text = WorkspaceHarness::render_js_manifest(spec.name.as_deref(), &spec.tasks);
        let package_json =
            PackageJson::load_from_str(&text, path.as_str()).expect("workspace package.json");
        package_jsons.insert(path.clone(), package_json.clone());
        sources.insert(path, PackageSource { text, package_json });
    }
    retain_unique_named(&mut package_jsons);

    let graph = turborepo_javascript::graph_builder(root, root_package_json)
        .with_package_manager(JsPackageManager::npm())
        .with_package_jsons(Some(package_jsons))
        .build()
        .await
        .expect("package graph");
    LspPackages::from_graph(&graph, sources)
}

fn run_graph_history(
    mut root_spec: GraphPackageSpec,
    mut packages: BTreeMap<usize, GraphPackageSpec>,
    ops: Vec<GraphWorkspaceOp>,
) {
    block_on_current_thread(async move {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let root = AbsoluteSystemPathBuf::new(temp_dir.path().to_str().expect("UTF-8 temp dir"))
            .expect("absolute temp dir");
        let cache = LspPackageCache::default();
        let mut expected_cached: Option<Arc<LspPackages>> = None;

        for op in ops {
            match op {
                GraphWorkspaceOp::Rename { slot, name } => {
                    if let Some(spec) = packages.get_mut(&slot) {
                        spec.name = name.map(|idx| PACKAGE_NAMES[idx].to_string());
                    }
                }
                GraphWorkspaceOp::Delete { slot } => {
                    packages.remove(&slot);
                }
                GraphWorkspaceOp::ReplaceConfig { slot, name, tasks } => {
                    packages.insert(
                        slot,
                        GraphPackageSpec {
                            name: name.map(|idx| PACKAGE_NAMES[idx].to_string()),
                            tasks: dedup_tasks(&tasks),
                        },
                    );
                }
                GraphWorkspaceOp::ReplaceRoot { name, tasks } => {
                    root_spec = GraphPackageSpec {
                        name: name.map(|idx| PACKAGE_NAMES[idx].to_string()),
                        tasks: dedup_tasks(&tasks),
                    };
                }
                GraphWorkspaceOp::Invalidate => {
                    cache.invalidate();
                    expected_cached = None;
                    assert!(cache.get().is_none());
                }
                GraphWorkspaceOp::Query => {
                    let observed = if let Some(cached) = cache.get() {
                        let expected = expected_cached.as_ref().expect("cache hit tracked");
                        assert!(Arc::ptr_eq(&cached, expected));
                        cached
                    } else {
                        let built = Arc::new(
                            build_graph_packages(&root, &root_spec, &packages, false).await,
                        );
                        cache.set(built.clone());
                        expected_cached = Some(built.clone());
                        built
                    };
                    assert!(std::ptr::eq(observed.task_index(), observed.task_index()));
                }
            }
        }

        cache.invalidate();
        let observed = Arc::new(build_graph_packages(&root, &root_spec, &packages, false).await);
        cache.set(observed.clone());
        let cached = cache.get().expect("final cached graph packages");
        assert!(Arc::ptr_eq(&cached, &observed));

        let fresh = build_graph_packages(&root, &root_spec, &packages, false).await;
        let reversed = build_graph_packages(&root, &root_spec, &packages, true).await;

        assert_eq!(cached.completion_labels(), fresh.completion_labels());
        assert_eq!(cached.completion_labels(), reversed.completion_labels());
        assert_eq!(cached.task_index(), fresh.task_index());
        assert_eq!(cached.task_index(), reversed.task_index());
        assert!(std::ptr::eq(cached.task_index(), cached.task_index()));
        for query in probe_queries() {
            assert_eq!(cached.references(&query), fresh.references(&query));
            assert_eq!(cached.references(&query), reversed.references(&query));
        }
    });
}

fn arb_graph_spec() -> impl Strategy<Value = GraphPackageSpec> {
    (prop::option::of(0..PACKAGE_NAMES.len()), arb_task_indices()).prop_map(|(name, tasks)| {
        GraphPackageSpec {
            name: name.map(|idx| PACKAGE_NAMES[idx].to_string()),
            tasks: dedup_tasks(&tasks),
        }
    })
}

fn arb_graph_op() -> impl Strategy<Value = GraphWorkspaceOp> {
    prop_oneof![
        2 => (0..PACKAGE_SLOTS.len(), prop::option::of(0..PACKAGE_NAMES.len()))
            .prop_map(|(slot, name)| GraphWorkspaceOp::Rename { slot, name }),
        2 => (0..PACKAGE_SLOTS.len()).prop_map(|slot| GraphWorkspaceOp::Delete { slot }),
        3 => (0..PACKAGE_SLOTS.len(), prop::option::of(0..PACKAGE_NAMES.len()), arb_task_indices())
            .prop_map(|(slot, name, tasks)| GraphWorkspaceOp::ReplaceConfig { slot, name, tasks }),
        2 => (prop::option::of(0..PACKAGE_NAMES.len()), arb_task_indices())
            .prop_map(|(name, tasks)| GraphWorkspaceOp::ReplaceRoot { name, tasks }),
        3 => Just(GraphWorkspaceOp::Invalidate),
        3 => Just(GraphWorkspaceOp::Query),
    ]
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_GRAPH_CASES))]

    #[test]
    fn graph_package_mutations_match_fresh_index(
        root in arb_graph_spec(),
        packages in prop::collection::btree_map(0..PACKAGE_SLOTS.len(), arb_graph_spec(), 0..=4),
        ops in prop::collection::vec(arb_graph_op(), 1..=8),
    ) {
        run_graph_history(root, packages, ops);
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_GRAPH_CASES))]

    #[test]
    #[ignore = "extended proptest exploration; run explicitly with -- --ignored"]
    fn extended_graph_package_mutations_match_fresh_index(
        root in arb_graph_spec(),
        packages in prop::collection::btree_map(0..PACKAGE_SLOTS.len(), arb_graph_spec(), 0..=4),
        ops in prop::collection::vec(arb_graph_op(), 1..=12),
    ) {
        run_graph_history(root, packages, ops);
    }
}

fn in_memory_backend() -> Backend {
    let mut client = None;
    let _ = LspService::new(|c| {
        client = Some(c.clone());
        Backend::new(c)
    });
    Backend::new(client.expect("LspService::new provides Client"))
}

fn completion_labels_from_response(response: Option<CompletionResponse>) -> Vec<String> {
    match response {
        Some(CompletionResponse::Array(items)) => items.into_iter().map(|i| i.label).collect(),
        other => panic!("unexpected completion response: {other:?}"),
    }
}

fn diagnostic_codes(diagnostics: &[Diagnostic]) -> Vec<Option<&str>> {
    diagnostics
        .iter()
        .map(|diag| match diag.code.as_ref()? {
            NumberOrString::String(code) => Some(code.as_str()),
            NumberOrString::Number(_) => None,
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum BackendEvent {
    DidOpen,
    DidChange,
    DidClose,
    Completion,
    References,
    CodeLens,
    CodeAction,
    DidSave,
    DidChangeWatchedFiles,
    DidChangeConfiguration,
    DidChangeWorkspaceFolders,
}

#[tokio::test]
async fn backend_lsp_events_invalidate_or_preserve_package_cache() {
    let workspace = WorkspaceHarness::new(
        RootEntry {
            name: Some("root".to_string()),
            tasks: vec!["lint".to_string()],
            disk_state: DiskManifestState::Valid,
        },
        BTreeMap::from([(
            0,
            PackageEntry {
                name: "web".to_string(),
                toolchain: ToolchainKind::JavaScript,
                tasks: vec!["build".to_string(), "lint".to_string()],
                disk_state: DiskManifestState::Valid,
            },
        )]),
    );
    let backend = in_memory_backend();
    let turbo_json_uri =
        Url::from_file_path(workspace.root.join_component("turbo.json")).expect("turbo.json uri");
    let turbo_json_text = r#"{"tasks":{"web#build":{},"lint":{}}}"#;

    let initial_snapshot = workspace.discovery_snapshot();
    let initial_packages = Arc::new(LspPackages::from_repository_discovery(
        initial_snapshot.clone(),
    ));

    let events = [
        (BackendEvent::DidOpen, false),
        (BackendEvent::DidChange, false),
        (BackendEvent::Completion, false),
        (BackendEvent::References, false),
        (BackendEvent::CodeLens, false),
        (BackendEvent::CodeAction, false),
        (BackendEvent::DidClose, false),
        (BackendEvent::DidSave, true),
        (BackendEvent::DidChangeWatchedFiles, true),
        (BackendEvent::DidChangeConfiguration, true),
        (BackendEvent::DidChangeWorkspaceFolders, true),
    ];

    for (event, should_invalidate) in events {
        backend.packages.set(initial_packages.clone());
        let before_index_ptr = initial_packages.task_index() as *const _;

        match event {
            BackendEvent::DidOpen => {
                backend
                    .did_open(DidOpenTextDocumentParams {
                        text_document: TextDocumentItem {
                            uri: turbo_json_uri.clone(),
                            language_id: "json".to_string(),
                            version: 1,
                            text: turbo_json_text.to_string(),
                        },
                    })
                    .await;
            }
            BackendEvent::DidChange => {
                backend
                    .did_change(DidChangeTextDocumentParams {
                        text_document: VersionedTextDocumentIdentifier {
                            uri: turbo_json_uri.clone(),
                            version: 2,
                        },
                        content_changes: vec![TextDocumentContentChangeEvent {
                            range: None,
                            range_length: None,
                            text: turbo_json_text.to_string(),
                        }],
                    })
                    .await;
            }
            BackendEvent::DidClose => {
                backend
                    .did_close(DidCloseTextDocumentParams {
                        text_document: TextDocumentIdentifier {
                            uri: turbo_json_uri.clone(),
                        },
                    })
                    .await;
            }
            BackendEvent::Completion => {
                let response = backend
                    .completion(CompletionParams {
                        text_document_position: TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier {
                                uri: turbo_json_uri.clone(),
                            },
                            position: Position::new(0, 12),
                        },
                        work_done_progress_params: WorkDoneProgressParams::default(),
                        partial_result_params: Default::default(),
                        context: None,
                    })
                    .await
                    .expect("completion succeeds with warm cache");
                assert_eq!(
                    completion_labels_from_response(response),
                    initial_packages.completion_labels()
                );
            }
            BackendEvent::References => {
                let locations = backend
                    .references(ReferenceParams {
                        text_document_position: TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier {
                                uri: turbo_json_uri.clone(),
                            },
                            position: Position::new(0, 14),
                        },
                        work_done_progress_params: WorkDoneProgressParams::default(),
                        partial_result_params: Default::default(),
                        context: ReferenceContext {
                            include_declaration: true,
                        },
                    })
                    .await
                    .expect("references succeeds with warm cache")
                    .expect("references found for web#build");
                assert_eq!(locations, initial_packages.references("web#build"));
            }
            BackendEvent::CodeLens => {
                let lenses = backend
                    .code_lens(CodeLensParams {
                        text_document: TextDocumentIdentifier {
                            uri: turbo_json_uri.clone(),
                        },
                        work_done_progress_params: WorkDoneProgressParams::default(),
                        partial_result_params: Default::default(),
                    })
                    .await
                    .expect("code_lens succeeds")
                    .expect("code lenses returned");
                assert_eq!(lenses.len(), 2);
            }
            BackendEvent::CodeAction => {
                let actions = backend
                    .code_action(CodeActionParams {
                        text_document: TextDocumentIdentifier {
                            uri: turbo_json_uri.clone(),
                        },
                        range: Range::default(),
                        context: CodeActionContext::default(),
                        work_done_progress_params: WorkDoneProgressParams::default(),
                        partial_result_params: Default::default(),
                    })
                    .await
                    .expect("code_action succeeds");
                assert!(actions.is_some());
            }
            BackendEvent::DidSave => {
                backend
                    .did_save(DidSaveTextDocumentParams {
                        text_document: TextDocumentIdentifier {
                            uri: turbo_json_uri.clone(),
                        },
                        text: None,
                    })
                    .await;
            }
            BackendEvent::DidChangeWatchedFiles => {
                backend
                    .did_change_watched_files(DidChangeWatchedFilesParams { changes: vec![] })
                    .await;
            }
            BackendEvent::DidChangeConfiguration => {
                backend
                    .did_change_configuration(DidChangeConfigurationParams {
                        settings: json!({}),
                    })
                    .await;
            }
            BackendEvent::DidChangeWorkspaceFolders => {
                backend
                    .did_change_workspace_folders(DidChangeWorkspaceFoldersParams {
                        event: WorkspaceFoldersChangeEvent {
                            added: vec![],
                            removed: vec![],
                        },
                    })
                    .await;
            }
        }

        if should_invalidate {
            assert!(
                backend.packages.get().is_none(),
                "{event:?} must invalidate package cache"
            );
        } else {
            let cached = backend
                .packages
                .get()
                .unwrap_or_else(|| panic!("{event:?} must preserve package cache"));
            assert!(
                Arc::ptr_eq(&cached, &initial_packages),
                "{event:?} must keep identical cached Arc"
            );
            assert!(
                std::ptr::eq(cached.task_index(), before_index_ptr),
                "{event:?} must keep memoized task_index"
            );
        }
    }
}

#[tokio::test]
async fn backend_daemon_fallback_and_recovery() {
    let mut workspace = WorkspaceHarness::new(
        RootEntry {
            name: Some("root".to_string()),
            tasks: vec!["lint".to_string()],
            disk_state: DiskManifestState::Valid,
        },
        BTreeMap::from([(
            0,
            PackageEntry {
                name: "web".to_string(),
                toolchain: ToolchainKind::JavaScript,
                tasks: vec!["build".to_string()],
                disk_state: DiskManifestState::Valid,
            },
        )]),
    );
    let backend = in_memory_backend();
    let turbo_json_uri =
        Url::from_file_path(workspace.root.join_component("turbo.json")).expect("turbo.json uri");
    let turbo_json_with_errors = r#"{
      "globalDependencies": ["**/["],
      "tasks": {
        "web#build": { "dependsOn": ["web#build", "$OLD_ENV", "ghost#task"] }
      }
    }"#;

    assert!(matches!(
        backend.package_discovery().await,
        Err(package_graph::Error::Discovery(
            discovery::Error::Unavailable
        ))
    ));
    assert!(
        backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: turbo_json_uri.clone(),
                    },
                    position: Position::new(0, 0),
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .await
            .is_err()
    );

    backend
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: turbo_json_uri.clone(),
                language_id: "json".to_string(),
                version: 1,
                text: turbo_json_with_errors.to_string(),
            },
        })
        .await;
    assert!(
        backend
            .references(ReferenceParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: turbo_json_uri.clone(),
                    },
                    position: Position::new(3, 12),
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: Default::default(),
                context: ReferenceContext {
                    include_declaration: true,
                },
            })
            .await
            .is_err()
    );

    let rope = crop::Rope::from(turbo_json_with_errors);
    let fallback_diags = backend
        .compute_diagnostics(&rope)
        .await
        .expect("valid jsonc produces fallback diagnostics");
    let fallback_codes = diagnostic_codes(&fallback_diags);
    assert!(fallback_codes.contains(&Some("turbo:self-dependency")));
    assert!(fallback_codes.contains(&Some("deprecated:env-var")));
    assert!(
        fallback_diags
            .iter()
            .any(|diag| diag.message.starts_with("Invalid glob:"))
    );
    assert!(!fallback_codes.contains(&Some("turbo:no-such-package")));
    assert!(!fallback_codes.contains(&Some("turbo:no-such-task")));

    let initial_packages = Arc::new(LspPackages::from_repository_discovery(
        workspace.discovery_snapshot(),
    ));
    backend.packages.set(initial_packages.clone());
    let before_diags = backend
        .compute_diagnostics(&rope)
        .await
        .expect("diagnostics with warm cache");
    assert!(diagnostic_codes(&before_diags).contains(&Some("turbo:no-such-package")));
    assert!(!before_diags.iter().any(|diag| {
        diag.code == Some(NumberOrString::String("turbo:no-such-package".to_string()))
            && diag.message.contains("`web`")
    }));

    workspace.apply_mutation(&WorkspaceOp::RenamePackage {
        slot: 0,
        new_name: PKG_DOCS,
    });
    backend
        .did_save(DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier {
                uri: turbo_json_uri,
            },
            text: None,
        })
        .await;
    assert!(backend.packages.get().is_none());

    let fresh_snapshot = workspace.discovery_snapshot();
    let fresh_packages = LspPackages::from_repository_discovery(fresh_snapshot.clone());
    backend
        .packages
        .set(Arc::new(LspPackages::from_repository_discovery(
            fresh_snapshot,
        )));

    let completion = backend
        .completion(CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::from_file_path(workspace.root.join_component("turbo.json"))
                        .expect("uri"),
                },
                position: Position::new(0, 0),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .await
        .expect("completion after recovery");
    assert_eq!(
        completion_labels_from_response(completion),
        fresh_packages.completion_labels()
    );

    let after_diags = backend
        .compute_diagnostics(&rope)
        .await
        .expect("diagnostics after recovery");
    assert!(
        after_diags.iter().any(|diag| {
            diag.code == Some(NumberOrString::String("turbo:no-such-package".to_string()))
                && diag.message.contains("`web`")
        }),
        "renamed package `web` must now be reported as missing"
    );
}

#[test]
fn report_invalid_packages_and_tasks_exhaustive_truth_table() {
    let index = HashMap::from([
        (
            "build".to_string(),
            vec![Some("web".to_string()), Some("//".to_string())],
        ),
        ("lint".to_string(), vec![Some("docs".to_string())]),
    ]);
    let packages: HashSet<&str> = ["web", "docs", "//"].into_iter().collect();

    let cases = [
        ("build", false, None),
        ("build", true, None),
        ("missing", false, Some("turbo:no-such-task")),
        ("missing", true, None),
        ("web#build", false, None),
        ("web#build", true, None),
        ("web#lint", false, Some("turbo:no-such-task-in-package")),
        ("web#lint", true, Some("turbo:no-such-task-in-package")),
        ("web#missing", false, Some("turbo:no-such-task")),
        ("web#missing", true, Some("turbo:no-such-task")),
        ("ghost#build", false, Some("turbo:no-such-package")),
        ("ghost#missing", false, Some("turbo:no-such-package")),
        ("ghost#missing", true, Some("turbo:no-such-package")),
    ];

    for (query, is_transit, expected_code) in cases {
        let quoted = format!("\"{query}\"");
        let rope = crop::Rope::from(quoted.as_str());
        let transit_nodes = if is_transit {
            let task = query.split_once('#').map_or(query, |(_, t)| t);
            HashSet::from([task.to_string()])
        } else {
            HashSet::new()
        };
        let literal = StringLit {
            value: Cow::Borrowed(query),
            range: JsonRange {
                start: 0,
                end: quoted.len(),
            },
        };
        let mut diagnostics = Vec::new();
        report_invalid_packages_and_tasks(
            &index,
            &transit_nodes,
            &packages,
            &rope,
            &mut diagnostics,
            &literal,
        );
        let actual = diagnostic_codes(&diagnostics);
        match expected_code {
            None => assert!(
                actual.is_empty(),
                "query={query} transit={is_transit}: expected no diagnostic, got {actual:?}"
            ),
            Some(code) => assert_eq!(
                actual,
                vec![Some(code)],
                "query={query} transit={is_transit}"
            ),
        }
    }
}

#[test]
fn package_cache_recovers_after_poisoned_mutex() {
    let cache = Arc::new(LspPackageCache::default());
    let poisoned = cache.clone();
    let _ = std::thread::spawn(move || {
        let _guard = poisoned.0.lock().expect("acquire cache lock");
        panic!("poison cache mutex");
    })
    .join();

    assert!(cache.get().is_none());
    let packages = Arc::new(LspPackages::default());
    cache.set(packages.clone());
    assert!(Arc::ptr_eq(&cache.get().expect("recovered get"), &packages));
    cache.invalidate();
    assert!(cache.get().is_none());
}

#[test]
fn regression_rename_and_delete_clear_stale_completions_and_references() {
    let observed = run_discovery_history(
        RootEntry {
            name: Some("root".to_string()),
            tasks: vec!["lint".to_string()],
            disk_state: DiskManifestState::Valid,
        },
        BTreeMap::from([
            (
                0,
                PackageEntry {
                    name: "web".to_string(),
                    toolchain: ToolchainKind::JavaScript,
                    tasks: vec!["build".to_string(), "dev".to_string()],
                    disk_state: DiskManifestState::Valid,
                },
            ),
            (
                1,
                PackageEntry {
                    name: "docs".to_string(),
                    toolchain: ToolchainKind::JavaScript,
                    tasks: vec!["build".to_string()],
                    disk_state: DiskManifestState::Valid,
                },
            ),
        ]),
        vec![
            WorkspaceOp::Query,
            WorkspaceOp::RenamePackage {
                slot: 0,
                new_name: PKG_API,
            },
            WorkspaceOp::DeletePackage { slot: 1 },
            WorkspaceOp::ReplaceRootConfig {
                name: None,
                tasks: vec![TASK_TYPECHECK],
            },
            WorkspaceOp::Query,
            WorkspaceOp::Invalidate,
            WorkspaceOp::Query,
        ],
    );

    let labels = observed.completion_labels();
    assert_eq!(
        labels,
        vec![
            "//#typecheck",
            "api#build",
            "api#dev",
            "typecheck",
            "build",
            "dev",
        ]
    );
    assert!(observed.references("web#build").is_empty());
    assert!(observed.references("docs#build").is_empty());
    assert_eq!(observed.references("api#build").len(), 1);
}

#[test]
fn regression_transient_discovery_failure_does_not_cache_stale_or_empty_index() {
    let observed = run_discovery_history(
        RootEntry {
            name: None,
            tasks: vec!["lint".to_string()],
            disk_state: DiskManifestState::Valid,
        },
        BTreeMap::from([(
            0,
            PackageEntry {
                name: "web".to_string(),
                toolchain: ToolchainKind::JavaScript,
                tasks: vec!["build".to_string()],
                disk_state: DiskManifestState::Valid,
            },
        )]),
        vec![
            WorkspaceOp::Query,
            WorkspaceOp::SetDiscoveryHealth(DiscoveryHealth::TransientFailure),
            WorkspaceOp::Query,
            WorkspaceOp::Invalidate,
            WorkspaceOp::Query,
            WorkspaceOp::ReplacePackageConfig {
                slot: 0,
                name: PKG_UI,
                toolchain: ToolchainKind::JavaScript,
                tasks: vec![TASK_TEST],
            },
            WorkspaceOp::SetDiscoveryHealth(DiscoveryHealth::Healthy),
            WorkspaceOp::Query,
        ],
    );

    assert_eq!(
        observed.completion_labels(),
        vec!["//#lint", "@repo/ui#test", "lint", "test"]
    );
    assert!(observed.task_index().get("build").is_none());
    assert_eq!(
        observed.task_index().get("test"),
        Some(&vec![Some("@repo/ui".to_string())])
    );
}

#[test]
fn regression_duplicate_name_collision_and_recovery_restores_scoped_completions() {
    block_on_current_thread(async {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let root = AbsoluteSystemPathBuf::new(temp_dir.path().to_str().expect("UTF-8 temp dir"))
            .expect("absolute temp dir");
        let root_spec = GraphPackageSpec {
            name: None,
            tasks: vec!["lint".to_string()],
        };
        let mut packages = BTreeMap::from([
            (
                0,
                GraphPackageSpec {
                    name: Some("web".to_string()),
                    tasks: vec!["build".to_string()],
                },
            ),
            (
                1,
                GraphPackageSpec {
                    name: Some("docs".to_string()),
                    tasks: vec!["build".to_string()],
                },
            ),
            (
                2,
                GraphPackageSpec {
                    name: Some("@repo/ui".to_string()),
                    tasks: vec!["test".to_string()],
                },
            ),
        ]);

        let cache = LspPackageCache::default();
        let initial = Arc::new(build_graph_packages(&root, &root_spec, &packages, false).await);
        cache.set(initial);

        packages.get_mut(&1).expect("slot 1").name = Some("web".to_string());
        cache.invalidate();
        let collided = Arc::new(build_graph_packages(&root, &root_spec, &packages, false).await);
        cache.set(collided.clone());
        assert_eq!(collided.task_index().get("build"), Some(&vec![None]));
        assert!(std::ptr::eq(collided.task_index(), collided.task_index()));
        assert!(
            !collided
                .completion_labels()
                .iter()
                .any(|l| l == "web#build")
        );
        assert!(
            collided
                .completion_labels()
                .contains(&"@repo/ui#test".to_string())
        );

        packages.remove(&1);
        cache.invalidate();
        let recovered = Arc::new(build_graph_packages(&root, &root_spec, &packages, false).await);
        let fresh = build_graph_packages(&root, &root_spec, &packages, false).await;
        cache.set(recovered.clone());
        assert_eq!(recovered.completion_labels(), fresh.completion_labels());
        assert_eq!(recovered.task_index(), fresh.task_index());
        assert!(
            recovered
                .completion_labels()
                .contains(&"web#build".to_string())
        );
    });
}

#[test]
fn regression_config_replacement_across_toolchains_and_missing_manifest_recovery() {
    let observed = run_discovery_history(
        RootEntry {
            name: None,
            tasks: vec!["lint".to_string()],
            disk_state: DiskManifestState::Valid,
        },
        BTreeMap::from([(
            4,
            PackageEntry {
                name: "worker".to_string(),
                toolchain: ToolchainKind::JavaScript,
                tasks: vec!["build".to_string()],
                disk_state: DiskManifestState::Valid,
            },
        )]),
        vec![
            WorkspaceOp::Query,
            WorkspaceOp::CorruptOrRemoveManifest {
                slot: 4,
                missing: true,
            },
            WorkspaceOp::Invalidate,
            WorkspaceOp::Query,
            WorkspaceOp::ReplacePackageConfig {
                slot: 4,
                name: PKG_WORKER,
                toolchain: ToolchainKind::Rust,
                tasks: vec![TASK_TEST],
            },
            WorkspaceOp::Invalidate,
            WorkspaceOp::Query,
            WorkspaceOp::ReplacePackageConfig {
                slot: 4,
                name: PKG_WORKER,
                toolchain: ToolchainKind::JavaScript,
                tasks: vec![TASK_DEV],
            },
            WorkspaceOp::Invalidate,
            WorkspaceOp::Query,
        ],
    );

    assert_eq!(
        observed.completion_labels(),
        vec!["//#lint", "worker#dev", "lint", "dev"]
    );
    assert_eq!(observed.references("worker#dev").len(), 1);
    assert!(observed.references("worker#build").is_empty());
}
