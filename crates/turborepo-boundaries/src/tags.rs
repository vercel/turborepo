use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use miette::NamedSource;
use tracing::info_span;
use turborepo_repository::package_graph::{PackageName, PackageNode};
use turborepo_spanned::Spanned;

use crate::{
    BoundariesContext, BoundariesDiagnostic, Error, PackageGraphProvider, Permissions, Rule,
    SecondaryDiagnostic, TurboJsonProvider,
};

pub type ProcessedRulesMap = HashMap<String, ProcessedRule>;

pub struct ProcessedRule {
    span: Spanned<()>,
    pub dependencies: Option<ProcessedPermissions>,
    pub dependents: Option<ProcessedPermissions>,
}

impl From<Spanned<Rule>> for ProcessedRule {
    fn from(rule: Spanned<Rule>) -> Self {
        let (rule, span) = rule.split();
        Self {
            span,
            dependencies: rule
                .dependencies
                .map(|dependencies| dependencies.into_inner().into()),
            dependents: rule
                .dependents
                .map(|dependents| dependents.into_inner().into()),
        }
    }
}

pub struct ProcessedPermissions {
    pub allow: Option<Spanned<HashSet<String>>>,
    pub deny: Option<Spanned<HashSet<String>>>,
}

impl From<Permissions> for ProcessedPermissions {
    fn from(permissions: Permissions) -> Self {
        Self {
            allow: permissions
                .allow
                .map(|allow| allow.map(|allow| allow.into_iter().flatten().collect())),
            deny: permissions
                .deny
                .map(|deny| deny.map(|deny| deny.into_iter().flatten().collect())),
        }
    }
}

fn package_names<'a>(
    graph: &'a impl PackageGraphProvider,
    package: &'a PackageName,
) -> impl Iterator<Item = &'a str> {
    let identity = package.as_str();
    let manifest = graph.javascript_name(package);
    std::iter::once(identity).chain((manifest != identity).then_some(manifest))
}

/// Loops through the tags of a package that is related to `package_name`
/// (i.e. either a dependency or a dependent) and checks if the tag is
/// allowed or denied by the rules in `allow_list` and `deny_list`.
fn validate_relation<G, T>(
    ctx: &BoundariesContext<'_, G, T>,
    package_name: &PackageName,
    package_name_source: Option<&Spanned<()>>,
    relation_package_name: &PackageName,
    tags: Option<&Spanned<Vec<Spanned<String>>>>,
    allow_list: Option<&Spanned<HashSet<String>>>,
    deny_list: Option<&Spanned<HashSet<String>>>,
) -> Result<Option<BoundariesDiagnostic>, Error>
where
    G: PackageGraphProvider,
    T: TurboJsonProvider,
{
    // We allow "punning" the package name as a tag, so if the allow list contains
    // the package name, then we have a tag in the allow list
    // Likewise, if the allow list is empty, then we vacuously have a tag in the
    // allow list
    let matching_name = |list: &Spanned<HashSet<String>>| {
        package_names(ctx.pkg_dep_graph, relation_package_name).find(|name| list.contains(*name))
    };
    let mut has_tag_in_allowlist = allow_list.is_none_or(|list| matching_name(list).is_some());
    let tags_span = tags.map(|tags| tags.to(())).unwrap_or_default();
    if let Some(deny_list) = deny_list
        && let Some(name) = matching_name(deny_list)
    {
        let (span, text) = package_name_source
            .map(|name| name.span_and_shared_text("package.json"))
            .unwrap_or_else(|| (None, NamedSource::new("package.json", Arc::from(""))));
        let (deny_list_span, deny_list_text) = deny_list.to(()).span_and_shared_text("turbo.json");

        return Ok(Some(BoundariesDiagnostic::DeniedTag {
            source_package_name: package_name.clone(),
            package_name: relation_package_name.clone(),
            tag: name.to_string(),
            span,
            text,
            secondary: [SecondaryDiagnostic::Denylist {
                span: deny_list_span,
                text: deny_list_text,
            }],
        }));
    }

    for tag in tags.into_iter().flatten().flatten() {
        if let Some(allow_list) = allow_list
            && allow_list.contains(tag.as_inner())
        {
            has_tag_in_allowlist = true;
        }

        if let Some(deny_list) = deny_list
            && deny_list.contains(tag.as_inner())
        {
            let (span, text) = tag.span_and_shared_text("turbo.json");
            let (deny_list_span, deny_list_text) =
                deny_list.to(()).span_and_shared_text("turbo.json");

            return Ok(Some(BoundariesDiagnostic::DeniedTag {
                source_package_name: package_name.clone(),
                package_name: relation_package_name.clone(),
                tag: tag.as_inner().to_string(),
                span,
                text,
                secondary: [SecondaryDiagnostic::Denylist {
                    span: deny_list_span,
                    text: deny_list_text,
                }],
            }));
        }
    }

    if !has_tag_in_allowlist {
        let (span, text) = tags_span.span_and_shared_text("turbo.json");
        let help = span.is_none().then(|| {
            format!("`{relation_package_name}` doesn't any tags defined in its `turbo.json` file")
        });

        let allow_list_spanned = allow_list
            .map(|allow_list| allow_list.to(()))
            .unwrap_or_default();
        let (allow_list_span, allow_list_text) =
            allow_list_spanned.span_and_shared_text("turbo.json");

        return Ok(Some(BoundariesDiagnostic::NoTagInAllowlist {
            source_package_name: package_name.clone(),
            package_name: relation_package_name.clone(),
            help,
            span,
            text,
            secondary: [SecondaryDiagnostic::Allowlist {
                span: allow_list_span,
                text: allow_list_text,
            }],
        }));
    }

    Ok(None)
}

