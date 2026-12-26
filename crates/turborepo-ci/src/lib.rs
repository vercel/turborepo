//! CI/CD vendor detection
//! Detects CI vendors and provides:
//! - Env var containing current commit SHA
//! - Env var containing current branch
//! - Env var containing current user

#![allow(clippy::disallowed_macros)]

mod vendors;

use std::{env, sync::OnceLock};

pub use crate::vendors::Vendor;

static IS_CI: OnceLock<bool> = OnceLock::new();
static VENDOR: OnceLock<Option<Vendor>> = OnceLock::new();

const CI_ENV_VARS: &[&str] = [
    "BUILD_ID",
    "BUILD_NUMBER",
    "CI",
    "CI_APP_ID",
    "CI_BUILD_ID",
    "CI_BUILD_NUMBER",
    "CI_NAME",
    "CONTINUOUS_INTEGRATION",
    "RUN_ID",
    "TEAMCITY_VERSION",
]
.as_slice();

#[allow(clippy::disallowed_methods)]
pub fn is_ci() -> bool {
    *IS_CI.get_or_init(|| is_ci_in(|name| env::var(name).ok()))
}

/// Whether `lookup` reports a non-empty value for any CI variable.
///
/// We purposefully don't distinguish unset from empty: the Go version returns
/// false for both.
pub fn is_ci_in(lookup: impl Fn(&str) -> Option<String>) -> bool {
    CI_ENV_VARS
        .iter()
        .any(|env_var| lookup(env_var).is_some_and(|value| !value.is_empty()))
}

impl Vendor {
    // Returns info about a CI vendor
    #[allow(clippy::disallowed_methods)]
    pub fn infer() -> Option<Vendor> {
        *VENDOR.get_or_init(|| Self::infer_in(|name| env::var(name).ok()))
    }

    /// Infers the CI vendor from `lookup`, matching the same rules as
    /// [`Vendor::infer`] without reading the process environment.
    pub fn infer_in(lookup: impl Fn(&str) -> Option<String>) -> Option<Vendor> {
        Vendor::ALL
            .iter()
            .find(|vendor| vendor.matches(&lookup))
            .copied()
    }

    /// Gets user from CI environment variables
    #[allow(clippy::disallowed_methods)]
    pub fn get_user() -> Option<String> {
        Vendor::infer()
            .and_then(|v| v.username_env_var())
            .and_then(|v| env::var(v).ok())
    }

    pub fn get_name() -> Option<&'static str> {
        Self::infer().map(Self::name)
    }

    pub fn is(name: &str) -> bool {
        Self::infer().is_some_and(|v| v.name() == name)
    }

    pub fn get_constant() -> Option<&'static str> {
        Self::infer().map(Self::constant)
    }
}

#[cfg(test)]
mod tests {
    use tracing::info;

    use super::*;

    fn get_vendor(name: &str) -> Vendor {
        Vendor::ALL
            .iter()
            .copied()
            .find(|v| v.name() == name)
            .unwrap_or_else(|| unreachable!("vendor {name} not found"))
    }

    fn infer_from(pairs: &[(&str, &str)]) -> Option<Vendor> {
        Vendor::infer_in(|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    struct TestCase {
        name: String,
        set_env: Vec<String>,
        want: Option<Vendor>,
    }

    #[test]
    fn is_ci_in_counts_only_a_non_empty_variable() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };

        assert!(!is_ci_in(lookup(&[])));
        assert!(!is_ci_in(lookup(&[("CI", "")])));
        assert!(!is_ci_in(lookup(&[("UNRELATED", "1")])));
        assert!(is_ci_in(lookup(&[("CI", "1")])));
        assert!(is_ci_in(lookup(&[("BUILD_ID", "123")])));
    }

