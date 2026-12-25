//! The repository's record in the user's tool store: the user-owned evidence
//! that binds one repository, by canonical path, inode and turbo.lock digest,
//! to the environment setup installed for it. Run consumers must additionally
//! gate managed mode, validate declarations/lock and revalidate immediately
//! before use. Unix privacy uses owner, mode and macOS ACL checks; Windows
//! uses owner-only DACLs read from each opened handle (see `dacl`).

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use turborepo_setup::host_tools::{HostToolRecord, HostTools};
use turborepo_tool_install::{Activation, EnvKey, Live, UserStore};

const LIMIT: u64 = 1024 * 1024;

const SCHEMA: u32 = 2;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u32,
    root: PathBuf,
    /// Unix device, or Windows volume serial number, as setup saw it. Recorded
    /// for diagnostics only, never compared: a repository restored, copied or
    /// remounted on another device at the same path keeps the path and inode
    /// but gets a new device.
    device: u64,
    /// Unix inode, or the Windows file index: the directory's identity here.
    inode: u64,
    /// The turbo.lock digest. Absent only for a `--no-lock` clone, which its
    /// clone-local selection identifies instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock_sha256: Option<String>,
    /// `turbo setup --no-lock`'s canonical selection, in place of turbo.lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selection: Option<String>,
    env: EnvKey,
    /// Validated host-provided tools (`TURBO_SETUP_HOST_TOOLS`) bound to this
    /// clone's environment, keyed by canonical tool ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    host_tools: BTreeMap<String, HostToolRecord>,
}

impl Record {
    /// The resolution this record was published for: the current turbo.lock
    /// digest, or no lock at all for a clone-local selection.
    fn resolves(&self, lock: Option<&[u8]>) -> bool {
        lock.map(hash) == self.lock_sha256
    }
}

pub(crate) struct TrustStore {
    store: UserStore,
    /// This repository's directory in the user store.
    directory: PathBuf,
    root: PathBuf,
}

/// Setup-recorded tools for the interactive shell hook only.
pub(crate) struct Recorded {
    pub(crate) activation: Activation,
    /// turbo.lock changed since setup recorded this environment, including a
    /// lock added after `turbo setup --no-lock`.
    pub(crate) stale: bool,
}

/// The fixture's tool store, else the user's. Unit tests must name a store:
/// the user's is never theirs to read or write.
pub(crate) fn user_store(
    fixture: Option<&Path>,
    root: &Path,
) -> Result<UserStore, turborepo_tool_install::Error> {
    match fixture {
        Some(path) => UserStore::at(path, root),
        #[cfg(test)]
        None => Err(turborepo_tool_install::Error::NoStore),
        #[cfg(not(test))]
        None => UserStore::locate(root),
    }
}

/// [`user_store`] for commands that only read it, such as `turbo run` and
/// `turbo exec`: `None` until setup creates the store, which nothing here
/// does.
pub(crate) fn existing_user_store(
    fixture: Option<&Path>,
    root: &Path,
) -> Result<Option<UserStore>, turborepo_tool_install::Error> {
    match fixture {
        Some(path) => UserStore::existing(path, root),
        #[cfg(test)]
        None => Err(turborepo_tool_install::Error::NoStore),
        #[cfg(not(test))]
        None => UserStore::existing(&UserStore::default_root()?, root),
    }
}

/// Whether `root` has a `turbo setup --no-lock` record in the tool store
/// (`store`, else the user's): a routing hint, never authorization.
pub(crate) fn records_clone_local(root: &Path, store: Option<&Path>) -> io::Result<bool> {
    let root = root.canonicalize()?;
    let Some(store) = existing_user_store(store, &root).map_err(io::Error::other)? else {
        return Ok(false);
    };
    Ok(TrustStore::new(&store, &root)?
        .clone_local_selection()?
        .is_some())
}

fn unsafe_state() -> io::Error {
    io::Error::other("unsafe setup user state; use a private directory outside the repository")
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// Bounded non-symlink files only. The repo manifest is NOT trusted by this
// read; only equality with a user-state record, plus Store's tree/shim checks,
// permits reuse. User state is additionally private, single-link and owned by
// this user.
fn read(path: &Path, private: bool) -> io::Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > LIMIT {
        return Err(unsafe_state());
    }
    let mut file = open(path, &metadata, private)?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(unsafe_state());
    }
    Ok(Some(bytes))
}

/// Opens the checked path without following links and rechecks the handle.
#[cfg(unix)]
fn open(path: &Path, metadata: &fs::Metadata, private: bool) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    if private
        && (metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1)
    {
        return Err(unsafe_state());
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != (metadata.dev(), metadata.ino()) {
        return Err(unsafe_state());
    }
    #[cfg(target_os = "macos")]
    if private {
        super::acl::check(&file, true)?;
    }
    Ok(file)
}

