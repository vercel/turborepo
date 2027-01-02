//! Content-addressed trees and environments in the user store, the setup
//! session that converges one repository onto an environment, and the
//! lockless activation run, exec and the shell hook render from it.
//!
//! ```text
//! <store>/tmp/                         private staging on the store's filesystem
//! <store>/trees/<tree>/{seal.json, root/}   immutable, verified once at install
//! <store>/envs/<env>/{seal.json, bin/}      immutable, shared by equal selections
//! <store>/repos/<repo>/bin -> ../../envs/<env>/bin
//! <repo>/.turbo/bin -> <store>/repos/<repo>/bin     editors only; never read
//! ```

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Error, Export, Staging, Tool, TreeRef, UserStore, VarValue, create_directory, directory,
    is_sha256, launcher, make_read_only, owner_only_directory, read_bounded, real_directory,
    relative_path, repo_turbo::RepoTurbo, selection, sha256_hex, shim_name, sync_directory,
    sync_tree, tree_hash, validate_tools, write_private,
};

/// Bump when the store's tree layout or seal changes. A change in how one
/// adapter stages bumps that adapter's own [`Staging`] revision instead.
const TREE_REVISION: u32 = 2;
/// Bump when environment rendering changes, so no turbo trusts shims another
/// rendered differently.
const ENV_REVISION: u32 = 2;
const SEAL_SCHEMA: u32 = 1;
/// Hex characters of the spec's digest in a tree's name: its first 128 bits.
///
/// The name is short for Windows. There, `link.exe` cannot open a file whose
/// path has more than 259 characters. Rust's MSVC targets link with it by
/// default, and it opens the standard library in the toolchain's tree. In
/// the default store, the longest of those paths leaves 33 characters for the
/// user name.
const TREE_KEY_LEN: usize = 32;

/// Names a selection's environment: the SHA-256 of its canonical tool list.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EnvKey(String);

impl EnvKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EnvKey {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Error> {
        if is_sha256(&value) {
            Ok(Self(value))
        } else {
            Err(Error::InvalidInventory)
        }
    }
}

impl From<EnvKey> for String {
    fn from(key: EnvKey) -> Self {
        key.0
    }
}

impl fmt::Display for EnvKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A complete, validated tool set for one host, sorted by id. Its key names
/// the environment every repository selecting exactly these tools shares.
/// The key hashes every field of every tool, so it changes whenever any
/// tree key its shims name changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    tools: Vec<Tool>,
    key: EnvKey,
    /// Each tool's tree key, by id.
    trees: BTreeMap<String, String>,
}

impl Selection {
    pub fn new(mut tools: Vec<Tool>) -> Result<Self, Error> {
        validate_tools(&tools)?;
        tools.sort_by(|a, b| a.id.cmp(&b.id));
        let mut bytes = format!("turbo-env\0{ENV_REVISION}\0").into_bytes();
        bytes.extend(serde_json::to_vec(&tools)?);
        let key = EnvKey(sha256_hex(&bytes));
        let trees = (tools.iter())
            .filter(|tool| !tool.is_host())
            .map(|tool| Ok((tool.id.clone(), TreeId::of(tool)?.key)))
            .collect::<Result<_, Error>>()?;
        Ok(Self { tools, key, trees })
    }

    /// The key of the selected tool `id`'s tree.
    fn tree_key(&self, id: &str) -> Option<&str> {
        self.trees.get(id).map(String::as_str)
    }

    pub(crate) fn tree_keys(&self) -> impl Iterator<Item = &str> {
        self.trees.values().map(String::as_str)
    }

    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    pub fn key(&self) -> &EnvKey {
        &self.key
    }
}

/// Everything that makes a tree's bytes: the verified artifact and how its
/// adapter stages it. Never its exports or the other tools it serves, so
/// selections that stage the same artifact the same way share one tree. The
/// seal stores it, and reuse requires the sealed spec to equal the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TreeSpec {
    id: String,
    version: String,
    platform: String,
    artifact_sha256: String,
    staging: Staging,
}

/// A tool's tree spec and the key that names its directory: the start of the
/// hash of the spec's canonical serialization.
struct TreeId {
    spec: TreeSpec,
    key: String,
}

impl TreeId {
    fn of(tool: &Tool) -> Result<Self, Error> {
        let spec = TreeSpec {
            id: tool.id.clone(),
            version: tool.version.clone(),
            platform: tool.platform.clone(),
            artifact_sha256: tool.artifact_sha256.clone(),
            staging: tool.staging.clone(),
        };
        let mut bytes = format!("turbo-tree\0{TREE_REVISION}\0").into_bytes();
        bytes.extend(serde_json::to_vec(&spec)?);
        let mut key = sha256_hex(&bytes);
        key.truncate(TREE_KEY_LEN);
        Ok(Self { spec, key })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TreeSeal {
    schema: u32,
    spec: TreeSpec,
    tree_sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvSeal {
    schema: u32,
    tools: Vec<Tool>,
    /// The SHA-256 of the launcher program in `bin`, when `bin` has launchers.
    /// It vouches for those bytes as a tree's seal vouches for the tree, so
    /// a turbo that embeds another launcher program still uses them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launcher_sha256: Option<String>,
}

enum TreeState {
    Missing,
    Damaged,
    /// The sealed `tree_sha256`.
    Usable(String),
}

/// How setup decides a sealed tree or environment is reusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reuse {
    /// Trust the seal setup wrote when it verified the artifact.
    Sealed,
    /// Re-hash every selected tree and re-check the environment first, and
    /// replace whatever no longer matches (`turbo setup --force`).
    Verified,
}

/// What [`SetupSession::ensure`] did.
#[derive(Debug, PartialEq, Eq)]
pub struct Ensured {
    pub env: EnvKey,
    /// Tools whose trees this setup staged; every other tree was reused.
    pub installed: BTreeSet<String>,
}

pub struct SetupSession<'s> {
    store: &'s UserStore,
    repo: PathBuf,
    reuse: Reuse,
    verified: RefCell<BTreeMap<String, bool>>,
}

/// What renders a recorded environment for run, exec, the shell hook and
/// setup's dependency installers. Every path is absolute; only `stable_bin`
/// moves when the repository switches environments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activation {
    env: EnvKey,
    bin: PathBuf,
    stable_bin: PathBuf,
    vars: BTreeMap<String, OsString>,
    targets: Vec<String>,
}

impl Activation {
    pub fn env(&self) -> &EnvKey {
        &self.env
    }

    /// The environment's own immutable `bin`.
    pub fn bin(&self) -> &Path {
        &self.bin
    }

    /// The repository's link to its current environment's `bin`.
    pub fn stable_bin(&self) -> &Path {
        &self.stable_bin
    }

    /// Absolute runtime variables, including the repository's `CARGO_HOME`.
    /// They contain local paths: never hash them.
    pub fn vars(&self) -> &BTreeMap<String, OsString> {
        &self.vars
    }

    /// Each export's file name in `bin`; on Windows with its PATHEXT type.
    pub fn targets(&self) -> &[String] {
        &self.targets
    }