struct CachedRelations<'a> {
    dependencies: &'a [PackageName],
    ancestors: &'a [PackageName],
}

/// Check tag rules against precomputed dependency/ancestor sets.
///
/// Unlike the previous version that called `ctx.pkg_dep_graph.dependencies()`
/// per invocation (triggering a full DFS each time), this takes the already-
/// computed sets to avoid redundant graph traversals when multiple tags share
/// the same package.
fn check_tag_with_cache<G, T>(
    ctx: &BoundariesContext<'_, G, T>,
    diagnostics: &mut Vec<BoundariesDiagnostic>,
    dependencies: Option<&ProcessedPermissions>,
    dependents: Option<&ProcessedPermissions>,
    pkg: &PackageNode,
    package_name_source: Option<&Spanned<()>>,
    cached: &CachedRelations<'_>,
) -> Result<(), Error>
where
    G: PackageGraphProvider,
    T: TurboJsonProvider,
{
    if let Some(dependency_permissions) = dependencies {
        for dependency in cached.dependencies {
            let dependency_tags = ctx.turbo_json_provider.package_tags(dependency);

            diagnostics.extend(validate_relation(
                ctx,
                pkg.as_package_name(),
                package_name_source,
                dependency,
                dependency_tags,
                dependency_permissions.allow.as_ref(),
                dependency_permissions.deny.as_ref(),
            )?);
        }
    }

    if let Some(dependent_permissions) = dependents {
        for dependent in cached.ancestors {
            let dependent_tags = ctx.turbo_json_provider.package_tags(dependent);
            diagnostics.extend(validate_relation(
                ctx,
                pkg.as_package_name(),
                package_name_source,
                dependent,
                dependent_tags,
                dependent_permissions.allow.as_ref(),
                dependent_permissions.deny.as_ref(),
            )?)
        }
    }

    Ok(())
}

fn check_if_package_name_is_tag(
    graph: &impl PackageGraphProvider,
    tags_rules: &ProcessedRulesMap,
    pkg: &PackageNode,
    package_name_source: Option<&Spanned<()>>,
) -> Option<BoundariesDiagnostic> {
    let (tag, rule) = package_names(graph, pkg.as_package_name())
        .find_map(|name| tags_rules.get_key_value(name))?;
    let (tag_span, tag_text) = rule.span.span_and_shared_text("turbo.json");
    let (package_span, package_text) = package_name_source
        .map(|name| name.span_and_shared_text("package.json"))
        .unwrap_or_else(|| (None, NamedSource::new("package.json", Arc::from(""))));
    Some(BoundariesDiagnostic::TagSharesPackageName {
        tag: tag.clone(),
        package: pkg.as_package_name().to_string(),
        tag_span,
        tag_text,
        secondary: [SecondaryDiagnostic::PackageDefinedHere {
            package: pkg.as_package_name().to_string(),
            package_span,
            package_text,
        }],
    })
}

/// Returns true if any tag rule (either from the package's boundaries config
/// or from the global tag rules) needs dependency checking.
fn needs_dependencies<G, T>(
    ctx: &BoundariesContext<'_, G, T>,
    pkg: &PackageNode,
    current_package_tags: Option<&Spanned<Vec<Spanned<String>>>>,
    tags_rules: Option<&ProcessedRulesMap>,
) -> bool
where
    G: PackageGraphProvider,
    T: TurboJsonProvider,
{
    let pkg_boundaries = ctx
        .turbo_json_provider
        .boundaries_config(pkg.as_package_name());
    if let Some(b) = pkg_boundaries
        && b.dependencies.is_some()
    {
        return true;
    }
    if let Some(rules) = tags_rules {
        for tag in current_package_tags.into_iter().flatten().flatten() {
            if let Some(rule) = rules.get(tag.as_inner())
                && rule.dependencies.is_some()
            {
                return true;
            }
        }
    }
    false
}