/// The opened handle, not the earlier path metadata, is checked and read.
#[cfg(windows)]
fn open(path: &Path, _: &fs::Metadata, private: bool) -> io::Result<File> {
    let file = super::dacl::open(path, false)?;
    if private {
        if super::dacl::information(&file)?.nNumberOfLinks != 1 {
            return Err(unsafe_state());
        }
        super::dacl::check(&file)?;
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open(_: &Path, _: &fs::Metadata, _: bool) -> io::Result<File> {
    Err(unsafe_state())
}

/// Repository identity: inode, or file index on Windows, with the device (or
/// volume serial number) beside it. A same-path re-clone gets a new inode,
/// while a restore or copy onto another device keeps it.
fn identity(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path)?;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        let info = super::dacl::information(&super::dacl::open(path, true)?)?;
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((info.dwVolumeSerialNumber.into(), index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(unsafe_state())
    }
}

fn private_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(unsafe_state());
        }
        #[cfg(target_os = "macos")]
        super::acl::check(&File::open(path)?, true)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        match super::dacl::create_directory(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        super::dacl::check(&super::dacl::open(path, true)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(unsafe_state())
    }
}

/// Every environment a repository record still binds, or `None` when a record
/// cannot be judged and removal must not run on a partial view.
pub(crate) fn live(store: &UserStore) -> Option<Live> {
    let entries = match fs::read_dir(store.repos()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Live::of([])),
        Err(_) => return None,
    };
    let mut envs = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        let directory = entry.path();
        let Some(bytes) = read(&directory.join("record.json"), true).ok()? else {
            continue;
        };
        let record: Record = serde_json::from_slice(&bytes).ok()?;
        if record.schema != SCHEMA || directory != store.repo(&record.root) {
            return None;
        }
        match identity(&record.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok((_, inode)) if inode != record.inode => {}
            Ok(_) => envs.push(record.env),
        }
    }
    Some(Live::of(envs))
}

impl TrustStore {
    // `UserStore` located the store outside the repository. No writes until
    // publication. Missing user state simply prohibits reuse.
    pub(crate) fn new(store: &UserStore, root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        Ok(Self {
            directory: store.repo(&root),
            store: store.clone(),
            root,
        })
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.directory.join("record.json")
    }

    pub(crate) fn store(&self) -> &UserStore {
        &self.store
    }

    /// The repository's private `CARGO_HOME`.
    pub(super) fn cargo_home(&self) -> PathBuf {
        self.store.cargo_home(&self.root)
    }

