use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use globwalk::PatternSet;
use proptest::prelude::*;
use tempfile::TempDir;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf,
};
use turborepo_filewatch::{FileSystemWatcher, cookies::CookieWriter};
use turborepo_repository::discovery::{
    DiscoveryResponse, LocalPackageDiscoveryBuilder, PackageDiscovery, PackageDiscoveryBuilder,
};
use turborepo_scm::{FileHashMode, GitHashes, OidHash, SCM};

use crate::{
    RepositoryIgnore,
    globwatcher::{GlobSet, GlobWatcher},
    hash_watcher::{Error as HashWatcherError, HashSpec, HashWatcher, InputGlobs},
    package_watcher::PackageWatcher,
};

const SYNC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoMode {
    Git,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FileSlot {
    AlphaSrcA,
    AlphaSrcB,
    AlphaSrcSkip,
    AlphaExtraE,
    AlphaExtraF,
    AlphaGenG,
    AlphaGenKeep,
    AlphaDistOut,
    AlphaDistLog,
    AlphaDistSubNested,
    BetaSrcB,
    BetaDistOut,
    GammaSrcC,
    ExternalLinkedSrc,
}

impl FileSlot {
    const ALL: [Self; 14] = [
        Self::AlphaSrcA,
        Self::AlphaSrcB,
        Self::AlphaSrcSkip,
        Self::AlphaExtraE,
        Self::AlphaExtraF,
        Self::AlphaGenG,
        Self::AlphaGenKeep,
        Self::AlphaDistOut,
        Self::AlphaDistLog,
        Self::AlphaDistSubNested,
        Self::BetaSrcB,
        Self::BetaDistOut,
        Self::GammaSrcC,
        Self::ExternalLinkedSrc,
    ];

    fn rel_path(self) -> &'static str {
        match self {
            Self::AlphaSrcA => "packages/alpha/src/a.txt",
            Self::AlphaSrcB => "packages/alpha/src/b.txt",
            Self::AlphaSrcSkip => "packages/alpha/src/skip.txt",
            Self::AlphaExtraE => "packages/alpha/extra/e.txt",
            Self::AlphaExtraF => "packages/alpha/extra/f.txt",
            Self::AlphaGenG => "packages/alpha/gen/g.txt",
            Self::AlphaGenKeep => "packages/alpha/gen/keep.txt",
            Self::AlphaDistOut => "packages/alpha/dist/out.js",
            Self::AlphaDistLog => "packages/alpha/dist/keep.log",
            Self::AlphaDistSubNested => "packages/alpha/dist/sub/nested.js",
            Self::BetaSrcB => "packages/beta/src/b.txt",
            Self::BetaDistOut => "packages/beta/dist/out.js",
            Self::GammaSrcC => "packages/gamma/src/c.txt",
            Self::ExternalLinkedSrc => "external/linked-pkg/src/ext.txt",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitignoreVariant {
    Empty,
    IgnoreGen,
    IgnoreGenExceptKeep,
    IgnoreExtra,
    Removed,
}

impl GitignoreVariant {
    fn contents(self) -> Option<&'static str> {
        match self {
            Self::Empty => Some(""),
            Self::IgnoreGen => Some("gen/\n"),
            Self::IgnoreGenExceptKeep => Some("gen/*\n!gen/keep.txt\n"),
            Self::IgnoreExtra => Some("extra/\n"),
            Self::Removed => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurboJsonKind {
    None,
    Json,
    Jsonc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootWorkspacesVariant {
    PackagesAndApps,
    PackagesOnly,
    ExcludeGamma,
}

impl RootWorkspacesVariant {
    fn package_json(self) -> &'static str {
        match self {
            Self::PackagesAndApps => {
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*","apps/*"]}"#
            }
            Self::PackagesOnly => {
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*"]}"#
            }
            Self::ExcludeGamma => {
                r#"{"name":"root","packageManager":"npm@10.0.0","workspaces":["packages/*","!packages/gamma"]}"#
            }
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymlinkSlot {
    AlphaSrcLink,
    AlphaDistLink,
    AlphaDirLink,
    WorkspaceLinkedPkg,
}

#[cfg(unix)]
impl SymlinkSlot {
    fn rel_path(self) -> &'static str {
        match self {
            Self::AlphaSrcLink => "packages/alpha/src/link.txt",
            Self::AlphaDistLink => "packages/alpha/dist/link.js",
            Self::AlphaDirLink => "packages/alpha/src/linked_dir",
            Self::WorkspaceLinkedPkg => "packages/linked",
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymlinkTarget {
    Primary,
    Secondary,
}

#[derive(Debug, Clone)]
enum FsOp {
    WriteFile {
        slot: FileSlot,
        payload: u8,
    },
    DeleteFile {
        slot: FileSlot,
    },
    RenameFile {
        from: FileSlot,
        to: FileSlot,
    },
    RenameAlphaExtraDir {
        moved: bool,
    },
    RenameAlphaDistSubDir {
        moved: bool,
    },
    RemoveAlphaDistSubDir,
    EditRootGitignore {
        variant: GitignoreVariant,
    },
    EditPackagesGitignore {
        variant: GitignoreVariant,
    },
    EditAlphaGitignore {
        variant: GitignoreVariant,
    },
    ToggleGammaWorkspace {
        present: bool,
    },
    ToggleAppsWebWorkspace {
        present: bool,
    },
    EditAlphaPackageJson {
        suffix: u8,
    },
    ToggleAlphaTurboJson {
        kind: TurboJsonKind,
    },
    EditRootWorkspaces {
        variant: RootWorkspacesVariant,
    },
    RewatchGlobs,
    #[cfg(unix)]
    SetSymlink {
        slot: SymlinkSlot,
        target: SymlinkTarget,
    },
    #[cfg(unix)]
    RemoveSymlink {
        slot: SymlinkSlot,
    },
}

fn arb_file_slot() -> impl Strategy<Value = FileSlot> {
    prop::sample::select(FileSlot::ALL.to_vec())
}

fn arb_gitignore_variant() -> impl Strategy<Value = GitignoreVariant> {
    prop_oneof![
        Just(GitignoreVariant::Empty),
        Just(GitignoreVariant::IgnoreGen),
        Just(GitignoreVariant::IgnoreGenExceptKeep),
        Just(GitignoreVariant::IgnoreExtra),
        Just(GitignoreVariant::Removed),
    ]
}

fn arb_turbo_json_kind() -> impl Strategy<Value = TurboJsonKind> {
    prop_oneof![
        Just(TurboJsonKind::None),
        Just(TurboJsonKind::Json),
        Just(TurboJsonKind::Jsonc),
    ]
}

fn arb_root_workspaces_variant() -> impl Strategy<Value = RootWorkspacesVariant> {
    prop_oneof![
        Just(RootWorkspacesVariant::PackagesAndApps),
        Just(RootWorkspacesVariant::PackagesOnly),
        Just(RootWorkspacesVariant::ExcludeGamma),
    ]
}

#[cfg(unix)]
fn arb_symlink_slot() -> impl Strategy<Value = SymlinkSlot> {
    prop_oneof![
        Just(SymlinkSlot::AlphaSrcLink),
        Just(SymlinkSlot::AlphaDistLink),
        Just(SymlinkSlot::AlphaDirLink),
        Just(SymlinkSlot::WorkspaceLinkedPkg),
    ]
}

#[cfg(unix)]
fn arb_symlink_target() -> impl Strategy<Value = SymlinkTarget> {
    prop_oneof![Just(SymlinkTarget::Primary), Just(SymlinkTarget::Secondary)]
}

fn arb_fs_op() -> impl Strategy<Value = FsOp> {
    #[cfg(unix)]
    {
        prop_oneof![
            3 => (arb_file_slot(), any::<u8>()).prop_map(|(slot, payload)| FsOp::WriteFile { slot, payload }),
            2 => arb_file_slot().prop_map(|slot| FsOp::DeleteFile { slot }),
            2 => (arb_file_slot(), arb_file_slot()).prop_map(|(from, to)| FsOp::RenameFile { from, to }),
            1 => any::<bool>().prop_map(|moved| FsOp::RenameAlphaExtraDir { moved }),
            1 => any::<bool>().prop_map(|moved| FsOp::RenameAlphaDistSubDir { moved }),
            1 => Just(FsOp::RemoveAlphaDistSubDir),
            2 => arb_gitignore_variant().prop_map(|variant| FsOp::EditRootGitignore { variant }),
            1 => arb_gitignore_variant().prop_map(|variant| FsOp::EditPackagesGitignore { variant }),
            2 => arb_gitignore_variant().prop_map(|variant| FsOp::EditAlphaGitignore { variant }),
            2 => any::<bool>().prop_map(|present| FsOp::ToggleGammaWorkspace { present }),
            1 => any::<bool>().prop_map(|present| FsOp::ToggleAppsWebWorkspace { present }),
            1 => any::<u8>().prop_map(|suffix| FsOp::EditAlphaPackageJson { suffix }),
            1 => arb_turbo_json_kind().prop_map(|kind| FsOp::ToggleAlphaTurboJson { kind }),
            1 => arb_root_workspaces_variant().prop_map(|variant| FsOp::EditRootWorkspaces { variant }),
            1 => Just(FsOp::RewatchGlobs),
            2 => (arb_symlink_slot(), arb_symlink_target()).prop_map(|(slot, target)| FsOp::SetSymlink { slot, target }),
            1 => arb_symlink_slot().prop_map(|slot| FsOp::RemoveSymlink { slot }),
        ]
    }
    #[cfg(not(unix))]
    {
        prop_oneof![
            3 => (arb_file_slot(), any::<u8>()).prop_map(|(slot, payload)| FsOp::WriteFile { slot, payload }),
            2 => arb_file_slot().prop_map(|slot| FsOp::DeleteFile { slot }),
            2 => (arb_file_slot(), arb_file_slot()).prop_map(|(from, to)| FsOp::RenameFile { from, to }),
            1 => any::<bool>().prop_map(|moved| FsOp::RenameAlphaExtraDir { moved }),
            1 => any::<bool>().prop_map(|moved| FsOp::RenameAlphaDistSubDir { moved }),
            1 => Just(FsOp::RemoveAlphaDistSubDir),
            2 => arb_gitignore_variant().prop_map(|variant| FsOp::EditRootGitignore { variant }),
            1 => arb_gitignore_variant().prop_map(|variant| FsOp::EditPackagesGitignore { variant }),
            2 => arb_gitignore_variant().prop_map(|variant| FsOp::EditAlphaGitignore { variant }),
            2 => any::<bool>().prop_map(|present| FsOp::ToggleGammaWorkspace { present }),
            1 => any::<bool>().prop_map(|present| FsOp::ToggleAppsWebWorkspace { present }),
            1 => any::<u8>().prop_map(|suffix| FsOp::EditAlphaPackageJson { suffix }),
            1 => arb_turbo_json_kind().prop_map(|kind| FsOp::ToggleAlphaTurboJson { kind }),
            1 => arb_root_workspaces_variant().prop_map(|variant| FsOp::EditRootWorkspaces { variant }),
            1 => Just(FsOp::RewatchGlobs),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryFingerprint {
    File(Vec<u8>),
    Symlink(PathBuf),
}

#[derive(Debug, Clone)]
struct WatchedGlobSet {
    hash: &'static str,
    includes: Vec<&'static str>,
    excludes: Vec<&'static str>,
    baseline: BTreeMap<String, BTreeMap<String, EntryFingerprint>>,
    observed_changed: BTreeSet<String>,
}

impl WatchedGlobSet {
    fn new(
        repo_root: &AbsoluteSystemPath,
        hash: &'static str,
        includes: Vec<&'static str>,
        excludes: Vec<&'static str>,
    ) -> Self {
        let baseline = snapshot_globs(repo_root.as_std_path(), &includes, &excludes);
        Self {
            hash,
            includes,
            excludes,
            baseline,
            observed_changed: BTreeSet::new(),
        }
    }

    fn glob_set(&self) -> GlobSet {
        GlobSet::new(PatternSet::new(&self.includes, &self.excludes)).expect("valid glob set")
    }

    fn candidate_includes(&self) -> HashSet<String> {
        self.includes.iter().map(|s| (*s).to_string()).collect()
    }

    fn reset_baseline(&mut self, repo_root: &AbsoluteSystemPath) {
        self.baseline = snapshot_globs(repo_root.as_std_path(), &self.includes, &self.excludes);
        self.observed_changed.clear();
    }

    fn record_fresh_diff(&mut self, repo_root: &AbsoluteSystemPath) -> BTreeSet<String> {
        let current = snapshot_globs(repo_root.as_std_path(), &self.includes, &self.excludes);
        for inc in &self.includes {
            if current.get(*inc) != self.baseline.get(*inc) {
                self.observed_changed.insert((*inc).to_string());
            }
        }
        self.observed_changed.clone()
    }
}

fn snapshot_globs(
    repo_root: &Path,
    includes: &[&str],
    excludes: &[&str],
) -> BTreeMap<String, BTreeMap<String, EntryFingerprint>> {
    let mut entries = BTreeMap::new();
    collect_files_recursive(repo_root, repo_root, &mut entries);

    let mut result = BTreeMap::new();
    for pat in includes {
        let matcher = PatternSet::new(&[*pat], excludes)
            .matcher()
            .expect("valid pattern set");
        let mut matched = BTreeMap::new();
        for (rel_unix, fingerprint) in &entries {
            if matcher.is_match(rel_unix.as_str()) {
                matched.insert(rel_unix.clone(), fingerprint.clone());
            }
        }
        result.insert((*pat).to_string(), matched);
    }
    result
}

fn collect_files_recursive(
    repo_root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, EntryFingerprint>,
) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == ".git") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(rel) = path.strip_prefix(repo_root) else {
            continue;
        };
        let rel_unix = rel.to_string_lossy().replace('\\', "/");
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(&path) {
                out.insert(rel_unix, EntryFingerprint::Symlink(target));
            }
        } else if meta.is_dir() {
            collect_files_recursive(repo_root, &path, out);
        } else if meta.is_file()
            && let Ok(bytes) = fs::read(&path)
        {
            out.insert(rel_unix, EntryFingerprint::File(bytes));
        }
    }
}

fn write_rel(repo_root: &AbsoluteSystemPath, rel: &str, contents: &str) {
    let path = repo_root.as_std_path().join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    if fs::symlink_metadata(&path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::remove_file(&path).unwrap();
    }
    fs::write(&path, contents).unwrap();
}

fn remove_if_exists(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            fs::remove_dir_all(path).unwrap();
        }
        Ok(_) => {
            fs::remove_file(path).unwrap();
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("failed inspecting {}: {e}", path.display()),
    }
}

fn git_init_and_commit(repo_root: &AbsoluteSystemPath) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.name", "test"],
        &["config", "user.email", "test@example.com"],
        &["add", "."],
        &["commit", "-q", "-m", "initial"],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo_root.as_std_path())
            .output()
            .expect("git command");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn normalize_discovery(
    repo_root: &AbsoluteSystemPath,
    resp: &DiscoveryResponse,
) -> (String, BTreeSet<(String, Option<String>)>) {
    let pm = format!("{:?}", resp.package_manager);
    let workspaces = resp
        .workspaces
        .iter()
        .map(|ws| {
            let root = repo_root
                .anchor(ws.workspace_root())
                .map(|p| p.to_unix().to_string())
                .unwrap_or_else(|_| ws.workspace_root().to_string());
            let turbo = ws.turbo_json().as_ref().map(|p| {
                repo_root
                    .anchor(p)
                    .map(|rel| rel.to_unix().to_string())
                    .unwrap_or_else(|_| p.to_string())
            });
            (root, turbo)
        })
        .collect();
    (pm, workspaces)
}

fn normalize_hashes(hashes: &GitHashes) -> BTreeMap<RelativeUnixPathBuf, OidHash> {
    hashes.iter().map(|(k, v)| (k.clone(), *v)).collect()
}

struct EquivalenceHarness {
    _temp_dir: TempDir,
    repo_root: AbsoluteSystemPathBuf,
    mode: RepoMode,
    repository_ignore: Arc<RepositoryIgnore>,
    _watcher: FileSystemWatcher,
    package_watcher: PackageWatcher,
    hash_watcher: HashWatcher,
    glob_watcher: GlobWatcher,
    tracked_specs: Vec<HashSpec>,
    warmed_dynamic_packages: BTreeSet<String>,
    watched_globs: Vec<WatchedGlobSet>,
}

impl EquivalenceHarness {
    async fn new(mode: RepoMode) -> Self {
        let temp_dir = TempDir::new().unwrap();
        let canonical = fs::canonicalize(temp_dir.path()).unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(canonical).unwrap();

        write_rel(
            &repo_root,
            "package.json",
            RootWorkspacesVariant::PackagesAndApps.package_json(),
        );
        write_rel(&repo_root, ".gitignore", "gen/\n");
        write_rel(
            &repo_root,
            "packages/alpha/package.json",
            r#"{"name":"alpha","version":"1.0.0"}"#,
        );
        write_rel(&repo_root, "packages/alpha/turbo.json", r#"{"tasks":{}}"#);
        write_rel(&repo_root, "packages/alpha/src/a.txt", "a-0");
        write_rel(&repo_root, "packages/alpha/src/alt/d.txt", "d-0");
        write_rel(&repo_root, "packages/alpha/src/skip.txt", "skip-0");
        write_rel(&repo_root, "packages/alpha/extra/e.txt", "e-0");
        write_rel(&repo_root, "packages/alpha/gen/g.txt", "g-0");
        write_rel(&repo_root, "packages/alpha/dist/out.js", "out-0");
        write_rel(&repo_root, "packages/alpha/dist/keep.log", "log-0");
        write_rel(&repo_root, "packages/alpha/dist/sub/nested.js", "nested-0");

        write_rel(
            &repo_root,
            "packages/beta/package.json",
            r#"{"name":"beta","version":"1.0.0"}"#,
        );
        write_rel(&repo_root, "packages/beta/src/b.txt", "b-0");
        write_rel(&repo_root, "packages/beta/dist/out.js", "beta-out-0");

        write_rel(
            &repo_root,
            "external/linked-pkg/package.json",
            r#"{"name":"linked-pkg","version":"1.0.0"}"#,
        );
        write_rel(&repo_root, "external/linked-pkg/src/ext.txt", "ext-0");

        if mode == RepoMode::Git {
            git_init_and_commit(&repo_root);
        }

        let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
        let watcher =
            FileSystemWatcher::new_with_default_cookie_dir(&repo_root, repository_ignore.clone())
                .unwrap();
        let source = watcher.source();
        let cookie_writer = CookieWriter::new(watcher.cookie_dir(), SYNC_TIMEOUT, source.clone());

        let package_watcher = PackageWatcher::new(
            repo_root.clone(),
            source.clone(),
            cookie_writer.clone(),
            false,
        )
        .unwrap();
        let glob_watcher =
            GlobWatcher::new(repo_root.clone(), cookie_writer.clone(), source.clone());

        let scm = match mode {
            RepoMode::Git => SCM::new(&repo_root),
            RepoMode::Manual => SCM::Manual(FileHashMode::ContentOnly),
        };
        let hash_watcher = HashWatcher::new_with_cookies(
            repo_root.clone(),
            package_watcher.watch_discovery(),
            source,
            scm,
            cookie_writer,
        );

        let alpha_path =
            AnchoredSystemPathBuf::from_system_path(Path::new("packages/alpha")).unwrap();
        let beta_path =
            AnchoredSystemPathBuf::from_system_path(Path::new("packages/beta")).unwrap();
        let tracked_specs = vec![
            HashSpec {
                package_path: alpha_path.clone(),
                inputs: InputGlobs::Default,
            },
            HashSpec {
                package_path: alpha_path.clone(),
                inputs: InputGlobs::from_raw(vec!["gen/**".to_string()], true).unwrap(),
            },
            HashSpec {
                package_path: alpha_path,
                inputs: InputGlobs::from_raw(
                    vec![
                        "src/**".to_string(),
                        "extra/*.txt".to_string(),
                        "!src/skip.txt".to_string(),
                    ],
                    false,
                )
                .unwrap(),
            },
            HashSpec {
                package_path: beta_path,
                inputs: InputGlobs::Default,
            },
        ];

        let watched_globs = vec![
            WatchedGlobSet::new(
                &repo_root,
                "alpha-dist",
                vec!["packages/alpha/dist/**"],
                vec!["packages/alpha/dist/*.log"],
            ),
            WatchedGlobSet::new(
                &repo_root,
                "alpha-sub",
                vec!["packages/alpha/dist/sub/**"],
                vec![],
            ),
            WatchedGlobSet::new(
                &repo_root,
                "beta-dist",
                vec!["packages/beta/dist/**"],
                vec![],
            ),
        ];

        let harness = Self {
            _temp_dir: temp_dir,
            repo_root,
            mode,
            repository_ignore,
            _watcher: watcher,
            package_watcher,
            hash_watcher,
            glob_watcher,
            tracked_specs,
            warmed_dynamic_packages: BTreeSet::new(),
            watched_globs,
        };

        harness.settle_watchers().await;
        for spec in harness.tracked_specs.clone() {
            harness.hash_watcher.get_file_hashes(spec).await.unwrap();
        }
        for set in &harness.watched_globs {
            harness
                .glob_watcher
                .watch_globs(set.hash.to_string(), set.glob_set(), SYNC_TIMEOUT)
                .await
                .unwrap();
        }

        harness
    }

    fn fresh_scm(&self) -> SCM {
        match self.mode {
            RepoMode::Git => SCM::new(&self.repo_root),
            RepoMode::Manual => SCM::Manual(FileHashMode::ContentOnly),
        }
    }

    async fn apply_op(&mut self, op: &FsOp) {
        match op {
            FsOp::WriteFile { slot, payload } => {
                write_rel(&self.repo_root, slot.rel_path(), &format!("v-{payload}"));
            }
            FsOp::DeleteFile { slot } => {
                remove_if_exists(&self.repo_root.as_std_path().join(slot.rel_path()));
            }
            FsOp::RenameFile { from, to } => {
                if from == to {
                    return;
                }
                let src = self.repo_root.as_std_path().join(from.rel_path());
                let dst = self.repo_root.as_std_path().join(to.rel_path());
                if fs::symlink_metadata(&src).is_ok() {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent).unwrap();
                    }
                    remove_if_exists(&dst);
                    fs::rename(&src, &dst).unwrap();
                }
            }
            FsOp::RenameAlphaExtraDir { moved } => {
                let (src_rel, dst_rel) = if *moved {
                    ("packages/alpha/extra", "packages/alpha/extra_moved")
                } else {
                    ("packages/alpha/extra_moved", "packages/alpha/extra")
                };
                let src = self.repo_root.as_std_path().join(src_rel);
                let dst = self.repo_root.as_std_path().join(dst_rel);
                if src.is_dir() && !dst.exists() {
                    fs::rename(&src, &dst).unwrap();
                }
            }
            FsOp::RenameAlphaDistSubDir { moved } => {
                let (src_rel, dst_rel) = if *moved {
                    ("packages/alpha/dist/sub", "packages/alpha/dist/sub_moved")
                } else {
                    ("packages/alpha/dist/sub_moved", "packages/alpha/dist/sub")
                };
                let src = self.repo_root.as_std_path().join(src_rel);
                let dst = self.repo_root.as_std_path().join(dst_rel);
                if src.is_dir() && !dst.exists() {
                    fs::rename(&src, &dst).unwrap();
                }
            }
            FsOp::RemoveAlphaDistSubDir => {
                remove_if_exists(&self.repo_root.as_std_path().join("packages/alpha/dist/sub"));
            }
            FsOp::EditRootGitignore { variant } => {
                let path = self.repo_root.as_std_path().join(".gitignore");
                match variant.contents() {
                    Some(content) => write_rel(&self.repo_root, ".gitignore", content),
                    None => remove_if_exists(&path),
                }
            }
            FsOp::EditPackagesGitignore { variant } => {
                let rel = "packages/.gitignore";
                let path = self.repo_root.as_std_path().join(rel);
                match variant.contents() {
                    Some(content) => write_rel(&self.repo_root, rel, content),
                    None => remove_if_exists(&path),
                }
            }
            FsOp::EditAlphaGitignore { variant } => {
                let rel = "packages/alpha/.gitignore";
                let path = self.repo_root.as_std_path().join(rel);
                match variant.contents() {
                    Some(content) => write_rel(&self.repo_root, rel, content),
                    None => remove_if_exists(&path),
                }
            }
            FsOp::ToggleGammaWorkspace { present } => {
                let gamma_dir = self.repo_root.as_std_path().join("packages/gamma");
                if *present {
                    write_rel(
                        &self.repo_root,
                        "packages/gamma/package.json",
                        r#"{"name":"gamma","version":"1.0.0"}"#,
                    );
                    write_rel(&self.repo_root, "packages/gamma/src/c.txt", "c-init");
                } else {
                    remove_if_exists(&gamma_dir);
                }
            }
            FsOp::ToggleAppsWebWorkspace { present } => {
                let web_dir = self.repo_root.as_std_path().join("apps/web");
                if *present {
                    write_rel(
                        &self.repo_root,
                        "apps/web/package.json",
                        r#"{"name":"web","version":"1.0.0"}"#,
                    );
                    write_rel(
                        &self.repo_root,
                        "apps/web/src/index.ts",
                        "export const x = 1;",
                    );
                } else {
                    remove_if_exists(&web_dir);
                }
            }
            FsOp::EditAlphaPackageJson { suffix } => {
                write_rel(
                    &self.repo_root,
                    "packages/alpha/package.json",
                    &format!(r#"{{"name":"alpha-{suffix}","version":"1.0.{suffix}"}}"#),
                );
            }
            FsOp::ToggleAlphaTurboJson { kind } => {
                let json = self
                    .repo_root
                    .as_std_path()
                    .join("packages/alpha/turbo.json");
                let jsonc = self
                    .repo_root
                    .as_std_path()
                    .join("packages/alpha/turbo.jsonc");
                remove_if_exists(&json);
                remove_if_exists(&jsonc);
                match kind {
                    TurboJsonKind::None => {}
                    TurboJsonKind::Json => {
                        write_rel(
                            &self.repo_root,
                            "packages/alpha/turbo.json",
                            r#"{"tasks":{}}"#,
                        );
                    }
                    TurboJsonKind::Jsonc => {
                        write_rel(
                            &self.repo_root,
                            "packages/alpha/turbo.jsonc",
                            "{\n  // jsonc\n  \"tasks\": {}\n}\n",
                        );
                    }
                }
            }
            FsOp::EditRootWorkspaces { variant } => {
                write_rel(&self.repo_root, "package.json", variant.package_json());
            }
            FsOp::RewatchGlobs => {
                for set in &mut self.watched_globs {
                    set.reset_baseline(&self.repo_root);
                    self.glob_watcher
                        .watch_globs(set.hash.to_string(), set.glob_set(), SYNC_TIMEOUT)
                        .await
                        .unwrap();
                }
            }
            #[cfg(unix)]
            FsOp::SetSymlink { slot, target } => {
                let link_path = self.repo_root.as_std_path().join(slot.rel_path());
                if let Some(parent) = link_path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                remove_if_exists(&link_path);
                let target_rel: &str = match (slot, target) {
                    (SymlinkSlot::AlphaSrcLink, SymlinkTarget::Primary) => "a.txt",
                    (SymlinkSlot::AlphaSrcLink, SymlinkTarget::Secondary) => "../extra/e.txt",
                    (SymlinkSlot::AlphaDistLink, SymlinkTarget::Primary) => "out.js",
                    (SymlinkSlot::AlphaDistLink, SymlinkTarget::Secondary) => "sub/nested.js",
                    (SymlinkSlot::AlphaDirLink, SymlinkTarget::Primary) => "../extra",
                    (SymlinkSlot::AlphaDirLink, SymlinkTarget::Secondary) => "alt",
                    (SymlinkSlot::WorkspaceLinkedPkg, SymlinkTarget::Primary) => {
                        "../external/linked-pkg"
                    }
                    (SymlinkSlot::WorkspaceLinkedPkg, SymlinkTarget::Secondary) => {
                        "../external/linked-pkg"
                    }
                };
                std::os::unix::fs::symlink(target_rel, &link_path).unwrap();
            }
            #[cfg(unix)]
            FsOp::RemoveSymlink { slot } => {
                remove_if_exists(&self.repo_root.as_std_path().join(slot.rel_path()));
            }
        }
    }

    async fn settle_watchers(&self) -> DiscoveryResponse {
        let discovery = self
            .package_watcher
            .discover_packages_blocking()
            .await
            .expect("package watcher discovery");
        self.hash_watcher
            .sync(SYNC_TIMEOUT)
            .await
            .expect("hash watcher cookie sync");
        discovery
    }

    async fn assert_equivalent_to_fresh(&mut self, step_label: &str) {
        let inc_discovery = self.settle_watchers().await;

        let cold_discovery = LocalPackageDiscoveryBuilder::new(self.repo_root.clone(), None, None)
            .build()
            .unwrap()
            .discover_packages()
            .await
            .unwrap();
        assert_eq!(
            normalize_discovery(&self.repo_root, &inc_discovery),
            normalize_discovery(&self.repo_root, &cold_discovery),
            "[{step_label}] incremental PackageWatcher diverged from cold LocalPackageDiscovery"
        );

        let fresh_ignore = RepositoryIgnore::new(self.repo_root.as_std_path());
        for slot in FileSlot::ALL {
            let full = self.repo_root.as_std_path().join(slot.rel_path());
            assert_eq!(
                self.repository_ignore.is_relevant(&full, false),
                fresh_ignore.is_relevant(&full, false),
                "[{step_label}] incremental RepositoryIgnore diverged from fresh for {}",
                slot.rel_path()
            );
        }

        let active_packages: BTreeSet<String> = cold_discovery
            .workspaces
            .iter()
            .filter_map(|ws| {
                self.repo_root
                    .anchor(ws.workspace_root())
                    .ok()
                    .map(|p| p.to_unix().to_string())
            })
            .collect();
        let fresh_scm = self.fresh_scm();

        for spec in &self.tracked_specs {
            let pkg_unix = spec.package_path.to_unix().to_string();
            let inc_res = self.hash_watcher.get_file_hashes(spec.clone()).await;
            if active_packages.contains(&pkg_unix) {
                let inc_hashes = inc_res.unwrap_or_else(|e| {
                    panic!("[{step_label}] expected hashes for active spec {spec:?}, got {e:?}")
                });
                let fresh_hashes = fresh_scm
                    .get_package_file_hashes(
                        &self.repo_root,
                        &spec.package_path,
                        &spec.inputs.as_inputs(),
                        spec.inputs.include_default_files(),
                        None,
                    )
                    .unwrap_or_else(|e| {
                        panic!("[{step_label}] fresh SCM failed for {spec:?}: {e:?}")
                    });
                assert_eq!(
                    normalize_hashes(&inc_hashes),
                    normalize_hashes(&fresh_hashes),
                    "[{step_label}] incremental HashWatcher diverged from fresh SCM for {spec:?}"
                );
            } else {
                assert!(
                    matches!(inc_res, Err(HashWatcherError::UnknownPackage(_))),
                    "[{step_label}] expected UnknownPackage for removed {spec:?}, got {inc_res:?}"
                );
            }
        }

        for pkg_unix in &active_packages {
            if pkg_unix.is_empty() {
                continue;
            }
            let spec = HashSpec {
                package_path: AnchoredSystemPathBuf::from_system_path(Path::new(pkg_unix)).unwrap(),
                inputs: InputGlobs::Default,
            };
            let inc_hashes = self
                .hash_watcher
                .get_file_hashes(spec.clone())
                .await
                .unwrap_or_else(|e| {
                    panic!("[{step_label}] dynamic package {pkg_unix} hash failed: {e:?}")
                });
            let fresh_hashes = fresh_scm
                .get_package_file_hashes::<&str>(
                    &self.repo_root,
                    &spec.package_path,
                    &[],
                    true,
                    None,
                )
                .unwrap();
            assert_eq!(
                normalize_hashes(&inc_hashes),
                normalize_hashes(&fresh_hashes),
                "[{step_label}] dynamic package {pkg_unix} incremental hash diverged from fresh \
                 SCM"
            );
            self.warmed_dynamic_packages.insert(pkg_unix.clone());
        }

        for pkg_unix in &self.warmed_dynamic_packages {
            if active_packages.contains(pkg_unix) {
                continue;
            }
            let spec = HashSpec {
                package_path: AnchoredSystemPathBuf::from_system_path(Path::new(pkg_unix)).unwrap(),
                inputs: InputGlobs::Default,
            };
            let inc_res = self.hash_watcher.get_file_hashes(spec.clone()).await;
            assert!(
                matches!(inc_res, Err(HashWatcherError::UnknownPackage(_))),
                "[{step_label}] expected UnknownPackage for removed dynamic package {spec:?}, got \
                 {inc_res:?}"
            );
        }

        for set in &mut self.watched_globs {
            let expected_changed = set.record_fresh_diff(&self.repo_root);
            let actual_changed: BTreeSet<String> = self
                .glob_watcher
                .get_changed_globs(set.hash.to_string(), set.candidate_includes(), SYNC_TIMEOUT)
                .await
                .unwrap()
                .into_iter()
                .collect();
            for pat in &expected_changed {
                assert!(
                    actual_changed.contains(pat),
                    "[{step_label}] GlobWatcher missed change for hash={} pattern={pat} \
                     (actual={actual_changed:?}, expected>={expected_changed:?})",
                    set.hash
                );
            }
        }
    }
}

fn run_ops_sequence(mode: RepoMode, ops: Vec<FsOp>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let mut harness = EquivalenceHarness::new(mode).await;
        harness.assert_equivalent_to_fresh("initial").await;
        for (idx, op) in ops.iter().enumerate() {
            harness.apply_op(op).await;
            harness
                .assert_equivalent_to_fresh(&format!("step {idx}: {op:?}"))
                .await;
        }
    });
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 6,
        failure_persistence: Some(Box::new(
            proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"),
        )),
        .. ProptestConfig::default()
    })]

    #[test]
    fn incremental_watchers_match_fresh_evaluation_git(
        ops in prop::collection::vec(arb_fs_op(), 1..=5)
    ) {
        run_ops_sequence(RepoMode::Git, ops);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 36,
        failure_persistence: Some(Box::new(
            proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"),
        )),
        .. ProptestConfig::default()
    })]

    #[test]
    #[ignore = "extended real-FS exploration; run with -- --ignored"]
    fn extended_incremental_watchers_match_fresh_evaluation_git(
        ops in prop::collection::vec(arb_fs_op(), 2..=8)
    ) {
        run_ops_sequence(RepoMode::Git, ops);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: Some(Box::new(
            proptest::test_runner::FileFailurePersistence::WithSource("proptest-regressions"),
        )),
        .. ProptestConfig::default()
    })]

    #[test]
    #[ignore = "extended real-FS exploration; run with -- --ignored"]
    fn extended_incremental_watchers_match_fresh_evaluation_manual(
        ops in prop::collection::vec(arb_fs_op(), 2..=8)
    ) {
        run_ops_sequence(RepoMode::Manual, ops);
    }
}

#[tokio::test]
async fn regression_root_and_intermediate_gitignore_invalidate_package_hashes() {
    let mut harness = EquivalenceHarness::new(RepoMode::Git).await;
    harness.assert_equivalent_to_fresh("initial").await;

    let alpha_default = HashSpec {
        package_path: AnchoredSystemPathBuf::from_system_path(Path::new("packages/alpha")).unwrap(),
        inputs: InputGlobs::Default,
    };
    let extra_f = RelativeUnixPathBuf::new("extra/f.txt").unwrap();

    let steps = [
        FsOp::EditRootGitignore {
            variant: GitignoreVariant::IgnoreGenExceptKeep,
        },
        FsOp::WriteFile {
            slot: FileSlot::AlphaGenKeep,
            payload: 1,
        },
        FsOp::EditRootGitignore {
            variant: GitignoreVariant::Empty,
        },
        FsOp::WriteFile {
            slot: FileSlot::AlphaGenG,
            payload: 2,
        },
        FsOp::WriteFile {
            slot: FileSlot::AlphaExtraF,
            payload: 3,
        },
    ];
    for (idx, op) in steps.iter().enumerate() {
        harness.apply_op(op).await;
        harness
            .assert_equivalent_to_fresh(&format!("gitignore step {idx}: {op:?}"))
            .await;
    }

    let before_ignore = harness
        .hash_watcher
        .get_file_hashes(alpha_default.clone())
        .await
        .unwrap();
    assert!(
        before_ignore.contains_key(&extra_f),
        "untracked extra/f.txt must be present before packages/.gitignore ignores extra/"
    );

    harness
        .apply_op(&FsOp::EditPackagesGitignore {
            variant: GitignoreVariant::IgnoreExtra,
        })
        .await;
    harness
        .assert_equivalent_to_fresh("packages/.gitignore ignores extra/")
        .await;
    let while_ignored = harness
        .hash_watcher
        .get_file_hashes(alpha_default.clone())
        .await
        .unwrap();
    assert!(
        !while_ignored.contains_key(&extra_f),
        "untracked extra/f.txt must disappear when packages/.gitignore ignores extra/"
    );

    harness
        .apply_op(&FsOp::EditPackagesGitignore {
            variant: GitignoreVariant::Removed,
        })
        .await;
    harness
        .assert_equivalent_to_fresh("packages/.gitignore removed")
        .await;
    let after_unignore = harness
        .hash_watcher
        .get_file_hashes(alpha_default)
        .await
        .unwrap();
    assert!(
        after_unignore.contains_key(&extra_f),
        "untracked extra/f.txt must return after packages/.gitignore is removed"
    );
}

#[tokio::test]
async fn regression_specific_inputs_invalidate_on_package_config_edits() {
    let mut harness = EquivalenceHarness::new(RepoMode::Git).await;
    harness.assert_equivalent_to_fresh("initial").await;

    let steps = [
        FsOp::EditAlphaPackageJson { suffix: 0 },
        FsOp::ToggleAlphaTurboJson {
            kind: TurboJsonKind::Jsonc,
        },
        FsOp::ToggleAlphaTurboJson {
            kind: TurboJsonKind::None,
        },
        FsOp::ToggleAlphaTurboJson {
            kind: TurboJsonKind::Json,
        },
    ];
    for (idx, op) in steps.iter().enumerate() {
        harness.apply_op(op).await;
        harness
            .assert_equivalent_to_fresh(&format!("config step {idx}: {op:?}"))
            .await;
    }
}

#[tokio::test]
async fn regression_directory_rename_and_delete_equivalence() {
    let mut harness = EquivalenceHarness::new(RepoMode::Git).await;
    harness.assert_equivalent_to_fresh("initial").await;

    harness
        .apply_op(&FsOp::RenameAlphaExtraDir { moved: true })
        .await;
    harness
        .assert_equivalent_to_fresh("extra dir rename away")
        .await;
    harness
        .apply_op(&FsOp::RenameAlphaExtraDir { moved: false })
        .await;
    harness
        .assert_equivalent_to_fresh("extra dir rename back")
        .await;

    harness
        .apply_op(&FsOp::RenameAlphaDistSubDir { moved: true })
        .await;
    harness
        .assert_equivalent_to_fresh("sub dir rename away")
        .await;
    harness.apply_op(&FsOp::RewatchGlobs).await;
    let sub_clean = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-sub".to_string(),
            HashSet::from(["packages/alpha/dist/sub/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert!(
        sub_clean.is_empty(),
        "alpha-sub must start clean after rewatch while moved away: {sub_clean:?}"
    );
    harness
        .apply_op(&FsOp::RenameAlphaDistSubDir { moved: false })
        .await;
    harness
        .assert_equivalent_to_fresh("sub dir rename back")
        .await;
    let sub_after_return = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-sub".to_string(),
            HashSet::from(["packages/alpha/dist/sub/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(
        sub_after_return,
        HashSet::from(["packages/alpha/dist/sub/**".to_string()]),
        "renaming sub directory back must trigger a fresh invalidation"
    );

    harness.apply_op(&FsOp::RemoveAlphaDistSubDir).await;
    harness.assert_equivalent_to_fresh("sub dir remove").await;

    write_rel(
        &harness.repo_root,
        "packages/alpha/dist/sub/nested.js",
        "nested-restored",
    );
    harness.apply_op(&FsOp::RewatchGlobs).await;
    harness
        .assert_equivalent_to_fresh("before ancestor rename")
        .await;

    let dist = harness.repo_root.as_std_path().join("packages/alpha/dist");
    let dist_moved = harness
        .repo_root
        .as_std_path()
        .join("packages/alpha/dist_moved");
    fs::rename(&dist, &dist_moved).unwrap();
    harness
        .assert_equivalent_to_fresh("ancestor dir rename away")
        .await;

    harness.apply_op(&FsOp::RewatchGlobs).await;
    let dist_clean = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-dist".to_string(),
            HashSet::from(["packages/alpha/dist/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert!(
        dist_clean.is_empty(),
        "alpha-dist must start clean after rewatch while ancestor dir is away: {dist_clean:?}"
    );
    let sub_clean = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-sub".to_string(),
            HashSet::from(["packages/alpha/dist/sub/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert!(
        sub_clean.is_empty(),
        "alpha-sub must start clean after rewatch while ancestor dir is away: {sub_clean:?}"
    );

    fs::rename(&dist_moved, &dist).unwrap();
    harness
        .assert_equivalent_to_fresh("ancestor dir rename back")
        .await;
    let dist_after_return = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-dist".to_string(),
            HashSet::from(["packages/alpha/dist/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(
        dist_after_return,
        HashSet::from(["packages/alpha/dist/**".to_string()]),
        "renaming ancestor dist directory back must invalidate alpha-dist"
    );
    let sub_after_return = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-sub".to_string(),
            HashSet::from(["packages/alpha/dist/sub/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(
        sub_after_return,
        HashSet::from(["packages/alpha/dist/sub/**".to_string()]),
        "renaming ancestor dist directory back must invalidate alpha-sub"
    );
}

#[tokio::test]
async fn regression_glob_watcher_exclusions_isolation_and_rewatch() {
    let mut harness = EquivalenceHarness::new(RepoMode::Git).await;
    harness.assert_equivalent_to_fresh("initial").await;

    harness
        .apply_op(&FsOp::WriteFile {
            slot: FileSlot::AlphaDistLog,
            payload: 10,
        })
        .await;
    harness
        .apply_op(&FsOp::WriteFile {
            slot: FileSlot::BetaDistOut,
            payload: 11,
        })
        .await;
    harness
        .assert_equivalent_to_fresh("excluded+disjoint")
        .await;

    let alpha_changed = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-dist".to_string(),
            HashSet::from(["packages/alpha/dist/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert!(
        alpha_changed.is_empty(),
        "excluded/disjoint edits must not invalidate alpha-dist: {alpha_changed:?}"
    );

    harness
        .apply_op(&FsOp::WriteFile {
            slot: FileSlot::AlphaDistOut,
            payload: 12,
        })
        .await;
    harness.assert_equivalent_to_fresh("included edit").await;
    harness.apply_op(&FsOp::RewatchGlobs).await;

    let after_rewatch = harness
        .glob_watcher
        .get_changed_globs(
            "alpha-dist".to_string(),
            HashSet::from(["packages/alpha/dist/**".to_string()]),
            SYNC_TIMEOUT,
        )
        .await
        .unwrap();
    assert!(
        after_rewatch.is_empty(),
        "re-watching globs must clear prior invalidations: {after_rewatch:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn regression_unix_symlinks_equivalence() {
    let mut harness = EquivalenceHarness::new(RepoMode::Git).await;
    harness.assert_equivalent_to_fresh("initial").await;

    let setup_steps = [
        FsOp::SetSymlink {
            slot: SymlinkSlot::AlphaSrcLink,
            target: SymlinkTarget::Primary,
        },
        FsOp::SetSymlink {
            slot: SymlinkSlot::AlphaSrcLink,
            target: SymlinkTarget::Secondary,
        },
        FsOp::SetSymlink {
            slot: SymlinkSlot::AlphaDirLink,
            target: SymlinkTarget::Primary,
        },
        FsOp::SetSymlink {
            slot: SymlinkSlot::AlphaDistLink,
            target: SymlinkTarget::Primary,
        },
        FsOp::SetSymlink {
            slot: SymlinkSlot::WorkspaceLinkedPkg,
            target: SymlinkTarget::Primary,
        },
    ];
    for (idx, op) in setup_steps.iter().enumerate() {
        harness.apply_op(op).await;
        harness
            .assert_equivalent_to_fresh(&format!("symlink setup step {idx}: {op:?}"))
            .await;
    }

    let linked_spec = HashSpec {
        package_path: AnchoredSystemPathBuf::from_system_path(Path::new("packages/linked"))
            .unwrap(),
        inputs: InputGlobs::Default,
    };
    let ext_rel = RelativeUnixPathBuf::new("src/ext.txt").unwrap();
    let linked_before = harness
        .hash_watcher
        .get_file_hashes(linked_spec.clone())
        .await
        .unwrap();
    let ext_hash_before = *linked_before
        .get(&ext_rel)
        .expect("packages/linked must include src/ext.txt before target edit");

    harness
        .apply_op(&FsOp::WriteFile {
            slot: FileSlot::ExternalLinkedSrc,
            payload: 99,
        })
        .await;
    harness
        .assert_equivalent_to_fresh("edit symlinked workspace target after warm hash")
        .await;
    let linked_after = harness
        .hash_watcher
        .get_file_hashes(linked_spec)
        .await
        .unwrap();
    let ext_hash_after = *linked_after
        .get(&ext_rel)
        .expect("packages/linked must include src/ext.txt after target edit");
    assert_ne!(
        ext_hash_before, ext_hash_after,
        "editing external/linked-pkg/src/ext.txt must update packages/linked hash"
    );

    let cleanup_steps = [
        FsOp::WriteFile {
            slot: FileSlot::AlphaExtraE,
            payload: 42,
        },
        FsOp::RemoveSymlink {
            slot: SymlinkSlot::AlphaSrcLink,
        },
        FsOp::RemoveSymlink {
            slot: SymlinkSlot::AlphaDirLink,
        },
        FsOp::RemoveSymlink {
            slot: SymlinkSlot::AlphaDistLink,
        },
        FsOp::RemoveSymlink {
            slot: SymlinkSlot::WorkspaceLinkedPkg,
        },
    ];
    for (idx, op) in cleanup_steps.iter().enumerate() {
        harness.apply_op(op).await;
        harness
            .assert_equivalent_to_fresh(&format!("symlink cleanup step {idx}: {op:?}"))
            .await;
    }
}

#[tokio::test]
async fn regression_removed_and_excluded_workspaces_return_unknown_package() {
    let mut harness = EquivalenceHarness::new(RepoMode::Git).await;
    harness.assert_equivalent_to_fresh("initial").await;

    let steps = [
        FsOp::ToggleGammaWorkspace { present: true },
        FsOp::ToggleAppsWebWorkspace { present: true },
        FsOp::EditRootWorkspaces {
            variant: RootWorkspacesVariant::ExcludeGamma,
        },
        FsOp::EditRootWorkspaces {
            variant: RootWorkspacesVariant::PackagesAndApps,
        },
        FsOp::ToggleGammaWorkspace { present: false },
        FsOp::EditRootWorkspaces {
            variant: RootWorkspacesVariant::PackagesOnly,
        },
    ];
    for (idx, op) in steps.iter().enumerate() {
        harness.apply_op(op).await;
        harness
            .assert_equivalent_to_fresh(&format!("workspace removal step {idx}: {op:?}"))
            .await;
    }

    for removed_pkg in ["packages/gamma", "apps/web"] {
        let spec = HashSpec {
            package_path: AnchoredSystemPathBuf::from_system_path(Path::new(removed_pkg)).unwrap(),
            inputs: InputGlobs::Default,
        };
        let res = harness.hash_watcher.get_file_hashes(spec.clone()).await;
        assert!(
            matches!(res, Err(HashWatcherError::UnknownPackage(_))),
            "expected UnknownPackage for removed/excluded {spec:?}, got {res:?}"
        );
    }
}

#[tokio::test]
async fn regression_pnpm_workspace_manifest_changes() {
    let temp_dir = TempDir::new().unwrap();
    let canonical = fs::canonicalize(temp_dir.path()).unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(canonical).unwrap();

    write_rel(
        &repo_root,
        "package.json",
        r#"{"name":"root","packageManager":"pnpm@9.0.0"}"#,
    );
    write_rel(
        &repo_root,
        "pnpm-workspace.yaml",
        "packages:\n  - 'packages/*'\n",
    );
    write_rel(
        &repo_root,
        "packages/a/package.json",
        r#"{"name":"a","version":"1.0.0"}"#,
    );
    write_rel(&repo_root, "packages/a/index.js", "export const a = 1;");
    write_rel(
        &repo_root,
        "apps/web/package.json",
        r#"{"name":"web","version":"1.0.0"}"#,
    );
    write_rel(&repo_root, "apps/web/index.js", "export const web = 1;");

    let repository_ignore = Arc::new(RepositoryIgnore::new(repo_root.as_std_path()));
    let watcher =
        FileSystemWatcher::new_with_default_cookie_dir(&repo_root, repository_ignore).unwrap();
    let source = watcher.source();
    let cookie_writer = CookieWriter::new(watcher.cookie_dir(), SYNC_TIMEOUT, source.clone());
    let package_watcher = PackageWatcher::new(
        repo_root.clone(),
        source.clone(),
        cookie_writer.clone(),
        false,
    )
    .unwrap();
    let hash_watcher = HashWatcher::new_with_cookies(
        repo_root.clone(),
        package_watcher.watch_discovery(),
        source,
        SCM::Manual(FileHashMode::ContentOnly),
        cookie_writer,
    );

    let check = |label: &'static str| {
        let repo_root = repo_root.clone();
        let package_watcher = &package_watcher;
        let hash_watcher = &hash_watcher;
        async move {
            let inc = package_watcher.discover_packages_blocking().await.unwrap();
            hash_watcher.sync(SYNC_TIMEOUT).await.unwrap();
            let cold = LocalPackageDiscoveryBuilder::new(repo_root.clone(), None, None)
                .build()
                .unwrap()
                .discover_packages()
                .await
                .unwrap();
            assert_eq!(
                normalize_discovery(&repo_root, &inc),
                normalize_discovery(&repo_root, &cold),
                "[{label}] pnpm PackageWatcher diverged from cold discovery"
            );
            let fresh_scm = SCM::Manual(FileHashMode::ContentOnly);
            for ws in &cold.workspaces {
                let rel = repo_root.anchor(ws.workspace_root()).unwrap();
                if rel.as_str().is_empty() {
                    continue;
                }
                let spec = HashSpec {
                    package_path: rel.clone(),
                    inputs: InputGlobs::Default,
                };
                let inc_h = hash_watcher.get_file_hashes(spec).await.unwrap();
                let fresh_h = fresh_scm
                    .get_package_file_hashes::<&str>(&repo_root, &rel, &[], true, None)
                    .unwrap();
                assert_eq!(
                    normalize_hashes(&inc_h),
                    normalize_hashes(&fresh_h),
                    "[{label}] pnpm HashWatcher diverged for {rel}"
                );
            }
        }
    };

    check("initial pnpm").await;
    write_rel(
        &repo_root,
        "pnpm-workspace.yaml",
        "packages:\n  - 'packages/*'\n  - 'apps/*'\n",
    );
    check("add apps/*").await;
    write_rel(
        &repo_root,
        "pnpm-workspace.yaml",
        "packages:\n  - 'packages/*'\n  - '!packages/a'\n  - 'apps/*'\n",
    );
    check("exclude packages/a").await;
    let excluded_spec = HashSpec {
        package_path: AnchoredSystemPathBuf::from_system_path(Path::new("packages/a")).unwrap(),
        inputs: InputGlobs::Default,
    };
    let excluded_res = hash_watcher.get_file_hashes(excluded_spec.clone()).await;
    assert!(
        matches!(excluded_res, Err(HashWatcherError::UnknownPackage(_))),
        "expected UnknownPackage for excluded {excluded_spec:?}, got {excluded_res:?}"
    );
}

#[tokio::test]
async fn regression_manual_scm_matches_fresh_across_edits_and_gitignore() {
    let mut harness = EquivalenceHarness::new(RepoMode::Manual).await;
    harness.assert_equivalent_to_fresh("initial").await;

    let ops = [
        FsOp::WriteFile {
            slot: FileSlot::AlphaSrcA,
            payload: 7,
        },
        FsOp::RenameFile {
            from: FileSlot::AlphaExtraE,
            to: FileSlot::AlphaExtraF,
        },
        FsOp::EditAlphaGitignore {
            variant: GitignoreVariant::IgnoreExtra,
        },
        FsOp::ToggleGammaWorkspace { present: true },
        FsOp::WriteFile {
            slot: FileSlot::AlphaDistOut,
            payload: 9,
        },
    ];
    for (idx, op) in ops.iter().enumerate() {
        harness.apply_op(op).await;
        harness
            .assert_equivalent_to_fresh(&format!("manual step {idx}: {op:?}"))
            .await;
    }
}
