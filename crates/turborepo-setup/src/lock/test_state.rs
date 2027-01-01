use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use proptest::prelude::*;
use serde_json::{Map, Value, json};

use super::{
    Artifact, Declaration, DeclarationMap, Document, Ecosystems, Format, Installation, Lock,
    Platform, SCHEMA_VERSION, Snapshot, Tool,
    reconcile::{self, Mode, Resolution},
};

const MANAGED_FILES: [&str; 12] = [
    ".nvmrc",
    ".node-version",
    "package.json",
    "rust-toolchain",
    "rust-toolchain.toml",
    "go.mod",
    "go.work",
    ".python-version",
    "uv.toml",
    "pyproject.toml",
    "turbo.json",
    "turbo.jsonc",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeSource {
    Nvmrc,
    NodeVersion,
    Engines,
    DevEngines,
    NvmrcAndNodeVersion,
    NvmrcAndEngines,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeRequest {
    V22,
    V24,
    V25,
}

impl NodeRequest {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::V22 => "22.x",
            Self::V24 => "24.x",
            Self::V25 => "25.x",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeDecl {
    pub(crate) source: NodeSource,
    pub(crate) request: NodeRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManagerKind {
    Npm,
    Pnpm,
    Yarn,
    Bun,
}

impl ManagerKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
        }
    }

    pub(crate) fn version(self, variant: u8) -> &'static str {
        match (self, variant % 2) {
            (Self::Npm, 0) => "11.0.0",
            (Self::Npm, _) => "11.1.0",
            (Self::Pnpm, 0) => "10.0.0",
            (Self::Pnpm, _) => "10.1.0",
            (Self::Yarn, 0) => "4.5.0",
            (Self::Yarn, _) => "4.6.0",
            (Self::Bun, 0) => "1.2.0",
            (Self::Bun, _) => "1.3.0",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManagerSource {
    PackageManager,
    DevEngines,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ManagerDecl {
    pub(crate) kind: ManagerKind,
    pub(crate) source: ManagerSource,
    pub(crate) variant: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RustSource {
    Legacy,
    Toml,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RustChannel {
    Stable,
    V185,
    V186,
}

impl RustChannel {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::V185 => "1.85.0",
            Self::V186 => "1.86.0",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RustDecl {
    pub(crate) source: RustSource,
    pub(crate) channel: RustChannel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoSource {
    GoMod,
    GoWork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoVersionDecl {
    V123,
    V124,
}

impl GoVersionDecl {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::V123 => "1.23.0",
            Self::V124 => "1.24.0",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GoDecl {
    pub(crate) source: GoSource,
    pub(crate) version: GoVersionDecl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PythonSource {
    PythonVersion,
    Pyproject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PythonRequest {
    V312,
    V313,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PythonDecl {
    pub(crate) source: PythonSource,
    pub(crate) request: PythonRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UvSource {
    UvToml,
    Pyproject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UvRequest {
    V06,
    V07,
}

impl UvRequest {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::V06 => "==0.6.0",
            Self::V07 => "==0.7.0",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UvDecl {
    pub(crate) source: UvSource,
    pub(crate) request: UvRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfigFile {
    Absent,
    TurboJson,
    TurboJsonc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdditionalDecl {
    pub(crate) config: ConfigFile,
    pub(crate) tool_a: Option<u8>,
    pub(crate) tool_b: Option<u8>,
}

impl AdditionalDecl {
    pub(crate) fn empty() -> Self {
        Self {
            config: ConfigFile::Absent,
            tool_a: None,
            tool_b: None,
        }
    }

    pub(crate) fn effective_config(self) -> ConfigFile {
        if (self.tool_a.is_some() || self.tool_b.is_some()) && self.config == ConfigFile::Absent {
            ConfigFile::TurboJson
        } else {
            self.config
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RepoState {
    pub(crate) node: Option<NodeDecl>,
    pub(crate) manager: Option<ManagerDecl>,
    pub(crate) rust: Option<RustDecl>,
    pub(crate) go: Option<GoDecl>,
    pub(crate) python: Option<PythonDecl>,
    pub(crate) uv: Option<UvDecl>,
    pub(crate) additional: AdditionalDecl,
    pub(crate) description_rev: Option<u8>,
}

impl RepoState {
    pub(crate) fn empty() -> Self {
        Self {
            node: None,
            manager: None,
            rust: None,
            go: None,
            python: None,
            uv: None,
            additional: AdditionalDecl::empty(),
            description_rev: None,
        }
    }

    pub(crate) fn init_repo(&self) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        crate::git::fake_repository(root.path()).unwrap();
        fs::write(root.path().join(".gitignore"), "/.turbo/\n").unwrap();
        self.write_to(root.path());
        root
    }

    pub(crate) fn write_to(&self, root: &Path) {
        let mut desired: BTreeMap<&'static str, Vec<u8>> = BTreeMap::new();

        let mut pkg = Map::new();
        let mut dev_engines = Map::new();
        if let Some(rev) = self.description_rev {
            pkg.insert("description".into(), json!(format!("repo-rev-{rev}")));
        }

        if let Some(node) = self.node {
            let req = node.request.as_str();
            match node.source {
                NodeSource::Nvmrc => {
                    desired.insert(".nvmrc", format!("{req}\n").into_bytes());
                }
                NodeSource::NodeVersion => {
                    desired.insert(".node-version", format!("{req}\n").into_bytes());
                }
                NodeSource::Engines => {
                    pkg.insert("engines".into(), json!({ "node": req }));
                }
                NodeSource::DevEngines => {
                    dev_engines.insert("runtime".into(), json!({ "name": "node", "version": req }));
                }
                NodeSource::NvmrcAndNodeVersion => {
                    desired.insert(".nvmrc", format!("{req}\n").into_bytes());
                    desired.insert(".node-version", format!("{req}\n").into_bytes());
                }
                NodeSource::NvmrcAndEngines => {
                    desired.insert(".nvmrc", format!("{req}\n").into_bytes());
                    pkg.insert("engines".into(), json!({ "node": req }));
                }
            }
        }

        if let Some(manager) = self.manager {
            let name = manager.kind.name();
            let version = manager.kind.version(manager.variant);
            match manager.source {
                ManagerSource::PackageManager => {
                    pkg.insert("packageManager".into(), json!(format!("{name}@{version}")));
                }
                ManagerSource::DevEngines => {
                    dev_engines.insert(
                        "packageManager".into(),
                        json!({ "name": name, "version": version }),
                    );
                }
                ManagerSource::Both => {
                    pkg.insert("packageManager".into(), json!(format!("{name}@{version}")));
                    dev_engines.insert(
                        "packageManager".into(),
                        json!({ "name": name, "version": version }),
                    );
                }
            }
        }

        if !dev_engines.is_empty() {
            pkg.insert("devEngines".into(), Value::Object(dev_engines));
        }
        if !pkg.is_empty() {
            desired.insert(
                "package.json",
                serde_json::to_vec(&Value::Object(pkg)).unwrap(),
            );
        }

        if let Some(rust) = self.rust {
            let channel = rust.channel.as_str();
            match rust.source {
                RustSource::Legacy => {
                    desired.insert("rust-toolchain", format!("{channel}\n").into_bytes());
                }
                RustSource::Toml => {
                    desired.insert(
                        "rust-toolchain.toml",
                        format!("[toolchain]\nchannel = \"{channel}\"\n").into_bytes(),
                    );
                }
            }
        }

        if let Some(go) = self.go {
            let version = go.version.as_str();
            match go.source {
                GoSource::GoMod => {
                    desired.insert(
                        "go.mod",
                        format!("module example.test/app\n\ngo {version}\n").into_bytes(),
                    );
                }
                GoSource::GoWork => {
                    desired.insert("go.work", format!("go {version}\n").into_bytes());
                }
            }
        }

        let mut pyproject = String::new();
        if let Some(python) = self.python {
            match python.source {
                PythonSource::PythonVersion => {
                    let req = match python.request {
                        PythonRequest::V312 => "3.12",
                        PythonRequest::V313 => "3.13",
                    };
                    desired.insert(".python-version", format!("{req}\n").into_bytes());
                }
                PythonSource::Pyproject => {
                    let req = match python.request {
                        PythonRequest::V312 => ">=3.12",
                        PythonRequest::V313 => ">=3.13",
                    };
                    pyproject.push_str(&format!("[project]\nrequires-python = \"{req}\"\n"));
                }
            }
        }

        if let Some(uv) = self.uv {
            let req = uv.request.as_str();
            match uv.source {
                UvSource::UvToml => {
                    desired.insert(
                        "uv.toml",
                        format!("required-version = \"{req}\"\n").into_bytes(),
                    );
                }
                UvSource::Pyproject => {
                    if !pyproject.is_empty() {
                        pyproject.push('\n');
                    }
                    pyproject.push_str(&format!("[tool.uv]\nrequired-version = \"{req}\"\n"));
                }
            }
        }

        if !pyproject.is_empty() {
            desired.insert("pyproject.toml", pyproject.into_bytes());
        }

        let cfg = self.additional.effective_config();
        if cfg != ConfigFile::Absent {
            let mut tools = Map::new();
            for (name, rev) in [
                ("tool-a", self.additional.tool_a),
                ("tool-b", self.additional.tool_b),
            ] {
                if let Some(rev) = rev {
                    let version = format!("1.{}.0", rev % 3);
                    let sha = format!("{:064x}", (rev as u64) + 0x100);
                    tools.insert(
                        name.into(),
                        json!({
                            "version": version,
                            "artifacts": {
                                "linux-x64-gnu": {
                                    "url": format!("https://downloads.example.test/{name}-{version}.tar.gz"),
                                    "sha256": sha,
                                    "format": "tar-gz",
                                    "rootPrefix": format!("{name}-{version}"),
                                    "executables": { name: format!("bin/{name}") }
                                }
                            }
                        }),
                    );
                }
            }
            let body = if tools.is_empty() {
                json!({ "futureFlags": { "experimentalSetup": true } })
            } else {
                json!({
                    "futureFlags": { "experimentalSetup": true },
                    "setup": { "additionalTools": Value::Object(tools) }
                })
            };
            let file = match cfg {
                ConfigFile::TurboJson => "turbo.json",
                ConfigFile::TurboJsonc => "turbo.jsonc",
                ConfigFile::Absent => unreachable!(),
            };
            desired.insert(file, serde_json::to_vec(&body).unwrap());
        }

        for file in MANAGED_FILES {
            let path = root.join(file);
            if let Some(bytes) = desired.get(file) {
                fs::write(&path, bytes).unwrap();
            } else if path.exists() {
                fs::remove_file(&path).unwrap();
            }
        }
    }

    pub(crate) fn apply(&mut self, transition: Transition) {
        match transition {
            Transition::Noop => {}
            Transition::SetNode(node) => self.node = node,
            Transition::RelocateNode(source) => {
                if let Some(node) = &mut self.node {
                    node.source = source;
                }
            }
            Transition::SetManager(manager) => self.manager = manager,
            Transition::RelocateManager(source) => {
                if let Some(manager) = &mut self.manager {
                    manager.source = source;
                }
            }
            Transition::SetRust(rust) => self.rust = rust,
            Transition::RelocateRust => {
                if let Some(rust) = &mut self.rust {
                    rust.source = match rust.source {
                        RustSource::Legacy => RustSource::Toml,
                        RustSource::Toml => RustSource::Legacy,
                    };
                }
            }
            Transition::SetGo(go) => self.go = go,
            Transition::RelocateGo => {
                if let Some(go) = &mut self.go {
                    go.source = match go.source {
                        GoSource::GoMod => GoSource::GoWork,
                        GoSource::GoWork => GoSource::GoMod,
                    };
                }
            }
            Transition::SetPython(python) => self.python = python,
            Transition::RelocatePython => {
                if let Some(python) = &mut self.python {
                    python.source = match python.source {
                        PythonSource::PythonVersion => PythonSource::Pyproject,
                        PythonSource::Pyproject => PythonSource::PythonVersion,
                    };
                }
            }
            Transition::SetUv(uv) => self.uv = uv,
            Transition::RelocateUv => {
                if let Some(uv) = &mut self.uv {
                    uv.source = match uv.source {
                        UvSource::UvToml => UvSource::Pyproject,
                        UvSource::Pyproject => UvSource::UvToml,
                    };
                }
            }
            Transition::SetAdditional(additional) => self.additional = additional,
            Transition::RelocateConfig => {
                self.additional.config = match self.additional.effective_config() {
                    ConfigFile::TurboJson => ConfigFile::TurboJsonc,
                    ConfigFile::TurboJsonc => ConfigFile::TurboJson,
                    ConfigFile::Absent => ConfigFile::TurboJson,
                };
            }
            Transition::TouchUnrelatedManifest(rev) => self.description_rev = rev,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transition {
    Noop,
    SetNode(Option<NodeDecl>),
    RelocateNode(NodeSource),
    SetManager(Option<ManagerDecl>),
    RelocateManager(ManagerSource),
    SetRust(Option<RustDecl>),
    RelocateRust,
    SetGo(Option<GoDecl>),
    RelocateGo,
    SetPython(Option<PythonDecl>),
    RelocatePython,
    SetUv(Option<UvDecl>),
    RelocateUv,
    SetAdditional(AdditionalDecl),
    RelocateConfig,
    TouchUnrelatedManifest(Option<u8>),
}

pub(crate) fn version_for(id: &str, generation: u32) -> String {
    match id {
        "node" => format!("24.0.{generation}"),
        "npm" => format!("11.0.{generation}"),
        "pnpm" => format!("10.0.{generation}"),
        "yarn" => format!("4.5.{generation}"),
        "bun" => format!("1.2.{generation}"),
        "rust" => format!("1.85.{generation}"),
        "rustup" => format!("1.27.{generation}"),
        "go" => format!("1.23.{generation}"),
        "python" => format!("3.12.{generation}"),
        "uv" => format!("0.6.{generation}"),
        other => panic!("unexpected native adapter id: {other}"),
    }
}

pub(crate) fn set_node_bundled_exports(tool: &mut Tool, bundled: bool) {
    tool.options.remove("bundled-npm");
    if bundled {
        tool.options
            .insert("bundled-npm".into(), vec!["11.0.0".into()]);
    }
    let Installation::Managed { artifacts } = &mut tool.installation else {
        panic!("expected managed installation");
    };
    for parts in artifacts.values_mut() {
        for artifact in parts.values_mut() {
            for name in ["npm", "npx"] {
                if bundled {
                    artifact
                        .executables
                        .insert(name.into(), format!("bin/{name}"));
                } else {
                    artifact.executables.remove(name);
                }
            }
        }
    }
}

pub(crate) fn build_native_tool(
    id: &str,
    declarations: Vec<Declaration>,
    generation: u32,
    bundled_npm: bool,
) -> Tool {
    let version = version_for(id, generation);
    let sha = format!("{:064x}", (generation as u64) + 1);
    let mut tool = Tool {
        adapter: id.into(),
        version: version.clone(),
        declarations,
        options: BTreeMap::new(),
        installation: Installation::Managed {
            artifacts: BTreeMap::from([(
                Platform::LinuxX64Gnu,
                BTreeMap::from([(
                    "distribution".into(),
                    Artifact {
                        url: format!("https://example.test/{id}-{version}.tgz"),
                        sha256: Some(sha),
                        sha512: None,
                        format: Format::TarGz,
                        alternates: BTreeMap::new(),
                        root_prefix: Some("package".into()),
                        destination: None,
                        executables: BTreeMap::from([(id.into(), format!("bin/{id}"))]),
                    },
                )]),
            )]),
        },
    };
    if id == "node" && bundled_npm {
        set_node_bundled_exports(&mut tool, true);
    }
    tool
}

/// Build a valid complete Lock directly from a Snapshot's declarations and
/// additional tools, optionally preserving unchanged entries from `previous`.
pub(crate) fn lock_from_snapshot(
    snapshot: &Snapshot,
    previous: Option<&Lock>,
    generation: u32,
    bundled_npm_when_unmanaged: bool,
) -> Lock {
    let npm_declared = snapshot.declarations().contains_key("npm");
    let mut tools = BTreeMap::new();
    for (id, decls) in snapshot.declarations() {
        let reused = previous
            .and_then(|lock| lock.tools().get(id))
            .filter(|old| {
                sorted_declarations(&old.declarations) == sorted_declarations(decls)
                    && (id != "node"
                        || (old.options.contains_key("bundled-npm")
                            == (bundled_npm_when_unmanaged && !npm_declared)))
            });
        let tool = match reused {
            Some(old) => old.clone(),
            None => build_native_tool(
                id,
                decls.clone(),
                generation,
                id == "node" && bundled_npm_when_unmanaged && !npm_declared,
            ),
        };
        tools.insert(id.clone(), tool);
    }
    tools.extend(snapshot.additional_tools().clone());
    Lock::new(Document {
        schema_version: SCHEMA_VERSION,
        tools,
    })
    .unwrap()
}

/// Deterministic test resolver callback driven purely by `Resolution<'_>`:
/// preserves unaffected previous tools, adjusts only Node bundled-npm exports
/// for `ownership_ids`, and stamps generation-indexed pins for `version_ids`.
pub(crate) fn resolve_from_snapshot(
    input: Resolution<'_>,
    generation: u32,
    bundled_npm_when_unmanaged: bool,
) -> Result<Lock, reconcile::Error> {
    let snapshot = input.snapshot();
    let previous = input.previous_selection();
    let npm_declared = snapshot.declarations().contains_key("npm");
    let mut tools = BTreeMap::new();
    for (id, decls) in snapshot.declarations() {
        let tool = if input.version_ids().contains(id) {
            build_native_tool(
                id,
                decls.clone(),
                generation,
                id == "node" && bundled_npm_when_unmanaged && !npm_declared,
            )
        } else if input.ownership_ids().contains(id) {
            let mut node = previous
                .and_then(|lock| lock.tools().get(id))
                .expect("ownership_ids requires previous selection")
                .clone();
            set_node_bundled_exports(&mut node, bundled_npm_when_unmanaged && !npm_declared);
            node
        } else {
            previous
                .and_then(|lock| lock.tools().get(id))
                .expect("unaffected tool must exist in previous selection")
                .clone()
        };
        tools.insert(id.clone(), tool);
    }
    Ok(Lock::new(Document {
        schema_version: SCHEMA_VERSION,
        tools,
    })?)
}

pub(crate) fn sorted_declarations(values: &[Declaration]) -> Vec<Declaration> {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| (&a.file, &a.field, &a.request).cmp(&(&b.file, &b.field, &b.request)));
    sorted
}

pub(crate) fn normalized_declaration_map(map: &DeclarationMap) -> DeclarationMap {
    map.iter()
        .map(|(id, values)| (id.clone(), sorted_declarations(values)))
        .collect()
}

/// Independent expected drift/resolution sets derived solely from `previous`
/// lock and captured `Snapshot` projections.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExpectedPlan {
    pub(crate) changed: BTreeSet<String>,
    pub(crate) version_ids: BTreeSet<String>,
    pub(crate) ownership_ids: BTreeSet<String>,
}

pub(crate) fn expected_plan(
    snapshot: &Snapshot,
    previous: Option<&Lock>,
    mode: Mode,
) -> ExpectedPlan {
    let current = snapshot.declarations();
    let additional = snapshot.additional_tools();
    let mut changed = BTreeSet::new();
    let all_ids: BTreeSet<_> = current
        .keys()
        .chain(additional.keys())
        .chain(previous.into_iter().flat_map(|lock| lock.tools().keys()))
        .cloned()
        .collect();
    for id in all_ids {
        let old = previous.and_then(|lock| lock.tools().get(&id));
        let same = if let Some(add) = additional.get(&id) {
            old == Some(add)
        } else if let (Some(old_tool), Some(decls)) = (old, current.get(&id)) {
            sorted_declarations(&old_tool.declarations) == sorted_declarations(decls)
        } else {
            false
        };
        if !same {
            changed.insert(id);
        }
    }
    let version_ids: BTreeSet<_> = current
        .keys()
        .filter(|id| mode == Mode::Refresh || changed.contains(*id))
        .cloned()
        .collect();
    let ownership_ids = if current.contains_key("node")
        && !version_ids.contains("node")
        && ["npm", "pnpm"]
            .iter()
            .any(|id| changed.contains(*id) || version_ids.contains(*id))
    {
        BTreeSet::from(["node".into()])
    } else {
        BTreeSet::new()
    };
    ExpectedPlan {
        changed,
        version_ids,
        ownership_ids,
    }
}

pub(crate) fn arb_ecosystems() -> impl Strategy<Value = Ecosystems> {
    (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(python, rust, go)| Ecosystems {
        python,
        rust,
        go,
    })
}

pub(crate) fn arb_node_source() -> impl Strategy<Value = NodeSource> {
    prop_oneof![
        Just(NodeSource::Nvmrc),
        Just(NodeSource::NodeVersion),
        Just(NodeSource::Engines),
        Just(NodeSource::DevEngines),
        Just(NodeSource::NvmrcAndNodeVersion),
        Just(NodeSource::NvmrcAndEngines),
    ]
}

pub(crate) fn arb_node_decl() -> impl Strategy<Value = NodeDecl> {
    (
        arb_node_source(),
        prop_oneof![
            Just(NodeRequest::V22),
            Just(NodeRequest::V24),
            Just(NodeRequest::V25),
        ],
    )
        .prop_map(|(source, request)| NodeDecl { source, request })
}

pub(crate) fn arb_manager_source() -> impl Strategy<Value = ManagerSource> {
    prop_oneof![
        Just(ManagerSource::PackageManager),
        Just(ManagerSource::DevEngines),
        Just(ManagerSource::Both),
    ]
}

pub(crate) fn arb_manager_decl() -> impl Strategy<Value = ManagerDecl> {
    (
        prop_oneof![
            Just(ManagerKind::Npm),
            Just(ManagerKind::Pnpm),
            Just(ManagerKind::Yarn),
            Just(ManagerKind::Bun),
        ],
        arb_manager_source(),
        0u8..2u8,
    )
        .prop_map(|(kind, source, variant)| ManagerDecl {
            kind,
            source,
            variant,
        })
}

pub(crate) fn arb_rust_decl() -> impl Strategy<Value = RustDecl> {
    (
        prop_oneof![Just(RustSource::Legacy), Just(RustSource::Toml)],
        prop_oneof![
            Just(RustChannel::Stable),
            Just(RustChannel::V185),
            Just(RustChannel::V186),
        ],
    )
        .prop_map(|(source, channel)| RustDecl { source, channel })
}

pub(crate) fn arb_go_decl() -> impl Strategy<Value = GoDecl> {
    (
        prop_oneof![Just(GoSource::GoMod), Just(GoSource::GoWork)],
        prop_oneof![Just(GoVersionDecl::V123), Just(GoVersionDecl::V124)],
    )
        .prop_map(|(source, version)| GoDecl { source, version })
}

pub(crate) fn arb_python_decl() -> impl Strategy<Value = PythonDecl> {
    (
        prop_oneof![
            Just(PythonSource::PythonVersion),
            Just(PythonSource::Pyproject)
        ],
        prop_oneof![Just(PythonRequest::V312), Just(PythonRequest::V313)],
    )
        .prop_map(|(source, request)| PythonDecl { source, request })
}

pub(crate) fn arb_uv_decl() -> impl Strategy<Value = UvDecl> {
    (
        prop_oneof![Just(UvSource::UvToml), Just(UvSource::Pyproject)],
        prop_oneof![Just(UvRequest::V06), Just(UvRequest::V07)],
    )
        .prop_map(|(source, request)| UvDecl { source, request })
}

pub(crate) fn arb_additional_decl() -> impl Strategy<Value = AdditionalDecl> {
    (
        prop_oneof![
            Just(ConfigFile::Absent),
            Just(ConfigFile::TurboJson),
            Just(ConfigFile::TurboJsonc),
        ],
        proptest::option::of(0u8..3u8),
        proptest::option::of(0u8..3u8),
    )
        .prop_map(|(config, tool_a, tool_b)| AdditionalDecl {
            config,
            tool_a,
            tool_b,
        })
}

pub(crate) fn arb_repo_state() -> impl Strategy<Value = RepoState> {
    (
        proptest::option::of(arb_node_decl()),
        proptest::option::of(arb_manager_decl()),
        proptest::option::of(arb_rust_decl()),
        proptest::option::of(arb_go_decl()),
        proptest::option::of(arb_python_decl()),
        proptest::option::of(arb_uv_decl()),
        arb_additional_decl(),
        proptest::option::of(0u8..3u8),
    )
        .prop_map(
            |(node, manager, rust, go, python, uv, additional, description_rev)| RepoState {
                node,
                manager,
                rust,
                go,
                python,
                uv,
                additional,
                description_rev,
            },
        )
}

pub(crate) fn arb_transition() -> impl Strategy<Value = Transition> {
    prop_oneof![
        2 => Just(Transition::Noop),
        2 => proptest::option::of(arb_node_decl()).prop_map(Transition::SetNode),
        2 => arb_node_source().prop_map(Transition::RelocateNode),
        2 => proptest::option::of(arb_manager_decl()).prop_map(Transition::SetManager),
        2 => arb_manager_source().prop_map(Transition::RelocateManager),
        1 => proptest::option::of(arb_rust_decl()).prop_map(Transition::SetRust),
        1 => Just(Transition::RelocateRust),
        1 => proptest::option::of(arb_go_decl()).prop_map(Transition::SetGo),
        1 => Just(Transition::RelocateGo),
        1 => proptest::option::of(arb_python_decl()).prop_map(Transition::SetPython),
        1 => Just(Transition::RelocatePython),
        1 => proptest::option::of(arb_uv_decl()).prop_map(Transition::SetUv),
        1 => Just(Transition::RelocateUv),
        2 => arb_additional_decl().prop_map(Transition::SetAdditional),
        2 => Just(Transition::RelocateConfig),
        1 => proptest::option::of(0u8..3u8).prop_map(Transition::TouchUnrelatedManifest),
    ]
}
