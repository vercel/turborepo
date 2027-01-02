//! Framework detection and configuration inference for Turborepo.
//! Automatically identifies JavaScript frameworks and what environment
//! variables impact it.

use std::{collections::HashMap, sync::OnceLock};

use serde::Deserialize;
use turborepo_repository::{
    external_resolution::PackageExternalDeclarations, relationships::DependencyKind,
};

#[derive(Debug, PartialEq, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
enum Strategy {
    All,
    Some,
}

#[derive(Debug, PartialEq, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Matcher {
    strategy: Strategy,
    dependencies: Vec<String>,
}

#[derive(Debug, PartialEq, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct EnvConditionKey {
    key: String,
    value: Option<String>,
}

#[derive(Debug, PartialEq, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct EnvConditional {
    when: EnvConditionKey,
    include: Vec<String>,
}

#[derive(Debug, PartialEq, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Framework {
    slug: Slug,
    env_wildcards: Vec<String>,
    env_conditionals: Option<Vec<EnvConditional>>,
    dependency_match: Matcher,
}

#[derive(Debug, PartialEq, Clone, Deserialize)]
#[serde(transparent)]
pub struct Slug(String);

impl Framework {
    pub fn slug(&self) -> Slug {
        self.slug.clone()
    }

    pub fn env(&self, env_at_execution_start: &HashMap<String, String>) -> Vec<String> {
        let mut env_vars = self.env_wildcards.clone();

        if let Some(env_conditionals) = &self.env_conditionals {
            for conditional in env_conditionals {
                let (key, expected_value) = (&conditional.when.key, &conditional.when.value);

                if let Some(actual_value) = env_at_execution_start.get(key)
                    && (expected_value.is_none() || expected_value.as_ref() == Some(actual_value))
                {
                    env_vars.extend(conditional.include.iter().cloned());
                }
            }
        }

        env_vars
    }
}

static FRAMEWORKS: OnceLock<Result<Vec<Framework>, serde_json::Error>> = OnceLock::new();

const FRAMEWORKS_JSON: &str =
    include_str!("../../../packages/turbo-types/src/json/frameworks.json");

fn get_frameworks() -> Result<&'static [Framework], &'static serde_json::Error> {
    FRAMEWORKS
        .get_or_init(|| serde_json::from_str(FRAMEWORKS_JSON))
        .as_ref()
        .map(Vec::as_slice)
}

impl Matcher {
    pub(crate) fn test(
        &self,
        declarations: PackageExternalDeclarations<'_>,
        is_monorepo: bool,
    ) -> bool {
        let has_dep = |dep: &str| -> bool {
            declarations.iter().any(|declaration| {
                let kind_matches = if is_monorepo {
                    !matches!(declaration.kind(), DependencyKind::Peer { .. })
                } else {
                    matches!(
                        declaration.kind(),
                        DependencyKind::Production | DependencyKind::Development
                    )
                };
                let name = if is_monorepo {
                    declaration.package_name()
                } else {
                    declaration.declaration_name()
                };
                kind_matches && name == dep
            })
        };

        match self.strategy {
            Strategy::All => self.dependencies.iter().all(|dep| has_dep(dep)),
            Strategy::Some => self.dependencies.iter().any(|dep| has_dep(dep)),
        }
    }
}

impl Slug {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn framework(&self) -> Option<&Framework> {
        let frameworks = get_frameworks().ok()?;
        frameworks
            .iter()
            .find(|framework| framework.slug.as_str() == self.as_str())
    }
}

