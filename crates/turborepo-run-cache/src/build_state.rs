//! A compiler cache is an optional input on a task miss, never a task result.
//! Each task owns a private server. Publish only when it adds compiler entries.
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use sha2::{Digest, Sha256};
use tempfile::TempDir;
use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_blocking::block_in_place;
use turborepo_platform::Libc;
use turborepo_setup::artifact_provision::sccache;

use super::TaskCache;

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(super) struct Seed {
    pub(super) directory: TempDir,
    key: String,
    base: BTreeSet<AnchoredSystemPathBuf>,
    additions: BTreeSet<AnchoredSystemPathBuf>,
}

// Limit the extra lookup to large caches. Keep one cumulative update per base,
// never a chain. A replacement base with different paths starts a new
// generation.
const MIN_BASE_ENTRIES: usize = 128;

impl Seed {
    fn update_key(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"sccache-update-v1\0");
        hash.update(&self.key);
        for file in &self.base {
            hash.update([0]);
            hash.update(file.as_str());
        }
        format!("{:x}", hash.finalize())
    }

    fn merge_update(&mut self, update: &Path) -> Result<(), Error> {
        let files = entries(update)?;
        for file in files {
            if self.base.contains(&file) {
                return Err(io::Error::from(io::ErrorKind::InvalidData).into());
            }
            let dest = self.directory.path().join(file.as_path());
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(update.join(file.as_path()), dest)?;
            self.additions.insert(file);
        }
        Ok(())
    }
}

// rustc loads proc macros as host libraries. sccache hashes the linker but not
// the C library it links against. The CLI's own target can be static musl even
// when the worker runs glibc.
fn proc_macro_key(key: &str, ci: bool, libc: Option<Libc>) -> Option<String> {
    match (ci, libc) {
        (true, Some(Libc::Glibc { version })) => {
            let digest = Sha256::digest(format!("sccache-proc-macros-v1\0{version}\0{key}"));
            Some(format!("{digest:x}"))
        }
        _ => None,
    }
}

impl TaskCache {
    pub async fn compiler_cache(
        &mut self,
        command: impl FnOnce() -> Command,
    ) -> Option<CompilerCache> {
        let contract = self.build_contract.take()?;
        // A write-only run cannot preserve the entries in an existing archive.
        if self.run_cache.reads_disabled {
            return None;
        }
        let cmd = command();
        let plan = block_in_place(|| {
            contract.compiler_cache(self.task_id.task(), &cmd, sccache::VERSION)
        })?;
        match self.prepare(plan.key, plan.offline).await {
            Ok(session) => session,
            Err(err) => {
                tracing::debug!(%err, "running without compiler cache");
                None
            }
        }
    }

    async fn prepare(&self, key: String, offline: bool) -> Result<Option<CompilerCache>, Error> {
        let Some(binary) =
            sccache::provision(self.run_cache.repo_root.as_std_path(), offline).await?
        else {
            return Ok(None);
        };
        let scoped_key = block_in_place(|| {
            proc_macro_key(
                &key,
                turborepo_ci::is_ci(),
                turborepo_platform::host_libc().ok().flatten(),
            )
        });
        let cache_proc_macros = scoped_key.is_some();
        let Some(seed) = self.load_seed(scoped_key.unwrap_or(key)).await? else {
            return Ok(None);
        };
        block_in_place(|| {
            CompilerCache::start(
                binary,
                seed,
                self.run_cache.repo_root.as_std_path(),
                cache_proc_macros,
            )
        })
        .map(Some)
    }

    pub(super) async fn load_seed(&self, key: String) -> Result<Option<Seed>, Error> {
        let directory = private_dir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(directory.path())?;
        let base = if self.run_cache.cache.fetch(&anchor, &key).await?.is_some() {
            let files = block_in_place(|| entries(directory.path()))?;
            if files.is_empty() {
                return Ok(None);
            }
            tracing::debug!(task=%self.task_id, "restored compiler cache");
            files.into_iter().collect()
        } else {
            // A store may report a miss after a partial extraction. Never pass
            // those files to the compiler or publish them under a fresh key.
            if self.run_cache.writes_disabled || fs::read_dir(directory.path())?.next().is_some() {
                return Ok(None);
            }
            BTreeSet::new()
        };
        let mut seed = Seed {
            directory,
            key,
            base,
            additions: BTreeSet::new(),
        };
        if seed.base.len() >= MIN_BASE_ENTRIES {
            // Isolate partial extractions: a missing update leaves the base usable.
            let update = private_dir()?;
            let anchor = AbsoluteSystemPathBuf::try_from(update.path())?;
            if self
                .run_cache
                .cache
                .fetch(&anchor, &seed.update_key())
                .await?
                .is_some()
            {
                block_in_place(|| seed.merge_update(update.path()))?;
            }
        }
        Ok(Some(seed))
    }