    /// `bin` in front of the inherited PATH, preserving its suffix.
    pub fn path(&self, inherited: Option<&OsStr>) -> Result<OsString, std::env::JoinPathsError> {
        let mut paths = vec![self.bin.clone()];
        if let Some(inherited) = inherited {
            paths.extend(std::env::split_paths(inherited));
        }
        std::env::join_paths(paths)
    }
}

impl UserStore {
    pub(crate) fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn tree_dir(&self, key: &str) -> PathBuf {
        self.root.join("trees").join(key)
    }

    fn tree_root(&self, key: &str) -> PathBuf {
        self.tree_dir(key).join("root")
    }

    pub(crate) fn env_dir(&self, key: &EnvKey) -> PathBuf {
        self.root.join("envs").join(key.as_str())
    }

    /// Creates the store skeleton.
    pub fn begin_setup(&self, repo: &Path, reuse: Reuse) -> Result<SetupSession<'_>, Error> {
        let repo = fs::canonicalize(repo).map_err(|source| crate::Error::Io {
            operation: "begin_setup",
            source,
        })?;
        for dir in ["tmp", "trees", "envs", "repos"] {
            directory(&self.root.join(dir))?;
        }
        create_directory(&self.cargo_homes(), owner_only_directory)?;
        self.move_cargo_home(&repo)?;
        Ok(SetupSession {
            store: self,
            repo,
            reuse,
            verified: RefCell::default(),
        })
    }

    /// The Cargo home used to be `cargo-home` in the repository's directory.
    /// Moving it keeps its configuration, credentials and crates in use. A
    /// Cargo home already in place wins, and a link is never followed.
    fn move_cargo_home(&self, repo: &Path) -> Result<(), Error> {
        let (old, new) = (self.repo(repo).join("cargo-home"), self.cargo_home(repo));
        let movable =
            fs::symlink_metadata(&old).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if movable && fs::symlink_metadata(&new).is_err() {
            fs::rename(&old, &new).map_err(|source| crate::Error::Io {
                operation: "move_cargo_home",
                source,
            })?;
        }
        Ok(())
    }

    /// The recorded environment `env` for the canonical repository root
    /// `repo`. Reads only the environment's seal: never a tree, never a
    /// lock. The caller has already bound `repo` to `env` with its own
    /// evidence.
    pub fn activate(&self, repo: &Path, env: &EnvKey) -> Result<Activation, Error> {
        let dir = self.env_dir(env);
        let (selection, launcher) = self
            .env_seal(&dir, env)?
            .ok_or_else(|| Error::NotInstalled(format!("environment {env}")))?;
        if !self.env_bin_matches(&selection, &dir.join("bin"), launcher.as_deref())? {
            return Err(Error::Damaged(format!("environment {env}")));
        }
        for tool in selection.tools() {
            if tool.is_host() {
                for export in tool.executables.values() {
                    if let Some(host) = export.host_program() {
                        crate::check_host_executable(Path::new(host))?;
                    }
                }
                continue;
            }
            let label = || format!("{} {}", tool.id, tool.version);
            match self.tree_state(tool)?.1 {
                TreeState::Missing => return Err(Error::NotInstalled(label())),
                TreeState::Damaged => return Err(Error::Damaged(label())),
                TreeState::Usable(_) => {}
            }
        }
        let mut vars = BTreeMap::new();
        let mut targets = Vec::new();
        for tool in selection.tools() {
            targets.extend(tool.bin_entries()?);
            for (var, value) in &tool.vars {
                let value = match value {
                    VarValue::Tree(reference) => self.tree_path(&selection, &dir, reference),
                    VarValue::Word(word) => word.into(),
                    VarValue::HostPath(path) => OsString::from(path),
                    VarValue::RepoCargoHome => {
                        // Setup creates the homes' directory private. Cargo
                        // would create a missing one that others can read,
                        // and a later setup would reject it.
                        match owner_only_directory(&self.cargo_homes()) {
                            Err(Error::Io { source: e, .. })
                                if e.kind() == io::ErrorKind::NotFound =>
                            {
                                return Err(Error::NotInstalled("Cargo home".into()));
                            }
                            result => result?,
                        }
                        let home = self.cargo_home(repo);
                        // Cargo creates a missing home on first use; a link or
                        // a file there would redirect a private one.
                        match fs::symlink_metadata(&home) {
                            Ok(m) if !m.is_dir() || m.file_type().is_symlink() => {
                                return Err(Error::UnsafePath);
                            }
                            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                                return Err(crate::Error::Io {
                                    operation: "activate",
                                    source: e,
                                });
                            }
                            _ => {}
                        }
                        home.into_os_string()
                    }
                };
                if vars
                    .insert(var.name().to_owned(), value.clone())
                    .is_some_and(|old| old != value)
                {
                    return Err(Error::InvalidInventory);
                }
            }
        }
        Ok(Activation {
            env: env.clone(),
            bin: dir.join("bin"),
            stable_bin: self.repo(repo).join("bin"),
            vars,
            targets,
        })
    }

    /// The selection environment `env` was sealed with, for reports. `None`
    /// when the environment is gone. Reads only the seal.
    pub fn sealed_selection(&self, env: &EnvKey) -> Result<Option<Selection>, Error> {
        let sealed = self.env_seal(&self.env_dir(env), env)?;
        Ok(sealed.map(|(selection, _)| selection))
    }

    /// The root of the tree plain setup would reuse for `tool`, for reports
    /// that never install.
    pub fn sealed_tree(&self, tool: &Tool) -> Result<Option<PathBuf>, Error> {
        let (id, state) = self.tree_state(tool)?;
        Ok(matches!(state, TreeState::Usable(_)).then(|| self.tree_root(&id.key)))
    }

    /// The trees a sealed environment names. `None` when the environment is
    /// gone. An error when its seal exists but cannot be trusted: removal must
    /// never run on a partial view of what a live environment needs.
    pub(crate) fn sealed_trees(&self, env: &EnvKey) -> Result<Option<BTreeSet<String>>, Error> {
        let bytes = match read_bounded(&self.env_dir(env).join("seal.json")) {
            Ok(bytes) => bytes,
            Err(Error::Io { source: e, .. }) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let seal: EnvSeal = serde_json::from_slice(&bytes)?;
        let selection = Selection::new(seal.tools)?;
        if seal.schema != SEAL_SCHEMA || selection.key() != env {
            return Err(Error::UnsafePath);
        }
        Ok(Some(selection.tree_keys().map(str::to_owned).collect()))
    }

    /// What activation and plain setup can tell about `tool`'s tree without
    /// re-hashing it: its seal, and one lookup per file its exports run or
    /// pass from that tree.
    fn tree_state(&self, tool: &Tool) -> Result<(TreeId, TreeState), Error> {
        let id = TreeId::of(tool)?;
        let Some(seal) = self.tree_seal(&id)? else {
            return Ok((id, TreeState::Missing));
        };
        let root = self.tree_root(&id.key);
        let own_files_exist = tool.executables.values().all(|export| {
            export
                .tree_files(&tool.id)
                .into_iter()
                .filter(|(owner, ..)| *owner == tool.id)
                .all(|(_, path, _)| root.join(relative_path(path)).is_file())
        });
        let state = match own_files_exist {
            true => TreeState::Usable(seal.tree_sha256),
            false => TreeState::Damaged,
        };
        Ok((id, state))
    }

    /// `turbo setup --check`: re-hash every tree `selection` uses against
    /// its seal, and compare its environment's `bin` with what setup renders.
    /// Takes no lock and writes nothing.
    pub fn check(&self, selection: &Selection) -> Result<(), Error> {
        for tool in selection.tools() {
            if tool.is_host() {
                for export in tool.executables.values() {
                    if let Some(host) = export.host_program() {
                        crate::check_host_executable(Path::new(host))?;
                    }
                }
                continue;
            }
            let label = || format!("{} {}", tool.id, tool.version);
            let id = TreeId::of(tool)?;
            let seal = self
                .tree_seal(&id)?
                .ok_or_else(|| Error::NotInstalled(label()))?;
            if tree_hash(&self.tree_root(&id.key))? != seal.tree_sha256 {
                return Err(Error::Damaged(label()));
            }
        }
        let dir = self.env_dir(selection.key());
        let label = || format!("environment {}", selection.key());
        let sealed = self.env_seal(&dir, selection.key())?;
        let (_, launcher) = sealed.ok_or_else(|| Error::NotInstalled(label()))?;
        if !self.env_bin_matches(selection, &dir.join("bin"), launcher.as_deref())? {
            return Err(Error::Damaged(label()));
        }
        Ok(())
    }

    /// A tree path as activation sets it. A variable may name a tool the
    /// selection lacks (uv without a managed Python): it resolves to a path
    /// in the environment that never exists, never to anything the user owns.
    fn tree_path(&self, selection: &Selection, env: &Path, reference: &TreeRef) -> OsString {
        let root = match selection.tree_key(&reference.tool) {
            Some(key) => self.tree_root(key),
            None => env.join("unselected").join(&reference.tool),
        };
        match reference.path.as_str() {
            "" => root,
            path => root.join(relative_path(path)),
        }
        .into_os_string()
    }

    /// The tree's seal when `trees/<key>` is a complete installed tree whose
    /// sealed spec is exactly `id`'s. Reads no tree contents.
    fn tree_seal(&self, id: &TreeId) -> Result<Option<TreeSeal>, Error> {
        let dir = self.tree_dir(&id.key);
        let bytes = match read_bounded(&dir.join("seal.json")) {
            Ok(bytes) => bytes,
            Err(Error::Io { source: e, .. }) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(Error::UnsafePath) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Ok(seal) = serde_json::from_slice::<TreeSeal>(&bytes) else {
            return Ok(None);
        };
        if seal.schema != SEAL_SCHEMA || seal.spec != id.spec {
            return Ok(None);
        }
        match real_directory(&dir.join("root")) {
            Ok(()) => Ok(Some(seal)),
            Err(Error::UnsafePath) => Ok(None),
            Err(Error::Io { source: e, .. }) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The selection an environment directory seals and the launcher hash
    /// sealed with it, when its seal names exactly `key` and `bin` is a real
    /// directory.
    fn env_seal(
        &self,
        dir: &Path,
        key: &EnvKey,
    ) -> Result<Option<(Selection, Option<String>)>, Error> {
        let bytes = match read_bounded(&dir.join("seal.json")) {
            Ok(bytes) => bytes,
            Err(Error::Io { source: e, .. }) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(Error::UnsafePath) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Ok(seal) = serde_json::from_slice::<EnvSeal>(&bytes) else {
            return Ok(None);
        };
        let Ok(selection) = Selection::new(seal.tools) else {
            return Ok(None);
        };
        if seal.schema != SEAL_SCHEMA || selection.key() != key {
            return Ok(None);
        }
        match real_directory(&dir.join("bin")) {
            Ok(()) => Ok(Some((selection, seal.launcher_sha256))),
            Err(Error::UnsafePath) => Ok(None),
            Err(Error::Io { source: e, .. }) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether `dir` is a sealed environment for `selection` with its shims.
    fn env_usable(&self, selection: &Selection, dir: &Path) -> Result<bool, Error> {
        Ok(match self.env_seal(dir, selection.key())? {
            Some((_, launcher)) => {
                self.env_bin_matches(selection, &dir.join("bin"), launcher.as_deref())?
            }
            None => false,
        })
    }

    /// Exactly the rendered shims, and nothing else, in `bin`. `launcher` is
    /// the sealed hash of the launcher program.
    fn env_bin_matches(
        &self,
        selection: &Selection,
        bin: &Path,
        launcher: Option<&str>,
    ) -> Result<bool, Error> {
        let mut expected = BTreeSet::new();
        for tool in selection.tools() {
            for (name, export) in &tool.executables {
                let name = shim_name(name, export)?;
                let shim = self.shim(selection, tool, export)?;
                match check_shim(&bin.join(&name), shim, launcher) {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(Error::Io { source: e, .. }) if e.kind() == io::ErrorKind::NotFound => {
                        return Ok(false);
                    }
                    Err(e) => return Err(e),
                }
                expected.insert(name);
            }
        }
        let actual = fs::read_dir(bin)
            .map_err(|source| crate::Error::Io {
                operation: "env_bin_matches",
                source,
            })?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<BTreeSet<_>, io::Error>>()
            .map_err(|source| crate::Error::Io {
                operation: "env_bin_matches",
                source,
            })?;
        Ok(actual == expected)
    }

    /// Exactly what an environment's `bin` entry for `export` must be.
    fn shim(&self, selection: &Selection, tool: &Tool, export: &Export) -> Result<Shim, Error> {
        #[cfg(windows)]
        {
            let tree = |id: &str| {
                let root = self.tree_root(selection.tree_key(id)?);
                let root = root.to_str()?;
                // Forwarders interpolate the root into a batch line.
                (!root.contains(['%', '!', '"'])).then(|| root.to_owned())
            };
            let tree_file = |path: &str| {
                let key = selection.tree_key(&tool.id);
                let root = self.tree_root(key.ok_or(Error::InvalidInventory)?);
                Ok::<_, Error>(root.join(relative_path(path)))
            };
            Ok(match export {
                Export::File(path) if crate::windows_kind(path)? == "exe" => {
                    Shim::HardLink(tree_file(path)?)
                }
                Export::InPlace { in_place: path } if crate::windows_kind(path)? == "exe" => {
                    let target = tree_file(path)?;
                    let target = target.to_str().ok_or(Error::InvalidInventory)?;
                    Shim::Launcher(target.to_owned())
                }
                Export::File(path) | Export::InPlace { in_place: path } => {
                    Shim::Script(selection::windows_forwarder(
                        &crate::Launch {
                            program: crate::LaunchProgram::Tree(TreeRef::new(
                                tool.id.clone(),
                                path.clone(),
                            )),
                            args: Vec::new(),
                            dyld_fallback: None,
                        },
                        tree,
                    )?)
                }
                Export::Launch(launch) => Shim::Script(selection::windows_forwarder(launch, tree)?),
            })
        }
        #[cfg(not(windows))]
        {
            let tree = |id: &str| match selection.tree_key(id) {
                Some(key) => format!("trees/{key}/root"),
                None => format!("envs/{}/unselected/{id}", selection.key()),
            };
            Ok(match export {
                Export::File(path) | Export::InPlace { in_place: path } => Shim::Link(
                    Path::new("../../..")
                        .join(tree(&tool.id))
                        .join(relative_path(path)),
                ),
                Export::Launch(launch) => {
                    Shim::Script(selection::unix_launcher(tool, launch, tree)?)
                }
            })
        }
    }
}

impl SetupSession<'_> {
    pub fn store(&self) -> &UserStore {
        self.store
    }

    /// The installed tree setup reuses for `tool`, for adapters that read
    /// installed resources. `None` means setup must stage it.
    pub fn tree(&self, tool: &Tool) -> Result<Option<PathBuf>, Error> {
        let (id, state) = self.store.tree_state(tool)?;
        let cached = self.verified.borrow().get(&id.key).copied();
        let (sealed_hash, decision) = match state {
            TreeState::Usable(hash) => (
                Some(hash),
                ReuseDecision::for_tree(self.reuse, true, cached),
            ),
            TreeState::Missing | TreeState::Damaged => {
                (None, ReuseDecision::for_tree(self.reuse, false, cached))
            }
        };
        let root = self.store.tree_root(&id.key);
        match decision {
            ReuseDecision::Reuse => Ok(Some(root)),
            ReuseDecision::Stage => Ok(None),
            ReuseDecision::VerifyTreeHash => {
                let sealed_hash = sealed_hash.ok_or(Error::InvalidInventory)?;
                let healthy = match tree_hash(&root) {
                    Ok(hash) => hash == sealed_hash,
                    Err(Error::UnsafePath) => false,
                    Err(e) => return Err(e),
                };
                self.verified.borrow_mut().insert(id.key, healthy);
                Ok(healthy.then_some(root))
            }
        }
    }

    /// [`SetupSession::tree`] for one member of the complete selection
    /// `desired`, which is validated first, so a cohort setup would refuse
    /// never downloads anything.
    pub fn reusable_tree(&self, tool: &Tool, desired: &[Tool]) -> Result<Option<PathBuf>, Error> {
        validate_tools(desired)?;
        if !desired.contains(tool) {
            return Err(Error::InvalidInventory);
        }
        self.tree(tool)
    }

    /// A private directory on the store's filesystem, for adapters that stage
    /// by renaming.
    pub fn scratch(&self, prefix: &str) -> Result<tempfile::TempDir, Error> {
        staging(&self.store.tmp(), prefix)
    }

    /// Install a tool for internal use without activating an environment or
    /// changing the repository's shims. Reuse the same sealed tree as setup.
    pub fn ensure_tree(
        &self,
        tool: &Tool,
        mut stage: impl FnMut(&Tool, &Path) -> Result<(), Error>,
    ) -> Result<PathBuf, Error> {
        let (id, outcome) = self.ensure_installed_tree(tool, &mut stage)?;
        match outcome {
            EnsureOutcome::Reused => Ok(self.store.tree_root(&id.key)),
            EnsureOutcome::Published(_) => self.tree(tool)?.ok_or(Error::InvalidInventory),
        }
    }

    /// Converges this repository onto `selection`: stages each tree the store
    /// lacks through `stage`, which writes one tool's verified bytes into an
    /// empty private directory, builds the environment if it is missing, calls
    /// `record` with the environment's key so the caller can bind the
    /// repository to it, then points the repository's stable links at it and
    /// removes the repository's pre-store `.turbo/tools`. Running it again
    /// stages and builds nothing. A crash at any point leaves only complete
    /// entries and private staging in `tmp`.
    pub fn ensure(
        &self,
        selection: &Selection,
        mut stage: impl FnMut(&Tool, &Path) -> Result<(), Error>,
        record: impl FnOnce(&EnvKey) -> Result<(), Error>,
    ) -> Result<Ensured, Error> {
        let mut installed = BTreeSet::new();
        for tool in selection.tools() {
            if tool.is_host() {
                continue;
            }
            if matches!(
                self.ensure_installed_tree(tool, &mut stage)?.1,
                EnsureOutcome::Published(_)
            ) {
                installed.insert(tool.id.clone());
            }
        }
        let dir = self.store.env_dir(selection.key());
        if !self.store.env_usable(selection, &dir)? {
            self.install_env(selection, &dir)?;
        }
        record(selection.key())?;
        self.link(selection.key())?;
        Ok(Ensured {
            env: selection.key().clone(),
            installed,
        })
    }

    fn ensure_installed_tree(
        &self,
        tool: &Tool,
        stage: &mut impl FnMut(&Tool, &Path) -> Result<(), Error>,
    ) -> Result<(TreeId, EnsureOutcome), Error> {
        let id = TreeId::of(tool)?;
        let cached = self.verified.borrow().get(&id.key).copied();
        let target = self.store.tree_dir(&id.key);
        let tmp = self.store.tmp();
        let mut ops = FsTreeInstallOps {
            session: self,
            tool,
            id: &id,
            target: &target,
            tmp: &tmp,
            sealed_hash: None,
            stage,
        };
        let outcome = ensure_tree_with(self.reuse, cached, &mut ops)?;
        if matches!(outcome, EnsureOutcome::Published(_)) {
            self.verified.borrow_mut().insert(id.key.clone(), true);
        }
        Ok((id, outcome))
    }

    fn install_env(&self, selection: &Selection, target: &Path) -> Result<(), Error> {
        let mode = PublishMode::at_start(target);
        let staged = staging(&self.store.tmp(), "env-")?;
        let bin = staged.path().join("bin");
        directory(&bin)?;
        let mut launcher_sha256 = None;
        for tool in selection.tools() {
            crate::check_executables(tool, |id| {
                selection.tree_key(id).map(|key| self.store.tree_root(key))
            })?;
            for (name, export) in &tool.executables {
                let shim = self.store.shim(selection, tool, export)?;
                if matches!(shim, Shim::Launcher(_)) {
                    launcher_sha256 = Some(sha256_hex(launcher::PROGRAM));
                }
                make_shim(&bin.join(shim_name(name, export)?), shim)?;
            }
        }
        let seal = EnvSeal {
            schema: SEAL_SCHEMA,
            tools: selection.tools().to_vec(),
            launcher_sha256,
        };
        let sealed = SealedEntry::prepare(staged, &seal)?;
        publish(sealed, target, &self.store.tmp(), mode, || {
            self.store.env_usable(selection, target)
        })
    }

    /// `<store>/repos/<repo>/bin` names the environment, and `.turbo/bin` in
    /// the repository names that link, for editors. Turbo never reads either.
    /// Then removes the repository's pre-store generations, which nothing
    /// reads. Both go through one checked `.turbo` handle.
    fn link(&self, env: &EnvKey) -> Result<(), Error> {
        let state = self.store.repo(&self.repo);
        directory(&state)?;
        let stable = state.join("bin");
        let stable_linked = replace_link(
            &stable,
            &Path::new("..")
                .join("..")
                .join("envs")
                .join(env.as_str())
                .join("bin"),
            &self.store.env_dir(env).join("bin"),
        );
        let turbo = RepoTurbo::open(&self.repo)?;
        let linked = stable_linked.and_then(|()| turbo.link_editor(&stable));
        turbo.remove_legacy_tools();
        // Windows links need a privilege many users lack; activation and
        // `turbo exec --print-env` work without them.
        #[cfg(windows)]
        let linked = linked.or(Ok(()));
        linked
    }
}

/// Atomically points `link` at `target` (a relative Unix target, or the
/// absolute `directory` on Windows).
pub(crate) fn replace_link(link: &Path, target: &Path, directory: &Path) -> Result<(), Error> {
    #[cfg(not(windows))]
    let (target, _) = (target, directory);
    #[cfg(windows)]
    let (target, _) = (directory, target);
    if fs::read_link(link).is_ok_and(|current| current == target) {
        return Ok(());
    }
    let parent = link.parent().ok_or(Error::UnsafePath)?;
    let staged = tempfile::Builder::new()
        .prefix(".link-")
        .make_in(parent, |path| {
            #[cfg(unix)]
            return std::os::unix::fs::symlink(target, path);
            #[cfg(windows)]
            return std::os::windows::fs::symlink_dir(target, path);
            #[cfg(not(any(unix, windows)))]
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        })
        .map_err(|source| crate::Error::Io {
            operation: "replace_link",
            source,
        })?;
    // A Windows directory link cannot be renamed over; remove it first.
    #[cfg(windows)]
    if fs::symlink_metadata(link).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::remove_dir(link).map_err(|source| crate::Error::Io {
            operation: "replace_link",
            source,
        })?;
    }
    staged.persist(link).map_err(|e| Error::Io {
        operation: "persist_link",
        source: e.error,
    })?;
    sync_directory(parent)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReuseDecision {
    Reuse,
    VerifyTreeHash,
    Stage,
}

impl ReuseDecision {
    pub(crate) fn for_tree(reuse: Reuse, usable: bool, cached_verified: Option<bool>) -> Self {
        if !usable {
            return Self::Stage;
        }
        match reuse {
            Reuse::Sealed => Self::Reuse,
            Reuse::Verified => match cached_verified {
                Some(true) => Self::Reuse,
                Some(false) => Self::Stage,
                None => Self::VerifyTreeHash,
            },
        }
    }
}

/// Stable identity of an existing store target entry on disk, used so a
/// replacement owner retires only the entry it observed at start and never a
/// newer tree published concurrently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct EntryId {
    volume_or_dev: u64,
    index_or_ino: u64,
}

impl EntryId {
    #[cfg(test)]
    pub(crate) const fn new(volume_or_dev: u64, index_or_ino: u64) -> Self {
        Self {
            volume_or_dev,
            index_or_ino,
        }
    }
}

#[cfg(unix)]
pub(crate) fn entry_identity(path: &Path) -> Option<EntryId> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    Some(EntryId {
        volume_or_dev: metadata.dev(),
        index_or_ino: metadata.ino(),
    })
}

#[cfg(windows)]
pub(crate) fn entry_identity(path: &Path) -> Option<EntryId> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS with zero
    // access reads identity without following links or blocking renames.
    let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(0x0020_0000 | 0x0200_0000)
        .open(path)
        .ok()?;
    let info = crate::dacl::information(&file).ok()?;
    Some(EntryId {
        volume_or_dev: u64::from(info.dwVolumeSerialNumber),
        index_or_ino: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn entry_identity(path: &Path) -> Option<EntryId> {
    let _ = fs::symlink_metadata(path).ok()?;
    Some(EntryId {
        volume_or_dev: 0,
        index_or_ino: 0,
    })
}

/// Still private and owned by setup until the rename into the store succeeds.
pub(crate) struct SealedEntry(tempfile::TempDir);

impl SealedEntry {
    pub(crate) fn prepare(staged: tempfile::TempDir, seal: &impl Serialize) -> Result<Self, Error> {
        write_private(&staged.path().join("seal.json"), &serde_json::to_vec(seal)?)?;
        sync_tree(staged.path())?;
        Ok(Self(staged))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishMode {
    PreserveExisting,
    ReplaceExisting(EntryId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetireDecision {
    KeepTarget,
    RetireObserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenameOutcome {
    Renamed,
    TargetExists,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishDecision {
    Published,
    AcceptedConcurrent,
    RetryRequired,
}

impl PublishMode {
    /// Setup already ruled out reuse. Record the unusable target's identity at
    /// start so a concurrent first install or newer repair can win.
    pub(crate) fn at_start(target: &Path) -> Self {
        Self::from_observed(entry_identity(target))
    }

    pub(crate) fn from_observed(observed: Option<EntryId>) -> Self {
        match observed {
            Some(id) => Self::ReplaceExisting(id),
            None => Self::PreserveExisting,
        }
    }

    pub(crate) fn retire_decision(self, current: Option<EntryId>) -> RetireDecision {
        match (self, current) {
            (Self::ReplaceExisting(observed), Some(now)) if observed == now => {
                RetireDecision::RetireObserved
            }
            _ => RetireDecision::KeepTarget,
        }
    }
}

pub(crate) fn decide_publish_outcome(rename: RenameOutcome, target_valid: bool) -> PublishDecision {
    match rename {
        RenameOutcome::Renamed => PublishDecision::Published,
        RenameOutcome::TargetExists if target_valid => PublishDecision::AcceptedConcurrent,
        RenameOutcome::TargetExists => PublishDecision::RetryRequired,
    }
}

/// Exclusive store publish lock serializing target identity verification,
/// optional retirement of an observed entry, and atomic rename across
/// concurrent publishers in the same process or separate processes.
///
/// Locks the existing `tmp` directory rather than creating a sidecar file so
/// store directory listings and `tmp/` emptiness invariants stay clean.
pub(crate) use publish_lock::PublishLock;

#[cfg(not(windows))]
mod publish_lock {
    use std::{fs, io, path::Path};

    use crate::Error;

    pub(crate) struct PublishLock(fs::File);

    #[cfg(unix)]
    fn open_publish_lock(tmp: &Path) -> Result<fs::File, Error> {
        use std::os::unix::fs::MetadataExt;

        use rustix::fs::{CWD, Mode, OFlags, openat};
        let fd = openat(
            CWD,
            tmp,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|source| {
            if matches!(source, rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) {
                Error::UnsafePath
            } else {
                Error::Io {
                    operation: "publish_lock",
                    source: io::Error::from(source),
                }
            }
        })?;
        let file = fs::File::from(fd);
        let metadata = file.metadata().map_err(|source| Error::Io {
            operation: "publish_lock",
            source,
        })?;
        if !metadata.is_dir() || !crate::private_to_user(metadata.mode(), metadata.uid()) {
            return Err(Error::UnsafePath);
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    fn open_publish_lock(tmp: &Path) -> Result<fs::File, Error> {
        fs::File::open(tmp).map_err(|source| Error::Io {
            operation: "publish_lock",
            source,
        })
    }

    impl PublishLock {
        pub(crate) fn acquire(tmp: &Path) -> Result<Self, Error> {
            let file = open_publish_lock(tmp)?;
            file.lock().map_err(|source| Error::Io {
                operation: "publish_lock",
                source,
            })?;
            Ok(Self(file))
        }

        #[cfg(test)]
        pub(crate) fn try_acquire(tmp: &Path) -> Result<Option<Self>, Error> {
            let file = open_publish_lock(tmp)?;
            match file.try_lock() {
                Ok(()) => Ok(Some(Self(file))),
                Err(fs::TryLockError::WouldBlock) => Ok(None),
                Err(fs::TryLockError::Error(source)) => Err(Error::Io {
                    operation: "publish_lock",
                    source,
                }),
            }
        }
    }

    impl Drop for PublishLock {
        fn drop(&mut self) {
            let _ = self.0.unlock();
        }
    }
}

#[cfg(windows)]
mod publish_lock {
    use std::{
        fs, io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        path::Path,
        ptr::null,
    };

    use windows_sys::Win32::{
        Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::{CreateMutexW, INFINITE, ReleaseMutex, WaitForSingleObject},
    };

    use crate::Error;

    pub(crate) struct PublishLock {
        handle: OwnedHandle,
        _dir: fs::File,
    }

    fn open_mutex(tmp: &Path) -> Result<(OwnedHandle, fs::File), Error> {
        let dir = match crate::dacl::open(tmp, true) {
            Ok(file) => {
                crate::store_object(&file)?;
                file
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(Error::Io {
                    operation: "publish_lock",
                    source,
                });
            }
            Err(_) => return Err(Error::UnsafePath),
        };
        let info = crate::dacl::information(&dir).map_err(|source| Error::Io {
            operation: "publish_lock",
            source,
        })?;
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        let name: Vec<u16> = format!(
            "Local\\turborepo-tool-install-publish-{:08x}-{:016x}\0",
            info.dwVolumeSerialNumber, index
        )
        .encode_utf16()
        .collect();
        // SAFETY: `name` is NUL-terminated UTF-16 and lives across the call.
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(Error::Io {
                operation: "publish_lock",
                source: io::Error::last_os_error(),
            });
        }
        // SAFETY: `handle` is a non-null mutex handle owned by this function.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok((handle, dir))
    }

    impl PublishLock {
        pub(crate) fn acquire(tmp: &Path) -> Result<Self, Error> {
            let (handle, dir) = open_mutex(tmp)?;
            // SAFETY: `handle` is a valid mutex handle.
            let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), INFINITE) };
            match status {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self { handle, _dir: dir }),
                _ => Err(Error::Io {
                    operation: "publish_lock",
                    source: io::Error::last_os_error(),
                }),
            }
        }

        #[cfg(test)]
        pub(crate) fn try_acquire(tmp: &Path) -> Result<Option<Self>, Error> {
            use windows_sys::Win32::Foundation::WAIT_TIMEOUT;

            let (handle, dir) = open_mutex(tmp)?;
            // SAFETY: `handle` is a valid mutex handle.
            let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) };
            match status {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self { handle, _dir: dir })),
                WAIT_TIMEOUT => Ok(None),
                _ => Err(Error::Io {
                    operation: "publish_lock",
                    source: io::Error::last_os_error(),
                }),
            }
        }
    }

    impl Drop for PublishLock {
        fn drop(&mut self) {
            // SAFETY: `handle` is a valid mutex handle acquired by this guard.
            unsafe {
                ReleaseMutex(self.handle.as_raw_handle());
            }
        }
    }
}

#[cfg(test)]
mod publish_lock_tests {
    use super::*;

    #[test]
    fn publish_lock_leaves_no_files_and_excludes_concurrent_threads() {
        let store_dir = tempfile::tempdir().unwrap();
        let root = store_dir.path().join("store");
        let outside = tempfile::tempdir().unwrap();
        let store = crate::UserStore::at(&root, outside.path()).unwrap();
        let _setup = store
            .begin_setup(outside.path(), crate::Reuse::Sealed)
            .unwrap();
        let tmp = store.tmp();

        let held = PublishLock::acquire(&tmp).unwrap();
        let blocked = std::thread::scope(|scope| {
            scope
                .spawn(|| PublishLock::try_acquire(&tmp).unwrap().is_none())
                .join()
                .unwrap()
        });
        assert!(blocked);
        drop(held);
        assert!(PublishLock::try_acquire(&tmp).unwrap().is_some());

        let mut entries: Vec<_> = fs::read_dir(store.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        entries.sort();
        assert_eq!(entries, ["cargo", "envs", "repos", "tmp", "trees"]);
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
    }
}

pub(crate) struct PendingAttempt<S> {
    pub(crate) mode: PublishMode,
    pub(crate) staged: S,
}

pub(crate) struct SealedAttempt<E> {
    pub(crate) mode: PublishMode,
    pub(crate) sealed: E,
}

pub(crate) enum AcquireOutcome<S> {
    Reused,
    Staged(PendingAttempt<S>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnsureOutcome {
    Reused,
    Published(PublishDecision),
}

pub(crate) trait AcquireOps {
    type Staged;

    fn tree_usable(&mut self) -> Result<bool, Error>;
    fn verify_tree_hash(&mut self) -> Result<bool, Error>;
    fn observed_target_id(&self) -> Option<EntryId>;
    fn create_staging(&mut self) -> Result<Self::Staged, Error>;
}

pub(crate) trait StageOps {
    type Staged;
    type Sealed;

    fn populate(&mut self, staged: &mut Self::Staged) -> Result<(), Error>;
    fn seal(&mut self, staged: Self::Staged) -> Result<Self::Sealed, (Self::Staged, Error)>;
    fn discard_staged(&mut self, staged: Self::Staged);
}

pub(crate) trait PublishOps {
    type Sealed;
    type LockGuard;

    fn lock_publish(&mut self) -> Result<Self::LockGuard, Error>;
    fn target_id(&mut self) -> Option<EntryId>;
    fn retire_target(&mut self) -> Result<(), Error>;
    fn rename_staged(&mut self, sealed: Self::Sealed) -> Result<(), (Self::Sealed, io::Error)>;
    fn discard_sealed(&mut self, sealed: Self::Sealed);
    fn target_valid(&mut self) -> Result<bool, Error>;
    fn sync_parent(&mut self) -> Result<(), Error>;
}

pub(crate) fn acquire_tree_with<O: AcquireOps>(
    reuse: Reuse,
    cached_verified: Option<bool>,
    ops: &mut O,
) -> Result<AcquireOutcome<O::Staged>, Error> {
    let usable = ops.tree_usable()?;
    let reused = match ReuseDecision::for_tree(reuse, usable, cached_verified) {
        ReuseDecision::Reuse => true,
        ReuseDecision::Stage => false,
        ReuseDecision::VerifyTreeHash => ops.verify_tree_hash()?,
    };
    if reused {
        return Ok(AcquireOutcome::Reused);
    }
    let mode = PublishMode::from_observed(ops.observed_target_id());
    let staged = ops.create_staging()?;
    Ok(AcquireOutcome::Staged(PendingAttempt { mode, staged }))
}

impl<S> PendingAttempt<S> {
    pub(crate) fn stage_and_seal_with<O: StageOps<Staged = S>>(
        self,
        ops: &mut O,
    ) -> Result<SealedAttempt<O::Sealed>, Error> {
        let Self { mode, mut staged } = self;
        if let Err(err) = ops.populate(&mut staged) {
            ops.discard_staged(staged);
            return Err(err);
        }
        match ops.seal(staged) {
            Ok(sealed) => Ok(SealedAttempt { mode, sealed }),
            Err((staged, err)) => {
                ops.discard_staged(staged);
                Err(err)
            }
        }
    }
}

impl<E> SealedAttempt<E> {
    pub(crate) fn publish_with<O: PublishOps<Sealed = E>>(
        self,
        ops: &mut O,
    ) -> Result<PublishDecision, Error> {
        publish_with(self.sealed, self.mode, ops)
    }
}

pub(crate) fn ensure_tree_with<O>(
    reuse: Reuse,
    cached_verified: Option<bool>,
    ops: &mut O,
) -> Result<EnsureOutcome, Error>
where
    O: AcquireOps
        + StageOps<Staged = <O as AcquireOps>::Staged>
        + PublishOps<Sealed = <O as StageOps>::Sealed>,
{
    match acquire_tree_with(reuse, cached_verified, ops)? {
        AcquireOutcome::Reused => Ok(EnsureOutcome::Reused),
        AcquireOutcome::Staged(attempt) => {
            let sealed = attempt.stage_and_seal_with(ops)?;
            let decision = sealed.publish_with(ops)?;
            Ok(EnsureOutcome::Published(decision))
        }
    }
}

pub(crate) fn publish_with<O: PublishOps>(
    sealed: O::Sealed,
    mode: PublishMode,
    ops: &mut O,
) -> Result<PublishDecision, Error> {
    let _lock = match ops.lock_publish() {
        Ok(lock) => lock,
        Err(err) => {
            ops.discard_sealed(sealed);
            return Err(err);
        }
    };
    if mode.retire_decision(ops.target_id()) == RetireDecision::RetireObserved
        && let Err(err) = ops.retire_target()
    {
        ops.discard_sealed(sealed);
        return Err(err);
    }
    match ops.rename_staged(sealed) {
        Ok(()) => {
            let decision = decide_publish_outcome(RenameOutcome::Renamed, true);
            ops.sync_parent()?;
            Ok(decision)
        }
        Err((sealed, err)) => {
            ops.discard_sealed(sealed);
            let valid = ops.target_valid()?;
            match decide_publish_outcome(RenameOutcome::TargetExists, valid) {
                PublishDecision::AcceptedConcurrent => Ok(PublishDecision::AcceptedConcurrent),
                PublishDecision::RetryRequired => Err(Error::Io {
                    operation: "publish",
                    source: err,
                }),
                PublishDecision::Published => unreachable!(),
            }
        }
    }
}

struct FsTreeInstallOps<'a, 's, F> {
    session: &'a SetupSession<'s>,
    tool: &'a Tool,
    id: &'a TreeId,
    target: &'a Path,
    tmp: &'a Path,
    sealed_hash: Option<String>,
    stage: &'a mut F,
}

impl<F> AcquireOps for FsTreeInstallOps<'_, '_, F> {
    type Staged = tempfile::TempDir;

    fn tree_usable(&mut self) -> Result<bool, Error> {
        match self.session.store.tree_state(self.tool)?.1 {
            TreeState::Usable(hash) => {
                self.sealed_hash = Some(hash);
                Ok(true)
            }
            TreeState::Missing | TreeState::Damaged => {
                self.sealed_hash = None;
                Ok(false)
            }
        }
    }

    fn verify_tree_hash(&mut self) -> Result<bool, Error> {
        let sealed_hash = self.sealed_hash.as_deref().ok_or(Error::InvalidInventory)?;
        let root = self.session.store.tree_root(&self.id.key);
        let healthy = match tree_hash(&root) {
            Ok(hash) => hash == sealed_hash,
            Err(Error::UnsafePath) => false,
            Err(e) => return Err(e),
        };
        self.session
            .verified
            .borrow_mut()
            .insert(self.id.key.clone(), healthy);
        Ok(healthy)
    }

    fn observed_target_id(&self) -> Option<EntryId> {
        entry_identity(self.target)
    }

    fn create_staging(&mut self) -> Result<tempfile::TempDir, Error> {
        staging(self.tmp, "tree-")
    }
}

impl<F: FnMut(&Tool, &Path) -> Result<(), Error>> StageOps for FsTreeInstallOps<'_, '_, F> {
    type Staged = tempfile::TempDir;
    type Sealed = SealedEntry;

    fn populate(&mut self, staged: &mut tempfile::TempDir) -> Result<(), Error> {
        let root = staged.path().join("root");
        directory(&root)?;
        (self.stage)(self.tool, &root)?;
        make_read_only(&root)
    }

    fn seal(
        &mut self,
        staged: tempfile::TempDir,
    ) -> Result<SealedEntry, (tempfile::TempDir, Error)> {
        let root = staged.path().join("root");
        let tree_sha256 = match tree_hash(&root) {
            Ok(hash) => hash,
            Err(err) => return Err((staged, err)),
        };
        let seal = TreeSeal {
            schema: SEAL_SCHEMA,
            spec: self.id.spec.clone(),
            tree_sha256,
        };
        let seal_bytes = match serde_json::to_vec(&seal) {
            Ok(bytes) => bytes,
            Err(err) => return Err((staged, err.into())),
        };
        if let Err(err) = write_private(&staged.path().join("seal.json"), &seal_bytes)
            .and_then(|()| sync_tree(staged.path()))
        {
            return Err((staged, err));
        }
        Ok(SealedEntry(staged))
    }

    fn discard_staged(&mut self, staged: tempfile::TempDir) {
        drop(staged);
    }
}

impl<F> PublishOps for FsTreeInstallOps<'_, '_, F> {
    type Sealed = SealedEntry;
    type LockGuard = PublishLock;

    fn lock_publish(&mut self) -> Result<PublishLock, Error> {
        PublishLock::acquire(self.tmp)
    }

    fn target_id(&mut self) -> Option<EntryId> {
        entry_identity(self.target)
    }

    fn retire_target(&mut self) -> Result<(), Error> {
        FsPublishOps::new(self.target, self.tmp, || Ok(false)).retire_target()
    }

    fn rename_staged(&mut self, sealed: SealedEntry) -> Result<(), (SealedEntry, io::Error)> {
        FsPublishOps::new(self.target, self.tmp, || Ok(false)).rename_staged(sealed)
    }

    fn discard_sealed(&mut self, sealed: SealedEntry) {
        drop(sealed);
    }

    fn target_valid(&mut self) -> Result<bool, Error> {
        Ok(self.session.store.tree_seal(self.id)?.is_some())
    }

    fn sync_parent(&mut self) -> Result<(), Error> {
        FsPublishOps::new(self.target, self.tmp, || Ok(false)).sync_parent()
    }
}

pub(crate) struct FsPublishOps<'a, F> {
    target: &'a Path,
    tmp: &'a Path,
    published: F,
}

impl<'a, F> FsPublishOps<'a, F> {
    pub(crate) fn new(target: &'a Path, tmp: &'a Path, published: F) -> Self {
        Self {
            target,
            tmp,
            published,
        }
    }
}

impl<F: Fn() -> Result<bool, Error>> PublishOps for FsPublishOps<'_, F> {
    type Sealed = SealedEntry;
    type LockGuard = PublishLock;

    fn lock_publish(&mut self) -> Result<PublishLock, Error> {
        PublishLock::acquire(self.tmp)
    }

    fn target_id(&mut self) -> Option<EntryId> {
        entry_identity(self.target)
    }

    fn retire_target(&mut self) -> Result<(), Error> {
        let trash = staging(self.tmp, "trash-")?;
        match fs::rename(self.target, trash.path().join("entry")) {
            Ok(()) => {
                let trash = trash.keep();
                let _ = fs::remove_dir_all(&trash);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(crate::Error::Io {
                operation: "publish",
                source,
            }),
        }
    }

    fn rename_staged(
        &mut self,
        SealedEntry(staged): SealedEntry,
    ) -> Result<(), (SealedEntry, io::Error)> {
        match fs::rename(staged.path(), self.target) {
            Ok(()) => {
                let _ = staged.keep();
                Ok(())
            }
            Err(err) => Err((SealedEntry(staged), err)),
        }
    }

    fn discard_sealed(&mut self, sealed: SealedEntry) {
        drop(sealed);
    }

    fn target_valid(&mut self) -> Result<bool, Error> {
        (self.published)()
    }

    fn sync_parent(&mut self) -> Result<(), Error> {
        sync_directory(self.target.parent().ok_or(Error::UnsafePath)?)
    }
}

/// Publishes a sealed entry. If another setup wins the rename, accept its
/// entry only if `published` verifies it.
pub(crate) fn publish(
    sealed: SealedEntry,
    target: &Path,
    tmp: &Path,
    mode: PublishMode,
    published: impl Fn() -> Result<bool, Error>,
) -> Result<(), Error> {
    let mut ops = FsPublishOps::new(target, tmp, published);
    publish_with(sealed, mode, &mut ops).map(|_| ())
}

pub(crate) fn staging(tmp: &Path, prefix: &str) -> Result<tempfile::TempDir, Error> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(tmp).map_err(|source| crate::Error::Io {
        operation: "staging",
        source,
    })
}

/// Exactly what an environment's `bin` entry must be.
enum Shim {
    /// A relative symlink with this target.
    #[cfg(not(windows))]
    Link(PathBuf),
    /// A hard link to this tree file, on the store's volume. The image path
    /// becomes `bin\name.exe`, so an `.exe` that loads adjacent resources
    /// must be an [`Export::InPlace`].
    #[cfg(windows)]
    HardLink(PathBuf),
    /// A launcher: a launcher program, then the trailer that names this
    /// absolute path of the tree file it starts. Only Windows renders one.
    #[cfg_attr(not(windows), allow(dead_code))]
    Launcher(String),
    /// A generated script with these bytes.
    Script(Vec<u8>),
}

fn make_shim(path: &Path, shim: Shim) -> Result<(), Error> {
    match shim {
        #[cfg(not(windows))]
        Shim::Link(target) => {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, path).map_err(|source| crate::Error::Io {
                operation: "make_shim",
                source,
            })?;
            #[cfg(not(unix))]
            let _ = (target, path);
            Ok(())
        }
        #[cfg(windows)]
        Shim::HardLink(target) => fs::hard_link(target, path)
            .map_err(|source| crate::Error::Io {
                operation: "make_shim",
                source,
            })
            .map(|_| ()),
        Shim::Launcher(target) => {
            let launcher = [launcher::PROGRAM, &launcher::trailer::encode(&target)].concat();
            make_shim(path, Shim::Script(launcher))
        }
        Shim::Script(bytes) => {
            use std::io::Write;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|source| crate::Error::Io {
                    operation: "make_shim",
                    source,
                })?
                .write_all(&bytes)
                .map_err(|source| crate::Error::Io {
                    operation: "make_shim",
                    source,
                })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o555)).map_err(|source| {
                    crate::Error::Io {
                        operation: "make_shim",
                        source,
                    }
                })?;
            }
            Ok(())
        }
    }
}

