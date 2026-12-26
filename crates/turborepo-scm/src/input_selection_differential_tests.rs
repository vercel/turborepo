//! Differential test for the views that decide a task's input files.
//!
//! `SCM::get_input_file_hashes` resolves a task's request into one `InputSpec`
//! and asks a `SourceView` for the files it selects. Three of the five backends
//! below read Git: the repository index, per-package Git commands, and the
//! production choice between them. The other two use the filesystem walk, when
//! there is no Git at all and when a Git path fails.
//!
//! The walk knows what ignore rules hide, not what Git tracks. A `SourceView`
//! therefore needs a third answer beside a package's default files and a
//! tracked file's known hash, namely whether a path is tracked. Everything the
//! two views can both answer must produce identical maps. The one answer only
//! the Git view has is recorded in
//! `tracked_file_that_git_ignores_is_the_one_recorded_difference`.
//!
//! The repositories here carry tracked, untracked, ignored and symlinked files,
//! a tracked file that `.gitignore` also matches, a dirty tracked file, tasks
//! with and without `inputs`, and package counts either side of the threshold
//! that switches the Git path from per-package commands to one repository
//! index.

#![cfg(unix)]

use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf,
};
use turborepo_hash::{FileHashes, TurboHash};

use crate::{FileHashMode, GitHashes, RepoGitIndex, SCM, test_utils};

const PACKAGE: &str = "packages/a";

/// Below this many packages `SCM::build_repo_index` returns `None` and every
/// package runs its own Git commands.
const REPO_INDEX_THRESHOLD: usize = 16;

/// The fixture's tracked file that `.gitignore` also matches. Its presence in a
/// default file set is the one fact a filesystem walk cannot recover.
const GIT_ONLY: &str = "tracked-ignored.txt";

#[derive(Clone, Copy, Debug)]
enum Backend {
    /// One repository index, built eagerly so the package count plays no part.
    Index,
    /// No index, so each package runs `git ls-tree` and `git status`.
    PerPackageGit,
    /// The repository index production asks for at this package count.
    Production,
    /// No Git at all.
    Manual,
    /// Git, forced to fail so every Git path moves to the walk mid-run.
    Fallback,
}

const BACKENDS: [Backend; 5] = [
    Backend::Index,
    Backend::PerPackageGit,
    Backend::Production,
    Backend::Manual,
    Backend::Fallback,
];

impl Backend {
    /// Whether the walk answers, and so whether [`GIT_ONLY`] can be selected.
    fn reads_the_walk(self) -> bool {
        matches!(self, Backend::Manual | Backend::Fallback)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    /// No `inputs`, so the package's default files.
    Default,
    /// `inputs` without `$TURBO_DEFAULT$`.
    InputsOnly,
    /// `inputs` with `$TURBO_DEFAULT$`.
    InputsAndDefaults,
    /// `$TURBO_DEFAULT$` with a directory exclusion, which covers its contents.
    InputsAndDefaultsExcludedDirectory,
    /// `$TURBO_DEFAULT$` with a literal sibling inclusion that its exclusion
    /// matches.
    InputsAndDefaultsExcludedSiblingLiteral,
    /// The exact selection an authored input overriding a derived exclusion
    /// uses, through `get_explicit_input_file_hashes`.
    Exact,
    NamedTrackedIgnored,
    NamedIgnored,
    NamedUntracked,
}

const SELECTIONS: [Selection; 9] = [
    Selection::Default,
    Selection::InputsOnly,
    Selection::InputsAndDefaults,
    Selection::InputsAndDefaultsExcludedDirectory,
    Selection::InputsAndDefaultsExcludedSiblingLiteral,
    Selection::Exact,
    Selection::NamedTrackedIgnored,
    Selection::NamedIgnored,
    Selection::NamedUntracked,
];

impl Selection {
    fn inputs(self) -> &'static [&'static str] {
        match self {
            Selection::Default => &[],
            Selection::InputsOnly | Selection::InputsAndDefaults => &["src/**"],
            Selection::InputsAndDefaultsExcludedDirectory => &["src/**", "!src"],
            Selection::InputsAndDefaultsExcludedSiblingLiteral => {
                &["../p1/src/index.ts", "!../p1/src/index.ts"]
            }
            Selection::Exact => &["src/tracked.ts"],
            Selection::NamedTrackedIgnored => &["tracked-ignored.txt"],
            Selection::NamedIgnored => &["ignored.log"],
            Selection::NamedUntracked => &["src/untracked.ts"],
        }
    }