    pub async fn save_build_state(&mut self) {
        let Some(seed) = self.pending_state.take() else {
            return;
        };
        if self.run_cache.writes_disabled {
            return;
        }
        let Ok(mut files) = block_in_place(|| entries(seed.directory.path())) else {
            return;
        };
        // sccache keys entries by path. Hits can touch files and evictions can
        // offset additions, so neither timestamps nor file counts suffice.
        let mut base_count = 0;
        let mut new_entry = false;
        for file in &files {
            if seed.base.contains(file) {
                base_count += 1;
            } else if !seed.additions.contains(file) {
                new_entry = true;
            }
        }
        if !new_entry {
            return;
        }
        // Fold large updates and base evictions into a single fresh snapshot.
        let key = if base_count >= MIN_BASE_ENTRIES
            && base_count == seed.base.len()
            && files.len() - base_count <= base_count / 4
        {
            files.retain(|file| !seed.base.contains(file));
            seed.update_key()
        } else {
            seed.key
        };
        tracing::debug!(task=%self.task_id, count=files.len(), "saving compiler cache");
        if let Err(err) = self
            .run_cache
            .cache
            .put_snapshot(seed.directory, key, files)
            .await
        {
            tracing::debug!(%err, "could not cache compiler entries");
        }
    }
}

/// Keep server configuration and the socket outside the archive. Never use
/// the caller's daemon, cache credentials, or global sccache configuration.
pub struct CompilerCache {
    binary: PathBuf,
    basedirs: OsString,
    control: TempDir,
    seed: Option<Seed>,
    cache_proc_macros: bool,
}

impl CompilerCache {
    fn start(
        binary: PathBuf,
        seed: Seed,
        repo: &Path,
        cache_proc_macros: bool,
    ) -> Result<Self, Error> {
        let control = private_dir()?;
        fs::write(control.path().join("config"), b"")?;
        let server = Self {
            binary,
            // Reject roots containing the path separator rather than stripping
            // unrelated prefixes from compiler keys.
            basedirs: std::env::join_paths([fs::canonicalize(repo)?])?,
            control,
            seed: Some(seed),
            cache_proc_macros,
        };
        if !server.control("--start-server")? {
            return Err(io::Error::other("sccache failed to start").into());
        }
        Ok(server)
    }

    fn socket(&self) -> PathBuf {
        self.control.path().join("socket")
    }

    pub fn environment(&self) -> Vec<(&'static str, OsString)> {
        let mut vars = vec![
            ("RUSTC_WRAPPER", self.binary.clone().into_os_string()),
            (
                "SCCACHE_CONF",
                self.control.path().join("config").into_os_string(),
            ),
            ("SCCACHE_SERVER_UDS", self.socket().into_os_string()),
            ("SCCACHE_BASEDIRS", self.basedirs.clone()),
            // Crates that embed these values via env! must rebuild after a move.
            (
                "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS",
                "CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH".into(),
            ),
            // A hit does not populate rustc's incremental directory. Keep it warm
            // for local edits, but reuse whole crates on fresh CI workers.
            (
                "SCCACHE_ALLOW_INCREMENTAL",
                if turborepo_ci::is_ci() { "cache" } else { "1" }.into(),
            ),
            ("SCCACHE_IGNORE_SERVER_IO_ERROR", "1".into()),
            ("SCCACHE_IDLE_TIMEOUT", "60".into()),
        ];
        if self.cache_proc_macros {
            vars.push(("SCCACHE_CACHE_PROC_MACROS", "1".into()));
        }
        if let Some(seed) = &self.seed {
            vars.push(("SCCACHE_DIR", seed.directory.path().as_os_str().to_owned()));
        }
        vars
    }

