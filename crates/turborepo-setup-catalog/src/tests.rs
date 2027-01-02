use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use proptest::{
    prelude::*,
    test_runner::{
        Config as ProptestConfig, FileFailurePersistence, TestRunner, contextualize_config,
    },
};

use super::*;

mod differential;

pub(crate) fn proptest_config(source_file: &'static str, cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(source_file),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

pub(super) fn bundled_yaml() -> &'static str {
    static YAML: OnceLock<String> = OnceLock::new();
    YAML.get_or_init(|| String::from_utf8(registry::bundled(1 << 30).unwrap()).unwrap())
}

pub(super) fn bundled_recipes() -> &'static registry::Recipes {
    static RECIPES: OnceLock<registry::Recipes> = OnceLock::new();
    RECIPES.get_or_init(|| Registry::aqua().into_recipes().unwrap())
}

pub(super) fn bundled_our_yaml() -> &'static aqua::RegistryYaml {
    static PARSED: OnceLock<aqua::RegistryYaml> = OnceLock::new();
    PARSED.get_or_init(|| aqua::RegistryYaml::from_yaml(bundled_yaml()).unwrap())
}

pub(super) fn bundled_reference() -> &'static aqua_registry::RegistryYaml {
    static REFERENCE: OnceLock<aqua_registry::RegistryYaml> = OnceLock::new();
    REFERENCE.get_or_init(|| aqua_registry::RegistryYaml::from_yaml(bundled_yaml()).unwrap())
}

pub(super) fn request(id: &str, version: &str, from: Option<&str>) -> CatalogRequest {
    CatalogRequest {
        id: id.into(),
        version: version.into(),
        from: from.map(str::to_owned),
        file: "turbo.json".into(),
    }
}

#[test]
fn every_bundled_name_is_a_tool_id_for_a_bundled_recipe() {
    use turborepo_turbo_json::{RawRootTurboJson, RawTurboJson};

    let registry = Registry::aqua();
    let names = registry.names();
    assert!(names.len() > 500, "{}", names.len());
    let recipes = bundled_recipes();
    let mut missing = Vec::new();
    for (name, package) in names {
        let source = format!("aqua:{package}");
        if registry_package(&source).is_none() || recipes.recipe(package).is_none() {
            missing.push(format!("{name}\t{package}"));
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));

    let rejected: Vec<_> = names
        .keys()
        .filter_map(|name| {
            let config = serde_json::json!({
                "futureFlags": {"experimentalSetup": true},
                "setup": {"additionalTools": {name: "1.0.0"}},
            });
            let parsed = RawRootTurboJson::parse(&config.to_string(), "turbo.json").unwrap();
            Some(RawTurboJson::try_from(parsed).err()?.to_string())
        })
        .collect();
    assert!(rejected.is_empty(), "{}", rejected.join("\n"));
}

#[test]
fn every_bundled_recipe_plans_without_panicking_into_artifacts_the_lock_accepts() {
    use turborepo_setup::lock::{Artifact, Document, Lock, SCHEMA_VERSION};

    let recipes = bundled_recipes();
    assert!(recipes.all().count() > 2000, "{}", recipes.all().count());
    let request = request("tool", "1.2.3", None);
    let mut installable = 0;
    for (id, recipe) in recipes.all() {
        let plan = Plan::of(recipe, "aqua:example/tool".into(), &request.version);
        for release in plan.releases {
            let artifacts: BTreeMap<_, _> = release
                .platforms
                .into_iter()
                .filter_map(|(platform, planned)| {
                    let planned = planned.ok()?;
                    let artifact = Artifact {
                        url: planned.url,
                        sha256: Some("0".repeat(64)),
                        sha512: None,
                        format: turborepo_setup::lock::additional::lock_format(planned.format),
                        alternates: BTreeMap::new(),
                        root_prefix: None,
                        destination: None,
                        executables: planned.executables,
                    };
                    Some((platform, artifact))
                })
                .collect();
            if artifacts.is_empty() {
                continue;
            }
            installable += 1;
            let lock = Lock::new(Document {
                schema_version: SCHEMA_VERSION,
                tools: BTreeMap::from([(
                    request.id.clone(),
                    request.resolved(&plan.source, artifacts),
                )]),
            });
            assert!(lock.is_ok(), "{id} as {}: {lock:?}", release.name);
        }
    }
    assert!(installable > 2000, "{installable}");
}

#[test]
fn bundled_lookups_answer_as_the_recipe_reader_answers() {
    use aqua_registry::{AquaPackage, ParsedRegistry};

    let yaml = bundled_yaml();
    let reader = ParsedRegistry::parse_yaml(yaml).unwrap();
    let recipes = bundled_recipes();
    let identity = |recipe: &AquaPackage| {
        let repository = (recipe.repo_owner.clone(), recipe.repo_name.clone());
        (recipe.name.clone(), repository, recipe.path.clone())
    };
    let mut asked = 0;
    for row in &bundled_reference().packages {
        let recipe = &row.package;
        let repository = format!("{}/{}", recipe.repo_owner, recipe.repo_name);
        let ids = [recipe.name.clone(), Some(repository), recipe.path.clone()];
        for id in ids.into_iter().flatten().chain(row.aliases.iter().cloned()) {
            let expected = reader.package(&id).ok().as_ref().map(identity);
            let found = recipes.recipe(&id).map(|(_, recipe)| {
                let repository = (recipe.repo_owner.clone(), recipe.repo_name.clone());
                (recipe.name.clone(), repository, recipe.path.clone())
            });
            assert_eq!(found, expected, "{id}");
            asked += 1;
        }
    }
    assert!(asked > 2500, "{asked}");
}

#[test]
fn bundled_recipes_plan_real_tools() {
    let names = Registry::aqua();
    let names = names.names();
    let recipes = bundled_recipes();
    let plan_tool = |name: &str, version: &str| {
        let package = names.get(name).unwrap_or_else(|| panic!("missing {name}"));
        let (canonical, recipe) = recipes
            .recipe(package)
            .unwrap_or_else(|| panic!("missing recipe {package}"));
        Plan::of(recipe, format!("aqua:{canonical}"), version)
    };

    let plan = plan_tool("jq", "1.8.1");
    assert_eq!(plan.source, "aqua:jqlang/jq");
    let release_names: Vec<_> = plan.releases.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(release_names, ["jq-1.8.1", "jq-v1.8.1", "v1.8.1", "1.8.1"]);
    let linux = plan.releases[0].platforms[&turborepo_setup::lock::Platform::LinuxX64Gnu]
        .as_ref()
        .unwrap();
    assert_eq!(
        linux.url,
        "https://github.com/jqlang/jq/releases/download/jq-1.8.1/jq-linux-amd64"
    );
    assert_eq!(linux.format, turborepo_turbo_json::ArtifactFormat::Binary);
    assert_eq!(
        linux.executables,
        BTreeMap::from([("jq".to_owned(), "jq".to_owned())])
    );

    let zig = plan_tool("zig", "0.17.0");
    assert_eq!(zig.source, "aqua:ziglang/zig");
    let zig_release = zig.releases.iter().find(|r| r.name == "0.17.0").unwrap();
    let zig_linux = zig_release.platforms[&turborepo_setup::lock::Platform::LinuxX64Gnu]
        .as_ref()
        .unwrap();
    assert_eq!(
        zig_linux.url,
        "https://ziglang.org/download/0.17.0/zig-x86_64-linux-0.17.0.tar.xz"
    );
    assert_eq!(
        zig_linux.format,
        turborepo_turbo_json::ArtifactFormat::TarXz
    );
    assert_eq!(
        zig_linux.executables,
        BTreeMap::from([("zig".to_owned(), "zig-x86_64-linux-0.17.0/zig".to_owned())])
    );
    let zig_win = zig_release.platforms[&turborepo_setup::lock::Platform::WindowsX64]
        .as_ref()
        .unwrap();
    assert_eq!(
        zig_win.url,
        "https://ziglang.org/download/0.17.0/zig-x86_64-windows-0.17.0.zip"
    );
    assert_eq!(zig_win.format, turborepo_turbo_json::ArtifactFormat::Zip);

    let kustomize = plan_tool("kustomize", "5.8.3");
    let kustomize_release = kustomize
        .releases
        .iter()
        .find(|r| r.name == "kustomize/v5.8.3")
        .unwrap();
    let kustomize_linux = kustomize_release.platforms
        [&turborepo_setup::lock::Platform::LinuxX64Gnu]
        .as_ref()
        .unwrap();
    assert_eq!(
        kustomize_linux.url,
        "https://github.com/kubernetes-sigs/kustomize/releases/download/kustomize/v5.8.3/\
         kustomize_v5.8.3_linux_amd64.tar.gz"
    );
}