    fn include_default_files(self) -> bool {
        matches!(
            self,
            Selection::InputsAndDefaults
                | Selection::InputsAndDefaultsExcludedDirectory
                | Selection::InputsAndDefaultsExcludedSiblingLiteral
        )
    }

    /// The package's default files are selected, so the file set covers paths
    /// the task never names. Those are the selections whose result depends on
    /// whether a path is tracked.
    fn selects_default_files(self) -> bool {
        matches!(
            self,
            Selection::Default
                | Selection::InputsAndDefaults
                | Selection::InputsAndDefaultsExcludedDirectory
                | Selection::InputsAndDefaultsExcludedSiblingLiteral
        )
    }

    /// The package-relative files each backend must hash, written out rather
    /// than derived from a backend, so a wrong selection fails here.
    fn expected(self) -> &'static [&'static str] {
        match self {
            Selection::Default | Selection::InputsAndDefaults => &[
                "linked.txt",
                "package.json",
                "src/dirty.ts",
                "src/tracked.ts",
                "src/untracked-link.ts",
                "src/untracked.ts",
                GIT_ONLY,
            ],
            Selection::InputsAndDefaultsExcludedDirectory => {
                &["linked.txt", "package.json", GIT_ONLY]
            }
            Selection::InputsAndDefaultsExcludedSiblingLiteral => &[
                "linked.txt",
                "package.json",
                "src/dirty.ts",
                "src/tracked.ts",
                "src/untracked-link.ts",
                "src/untracked.ts",
                GIT_ONLY,
            ],
            Selection::InputsOnly => &[
                "package.json",
                "src/dirty.ts",
                "src/tracked.ts",
                "src/untracked-link.ts",
                "src/untracked.ts",
            ],
            Selection::Exact => &["src/tracked.ts"],
            Selection::NamedTrackedIgnored => &["package.json", GIT_ONLY],
            Selection::NamedIgnored => &["ignored.log", "package.json"],
            Selection::NamedUntracked => &["package.json", "src/untracked.ts"],
        }
    }
}

struct Entry {
    path: &'static str,
    body: &'static str,
    /// Committed, and force-added when `ignored` also hides it.
    tracked: bool,
    /// `body` is a link target rather than file contents.
    link: bool,
    /// Replacement contents written after the commit so a tracked entry starts
    /// dirty in the working tree.
    dirty_body: Option<&'static str>,
    /// Listed in `.gitignore`.
    ignored: bool,
}

const ENTRIES: &[Entry] = &[
    Entry {
        path: "shared/target.txt",
        body: "target v1",
        tracked: true,
        link: false,
        dirty_body: None,
        ignored: false,
    },
    Entry {
        path: "packages/a/package.json",
        body: "{}",
        tracked: true,
        link: false,
        dirty_body: None,
        ignored: false,
    },
    Entry {
        path: "packages/a/src/tracked.ts",
        body: "tracked v1",
        tracked: true,
        link: false,
        dirty_body: None,
        ignored: false,
    },
    Entry {
        path: "packages/a/src/dirty.ts",
        body: "dirty v1",
        tracked: true,
        link: false,
        dirty_body: Some("dirty v2"),
        ignored: false,
    },
    Entry {
        path: "packages/a/tracked-ignored.txt",
        body: "tracked and ignored v1",
        tracked: true,
        link: false,
        dirty_body: None,
        ignored: true,
    },
    Entry {
        path: "packages/a/linked.txt",
        body: "../../shared/target.txt",
        tracked: true,
        link: true,
        dirty_body: None,
        ignored: false,
    },
    Entry {
        path: "packages/a/ignored.log",
        body: "ignored v1",
        tracked: false,
        link: false,
        dirty_body: None,
        ignored: true,
    },
    Entry {
        path: "packages/a/src/untracked.ts",
        body: "untracked v1",
        tracked: false,
        link: false,
        dirty_body: None,
        ignored: false,
    },
    Entry {
        path: "packages/a/src/untracked-link.ts",
        body: "tracked.ts",
        tracked: false,
        link: true,
        dirty_body: None,
        ignored: false,
    },
];