/// Returns true if any tag rule needs ancestor (dependent) checking.
fn needs_ancestors<G, T>(
    ctx: &BoundariesContext<'_, G, T>,
    pkg: &PackageNode,
    current_package_tags: Option<&Spanned<Vec<Spanned<String>>>>,
    tags_rules: Option<&ProcessedRulesMap>,
) -> bool
where
    G: PackageGraphProvider,
    T: TurboJsonProvider,
{
    let pkg_boundaries = ctx
        .turbo_json_provider
        .boundaries_config(pkg.as_package_name());
    if let Some(b) = pkg_boundaries
        && b.dependents.is_some()
    {
        return true;
    }
    if let Some(rules) = tags_rules {
        for tag in current_package_tags.into_iter().flatten().flatten() {
            if let Some(rule) = rules.get(tag.as_inner())
                && rule.dependents.is_some()
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
fn needs_graph_traversal_for<G, T>(
    ctx: &BoundariesContext<'_, G, T>,
    pkg: &PackageNode,
    current_package_tags: Option<&Spanned<Vec<Spanned<String>>>>,
    tags_rules: Option<&ProcessedRulesMap>,
) -> (bool, bool)
where
    G: PackageGraphProvider,
    T: TurboJsonProvider,
{
    (
        needs_dependencies(ctx, pkg, current_package_tags, tags_rules),
        needs_ancestors(ctx, pkg, current_package_tags, tags_rules),
    )
}

pub(crate) fn check_package_tags<G, T>(
    ctx: &BoundariesContext<'_, G, T>,
    pkg: PackageNode,
    package_name_source: Option<&Spanned<()>>,
    current_package_tags: Option<&Spanned<Vec<Spanned<String>>>>,
    tags_rules: Option<&ProcessedRulesMap>,
) -> Result<Vec<BoundariesDiagnostic>, Error>
where
    G: PackageGraphProvider,
    T: TurboJsonProvider,
{
    let _span = info_span!("check_package_tags", package = %pkg.as_package_name()).entered();
    let mut diagnostics = Vec::new();

    // Compute transitive dependencies and ancestors once, then reuse across
    // all tag rules for this package. Each call to `dependencies()` /
    // `ancestors()` does a full DFS — caching them here avoids O(tags * (V+E))
    // redundant traversals.
    let cached_deps: Vec<PackageName> =
        if needs_dependencies(ctx, &pkg, current_package_tags, tags_rules) {
            let _span =
                info_span!("compute_dependencies", package = %pkg.as_package_name()).entered();
            ctx.pkg_dep_graph
                .dependencies(pkg.as_package_name())
                .collect()
        } else {
            Vec::new()
        };

    let cached_ancestors: Vec<PackageName> =
        if needs_ancestors(ctx, &pkg, current_package_tags, tags_rules) {
            let _span = info_span!("compute_ancestors", package = %pkg.as_package_name()).entered();
            ctx.pkg_dep_graph.ancestors(pkg.as_package_name()).collect()
        } else {
            Vec::new()
        };

    let cached = CachedRelations {
        dependencies: &cached_deps,
        ancestors: &cached_ancestors,
    };

    // Load boundaries config for this package (matches original behavior)
    let package_boundaries = ctx
        .turbo_json_provider
        .boundaries_config(pkg.as_package_name());

    if let Some(boundaries) = package_boundaries {
        if let Some(tags) = &boundaries.tags {
            let (span, text) = tags.span_and_shared_text("turbo.json");
            diagnostics.push(BoundariesDiagnostic::PackageBoundariesHasTags { span, text });
        }
        let dependencies = boundaries
            .dependencies
            .clone()
            .map(|deps| deps.into_inner().into());
        let dependents = boundaries
            .dependents
            .clone()
            .map(|deps| deps.into_inner().into());

        check_tag_with_cache(
            ctx,
            &mut diagnostics,
            dependencies.as_ref(),
            dependents.as_ref(),
            &pkg,
            package_name_source,
            &cached,
        )?;
    }

    if let Some(tags_rules) = tags_rules {
        // We don't allow tags to share the same name as the package
        // because we allow package names to be used as a tag
        diagnostics.extend(check_if_package_name_is_tag(
            ctx.pkg_dep_graph,
            tags_rules,
            &pkg,
            package_name_source,
        ));

        for tag in current_package_tags.into_iter().flatten().flatten() {
            if let Some(rule) = tags_rules.get(tag.as_inner()) {
                check_tag_with_cache(
                    ctx,
                    &mut diagnostics,
                    rule.dependencies.as_ref(),
                    rule.dependents.as_ref(),
                    &pkg,
                    package_name_source,
                    &cached,
                )?;
            }
        }
    }

    Ok(diagnostics)
}

#[cfg(test)]
mod tests {
    use turborepo_repository::{
        package_graph::{PackageGraphNodeKind, PackageName, PackageNode},
        task_contracts::ScopeTaskContract,
    };

    use super::*;
    use crate::{BoundariesConfig, BoundariesContext, PackageGraphProvider, TurboJsonProvider};

    // Minimal mock graph that tracks packages, dependencies, and ancestors.
    struct MockGraph {
        packages: Vec<(PackageName, turbopath::AnchoredSystemPathBuf)>,
        contract: ScopeTaskContract,
        deps: HashMap<PackageNode, Vec<PackageNode>>,
        ancestors: HashMap<PackageNode, Vec<PackageNode>>,
    }

    impl MockGraph {
        fn new() -> Self {
            Self {
                packages: Vec::new(),
                contract: ScopeTaskContract::javascript(),
                deps: HashMap::new(),
                ancestors: HashMap::new(),
            }
        }

        fn add_package(&mut self, name: &str) {
            let pkg_name = PackageName::Other(name.into());
            self.packages.push((
                pkg_name,
                turbopath::AnchoredSystemPathBuf::try_from(format!("packages/{name}")).unwrap(),
            ));
        }

        fn add_dep(&mut self, from: &str, to: &str) {
            let from_node = PackageNode::Workspace(PackageName::Other(from.into()));
            let to_node = PackageNode::Workspace(PackageName::Other(to.into()));
            self.deps
                .entry(from_node.clone())
                .or_default()
                .push(to_node.clone());
            self.ancestors.entry(to_node).or_default().push(from_node);
        }
    }

    impl PackageGraphProvider for MockGraph {
        fn javascript_name<'a>(&'a self, name: &'a PackageName) -> &'a str {
            name.as_str()
                .strip_prefix("javascript:")
                .unwrap_or(name.as_str())
        }

        fn package_scopes(&self) -> Box<dyn Iterator<Item = crate::PackageScope<'_>> + '_> {
            Box::new(
                self.packages
                    .iter()
                    .map(|(name, directory)| crate::PackageScope {
                        name: name.clone(),
                        name_source: None,
                        directory,
                        kind: PackageGraphNodeKind::Package,
                        task_contract: &self.contract,
                    }),
            )
        }

        fn immediate_dependencies(&self, package: &PackageName) -> Option<HashSet<PackageName>> {
            let node = PackageNode::Workspace(package.clone());
            self.deps.get(&node).map(|deps| {
                deps.iter()
                    .filter_map(|node| match node {
                        PackageNode::Workspace(name) => Some(name.clone()),
                        PackageNode::Root => None,
                    })
                    .collect()
            })
        }

        fn dependencies(
            &self,
            package: &PackageName,
        ) -> Box<dyn Iterator<Item = PackageName> + '_> {
            let node = PackageNode::Workspace(package.clone());
            Box::new(
                self.deps
                    .get(&node)
                    .into_iter()
                    .flatten()
                    .filter_map(|node| match node {
                        PackageNode::Workspace(name) => Some(name.clone()),
                        PackageNode::Root => None,
                    })
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        }

        fn ancestors(&self, package: &PackageName) -> Box<dyn Iterator<Item = PackageName> + '_> {
            let node = PackageNode::Workspace(package.clone());
            Box::new(
                self.ancestors
                    .get(&node)
                    .into_iter()
                    .flatten()
                    .filter_map(|node| match node {
                        PackageNode::Workspace(name) => Some(name.clone()),
                        PackageNode::Root => None,
                    })
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        }

        fn find_cycles(&self) -> Vec<Vec<PackageName>> {
            Vec::new()
        }
    }

    struct MockTurboJson {
        configs: HashMap<PackageName, BoundariesConfig>,
        tags: HashMap<PackageName, Spanned<Vec<Spanned<String>>>>,
    }

    impl MockTurboJson {
        fn new() -> Self {
            Self {
                configs: HashMap::new(),
                tags: HashMap::new(),
            }
        }

        fn set_boundaries(&mut self, pkg: &str, config: BoundariesConfig) {
            self.configs.insert(PackageName::Other(pkg.into()), config);
        }

        fn set_tags(&mut self, pkg: &str, tags: Vec<&str>) {
            let spanned_tags: Vec<Spanned<String>> =
                tags.into_iter().map(|t| Spanned::new(t.into())).collect();
            self.tags
                .insert(PackageName::Other(pkg.into()), Spanned::new(spanned_tags));
        }
    }

    impl TurboJsonProvider for MockTurboJson {
        fn has_turbo_json(&self, pkg: &PackageName) -> bool {
            self.configs.contains_key(pkg) || self.tags.contains_key(pkg)
        }

        fn boundaries_config(&self, pkg: &PackageName) -> Option<&BoundariesConfig> {
            self.configs.get(pkg)
        }

        fn package_tags(&self, pkg: &PackageName) -> Option<&Spanned<Vec<Spanned<String>>>> {
            self.tags.get(pkg)
        }

        fn implicit_dependencies(&self, _pkg: &PackageName) -> HashMap<String, Spanned<()>> {
            HashMap::new()
        }
    }

    fn make_permissions(allow: Option<Vec<&str>>, deny: Option<Vec<&str>>) -> Permissions {
        Permissions {
            allow: allow.map(|tags| {
                Spanned::new(tags.into_iter().map(|t| Spanned::new(t.into())).collect())
            }),
            deny: deny.map(|tags| {
                Spanned::new(tags.into_iter().map(|t| Spanned::new(t.into())).collect())
            }),
        }
    }

    fn make_repo_root() -> turbopath::AbsoluteSystemPathBuf {
        #[cfg(unix)]
        {
            turbopath::AbsoluteSystemPathBuf::new("/tmp/test-repo").unwrap()
        }
        #[cfg(windows)]
        {
            turbopath::AbsoluteSystemPathBuf::new("C:\\tmp\\test-repo").unwrap()
        }
    }

    fn package_name_source() -> Spanned<()> {
        Spanned::new(())
            .with_range(9..16)
            .with_text(r#"{"name": "pkg-a"}"#)
            .with_path("packages/pkg-a/package.json".into())
    }

    #[test]
    fn qualified_javascript_imports_use_manifest_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = turbopath::AbsoluteSystemPath::from_std_path(tmp.path()).unwrap();
        let mut graph = MockGraph::new();
        graph.add_package("app");
        graph.packages[0].0 = PackageName::from("javascript:app");
        graph.add_dep("javascript:app", "javascript:lib");
        graph.add_dep("javascript:app", "rust:native");
        let source = root.join_components(&["packages", "app", "index.js"]);
        source.ensure_dir().unwrap();
        source
            .create_with_contents("import 'app'; import 'lib'; import 'native';")
            .unwrap();
        let ctx = BoundariesContext {
            repo_root: root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &MockTurboJson::new(),
            root_boundaries_config: None,
            filtered_pkgs: &HashSet::from([PackageName::from("javascript:app")]),
        };
        let result = crate::BoundariesChecker::check_boundaries(&ctx, false).unwrap();
        assert!(
            matches!(result.diagnostics.as_slice(),
                [BoundariesDiagnostic::PackageNotFound { name, .. }] if name == "native"
            ),
            "{:?}",
            result.diagnostics
        );
    }

    #[test]
    fn qualified_javascript_permissions_match_the_manifest_name() {
        let ctx = BoundariesContext {
            repo_root: &make_repo_root(),
            pkg_dep_graph: &MockGraph::new(),
            turbo_json_provider: &MockTurboJson::new(),
            root_boundaries_config: None,
            filtered_pkgs: &HashSet::new(),
        };
        let app = PackageName::from("app");
        let lib = PackageName::from("javascript:lib");
        let list = Spanned::new(HashSet::from(["lib".to_string()]));
        assert!(
            validate_relation(&ctx, &app, None, &lib, None, Some(&list), None)
                .unwrap()
                .is_none()
        );
        assert!(
            matches!(validate_relation(&ctx, &app, None, &lib, None, None, Some(&list)).unwrap(),
            Some(BoundariesDiagnostic::DeniedTag { tag, .. }) if tag == "lib")
        );
    }

    #[test_case::test_case("pkg-a"; "bare")]
    #[test_case::test_case("javascript:pkg-a"; "qualified_javascript")]
    fn package_name_collision_uses_authoritative_provenance(identity: &str) {
        let rules = [(
            "pkg-a".to_string(),
            ProcessedRule {
                span: Spanned::new(()),
                dependencies: None,
                dependents: None,
            },
        )]
        .into();
        let pkg = PackageNode::Workspace(PackageName::from(identity));
        let source = package_name_source();

        let diagnostic =
            check_if_package_name_is_tag(&MockGraph::new(), &rules, &pkg, Some(&source)).unwrap();
        let BoundariesDiagnostic::TagSharesPackageName { secondary, .. } = diagnostic else {
            panic!("expected package-name collision diagnostic");
        };
        let SecondaryDiagnostic::PackageDefinedHere {
            package_span,
            package_text,
            ..
        } = &secondary[0]
        else {
            panic!("expected package definition provenance");
        };

        assert_eq!(package_span.unwrap().offset(), 9);
        assert_eq!(package_span.unwrap().len(), 7);
        assert_eq!(package_text.name(), "packages/pkg-a/package.json");
    }

    #[test]
    fn denied_package_name_uses_authoritative_provenance() {
        let graph = MockGraph::new();
        let turbo_json = MockTurboJson::new();
        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };
        let source = package_name_source();
        let deny = Spanned::new(HashSet::from(["pkg-b".to_string()]));

        let diagnostic = validate_relation(
            &ctx,
            &PackageName::Other("pkg-a".into()),
            Some(&source),
            &PackageName::Other("pkg-b".into()),
            None,
            None,
            Some(&deny),
        )
        .unwrap()
        .unwrap();
        let BoundariesDiagnostic::DeniedTag { span, text, .. } = diagnostic else {
            panic!("expected denied-tag diagnostic");
        };

        assert_eq!(span.unwrap().offset(), 9);
        assert_eq!(span.unwrap().len(), 7);
        assert_eq!(text.name(), "packages/pkg-a/package.json");
    }

    // -- needs_dependencies / needs_ancestors tests --

    #[test]
    fn needs_traversal_false_when_no_rules() {
        let graph = MockGraph::new();
        let turbo_json = MockTurboJson::new();
        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };
        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));

        let (need_deps, need_anc) = needs_graph_traversal_for(&ctx, &pkg, None, None);
        assert!(!need_deps);
        assert!(!need_anc);
    }

    #[test]
    fn needs_traversal_true_from_package_boundaries_config() {
        let graph = MockGraph::new();
        let mut turbo_json = MockTurboJson::new();
        turbo_json.set_boundaries(
            "pkg-a",
            BoundariesConfig {
                dependencies: Some(Spanned::new(make_permissions(Some(vec!["allowed"]), None))),
                dependents: Some(Spanned::new(make_permissions(None, Some(vec!["denied"])))),
                ..Default::default()
            },
        );
        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };
        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));

        let (need_deps, need_anc) = needs_graph_traversal_for(&ctx, &pkg, None, None);
        assert!(
            need_deps,
            "should need deps when boundaries config has dependencies"
        );
        assert!(
            need_anc,
            "should need ancestors when boundaries config has dependents"
        );
    }

    #[test]
    fn needs_traversal_true_from_tag_rules() {
        let graph = MockGraph::new();
        let turbo_json = MockTurboJson::new();
        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };
        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));

        let tag_rules: ProcessedRulesMap = [(
            "my-tag".into(),
            ProcessedRule {
                span: Spanned::new(()),
                dependencies: Some(ProcessedPermissions {
                    allow: None,
                    deny: None,
                }),
                dependents: None,
            },
        )]
        .into();

        let tags = Spanned::new(vec![Spanned::new("my-tag".into())]);

        let (need_deps, need_anc) =
            needs_graph_traversal_for(&ctx, &pkg, Some(&tags), Some(&tag_rules));
        assert!(need_deps, "should need deps when tag rule has dependencies");
        assert!(
            !need_anc,
            "should not need ancestors when no dependents rule"
        );
    }

    #[test]
    fn needs_traversal_only_dependents_from_tag_rules() {
        let graph = MockGraph::new();
        let turbo_json = MockTurboJson::new();
        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };
        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));

        let tag_rules: ProcessedRulesMap = [(
            "my-tag".into(),
            ProcessedRule {
                span: Spanned::new(()),
                dependencies: None,
                dependents: Some(ProcessedPermissions {
                    allow: None,
                    deny: None,
                }),
            },
        )]
        .into();

        let tags = Spanned::new(vec![Spanned::new("my-tag".into())]);

        let (need_deps, need_anc) =
            needs_graph_traversal_for(&ctx, &pkg, Some(&tags), Some(&tag_rules));
        assert!(!need_deps);
        assert!(need_anc);
    }

    // -- DFS caching / check_package_tags tests --

    #[test]
    fn cached_deps_used_across_multiple_tag_rules() {
        // Graph: pkg-a -> pkg-b, pkg-a -> pkg-c
        // pkg-b has tag "lib", pkg-c has tag "util"
        // pkg-a has two tags: "tag1" (allow deps with "lib") and "tag2" (allow deps
        // with "util") Both rules should see the same cached dependency set.
        let mut graph = MockGraph::new();
        graph.add_package("pkg-a");
        graph.add_package("pkg-b");
        graph.add_package("pkg-c");
        graph.add_dep("pkg-a", "pkg-b");
        graph.add_dep("pkg-a", "pkg-c");

        let mut turbo_json = MockTurboJson::new();
        turbo_json.set_tags("pkg-a", vec!["tag1", "tag2"]);
        turbo_json.set_tags("pkg-b", vec!["lib"]);
        turbo_json.set_tags("pkg-c", vec!["util"]);

        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };

        // tag1 allows only "lib", tag2 allows only "util"
        let tag_rules: ProcessedRulesMap = [
            (
                "tag1".into(),
                ProcessedRule {
                    span: Spanned::new(()),
                    dependencies: Some(ProcessedPermissions {
                        allow: Some(Spanned::new(["lib".into()].into())),
                        deny: None,
                    }),
                    dependents: None,
                },
            ),
            (
                "tag2".into(),
                ProcessedRule {
                    span: Spanned::new(()),
                    dependencies: Some(ProcessedPermissions {
                        allow: Some(Spanned::new(["util".into()].into())),
                        deny: None,
                    }),
                    dependents: None,
                },
            ),
        ]
        .into();

        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));
        let tags = turbo_json.package_tags(&PackageName::Other("pkg-a".into()));

        let diagnostics = check_package_tags(&ctx, pkg, None, tags, Some(&tag_rules)).unwrap();

        // tag1 allows "lib": pkg-b has "lib" (ok), pkg-c has "util" (violation)
        // tag2 allows "util": pkg-c has "util" (ok), pkg-b has "lib" (violation)
        // So we expect 2 NoTagInAllowlist diagnostics
        let allowlist_violations: Vec<_> = diagnostics
            .iter()
            .filter(|d| matches!(d, BoundariesDiagnostic::NoTagInAllowlist { .. }))
            .collect();
        assert_eq!(
            allowlist_violations.len(),
            2,
            "expected 2 allowlist violations from 2 tag rules seeing same cached deps, got: {}",
            allowlist_violations.len()
        );
    }

    #[test]
    fn no_dfs_when_no_rules_need_it() {
        // If no rules require dependency/ancestor checks, the DFS should be skipped.
        // We verify by giving pkg-a dependencies but no rules that would trigger
        // checking.
        let mut graph = MockGraph::new();
        graph.add_package("pkg-a");
        graph.add_package("pkg-b");
        graph.add_dep("pkg-a", "pkg-b");

        let mut turbo_json = MockTurboJson::new();
        turbo_json.set_tags("pkg-a", vec!["my-tag"]);

        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };

        // Tag rule has no dependencies or dependents fields
        let tag_rules: ProcessedRulesMap = [(
            "my-tag".into(),
            ProcessedRule {
                span: Spanned::new(()),
                dependencies: None,
                dependents: None,
            },
        )]
        .into();

        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));
        let tags = turbo_json.package_tags(&PackageName::Other("pkg-a".into()));

        let diagnostics = check_package_tags(&ctx, pkg, None, tags, Some(&tag_rules)).unwrap();

        // No dependency/dependent rules → no violations possible from tag checking
        let tag_violations: Vec<_> = diagnostics
            .iter()
            .filter(|d| {
                matches!(
                    d,
                    BoundariesDiagnostic::NoTagInAllowlist { .. }
                        | BoundariesDiagnostic::DeniedTag { .. }
                )
            })
            .collect();
        assert!(
            tag_violations.is_empty(),
            "expected no tag violations when rules don't check deps/dependents"
        );
    }

    #[test]
    fn check_tag_with_cache_validates_shared_root_namespace_dependency() {
        let graph = MockGraph::new();
        let turbo_json = MockTurboJson::new();
        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };

        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));
        let perms = ProcessedPermissions {
            allow: Some(Spanned::new(["allowed-tag".into()].into())),
            deny: None,
        };

        // Shared relationship views omit the structural root sentinel but still
        // expose the root Turbo namespace as a package relationship.
        let cached_deps = vec![PackageName::Root];
        let mut diagnostics = Vec::new();

        check_tag_with_cache(
            &ctx,
            &mut diagnostics,
            Some(&perms),
            None,
            &pkg,
            None,
            &CachedRelations {
                dependencies: &cached_deps,
                ancestors: &[],
            },
        )
        .unwrap();

        assert_eq!(diagnostics.len(), 1);
        assert!(matches!(
            &diagnostics[0],
            crate::BoundariesDiagnostic::NoTagInAllowlist { package_name, .. }
                if package_name == &PackageName::Root
        ));
    }

    #[test]
    fn tag_diagnostics_share_configuration_source_buffer() {
        let mut graph = MockGraph::new();
        graph.add_package("pkg-a");
        graph.add_package("pkg-b");
        graph.add_dep("pkg-a", "pkg-b");

        let dependency_source: Arc<str> = Arc::from(r#"{"tags":["lib"]}"#);
        let root_source: Arc<str> =
            Arc::from(r#"{"boundaries":{"tags":{"tag1":{"dependencies":{"allow":["allowed"]}}}}}"#);

        let dependency_tags = Spanned::new(vec![
            Spanned::new("lib".to_string())
                .with_range(10..13)
                .with_text(Arc::clone(&dependency_source)),
        ])
        .with_range(1..14)
        .with_text(Arc::clone(&dependency_source))
        .with_path("packages/pkg-b/turbo.json".into());

        let mut turbo_json = MockTurboJson::new();
        turbo_json.set_tags("pkg-a", vec!["tag1", "tag2"]);
        turbo_json
            .tags
            .insert(PackageName::Other("pkg-b".into()), dependency_tags);

        let allow = Spanned::new(HashSet::from(["allowed".to_string()]))
            .with_range(50..60)
            .with_text(Arc::clone(&root_source));
        let tag_rules: ProcessedRulesMap = [
            (
                "tag1".into(),
                ProcessedRule {
                    span: Spanned::new(()).with_text(Arc::clone(&root_source)),
                    dependencies: Some(ProcessedPermissions {
                        allow: Some(allow.clone()),
                        deny: None,
                    }),
                    dependents: None,
                },
            ),
            (
                "tag2".into(),
                ProcessedRule {
                    span: Spanned::new(()).with_text(Arc::clone(&root_source)),
                    dependencies: Some(ProcessedPermissions {
                        allow: Some(allow),
                        deny: None,
                    }),
                    dependents: None,
                },
            ),
        ]
        .into();

        let repo_root = make_repo_root();
        let filtered = HashSet::new();
        let ctx = BoundariesContext {
            repo_root: &repo_root,
            pkg_dep_graph: &graph,
            turbo_json_provider: &turbo_json,
            root_boundaries_config: None,
            filtered_pkgs: &filtered,
        };
        let pkg = PackageNode::Workspace(PackageName::Other("pkg-a".into()));
        let tags = turbo_json.package_tags(&PackageName::Other("pkg-a".into()));

        let diagnostics = check_package_tags(&ctx, pkg, None, tags, Some(&tag_rules)).unwrap();
        assert_eq!(diagnostics.len(), 2);

        let mut relation_texts = Vec::new();
        let mut allowlist_texts = Vec::new();
        for diagnostic in &diagnostics {
            let BoundariesDiagnostic::NoTagInAllowlist {
                text, secondary, ..
            } = diagnostic
            else {
                panic!("expected allowlist diagnostic, got {diagnostic:?}");
            };
            let SecondaryDiagnostic::Allowlist {
                text: allow_text, ..
            } = &secondary[0]
            else {
                panic!("expected allowlist provenance");
            };
            relation_texts.push(text.inner());
            allowlist_texts.push(allow_text.inner());
        }

        assert!(Arc::ptr_eq(&dependency_source, relation_texts[0]));
        assert!(Arc::ptr_eq(relation_texts[0], relation_texts[1]));
        assert!(Arc::ptr_eq(&root_source, allowlist_texts[0]));
        assert!(Arc::ptr_eq(allowlist_texts[0], allowlist_texts[1]));

        let deny = Spanned::new(HashSet::from(["lib".to_string()]))
            .with_range(50..53)
            .with_text(Arc::clone(&root_source));
        let denied = validate_relation(
            &ctx,
            &PackageName::Other("pkg-a".into()),
            None,
            &PackageName::Other("pkg-b".into()),
            turbo_json.package_tags(&PackageName::Other("pkg-b".into())),
            None,
            Some(&deny),
        )
        .unwrap()
        .unwrap();
        let BoundariesDiagnostic::DeniedTag {
            text, secondary, ..
        } = denied
        else {
            panic!("expected denied-tag diagnostic");
        };
        let SecondaryDiagnostic::Denylist {
            text: deny_text, ..
        } = &secondary[0]
        else {
            panic!("expected denylist provenance");
        };
        assert!(Arc::ptr_eq(&dependency_source, text.inner()));
        assert!(Arc::ptr_eq(&root_source, deny_text.inner()));
    }
}