const ACME: &str = r#"
packages:
  - name: acme-cli
    type: github_release
    repo_owner: acme
    repo_name: cli
    asset: acme-cli-{{.OS}}-{{.Arch}}
    format: raw
    aliases:
      - name: acme-old
  - name: raw
    type: http
    url: https://downloads.example.test/acme/raw-{{.Version}}-{{.OS}}-{{.Arch}}
    format: raw
  - name: team/deploy-tool
    type: http
    url: https://downloads.example.test/acme/deploy-{{.OS}}-{{.Arch}}
    format: raw
  - name: vault
    type: github_release
    repo_owner: acme
    repo_name: vault
    asset: vault-{{.OS}}-{{.Arch}}
    format: raw
    private: true
"#;

/// The registry `acme` of a repository, with this text.
fn declared(yaml: &[u8]) -> Registry<'_> {
    Registry::declared("acme", "tools/registry.yaml", |_| Ok(yaml.to_vec()))
}

fn acme() -> Registry<'static> {
    declared(ACME.as_bytes())
}

fn aqua() -> Registry<'static> {
    let names = "raw\texample/raw\nhttp-tool\texample/http-tool\n";
    Registry::aqua_for_tests(names, plan::tests::REGISTRY)
}

fn linux_url(plan: &Plan) -> String {
    let linux = &plan.releases[0].platforms[&turborepo_setup::lock::Platform::LinuxX64Gnu];
    linux.as_ref().unwrap().url.clone()
}

