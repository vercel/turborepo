use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPathBuf,
};
use turborepo_types::TaskInputs;

use crate::{
    GitHashes, IgnoreSnapshot, OidHash, RepoGitIndex, SCM,
    crlf::{TextAttr, hash_file_as_git_blob},
    input_matching::{compile_globs, file_matches_compiled_inputs},
    input_selection::{HashPolicy, InputSpec, hash, select},
    object_format::ObjectFormat,
    source_view::{DirectoryWalkView, InProcessDirectoryWalkView, SourceView},
    status::RepoStatusEntry,
    test_utils,
};

const PACKAGES: [&str; 5] = [
    "",
    "apps/web",
    "packages/a",
    "packages/ab",
    "packages/group/inner",
];

const IGNORE_DIRS: [&str; 6] = [
    "",
    "packages",
    "packages/group",
    "packages/a",
    "packages/a/src",
    "packages/group/inner",
];

const CANDIDATE_FILES: [&str; 22] = [
    "package.json",
    "root.txt",
    "root.log",
    "shared/common.ts",
    "shared/skip.tmp",
    "apps/web/package.json",
    "apps/web/src/index.ts",
    "apps/web/debug.log",
    "packages/a/package.json",
    "packages/a/src/index.ts",
    "packages/a/src/keep.log",
    "packages/a/src/skip.tmp",
    "packages/a/src/local.ts",
    "packages/a/dist/out.js",
    "packages/a/debug.log",
    "packages/ab/package.json",
    "packages/ab/src/index.ts",
    "packages/group/sibling.txt",
    "packages/group/inner/package.json",
    "packages/group/inner/src/index.ts",
    "packages/group/inner/src/keep.log",
    "packages/group/inner/debug.log",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileState {
    Absent,
    TrackedClean,
    TrackedModified,
    TrackedDeleted,
    Untracked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoreRule {
    LogExt,
    TmpExt,
    DistDir,
    LocalFile,
    CatchAll,
    UnignoreKeepLog,
    UnignoreSkipTmp,
    UnignoreIndexTs,
}

impl IgnoreRule {
    fn as_line(self) -> &'static str {
        match self {
            Self::LogExt => "*.log",
            Self::TmpExt => "*.tmp",
            Self::DistDir => "dist/",
            Self::LocalFile => "local.ts",
            Self::CatchAll => "*",
            Self::UnignoreKeepLog => "!keep.log",
            Self::UnignoreSkipTmp => "!skip.tmp",
            Self::UnignoreIndexTs => "!index.ts",
        }
    }
}

#[derive(Debug, Clone)]
struct GeneratedIgnore {
    dir: &'static str,
    state: FileState,
    rules: Vec<IgnoreRule>,
}

#[derive(Debug, Clone)]
struct GeneratedFile {
    path: &'static str,
    state: FileState,
    variant: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeChoice {
    TargetOnly,
    TargetAndSibling,
    ParentAndTarget,
    DuplicateTarget,
    RootWildcard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    DefaultFiles,
    InputsOnlySrc,
    InputsOnlyWithExclusions,
    InputsOnlyRootWide,
    InputsAndDefaultsExplicitSrc,
    InputsAndDefaultsExcludeLog,
    InputsAndDefaultsRootWide,
    InputsAndDefaultsSibling,
    ExactWithExclusions,
}

#[derive(Debug, Clone)]
struct GeneratedScenario {
    target_package: &'static str,
    scope_choice: ScopeChoice,
    input_kind: InputKind,
    ignores: Vec<GeneratedIgnore>,
    files: Vec<GeneratedFile>,
}

fn unix(path: &str) -> RelativeUnixPathBuf {
    RelativeUnixPathBuf::new(path).expect("valid unix path")
}

fn root_relative_glob(package: &str, target: &str) -> String {
    if package.is_empty() {
        return target.to_string();
    }
    let depth = package.split('/').count();
    let mut prefix = String::new();
    for _ in 0..depth {
        prefix.push_str("../");
    }
    prefix.push_str(target);
    prefix
}

fn scope_prefixes(target_package: &str, choice: ScopeChoice) -> Vec<RelativeUnixPathBuf> {
    match choice {
        ScopeChoice::TargetOnly => vec![unix(target_package)],
        ScopeChoice::TargetAndSibling => {
            let sibling = if target_package == "packages/a" {
                "packages/ab"
            } else {
                "apps/web"
            };
            vec![unix(target_package), unix(sibling)]
        }
        ScopeChoice::ParentAndTarget => match target_package {
            "packages/group/inner" => vec![unix("packages/group"), unix("packages/group/inner")],
            "packages/a" => vec![unix("packages"), unix("packages/a")],
            "" => vec![unix("")],
            other => vec![unix(other), unix(&format!("{other}/src"))],
        },
        ScopeChoice::DuplicateTarget => vec![unix(target_package), unix(target_package)],
        ScopeChoice::RootWildcard => vec![unix("")],
    }
}

fn build_input_spec(
    root: &AbsoluteSystemPath,
    package: &str,
    kind: InputKind,
) -> (InputSpec, Option<TaskInputs>) {
    let pkg = AnchoredSystemPathBuf::try_from(package).expect("valid package path");
    match kind {
        InputKind::DefaultFiles => (
            InputSpec::default_files(root, &pkg),
            Some(TaskInputs::default()),
        ),
        InputKind::InputsOnlySrc => {
            let globs = vec!["src/**".to_string()];
            let spec = InputSpec::inputs_only(root, &pkg, &globs).unwrap();
            let inputs = TaskInputs {
                globs,
                default: false,
                ..Default::default()
            };
            (spec, Some(inputs))
        }
        InputKind::InputsOnlyWithExclusions => {
            let globs = vec![
                "src/**".to_string(),
                "!src/*.tmp".to_string(),
                "!dist/**".to_string(),
            ];
            let spec = InputSpec::inputs_only(root, &pkg, &globs).unwrap();
            let inputs = TaskInputs {
                globs,
                default: false,
                ..Default::default()
            };
            (spec, Some(inputs))
        }
        InputKind::InputsOnlyRootWide => {
            let globs = vec![
                "src/**".to_string(),
                root_relative_glob(package, "root.txt"),
                root_relative_glob(package, "shared/**"),
                format!("!{}", root_relative_glob(package, "shared/*.tmp")),
            ];
            let spec = InputSpec::inputs_only(root, &pkg, &globs).unwrap();
            let inputs = TaskInputs {
                globs,
                default: false,
                ..Default::default()
            };
            (spec, Some(inputs))
        }
        InputKind::InputsAndDefaultsExplicitSrc => {
            let globs = vec!["src/**".to_string(), "!dist/**".to_string()];
            let spec = InputSpec::inputs_and_default_files(root, &pkg, &globs).unwrap();
            let inputs = TaskInputs {
                globs,
                default: true,
                ..Default::default()
            };
            (spec, Some(inputs))
        }
        InputKind::InputsAndDefaultsExcludeLog => {
            let globs = vec!["!*.log".to_string(), "!src/*.tmp".to_string()];
            let spec = InputSpec::inputs_and_default_files(root, &pkg, &globs).unwrap();
            let inputs = TaskInputs {
                globs,
                default: true,
                ..Default::default()
            };
            (spec, Some(inputs))
        }
        InputKind::InputsAndDefaultsRootWide => {
            let globs = vec![
                root_relative_glob(package, "root.txt"),
                root_relative_glob(package, "shared/**"),
                format!("!{}", root_relative_glob(package, "shared/skip.tmp")),
            ];
            let spec = InputSpec::inputs_and_default_files(root, &pkg, &globs).unwrap();
            let inputs = TaskInputs {
                globs,
                default: true,
                ..Default::default()
            };
            (spec, Some(inputs))
        }
        InputKind::InputsAndDefaultsSibling => {
            let globs = vec![
                root_relative_glob(package, "packages/ab/**"),
                "!dist/**".to_string(),
            ];
            let spec = InputSpec::inputs_and_default_files(root, &pkg, &globs).unwrap();
            let inputs = TaskInputs {
                globs,
                default: true,
                ..Default::default()
            };
            (spec, Some(inputs))
        }
        InputKind::ExactWithExclusions => {
            let globs = vec![
                "src/**".to_string(),
                root_relative_glob(package, "root.txt"),
                "!src/skip.tmp".to_string(),
            ];
            let spec = InputSpec::exact(root, &pkg, &globs).unwrap();
            (spec, None)
        }
    }
}

fn write_bytes(root: &AbsoluteSystemPath, rel: &str, content: &str) -> AbsoluteSystemPathBuf {
    let abs = root.join_unix_path(unix(rel));
    abs.ensure_dir().unwrap();
    abs.create_with_contents(content).unwrap();
    abs
}

fn blob_oid(root: &AbsoluteSystemPath, abs: &AbsoluteSystemPath) -> OidHash {
    hash_file_as_git_blob(root, abs, TextAttr::Unspecified, ObjectFormat::Sha1)
        .unwrap()
        .expect("regular file produces blob oid")
}

fn stale_oid(path: &str) -> OidHash {
    let mut acc: u128 = 0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c834;
    for byte in path.bytes() {
        acc = acc.wrapping_mul(31).wrapping_add(u128::from(byte));
    }
    let hex = format!("{acc:032x}{:08x}", path.len());
    OidHash::from_hex_str(&hex)
}

fn selected_repo_paths(
    root: &AbsoluteSystemPath,
    spec: &InputSpec,
    view: &dyn SourceView,
) -> BTreeSet<String> {
    select(spec, view)
        .unwrap()
        .iter()
        .map(|file| root.anchor(file.absolute()).unwrap().to_unix().to_string())
        .collect()
}

fn selected_and_hashed(
    root: &AbsoluteSystemPath,
    spec: &InputSpec,
    view: &dyn SourceView,
) -> (BTreeSet<String>, BTreeMap<String, OidHash>) {
    let selected = select(spec, view).unwrap();
    let repo_paths: BTreeSet<String> = selected
        .iter()
        .map(|file| root.anchor(file.absolute()).unwrap().to_unix().to_string())
        .collect();
    let policy = HashPolicy::new(root);
    let hashes = hash(&selected, view, &policy).unwrap();
    let ordered: BTreeMap<String, OidHash> = hashes
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    (repo_paths, ordered)
}

fn repo_rel_to_pkg_rel(package: &str, repo_rel: &str) -> String {
    if package.is_empty() {
        return repo_rel.to_string();
    }
    let root =
        AbsoluteSystemPathBuf::new(if cfg!(windows) { "C:\\repo" } else { "/repo" }).unwrap();
    let full_pkg = root.join_unix_path(unix(package));
    let full_file = root.join_unix_path(unix(repo_rel));
    AnchoredSystemPathBuf::relative_path_between(&full_pkg, &full_file)
        .to_unix()
        .to_string()
}

fn path_covered_by_prefixes(path: &str, prefixes: &[RelativeUnixPathBuf]) -> bool {
    prefixes.iter().any(|prefix| {
        let p = prefix.as_str();
        p.is_empty()
            || path == p
            || path
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

struct ScenarioSelection {
    scoped_paths: BTreeSet<String>,
    full_paths: BTreeSet<String>,
    fresh_paths: BTreeSet<String>,
}

fn assert_scenario_invariants(scenario: &GeneratedScenario) -> ScenarioSelection {
    let (_tmp, root) = test_utils::tmp_dir();

    // Ensure every package directory exists so package resolution is always valid.
    for pkg in PACKAGES {
        if !pkg.is_empty() {
            std::fs::create_dir_all(root.join_unix_path(unix(pkg)).as_std_path()).unwrap();
        }
    }

    let mut ls_tree_hashes = Vec::new();
    let mut status_entries = Vec::new();
    let mut existing_files = BTreeSet::new();
    let mut tracked_existing = BTreeSet::new();
    let mut deleted_tracked = BTreeSet::new();
    let mut untracked_non_gitignore = BTreeSet::new();

    for ignore in &scenario.ignores {
        if ignore.state == FileState::Absent || ignore.rules.is_empty() {
            continue;
        }
        let rel = if ignore.dir.is_empty() {
            ".gitignore".to_string()
        } else {
            format!("{}/.gitignore", ignore.dir)
        };
        let mut content = String::new();
        for rule in &ignore.rules {
            content.push_str(rule.as_line());
            content.push('\n');
        }
        match ignore.state {
            FileState::Absent => {}
            FileState::TrackedClean => {
                let abs = write_bytes(&root, &rel, &content);
                ls_tree_hashes.push((unix(&rel), blob_oid(&root, &abs)));
                existing_files.insert(rel.clone());
                tracked_existing.insert(rel);
            }
            FileState::TrackedModified => {
                write_bytes(&root, &rel, &content);
                ls_tree_hashes.push((unix(&rel), stale_oid(&rel)));
                status_entries.push(RepoStatusEntry {
                    path: unix(&rel),
                    is_delete: false,
                    is_untracked: false,
                });
                existing_files.insert(rel.clone());
                tracked_existing.insert(rel);
            }
            FileState::TrackedDeleted => {
                ls_tree_hashes.push((unix(&rel), stale_oid(&rel)));
                status_entries.push(RepoStatusEntry {
                    path: unix(&rel),
                    is_delete: true,
                    is_untracked: false,
                });
                deleted_tracked.insert(rel);
            }
            FileState::Untracked => {
                write_bytes(&root, &rel, &content);
                existing_files.insert(rel);
            }
        }
    }

    for file in &scenario.files {
        let content = format!("file={} variant={}\n", file.path, file.variant);
        match file.state {
            FileState::Absent => {}
            FileState::TrackedClean => {
                let abs = write_bytes(&root, file.path, &content);
                ls_tree_hashes.push((unix(file.path), blob_oid(&root, &abs)));
                existing_files.insert(file.path.to_string());
                tracked_existing.insert(file.path.to_string());
            }
            FileState::TrackedModified => {
                write_bytes(&root, file.path, &content);
                ls_tree_hashes.push((unix(file.path), stale_oid(file.path)));
                status_entries.push(RepoStatusEntry {
                    path: unix(file.path),
                    is_delete: false,
                    is_untracked: false,
                });
                existing_files.insert(file.path.to_string());
                tracked_existing.insert(file.path.to_string());
            }
            FileState::TrackedDeleted => {
                ls_tree_hashes.push((unix(file.path), stale_oid(file.path)));
                status_entries.push(RepoStatusEntry {
                    path: unix(file.path),
                    is_delete: true,
                    is_untracked: false,
                });
                deleted_tracked.insert(file.path.to_string());
            }
            FileState::Untracked => {
                write_bytes(&root, file.path, &content);
                existing_files.insert(file.path.to_string());
                untracked_non_gitignore.insert(file.path.to_string());
            }
        }
    }

    let prefixes = scope_prefixes(scenario.target_package, scenario.scope_choice);
    let scoped_status: Vec<RepoStatusEntry> = status_entries
        .iter()
        .map(|entry| RepoStatusEntry {
            path: entry.path.clone(),
            is_delete: entry.is_delete,
            is_untracked: entry.is_untracked,
        })
        .collect();
    let scoped_index = RepoGitIndex::from_in_memory_state(
        root.clone(),
        ls_tree_hashes.clone(),
        scoped_status,
        Some(&prefixes),
    )
    .unwrap();
    let full_index =
        RepoGitIndex::from_in_memory_state(root.clone(), ls_tree_hashes, status_entries, None)
            .unwrap();
    let fresh_walk = InProcessDirectoryWalkView::new(&root);

    let (spec, task_inputs) = build_input_spec(&root, scenario.target_package, scenario.input_kind);

    let (scoped_paths, scoped_hashes) = selected_and_hashed(&root, &spec, &scoped_index);
    let (full_paths, full_hashes) = selected_and_hashed(&root, &spec, &full_index);
    let (fresh_paths, fresh_hashes) = selected_and_hashed(&root, &spec, &fresh_walk);

    // 1. Scoped index and full index must select identical files and hashes for any
    //    target package covered by the scoped prefixes across all input modes.
    assert_eq!(
        scoped_paths, full_paths,
        "scoped vs full selected files mismatch for pkg={} scope={:?} mode={:?}",
        scenario.target_package, scenario.scope_choice, scenario.input_kind
    );
    assert_eq!(
        scoped_hashes, full_hashes,
        "scoped vs full hashes mismatch for pkg={} scope={:?} mode={:?}",
        scenario.target_package, scenario.scope_choice, scenario.input_kind
    );

    // 2. Deleted tracked paths must never appear in any view.
    for deleted in &deleted_tracked {
        assert!(
            !scoped_paths.contains(deleted)
                && !full_paths.contains(deleted)
                && !fresh_paths.contains(deleted),
            "deleted tracked file {deleted} appeared in selection"
        );
    }

    // 3. Full indexed vs fresh directory walk equivalence.
    let uses_default = matches!(
        scenario.input_kind,
        InputKind::DefaultFiles
            | InputKind::InputsAndDefaultsExplicitSrc
            | InputKind::InputsAndDefaultsExcludeLog
            | InputKind::InputsAndDefaultsRootWide
            | InputKind::InputsAndDefaultsSibling
    );
    let explicit_only_paths: BTreeSet<String> = if uses_default {
        if let Some(inputs) = &task_inputs {
            if inputs.globs.iter().any(|glob| !glob.starts_with('!')) {
                let pkg = AnchoredSystemPathBuf::try_from(scenario.target_package).unwrap();
                let mut globs = inputs.globs.clone();
                globs.extend(
                    globwalk::PACKAGE_CONFIG_INPUTS
                        .iter()
                        .map(|name| (*name).to_string()),
                );
                let explicit_spec = InputSpec::exact(&root, &pkg, &globs).unwrap();
                selected_repo_paths(&root, &explicit_spec, &full_index)
            } else {
                BTreeSet::new()
            }
        } else {
            BTreeSet::new()
        }
    } else {
        BTreeSet::new()
    };
    if !uses_default {
        assert_eq!(
            full_paths, fresh_paths,
            "full index vs fresh walk selected files mismatch for explicit mode {:?}",
            scenario.input_kind
        );
        assert_eq!(
            full_hashes, fresh_hashes,
            "full index vs fresh walk hashes mismatch for explicit mode {:?}",
            scenario.input_kind
        );
    } else {
        // Fresh walk never has a file that full index missed.
        for path in &fresh_paths {
            assert!(
                full_paths.contains(path),
                "fresh walk selected {path} missing from full index (pkg={} mode={:?})",
                scenario.target_package,
                scenario.input_kind
            );
        }

        // The only documented difference between indexed and fresh default
        // selection is a tracked file matched by `.gitignore` and selected
        // only through defaults (never through an explicit inclusion glob).
        let disk_ignores =
            IgnoreSnapshot::load_for_walk_without_git(root.as_std_path(), root.as_std_path());
        let mut expected_full_minus_tracked_ignored = full_hashes.clone();
        for only_in_full in full_paths.difference(&fresh_paths) {
            assert!(
                !explicit_only_paths.contains(only_in_full),
                "explicitly included file {only_in_full} missing from fresh walk (pkg={} \
                 mode={:?})",
                scenario.target_package,
                scenario.input_kind
            );
            assert!(
                tracked_existing.contains(only_in_full),
                "untracked file {only_in_full} present in full index but missing from fresh walk \
                 (pkg={} mode={:?})",
                scenario.target_package,
                scenario.input_kind
            );
            let abs = root.join_unix_path(unix(only_in_full));
            assert!(
                disk_ignores.is_ignored_path(abs.as_std_path(), false),
                "tracked non-ignored file {only_in_full} missing from fresh walk (pkg={} \
                 mode={:?})",
                scenario.target_package,
                scenario.input_kind
            );
            let pkg_rel = repo_rel_to_pkg_rel(scenario.target_package, only_in_full);
            expected_full_minus_tracked_ignored.remove(&pkg_rel);
        }
        assert_eq!(
            expected_full_minus_tracked_ignored, fresh_hashes,
            "full index (minus tracked-ignored files) vs fresh walk hashes mismatch (pkg={} \
             mode={:?})",
            scenario.target_package, scenario.input_kind
        );
    }

    // 4. Out-of-scope untracked siblings must not leak into scoped default files.
    for other_pkg in PACKAGES {
        if other_pkg.is_empty() || path_covered_by_prefixes(other_pkg, &prefixes) {
            continue;
        }
        let other_spec =
            InputSpec::default_files(&root, &AnchoredSystemPathBuf::try_from(other_pkg).unwrap());
        let other_scoped = selected_repo_paths(&root, &other_spec, &scoped_index);
        for file in &other_scoped {
            assert!(
                !untracked_non_gitignore.contains(file)
                    || path_covered_by_prefixes(file, &prefixes),
                "out-of-scope untracked file {file} leaked into scoped query for {other_pkg} with \
                 prefixes {prefixes:?}"
            );
        }
    }

    // 5. input_matching::compile_globs agrees with input_selection::select.
    if let Some(task_inputs) = task_inputs {
        let pkg_anchor = AnchoredSystemPathBuf::try_from(scenario.target_package).unwrap();
        let compiled = compile_globs(&task_inputs, &root, &pkg_anchor).unwrap();
        let pkg_prefix = if scenario.target_package.is_empty() {
            String::new()
        } else {
            format!("{}/", scenario.target_package)
        };
        let disk_ignores =
            IgnoreSnapshot::load_for_walk_without_git(root.as_std_path(), root.as_std_path());
        for existing in &existing_files {
            let matched = file_matches_compiled_inputs(
                existing,
                scenario.target_package,
                &pkg_prefix,
                &compiled,
            );
            let selected = full_paths.contains(existing);
            if !uses_default {
                assert_eq!(
                    matched, selected,
                    "input_matching disagrees with explicit selection for {existing} (pkg={} \
                     mode={:?})",
                    scenario.target_package, scenario.input_kind
                );
            } else {
                // Under default-file modes, compile_globs does not evaluate .gitignore,
                // so it agrees with full_index on every non-ignored file, every tracked
                // file, and every file matched by an explicit inclusion glob.
                let abs = root.join_unix_path(unix(existing));
                let ignored_untracked_default_only = !tracked_existing.contains(existing)
                    && !explicit_only_paths.contains(existing)
                    && disk_ignores.is_ignored_path(abs.as_std_path(), false);
                if !ignored_untracked_default_only {
                    assert_eq!(
                        matched, selected,
                        "input_matching disagrees with default selection for {existing} (pkg={} \
                         mode={:?})",
                        scenario.target_package, scenario.input_kind
                    );
                }
            }
        }
    }

    ScenarioSelection {
        scoped_paths,
        full_paths,
        fresh_paths,
    }
}

fn file_state_strategy() -> impl Strategy<Value = FileState> {
    prop_oneof![
        3 => Just(FileState::Absent),
        3 => Just(FileState::TrackedClean),
        2 => Just(FileState::TrackedModified),
        2 => Just(FileState::TrackedDeleted),
        3 => Just(FileState::Untracked),
    ]
}

fn ignore_rule_strategy() -> impl Strategy<Value = IgnoreRule> {
    prop_oneof![
        2 => Just(IgnoreRule::LogExt),
        2 => Just(IgnoreRule::TmpExt),
        2 => Just(IgnoreRule::DistDir),
        2 => Just(IgnoreRule::LocalFile),
        1 => Just(IgnoreRule::CatchAll),
        2 => Just(IgnoreRule::UnignoreKeepLog),
        2 => Just(IgnoreRule::UnignoreSkipTmp),
        2 => Just(IgnoreRule::UnignoreIndexTs),
    ]
}

fn ignore_state_strategy() -> impl Strategy<Value = FileState> {
    prop_oneof![
        4 => Just(FileState::Absent),
        2 => Just(FileState::TrackedClean),
        1 => Just(FileState::TrackedModified),
        1 => Just(FileState::TrackedDeleted),
        2 => Just(FileState::Untracked),
    ]
}

fn generated_ignores_strategy() -> impl Strategy<Value = Vec<GeneratedIgnore>> {
    IGNORE_DIRS
        .iter()
        .map(|&dir| {
            (
                ignore_state_strategy(),
                prop::collection::vec(ignore_rule_strategy(), 0..=3),
            )
                .prop_map(move |(state, rules)| GeneratedIgnore { dir, state, rules })
        })
        .collect::<Vec<_>>()
}

fn generated_files_strategy() -> impl Strategy<Value = Vec<GeneratedFile>> {
    CANDIDATE_FILES
        .iter()
        .map(|&path| {
            (file_state_strategy(), 0u8..4).prop_map(move |(state, variant)| GeneratedFile {
                path,
                state,
                variant,
            })
        })
        .collect::<Vec<_>>()
}

fn scenario_strategy() -> impl Strategy<Value = GeneratedScenario> {
    (
        prop::sample::select(&PACKAGES[..]),
        prop_oneof![
            Just(ScopeChoice::TargetOnly),
            Just(ScopeChoice::TargetAndSibling),
            Just(ScopeChoice::ParentAndTarget),
            Just(ScopeChoice::DuplicateTarget),
            Just(ScopeChoice::RootWildcard),
        ],
        prop_oneof![
            Just(InputKind::DefaultFiles),
            Just(InputKind::InputsOnlySrc),
            Just(InputKind::InputsOnlyWithExclusions),
            Just(InputKind::InputsOnlyRootWide),
            Just(InputKind::InputsAndDefaultsExplicitSrc),
            Just(InputKind::InputsAndDefaultsExcludeLog),
            Just(InputKind::InputsAndDefaultsRootWide),
            Just(InputKind::InputsAndDefaultsSibling),
            Just(InputKind::ExactWithExclusions),
        ],
        generated_ignores_strategy(),
        generated_files_strategy(),
    )
        .prop_map(
            |(target_package, scope_choice, input_kind, ignores, files)| GeneratedScenario {
                target_package,
                scope_choice,
                input_kind,
                ignores,
                files,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn scoped_full_and_fresh_input_selection_agree(scenario in scenario_strategy()) {
        assert_scenario_invariants(&scenario);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    #[ignore = "extended exploration; run with -- --ignored"]
    fn extended_scoped_full_and_fresh_input_selection_agree(scenario in scenario_strategy()) {
        assert_scenario_invariants(&scenario);
    }
}

#[test]
fn regression_nested_gitignore_negation_across_scoped_full_and_fresh() {
    let scenario = GeneratedScenario {
        target_package: "packages/a",
        scope_choice: ScopeChoice::TargetOnly,
        input_kind: InputKind::DefaultFiles,
        ignores: vec![
            GeneratedIgnore {
                dir: "packages",
                state: FileState::Untracked,
                rules: vec![IgnoreRule::LogExt, IgnoreRule::DistDir],
            },
            GeneratedIgnore {
                dir: "packages/a/src",
                state: FileState::Untracked,
                rules: vec![IgnoreRule::UnignoreKeepLog],
            },
        ],
        files: vec![
            GeneratedFile {
                path: "packages/a/package.json",
                state: FileState::TrackedClean,
                variant: 0,
            },
            GeneratedFile {
                path: "packages/a/debug.log",
                state: FileState::Untracked,
                variant: 1,
            },
            GeneratedFile {
                path: "packages/a/src/keep.log",
                state: FileState::Untracked,
                variant: 2,
            },
            GeneratedFile {
                path: "packages/a/dist/out.js",
                state: FileState::Untracked,
                variant: 3,
            },
        ],
    };
    assert_scenario_invariants(&scenario);
}

#[test]
fn regression_prefix_sharing_sibling_and_deleted_tracked_paths() {
    let scenario = GeneratedScenario {
        target_package: "packages/a",
        scope_choice: ScopeChoice::TargetOnly,
        input_kind: InputKind::InputsAndDefaultsSibling,
        ignores: vec![],
        files: vec![
            GeneratedFile {
                path: "packages/a/package.json",
                state: FileState::TrackedClean,
                variant: 0,
            },
            GeneratedFile {
                path: "packages/a/src/index.ts",
                state: FileState::TrackedDeleted,
                variant: 0,
            },
            GeneratedFile {
                path: "packages/a/src/local.ts",
                state: FileState::TrackedModified,
                variant: 1,
            },
            GeneratedFile {
                path: "packages/ab/package.json",
                state: FileState::TrackedClean,
                variant: 0,
            },
            GeneratedFile {
                path: "packages/ab/src/index.ts",
                state: FileState::Untracked,
                variant: 2,
            },
            GeneratedFile {
                path: "packages/group/sibling.txt",
                state: FileState::Untracked,
                variant: 3,
            },
        ],
    };
    assert_scenario_invariants(&scenario);
}

#[test]
fn regression_root_wide_inputs_and_root_package_equivalence() {
    for (target_package, input_kind) in [
        ("packages/group/inner", InputKind::InputsAndDefaultsRootWide),
        ("packages/group/inner", InputKind::InputsOnlyRootWide),
        ("", InputKind::DefaultFiles),
        ("", InputKind::InputsAndDefaultsRootWide),
    ] {
        let scenario = GeneratedScenario {
            target_package,
            scope_choice: ScopeChoice::TargetOnly,
            input_kind,
            ignores: vec![GeneratedIgnore {
                dir: "",
                state: FileState::TrackedClean,
                rules: vec![IgnoreRule::LogExt],
            }],
            files: vec![
                GeneratedFile {
                    path: "root.txt",
                    state: FileState::Untracked,
                    variant: 1,
                },
                GeneratedFile {
                    path: "root.log",
                    state: FileState::Untracked,
                    variant: 1,
                },
                GeneratedFile {
                    path: "shared/common.ts",
                    state: FileState::TrackedModified,
                    variant: 2,
                },
                GeneratedFile {
                    path: "shared/skip.tmp",
                    state: FileState::TrackedDeleted,
                    variant: 0,
                },
                GeneratedFile {
                    path: "packages/group/inner/package.json",
                    state: FileState::TrackedClean,
                    variant: 0,
                },
                GeneratedFile {
                    path: "packages/group/inner/src/index.ts",
                    state: FileState::Untracked,
                    variant: 3,
                },
            ],
        };
        assert_scenario_invariants(&scenario);
    }
}

#[test]
fn regression_tracked_ignored_file_is_exact_indexed_vs_fresh_boundary() {
    for input_kind in [
        InputKind::DefaultFiles,
        InputKind::InputsAndDefaultsRootWide,
        InputKind::InputsAndDefaultsExplicitSrc,
        InputKind::InputsOnlySrc,
        InputKind::ExactWithExclusions,
    ] {
        let scenario = GeneratedScenario {
            target_package: "packages/a",
            scope_choice: ScopeChoice::TargetOnly,
            input_kind,
            ignores: vec![GeneratedIgnore {
                dir: "packages",
                state: FileState::TrackedClean,
                rules: vec![IgnoreRule::LogExt],
            }],
            files: vec![
                GeneratedFile {
                    path: "packages/a/package.json",
                    state: FileState::TrackedClean,
                    variant: 0,
                },
                GeneratedFile {
                    path: "packages/a/src/keep.log",
                    state: FileState::TrackedClean,
                    variant: 1,
                },
                GeneratedFile {
                    path: "packages/a/debug.log",
                    state: FileState::Untracked,
                    variant: 2,
                },
            ],
        };
        let selection = assert_scenario_invariants(&scenario);

        assert!(
            !selection.scoped_paths.contains("packages/a/debug.log")
                && !selection.full_paths.contains("packages/a/debug.log")
                && !selection.fresh_paths.contains("packages/a/debug.log"),
            "untracked ignored file must be excluded for mode {input_kind:?}"
        );

        match input_kind {
            InputKind::DefaultFiles | InputKind::InputsAndDefaultsRootWide => {
                assert!(
                    selection.scoped_paths.contains("packages/a/src/keep.log")
                        && selection.full_paths.contains("packages/a/src/keep.log"),
                    "indexed default views must retain tracked ignored file for mode \
                     {input_kind:?}"
                );
                assert!(
                    !selection.fresh_paths.contains("packages/a/src/keep.log"),
                    "fresh default walk must exclude tracked ignored file for mode {input_kind:?}"
                );
            }
            InputKind::InputsAndDefaultsExplicitSrc
            | InputKind::InputsOnlySrc
            | InputKind::ExactWithExclusions => {
                assert!(
                    selection.scoped_paths.contains("packages/a/src/keep.log")
                        && selection.full_paths.contains("packages/a/src/keep.log")
                        && selection.fresh_paths.contains("packages/a/src/keep.log"),
                    "explicit src/** selection must include tracked ignored file in all views for \
                     mode {input_kind:?}"
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn real_git_crlf_scoped_full_and_fresh_agree() {
    let (_tmp, root) = test_utils::tmp_dir();
    test_utils::init_repo(&root);

    write_bytes(&root, ".gitattributes", "*.txt text eol=lf\n");
    write_bytes(&root, "packages/.gitignore", "*.log\n");
    write_bytes(&root, "packages/a/src/.gitignore", "!keep.log\n");
    write_bytes(&root, "root.txt", "root line 1\r\nroot line 2\r\n");
    write_bytes(&root, "packages/a/package.json", "{}\n");
    write_bytes(&root, "packages/a/src/clean.txt", "clean\r\nlines\r\n");
    write_bytes(&root, "packages/a/src/deleted.txt", "gone\r\n");
    write_bytes(&root, "packages/ab/package.json", "{}\n");
    test_utils::commit_all(&root);

    // Mutate working tree: delete tracked file, add untracked CRLF &
    // ignored/negated files, and add an out-of-scope untracked sibling.
    root.join_unix_path(unix("packages/a/src/deleted.txt"))
        .remove()
        .unwrap();
    write_bytes(&root, "packages/a/src/untracked.txt", "new\r\ncrlf\r\n");
    write_bytes(&root, "packages/a/src/keep.log", "kept by negation\n");
    write_bytes(&root, "packages/a/debug.log", "ignored log\n");
    write_bytes(&root, "packages/ab/sibling.txt", "sibling\r\n");

    let scm = SCM::new(&root);
    let full_index = scm
        .build_repo_index(16)
        .expect("full repo index on real git repo");
    let mut scoped_index = scm
        .build_tracked_repo_index_eager()
        .expect("tracked repo index on real git repo");
    scm.populate_repo_index_untracked(&mut scoped_index, &[unix("packages/a")])
        .expect("scoped untracked population");
    let fresh_view = DirectoryWalkView::new(&root, Some(&root));

    let pkg = AnchoredSystemPathBuf::try_from("packages/a").unwrap();
    let policy = HashPolicy::new(&root);

    for (label, spec, inputs, include_default) in [
        (
            "default",
            InputSpec::default_files(&root, &pkg),
            vec![],
            false,
        ),
        (
            "root_wide",
            InputSpec::inputs_and_default_files(&root, &pkg, &["../../root.txt"]).unwrap(),
            vec!["../../root.txt"],
            true,
        ),
    ] {
        let scoped_selected = select(&spec, &scoped_index).unwrap();
        let full_selected = select(&spec, &full_index).unwrap();
        let fresh_selected = select(&spec, &fresh_view).unwrap();

        assert_eq!(
            scoped_selected.package_relative_paths(),
            full_selected.package_relative_paths(),
            "{label}: scoped vs full selected files"
        );
        assert_eq!(
            full_selected.package_relative_paths(),
            fresh_selected.package_relative_paths(),
            "{label}: full vs fresh selected files"
        );

        let scoped_hashes: GitHashes = hash(&scoped_selected, &scoped_index, &policy).unwrap();
        let full_hashes: GitHashes = hash(&full_selected, &full_index, &policy).unwrap();
        let fresh_hashes: GitHashes = hash(&fresh_selected, &fresh_view, &policy).unwrap();
        let per_package_git: GitHashes = scm
            .get_package_file_hashes(&root, &pkg, &inputs, include_default, None)
            .unwrap();

        assert_eq!(scoped_hashes, full_hashes, "{label}: scoped vs full hashes");
        assert_eq!(full_hashes, fresh_hashes, "{label}: full vs fresh hashes");
        assert_eq!(
            full_hashes, per_package_git,
            "{label}: full index vs per-package git hashes"
        );
        assert!(
            !full_hashes.contains_key(&unix("src/deleted.txt")),
            "{label}: deleted tracked file excluded"
        );
        assert!(
            !full_hashes.contains_key(&unix("debug.log")),
            "{label}: ignored file excluded"
        );
        assert!(
            full_hashes.contains_key(&unix("src/keep.log")),
            "{label}: negated file included"
        );
        assert!(
            full_hashes.contains_key(&unix("src/untracked.txt")),
            "{label}: untracked CRLF file included"
        );
    }
}