fn check_shim(path: &Path, shim: Shim, launcher: Option<&str>) -> Result<bool, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| crate::Error::Io {
        operation: "check_shim",
        source,
    })?;
    // A hard link shares its tree file's descriptor, so this also covers
    // the bytes it runs. A launcher's target is checked the same way below.
    #[cfg(windows)]
    let store_file = |path: &Path, metadata: &fs::Metadata| {
        metadata.is_file()
            && std::os::windows::fs::MetadataExt::file_attributes(metadata) & 0x400 == 0
            && crate::dacl::open(path, false)
                .ok()
                .is_some_and(|file| crate::store_object(&file).is_ok())
    };
    #[cfg(not(windows))]
    let store_file = |_: &Path, metadata: &fs::Metadata| metadata.is_file();
    let regular = store_file(path, &metadata);
    Ok(match shim {
        #[cfg(not(windows))]
        Shim::Link(target) => {
            metadata.file_type().is_symlink()
                && fs::read_link(path).map_err(|source| crate::Error::Io {
                    operation: "check_shim",
                    source,
                })? == target
        }
        #[cfg(windows)]
        Shim::HardLink(target) => {
            regular
                && same_file::is_same_file(path, target).map_err(|source| crate::Error::Io {
                    operation: "check_shim",
                    source,
                })?
        }
        Shim::Launcher(target) => {
            let file = fs::read(path).map_err(|source| crate::Error::Io {
                operation: "check_shim",
                source,
            })?;
            let program = file.strip_suffix(&launcher::trailer::encode(&target)[..]);
            regular
                && store_file(
                    Path::new(&target),
                    &fs::symlink_metadata(&target).map_err(|source| crate::Error::Io {
                        operation: "check_shim",
                        source,
                    })?,
                )
                && program.is_some_and(|program| Some(&*sha256_hex(program)) == launcher)
        }
        Shim::Script(bytes) => {
            regular
                && fs::read(path).map_err(|source| crate::Error::Io {
                    operation: "check_shim",
                    source,
                })? == bytes
                && {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o100 != 0
                    }
                    #[cfg(not(unix))]
                    true
                }
        }
    })
}