struct Fixture {
    _tmp: tempfile::TempDir,
    root: AbsoluteSystemPathBuf,
    packages: usize,
}

impl Fixture {
    fn new(packages: usize) -> Self {
        let (tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        let ignored: String = ENTRIES
            .iter()
            .filter(|entry| entry.ignored)
            .map(|entry| format!("{}\n", entry.path))
            .collect();
        root.join_component(".gitignore")
            .create_with_contents(ignored)
            .unwrap();
        for entry in ENTRIES.iter().filter(|entry| entry.tracked) {
            write(&root, entry, entry.body);
        }
        for package in 1..packages {
            let dir = root.join_unix_path(
                RelativeUnixPathBuf::new(format!("packages/p{package}").as_str()).unwrap(),
            );
            dir.join_components(&["src"]).create_dir_all().unwrap();
            dir.join_component("package.json")
                .create_with_contents("{}")
                .unwrap();
            dir.join_components(&["src", "index.ts"])
                .create_with_contents("export {}")
                .unwrap();
        }
        for entry in ENTRIES
            .iter()
            .filter(|entry| entry.tracked && entry.ignored)
        {
            test_utils::require_git_cmd(&root, &["add", "-f", entry.path]);
        }
        test_utils::commit_all(&root);
        for entry in ENTRIES {
            if !entry.tracked {
                write(&root, entry, entry.body);
            } else if let Some(dirty_body) = entry.dirty_body {
                write(&root, entry, dirty_body);
            }
        }
        let dirty_output = std::process::Command::new("git")
            .args(["diff", "--name-only"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(dirty_output.status.success());
        let dirty_paths: Vec<&str> = std::str::from_utf8(&dirty_output.stdout)
            .unwrap()
            .lines()
            .collect();
        assert_eq!(
            dirty_paths,
            vec!["packages/a/src/dirty.ts"],
            "fixture must start with a dirty tracked file"
        );
        Self {
            _tmp: tmp,
            root,
            packages,
        }
    }

    fn scm(&self, backend: Backend, selection: Selection) -> SCM {
        let mut scm = match backend {
            Backend::Manual => SCM::Manual(FileHashMode::ContentOnly),
            _ => SCM::new(&self.root),
        };
        if matches!(backend, Backend::Fallback) {
            let SCM::Git(git) = &mut scm else {
                panic!("expected a git backend for the fallback")
            };
            let _ = git.git_attrs();
            git.set_bin(self.root.join_component("missing-git"));
            if !selection.selects_default_files() {
                // Explicit-only selections hash matched files in-process
                // without spawning `git.bin`. Moving `git.root` outside the
                // package forces `get_package_file_hashes_for_spec` to fail on
                // `self.root.anchor(&full_pkg_path)` and fall back to manual
                // hashing mid-run.
                git.set_root(self.root.join_component("not-a-parent"));
            }
        }
        scm
    }

    fn index(&self, scm: &SCM, backend: Backend) -> Option<RepoGitIndex> {
        match backend {
            Backend::Index => scm.build_repo_index(REPO_INDEX_THRESHOLD),
            Backend::Production => scm.build_repo_index(self.packages),
            Backend::PerPackageGit | Backend::Manual | Backend::Fallback => None,
        }
    }

    fn hashes(&self, backend: Backend, selection: Selection) -> GitHashes {
        let scm = self.scm(backend, selection);
        let index = self.index(&scm, backend);
        let scm = match index {
            Some(index) => scm.with_repo_index(std::sync::Arc::new(index)),
            None => scm,
        };
        let package = AnchoredSystemPathBuf::try_from(PACKAGE).unwrap();
        if selection == Selection::Exact {
            return scm
                .get_explicit_input_file_hashes(&self.root, &package, selection.inputs())
                .unwrap();
        }
        scm.get_package_file_hashes(
            &self.root,
            &package,
            selection.inputs(),
            selection.include_default_files(),
            None,
        )
        .unwrap()
    }

    fn at(&self, key: &str) -> AbsoluteSystemPathBuf {
        self.root
            .join_unix_path(RelativeUnixPathBuf::new(format!("{PACKAGE}/{key}").as_str()).unwrap())
    }

    /// Replaces one selected file with different contents, so a selection that
    /// covers it has to report a new value. A symlink becomes a regular file,
    /// which leaves the file it pointed at alone.
    fn mutate(&self, key: &str) {
        let path = self.at(key);
        if path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            std::fs::remove_file(path.as_std_path()).unwrap();
        }
        path.create_with_contents("mutated").unwrap();
    }

    fn restore(&self, key: &str) {
        let path = format!("{PACKAGE}/{key}");
        let entry = ENTRIES
            .iter()
            .find(|entry| entry.path == path)
            .unwrap_or_else(|| panic!("{path} is not a fixture entry"));
        let _ = std::fs::remove_file(self.at(key).as_std_path());
        write(&self.root, entry, entry.dirty_body.unwrap_or(entry.body));
    }
}

fn write(root: &AbsoluteSystemPath, entry: &Entry, body: &str) {
    let path = root.join_unix_path(RelativeUnixPathBuf::new(entry.path).unwrap());
    path.ensure_dir().unwrap();
    if entry.link {
        let _ = std::fs::remove_file(path.as_std_path());
        std::os::unix::fs::symlink(body, path.as_std_path()).unwrap();
    } else {
        path.create_with_contents(body).unwrap();
    }
}

fn names(hashes: &GitHashes) -> Vec<String> {
    let mut names: Vec<String> = hashes.keys().map(|key| key.to_string()).collect();
    names.sort();
    names
}

fn sorted(paths: impl IntoIterator<Item = &'static str>) -> Vec<String> {
    let mut paths: Vec<String> = paths.into_iter().map(str::to_owned).collect();
    paths.sort();
    paths
}

/// The file-hash component of a task's key, computed the way
/// `turborepo-task-hash` computes it. Sorted by path, hashed as one message.
fn task_key(hashes: &GitHashes) -> String {
    let mut files: Vec<_> = hashes
        .iter()
        .map(|(path, hash)| (path.clone(), *hash))
        .collect();
    files.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    FileHashes(files).hash()
}

fn without(hashes: &GitHashes, key: &str) -> GitHashes {
    let mut hashes = hashes.clone();
    hashes.remove(&RelativeUnixPathBuf::new(key).unwrap());
    hashes
}

#[test]
fn every_backend_selects_the_same_files() {
    for packages in [3usize, 17] {
        let fixture = Fixture::new(packages);
        for selection in SELECTIONS {
            let mut reference: Option<GitHashes> = None;
            for backend in BACKENDS {
                let hashes = fixture.hashes(backend, selection);
                let context = format!("{packages} packages, {selection:?}, {backend:?}");
                let walk_drops_git_only =
                    backend.reads_the_walk() && selection.selects_default_files();

                let expected = sorted(
                    selection
                        .expected()
                        .iter()
                        .copied()
                        .filter(|key| !(walk_drops_git_only && *key == GIT_ONLY)),
                );
                assert_eq!(names(&hashes), expected, "{context}");

                let comparable = match reference.as_ref() {
                    Some(reference) if walk_drops_git_only => without(reference, GIT_ONLY),
                    Some(reference) => reference.clone(),
                    None => {
                        reference = Some(hashes.clone());
                        continue;
                    }
                };
                assert_eq!(hashes, comparable, "{context}");
            }
        }
    }
}

/// The one question the walk cannot answer, with the fixture that shows it and
/// what the Git and walk views each answer.
///
/// `tracked-ignored.txt` is committed with `git add -f`, so Git tracks it while
/// `.gitignore` matches it. A default file set has to contain it, because its
/// contents reach the task's cache key. The Git views answer from Git and
/// select it, while `DirectoryWalkView` answers from the walk, which sees only
/// what the ignore rules leave visible, so the two disagree on exactly this
/// path and only under default files.
///
/// `SourceView::is_tracked` answers this question for a view that has Git
/// information. The Git index and per-package Git views answer it from the
/// index, so default selection includes the file. `DirectoryWalkView` has no
/// index, and the fallback builds it after a Git path has already failed for
/// the package, so its answer is the one a repository with no Git gives:
/// selection stays on the walk and leaves this file out. Naming the file in
/// `inputs` selects it on every path already, so the mismatch is confined to
/// default files.
#[test]
fn tracked_file_that_git_ignores_is_the_one_recorded_difference() {
    let fixture = Fixture::new(3);
    let git_only = RelativeUnixPathBuf::new(GIT_ONLY).unwrap();

    let git = fixture.hashes(Backend::Production, Selection::Default);
    let mut walked = git.clone();
    let hash = walked.remove(&git_only).expect("the fixture tracks it");
    assert_eq!(walked, fixture.hashes(Backend::Manual, Selection::Default));
    assert_eq!(
        walked,
        fixture.hashes(Backend::Fallback, Selection::Default)
    );
    assert_ne!(task_key(&git), task_key(&walked));

    for backend in BACKENDS {
        let hashes = fixture.hashes(backend, Selection::Default);
        assert_eq!(
            hashes.contains_key(&git_only),
            !backend.reads_the_walk(),
            "{backend:?} disagrees about a tracked file that .gitignore matches"
        );
        if let Some(selected) = hashes.get(&git_only) {
            assert_eq!(*selected, hash);
        }
    }

    let named = fixture.hashes(Backend::Index, Selection::NamedTrackedIgnored);
    assert!(named.contains_key(&git_only));
    for backend in BACKENDS {
        assert_eq!(
            fixture.hashes(backend, Selection::NamedTrackedIgnored),
            named,
            "naming the file makes {backend:?} select it like Git does"
        );
    }
}

#[test]
fn mutating_a_selected_input_changes_the_task_key() {
    // The larger repository runs the default selection only. The package count
    // changes which Git path answers, not which files a task selects, and
    // `package_count_picks_the_repo_index_without_changing_the_selection`
    // holds that for every selection.
    for (packages, selections) in [(3usize, &SELECTIONS[..]), (17, &SELECTIONS[..1])] {
        let fixture = Fixture::new(packages);
        for &selection in selections {
            for backend in BACKENDS {
                let before = fixture.hashes(backend, selection);
                let key = task_key(&before);
                for selected in names(&before) {
                    fixture.mutate(&selected);
                    let mutated = fixture.hashes(backend, selection);
                    fixture.restore(&selected);
                    let context =
                        format!("{packages} packages, {selection:?}, {backend:?}, {selected}");

                    assert_ne!(task_key(&mutated), key, "{context}");
                    assert_ne!(
                        mutated.get(&RelativeUnixPathBuf::new(selected.as_str()).unwrap()),
                        before.get(&RelativeUnixPathBuf::new(selected.as_str()).unwrap()),
                        "{context}"
                    );
                    assert_eq!(names(&mutated), names(&before), "{context}");
                    assert_eq!(
                        fixture.hashes(backend, selection),
                        before,
                        "{context} did not return to its original key"
                    );
                }
            }
        }
    }
}

#[test]
fn package_count_picks_the_repo_index_without_changing_the_selection() {
    let small = Fixture::new(REPO_INDEX_THRESHOLD - 1);
    let at_threshold = Fixture::new(REPO_INDEX_THRESHOLD);
    assert!(
        small
            .scm(Backend::PerPackageGit, Selection::Default)
            .build_repo_index(small.packages)
            .is_none()
    );
    assert!(
        at_threshold
            .scm(Backend::PerPackageGit, Selection::Default)
            .build_repo_index(at_threshold.packages)
            .is_some()
    );

    let big = Fixture::new(17);
    for selection in SELECTIONS {
        assert_eq!(
            small.hashes(Backend::Production, selection),
            big.hashes(Backend::Production, selection),
            "{selection:?} changed with the package count"
        );
        assert_eq!(
            at_threshold.hashes(Backend::Production, selection),
            big.hashes(Backend::Index, selection),
            "{selection:?} changed at the threshold"
        );
    }
}