    fn load(&self) -> io::Result<Option<Record>> {
        // Reject links in any existing state component before opening a record.
        // Only the record directory setup creates must be private: existing
        // ancestors keep the modes the user's umask gave them (a 0775
        // `~/.local/share` under Ubuntu's 0002). Another user who can write an
        // ancestor still cannot substitute the owned, private record directory
        // or records below it.
        for path in self.directory.ancestors() {
            match fs::symlink_metadata(path) {
                Ok(metadata) => {
                    if !metadata.is_dir() || metadata.file_type().is_symlink() {
                        return Err(unsafe_state());
                    }
                    #[cfg(target_os = "macos")]
                    super::acl::check(&File::open(path)?, path == self.directory)?;
                    // Windows checks only the record directory's descriptor;
                    // ancestors only need to be real directories. Junctions
                    // are symlinks above; reject every other reparse point.
                    #[cfg(windows)]
                    if path == self.directory {
                        super::dacl::check(&super::dacl::open(path, true)?)?;
                    } else if std::os::windows::fs::MetadataExt::file_attributes(&metadata) & 0x400
                        != 0
                    {
                        return Err(unsafe_state());
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        // Foreign-owned and world-writable ancestors are unsafe,
                        // except root-owned sticky temp directories.
                        let sticky_root = metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
                        if (metadata.uid() != 0 && metadata.uid() != unsafe { libc::geteuid() })
                            || (metadata.mode() & 0o002 != 0 && !sticky_root)
                        {
                            return Err(unsafe_state());
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        match fs::symlink_metadata(&self.directory) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(unsafe_state());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0
                    {
                        return Err(unsafe_state());
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let Some(bytes) = read(&self.path(), true)? else {
            return Ok(None);
        };
        // Corrupt/old records are not authority; a fresh setup can replace them.
        // A lockless record must name the clone-local selection it trusts.
        Ok(serde_json::from_slice::<Record>(&bytes).ok().filter(|r| {
            r.schema == SCHEMA
                && r.root == self.root
                && (r.lock_sha256.is_some() != r.selection.is_some())
        }))
    }

    pub(super) fn preflight(&self) -> io::Result<()> {
        self.load().map(|_| ())
    }

    /// Whether the record still names this exact directory: only the inode (the
    /// file index on Windows) is compared, so a repository restored, copied or
    /// remounted on another device at the same path matches, while a re-clone
    /// or move at the same path gets a new inode.
    fn same_directory(&self, record: &Record) -> io::Result<bool> {
        let (_, inode) = identity(&self.root)?;
        Ok(inode == record.inode)
    }

    /// The clone-local selection `turbo setup --no-lock` recorded, if this
    /// repository has one.
    pub(crate) fn clone_local_selection(&self) -> io::Result<Option<Vec<u8>>> {
        Ok(self
            .load()?
            .and_then(|record| record.selection)
            .map(String::into_bytes))
    }

    /// The environment this repository's record names, whatever turbo.lock
    /// says now.
    pub(super) fn recorded_env(&self) -> io::Result<Option<EnvKey>> {
        Ok(self.load()?.map(|record| record.env))
    }

    /// An empty host map is a recorded all-managed installation, not a reason
    /// for readiness checks to select new tools from PATH.
    pub(super) fn current_host_tools(&self) -> io::Result<Option<HostTools>> {
        let Some(record) = self.load()? else {
            return Ok(None);
        };
        let lock = read(&self.root.join("turbo.lock"), false)?;
        if !self.same_directory(&record)? || !record.resolves(lock.as_deref()) {
            return Ok(None);
        }
        HostTools::from_map(record.host_tools)
            .map(Some)
            .map_err(io::Error::other)
    }

    /// Validated host-provided tools recorded for this repository, or empty
    /// when none were recorded or no valid record exists.
    pub(super) fn recorded_host_tools(&self) -> io::Result<HostTools> {
        let Some(record) = self.load()? else {
            return Ok(HostTools::empty());
        };
        if !self.same_directory(&record)? || record.host_tools.is_empty() {
            return Ok(HostTools::empty());
        }
        HostTools::from_map(record.host_tools).map_err(io::Error::other)
    }

    /// Each tool's version in the environment this clone last set up, by id,
    /// so a report can say what a run changed. Only a report reads this, so an
    /// unreadable record or a missing environment answers `None`.
    pub(super) fn recorded_versions(&self) -> Option<BTreeMap<String, String>> {
        let record = self.load().ok()??;
        if !self.same_directory(&record).ok()? {
            return None;
        }
        let selection = self.store.sealed_selection(&record.env).ok()??;
        Some(
            selection
                .tools()
                .iter()
                .map(|tool| (tool.id.clone(), tool.version.clone()))
                .collect(),
        )
    }

    /// Lenient read-only view for the shell hook: lock drift does not prevent
    /// activation; it is reported so the hook can keep the last-installed
    /// tools active with a notice. MUST NOT authorize run or exec, which stay
    /// strict. Reads the record and the environment's seal, never a tree.
    pub(crate) fn recorded(&self) -> io::Result<Option<Recorded>> {
        let Some(record) = self.load()? else {
            return Ok(None);
        };
        if !self.same_directory(&record)? {
            return Ok(None);
        }
        let Ok(activation) = self.store.activate(&self.root, &record.env) else {
            return Ok(None);
        };
        let lock = read(&self.root.join("turbo.lock"), false)?;
        Ok(Some(Recorded {
            stale: !record.resolves(lock.as_deref()),
            activation,
        }))
    }

    /// Strict read-only consumer check. The supplied plan must already
    /// validate native declarations and be revalidated before use. A committed
    /// turbo.lock authorizes only a record for its exact digest; without one,
    /// only a `--no-lock` record for the planned clone-local selection. The
    /// record must name this directory and exactly the plan's environment.
    /// Never writes and never reads a tree.
    #[cfg(test)]
    pub(super) fn authorize(
        &self,
        plan: &turborepo_setup::activation::ActivationPlan,
    ) -> Result<Option<Activation>, super::authorization::Error> {
        self.authorize_with_host(plan, &HostTools::empty())
    }

    /// [`TrustStore::authorize`] requiring the recorded `host_tools` map to
    /// match the validated `host_tools` used to plan `plan`.
    pub(super) fn authorize_with_host(
        &self,
        plan: &turborepo_setup::activation::ActivationPlan,
        host_tools: &HostTools,
    ) -> Result<Option<Activation>, super::authorization::Error> {
        let Some(record) =
            self.load().map_err(
                |source| crate::commands::setup::authorization::Error::State {
                    operation: "authorize_with_host",
                    source,
                },
            )?
        else {
            return Ok(None);
        };
        let lock = read(&self.root.join("turbo.lock"), false).map_err(|source| {
            crate::commands::setup::authorization::Error::State {
                operation: "authorize_with_host",
                source,
            }
        })?;
        if !record.resolves(lock.as_deref())
            || &record.env != plan.selection().key()
            || record.host_tools != *host_tools.as_map()
            || !self.same_directory(&record).map_err(|source| {
                crate::commands::setup::authorization::Error::State {
                    operation: "authorize_with_host",
                    source,
                }
            })?
        {
            return Ok(None);
        }
        let activation = self.store.activate(&self.root, &record.env)?;
        // Nothing changed underneath the check.
        if read(&self.root.join("turbo.lock"), false).map_err(|source| {
            crate::commands::setup::authorization::Error::State {
                operation: "authorize_with_host",
                source,
            }
        })? != lock
            || self
                .load()
                .map_err(
                    |source| crate::commands::setup::authorization::Error::State {
                        operation: "authorize_with_host",
                        source,
                    },
                )?
                .as_ref()
                != Some(&record)
        {
            return Ok(None);
        }
        Ok(Some(activation))
    }

    /// Binds this repository to `env`, which setup just converged, under the
    /// source and writer guards. `selection` is a `--no-lock` clone's
    /// selection; with neither it nor turbo.lock, no record remains.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn publish(&self, env: &EnvKey, selection: Option<&[u8]>) -> io::Result<()> {
        self.publish_with_host(env, selection, &HostTools::empty())
    }

    /// [`TrustStore::publish`] recording validated host-provided tools
    /// alongside the environment key.
    pub(crate) fn publish_with_host(
        &self,
        env: &EnvKey,
        selection: Option<&[u8]>,
        host_tools: &HostTools,
    ) -> io::Result<()> {
        self.write_record(env, selection, host_tools)
    }

    fn write_record(
        &self,
        env: &EnvKey,
        selection: Option<&[u8]>,
        host_tools: &HostTools,
    ) -> io::Result<()> {
        self.load()?;
        let lock = read(&self.root.join("turbo.lock"), false)?;
        // A committed lock is the resolution; a clone-local selection only
        // stands in for a missing one. Without either, setup succeeds without
        // creating or retaining run authority.
        let selection = match (&lock, selection) {
            (Some(_), _) => None,
            (None, Some(selection)) => {
                Some(String::from_utf8(selection.to_vec()).map_err(|_| unsafe_state())?)
            }
            (None, None) => {
                return match fs::remove_file(self.path()) {
                    Ok(()) => sync_directory(&self.directory),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                };
            }
        };
        let (device, inode) = identity(&self.root)?;
        let bytes = serde_json::to_vec(&Record {
            schema: SCHEMA,
            root: self.root.clone(),
            device,
            inode,
            lock_sha256: lock.as_deref().map(hash),
            selection,
            env: env.clone(),
            host_tools: host_tools.as_map().clone(),
        })
        .map_err(io::Error::other)?;
        if bytes.len() as u64 > LIMIT {
            return Err(unsafe_state());
        }
        if read(&self.path(), true)?.as_deref() == Some(bytes.as_slice()) {
            return Ok(());
        }
        // Recheck location on each write; never follow a state symlink introduced
        // since new(). Create missing components with private permissions.
        let mut missing = Vec::new();
        let mut parent = self.directory.as_path();
        while !parent.exists() {
            missing.push(parent.to_owned());
            parent = parent.parent().ok_or_else(unsafe_state)?;
        }
        // `UserStore` spells Windows roots without the verbatim `\\?\` prefix,
        // so canonicalize the same way before comparing.
        if dunce::canonicalize(parent)? != parent {
            return Err(unsafe_state());
        }
        for path in missing.into_iter().rev() {
            private_directory(&path)?;
        }
        private_directory(&self.directory)?;
        #[cfg(not(windows))]
        let mut staged = tempfile::NamedTempFile::new_in(&self.directory)?;
        #[cfg(windows)]
        let mut staged =
            tempfile::Builder::new().make_in(&self.directory, super::dacl::create_file)?;
        #[cfg(target_os = "macos")]
        super::acl::check(staged.as_file(), true)?;
        #[cfg(windows)]
        super::dacl::check(staged.as_file())?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(self.path()).map_err(|e| e.error)?;
        sync_directory(&self.directory)
    }
}

/// A read-only Windows directory handle cannot be flushed. A rename or removal
/// lost in a crash only makes the next setup verify artifacts again.
fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(all(test, windows))]
#[path = "trust_windows_tests.rs"]
mod windows_tests;