impl std::fmt::Display for Slug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn infer_framework(
    declarations: PackageExternalDeclarations<'_>,
    is_monorepo: bool,
) -> Option<&'static Framework> {
    let frameworks = get_frameworks().ok()?;

    frameworks
        .iter()
        .find(|framework| framework.dependency_match.test(declarations, is_monorepo))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        future::Future,
        path::Path,
        task::{Context, Poll, Waker},
    };

    use turborepo_repository::{
        external_resolution::{ExternalDeclaration, PackageExternalDeclarations},
        package_graph::{PackageGraph, PackageName},
        package_json::PackageJson,
        package_manager::JsPackageManager,
        test_support::StaticPackageDiscovery,
    };

    use super::*;

    fn get_framework_by_slug(slug: &str) -> &Framework {
        get_frameworks()
            .expect("framework JSON failed to parse")
            .iter()
            .find(|framework| framework.slug.as_str() == slug)
            .expect("framework not found")
    }

    fn parse_package_json(raw: &str) -> PackageJson {
        PackageJson::from_value(serde_json::from_str(raw).expect("valid JSON"))
            .expect("valid manifest")
    }

    fn build_monorepo_graph(root_manifest: &str, members: &[(&str, &str)]) -> PackageGraph {
        let root = Path::new(if cfg!(windows) { r"C:\repo" } else { "/repo" });
        let manifests = members
            .iter()
            .map(|(dir, manifest)| {
                (
                    root.join(dir)
                        .join("package.json")
                        .try_into()
                        .expect("absolute path"),
                    parse_package_json(manifest),
                )
            })
            .collect();
        let mut build = std::pin::pin!(
            turborepo_javascript::graph_builder(
                root.try_into().expect("absolute root"),
                parse_package_json(root_manifest),
            )
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_package_jsons(Some(manifests))
            .without_external_dependencies()
            .build()
        );
        match build.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result.expect("monorepo package graph builds"),
            Poll::Pending => panic!("injected package graph should not require async I/O"),
        }
    }

    fn build_single_package_graph(root_manifest: &str) -> PackageGraph {
        let root = Path::new(if cfg!(windows) { r"C:\repo" } else { "/repo" });
        let mut build = std::pin::pin!(
            turborepo_javascript::graph_builder(
                root.try_into().expect("absolute root"),
                parse_package_json(root_manifest),
            )
            .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
            .with_single_package_mode(true)
            .without_external_dependencies()
            .build()
        );
        match build.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result.expect("single-package graph builds"),
            Poll::Pending => panic!("single-package graph should not require async I/O"),
        }
    }

    type ExpectedFramework = (&'static str, &'static [&'static str]);

    fn assert_inferred(
        declarations: PackageExternalDeclarations<'_>,
        is_monorepo: bool,
        expected: Option<ExpectedFramework>,
        context: &str,
    ) {
        let actual = infer_framework(declarations, is_monorepo);
        match expected {
            Some((expected_slug, expected_env)) => {
                let framework = actual
                    .unwrap_or_else(|| panic!("{context}: expected {expected_slug}, got None"));
                assert_eq!(framework.slug().as_str(), expected_slug, "{context}");
                let expected_env: Vec<String> =
                    expected_env.iter().map(|s| (*s).to_string()).collect();
                assert_eq!(framework.env(&HashMap::new()), expected_env, "{context}");
            }
            None => assert_eq!(actual, None, "{context}"),
        }
    }

    #[test]
    fn all_frameworks_match_expected_dependencies_and_env_prefixes() {
        const NITRO_ENV: &[&str] = &[
            "NITRO_*",
            "SERVER_*",
            "AWS_APP_ID",
            "INPUT_AZURE_STATIC_WEB_APPS_API_TOKEN",
            "CLEAVR",
            "CF_PAGES",
            "FIREBASE_APP_HOSTING",
            "NETLIFY",
            "STORMKIT",
            "NOW_BUILDER",
            "ZEABUR",
            "RENDER",
        ];
        const NUXT_ENV: &[&str] = &[
            "NUXT_*",
            "NUXT_ENV_*",
            "NITRO_*",
            "SERVER_*",
            "AWS_APP_ID",
            "INPUT_AZURE_STATIC_WEB_APPS_API_TOKEN",
            "CLEAVR",
            "CF_PAGES",
            "FIREBASE_APP_HOSTING",
            "NETLIFY",
            "STORMKIT",
            "NOW_BUILDER",
            "ZEABUR",
            "RENDER",
            "LAUNCH_EDITOR",
        ];

        struct Case {
            slug: &'static str,
            dep_sets: &'static [&'static [&'static str]],
            expected_env: &'static [&'static str],
        }

        let cases = [
            Case {
                slug: "astro",
                dep_sets: &[&["astro"]],
                expected_env: &["PUBLIC_*"],
            },
            Case {
                slug: "blitzjs",
                dep_sets: &[&["blitz"]],
                expected_env: &["NEXT_PUBLIC_*"],
            },
            Case {
                slug: "create-react-app",
                dep_sets: &[&["react-scripts"], &["react-dev-utils"]],
                expected_env: &["REACT_APP_*"],
            },
            Case {
                slug: "expo",
                dep_sets: &[&["expo"]],
                expected_env: &["EXPO_PUBLIC_*"],
            },
            Case {
                slug: "gatsby",
                dep_sets: &[&["gatsby"]],
                expected_env: &["GATSBY_*"],
            },
            Case {
                slug: "nextjs",
                dep_sets: &[&["next"]],
                expected_env: &["NEXT_PUBLIC_*", "NEXT_DEPLOYMENT_ID"],
            },
            Case {
                slug: "nitro",
                dep_sets: &[
                    &["nitropack"],
                    &["nitropack-nightly"],
                    &["nitro"],
                    &["nitro-nightly"],
                ],
                expected_env: NITRO_ENV,
            },
            Case {
                slug: "nuxtjs",
                dep_sets: &[&["nuxt"], &["nuxt-edge"], &["nuxt3"], &["nuxt3-edge"]],
                expected_env: NUXT_ENV,
            },
            Case {
                slug: "redwoodjs",
                dep_sets: &[&["@redwoodjs/core"]],
                expected_env: &["REDWOOD_ENV_*"],
            },
            Case {
                slug: "remix",
                dep_sets: &[
                    &["@remix-run/dev"],
                    &["@remix-run/react"],
                    &["@remix-run/serve"],
                    &["@remix-run/dev", "@remix-run/react"],
                ],
                expected_env: &["REMIX_*"],
            },
            Case {
                slug: "sanity",
                dep_sets: &[&["@sanity/cli"]],
                expected_env: &["SANITY_STUDIO_*"],
            },
            Case {
                slug: "solidstart",
                dep_sets: &[&["solid-js", "solid-start"]],
                expected_env: &["VITE_*"],
            },
            Case {
                slug: "sveltekit",
                dep_sets: &[&["@sveltejs/kit"]],
                expected_env: &["VITE_*", "PUBLIC_*"],
            },
            Case {
                slug: "vite",
                dep_sets: &[&["vite"]],
                expected_env: &["VITE_*"],
            },
            Case {
                slug: "vue",
                dep_sets: &[&["@vue/cli-service"]],
                expected_env: &["VUE_APP_*", "LAUNCH_EDITOR"],
            },
        ];

        let catalog_slugs: HashSet<&str> = get_frameworks()
            .expect("framework JSON failed to parse")
            .iter()
            .map(|framework| framework.slug.as_str())
            .collect();
        let covered_slugs: HashSet<&str> = cases.iter().map(|case| case.slug).collect();
        assert_eq!(
            covered_slugs, catalog_slugs,
            "every framework in frameworks.json must be exercised"
        );

        for case in &cases {
            for dep_set in case.dep_sets {
                let declarations: Vec<_> = dep_set
                    .iter()
                    .map(|dep| {
                        ExternalDeclaration::new(
                            "workspace",
                            *dep,
                            *dep,
                            "*",
                            DependencyKind::Production,
                        )
                    })
                    .collect();
                let view = PackageExternalDeclarations::new(&declarations, "workspace");
                for is_monorepo in [true, false] {
                    assert_inferred(
                        view,
                        is_monorepo,
                        Some((case.slug, case.expected_env)),
                        &format!(
                            "slug={} deps={dep_set:?} is_monorepo={is_monorepo}",
                            case.slug
                        ),
                    );
                }
            }
        }
    }

    #[test]
    fn framework_inference_precedence_partial_matches_and_source_isolation() {
        let cases: &[(&str, &[&str], Option<ExpectedFramework>)] = &[
            ("empty declarations", &[], None),
            ("non-framework dependency", &["react"], None),
            ("Strategy::All missing second dep", &["solid-js"], None),
            ("Strategy::All missing first dep", &["solid-start"], None),
            (
                "order preserved: blitz before next",
                &["blitz", "next"],
                Some(("blitzjs", &["NEXT_PUBLIC_*"])),
            ),
            (
                "order preserved: solidstart before vite",
                &["solid-js", "solid-start", "vite"],
                Some(("solidstart", &["VITE_*"])),
            ),
            (
                "order preserved: sveltekit before vite",
                &["@sveltejs/kit", "vite"],
                Some(("sveltekit", &["VITE_*", "PUBLIC_*"])),
            ),
            (
                "react router with vite matches vite",
                &["@react-router/dev", "vite"],
                Some(("vite", &["VITE_*"])),
            ),
        ];

        for (label, deps, expected) in cases {
            let declarations: Vec<_> = deps
                .iter()
                .map(|dep| {
                    ExternalDeclaration::new(
                        "workspace",
                        *dep,
                        *dep,
                        "*",
                        DependencyKind::Production,
                    )
                })
                .collect();
            let view = PackageExternalDeclarations::new(&declarations, "workspace");
            for is_monorepo in [true, false] {
                assert_inferred(
                    view,
                    is_monorepo,
                    *expected,
                    &format!("{label} is_monorepo={is_monorepo}"),
                );
            }
        }

        let foreign = vec![ExternalDeclaration::new(
            "other-workspace",
            "next",
            "next",
            "*",
            DependencyKind::Production,
        )];
        for is_monorepo in [true, false] {
            assert_inferred(
                PackageExternalDeclarations::new(&foreign, "target-workspace"),
                is_monorepo,
                None,
                &format!("source isolation is_monorepo={is_monorepo}"),
            );
        }
    }

    #[test]
    fn declaration_kinds_and_aliases_match_mode_rules_and_env_prefixes() {
        const NEXT_ENV: &[&str] = &["NEXT_PUBLIC_*", "NEXT_DEPLOYMENT_ID"];
        const VITE_ENV: &[&str] = &["VITE_*"];
        const ASTRO_ENV: &[&str] = &["PUBLIC_*"];

        struct Case {
            label: &'static str,
            declarations: &'static [(&'static str, &'static str, &'static str, DependencyKind)],
            monorepo: Option<(&'static str, &'static [&'static str])>,
            single_package: Option<(&'static str, &'static [&'static str])>,
        }

        let cases = [
            Case {
                label: "production dependency",
                declarations: &[("next", "next", "^15.0.0", DependencyKind::Production)],
                monorepo: Some(("nextjs", NEXT_ENV)),
                single_package: Some(("nextjs", NEXT_ENV)),
            },
            Case {
                label: "dev dependency",
                declarations: &[("vite", "vite", "^6.0.0", DependencyKind::Development)],
                monorepo: Some(("vite", VITE_ENV)),
                single_package: Some(("vite", VITE_ENV)),
            },
            Case {
                label: "optional dependency",
                declarations: &[("astro", "astro", "^5.0.0", DependencyKind::Optional)],
                monorepo: Some(("astro", ASTRO_ENV)),
                single_package: None,
            },
            Case {
                label: "required peer dependency",
                declarations: &[(
                    "next",
                    "next",
                    "*",
                    DependencyKind::Peer { optional: false },
                )],
                monorepo: None,
                single_package: None,
            },
            Case {
                label: "optional peer dependency",
                declarations: &[("next", "next", "*", DependencyKind::Peer { optional: true })],
                monorepo: None,
                single_package: None,
            },
            Case {
                label: "alias targeting framework package matches only in monorepo",
                declarations: &[
                    (
                        "next-alias",
                        "next",
                        "npm:next@latest",
                        DependencyKind::Production,
                    ),
                    (
                        "blitz",
                        "blitz",
                        "*",
                        DependencyKind::Peer { optional: false },
                    ),
                ],
                monorepo: Some(("nextjs", NEXT_ENV)),
                single_package: None,
            },
            Case {
                label: "alias with framework declaration name matches only in single-package",
                declarations: &[(
                    "next",
                    "custom-next",
                    "npm:custom-next@latest",
                    DependencyKind::Production,
                )],
                monorepo: None,
                single_package: Some(("nextjs", NEXT_ENV)),
            },
            Case {
                label: "optional alias targeting framework package",
                declarations: &[(
                    "astro-alias",
                    "astro",
                    "npm:astro@latest",
                    DependencyKind::Optional,
                )],
                monorepo: Some(("astro", ASTRO_ENV)),
                single_package: None,
            },
            Case {
                label: "peer alias targeting framework package is ignored",
                declarations: &[(
                    "next-alias",
                    "next",
                    "npm:next@latest",
                    DependencyKind::Peer { optional: false },
                )],
                monorepo: None,
                single_package: None,
            },
            Case {
                label: "Strategy::All split across production and dev",
                declarations: &[
                    ("solid-js", "solid-js", "*", DependencyKind::Production),
                    (
                        "solid-start",
                        "solid-start",
                        "*",
                        DependencyKind::Development,
                    ),
                ],
                monorepo: Some(("solidstart", VITE_ENV)),
                single_package: Some(("solidstart", VITE_ENV)),
            },
            Case {
                label: "Strategy::All split across production and optional",
                declarations: &[
                    ("solid-js", "solid-js", "*", DependencyKind::Production),
                    ("solid-start", "solid-start", "*", DependencyKind::Optional),
                ],
                monorepo: Some(("solidstart", VITE_ENV)),
                single_package: None,
            },
            Case {
                label: "Strategy::All with peer dependency does not match",
                declarations: &[
                    ("solid-js", "solid-js", "*", DependencyKind::Production),
                    (
                        "solid-start",
                        "solid-start",
                        "*",
                        DependencyKind::Peer { optional: false },
                    ),
                ],
                monorepo: None,
                single_package: None,
            },
        ];

        for case in &cases {
            let declarations: Vec<_> = case
                .declarations
                .iter()
                .map(|(decl_name, pkg_name, specifier, kind)| {
                    ExternalDeclaration::new("workspace", *decl_name, *pkg_name, *specifier, *kind)
                })
                .collect();
            let view = PackageExternalDeclarations::new(&declarations, "workspace");
            assert_inferred(
                view,
                true,
                case.monorepo,
                &format!("{} (monorepo)", case.label),
            );
            assert_inferred(
                view,
                false,
                case.single_package,
                &format!("{} (single-package)", case.label),
            );
        }
    }

    #[test]
    fn package_graph_infers_frameworks_and_env_prefixes_for_root_and_members() {
        const NEXT_ENV: &[&str] = &["NEXT_PUBLIC_*", "NEXT_DEPLOYMENT_ID"];
        const VITE_ENV: &[&str] = &["VITE_*"];
        const ASTRO_ENV: &[&str] = &["PUBLIC_*"];

        let members = [
            (
                "apps/web",
                r#"{"name":"web","dependencies":{"next":"^15.0.0"}}"#,
            ),
            (
                "apps/dev-vite",
                r#"{"name":"dev-vite","devDependencies":{"vite":"^6.0.0"}}"#,
            ),
            (
                "apps/opt-astro",
                r#"{"name":"opt-astro","optionalDependencies":{"astro":"^5.0.0"}}"#,
            ),
            (
                "apps/shadowed-opt",
                r#"{"name":"shadowed-opt","dependencies":{"next":"^15.0.0"},"optionalDependencies":{"next":"^15.0.0"}}"#,
            ),
            (
                "apps/peer-req",
                r#"{"name":"peer-req","peerDependencies":{"next":"^15.0.0"}}"#,
            ),
            (
                "apps/peer-opt",
                r#"{"name":"peer-opt","peerDependencies":{"next":"^15.0.0"},"peerDependenciesMeta":{"next":{"optional":true}}}"#,
            ),
            (
                "apps/alias",
                r#"{"name":"alias","dependencies":{"next-alias":"npm:next@^15.0.0"}}"#,
            ),
            (
                "packages/ui",
                r#"{"name":"ui","dependencies":{"react":"^19.0.0"}}"#,
            ),
        ];

        let graph = build_monorepo_graph(
            r#"{"name":"root","dependencies":{"next":"^15.0.0"}}"#,
            &members,
        );

        let monorepo_member_expectations: &[(&str, Option<ExpectedFramework>)] = &[
            ("web", Some(("nextjs", NEXT_ENV))),
            ("dev-vite", Some(("vite", VITE_ENV))),
            ("opt-astro", Some(("astro", ASTRO_ENV))),
            ("shadowed-opt", Some(("nextjs", NEXT_ENV))),
            ("peer-req", None),
            ("peer-opt", None),
            ("alias", None),
            ("ui", None),
        ];
        for (member, expected) in monorepo_member_expectations {
            let pkg = PackageName::from(*member);
            assert_inferred(
                graph.external_declarations(&pkg),
                true,
                *expected,
                &format!("monorepo member {member}"),
            );
        }

        let alias_pkg = PackageName::from("alias");
        assert_eq!(
            graph
                .external_declarations(&alias_pkg)
                .iter()
                .map(|d| (d.declaration_name(), d.package_name()))
                .collect::<Vec<_>>(),
            vec![("next-alias", "next-alias")],
        );

        let detected_web =
            infer_framework(graph.external_declarations(&PackageName::from("web")), true)
                .expect("web should infer Next.js");
        let conditional_env = detected_web.env(&HashMap::from([(
            "VERCEL_SKEW_PROTECTION_ENABLED".to_string(),
            "1".to_string(),
        )]));
        assert_eq!(
            conditional_env,
            vec![
                "NEXT_PUBLIC_*".to_string(),
                "NEXT_DEPLOYMENT_ID".to_string(),
                "VERCEL_DEPLOYMENT_ID".to_string(),
            ]
        );

        let root_cases: &[(
            &str,
            &str,
            Option<ExpectedFramework>,
            Option<ExpectedFramework>,
        )] = &[
            (
                "root prod next",
                r#"{"name":"root","dependencies":{"next":"^15.0.0"}}"#,
                Some(("nextjs", NEXT_ENV)),
                Some(("nextjs", NEXT_ENV)),
            ),
            (
                "root dev vite",
                r#"{"name":"root","devDependencies":{"vite":"^6.0.0"}}"#,
                Some(("vite", VITE_ENV)),
                Some(("vite", VITE_ENV)),
            ),
            (
                "root split solidstart",
                r#"{"name":"root","dependencies":{"solid-js":"^1.9.0"},"devDependencies":{"solid-start":"^1.0.0"}}"#,
                Some(("solidstart", VITE_ENV)),
                Some(("solidstart", VITE_ENV)),
            ),
            (
                "root optional astro",
                r#"{"name":"root","optionalDependencies":{"astro":"^5.0.0"}}"#,
                Some(("astro", ASTRO_ENV)),
                None,
            ),
            (
                "root optional shadows prod next",
                r#"{"name":"root","dependencies":{"next":"^15.0.0"},"optionalDependencies":{"next":"^15.0.0"}}"#,
                Some(("nextjs", NEXT_ENV)),
                None,
            ),
            (
                "root required peer next",
                r#"{"name":"root","peerDependencies":{"next":"^15.0.0"}}"#,
                None,
                None,
            ),
            (
                "root optional peer next",
                r#"{"name":"root","peerDependencies":{"next":"^15.0.0"},"peerDependenciesMeta":{"next":{"optional":true}}}"#,
                None,
                None,
            ),
            (
                "root npm alias next",
                r#"{"name":"root","dependencies":{"next-alias":"npm:next@^15.0.0"}}"#,
                None,
                None,
            ),
        ];

        for (label, root_manifest, monorepo_expected, single_expected) in root_cases {
            let monorepo_graph = build_monorepo_graph(root_manifest, &[]);
            assert_inferred(
                monorepo_graph.external_declarations(&PackageName::Root),
                true,
                *monorepo_expected,
                &format!("{label} (monorepo root)"),
            );

            let single_graph = build_single_package_graph(root_manifest);
            assert_inferred(
                single_graph.external_declarations(&PackageName::Root),
                false,
                *single_expected,
                &format!("{label} (single-package root)"),
            );
        }
    }

    #[test]
    fn test_env_with_no_conditions() {
        let framework = get_framework_by_slug("nextjs");

        let env_at_execution_start = HashMap::new();
        let env_vars = framework.env(&env_at_execution_start);

        assert_eq!(
            env_vars,
            vec![
                "NEXT_PUBLIC_*".to_string(),
                "NEXT_DEPLOYMENT_ID".to_string(),
            ],
            "Expected base env wildcards when no conditional key is set"
        );
    }

    #[test]
    fn test_env_with_matching_condition() {
        let framework = get_framework_by_slug("nextjs");

        let mut env_at_execution_start = HashMap::new();
        env_at_execution_start.insert(
            "VERCEL_SKEW_PROTECTION_ENABLED".to_string(),
            "1".to_string(),
        );

        let env_vars = framework.env(&env_at_execution_start);

        assert_eq!(
            env_vars,
            vec![
                "NEXT_PUBLIC_*".to_string(),
                "NEXT_DEPLOYMENT_ID".to_string(),
                "VERCEL_DEPLOYMENT_ID".to_string(),
            ],
            "Expected VERCEL_DEPLOYMENT_ID to be included when condition is met"
        );
    }

    #[test]
    fn test_env_with_non_matching_condition() {
        let framework = get_framework_by_slug("nextjs");

        let mut env_at_execution_start = HashMap::new();
        env_at_execution_start.insert(
            "VERCEL_SKEW_PROTECTION_ENABLED".to_string(),
            "0".to_string(),
        );

        let env_vars = framework.env(&env_at_execution_start);

        assert_eq!(
            env_vars,
            vec![
                "NEXT_PUBLIC_*".to_string(),
                "NEXT_DEPLOYMENT_ID".to_string(),
            ],
            "Expected only base env wildcards when condition is not met"
        );
    }

    #[test]
    fn test_env_with_condition_without_value_requirement() {
        let mut framework = get_framework_by_slug("nextjs").clone();

        if let Some(env_conditionals) = framework.env_conditionals.as_mut() {
            env_conditionals[0].when.value = None;
        }

        let mut env_at_execution_start = HashMap::new();
        env_at_execution_start.insert(
            "VERCEL_SKEW_PROTECTION_ENABLED".to_string(),
            "random".to_string(),
        );

        let env_vars = framework.env(&env_at_execution_start);

        assert_eq!(
            env_vars,
            vec![
                "NEXT_PUBLIC_*".to_string(),
                "NEXT_DEPLOYMENT_ID".to_string(),
                "VERCEL_DEPLOYMENT_ID".to_string(),
            ],
            "Expected VERCEL_DEPLOYMENT_ID to be included when condition key exists, regardless \
             of value"
        );
    }

    #[test]
    fn test_env_with_multiple_conditions() {
        let mut framework = get_framework_by_slug("nextjs").clone();

        if let Some(env_conditionals) = framework.env_conditionals.as_mut() {
            env_conditionals.push(EnvConditional {
                when: EnvConditionKey {
                    key: "ANOTHER_CONDITION".to_string(),
                    value: Some("true".to_string()),
                },
                include: vec!["ADDITIONAL_ENV_VAR".to_string()],
            });
        }

        let mut env_at_execution_start = HashMap::new();
        env_at_execution_start.insert(
            "VERCEL_SKEW_PROTECTION_ENABLED".to_string(),
            "1".to_string(),
        );
        env_at_execution_start.insert("ANOTHER_CONDITION".to_string(), "true".to_string());

        let env_vars = framework.env(&env_at_execution_start);

        assert_eq!(
            env_vars,
            vec![
                "NEXT_PUBLIC_*".to_string(),
                "NEXT_DEPLOYMENT_ID".to_string(),
                "VERCEL_DEPLOYMENT_ID".to_string(),
                "ADDITIONAL_ENV_VAR".to_string(),
            ],
            "Expected both VERCEL_DEPLOYMENT_ID and ADDITIONAL_ENV_VAR when both conditions are \
             met"
        );
    }

    #[test]
    fn test_framework_slug_roundtrip() {
        for framework in get_frameworks().expect("framework JSON failed to parse") {
            assert_eq!(Some(framework), framework.slug().framework());
        }
        assert_eq!(Slug("not-a-framework".to_string()).framework(), None);
    }
}
