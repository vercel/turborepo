//! A resolved base revision to compare the working tree with.
//!
//! The base is the merge base of a revision and `HEAD` (or the revision
//! itself in exact mode). Several merge bases (a criss-cross history) have no
//! single old version of a file; old contents are absent then, and the changes
//! against each count.
//!
//! Every git invocation goes through [`GitCli`], the shared gateway for
//! subprocess policy.

use std::{
    backtrace::Backtrace,
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
};

use turbopath::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

use crate::{
    Error, GitCli, GitRepo,
    git::{ChangedFile, ChangedFileStatus},
};

/// Files read at the base, by root-relative path (`None`: not there).
type BaseFiles = Arc<Mutex<HashMap<String, Option<Arc<[u8]>>>>>;

/// Access to the base of a change: the commit the working tree is compared
/// with, and the source of old file contents.
///
/// **The base is the merge base of the given revision and `HEAD`**: the latest
/// commit of the revision's history that the branch contains. The changes are
/// the two-tree diff between that commit and the working tree, so they are the
/// branch's own: what the revision gained after the fork is not a change, and
/// neither is what a merge of the revision into the branch brought in (only
/// how the branch resolved it). No commit is walked: a file that was changed
/// and changed back is not a change.
///
/// - The revision is an ancestor of `HEAD` (a rebased branch, a pull request's
///   merge ref with the revision as its first parent): the merge base is the
///   revision itself.
/// - Several merge bases (a criss-cross merge): the changes are the union of
///   the diffs against each, and there is no single old version of a file, so
///   [`GitBase::show`] gives none and every field-level comparison falls back
///   to "the whole file changed".
/// - No merge base can be found, or the checkout is shallow and its cut-off
///   history could hide one: an error. A base is never guessed.
/// - `exact`: the base is the revision, without the merge-base step.
#[derive(Debug)]
pub struct GitBase {
    /// The repository toplevel.
    pub toplevel: PathBuf,
    /// The graph root relative to the toplevel (`""` or `sub/dir/`).
    pub prefix: String,
    /// The base commit the working tree is compared with: the resolved merge
    /// base (the first of several), or the revision as given in exact mode.
    pub rev: String,
    /// The revision as given.
    pub given: String,
    /// The commit the given revision names.
    pub given_commit: String,
    /// Every base: one, or several merge bases of a criss-cross history.
    pub bases: Vec<String>,
    /// Whether the revision was taken as it is.
    pub exact: bool,
    repo: GitRepo,
    root: AbsoluteSystemPathBuf,
    /// The files of the base that config rules read, by root-relative path:
    /// each is read once, whichever rule asks first.
    configs: BaseFiles,
    /// The changed paths that are symbolic links at the base.
    links: Mutex<BTreeSet<String>>,
}

