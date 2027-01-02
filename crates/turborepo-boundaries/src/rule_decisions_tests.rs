use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use miette::SourceSpan;
use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPathBuf};
use turborepo_repository::{
    external_resolution::{ExternalDeclaration, PackageExternalDeclarations},
    package_graph::{PackageGraphNodeKind, PackageName, PackageNode},
    relationships::DependencyKind,
    task_contracts::ScopeTaskContract,
};
use turborepo_spanned::Spanned;
use turborepo_trace_core::Span;

use crate::{
    BoundariesChecker, BoundariesConfig, BoundariesContext, BoundariesDiagnostic,
    PackageGraphProvider, PackageScope, Permissions, Rule, TurboJsonProvider,
    imports::{AmbientModules, DependencyLocations, PackageResolver, check_import},
    newline_offsets,
    tags::{ProcessedRulesMap, check_package_tags},
};

const DEFAULT_CASES: u32 = 64;
const EXTENDED_CASES: u32 = 512;

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

fn test_repo_root() -> AbsoluteSystemPathBuf {
    #[cfg(unix)]
    {
        AbsoluteSystemPathBuf::new("/tmp/boundaries-rule-decisions").unwrap()
    }
    #[cfg(windows)]
    {
        AbsoluteSystemPathBuf::new("C:\\tmp\\boundaries-rule-decisions").unwrap()
    }
}

fn make_permissions(allow: Option<Vec<&str>>, deny: Option<Vec<&str>>) -> Permissions {
    Permissions {
        allow: allow
            .map(|items| Spanned::new(items.into_iter().map(|s| Spanned::new(s.into())).collect())),
        deny: deny
            .map(|items| Spanned::new(items.into_iter().map(|s| Spanned::new(s.into())).collect())),
    }
}

#[derive(Debug, Clone)]
struct RelativeImportCase {
    package_dir: Vec<String>,
    file_subdirs: Vec<String>,
    import: String,
    span_start: u32,
    span_len: u32,
    stmt_start: u32,
}

fn relative_import_case_strategy() -> impl Strategy<Value = RelativeImportCase> {
    let package_dirs = prop_oneof![
        Just(vec!["apps".into(), "web".into()]),
        Just(vec!["apps".into(), "web-extra".into()]),
        Just(vec!["packages".into(), "a".into()]),
        Just(vec!["packages".into(), "ab".into()]),
        Just(vec!["packages".into(), "nested".into(), "pkg".into()]),
    ];

    let subdir_vocab = prop_oneof![
        Just("src".to_string()),
        Just("components".to_string()),
        Just("utils".to_string()),
        Just(".svelte-kit".to_string()),
    ];
    let file_subdirs = prop::collection::vec(subdir_vocab, 0..=3);

    let segment_vocab = prop_oneof![
        3 => Just("..".to_string()),
        2 => Just(".".to_string()),
        2 => Just("src".to_string()),
        2 => Just("web".to_string()),
        2 => Just("web-extra".to_string()),
        2 => Just("a".to_string()),
        2 => Just("ab".to_string()),
        2 => Just("docs".to_string()),
        2 => Just("node_modules".to_string()),
        2 => Just("helper.ts".to_string()),
    ];

    let prefix = prop_oneof![
        Just(".".to_string()),
        Just("./".to_string()),
        Just("../".to_string())
    ];

    (
        package_dirs,
        file_subdirs,
        prefix,
        prop::collection::vec(segment_vocab, 0..=5),
        0u32..32,
        1u32..24,
        0u32..8,
    )
        .prop_map(
            |(package_dir, file_subdirs, prefix, segs, stmt_start, span_len, gap)| {
                let import = if prefix == "." {
                    if segs.is_empty() {
                        ".".to_string()
                    } else {
                        format!("./{}", segs.join("/"))
                    }
                } else if segs.is_empty() {
                    prefix.trim_end_matches('/').to_string()
                } else {
                    format!("{prefix}{}", segs.join("/"))
                };
                let span_start = stmt_start + gap;
                RelativeImportCase {
                    package_dir,
                    file_subdirs,
                    import,
                    span_start,
                    span_len,
                    stmt_start,
                }
            },
        )
}

#[derive(Debug, PartialEq, Eq)]
enum RelativeImportDecision {
    Allowed,
    LeavesPackage { resolved_unix: String },
}

fn oracle_relative_import_decision(
    repo_prefix: &[String],
    case: &RelativeImportCase,
) -> RelativeImportDecision {
    let mut pkg_segments = repo_prefix.to_vec();
    pkg_segments.extend(case.package_dir.iter().cloned());

    let mut stack = pkg_segments.clone();
    stack.extend(case.file_subdirs.iter().cloned());

    for seg in case.import.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other.to_string()),
        }
    }

    if stack == pkg_segments
        || stack.iter().any(|s| s == "node_modules")
        || (stack.len() > pkg_segments.len() && stack[..pkg_segments.len()] == pkg_segments[..])
    {
        return RelativeImportDecision::Allowed;
    }

    let common = pkg_segments
        .iter()
        .zip(stack.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut rel = vec![".."; pkg_segments.len() - common];
    for seg in &stack[common..] {
        rel.push(seg.as_str());
    }
    RelativeImportDecision::LeavesPackage {
        resolved_unix: rel.join("/"),
    }
}

