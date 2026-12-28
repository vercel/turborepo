//! A compiler cache is an optional input on a task miss, never a task result.
//! Each task owns a private server. Publish only when it adds compiler entries.
use std::{
    collections::HashSet,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use tempfile::TempDir;
use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_blocking::block_in_place;
use turborepo_setup::artifact_provision::sccache;

use super::TaskCache;

type Error = Box<dyn std::error::Error + Send + Sync>;

pub(super) struct Seed {
    pub(super) directory: TempDir,
    key: String,
    original: HashSet<AnchoredSystemPathBuf>,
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
        let Some(seed) = self.load_seed(key).await? else {
            return Ok(None);
        };
        block_in_place(|| {
            CompilerCache::start(binary, seed, self.run_cache.repo_root.as_std_path())
        })
        .map(Some)
    }

    pub(super) async fn load_seed(&self, key: String) -> Result<Option<Seed>, Error> {
        let directory = private_dir()?;
        let anchor = AbsoluteSystemPathBuf::try_from(directory.path())?;
        let original = if self.run_cache.cache.fetch(&anchor, &key).await?.is_some() {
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
            HashSet::new()
        };
        Ok(Some(Seed {
            directory,
            key,
            original,
        }))
    }

    pub async fn save_build_state(&mut self) {
        let Some(Seed {
            directory,
            key,
            original,
        }) = self.pending_state.take()
        else {
            return;
        };
        if self.run_cache.writes_disabled {
            return;
        }
        let Ok(files) = block_in_place(|| entries(directory.path())) else {
            return;
        };
        // sccache keys entries by path. Hits can touch files and evictions can
        // offset additions, so neither timestamps nor file counts suffice.
        if !files.iter().any(|file| !original.contains(file)) {
            return;
        }
        tracing::debug!(task=%self.task_id, count=files.len(), "saving compiler cache");
        if let Err(err) = self
            .run_cache
            .cache
            .put_snapshot(directory, key, files)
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
}

impl CompilerCache {
    fn start(binary: PathBuf, seed: Seed, repo: &Path) -> Result<Self, Error> {
        let control = private_dir()?;
        fs::write(control.path().join("config"), b"")?;
        let server = Self {
            binary,
            // Reject roots containing the path separator rather than stripping
            // unrelated prefixes from compiler keys.
            basedirs: std::env::join_paths([fs::canonicalize(repo)?])?,
            control,
            seed: Some(seed),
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