    #[test]
    fn vendor_infer_in_matches_any_all_and_equals_rules() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };

        assert!(Vendor::infer_in(lookup(&[])).is_none());
        assert!(Vendor::infer_in(lookup(&[("GITHUB_ACTIONS", "")])).is_none());
        assert_eq!(
            Vendor::infer_in(lookup(&[("GITHUB_ACTIONS", "true")])).map(|v| v.constant()),
            Some("GITHUB_ACTIONS")
        );
        assert!(Vendor::infer_in(lookup(&[("BUILD_ID", "1")])).is_none());
        assert_eq!(
            Vendor::infer_in(lookup(&[
                ("BUILD_ID", "1"),
                ("JENKINS_URL", "https://ci.example")
            ]))
            .map(|v| v.constant()),
            Some("JENKINS")
        );
        assert!(Vendor::infer_in(lookup(&[("CI_NAME", "other")])).is_none());
        assert_eq!(
            Vendor::infer_in(lookup(&[("CI_NAME", "codeship")])).map(|v| v.constant()),
            Some("CODESHIP")
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn test_info() {
        // This is purposefully *not* using test_case
        // because we don't want to run these tests in parallel
        // due to race conditions with environment variables.
        let tests = vec![
            TestCase {
                name: "AppVeyor".to_string(),
                set_env: vec!["APPVEYOR".to_string()],
                want: Some(get_vendor("AppVeyor")),
            },
            TestCase {
                name: "Vercel".to_string(),
                set_env: vec!["VERCEL".to_string(), "NOW_BUILDER".to_string()],
                want: Some(get_vendor("Vercel")),
            },
            TestCase {
                name: "Render".to_string(),
                set_env: vec!["RENDER".to_string()],
                want: Some(get_vendor("Render")),
            },
            TestCase {
                name: "Netlify".to_string(),
                set_env: vec!["NETLIFY".to_string()],
                want: Some(get_vendor("Netlify CI")),
            },
            TestCase {
                name: "Jenkins".to_string(),
                set_env: vec!["BUILD_ID".to_string(), "JENKINS_URL".to_string()],
                want: Some(get_vendor("Jenkins")),
            },
            TestCase {
                name: "Jenkins - failing".to_string(),
                set_env: vec!["BUILD_ID".to_string()],
                want: None,
            },
            TestCase {
                name: "GitHub Actions".to_string(),
                set_env: vec!["GITHUB_ACTIONS".to_string()],
                want: Some(get_vendor("GitHub Actions")),
            },
            TestCase {
                name: "Codeship".to_string(),
                set_env: vec!["CI_NAME=codeship".to_string()],
                want: Some(get_vendor("Codeship")),
            },
        ];

        for TestCase {
            name,
            set_env,
            want,
        } in tests
        {
            info!("test case: {}", name);

            let live_ci = if Vendor::get_name() == Some("GitHub Actions") {
                let live_ci = std::env::var("GITHUB_ACTIONS").unwrap_or_default();
                unsafe { env::remove_var("GITHUB_ACTIONS") };
                Some(live_ci)
            } else {
                None
            };

            for env in set_env.iter() {
                let mut env_parts = env.split('=');
                let key = env_parts.next().unwrap();
                let val = env_parts.next().unwrap_or("some value");
                unsafe { env::set_var(key, val) };
            }

            assert_eq!(
                Vendor::infer_in(|name| env::var(name).ok()).map(|v| v.name()),
                want.map(|v| v.name())
            );

            if Vendor::get_name() == Some("GitHub Actions") {
                if let Some(live_ci) = live_ci {
                    unsafe { env::set_var("GITHUB_ACTIONS", live_ci) };
                } else {
                    unsafe { env::remove_var("GITHUB_ACTIONS") };
                }
            }

            for env in set_env {
                let mut env_parts = env.split('=');
                let key = env_parts.next().unwrap();
                unsafe { env::remove_var(key) };
            }
        }
    }

    #[test]
    fn vendor_table_preserves_names_constants_metadata_and_rules() {
        enum EnvCase {
            Any(&'static [&'static str]),
            All(&'static [&'static str]),
            Equals(&'static str, &'static str),
        }

        struct VendorCase {
            vendor: Vendor,
            name: &'static str,
            constant: &'static str,
            env: EnvCase,
            sha_env_var: Option<&'static str>,
            branch_env_var: Option<&'static str>,
            username_env_var: Option<&'static str>,
        }

        let cases = [
            VendorCase {
                vendor: Vendor::Appcircle,
                name: "Appcircle",
                constant: "APPCIRCLE",
                env: EnvCase::Any(&["AC_APPCIRCLE"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::AppVeyor,
                name: "AppVeyor",
                constant: "APPVEYOR",
                env: EnvCase::Any(&["APPVEYOR"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::AwsCodeBuild,
                name: "AWS CodeBuild",
                constant: "CODEBUILD",
                env: EnvCase::Any(&["CODEBUILD_BUILD_ARN"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::AzurePipelines,
                name: "Azure Pipelines",
                constant: "AZURE_PIPELINES",
                env: EnvCase::Any(&["SYSTEM_TEAMFOUNDATIONCOLLECTIONURI", "TF_BUILD"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Bamboo,
                name: "Bamboo",
                constant: "BAMBOO",
                env: EnvCase::Any(&["bamboo_planKey"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::BitbucketPipelines,
                name: "Bitbucket Pipelines",
                constant: "BITBUCKET",
                env: EnvCase::Any(&["BITBUCKET_COMMIT"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Bitrise,
                name: "Bitrise",
                constant: "BITRISE",
                env: EnvCase::Any(&["BITRISE_IO"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Buddy,
                name: "Buddy",
                constant: "BUDDY",
                env: EnvCase::Any(&["BUDDY_WORKSPACE_ID"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Buildkite,
                name: "Buildkite",
                constant: "BUILDKITE",
                env: EnvCase::Any(&["BUILDKITE"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::CircleCi,
                name: "CircleCI",
                constant: "CIRCLE",
                env: EnvCase::Any(&["CIRCLECI"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::CirrusCi,
                name: "Cirrus CI",
                constant: "CIRRUS",
                env: EnvCase::Any(&["CIRRUS_CI"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Codefresh,
                name: "Codefresh",
                constant: "CODEFRESH",
                env: EnvCase::Any(&["CF_BUILD_ID"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Codemagic,
                name: "Codemagic",
                constant: "CODEMAGIC",
                env: EnvCase::Any(&["CM_BUILD_ID"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Codeship,
                name: "Codeship",
                constant: "CODESHIP",
                env: EnvCase::Equals("CI_NAME", "codeship"),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Drone,
                name: "Drone",
                constant: "DRONE",
                env: EnvCase::Any(&["DRONE"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Dsari,
                name: "dsari",
                constant: "DSARI",
                env: EnvCase::Any(&["DSARI"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::ExpoApplicationServices,
                name: "Expo Application Services",
                constant: "EAS",
                env: EnvCase::Any(&["EAS_BUILD"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::GitHubActions,
                name: "GitHub Actions",
                constant: "GITHUB_ACTIONS",
                env: EnvCase::Any(&["GITHUB_ACTIONS"]),
                sha_env_var: Some("GITHUB_SHA"),
                branch_env_var: Some("GITHUB_REF_NAME"),
                username_env_var: Some("GITHUB_ACTOR"),
            },
            VendorCase {
                vendor: Vendor::GitLabCi,
                name: "GitLab CI",
                constant: "GITLAB",
                env: EnvCase::Any(&["GITLAB_CI"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::GoCd,
                name: "GoCD",
                constant: "GOCD",
                env: EnvCase::Any(&["GO_PIPELINE_LABEL"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::GoogleCloudBuild,
                name: "Google Cloud Build",
                constant: "GOOGLE_CLOUD_BUILD",
                env: EnvCase::Any(&["BUILDER_OUTPUT"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::LayerCi,
                name: "LayerCI",
                constant: "LAYERCI",
                env: EnvCase::Any(&["LAYERCI"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Gerrit,
                name: "Gerrit",
                constant: "GERRIT",
                env: EnvCase::Any(&["GERRIT_PROJECT"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Hudson,
                name: "Hudson",
                constant: "HUDSON",
                env: EnvCase::Any(&["HUDSON"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Jenkins,
                name: "Jenkins",
                constant: "JENKINS",
                env: EnvCase::All(&["JENKINS_URL", "BUILD_ID"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::MagnumCi,
                name: "Magnum CI",
                constant: "MAGNUM",
                env: EnvCase::Any(&["MAGNUM"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::NetlifyCi,
                name: "Netlify CI",
                constant: "NETLIFY",
                env: EnvCase::Any(&["NETLIFY"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Nevercode,
                name: "Nevercode",
                constant: "NEVERCODE",
                env: EnvCase::Any(&["NEVERCODE"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::ReleaseHub,
                name: "ReleaseHub",
                constant: "RELEASEHUB",
                env: EnvCase::Any(&["RELEASE_BUILD_ID"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Render,
                name: "Render",
                constant: "RENDER",
                env: EnvCase::Any(&["RENDER"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::SailCi,
                name: "Sail CI",
                constant: "SAIL",
                env: EnvCase::Any(&["SAILCI"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Screwdriver,
                name: "Screwdriver",
                constant: "SCREWDRIVER",
                env: EnvCase::Any(&["SCREWDRIVER"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Semaphore,
                name: "Semaphore",
                constant: "SEMAPHORE",
                env: EnvCase::Any(&["SEMAPHORE"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Shippable,
                name: "Shippable",
                constant: "SHIPPABLE",
                env: EnvCase::Any(&["SHIPPABLE"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::SolanoCi,
                name: "Solano CI",
                constant: "SOLANO",
                env: EnvCase::Any(&["TDDIUM"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Sourcehut,
                name: "Sourcehut",
                constant: "SOURCEHUT",
                env: EnvCase::Equals("CI_NAME", "sourcehut"),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::StriderCd,
                name: "Strider CD",
                constant: "STRIDER",
                env: EnvCase::Any(&["STRIDER"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::TaskCluster,
                name: "TaskCluster",
                constant: "TASKCLUSTER",
                env: EnvCase::Any(&["TASK_ID", "RUN_ID"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::TeamCity,
                name: "TeamCity",
                constant: "TEAMCITY",
                env: EnvCase::Any(&["TEAMCITY_VERSION"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::TravisCi,
                name: "Travis CI",
                constant: "TRAVIS",
                env: EnvCase::Any(&["TRAVIS"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Vercel,
                name: "Vercel",
                constant: "VERCEL",
                env: EnvCase::Any(&["NOW_BUILDER", "VERCEL"]),
                sha_env_var: Some("VERCEL_GIT_COMMIT_SHA"),
                branch_env_var: Some("VERCEL_GIT_COMMIT_REF"),
                username_env_var: Some("VERCEL_GIT_COMMIT_AUTHOR_LOGIN"),
            },
            VendorCase {
                vendor: Vendor::VisualStudioAppCenter,
                name: "Visual Studio App Center",
                constant: "APPCENTER",
                env: EnvCase::Any(&["APPCENTER"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::Woodpecker,
                name: "Woodpecker",
                constant: "WOODPECKER",
                env: EnvCase::Equals("CI", "woodpecker"),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::XcodeCloud,
                name: "Xcode Cloud",
                constant: "XCODE_CLOUD",
                env: EnvCase::Any(&["CI_XCODE_PROJECT"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
            VendorCase {
                vendor: Vendor::XcodeServer,
                name: "Xcode Server",
                constant: "XCODE_SERVER",
                env: EnvCase::Any(&["XCS"]),
                sha_env_var: None,
                branch_env_var: None,
                username_env_var: None,
            },
        ];

        assert_eq!(
            cases.len(),
            Vendor::ALL.len(),
            "the regression table covers every vendor"
        );

        for case in cases {
            assert_eq!(case.vendor.name(), case.name);
            assert_eq!(case.vendor.constant(), case.constant);
            assert_eq!(case.vendor.sha_env_var(), case.sha_env_var);
            assert_eq!(case.vendor.branch_env_var(), case.branch_env_var);
            assert_eq!(case.vendor.username_env_var(), case.username_env_var);

            match case.env {
                EnvCase::Any(vars) => {
                    for var in vars {
                        assert_eq!(
                            infer_from(&[(var, "1")]),
                            Some(case.vendor),
                            "{var} should infer {}",
                            case.name
                        );
                    }
                }
                EnvCase::All(vars) => {
                    let all: Vec<(&str, &str)> = vars.iter().map(|var| (*var, "1")).collect();
                    assert_eq!(
                        infer_from(&all),
                        Some(case.vendor),
                        "{} needs every variable",
                        case.name
                    );
                    for omitted in vars {
                        let rest: Vec<(&str, &str)> = vars
                            .iter()
                            .filter(|var| *var != omitted)
                            .map(|var| (*var, "1"))
                            .collect();
                        assert_ne!(
                            infer_from(&rest),
                            Some(case.vendor),
                            "{} needs {omitted}",
                            case.name
                        );
                    }
                }
                EnvCase::Equals(var, value) => {
                    assert_eq!(
                        infer_from(&[(var, value)]),
                        Some(case.vendor),
                        "{var}={value} should infer {}",
                        case.name
                    );
                    assert_ne!(
                        infer_from(&[(var, "other")]),
                        Some(case.vendor),
                        "{var} must equal {value}"
                    );
                }
            }
        }
    }

    #[test]
    fn vendor_infer_in_keeps_declaration_order_when_rules_overlap() {
        assert_eq!(
            infer_from(&[("CI_NAME", "codeship"), ("GITHUB_ACTIONS", "true")]),
            Some(Vendor::Codeship)
        );
        assert_eq!(
            infer_from(&[
                ("HUDSON", "1"),
                ("JENKINS_URL", "https://ci.example"),
                ("BUILD_ID", "1")
            ]),
            Some(Vendor::Hudson)
        );
        assert_eq!(
            infer_from(&[("CI", "woodpecker"), ("GITHUB_ACTIONS", "true")]),
            Some(Vendor::GitHubActions)
        );
        assert_eq!(
            infer_from(&[("CI_NAME", "sourcehut"), ("TRAVIS", "true")]),
            Some(Vendor::Sourcehut)
        );
    }
}