fn check_relative_import_case(
    repo_root: &AbsoluteSystemPath,
    repo_prefix: &[String],
    resolver: &PackageResolver<'_>,
    case: &RelativeImportCase,
) -> Result<(), TestCaseError> {
    let pkg_refs: Vec<&str> = case.package_dir.iter().map(String::as_str).collect();
    let package_root = repo_root.join_components(&pkg_refs);
    let mut file_parts: Vec<&str> = case.file_subdirs.iter().map(String::as_str).collect();
    file_parts.push("index.ts");
    let file_path = package_root.join_components(&file_parts);
    let package_name = PackageName::from("target-pkg");

    let empty_content: Arc<str> = Arc::from("");
    let newlines = newline_offsets(&empty_content);
    let ignored = crate::IgnoredComments::new(&[], &empty_content, &newlines);
    let internal_deps = HashSet::new();
    let implicit_deps = HashMap::new();
    let global_implicit_deps = HashMap::new();
    let workspace_packages = HashSet::new();
    let ambient = AmbientModules::default();
    let decls: Vec<ExternalDeclaration> = Vec::new();
    let dep_locations = DependencyLocations {
        package: package_name.as_str(),
        workspace_packages: &workspace_packages,
        ambient_modules: &ambient,
        internal_dependencies: &internal_deps,
        external_declarations: PackageExternalDeclarations::new(&decls, package_name.as_str()),
        implicit_dependencies: &implicit_deps,
        global_implicit_dependencies: &global_implicit_deps,
    };

    let span = Span::new(case.span_start, case.span_start + case.span_len);
    let statement_span = Span::new(case.stmt_start, case.span_start + case.span_len + 1);

    let mut diagnostics = Vec::new();
    let mut warnings = Vec::new();
    check_import(
        &ignored,
        &newlines,
        &mut diagnostics,
        &mut warnings,
        &package_name,
        &package_root,
        &case.import,
        false,
        &span,
        &statement_span,
        &file_path,
        &empty_content,
        dep_locations,
        resolver,
    )
    .expect("relative import check should succeed");

    prop_assert!(warnings.is_empty());

    let expected = oracle_relative_import_decision(repo_prefix, case);
    match expected {
        RelativeImportDecision::Allowed => {
            prop_assert!(
                diagnostics.is_empty(),
                "expected allowed for {:?}, got {:?}",
                case,
                diagnostics
            );
        }
        RelativeImportDecision::LeavesPackage { resolved_unix } => {
            prop_assert_eq!(diagnostics.len(), 1, "case={:?}", case);
            match &diagnostics[0] {
                BoundariesDiagnostic::ImportLeavesPackage {
                    path,
                    import,
                    resolved_import_path,
                    package_name: diag_pkg,
                    span: diag_span,
                    statement_span: diag_stmt_span,
                    ..
                } => {
                    prop_assert_eq!(path, &file_path);
                    prop_assert_eq!(import, &case.import);
                    prop_assert_eq!(
                        resolved_import_path.replace('\\', "/"),
                        resolved_unix,
                        "case={:?}",
                        case
                    );
                    prop_assert_eq!(diag_pkg, &package_name);
                    prop_assert_eq!(
                        *diag_span,
                        SourceSpan::new((case.span_start as usize).into(), case.span_len as usize)
                    );
                    prop_assert_eq!(
                        *diag_stmt_span,
                        SourceSpan::new(
                            (case.stmt_start as usize).into(),
                            (statement_span.end - statement_span.start) as usize,
                        )
                    );
                }
                other => prop_assert!(false, "expected ImportLeavesPackage, got {other:?}"),
            }
        }
    }
    Ok(())
}