impl GitBase {
    /// The base of `rev` in the repository containing `root`: the merge base of
    /// `rev` and `HEAD`, or `rev` itself when `exact`.
    // Invariant: the merge base is asked for whenever `exact` is false, the branch this is on.
    #[allow(clippy::expect_used)]
    pub fn new(root: &Path, rev: &str, exact: bool) -> Result<GitBase, Error> {
        GitRepo::validate_git_ref(rev)
            .map_err(|e| Error::BaseUnknown(e.to_string(), Backtrace::capture()))?;
        let cli = GitCli::new(root)?;
        // Every git call at once (process startup dominates).
        let commit = format!("{rev}^{{commit}}");
        let (top, valid, merge, is_shallow) = std::thread::scope(|s| {
            let valid = s.spawn(|| {
                cli.output_in(
                    root,
                    [
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "--end-of-options",
                        &commit,
                    ],
                )
            });
            // Every merge base: one, or several in a criss-cross history.
            let merge = (!exact).then(|| {
                s.spawn(|| {
                    cli.command_in(root)
                        .args(["merge-base", "--all", "--end-of-options", rev, "HEAD"])
                        .output()
                })
            });
            let shallow = s.spawn(|| {
                cli.output_in(root, ["rev-parse", "--is-shallow-repository"])
                    .is_ok_and(|out| String::from_utf8_lossy(&out).trim() == "true")
            });
            let top = cli.output_in(root, ["rev-parse", "--show-toplevel"]);
            (
                top,
                valid
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p)),
                merge.map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))),
                shallow
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p)),
            )
        });
        let top = String::from_utf8_lossy(&top?).trim().to_owned();
        let toplevel = std::fs::canonicalize(&top).map_err(|source| Error::Io {
            operation: "canonicalize_toplevel",
            source,
            backtrace: Backtrace::capture(),
        })?;
        let prefix = root
            .strip_prefix(&toplevel)
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();
        // Validate the revision early, with a readable error.
        if valid.is_err() {
            if is_shallow {
                return Err(Error::BaseUnknown(
                    format!(
                        "the revision {rev:?} is not in this shallow checkout: fetch it (`git \
                         fetch --depth=1 origin <commit>`), and for a pull request's merge ref \
                         fetch with a depth of at least 2 so that its parents are there"
                    ),
                    Backtrace::capture(),
                ));
            }
            return Err(Error::BaseUnknown(
                format!("unknown revision {rev:?}"),
                Backtrace::capture(),
            ));
        }
        let given_commit = String::from_utf8_lossy(&valid.unwrap_or_default())
            .trim()
            .to_owned();
        let abs_top = AbsoluteSystemPathBuf::try_from(toplevel.as_path())?;
        let root_path = if prefix.is_empty() {
            toplevel.clone()
        } else {
            toplevel.join(prefix.trim_end_matches('/'))
        };
        let root_abs = AbsoluteSystemPathBuf::try_from(root_path.as_path())?;
        let repo = GitRepo::with_bin_and_root(cli.bin().to_path_buf(), abs_top);
        if exact {
            return Ok(GitBase {
                toplevel,
                prefix,
                rev: given_commit.clone(),
                given: rev.to_owned(),
                bases: vec![given_commit.clone()],
                given_commit,
                exact: true,
                repo,
                root: root_abs,
                configs: BaseFiles::default(),
                links: Mutex::new(BTreeSet::new()),
            });
        }
        let found = merge
            .expect("asked for unless exact")
            .map_err(|source| Error::Io {
                operation: "merge-base",
                source,
                backtrace: Backtrace::capture(),
            })?;
        let bases: Vec<String> = String::from_utf8_lossy(&found.stdout)
            .lines()
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect();
        if !found.status.success() || bases.is_empty() {
            let have = |r: &str| {
                cli.output_in(toplevel.as_path(), ["rev-list", "--count", r])
                    .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
                    .unwrap_or_else(|_| "?".to_owned())
            };
            return Err(Error::BaseUnknown(
                if is_shallow {
                    format!(
                        "the merge base of {rev:?} and HEAD is not in this shallow checkout ({} \
                         commit(s) of HEAD's history and {} of {rev:?}'s are here): fetch the \
                         history between them (`git fetch --deepen=<n>`, or `git fetch \
                         --unshallow`), or pass the base commit your CI already knows with \
                         --exact-base",
                        have("HEAD"),
                        have(rev)
                    )
                } else {
                    format!(
                        "{rev:?} and HEAD have no common ancestor, so there is no merge base to \
                         compare with (--exact-base compares with {rev:?} itself)"
                    )
                },
                Backtrace::capture(),
            ));
        }
        // A shallow checkout cuts history off. A merge base found in what is left is
        // only certain when no cut lies between the two tips and the bases:
        // behind a cut there may be a later common ancestor. Not so when one
        // tip is an ancestor of the other (a pull request's merge ref compared
        // with its first parent): that tip is the merge base whatever the cut
        // hides.
        let tip_is_base = || {
            let commit = |r: &str| {
                cli.output_in(toplevel.as_path(), ["rev-parse", "--verify", "--quiet", r])
                    .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
                    .ok()
            };
            bases.len() == 1
                && (bases[0] == given_commit
                    || commit("HEAD").as_deref() == Some(bases[0].as_str()))
        };
        if is_shallow && !tip_is_base() {
            let mut args = vec!["rev-list", rev, "HEAD", "--not"];
            args.extend(bases.iter().map(String::as_str));
            let between = cli
                .output_in(toplevel.as_path(), args.iter().copied())
                .map(|b| String::from_utf8_lossy(&b).into_owned())?;
            let cut: std::collections::HashSet<String> = cli
                .output_in(toplevel.as_path(), ["rev-parse", "--git-path", "shallow"])
                .ok()
                .and_then(|b| {
                    let p = PathBuf::from(String::from_utf8_lossy(&b).trim());
                    let p = if p.is_absolute() { p } else { toplevel.join(p) };
                    std::fs::read_to_string(p).ok()
                })
                .unwrap_or_default()
                .lines()
                .map(|l| l.trim().to_owned())
                .collect();
            if let Some(at) = between.lines().map(str::trim).find(|c| cut.contains(*c)) {
                return Err(Error::BaseUnknown(
                    format!(
                        "the merge base of {rev:?} and HEAD can't be told from this shallow \
                         checkout: its history is cut off at {} before the two meet, and a later \
                         common commit may lie behind the cut. Fetch more history (`git fetch \
                         --deepen=<n>`, or `git fetch --unshallow`), or pass the base commit your \
                         CI already knows with --exact-base",
                        &at[..at.len().min(12)]
                    ),
                    Backtrace::capture(),
                ));
            }
        }
        Ok(GitBase {
            toplevel,
            prefix,
            rev: bases[0].clone(),
            given: rev.to_owned(),
            given_commit,
            bases,
            exact: false,
            repo,
            root: root_abs,
            configs: BaseFiles::default(),
            links: Mutex::new(BTreeSet::new()),
        })
    }

    /// One line for stderr: what the working tree is compared with.
    pub fn describe(&self) -> String {
        let short = |s: &str| s[..s.len().min(12)].to_owned();
        if self.exact {
            format!("base {} (exactly the revision given)", self.given)
        } else if self.bases.len() > 1 {
            format!(
                "base: {} merge bases of {} and HEAD ({}): the changes against each count, and no \
                 file has one old version, so changed manifests, lockfiles and configs count whole",
                self.bases.len(),
                self.given,
                self.bases
                    .iter()
                    .map(|b| short(b))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else if self.rev == self.given_commit {
            format!(
                "base {} ({}, which HEAD contains)",
                short(&self.rev),
                self.given
            )
        } else {
            format!(
                "base {} (the merge base of {} and HEAD)",
                short(&self.rev),
                self.given
            )
        }
    }

    /// The contents of root-relative `path` at the base. None when the history
    /// has several merge bases: there is no single old version to compare
    /// with.
    pub fn show(&self, path: &str) -> Option<String> {
        if self.bases.len() > 1 {
            return None;
        }
        let full = format!("{}{}", self.prefix, path);
        self.repo
            .show_file_at(&self.rev, &full)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// A reader of the bytes of root-relative paths at the base that does not
    /// borrow `self`; `None` when the history has several merge bases (as
    /// [`GitBase::show`]). It reads a file once, and shares what it read with
    /// [`GitBase::show_config`] and [`GitBase::preload`].
    pub fn reader(&self) -> Option<impl Fn(&str) -> Option<Vec<u8>> + Send + Sync + 'static> {
        if self.bases.len() > 1 {
            return None;
        }
        let (repo, rev, prefix, configs) = (
            self.repo.clone(),
            self.rev.clone(),
            self.prefix.clone(),
            Arc::clone(&self.configs),
        );
        Some(move |path: &str| {
            let known = |c: &BaseFiles| c.lock().ok()?.get(path).cloned();
            if let Some(b) = known(&configs) {
                return b.map(|b| b.to_vec());
            }
            let bytes = repo.show_file_at(&rev, &format!("{prefix}{path}")).ok();
            if let Ok(mut c) = configs.lock() {
                c.insert(path.to_owned(), bytes.as_deref().map(Arc::from));
            }
            bytes
        })
    }

    /// [`GitBase::show`] for the small files that several rules read at the
    /// base (a changed `tsconfig.json`, a config it extends): read once and
    /// kept.
    pub fn show_config(&self, path: &str) -> Option<String> {
        let read = self.reader()?;
        read(path).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// Reads the root-relative `paths` at the base with one `git cat-file
    /// --batch` process, for [`GitBase::show_config`] and [`GitBase::reader`]
    /// to answer from: a diff that touches a hundred configs otherwise starts
    /// a hundred `git show` processes. What cannot be read this way (several
    /// merge bases, a path with a line break, a failed run) is left to the
    /// single reads.
    pub fn preload(&self, paths: &[&str]) {
        use std::io::Write as _;
        if self.bases.len() > 1 {
            return;
        }
        let wanted: Vec<&str> = match self.configs.lock() {
            Ok(c) => paths
                .iter()
                .copied()
                .filter(|p| !c.contains_key(*p) && !p.contains('\n'))
                .collect(),
            Err(_) => return,
        };
        if wanted.len() < 2 {
            return;
        }
        let input: String = wanted
            .iter()
            .map(|p| format!("{}:{}{p}\n", self.rev, self.prefix))
            .collect();
        let Ok(mut child) = self
            .repo
            .cli()
            .command_in(&self.toplevel)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        // Written from another thread: git answers while it reads.
        let stdin = child.stdin.take();
        let writer = std::thread::spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(input.as_bytes());
            }
        });
        let out = child.wait_with_output();
        let _ = writer.join();
        let Ok(out) = out else {
            return;
        };
        // Per request, in order: `<object> <type> <size>\n<bytes>\n`, or `<request>
        // missing\n`.
        let mut read: Vec<(&str, Option<Arc<[u8]>>)> = Vec::new();
        let mut rest = out.stdout.as_slice();
        for p in &wanted {
            let Some(end) = rest.iter().position(|&b| b == b'\n') else {
                break;
            };
            let header = String::from_utf8_lossy(&rest[..end]).into_owned();
            rest = &rest[end + 1..];
            if header.ends_with(" missing") {
                read.push((p, None));
                continue;
            }
            let mut fields = header.rsplitn(3, ' ');
            let (Some(size), Some(kind)) = (
                fields.next().and_then(|s| s.parse::<usize>().ok()),
                fields.next(),
            ) else {
                break;
            };
            if rest.len() < size + 1 {
                break;
            }
            // A directory at the base is no file.
            read.push((p, (kind == "blob").then(|| Arc::from(&rest[..size]))));
            rest = &rest[size + 1..];
        }
        if let Ok(mut c) = self.configs.lock() {
            for (p, bytes) in read {
                c.entry(p.to_owned()).or_insert(bytes);
            }
        }
    }

    /// Get object metadata without reading historical file contents.
    fn batch_check(&self, paths: &[&str]) -> Option<String> {
        use std::io::Write as _;
        // (A name with a line break cannot be asked for this way: not known.)
        if paths.iter().any(|d| d.contains('\n')) {
            return None;
        }
        // Base by base, the paths in order.
        let input: String = self
            .bases
            .iter()
            .flat_map(|base| {
                paths
                    .iter()
                    .map(move |d| format!("{base}:{}{d}\n", self.prefix))
            })
            .collect();
        let mut child = self
            .repo
            .cli()
            .command_in(&self.toplevel)
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take();
        let writer = std::thread::spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(input.as_bytes());
            }
        });
        let out = child.wait_with_output();
        let _ = writer.join();
        let out = out.ok().filter(|o| o.status.success())?;
        String::from_utf8(out.stdout).ok()
    }

    /// Check the whole batch before `preload` buffers any blobs. A missing
    /// object, ambiguous base or directory cannot establish a source diff.
    pub fn blobs_fit(&self, paths: &[&str], mut bytes: u64) -> bool {
        if self.bases.len() != 1 || paths.is_empty() {
            return false;
        }
        let Some(text) = self.batch_check(paths) else {
            return false;
        };
        let mut lines = text.lines();
        for _ in paths {
            let Some((_, size)) = lines.next().and_then(|l| l.split_once(" blob ")) else {
                return false;
            };
            let Some(left) = size.parse().ok().and_then(|size| bytes.checked_sub(size)) else {
                return false;
            };
            bytes = left;
        }
        lines.next().is_none()
    }

    /// Which of the root-relative `dirs` are directories in the base's tree,
    /// with one `git cat-file --batch-check` process. With several merge
    /// bases: in the tree of every one of them (the changes are the union
    /// of the diffs against each, and a directory that one base lacks was
    /// made since that base). `None` when that cannot be told (a failed
    /// run).
    pub fn dirs_at_base(&self, dirs: &[&str]) -> Option<Vec<bool>> {
        let text = self.batch_check(dirs)?;
        let answers: Vec<bool> = text
            .lines()
            .map(|l| l.split(' ').nth(1) == Some("tree") && !l.ends_with(" missing"))
            .collect();
        if dirs.is_empty() || answers.len() != dirs.len() * self.bases.len() {
            return (dirs.is_empty() && answers.is_empty()).then(Vec::new);
        }
        // There at the base: at every base.
        Some(
            (0..dirs.len())
                .map(|i| answers.chunks(dirs.len()).all(|of_base| of_base[i]))
                .collect(),
        )
    }

    /// `git diff --raw --no-renames <base>`: tracked files changed between the
    /// base and the working tree, root-relative. A two-tree diff: no commit
    /// between them is looked at. With several merge bases, the union of the
    /// diffs against each (a path that one base has and another lacks is both
    /// modified and added).
    ///
    /// The raw format has each path's mode at the base: the ones that are
    /// symbolic links there are kept for [`GitBase::links_at_base`].
    pub fn tracked_changes(&self) -> Result<Vec<ChangedFile>, Error> {
        let mut out = Vec::new();
        let mut links = BTreeSet::new();
        for base in &self.bases {
            for file in self
                .repo
                .changed_files_against_base(base, None, &self.root)?
            {
                if file.is_symlink_at_base {
                    links.insert(file.path.to_unix().to_string());
                }
                out.push(file);
            }
        }
        if let Ok(mut l) = self.links.lock() {
            *l = links;
        }
        if self.bases.len() > 1 {
            out.sort();
            out.dedup();
        }
        Ok(out)
    }

    /// The changed paths (root-relative) that are symbolic links at the base,
    /// as the diff of [`GitBase::tracked_changes`] said: git stores a link as
    /// a file whose contents are where it leads ([`GitBase::show`] gives that
    /// text). Empty when no diff was computed (changes given as paths): a
    /// link of the base is then taken for a file, behind which nothing loads
    /// at the base.
    pub fn links_at_base(&self) -> Vec<String> {
        match self.links.lock() {
            Ok(l) => l.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Sets the changed paths that are symbolic links at the base, when the
    /// changes come from a change source instead of
    /// [`GitBase::tracked_changes`].
    pub fn set_links_at_base(&self, links: Vec<String>) {
        if let Ok(mut l) = self.links.lock() {
            *l = links.into_iter().collect();
        }
    }

    /// `git ls-files -z --full-name` in `root`: the tracked list
    /// [`GitBase::untracked_with`] takes, so that callers can run it ahead
    /// (concurrently with other work).
    pub fn tracked_files(root: &Path) -> Result<std::collections::HashSet<String>, Error> {
        let cli = GitCli::new(root)?;
        let out = cli.output_in(root, ["ls-files", "-z", "--full-name"])?;
        Ok(String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Untracked files (not ignored), root-relative. With `walked` (the graph
    /// build's `.gitignore`-respecting walk of the root), they are the
    /// walked files git does not track, which avoids git's own untracked
    /// scan; otherwise `git ls-files --others`. `skip_dir` (root-relative,
    /// such as the graph directory `.turbotrace`) is excluded from git's scan.
    /// `tracked`: git's tracked list when already computed
    /// ([`GitBase::tracked_files`]).
    ///
    /// A symbolic link is an entry of the tree like a file (git tracks it as
    /// one): the walk passes it without following it and lists it apart
    /// (`links`, with `walked`), and an untracked one is an added path too.
    /// What was looked for through a new link to a directory is behind that
    /// path and nowhere else in the diff.
    pub fn untracked_with(
        &self,
        root: &Path,
        walked: Option<(&[String], &[String])>,
        skip_dir: Option<&str>,
        tracked: Option<Result<std::collections::HashSet<String>, Error>>,
    ) -> Result<Vec<ChangedFile>, Error> {
        let mut out = Vec::new();
        match walked {
            Some((walked, links)) => {
                let tracked = match tracked {
                    Some(t) => t?,
                    None => Self::tracked_files(root)?,
                };
                for f in walked.iter().chain(links) {
                    let known = if self.prefix.is_empty() {
                        tracked.contains(f.as_str())
                    } else {
                        tracked.contains(format!("{}{f}", self.prefix).as_str())
                    };
                    if !known {
                        out.push(added(f)?);
                    }
                }
            }
            None => {
                let mut args = vec![
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "-z",
                    "--full-name",
                ];
                let exclude = skip_dir.map(|d| format!("--exclude=/{}/", d.trim_end_matches('/')));
                if let Some(x) = &exclude {
                    args.push(x);
                }
                let untracked = self.repo.cli().output_in(root, args.iter().copied())?;
                for p in String::from_utf8_lossy(&untracked)
                    .split('\0')
                    .filter(|s| !s.is_empty())
                {
                    if let Some(rel) = p.strip_prefix(&self.prefix) {
                        out.push(added(rel)?);
                    }
                }
            }
        }
        Ok(out)
    }
}

fn added(path: &str) -> Result<ChangedFile, Error> {
    Ok(ChangedFile {
        path: AnchoredSystemPathBuf::try_from(path)?,
        status: ChangedFileStatus::Added,
        is_symlink_at_base: false,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::{os::unix::fs::PermissionsExt as _, path::PathBuf, process::Command};

    use super::GitBase;

    /// Runs in a child process whose environment carries Git redirections and a
    /// non-sanitized optional-locks value. Every git invocation must fail in
    /// the wrapper unless `GitCli` removed the redirections and disabled
    /// optional locks.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn git_base_commands_use_shared_git_policy_child() {
        let Some(root) = std::env::var_os("TEST_GIT_BASE_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let base = GitBase::new(&root, "HEAD", false).unwrap();
        assert_eq!(base.show("file.txt").as_deref(), Some("base\n"));
        assert_eq!(base.show_config("file.txt").as_deref(), Some("base\n"));
        assert!(base.blobs_fit(&["file.txt"], 1024));
        assert_eq!(base.dirs_at_base(&["src"]), Some(vec![true]));
        assert!(base.tracked_changes().unwrap().is_empty());
        assert!(
            base.untracked_with(&root, None, None, None)
                .unwrap()
                .is_empty()
        );
        assert!(GitBase::tracked_files(&root).unwrap().contains("file.txt"));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn git_base_commands_use_shared_git_policy() {
        let (_tmp, root) = crate::test_utils::tmp_dir();
        root.join_component("src").create_dir_all().unwrap();
        root.join_components(&["src", "lib.rs"])
            .create_with_contents("lib\n")
            .unwrap();
        root.join_component("file.txt")
            .create_with_contents("base\n")
            .unwrap();
        crate::test_utils::init_repo(&root);
        crate::test_utils::commit_all(&root);

        let real_git = which::which("git").unwrap();
        let fake_dir = tempfile::tempdir().unwrap();
        let fake_git = fake_dir.path().join("git");
        let real_git = real_git.to_string_lossy().replace('\'', "'\\''");
        std::fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\nif [ -n \"$GIT_DIR\" ] || [ -n \"$GIT_WORK_TREE\" ] || [ -n \
                 \"$GIT_INDEX_FILE\" ] || [ -n \"$GIT_LITERAL_PATHSPECS\" ] || [ -n \
                 \"$GIT_GLOB_PATHSPECS\" ] || [ -n \"$GIT_NOGLOB_PATHSPECS\" ] || [ -n \
                 \"$GIT_ICASE_PATHSPECS\" ]; then\necho 'inherited git environment' >&2\nexit \
                 97\nfi\nif [ \"$GIT_OPTIONAL_LOCKS\" != \"0\" ]; then\necho 'optional locks not \
                 disabled' >&2\nexit 98\nfi\nexec '{real_git}' \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path = format!(
            "{}:{}",
            fake_dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "git_base::tests::git_base_commands_use_shared_git_policy_child",
                "--nocapture",
            ])
            .current_dir(root.as_std_path())
            .env("PATH", path)
            .env(
                "GIT_DIR",
                root.join_component(".bogus-git-dir").as_std_path(),
            )
            .env(
                "GIT_WORK_TREE",
                root.join_component("bogus-work-tree").as_std_path(),
            )
            .env(
                "GIT_INDEX_FILE",
                root.join_component("bogus-index").as_std_path(),
            )
            .env("GIT_OPTIONAL_LOCKS", "1")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("TEST_GIT_BASE_ROOT", root.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "child test failed: {status:?}");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn git_base_literal_pathspec_env_child() {
        let Some(root) = std::env::var_os("TEST_GIT_BASE_LITERAL_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let base = GitBase::new(&root, "HEAD", false).unwrap();
        let tracked = base.tracked_changes().unwrap();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].path.to_unix().as_str(), "src/lib.rs");

        let abs = turbopath::AbsoluteSystemPathBuf::try_from(root.as_path()).unwrap();
        let scm = crate::SCM::new(&abs);
        let changed = scm
            .changed_files_with_status(&abs, Some("HEAD"), None, true, false, false)
            .unwrap()
            .unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].path.to_unix().as_str(), "src/lib.rs");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn nested_subdirectory_keeps_changes_under_literal_pathspec_env() {
        let (_tmp, root) = crate::test_utils::tmp_dir();
        let src = root.join_components(&["sub", "src"]);
        src.create_dir_all().unwrap();
        let file = src.join_component("lib.rs");
        file.create_with_contents("base\n").unwrap();
        crate::test_utils::init_repo(&root);
        crate::test_utils::commit_all(&root);
        file.create_with_contents("changed\n").unwrap();
        let sub = root.join_component("sub");

        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "git_base::tests::git_base_literal_pathspec_env_child",
                "--nocapture",
            ])
            .current_dir(root.as_std_path())
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("TEST_GIT_BASE_LITERAL_ROOT", sub.as_std_path())
            .status()
            .unwrap();
        assert!(status.success(), "child test failed: {status:?}");
    }

    #[test]
    fn nested_graph_root_with_pathspec_magic_is_literal() {
        let (_tmp, root) = crate::test_utils::tmp_dir();
        let nested = root.join_components(&[":(app)", "src"]);
        nested.create_dir_all().unwrap();
        let file = nested.join_component("lib.rs");
        file.create_with_contents("base\n").unwrap();
        crate::test_utils::init_repo(&root);
        crate::test_utils::commit_all(&root);
        let graph_root = root.join_component(":(app)");
        file.create_with_contents("changed\n").unwrap();

        let base = GitBase::new(graph_root.as_std_path(), "HEAD", false).unwrap();
        let tracked = base.tracked_changes().unwrap();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].path.to_unix().as_str(), "src/lib.rs");
        assert_eq!(base.show("src/lib.rs").as_deref(), Some("base\n"));

        let scm = crate::SCM::new(&graph_root);
        let changed = scm
            .changed_files_with_status(&graph_root, Some("HEAD"), None, true, false, false)
            .unwrap()
            .unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].path.to_unix().as_str(), "src/lib.rs");
    }
}