#[derive(Clone, Debug)]
struct PackageEntry {
    canonical_id: String,
    id_style: IdStyle,
    tag: String,
    aliases: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
enum IdStyle {
    Name,
    Repo,
    Path,
}

impl PackageEntry {
    fn to_yaml(&self) -> String {
        let mut out = String::new();
        match self.id_style {
            IdStyle::Name => out.push_str(&format!("  - name: {}\n", self.canonical_id)),
            IdStyle::Repo => {
                let (owner, repo) = self
                    .canonical_id
                    .split_once('/')
                    .expect("repo style has owner/name");
                out.push_str(&format!("  - repo_owner: {owner}\n    repo_name: {repo}\n"));
            }
            IdStyle::Path => {
                let cmd = self
                    .canonical_id
                    .rsplit('/')
                    .next()
                    .unwrap_or(&self.canonical_id);
                out.push_str(&format!(
                    "  - path: {}\n    files:\n      - name: {cmd}\n",
                    self.canonical_id
                ));
            }
        }
        out.push_str(&format!(
            "    type: http\n    url: https://downloads.example.test/{}/{{{{.OS}}}}-{{{{.Arch}}}}\n    \
             format: raw\n",
            self.tag
        ));
        if !self.aliases.is_empty() {
            out.push_str("    aliases:\n");
            for alias in &self.aliases {
                out.push_str(&format!("      - name: {alias}\n"));
            }
        }
        out
    }
}

fn render_registry_yaml(entries: &[PackageEntry]) -> String {
    let mut yaml = String::from("packages:\n");
    for entry in entries {
        yaml.push_str(&entry.to_yaml());
    }
    yaml
}

fn distinct_packages_strategy() -> impl Strategy<Value = Vec<PackageEntry>> {
    let styles = prop_oneof![
        Just(IdStyle::Name),
        Just(IdStyle::Repo),
        Just(IdStyle::Path),
    ];
    let namespaces = prop::sample::select(vec!["org-a", "org-b", "team"]);
    let leaf_names = prop::sample::select(vec!["alpha", "beta", "gamma", "shared"]);
    prop::collection::vec((styles, namespaces, leaf_names, 0usize..=2), 2..=7).prop_map(|specs| {
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        for (idx, (style, ns, leaf, alias_count)) in specs.into_iter().enumerate() {
            let canonical_id = match style {
                IdStyle::Repo => format!("{ns}/{leaf}-{idx}"),
                IdStyle::Name if idx % 2 == 0 => format!("{leaf}-{idx}"),
                IdStyle::Name => format!("{ns}/{leaf}"),
                IdStyle::Path => format!("{ns}/path/{leaf}"),
            };
            if !seen.insert(canonical_id.clone()) {
                continue;
            }
            let mut aliases = Vec::new();
            for a in 0..alias_count {
                let alias = format!("alias-{idx}-{a}");
                if seen.insert(alias.clone()) {
                    aliases.push(alias);
                }
            }
            entries.push(PackageEntry {
                canonical_id,
                id_style: style,
                tag: format!("pkg-{idx}"),
                aliases,
            });
        }
        if entries.is_empty() {
            entries.push(PackageEntry {
                canonical_id: "org-a/fallback".into(),
                id_style: IdStyle::Name,
                tag: "fallback".into(),
                aliases: vec!["fallback-alias".into()],
            });
        }
        entries
    })
}

fn run_package_order_independence(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(file!(), cases));
    let strategy = distinct_packages_strategy().prop_flat_map(|entries| {
        let shuffled = Just(entries.clone()).prop_shuffle();
        (Just(entries), shuffled)
    });
    runner
        .run(&strategy, |(original, shuffled)| {
            let yaml_a = render_registry_yaml(&original);
            let yaml_b = render_registry_yaml(&shuffled);
            let catalog_a = Catalog::new(vec![declared(yaml_a.as_bytes())]);
            let catalog_b = Catalog::new(vec![declared(yaml_b.as_bytes())]);

            // Every canonical ID and alias resolves identically regardless of
            // package declaration order within the registry.
            for entry in &original {
                let plan_a = catalog_a
                    .plan(&request(&entry.canonical_id, "1.0.0", None))
                    .unwrap();
                let plan_b = catalog_b
                    .plan(&request(&entry.canonical_id, "1.0.0", None))
                    .unwrap();
                prop_assert_eq!(&plan_a, &plan_b);
                prop_assert_eq!(&plan_a.source, &format!("acme:{}", entry.canonical_id));

                for alias in &entry.aliases {
                    let alias_a = catalog_a.plan(&request(alias, "1.0.0", None)).unwrap();
                    let alias_b = catalog_b.plan(&request(alias, "1.0.0", None)).unwrap();
                    prop_assert_eq!(&alias_a, &alias_b);
                    prop_assert_eq!(&alias_a, &plan_a);
                }
            }

            for missing in ["shared", "alpha", "beta", "gamma", "not-in-registry"] {
                let err_a = catalog_a.plan(&request(missing, "1.0.0", None));
                let err_b = catalog_b.plan(&request(missing, "1.0.0", None));
                match (err_a, err_b) {
                    (
                        Err(Error::UnknownName {
                            candidates: cand_a,
                            registries: reg_a,
                            ..
                        }),
                        Err(Error::UnknownName {
                            candidates: cand_b,
                            registries: reg_b,
                            ..
                        }),
                    ) => {
                        prop_assert_eq!(&reg_a, &reg_b);
                        prop_assert_eq!(&cand_a, &cand_b);
                        let mut sorted = cand_a.clone();
                        sorted.sort();
                        prop_assert_eq!(cand_a, sorted);
                    }
                    (Ok(plan_a), Ok(plan_b)) => prop_assert_eq!(plan_a, plan_b),
                    (a, b) => prop_assert!(false, "mismatch for {missing}: {a:?} vs {b:?}"),
                }
            }

            if original.len() >= 2 {
                let mid = original.len() / 2;
                let left_yaml = render_registry_yaml(&original[..mid]);
                let right_yaml = render_registry_yaml(&original[mid..]);
                let make = |order_left_first: bool| {
                    let left = Registry::declared("left", "left.yaml", {
                        let bytes = left_yaml.as_bytes().to_vec();
                        move |_| Ok(bytes.clone())
                    });
                    let right = Registry::declared("right", "right.yaml", {
                        let bytes = right_yaml.as_bytes().to_vec();
                        move |_| Ok(bytes.clone())
                    });
                    if order_left_first {
                        Catalog::new(vec![left, right])
                    } else {
                        Catalog::new(vec![right, left])
                    }
                };
                let lr = make(true);
                let rl = make(false);
                for entry in &original {
                    for query in std::iter::once(&entry.canonical_id).chain(&entry.aliases) {
                        prop_assert_eq!(
                            lr.plan(&request(query, "1.0.0", None)).unwrap(),
                            rl.plan(&request(query, "1.0.0", None)).unwrap()
                        );
                    }
                }
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn package_order_within_a_registry_does_not_affect_lookup_or_candidates() {
    run_package_order_independence(48);
}

#[test]
#[ignore = "extended proptest exploration"]
fn package_order_within_a_registry_does_not_affect_lookup_or_candidates_extended() {
    run_package_order_independence(256);
}

fn run_alias_resolution_contracts(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(file!(), cases));
    let id_styles = prop_oneof![
        Just(IdStyle::Name),
        Just(IdStyle::Repo),
        Just(IdStyle::Path),
    ];
    let strategy = (
        any::<bool>(),
        any::<bool>(),
        id_styles,
        prop::sample::select(vec!["canon-a", "team/canon-b", "org/sub/canon-c"]),
        prop::sample::select(vec!["old-a", "legacy/old-b", "compat/v1/old-c"]),
        0usize..=3,
    );
    runner
        .run(
            &strategy,
            |(
                alias_before_canonical,
                dup_alias_second_wins,
                target_style,
                raw_target_id,
                shared_alias,
                extra_alias_count,
            )| {
                // `repo_owner/repo_name` requires exactly two segments.
                let (target_style, target_id) = match target_style {
                    IdStyle::Repo if !raw_target_id.contains('/') => {
                        (IdStyle::Repo, format!("org/{raw_target_id}"))
                    }
                    IdStyle::Repo if raw_target_id.matches('/').count() > 1 => {
                        (IdStyle::Name, raw_target_id.to_owned())
                    }
                    other => (other, raw_target_id.to_owned()),
                };
                let mut target_aliases = vec!["target-alias".to_owned()];
                for i in 0..extra_alias_count {
                    target_aliases.push(format!("extra-alias-{i}"));
                }

                let canonical_pkg = PackageEntry {
                    canonical_id: target_id.clone(),
                    id_style: target_style,
                    tag: "canonical-owner".into(),
                    aliases: target_aliases.clone(),
                };
                let colliding_alias_pkg = PackageEntry {
                    canonical_id: "other/holder".into(),
                    id_style: IdStyle::Name,
                    tag: "alias-holder".into(),
                    aliases: vec![target_id.clone(), shared_alias.into()],
                };
                let dup_first = PackageEntry {
                    canonical_id: "dup/pkg".into(),
                    id_style: IdStyle::Name,
                    tag: "dup-v1".into(),
                    aliases: vec!["dup-only-v1".into()],
                };
                let dup_second = PackageEntry {
                    canonical_id: "dup/pkg".into(),
                    id_style: IdStyle::Name,
                    tag: "dup-v2".into(),
                    aliases: if dup_alias_second_wins {
                        vec!["dup-only-v2".into(), shared_alias.into()]
                    } else {
                        vec!["dup-only-v2".into()]
                    },
                };

                let mut entries = if alias_before_canonical {
                    vec![colliding_alias_pkg, canonical_pkg]
                } else {
                    vec![canonical_pkg, colliding_alias_pkg]
                };
                entries.push(dup_first);
                entries.push(dup_second);

                let yaml = render_registry_yaml(&entries);
                let catalog = Catalog::new(vec![declared(yaml.as_bytes())]);

                let target_plan = catalog.plan(&request(&target_id, "1.0.0", None)).unwrap();
                prop_assert_eq!(&target_plan.source, &format!("acme:{target_id}"));
                prop_assert!(linux_url(&target_plan).contains("/canonical-owner/"));

                let expected_cmd = target_id.rsplit('/').next().unwrap();
                for alias in &target_aliases {
                    let alias_plan = catalog.plan(&request(alias, "1.0.0", None)).unwrap();
                    prop_assert_eq!(&alias_plan, &target_plan);
                    let execs = &alias_plan.releases[0].platforms
                        [&turborepo_setup::lock::Platform::LinuxX64Gnu]
                        .as_ref()
                        .unwrap()
                        .executables;
                    prop_assert_eq!(execs.keys().collect::<Vec<_>>(), vec![expected_cmd]);
                }

                for from in ["acme:target-alias".to_owned(), format!("acme:{target_id}")] {
                    let from_plan = catalog
                        .plan(&request("custom-name", "1.0.0", Some(&from)))
                        .unwrap();
                    prop_assert_eq!(&from_plan.source, &from);
                    prop_assert_eq!(&from_plan.releases, &target_plan.releases);
                }

                let dup_plan = catalog.plan(&request("dup/pkg", "1.0.0", None)).unwrap();
                prop_assert_eq!(&dup_plan.source, "acme:dup/pkg");
                prop_assert!(linux_url(&dup_plan).contains("/dup-v2/"));
                for alias in ["dup-only-v1", "dup-only-v2"] {
                    let via_alias = catalog.plan(&request(alias, "1.0.0", None)).unwrap();
                    prop_assert_eq!(&via_alias, &dup_plan);
                }

                let shared_plan = catalog.plan(&request(shared_alias, "1.0.0", None)).unwrap();
                if dup_alias_second_wins {
                    prop_assert_eq!(&shared_plan.source, "acme:dup/pkg");
                    prop_assert!(linux_url(&shared_plan).contains("/dup-v2/"));
                } else {
                    prop_assert_eq!(&shared_plan.source, "acme:other/holder");
                    prop_assert!(linux_url(&shared_plan).contains("/alias-holder/"));
                }

                let short_names = "short-target\ttarget-alias\nshort-dup\tdup-only-v1\n";
                let built_in =
                    Catalog::new(vec![Registry::aqua_for_tests(short_names, &yaml)]);
                let via_short = built_in
                    .plan(&request("short-target", "1.0.0", None))
                    .unwrap();
                prop_assert_eq!(&via_short.source, &format!("aqua:{target_id}"));
                prop_assert!(linux_url(&via_short).contains("/canonical-owner/"));
                let via_short_dup = built_in.plan(&request("short-dup", "1.0.0", None)).unwrap();
                prop_assert_eq!(&via_short_dup.source, "aqua:dup/pkg");
                prop_assert!(linux_url(&via_short_dup).contains("/dup-v2/"));

                if let Some(alias_leaf) = shared_alias.rsplit('/').next()
                    && alias_leaf != shared_alias
                {
                    let err = catalog
                        .plan(&request(alias_leaf, "1.0.0", None))
                        .unwrap_err();
                    prop_assert!(
                        matches!(&err, Error::UnknownName { candidates, .. } if candidates.is_empty()),
                        "{err:?}"
                    );
                }

                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn alias_resolution_and_canonical_source_contracts() {
    run_alias_resolution_contracts(32);
}

#[test]
#[ignore = "extended proptest exploration"]
fn alias_resolution_and_canonical_source_contracts_extended() {
    run_alias_resolution_contracts(128);
}

#[test]
fn unrecordable_package_name_is_rejected_with_guidance() {
    let unnamed =
        "packages:\n  - name: acme tools/cli~\n    type: http\n    url: https://e.test/cli\n    \
         aliases:\n      - name: cli\n";
    let catalog = Catalog::new(vec![declared(unnamed.as_bytes()), aqua()]);
    let error = catalog.plan(&request("cli", "1.0.0", None)).unwrap_err();
    assert!(
        matches!(&error, Error::UnrecordablePackage { tool, registry }
            if tool == "cli" && registry == "acme"),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("the registry \"acme\" knows \"cli\"") && message.contains("package ID"),
        "{message}"
    );
}

#[derive(Clone, Debug)]
struct RegistrySpec {
    name: String,
    broken: bool,
    tools: BTreeSet<String>,
}

fn registry_stack_strategy() -> impl Strategy<Value = (Vec<RegistrySpec>, String, Option<usize>)> {
    let tool_universe = prop::sample::select(vec!["alpha", "beta", "gamma", "delta"]);
    let reg_names = ["first", "second", "third", "fourth"];
    let stack = (1usize..=4).prop_flat_map(move |count| {
        prop::collection::vec(
            (
                any::<bool>(),
                prop::collection::btree_set(tool_universe.clone(), 1..=3),
            ),
            count..=count,
        )
        .prop_map(move |items| {
            items
                .into_iter()
                .enumerate()
                .map(|(i, (broken, tools))| RegistrySpec {
                    name: reg_names[i].to_owned(),
                    broken,
                    tools: tools.into_iter().map(str::to_owned).collect(),
                })
                .collect::<Vec<_>>()
        })
    });
    let query = prop::sample::select(vec!["alpha", "beta", "gamma", "delta", "missing"])
        .prop_map(str::to_owned);
    (stack, query, prop::option::of(0usize..4))
}

fn run_registry_order_and_lazy_reads(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(file!(), cases));
    runner
        .run(
            &registry_stack_strategy(),
            |(specs, query, explicit_target)| {
                let reads: Vec<Cell<usize>> = specs.iter().map(|_| Cell::new(0)).collect();
                let yamls: Vec<Vec<u8>> = specs
                    .iter()
                    .map(|spec| {
                        if spec.broken {
                            b"packages: [".to_vec()
                        } else {
                            let mut yaml = String::from("packages:\n");
                            for tool in &spec.tools {
                                yaml.push_str(&format!(
                                    "  - name: {tool}\n    type: http\n    \
                                     url: https://downloads.example.test/{}/{tool}-{{{{.OS}}}}\n    \
                                     format: raw\n",
                                    spec.name
                                ));
                            }
                            yaml.into_bytes()
                        }
                    })
                    .collect();

                let build_catalog = || {
                    let registries = specs
                        .iter()
                        .enumerate()
                        .map(|(i, spec)| {
                            let bytes = yamls[i].clone();
                            let count = &reads[i];
                            Registry::declared(&spec.name, "tools/registry.yaml", move |_| {
                                count.set(count.get() + 1);
                                Ok(bytes.clone())
                            })
                        })
                        .collect();
                    Catalog::new(registries)
                };

                let catalog = build_catalog();
                let result = catalog.plan(&request(&query, "1.0.0", None));
                let first_event = specs
                    .iter()
                    .enumerate()
                    .find(|(_, spec)| spec.broken || spec.tools.contains(&query));

                match first_event {
                    Some((idx, spec)) if spec.broken => {
                        prop_assert!(
                            matches!(
                                &result,
                                Err(Error::Registry {
                                    registry,
                                    problem: Problem::Malformed { .. },
                                    ..
                                }) if registry == &spec.name
                            ),
                            "expected malformed registry error for {}: {result:?}",
                            spec.name
                        );
                        for r in reads.iter().take(idx + 1) {
                            prop_assert_eq!(r.get(), 1);
                        }
                        for r in &reads[(idx + 1)..] {
                            prop_assert_eq!(r.get(), 0);
                        }
                    }
                    Some((idx, spec)) => {
                        let plan = result.unwrap();
                        prop_assert_eq!(&plan.source, &format!("{}:{query}", spec.name));
                        let url = linux_url(&plan);
                        let expected_segment = format!("/{}/", spec.name);
                        prop_assert!(
                            url.contains(&expected_segment),
                            "expected {url} to contain {expected_segment}"
                        );
                        for r in reads.iter().take(idx + 1) {
                            prop_assert_eq!(r.get(), 1);
                        }
                        for r in &reads[(idx + 1)..] {
                            prop_assert_eq!(r.get(), 0);
                        }
                    }
                    None => {
                        let expected_names: Vec<_> =
                            specs.iter().map(|s| s.name.clone()).collect();
                        prop_assert!(
                            matches!(
                                &result,
                                Err(Error::UnknownName { registries, .. })
                                    if registries == &expected_names
                            ),
                            "expected UnknownName with {expected_names:?}: {result:?}"
                        );
                        for r in &reads {
                            prop_assert_eq!(r.get(), 1);
                        }
                    }
                }

                for r in &reads {
                    r.set(0);
                }
                let catalog = build_catalog();
                if let Some(target_idx) = explicit_target {
                    let (target_name, exists) = match specs.get(target_idx) {
                        Some(spec) => (spec.name.as_str(), true),
                        None => ("unlisted", false),
                    };
                    let from = format!("{target_name}:{query}");
                    let from_result = catalog.plan(&request("tool", "1.0.0", Some(&from)));
                    if !exists {
                        prop_assert!(
                            matches!(
                                &from_result,
                                Err(Error::UnknownRegistry { from: named, .. }) if named == &from
                            ),
                            "expected UnknownRegistry for {from}: {from_result:?}"
                        );
                        for r in &reads {
                            prop_assert_eq!(r.get(), 0);
                        }
                    } else {
                        let spec = &specs[target_idx];
                        if spec.broken {
                            prop_assert!(
                                matches!(
                                    &from_result,
                                    Err(Error::Registry { registry, .. }) if registry == &spec.name
                                ),
                                "expected broken registry {}: {from_result:?}",
                                spec.name
                            );
                        } else if spec.tools.contains(&query) {
                            let plan = from_result.unwrap();
                            prop_assert_eq!(&plan.source, &from);
                            let url = linux_url(&plan);
                            let expected_segment = format!("/{}/", spec.name);
                            prop_assert!(
                                url.contains(&expected_segment),
                                "expected {url} to contain {expected_segment}"
                            );
                        } else {
                            prop_assert!(
                                matches!(
                                    &from_result,
                                    Err(Error::UnknownPackage { registry, package, .. })
                                        if registry == &spec.name && package == &query
                                ),
                                "expected UnknownPackage for {from}: {from_result:?}"
                            );
                        }
                        for (i, r) in reads.iter().enumerate() {
                            prop_assert_eq!(r.get(), usize::from(i == target_idx));
                        }
                    }
                }

                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn registry_order_precedence_and_lazy_reads_hold_across_generated_stacks() {
    run_registry_order_and_lazy_reads(48);
}

#[test]
#[ignore = "extended proptest exploration"]
fn registry_order_precedence_and_lazy_reads_hold_across_generated_stacks_extended() {
    run_registry_order_and_lazy_reads(256);
}

#[test]
fn from_reaches_only_the_registry_it_names() {
    let catalog = Catalog::new(vec![acme(), aqua()]);
    let plan = |from: &str| catalog.plan(&request("tool", "1.0.0", Some(from)));

    let built_in = plan("aqua:example/raw").unwrap();
    assert_eq!(built_in.source, "aqua:example/raw");
    assert!(linux_url(&built_in).starts_with("https://github.com/example/raw/"));
    assert_eq!(plan("acme:raw").unwrap().source, "acme:raw");
    let nested = plan("acme:team/deploy-tool").unwrap();
    assert_eq!(nested.source, "acme:team/deploy-tool");

    for (from, registry, package) in [
        ("acme:example/raw", "acme", "example/raw"),
        ("aqua:acme-cli", "aqua", "acme-cli"),
        ("aqua:raw", "aqua", "raw"),
    ] {
        let error = plan(from).unwrap_err();
        assert!(
            matches!(&error, Error::UnknownPackage { registry: r, package: p, .. }
                if r == registry && p == package),
            "{from}: {error:?}"
        );
        assert!(
            error.to_string().contains(&format!("{registry:?}"))
                && error.to_string().contains(&format!("no entry {package:?}")),
            "{error}"
        );
    }

    for (catalog, from) in [
        (Catalog::new(vec![acme(), aqua()]), "other:raw"),
        (Catalog::new(vec![acme()]), "aqua:example/raw"),
        (Catalog::new(Vec::new()), "aqua:example/raw"),
    ] {
        let error = catalog
            .plan(&request("tool", "1.0.0", Some(from)))
            .unwrap_err();
        assert!(
            matches!(&error, Error::UnknownRegistry { tool, from: named }
                if tool == "tool" && named == from),
            "{from}: {error:?}"
        );
    }
}

#[test]
fn an_unknown_name_lists_the_registries_that_were_asked_in_order() {
    let catalog = Catalog::new(vec![acme(), aqua()]);
    let error = catalog
        .plan(&request("deploy-tool", "2.0.0", None))
        .unwrap_err();
    assert!(
        matches!(&error, Error::UnknownName { tool, registries, candidates, .. }
            if tool == "deploy-tool"
                && registries == &["acme".to_owned(), "aqua".to_owned()]
                && candidates == &["acme:team/deploy-tool".to_owned()]),
        "{error:?}"
    );
    let message = error.to_string();
    for part in [
        "\"deploy-tool\" is not a tool name",
        "in order: acme, aqua",
        "\"acme:team/deploy-tool\"",
        "{ \"version\": \"2.0.0\", \"from\": \"<registry>:<package ID>\" }",
        "{ \"version\": \"2.0.0\", \"artifacts\": { ... } }",
    ] {
        assert!(message.contains(part), "{part}: {message}");
    }

    let both = Catalog::new(vec![aqua(), acme()]);
    let error = both.plan(&request("xz", "5.8.1", None)).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("in order: aqua, acme"), "{message}");
    assert!(message.contains("\"aqua:example/xz\""), "{message}");

    let alone = Catalog::new(vec![acme()]);
    let message = alone
        .plan(&request("xz", "5.8.1", None))
        .unwrap_err()
        .to_string();
    assert!(message.contains("the registry \"acme\" knows"), "{message}");
    assert!(
        message.contains("\"from\": \"acme:<package ID>\""),
        "{message}"
    );
    assert!(!message.contains("aqua"), "{message}");

    let none = Catalog::new(Vec::new());
    let message = none
        .plan(&request("jq", "1.8.2", None))
        .unwrap_err()
        .to_string();
    assert!(message.contains("setup.registries is empty"), "{message}");
    assert!(message.contains("\"artifacts\""), "{message}");
    assert!(!message.contains("\"from\""), "{message}");

    // Single built-in registry reports exact candidate IDs, hides the candidate
    // line when none match, and prints `aqua:<package ID>` guidance.
    let unnamed_aqua = Catalog::new(vec![Registry::aqua_for_tests("", plan::tests::REGISTRY)]);
    let error = unnamed_aqua
        .plan(&request("raw", "1.0.0", None))
        .unwrap_err();
    assert!(
        matches!(&error, Error::UnknownName { candidates, .. }
            if candidates == &["aqua:example/raw".to_owned(), "aqua:other/raw".to_owned()]),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("\"from\": \"aqua:<package ID>\""),
        "{message}"
    );
    assert!(message.contains("\"artifacts\""), "{message}");

    let error = Catalog::new(vec![aqua()])
        .plan(&request("zzz-no-such-tool", "1.0.0", None))
        .unwrap_err();
    assert!(
        matches!(&error, Error::UnknownName { candidates, .. } if candidates.is_empty()),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("\"zzz-no-such-tool\" is not a tool name"),
        "{message}"
    );
    assert!(!message.contains("Entries with that name"), "{message}");
}

/// The registry `acme` with this text, counting how often it is read.
fn counted<'a>(yaml: &'a [u8], reads: &'a std::cell::Cell<usize>) -> Registry<'a> {
    Registry::declared("acme", "tools/registry.yaml", move |_| {
        reads.set(reads.get() + 1);
        Ok(yaml.to_vec())
    })
}

#[test]
fn a_lookup_reads_only_the_registries_it_asks_and_each_at_most_once() {
    const BROKEN: &[u8] = b"packages: [";
    let plan = |catalog: &Catalog, id: &str, from: Option<&str>| {
        let plan = catalog.plan(&request(id, "1.0.0", from));
        plan.map(|plan| plan.source)
    };
    let names_acme = |error: Error| {
        assert!(
            matches!(&error, Error::Registry { registry, origin, problem: Problem::Malformed { .. } }
                if registry == "acme" && origin == "tools/registry.yaml"),
            "{error:?}"
        );
    };

    let reads = std::cell::Cell::new(0);
    let behind = Catalog::new(vec![aqua(), counted(BROKEN, &reads)]);
    assert_eq!(plan(&behind, "raw", None).unwrap(), "aqua:example/raw");
    let from = Some("aqua:example/http-tool");
    assert_eq!(
        plan(&behind, "tool", from).unwrap(),
        "aqua:example/http-tool"
    );
    assert_eq!(reads.get(), 0);
    names_acme(plan(&behind, "acme-cli", None).unwrap_err());
    names_acme(plan(&behind, "tool", Some("acme:acme-cli")).unwrap_err());
    assert_eq!(reads.get(), 1);

    let reads = std::cell::Cell::new(0);
    let in_front = Catalog::new(vec![counted(BROKEN, &reads), aqua()]);
    assert_eq!(
        plan(&in_front, "tool", from).unwrap(),
        "aqua:example/http-tool"
    );
    assert_eq!(reads.get(), 0);
    names_acme(plan(&in_front, "raw", None).unwrap_err());
    names_acme(plan(&in_front, "raw", None).unwrap_err());
    assert_eq!(reads.get(), 1);

    let reads = std::cell::Cell::new(0);
    let working = Catalog::new(vec![counted(ACME.as_bytes(), &reads), aqua()]);
    assert_eq!(reads.get(), 0);
    assert_eq!(plan(&working, "acme-cli", None).unwrap(), "acme:acme-cli");
    assert_eq!(
        plan(&working, "http-tool", None).unwrap(),
        "aqua:example/http-tool"
    );
    assert_eq!(
        plan(&working, "tool", Some("acme:raw")).unwrap(),
        "acme:raw"
    );
    assert!(plan(&working, "nothing", None).is_err());
    assert_eq!(reads.get(), 1);

    let unreadable = || Registry::aqua_for_tests("raw\texample/raw\n", "packages: [");
    let names_aqua = |error: Error| {
        let message = error.to_string();
        let expected = "cannot use the registry \"aqua\" (built into turbo): ";
        assert!(message.starts_with(expected), "{message}");
    };
    let in_front = Catalog::new(vec![unreadable(), acme()]);
    assert_eq!(plan(&in_front, "acme-cli", None).unwrap(), "acme:acme-cli");
    assert_eq!(
        plan(&in_front, "tool", Some("acme:raw")).unwrap(),
        "acme:raw"
    );
    names_aqua(plan(&in_front, "raw", None).unwrap_err());
    let behind = Catalog::new(vec![acme(), unreadable()]);
    assert_eq!(plan(&behind, "raw", None).unwrap(), "acme:raw");
    names_aqua(plan(&behind, "tool", Some("aqua:example/raw")).unwrap_err());
}

#[test]
fn a_registry_whose_source_fails_says_how() {
    use std::io::ErrorKind;

    for (kind, expected, shown) in [
        (ErrorKind::NotFound, Problem::Missing, "it does not exist"),
        (
            ErrorKind::FileTooLarge,
            Problem::TooLarge(MAX_REGISTRY_BYTES),
            "it is larger than 16 MiB",
        ),
        (
            ErrorKind::PermissionDenied,
            Problem::Unreadable("permission denied".into()),
            "it cannot be read: permission denied",
        ),
    ] {
        let registry = Registry::declared("acme", "tools/registry.yaml", move |limit| {
            assert_eq!(limit, MAX_REGISTRY_BYTES);
            Err(kind.into())
        });
        let catalog = Catalog::new(vec![registry]);
        let error = catalog.plan(&request("tool", "1.0.0", None)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("cannot use the registry \"acme\" (tools/registry.yaml): {shown}")
        );
        assert!(
            matches!(&error, Error::Registry { problem, .. } if problem == &expected),
            "{error:?}"
        );
    }
}

/// Why the registry `acme` with these bytes cannot be used.
fn problem(bytes: &[u8]) -> Problem {
    let catalog = Catalog::new(vec![declared(bytes)]);
    let Err(error) = catalog.plan(&request("tool", "1.0.0", None)) else {
        panic!(
            "the registry was accepted: {}",
            String::from_utf8_lossy(bytes)
        );
    };
    let message = error.to_string();
    assert!(
        message.starts_with("cannot use the registry \"acme\" (tools/registry.yaml): "),
        "{message}"
    );
    match error {
        Error::Registry {
            registry, problem, ..
        } if registry == "acme" => problem,
        error => panic!("{error:?}"),
    }
}

fn limit(yaml: &str) -> Limit {
    limit_of(&declared(yaml.as_bytes()))
}

/// A registry of one package, `tool`, with these fields.
fn tool(fields: &str) -> String {
    format!("packages:\n  - name: tool\n    type: http\n    format: raw\n{fields}")
}

/// The plan of `tool` 1.0.0 from the registry `acme` with this text.
fn planned(yaml: &str) -> Plan {
    let catalog = Catalog::new(vec![declared(yaml.as_bytes())]);
    let plan = catalog.plan(&request("tool", "1.0.0", None));
    plan.unwrap_or_else(|error| panic!("{error}: {yaml}"))
}

#[test]
fn registry_bytes_are_refused_by_name_before_the_recipe_reader_sees_them() {
    let large = vec![b'#'; MAX_REGISTRY_BYTES + 1];
    assert_eq!(problem(&large), Problem::TooLarge(MAX_REGISTRY_BYTES));
    assert_eq!(problem(&large).to_string(), "it is larger than 16 MiB");
    assert_eq!(
        problem(b"packages:\n  - name: \xff\xfe\n"),
        Problem::NotUtf8
    );
    assert_eq!(problem(b"packages: []\n"), Problem::NoPackages);
    for (yaml, line) in [
        ("packages: [\n  - name: {", 2),
        ("packages: 7\n", 1),
        ("packages:\n  - name: tool\n    type: unknown\n", 3),
    ] {
        let found = problem(yaml.as_bytes());
        assert!(
            matches!(found, Problem::Malformed { at: Some(Position { line: at, .. }) } if at == line),
            "{yaml}: {found:?}"
        );
    }

    let at_the_limit = [
        ACME.as_bytes(),
        &vec![b'\n'; MAX_REGISTRY_BYTES - ACME.len()],
    ]
    .concat();
    let catalog = Catalog::new(vec![declared(&at_the_limit)]);
    assert!(catalog.plan(&request("acme-cli", "1.0.0", None)).is_ok());
}

#[test]
fn binary_yaml_preserves_newlines_suffixes_and_node_boundaries() {
    let binary = "aHR0cHM6Ly9lLnRlc3QvdG9vbA==";
    for fields in [
        format!("    url: !!binary {binary}\n    version_constraint: true\n"),
        format!("    url: !!binary {binary} # comment\n    version_constraint: true\n"),
        format!("    url: !!binary |\n      {binary}\n"),
    ] {
        let plan = planned(&tool(&fields));
        assert_eq!(linux_url(&plan), "https://e.test/tool", "{fields}");
    }

    let flow = format!(
        "packages:\n  - {{name: tool, type: http, url: !!binary \"{binary}\", format: raw}}\n"
    );
    assert_eq!(linux_url(&planned(&flow)), "https://e.test/tool");

    for flow_plain in [
        format!("packages:\n  - {{name: tool, type: http, url: !!binary {binary}, format: raw}}\n"),
        format!("packages:\n  - {{name: tool, type: http, format: raw, url: !!binary {binary}}}\n"),
    ] {
        assert_eq!(
            linux_url(&planned(&flow_plain)),
            "https://e.test/tool",
            "{flow_plain}"
        );
    }

    for flow_two in [
        format!(
            "packages:\n  - {{name: !!binary dG9vbA==, type: http, url: !!binary {binary}, \
             format: raw}}\n"
        ),
        format!(
            "packages:\n  - {{name: !!binary \"dG9vbA==\", type: http, url: !!binary \
             \"{binary}\", format: raw}}\n"
        ),
    ] {
        assert_eq!(
            linux_url(&planned(&flow_two)),
            "https://e.test/tool",
            "{flow_two}"
        );
    }

    let (first, rest) = ("aHR0cHM6Ly9lLnRl", "c3QvdG9vbA==");
    for fields in [
        format!("    url: !!binary \"{first}\n      {rest}\"\n    version_constraint: true\n"),
        format!("    url: !!binary '{first}\n      {rest}'\n    version_constraint: true\n"),
        format!("    url: !!binary {first}\n      {rest}\n    version_constraint: true\n"),
        format!(
            "    url: !!binary {first}\n      {rest} # comment\n    version_constraint: true\n"
        ),
    ] {
        let plan = planned(&tool(&fields));
        assert_eq!(linux_url(&plan), "https://e.test/tool", "{fields}");
    }
    let flow_multiline = format!(
        "packages:\n  - {{name: tool, type: http, url: !!binary \"{first}\n      {rest}\", \
         format: raw}}\n"
    );
    assert_eq!(linux_url(&planned(&flow_multiline)), "https://e.test/tool");
    let multiline_suffix = format!(
        "packages:\n  - {{url: !!binary \"{first}\n      {rest}\", name: !!binary dG9vbA==, type: \
         http, format: raw}}\n"
    );
    assert_eq!(
        linux_url(&planned(&multiline_suffix)),
        "https://e.test/tool"
    );

    let unsealed = "packages:\n  - name: !!binary 'dG9vbA==\n";
    let found = problem(unsealed.as_bytes());
    assert!(
        matches!(
            found,
            Problem::Malformed {
                at: Some(Position { line: 2, .. })
            }
        ),
        "{found:?}"
    );

    let with_block_description = r#"packages:
  - description: |
      text
    name: !!binary "dG9vbA=="
    type: http
    format: raw
    url: https://e.test/tool
"#;
    assert_eq!(
        linux_url(&planned(with_block_description)),
        "https://e.test/tool"
    );

    for description in [
        "    description: Convert !!binary blobs\n",
        "    description: Convert, !!binary blobs\n",
        "    description: Convert - !!binary blobs\n",
        "    description: |\n      Convert !!binary blobs\n",
        "    description: |\n      !!binary blobs\n",
        "    description: >-\n      !!binary blobs\n",
    ] {
        let plan = planned(&tool(&format!(
            "{description}    url: https://e.test/tool\n"
        )));
        assert_eq!(linux_url(&plan), "https://e.test/tool", "{description}");
    }
}

#[test]
fn text_with_a_template_tag_is_checked_as_the_recipe_reader_decodes_it() {
    // Each of these reaches the reader's template lexer as `{{ aé b }}`, which
    // it cannot slice.
    let binary = "aHR0cHM6Ly9lLnRlc3Qve3sgYcOpIGIgfX0=";
    for (case, fields) in [
        ("as written", "    url: https://e.test/{{ a\u{e9} b }}\n"),
        ("an escaped character", "    url: \"https://e.test/{{ a\\u00e9 b }}\"\n"),
        ("escaped braces", "    url: \"https://e.test/\\x7b\\x7b a\u{e9} b }}\"\n"),
        ("an escaped line break", "    url: \"https://e.test/{\\\n      { a\u{e9} b }}\"\n"),
        ("a folded scalar", "    url: >-\n      https://e.test/{{\n      a\u{e9} b }}\n"),
        ("base64", &format!("    url: !!binary {binary}\n")),
        ("a file source", "    url: https://e.test/tool\n    files:\n      - name: tool\n        src: \"{{ a\\u00e9 b }}\"\n"),
        ("a platform override", "    url: https://e.test/tool\n    overrides:\n      - goos: linux\n        url: \"https://e.test/{{ a\\u00e9 b }}\"\n"),
        ("a checksum", "    url: https://e.test/tool\n    checksum:\n      asset: \"{{ a\\u00e9 b }}\"\n"),
        ("a key", "    url: https://e.test/tool\n    replacements:\n      \"{{ a\\u00e9 b }}\": x\n"),
    ] {
        assert_eq!(limit(&tool(fields)), Limit::TemplateNotAscii, "{case}");
    }
    let anchored =
        "shared: &url \"https://e.test/{{ a\\u00e9 b }}\"\npackages:\n  - name: tool\n    type: \
         http\n    url: *url\n";
    assert_eq!(limit(anchored), Limit::TemplateNotAscii);
    let merged = "shared: &shared\n  url: \"https://e.test/{{ a\\u00e9 b }}\"\npackages:\n  - \
                  name: tool\n    type: http\n    <<: *shared\n";
    assert_eq!(limit(merged), Limit::TemplateNotAscii);

    let found = problem(tool("    url: \"https://e.test/{{ a\\u00e9 b }}\"\n").as_bytes());
    assert_eq!(
        found.to_string(),
        "text with a template tag has a character that is not ASCII (line 5, column 10)"
    );

    // The lexer recurses once for each parenthesis.
    let nested = |depth: usize| {
        let (open, close) = ("(".repeat(depth), ")".repeat(depth));
        tool(&format!(
            "    url: https://e.test/{{{{{open}.Version{close}}}}}\n"
        ))
    };
    assert_eq!(limit(&nested(600)), Limit::TemplateTooLong);
    let deepest = planned(&nested(498));
    assert_eq!(linux_url(&deepest), "https://e.test/v1.0.0");
}

#[test]
fn text_the_recipe_reader_never_renders_can_be_any_text() {
    let fields = "    description: \"caf\u{e9} \\u00e9 }} \u{1f980}\"\n    url: \
                  https://e.test/{{.OS}}/tool\n    link: https://e.test/caf\u{e9}/{\n";
    let plan = planned(&tool(fields));
    assert_eq!(linux_url(&plan), "https://e.test/linux/tool");

    let unclosed = "    url: https://e.test/{{.OS\n    description: \"\u{e9} }}\"\n";
    let plan = planned(&tool(unclosed));
    let linux = &plan.releases[0].platforms[&turborepo_setup::lock::Platform::LinuxX64Gnu];
    assert!(linux.is_ok(), "{linux:?}");
}

#[test]
fn an_error_about_a_registry_says_where_its_fault_is_and_never_shows_its_text() {
    const MARKER: &str = "MARKER-s3cret";
    for (yaml, line) in [
        (format!("packages:\n  - name: {MARKER}\n   bad: [\n"), 3),
        (format!("packages: \"{MARKER}\"\n"), 1),
        (
            format!("packages:\n  - name: tool\n    type: {MARKER}\n"),
            3,
        ),
        (format!("{MARKER}: [1, 2]\n"), 1),
        (
            format!("packages:\n  - name: tool\n    {MARKER}: !!int {MARKER}\n"),
            3,
        ),
        (
            tool(&format!(
                "    url: \"https://e.test/{{{{ {MARKER}\\u00e9 }}}}\"\n"
            )),
            5,
        ),
        (
            tool(&format!(
                "    url: https://e.test/tool\n    version_constraint: {MARKER}(Version)\n"
            )),
            6,
        ),
    ] {
        let catalog = Catalog::new(vec![declared(yaml.as_bytes())]);
        let error = catalog.plan(&request("tool", "1.0.0", None)).unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("cannot use the registry \"acme\" (tools/registry.yaml): ")
                && message.contains(&format!(" (line {line}, column ")),
            "{message}"
        );
        assert!(!message.contains(MARKER), "{message}");
        assert!(!format!("{error:?}").contains(MARKER), "{error:?}");
    }
}

/// `tool`, released as `matched` when `constraint` holds for the version.
fn constrained(key: &str, constraint: &str) -> String {
    let constraint = serde_json::to_string(constraint).unwrap();
    tool(&format!(
        "    url: https://e.test/default\n    version_constraint: \"false\"\n    \
         version_overrides:\n      - {key}: {constraint}\n        url: https://e.test/matched\n"
    ))
}

#[test]
fn version_expressions_use_only_the_vocabulary_of_the_bundled_registry() {
    for (constraint, expected) in [
        ("0..99999999999", Limit::ExpressionVocabulary),
        ("Version in 0..9", Limit::ExpressionVocabulary),
        ("Version in [\"a\"]..[\"b\"]", Limit::ExpressionVocabulary),
        ("len(Version) > 0", Limit::ExpressionVocabulary),
        ("Version == 'v1.0.0'", Limit::ExpressionVocabulary),
        ("Version == `v1.0.0`", Limit::ExpressionVocabulary),
        ("Version == \"v1.0.0", Limit::ExpressionVocabulary),
        ("Version == \"v1.0.0\\", Limit::ExpressionVocabulary),
        (
            "Version == \"caf\u{e9}\" or caf\u{e9}",
            Limit::ExpressionVocabulary,
        ),
        ("true /* 0..9 */", Limit::ExpressionVocabulary),
        (
            &format!("true{}", " or true".repeat(64)),
            Limit::ExpressionTooLong,
        ),
        (
            &format!("Version in {}\"v1.0.0\"{}", "[".repeat(17), "]".repeat(17)),
            Limit::ExpressionTooDeep,
        ),
    ] {
        for key in ["version_constraint", "version_filter"] {
            let found = limit(&constrained(key, constraint));
            assert_eq!(found, expected, "{key}: {constraint}");
        }
    }
    // Nested `any` takes time exponential in its depth, and only a constraint
    // is evaluated.
    let nested = "let words = [\"\", \"\"]; any(words, {any(words, {false})})";
    let found = limit(&constrained("version_constraint", nested));
    assert_eq!(found, Limit::ExpressionVocabulary);
    let on_the_package = tool("    url: https://e.test/tool\n    version_constraint: 0..9\n");
    assert_eq!(limit(&on_the_package), Limit::ExpressionVocabulary);
    let on_a_platform = tool(
        "    url: https://e.test/tool\n    overrides:\n      - goos: linux\n        \
         version_constraint: 0..9\n",
    );
    assert_eq!(limit(&on_a_platform), Limit::ExpressionVocabulary);

    let encoded = tool("    url: https://e.test/tool\n    version_constraint: !!binary MC4uOQ==\n");
    assert_eq!(limit(&encoded), Limit::ExpressionVocabulary);
    let aliased = format!(
        "range: &range 0..9\n{}",
        tool("    url: https://e.test/tool\n    version_constraint: *range\n")
    );
    assert_eq!(limit(&aliased), Limit::ExpressionVocabulary);
    let merged = format!(
        "shared:\n  - &ranged\n    version_filter: 0..9\n{}",
        tool("    url: https://e.test/tool\n    <<: *ranged\n")
    );
    assert_eq!(limit(&merged), Limit::ExpressionVocabulary);

    // The reader takes a node with a tag of its own as a mapping from the
    // tag to the node, so the tag would be a key that the text never had.
    let tagged = tool(
        "    url: https://e.test/default\n    version_constraint: \"false\"\n    \
         version_overrides:\n      - !version_constraint 0..9\n",
    );
    let found = problem(tagged.as_bytes());
    assert!(
        matches!(
            found,
            Problem::Malformed {
                at: Some(Position { line: 8, .. })
            }
        ),
        "{found:?}"
    );

    for (constraint, matches) in [
        ("true", true),
        ("semver(\">= 1.0.0, < 2.0.0\")", true),
        (
            "semver(\"< 1.0.0\") or Version in [\"v1.0.0\", \"v3\"]",
            true,
        ),
        ("semver(\"< 1.0.0\") || Version == \"v0.1.0\"", false),
        (
            "not (Version startsWith \"v\") and Version != \"1.0.0\"",
            false,
        ),
        (
            "Version matches \"^v\\\\d+\\\\..*$\" && Version endsWith \"0\"",
            true,
        ),
        ("Version contains \"..\"", false),
        (
            &format!("Version in {}\"v1.0.0\"{}", "[".repeat(16), "]".repeat(16)),
            false,
        ),
    ] {
        let plan = planned(&constrained("version_constraint", constraint));
        let expected = match matches {
            true => "https://e.test/matched",
            false => "https://e.test/default",
        };
        assert_eq!(linux_url(&plan), expected, "{constraint}");
    }

    let filter = "let words = [\"lsp\", \"nightly\"];\nnot any(words, {Version matches #})\n";
    planned(&constrained("version_filter", filter));
}

#[test]
fn a_package_has_at_most_32_version_prefixes() {
    let prefixed = |prefixes: usize| {
        let overrides: String = (0..prefixes)
            .flat_map(|prefix| [prefix, prefix])
            .map(|prefix| {
                format!(
                    "      - version_constraint: \"false\"\n        version_prefix: p{prefix}-\n"
                )
            })
            .collect();
        format!(
            "{}{}",
            tool(&format!(
                "    url: https://e.test/tool\n    version_constraint: \"true\"\n    \
                 version_overrides:\n{overrides}"
            )),
            "  - name: other\n    version_prefix: other-\n",
        )
    };
    assert_eq!(limit(&prefixed(33)), Limit::VersionPrefixes);
    let plan = planned(&prefixed(32));
    assert_eq!(plan.releases.len(), 32 * 2 + 2);

    let aliased = |prefixes: usize| {
        let shared: String = (0..prefixes)
            .map(|prefix| format!("  - &p{prefix}\n    version_prefix: p{prefix}-\n"))
            .collect();
        let overrides: String = (0..prefixes)
            .map(|prefix| format!("      - *p{prefix}\n"))
            .collect();
        let fields = format!("    url: https://e.test/tool\n    version_overrides:\n{overrides}");
        format!("shared:\n{shared}{}", tool(&fields))
    };
    assert_eq!(limit(&aliased(33)), Limit::VersionPrefixes);
    assert_eq!(planned(&aliased(32)).releases.len(), 32 * 2 + 2);
}

#[test]
fn a_version_prefix_is_a_release_name_prefix() {
    let prefixed = |prefix: &str| {
        tool(&format!(
            "    url: https://e.test/tool\n    version_prefix: {prefix}\n"
        ))
    };
    assert_eq!(
        limit(&prefixed(&"p".repeat(129))),
        Limit::VersionPrefixTooLong
    );
    assert_eq!(planned(&prefixed(&"p".repeat(128))).releases.len(), 4);
}

#[test]
fn package_ids_are_bounded_before_the_alias_index_is_built() {
    use turborepo_turbo_json::MAX_PACKAGE_ID_BYTES;

    let registry = |name: &str| {
        format!(
            "packages:\n  - name: {name}\n    type: http\n    url: https://e.test/tool\n    \
             format: raw\n    aliases:\n      - name: old\n"
        )
    };
    let longest = "a".repeat(MAX_PACKAGE_ID_BYTES);
    let accepted = registry(&longest);
    let accepted = declared(accepted.as_bytes());
    assert!(accepted.recipes().is_ok());

    let too_long = "a".repeat(MAX_PACKAGE_ID_BYTES + 1);
    let rejected = registry(&too_long);
    assert_eq!(
        problem(rejected.as_bytes()),
        Problem::Limit {
            limit: Limit::PackageIdTooLong,
            at: None,
        }
    );

    let repository = format!(
        "packages:\n  - type: http\n    repo_owner: {}\n    repo_name: {}\n    url: https://e.test/tool\n    format: raw\n",
        "o".repeat(200),
        "n".repeat(100),
    );
    assert_eq!(
        problem(repository.as_bytes()),
        Problem::Limit {
            limit: Limit::PackageIdTooLong,
            at: None,
        }
    );
}

#[test]
fn a_registry_has_at_most_4096_aliases() {
    let aliases = |count: usize| {
        let entries: String = (0..count)
            .map(|i| format!("      - name: a{i}\n"))
            .collect();
        format!(
            "packages:\n  - name: tool\n    type: http\n    url: https://e.test/tool\n    format: \
             raw\n    aliases:\n{entries}"
        )
    };
    assert_eq!(limit(&aliases(4097)), Limit::AliasesTooMany);
    let accepted = aliases(4096);
    let accepted = declared(accepted.as_bytes());
    assert!(accepted.recipes().is_ok());
}

#[test]
fn aliases_from_anchors_count_toward_the_limit() {
    let shared: String = (0..64).map(|i| format!("      - name: a{i}\n")).collect();
    let mut yaml = format!(
        "packages:\n  - name: first\n    type: http\n    url: https://e.test/tool\n    format: \
         raw\n    aliases: &shared\n{shared}"
    );
    for i in 0..65 {
        yaml.push_str(&format!(
            "  - name: p{i}\n    type: http\n    url: https://e.test/tool\n    format: raw\n    \
             aliases: *shared\n"
        ));
    }
    assert_eq!(limit(&yaml), Limit::AliasesTooMany);
}

#[test]
fn the_bundled_registry_is_within_the_limits_that_loading_checks() {
    let yaml = bundled_yaml();
    assert!(yaml.len() > 1 << 20, "{}", yaml.len());
    assert!(bundled_recipes().all().count() > 2000);
    for (was, now) in [
        (
            "version_constraint: semver(",
            "version_constraint: semverNew(",
        ),
        ("version_filter: not (", "version_filter: 1..2 or not ("),
    ] {
        assert!(yaml.contains(was), "{was}");
        let changed = yaml.replacen(was, now, 1);
        assert_eq!(
            limit_of(&Registry::aqua_for_tests("", &changed)),
            Limit::ExpressionVocabulary,
            "{was}"
        );
    }
}

fn limit_of(registry: &Registry<'_>) -> Limit {
    match registry.recipes().map(|_| ()) {
        Err(Error::Registry {
            problem: Problem::Limit { limit, at: Some(_) },
            ..
        }) => limit,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_private_recipe_is_left_out_because_its_download_needs_a_login() {
    let catalog = Catalog::new(vec![acme()]);
    let plan = catalog.plan(&request("vault", "1.0.0", None)).unwrap();
    assert_eq!(plan.source, "acme:vault");
    for release in &plan.releases {
        for (platform, planned) in &release.platforms {
            assert_eq!(planned, &Err(Unavailable::Login), "{platform:?}");
        }
    }
    let reason = Unavailable::Login.to_string();
    assert!(
        reason.contains("login") && reason.contains("not support"),
        "{reason}"
    );
}