fn run_relative_import_property(cases: u32) {
    let repo_root = test_repo_root();
    let repo_prefix: Vec<String> = repo_root
        .components()
        .filter_map(|c| match c {
            camino::Utf8Component::Normal(s) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    let resolver = PackageResolver::new(None, &|_| false);

    proptest!(proptest_config(cases), |(case in relative_import_case_strategy())| {
        check_relative_import_case(&repo_root, &repo_prefix, &resolver, &case)?;
    });
}

#[test]
fn proptest_relative_import_boundary_decisions() {
    run_relative_import_property(DEFAULT_CASES);
}

#[test]
#[ignore = "extended relative import exploration; run with --ignored"]
fn extended_relative_import_boundary_decisions() {
    run_relative_import_property(EXTENDED_CASES);
}

const PKG_NAMES: [&str; 10] = [
    "app",
    "lib",
    "ship",
    "@scope/ui",
    "@scope/utils",
    "@types/ship",
    "@types/bun",
    "@types/vscode",
    "bunny",
    "vscode-languageclient",
];

#[derive(Debug, Clone)]
enum ExternalSpec {
    Direct(String),
    NpmAlias { alias: String, target: String },
}

#[derive(Debug, Clone)]
struct PackageImportCase {
    current_package: String,
    import: String,
    is_type_only: bool,
    internal_deps: BTreeSet<String>,
    external_specs: Vec<(u8, ExternalSpec)>,
    implicit_deps: BTreeSet<String>,
    global_implicit_deps: BTreeSet<String>,
    workspace_packages: BTreeSet<String>,
    ambient_patterns: Vec<String>,
}

fn package_import_case_strategy() -> impl Strategy<Value = PackageImportCase> {
    let current_package = prop_oneof![
        Just("app".to_string()),
        Just("@scope/ui".to_string()),
        Just("javascript:app".to_string()),
        Just("javascript:@scope/ui".to_string()),
    ];

    let import_specifier = prop_oneof![
        Just("app".to_string()),
        Just("lib".to_string()),
        Just("lib/sub".to_string()),
        Just("lib/deep/path".to_string()),
        Just("ship".to_string()),
        Just("ship/types".to_string()),
        Just("@scope/ui".to_string()),
        Just("@scope/ui/button".to_string()),
        Just("@scope/utils".to_string()),
        Just("@scope/utils/a/b".to_string()),
        Just("@types/ship".to_string()),
        Just("@types/ship/sub".to_string()),
        Just("@types/bun".to_string()),
        Just("@types/vscode".to_string()),
        Just("bun".to_string()),
        Just("bun:test".to_string()),
        Just("bun:sqlite".to_string()),
        Just("vscode".to_string()),
        Just("fs".to_string()),
        Just("node:path".to_string()),
        Just("bunny".to_string()),
        Just("bun-framework".to_string()),
        Just("vscode-languageclient".to_string()),
        Just("!".to_string()),
        Just("@/utils/helper".to_string()),
        Just("@scope".to_string()),
        Just("UpperPkg".to_string()),
        Just("#internal".to_string()),
        Just("/abs/path".to_string()),
        Just("remote/Card".to_string()),
        Just("remote/Other".to_string()),
    ];

    let pkg_name_vocab = prop::sample::select(PKG_NAMES.as_slice()).prop_map(str::to_string);
    let pkg_subset = prop::collection::btree_set(pkg_name_vocab.clone(), 0..=4);

    let external_spec = prop_oneof![
        pkg_name_vocab.clone().prop_map(ExternalSpec::Direct),
        (
            prop_oneof![Just("lib".to_string()), Just("@scope/utils".to_string())],
            prop_oneof![Just("ship".to_string()), Just("@scope/ui".to_string())],
        )
            .prop_map(|(alias, target)| ExternalSpec::NpmAlias { alias, target }),
    ];

    let ambient_pattern_vocab = prop_oneof![
        Just("remote/*".to_string()),
        Just("remote/*Card".to_string()),
        Just("remote/Card".to_string()),
        Just("lib".to_string()),
        Just("lib/*".to_string()),
        Just("*".to_string()),
        Just("a*b*c".to_string()),
    ];

    (
        current_package,
        import_specifier,
        any::<bool>(),
        pkg_subset.clone(),
        prop::collection::vec((0u8..4, external_spec), 0..=4),
        pkg_subset.clone(),
        pkg_subset.clone(),
        pkg_subset,
        prop::collection::vec(ambient_pattern_vocab, 0..=3),
    )
        .prop_map(
            |(
                current_package,
                import,
                is_type_only,
                internal_deps,
                external_specs,
                implicit_deps,
                global_implicit_deps,
                workspace_packages,
                ambient_patterns,
            )| PackageImportCase {
                current_package,
                import,
                is_type_only,
                internal_deps,
                external_specs,
                implicit_deps,
                global_implicit_deps,
                workspace_packages,
                ambient_patterns,
            },
        )
}

#[derive(Debug, PartialEq, Eq)]
enum PackageImportDecision {
    Allowed,
    NotTypeOnly { import: String },
    PackageNotFound { name: String },
}

fn oracle_valid_npm_segment(seg: &str) -> bool {
    let mut bytes = seg.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    matches!(first, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'~')
        && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'))
}

fn oracle_extract_valid_package_name(specifier: &str) -> Option<&str> {
    if specifier.starts_with('.') {
        return None;
    }
    let pkg = if let Some(rest) = specifier.strip_prefix('@') {
        let slash = rest.find('/')?;
        let after_scope = &rest[slash + 1..];
        let name_end = after_scope.find('/').unwrap_or(after_scope.len());
        let scope = &rest[..slash];
        let name = &after_scope[..name_end];
        if !(oracle_valid_npm_segment(scope) && oracle_valid_npm_segment(name)) {
            return None;
        }
        &specifier[..1 + slash + 1 + name_end]
    } else {
        let end = specifier.find('/').unwrap_or(specifier.len());
        let name = &specifier[..end];
        if !oracle_valid_npm_segment(name) {
            return None;
        }
        name
    };
    Some(pkg)
}

fn oracle_matches_ambient(patterns: &[String], specifier: &str) -> bool {
    patterns.iter().any(|pattern| {
        if pattern == "*" {
            return false;
        }
        let stars: Vec<usize> = pattern.match_indices('*').map(|(i, _)| i).collect();
        match stars.as_slice() {
            [] => pattern == specifier,
            [star] => {
                let prefix = &pattern[..*star];
                let suffix = &pattern[*star + 1..];
                specifier.len() >= prefix.len() + suffix.len()
                    && specifier.starts_with(prefix)
                    && specifier.ends_with(suffix)
            }
            _ => false,
        }
    })
}

fn oracle_package_import_decision(case: &PackageImportCase) -> PackageImportDecision {
    let Some(pkg) = oracle_extract_valid_package_name(&case.import) else {
        return PackageImportDecision::Allowed;
    };

    if pkg.starts_with("@types/") && !case.is_type_only {
        return PackageImportDecision::NotTypeOnly {
            import: case.import.clone(),
        };
    }

    let current_manifest = case
        .current_package
        .strip_prefix("javascript:")
        .unwrap_or(&case.current_package);

    let mut declared: BTreeSet<&str> = BTreeSet::new();
    declared.insert(current_manifest);
    for d in &case.internal_deps {
        declared.insert(d.as_str());
    }
    for (_, spec) in &case.external_specs {
        match spec {
            ExternalSpec::Direct(name) => {
                declared.insert(name.as_str());
            }
            ExternalSpec::NpmAlias { alias, target } => {
                declared.insert(alias.as_str());
                declared.insert(target.as_str());
            }
        }
    }
    for d in &case.implicit_deps {
        declared.insert(d.as_str());
    }
    for d in &case.global_implicit_deps {
        declared.insert(d.as_str());
    }

    if declared.contains(pkg) {
        return PackageImportDecision::Allowed;
    }

    let is_runtime_builtin = case.import == "bun"
        || case.import.starts_with("bun:")
        || case.import == "vscode"
        || case.import == "fs"
        || case.import == "node:path";
    if is_runtime_builtin {
        return PackageImportDecision::Allowed;
    }

    let types_pkg = format!("@types/{pkg}");
    if declared.contains(types_pkg.as_str()) {
        return if case.is_type_only {
            PackageImportDecision::Allowed
        } else {
            PackageImportDecision::NotTypeOnly {
                import: case.import.clone(),
            }
        };
    }

    if !case.workspace_packages.contains(pkg)
        && oracle_matches_ambient(&case.ambient_patterns, &case.import)
    {
        return PackageImportDecision::Allowed;
    }

    PackageImportDecision::PackageNotFound {
        name: pkg.to_string(),
    }
}

fn check_package_import_case(
    package_root: &AbsoluteSystemPath,
    file_path: &AbsoluteSystemPath,
    resolver: &PackageResolver<'_>,
    case: &PackageImportCase,
) -> Result<(), TestCaseError> {
    let current_manifest = case
        .current_package
        .strip_prefix("javascript:")
        .unwrap_or(&case.current_package);

    let external_declarations: Vec<ExternalDeclaration> = case
        .external_specs
        .iter()
        .map(|(kind, spec)| {
            let dep_kind = match kind % 4 {
                0 => DependencyKind::Production,
                1 => DependencyKind::Development,
                2 => DependencyKind::Optional,
                _ => DependencyKind::Peer { optional: false },
            };
            match spec {
                ExternalSpec::Direct(name) => ExternalDeclaration::new(
                    current_manifest,
                    name.as_str(),
                    name.as_str(),
                    "^1.0.0",
                    dep_kind,
                ),
                ExternalSpec::NpmAlias { alias, target } => ExternalDeclaration::new(
                    current_manifest,
                    alias.as_str(),
                    target.as_str(),
                    format!("npm:{target}@^1"),
                    dep_kind,
                ),
            }
        })
        .collect();

    let mut ambient = AmbientModules::default();
    if !case.ambient_patterns.is_empty() {
        let dts: String = case
            .ambient_patterns
            .iter()
            .map(|p| format!("declare module \"{p}\";\n"))
            .collect();
        ambient.collect_from(&dts);
    }

    let internal_deps: HashSet<&str> = case.internal_deps.iter().map(String::as_str).collect();
    let implicit_deps: HashMap<String, Spanned<()>> = case
        .implicit_deps
        .iter()
        .map(|name| (name.clone(), Spanned::new(())))
        .collect();
    let global_implicit_deps: HashMap<String, Spanned<()>> = case
        .global_implicit_deps
        .iter()
        .map(|name| (name.clone(), Spanned::new(())))
        .collect();
    let workspace_packages: HashSet<PackageName> = case
        .workspace_packages
        .iter()
        .map(|name| PackageName::from(name.as_str()))
        .collect();

    let dep_locations = DependencyLocations {
        package: current_manifest,
        workspace_packages: &workspace_packages,
        ambient_modules: &ambient,
        internal_dependencies: &internal_deps,
        external_declarations: PackageExternalDeclarations::new(
            &external_declarations,
            current_manifest,
        ),
        implicit_dependencies: &implicit_deps,
        global_implicit_dependencies: &global_implicit_deps,
    };

    let empty_content: Arc<str> = Arc::from("");
    let newlines = newline_offsets(&empty_content);
    let ignored = crate::IgnoredComments::new(&[], &empty_content, &newlines);
    let span = Span::new(10, 20);
    let stmt_span = Span::new(0, 25);
    let package_name = PackageName::from(case.current_package.as_str());

    let mut diagnostics = Vec::new();
    let mut warnings = Vec::new();
    check_import(
        &ignored,
        &newlines,
        &mut diagnostics,
        &mut warnings,
        &package_name,
        package_root,
        &case.import,
        case.is_type_only,
        &span,
        &stmt_span,
        file_path,
        &empty_content,
        dep_locations,
        resolver,
    )
    .expect("package import check should succeed");

    let actual = match diagnostics.as_slice() {
        [] => PackageImportDecision::Allowed,
        [BoundariesDiagnostic::NotTypeOnlyImport { import, .. }] => {
            PackageImportDecision::NotTypeOnly {
                import: import.clone(),
            }
        }
        [BoundariesDiagnostic::PackageNotFound { name, .. }] => {
            PackageImportDecision::PackageNotFound { name: name.clone() }
        }
        other => {
            prop_assert!(false, "unexpected diagnostics {:?} for {:?}", other, case);
            unreachable!()
        }
    };

    let expected = oracle_package_import_decision(case);
    prop_assert_eq!(actual, expected, "case={:?}", case);
    Ok(())
}

fn run_package_import_property(cases: u32) {
    let tmp = tempfile::tempdir().unwrap();
    let package_root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
    let file_path = package_root.join_component("index.ts");
    let resolver = PackageResolver::new(None, &|_| false);

    proptest!(proptest_config(cases), |(case in package_import_case_strategy())| {
        check_package_import_case(package_root, &file_path, &resolver, &case)?;
    });
}

#[test]
fn proptest_package_and_workspace_import_decisions() {
    run_package_import_property(DEFAULT_CASES);
}

#[test]
#[ignore = "extended package import exploration; run with --ignored"]
fn extended_package_and_workspace_import_decisions() {
    run_package_import_property(EXTENDED_CASES);
}

const WORKSPACE_NAMES: [&str; 6] = [
    "app",
    "@vercel/web",
    "javascript:lib",
    "javascript:@vercel/ui",
    "shared",
    "rust:core",
];

const TAG_NAMES: [&str; 4] = ["web", "types", "unsafe", "internal"];

#[derive(Debug, Clone)]
struct GeneratedPermissions {
    allow: Option<Vec<String>>,
    deny: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct GeneratedRule {
    dependencies: Option<GeneratedPermissions>,
    dependents: Option<GeneratedPermissions>,
}

#[derive(Debug, Clone)]
struct GeneratedPackage {
    name: String,
    tags: Option<Vec<String>>,
    package_boundaries: Option<(GeneratedRule, bool)>,
}

#[derive(Debug, Clone)]
struct TagWorld {
    packages: Vec<GeneratedPackage>,
    edges: Vec<(usize, usize)>,
    root_rules: BTreeMap<String, GeneratedRule>,
}

fn permission_item_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => prop::sample::select(TAG_NAMES.as_slice()).prop_map(str::to_string),
        1 => Just("app".to_string()),
        1 => Just("@vercel/web".to_string()),
        1 => Just("lib".to_string()),
        1 => Just("javascript:lib".to_string()),
        1 => Just("@vercel/ui".to_string()),
        1 => Just("shared".to_string()),
        1 => Just("rust:core".to_string()),
    ]
}

fn generated_permissions_strategy() -> impl Strategy<Value = GeneratedPermissions> {
    let list_opt = prop_oneof![
        2 => Just(None),
        1 => Just(Some(Vec::new())),
        3 => prop::collection::vec(permission_item_strategy(), 1..=3).prop_map(Some),
    ];
    (list_opt.clone(), list_opt).prop_map(|(allow, deny)| GeneratedPermissions { allow, deny })
}

fn generated_rule_strategy() -> impl Strategy<Value = GeneratedRule> {
    (
        prop::option::of(generated_permissions_strategy()),
        prop::option::of(generated_permissions_strategy()),
    )
        .prop_map(|(dependencies, dependents)| GeneratedRule {
            dependencies,
            dependents,
        })
}

fn tag_world_strategy() -> impl Strategy<Value = TagWorld> {
    let pkg_tags = prop_oneof![
        1 => Just(None),
        1 => Just(Some(Vec::new())),
        3 => prop::collection::vec(
            prop::sample::select(TAG_NAMES.as_slice()).prop_map(str::to_string),
            1..=3,
        )
        .prop_map(Some),
    ];

    let rule_key = prop_oneof![
        4 => prop::sample::select(TAG_NAMES.as_slice()).prop_map(str::to_string),
        1 => Just("app".to_string()),
        1 => Just("lib".to_string()),
        1 => Just("@vercel/web".to_string()),
    ];

    (2usize..=6).prop_flat_map(move |n| {
        let packages = (0..n)
            .map(|i| {
                let name = WORKSPACE_NAMES[i].to_string();
                (
                    pkg_tags.clone(),
                    prop::option::of((generated_rule_strategy(), any::<bool>())),
                )
                    .prop_map(move |(tags, package_boundaries)| GeneratedPackage {
                        name: name.clone(),
                        tags,
                        package_boundaries,
                    })
            })
            .collect::<Vec<_>>();

        let edges = prop::collection::vec((0..n, 0..n), 0..=n * 2).prop_map(|pairs| {
            pairs
                .into_iter()
                .filter(|(u, v)| u != v)
                .collect::<Vec<_>>()
        });

        let root_rules =
            prop::collection::btree_map(rule_key.clone(), generated_rule_strategy(), 0..=4);

        (packages, edges, root_rules).prop_map(|(packages, edges, root_rules)| TagWorld {
            packages,
            edges,
            root_rules,
        })
    })
}

fn reachable(n: usize, adj: &[Vec<usize>], start: usize) -> Vec<usize> {
    let mut visited = vec![false; n];
    visited[start] = true;
    let mut stack = vec![start];
    let mut out = Vec::new();
    while let Some(u) = stack.pop() {
        for &v in &adj[u] {
            if !visited[v] {
                visited[v] = true;
                out.push(v);
                stack.push(v);
            }
        }
    }
    out.sort_unstable();
    out
}

struct TransitiveGraph {
    packages: Vec<(PackageName, AnchoredSystemPathBuf)>,
    contract: ScopeTaskContract,
    direct_deps: HashMap<PackageName, HashSet<PackageName>>,
    transitive_deps: HashMap<PackageName, Vec<PackageName>>,
    transitive_ancs: HashMap<PackageName, Vec<PackageName>>,
    cycles: Vec<Vec<PackageName>>,
}

impl TransitiveGraph {
    fn from_edges(names: &[String], edges: &[(usize, usize)]) -> Self {
        let n = names.len();
        let mut fwd = vec![Vec::new(); n];
        let mut rev = vec![Vec::new(); n];
        let mut direct_deps: HashMap<PackageName, HashSet<PackageName>> = HashMap::new();
        for &(u, v) in edges {
            if u != v {
                fwd[u].push(v);
                rev[v].push(u);
                direct_deps
                    .entry(PackageName::from(names[u].as_str()))
                    .or_default()
                    .insert(PackageName::from(names[v].as_str()));
            }
        }

        let pkg_names: Vec<PackageName> = names
            .iter()
            .map(|name| PackageName::from(name.as_str()))
            .collect();
        let packages = pkg_names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                (
                    name.clone(),
                    AnchoredSystemPathBuf::try_from(format!("packages/p{i}")).unwrap(),
                )
            })
            .collect();

        let mut transitive_deps = HashMap::new();
        let mut transitive_ancs = HashMap::new();
        for i in 0..n {
            let deps = reachable(n, &fwd, i)
                .into_iter()
                .map(|j| pkg_names[j].clone())
                .collect();
            let ancs = reachable(n, &rev, i)
                .into_iter()
                .map(|j| pkg_names[j].clone())
                .collect();
            transitive_deps.insert(pkg_names[i].clone(), deps);
            transitive_ancs.insert(pkg_names[i].clone(), ancs);
        }

        Self {
            packages,
            contract: ScopeTaskContract::javascript(),
            direct_deps,
            transitive_deps,
            transitive_ancs,
            cycles: Vec::new(),
        }
    }
}