    fn control(&self, action: &str) -> io::Result<bool> {
        let out = Command::new(&self.binary)
            .env_clear()
            .envs(self.environment())
            .current_dir(self.control.path())
            .arg(action)
            .output()?;
        if action == "--stop-server" {
            let report = String::from_utf8_lossy(&out.stdout);
            if let Some(hits) = report
                .lines()
                .find_map(|line| line.strip_prefix("Cache hits "))
            {
                tracing::debug!("sccache cache hits: {}", hits.trim());
            }
        }
        Ok(out.status.success())
    }

    pub fn finish(mut self, task: &mut TaskCache) {
        let stopped = block_in_place(|| match self.control("--stop-server") {
            Ok(true) => true,
            // A long test can outlive the idle timeout. sccache leaves its
            // socket behind, so check for a listener, not just the file.
            #[cfg(unix)]
            Ok(false) => std::os::unix::net::UnixStream::connect(self.socket()).is_err_and(|err| {
                matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                )
            }),
            _ => false,
        });
        let seed = self.seed.take();
        if stopped {
            task.pending_state = seed;
        }
    }
}

impl Drop for CompilerCache {
    fn drop(&mut self) {
        if self.seed.is_some() {
            let _ = self.control("--stop-server");
        }
    }
}

fn private_dir() -> io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("turbo-sc-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

// Only transport regular files keyed by sccache. Do not follow symlinks or
// publish transient files from the daemon.
fn entries(root: &Path) -> Result<Vec<AnchoredSystemPathBuf>, Error> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_root_links(false) {
        let entry = entry?;
        if entry.depth() > 5 {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        if entry.file_type().is_dir() {
            continue;
        }
        // Both the main cache and the nested preprocessor cache create this marker.
        if entry.file_type().is_file() && entry.file_name() == "CACHEDIR.TAG" {
            continue;
        }
        let name = entry
            .file_name()
            .to_str()
            .ok_or(io::Error::from(io::ErrorKind::InvalidData))?;
        if !entry.file_type().is_file()
            || name.len() != 64
            || !name.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        files.push(AnchoredSystemPathBuf::try_from(
            entry.path().strip_prefix(root)?,
        )?);
    }
    Ok(files)
}

#[test]
fn proc_macro_archives_require_matching_ci_glibc() {
    let glibc = |version: &str| {
        Some(Libc::Glibc {
            version: version.into(),
        })
    };
    let key = proc_macro_key("task", true, glibc("2.39")).unwrap();
    assert_ne!(key, "task");
    assert_ne!(key, proc_macro_key("other", true, glibc("2.39")).unwrap());
    assert_ne!(key, proc_macro_key("task", true, glibc("2.40")).unwrap());
    assert_eq!(proc_macro_key("task", false, glibc("2.39")), None);
    assert_eq!(proc_macro_key("task", true, None), None);
    assert_eq!(
        proc_macro_key(
            "task",
            true,
            Some(Libc::Musl {
                version: "1.2.5".into()
            })
        ),
        None
    );
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn failed_stop_preserves_entries_only_after_the_server_exits() {
    use std::os::unix::net::UnixListener;

    let repo = private_dir().unwrap();
    let root = AbsoluteSystemPathBuf::try_from(repo.path()).unwrap();
    let mut task = crate::test::task_cache_for_outputs(&root, vec![]);
    let entry = "a".repeat(64);
    for running in [true, false] {
        let key = format!("server-running-{running}");
        let seed = task.load_seed(key.clone()).await.unwrap().unwrap();
        fs::write(seed.directory.path().join(&entry), b"compiled").unwrap();
        let cache = CompilerCache {
            // Model --stop-server returning a nonzero status in both cases.
            binary: "/usr/bin/false".into(),
            basedirs: repo.path().into(),
            control: private_dir().unwrap(),
            seed: Some(seed),
            cache_proc_macros: false,
        };
        let listener = UnixListener::bind(cache.socket()).unwrap();
        let _live = running.then_some(listener);
        cache.finish(&mut task);
        task.save_build_state().await;
        task.run_cache.cache.wait().await.unwrap();
        let restored = task.load_seed(key).await.unwrap().unwrap();
        assert_eq!(restored.directory.path().join(&entry).exists(), !running);
    }
}