impl PackageGraphProvider for TransitiveGraph {
    fn javascript_name<'a>(&'a self, name: &'a PackageName) -> &'a str {
        name.as_str()
            .strip_prefix("javascript:")
            .unwrap_or(name.as_str())
    }

    fn package_scopes(&self) -> Box<dyn Iterator<Item = PackageScope<'_>> + '_> {
        Box::new(self.packages.iter().map(|(name, directory)| PackageScope {
            name: name.clone(),
            name_source: None,
            directory,
            kind: PackageGraphNodeKind::Package,
            task_contract: &self.contract,
        }))
    }

    fn immediate_dependencies(&self, package: &PackageName) -> Option<HashSet<PackageName>> {
        self.direct_deps.get(package).cloned()
    }

    fn dependencies(&self, package: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_> {
        Box::new(
            self.transitive_deps
                .get(package)
                .into_iter()
                .flatten()
                .cloned(),
        )
    }

    fn ancestors(&self, package: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_> {
        Box::new(
            self.transitive_ancs
                .get(package)
                .into_iter()
                .flatten()
                .cloned(),
        )
    }

    fn find_cycles(&self) -> Vec<Vec<PackageName>> {
        self.cycles.clone()
    }
}

#[derive(Default)]
struct MapTurboJson {
    configs: HashMap<PackageName, BoundariesConfig>,
    tags: HashMap<PackageName, Spanned<Vec<Spanned<String>>>>,
    implicit_deps: HashMap<PackageName, HashMap<String, Spanned<()>>>,
}

impl TurboJsonProvider for MapTurboJson {
    fn has_turbo_json(&self, pkg: &PackageName) -> bool {
        self.configs.contains_key(pkg)
            || self.tags.contains_key(pkg)
            || self.implicit_deps.contains_key(pkg)
    }

    fn boundaries_config(&self, pkg: &PackageName) -> Option<&BoundariesConfig> {
        self.configs.get(pkg)
    }

    fn package_tags(&self, pkg: &PackageName) -> Option<&Spanned<Vec<Spanned<String>>>> {
        self.tags.get(pkg)
    }

    fn implicit_dependencies(&self, pkg: &PackageName) -> HashMap<String, Spanned<()>> {
        self.implicit_deps.get(pkg).cloned().unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TagDecision {
    PackageBoundariesHasTags,
    TagSharesPackageName {
        tag: String,
        package: String,
    },
    DeniedTag {
        source: String,
        target: String,
        tag: String,
    },
    NoTagInAllowlist {
        source: String,
        target: String,
    },
}

fn manifest_name(name: &str) -> &str {
    name.strip_prefix("javascript:").unwrap_or(name)
}

fn oracle_validate_relation(
    source: &str,
    target: &GeneratedPackage,
    perms: &GeneratedPermissions,
) -> Option<TagDecision> {
    let target_names: Vec<&str> = {
        let m = manifest_name(&target.name);
        if m == target.name {
            vec![target.name.as_str()]
        } else {
            vec![target.name.as_str(), m]
        }
    };

    if let Some(deny) = &perms.deny
        && let Some(matched) = target_names.iter().find(|n| deny.iter().any(|d| d == *n))
    {
        return Some(TagDecision::DeniedTag {
            source: source.to_string(),
            target: target.name.clone(),
            tag: (*matched).to_string(),
        });
    }

    let mut allowed = match &perms.allow {
        None => true,
        Some(allow) => target_names.iter().any(|n| allow.iter().any(|a| a == *n)),
    };

    if let Some(tags) = &target.tags {
        for tag in tags {
            if let Some(allow) = &perms.allow
                && allow.iter().any(|a| a == tag)
            {
                allowed = true;
            }
            if let Some(deny) = &perms.deny
                && deny.iter().any(|d| d == tag)
            {
                return Some(TagDecision::DeniedTag {
                    source: source.to_string(),
                    target: target.name.clone(),
                    tag: tag.clone(),
                });
            }
        }
    }

    if !allowed {
        return Some(TagDecision::NoTagInAllowlist {
            source: source.to_string(),
            target: target.name.clone(),
        });
    }

    None
}

fn oracle_package_tag_decisions(world: &TagWorld, idx: usize) -> Vec<TagDecision> {
    let n = world.packages.len();
    let mut fwd = vec![Vec::new(); n];
    let mut rev = vec![Vec::new(); n];
    for &(u, v) in &world.edges {
        if u != v {
            fwd[u].push(v);
            rev[v].push(u);
        }
    }
    let deps = reachable(n, &fwd, idx);
    let ancs = reachable(n, &rev, idx);
    let pkg = &world.packages[idx];
    let mut out = Vec::new();

    if let Some((rule, has_tags_key)) = &pkg.package_boundaries {
        if *has_tags_key {
            out.push(TagDecision::PackageBoundariesHasTags);
        }
        if let Some(dep_perms) = &rule.dependencies {
            for &d in &deps {
                if let Some(decision) =
                    oracle_validate_relation(&pkg.name, &world.packages[d], dep_perms)
                {
                    out.push(decision);
                }
            }
        }
        if let Some(anc_perms) = &rule.dependents {
            for &a in &ancs {
                if let Some(decision) =
                    oracle_validate_relation(&pkg.name, &world.packages[a], anc_perms)
                {
                    out.push(decision);
                }
            }
        }
    }

    let pkg_names: Vec<&str> = {
        let m = manifest_name(&pkg.name);
        if m == pkg.name {
            vec![pkg.name.as_str()]
        } else {
            vec![pkg.name.as_str(), m]
        }
    };
    if let Some(colliding) = pkg_names
        .iter()
        .find(|name| world.root_rules.contains_key(**name))
    {
        out.push(TagDecision::TagSharesPackageName {
            tag: (*colliding).to_string(),
            package: pkg.name.clone(),
        });
    }

    if let Some(tags) = &pkg.tags {
        for tag in tags {
            if let Some(rule) = world.root_rules.get(tag) {
                if let Some(dep_perms) = &rule.dependencies {
                    for &d in &deps {
                        if let Some(decision) =
                            oracle_validate_relation(&pkg.name, &world.packages[d], dep_perms)
                        {
                            out.push(decision);
                        }
                    }
                }
                if let Some(anc_perms) = &rule.dependents {
                    for &a in &ancs {
                        if let Some(decision) =
                            oracle_validate_relation(&pkg.name, &world.packages[a], anc_perms)
                        {
                            out.push(decision);
                        }
                    }
                }
            }
        }
    }

    out.sort();
    out
}

fn to_permissions(perms: &GeneratedPermissions) -> Permissions {
    Permissions {
        allow: perms
            .allow
            .as_ref()
            .map(|items| Spanned::new(items.iter().cloned().map(Spanned::new).collect())),
        deny: perms
            .deny
            .as_ref()
            .map(|items| Spanned::new(items.iter().cloned().map(Spanned::new).collect())),
    }
}

fn check_tag_world(world: &TagWorld) -> Result<(), TestCaseError> {
    let names: Vec<String> = world.packages.iter().map(|p| p.name.clone()).collect();
    let graph = TransitiveGraph::from_edges(&names, &world.edges);

    let mut turbo_json = MapTurboJson::default();
    for pkg in &world.packages {
        let pkg_name = PackageName::from(pkg.name.as_str());
        if let Some(tags) = &pkg.tags {
            turbo_json.tags.insert(
                pkg_name.clone(),
                Spanned::new(tags.iter().cloned().map(Spanned::new).collect()),
            );
        }
        if let Some((rule, has_tags_key)) = &pkg.package_boundaries {
            turbo_json.configs.insert(
                pkg_name,
                BoundariesConfig {
                    tags: has_tags_key.then(|| Spanned::new(Default::default())),
                    dependencies: rule
                        .dependencies
                        .as_ref()
                        .map(|p| Spanned::new(to_permissions(p))),
                    dependents: rule
                        .dependents
                        .as_ref()
                        .map(|p| Spanned::new(to_permissions(p))),
                    implicit_dependencies: None,
                },
            );
        }
    }

    let rules_map: ProcessedRulesMap = world
        .root_rules
        .iter()
        .map(|(tag, rule)| {
            let raw = Spanned::new(Rule {
                dependencies: rule
                    .dependencies
                    .as_ref()
                    .map(|p| Spanned::new(to_permissions(p))),
                dependents: rule
                    .dependents
                    .as_ref()
                    .map(|p| Spanned::new(to_permissions(p))),
            });
            (tag.clone(), raw.into())
        })
        .collect();

    let repo_root = test_repo_root();
    let filtered = HashSet::new();
    let ctx = BoundariesContext {
        repo_root: &repo_root,
        pkg_dep_graph: &graph,
        turbo_json_provider: &turbo_json,
        root_boundaries_config: None,
        filtered_pkgs: &filtered,
    };

    for (idx, pkg) in world.packages.iter().enumerate() {
        let pkg_name = PackageName::from(pkg.name.as_str());
        let current_tags = turbo_json.package_tags(&pkg_name);
        let diagnostics = check_package_tags(
            &ctx,
            PackageNode::Workspace(pkg_name),
            None,
            current_tags,
            Some(&rules_map),
        )
        .expect("check_package_tags should succeed");

        let mut actual: Vec<TagDecision> = diagnostics
            .into_iter()
            .map(|d| match d {
                BoundariesDiagnostic::PackageBoundariesHasTags { .. } => {
                    TagDecision::PackageBoundariesHasTags
                }
                BoundariesDiagnostic::TagSharesPackageName { tag, package, .. } => {
                    TagDecision::TagSharesPackageName { tag, package }
                }
                BoundariesDiagnostic::DeniedTag {
                    source_package_name,
                    package_name,
                    tag,
                    ..
                } => TagDecision::DeniedTag {
                    source: source_package_name.to_string(),
                    target: package_name.to_string(),
                    tag,
                },
                BoundariesDiagnostic::NoTagInAllowlist {
                    source_package_name,
                    package_name,
                    ..
                } => TagDecision::NoTagInAllowlist {
                    source: source_package_name.to_string(),
                    target: package_name.to_string(),
                },
                other => panic!("unexpected diagnostic variant from check_package_tags: {other:?}"),
            })
            .collect();
        actual.sort();

        let expected = oracle_package_tag_decisions(world, idx);
        prop_assert_eq!(actual, expected, "pkg={} world={:?}", pkg.name, world);
    }

    Ok(())
}

fn run_tag_world_property(cases: u32) {
    proptest!(proptest_config(cases), |(world in tag_world_strategy())| {
        check_tag_world(&world)?;
    });
}

#[test]
fn proptest_transitive_tag_and_package_permission_decisions() {
    run_tag_world_property(DEFAULT_CASES);
}

#[test]
#[ignore = "extended transitive tag permission exploration; run with --ignored"]
fn extended_transitive_tag_and_package_permission_decisions() {
    run_tag_world_property(EXTENDED_CASES);
}

#[test]
fn boundaries_tags_fixture_scenarios_match_rule_decisions() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();

    let names: Vec<String> = [
        "@vercel/my-app",
        "@vercel/allowed-tag",
        "@vercel/allowed-and-denied-tag",
        "@vercel/package-as-tag",
        "@vercel/not-allowed-dependent",
        "@vercel/package-with-boundaries-rules",
        "@vercel/not-allowed-dependency",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let edges = [
        (0, 1), // my-app -> allowed-tag
        (0, 2), // my-app -> allowed-and-denied-tag
        (0, 3), // my-app -> package-as-tag
        (1, 3), // allowed-tag -> package-as-tag
        (4, 0), // not-allowed-dependent -> my-app (transitive dependent of 1 and 2)
        (5, 6), // package-with-boundaries-rules -> not-allowed-dependency
    ];
    let graph = TransitiveGraph::from_edges(&names, &edges);

    let mut turbo_json = MapTurboJson::default();
    turbo_json.tags.insert(
        PackageName::from("@vercel/my-app"),
        Spanned::new(vec![Spanned::new("web".into())]),
    );
    turbo_json.tags.insert(
        PackageName::from("@vercel/allowed-tag"),
        Spanned::new(vec![Spanned::new("types".into())]),
    );
    turbo_json.tags.insert(
        PackageName::from("@vercel/allowed-and-denied-tag"),
        Spanned::new(vec![
            Spanned::new("types".into()),
            Spanned::new("unsafe".into()),
        ]),
    );
    turbo_json.tags.insert(
        PackageName::from("@vercel/not-allowed-dependent"),
        Spanned::new(vec![]),
    );
    turbo_json.configs.insert(
        PackageName::from("@vercel/package-with-boundaries-rules"),
        BoundariesConfig {
            dependencies: Some(Spanned::new(make_permissions(
                None,
                Some(vec!["@vercel/not-allowed-dependency"]),
            ))),
            ..Default::default()
        },
    );

    let root_tags: crate::RulesMap = [
        (
            "web".to_string(),
            Spanned::new(Rule {
                dependencies: Some(Spanned::new(make_permissions(
                    Some(vec!["types", "@vercel/package-as-tag"]),
                    Some(vec!["unsafe"]),
                ))),
                dependents: Some(Spanned::new(make_permissions(Some(vec![]), None))),
            }),
        ),
        (
            "types".to_string(),
            Spanned::new(Rule {
                dependencies: Some(Spanned::new(make_permissions(
                    None,
                    Some(vec!["@vercel/package-as-tag"]),
                ))),
                dependents: Some(Spanned::new(make_permissions(Some(vec!["web"]), None))),
            }),
        ),
    ]
    .into_iter()
    .collect();
    let root_config = BoundariesConfig {
        tags: Some(Spanned::new(root_tags)),
        ..Default::default()
    };

    let filtered: HashSet<PackageName> = names
        .iter()
        .map(|n| PackageName::from(n.as_str()))
        .collect();
    let result = BoundariesChecker::check_boundaries(
        &BoundariesContext {
            repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: Some(&root_config),
            filtered_pkgs: &filtered,
        },
        false,
    )
    .unwrap();

    let mut actual: Vec<TagDecision> = result
        .diagnostics
        .into_iter()
        .map(|d| match d {
            BoundariesDiagnostic::DeniedTag {
                source_package_name,
                package_name,
                tag,
                ..
            } => TagDecision::DeniedTag {
                source: source_package_name.to_string(),
                target: package_name.to_string(),
                tag,
            },
            BoundariesDiagnostic::NoTagInAllowlist {
                source_package_name,
                package_name,
                ..
            } => TagDecision::NoTagInAllowlist {
                source: source_package_name.to_string(),
                target: package_name.to_string(),
            },
            other => panic!("unexpected diagnostic: {other:?}"),
        })
        .collect();
    actual.sort();

    let mut expected = vec![
        TagDecision::DeniedTag {
            source: "@vercel/my-app".into(),
            target: "@vercel/allowed-and-denied-tag".into(),
            tag: "unsafe".into(),
        },
        TagDecision::DeniedTag {
            source: "@vercel/allowed-tag".into(),
            target: "@vercel/package-as-tag".into(),
            tag: "@vercel/package-as-tag".into(),
        },
        TagDecision::DeniedTag {
            source: "@vercel/package-with-boundaries-rules".into(),
            target: "@vercel/not-allowed-dependency".into(),
            tag: "@vercel/not-allowed-dependency".into(),
        },
        TagDecision::NoTagInAllowlist {
            source: "@vercel/my-app".into(),
            target: "@vercel/not-allowed-dependent".into(),
        },
        TagDecision::NoTagInAllowlist {
            source: "@vercel/allowed-tag".into(),
            target: "@vercel/not-allowed-dependent".into(),
        },
        TagDecision::NoTagInAllowlist {
            source: "@vercel/allowed-and-denied-tag".into(),
            target: "@vercel/not-allowed-dependent".into(),
        },
    ];
    expected.sort();

    assert_eq!(actual, expected);
}

#[test]
fn boundaries_circular_formats_cycle_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();

    let names: Vec<String> = ["@repo/pkg-a", "@repo/pkg-b", "@repo/pkg-c", "@repo/pkg-d"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut graph = TransitiveGraph::from_edges(&names, &[(0, 1), (1, 2), (2, 0), (3, 0)]);
    graph.cycles.push(vec![
        PackageName::from("@repo/pkg-a"),
        PackageName::from("@repo/pkg-b"),
        PackageName::from("@repo/pkg-c"),
    ]);

    let filtered: HashSet<PackageName> = names
        .iter()
        .map(|n| PackageName::from(n.as_str()))
        .collect();
    let result = BoundariesChecker::check_boundaries(
        &BoundariesContext {
            repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &MapTurboJson::default(),
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        },
        false,
    )
    .unwrap();

    assert!(matches!(
        result.diagnostics.as_slice(),
        [BoundariesDiagnostic::CircularDependency { cycle_path }]
            if cycle_path == "@repo/pkg-a -> @repo/pkg-b -> @repo/pkg-c -> @repo/pkg-a"
    ));
}

#[test]
fn boundaries_import_attributes_implicit_deps_and_nested_packages() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();

    let names = vec!["my-app".to_string(), "utils".to_string()];
    let graph = TransitiveGraph::from_edges(&names, &[]);

    let app_dir = repo_root.join_components(&["packages", "p0"]);
    app_dir.create_dir_all().unwrap();
    app_dir
        .join_component("package.json")
        .create_with_contents(r#"{"name":"my-app"}"#)
        .unwrap();
    app_dir
        .join_component("import-attributes.js")
        .create_with_contents(
            "import pkg from './package.json' with { type: 'json' };\nimport data from \
             '../p1/data.json' with { type: 'json' };\nimport { a } from \
             'global-implicit';\nimport { b } from 'pkg-implicit';\n",
        )
        .unwrap();

    let nested_dir = app_dir.join_component("nested-package");
    nested_dir.create_dir_all().unwrap();
    nested_dir
        .join_component("package.json")
        .create_with_contents(r#"{"name":"nested-package"}"#)
        .unwrap();
    nested_dir
        .join_component("index.js")
        .create_with_contents("import { x } from '../../outside';\n")
        .unwrap();

    let utils_dir = repo_root.join_components(&["packages", "p1"]);
    utils_dir.create_dir_all().unwrap();
    utils_dir
        .join_component("data.json")
        .create_with_contents(r#"{"value":42}"#)
        .unwrap();

    let mut turbo_json = MapTurboJson::default();
    turbo_json.implicit_deps.insert(
        PackageName::Root,
        HashMap::from([("global-implicit".into(), Spanned::new(()))]),
    );
    turbo_json.implicit_deps.insert(
        PackageName::from("my-app"),
        HashMap::from([("pkg-implicit".into(), Spanned::new(()))]),
    );

    let filtered = HashSet::from([PackageName::from("my-app")]);
    let result = BoundariesChecker::check_boundaries(
        &BoundariesContext {
            repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        },
        false,
    )
    .unwrap();

    assert_eq!(result.files_checked, 1);
    assert!(
        matches!(
            result.diagnostics.as_slice(),
            [BoundariesDiagnostic::ImportLeavesPackage { import, .. }]
                if import == "../p1/data.json"
        ),
        "unexpected diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn boundaries_ignore_comments_handle_stacking_whitespace_and_empty_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_root = AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();

    let names = vec!["my-app".to_string()];
    let graph = TransitiveGraph::from_edges(&names, &[]);
    let app_dir = repo_root.join_components(&["packages", "p0"]);
    app_dir.create_dir_all().unwrap();

    let source = concat!(
        "// @boundaries-ignore direct reason\n",
        "import 'ignored-direct';\n",
        "// @boundaries-ignore above ts-ignore\n",
        "// @ts-ignore\n",
        "import 'ignored-above';\n",
        "// @ts-ignore\n",
        "// @boundaries-ignore below ts-ignore\n",
        "import 'ignored-below';\n",
        "//       @boundaries-ignore padded whitespace\n",
        "import 'ignored-padded';\n",
        "// @boundaries-ignore separated by blank line\n\n",
        "import 'flagged-blank-after';\n",
        "// @boundaries-ignore stacked then blank\n",
        "// @ts-ignore\n\n",
        "import 'flagged-stacked-blank';\n",
        "// @boundaries-ignore\n",
        "import 'flagged-empty-reason';\n",
        "// trailing comment\n",
    );
    app_dir
        .join_component("index.ts")
        .create_with_contents(source)
        .unwrap();

    let filtered = HashSet::from([PackageName::from("my-app")]);
    let result = BoundariesChecker::check_boundaries(
        &BoundariesContext {
            repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &MapTurboJson::default(),
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        },
        false,
    )
    .unwrap();

    let mut flagged: Vec<String> = result
        .diagnostics
        .iter()
        .map(|d| match d {
            BoundariesDiagnostic::PackageNotFound { name, .. } => name.clone(),
            other => panic!("unexpected diagnostic: {other:?}"),
        })
        .collect();
    flagged.sort();

    assert_eq!(
        flagged,
        vec![
            "flagged-blank-after",
            "flagged-empty-reason",
            "flagged-stacked-blank",
        ]
    );
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("@boundaries-ignore requires a reason")),
        "expected empty-reason warning, got {:?}",
        result.warnings
    );
    assert_eq!(
        result
            .warnings
            .iter()
            .filter(|w| w.starts_with("ignoring import on line "))
            .count(),
        4,
        "expected 4 ignored-import warnings, got {:?}",
        result.warnings
    );
}
