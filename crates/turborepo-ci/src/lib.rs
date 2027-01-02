//! CI/CD vendor detection
//! Detects CI vendors and provides:
//! - Env var containing current commit SHA
//! - Env var containing current branch
//! - Env var containing current user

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
    use super::*;

    type EnvPairs<'a> = &'a [(&'a str, &'a str)];

    fn lookup_pairs<'a>(pairs: EnvPairs<'a>) -> impl Fn(&str) -> Option<String> + 'a {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    fn is_ci_from(pairs: EnvPairs<'_>) -> bool {
        is_ci_in(lookup_pairs(pairs))
    }

    fn infer_from(pairs: EnvPairs<'_>) -> Option<Vendor> {
        Vendor::infer_in(lookup_pairs(pairs))
    }

    #[test]
    fn is_ci_in_counts_only_non_empty_ci_variables_with_exact_casing() {
        let cases: &[(EnvPairs<'_>, bool)] = &[
            (&[], false),
            (&[("UNRELATED", "1")], false),
            (&[("BUILD_ID", "123")], true),
            (&[("BUILD_NUMBER", "42")], true),
            (&[("CI", "1")], true),
            (&[("CI_APP_ID", "app")], true),
            (&[("CI_BUILD_ID", "build")], true),
            (&[("CI_BUILD_NUMBER", "7")], true),
            (&[("CI_NAME", "codeship")], true),
            (&[("CONTINUOUS_INTEGRATION", "true")], true),
            (&[("RUN_ID", "run-1")], true),
            (&[("TEAMCITY_VERSION", "2024.1")], true),
            (&[("CI", "false")], true),
            (&[("CI", "0")], true),
            (&[("CI", "   ")], true),
            (&[("CI", "")], false),
            (&[("BUILD_ID", "")], false),
            (&[("CI", ""), ("BUILD_ID", "")], false),
            (&[("CI", ""), ("RUN_ID", "1")], true),
            (&[("ci", "1")], false),
            (&[("build_id", "123")], false),
            (&[("Ci", "true")], false),
            (&[("GITHUB_ACTIONS", "true")], false),
            (&[("VERCEL", "1")], false),
        ];

        for &(pairs, expected) in cases {
            assert_eq!(is_ci_from(pairs), expected, "pairs={pairs:?}");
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

        let declared: Vec<Vendor> = cases.iter().map(|case| case.vendor).collect();
        assert_eq!(
            declared,
            Vendor::ALL,
            "the regression table covers every vendor in detection order"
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
                        assert_eq!(
                            infer_from(&[(var, "")]),
                            None,
                            "empty {var} must not infer {}",
                            case.name
                        );
                        assert_eq!(
                            infer_from(&[(var, "   ")]),
                            Some(case.vendor),
                            "non-empty whitespace {var} infers {}",
                            case.name
                        );
                        for alt_case in [var.to_ascii_lowercase(), var.to_ascii_uppercase()] {
                            if alt_case != *var {
                                assert_eq!(
                                    infer_from(&[(alt_case.as_str(), "1")]),
                                    None,
                                    "mismatched case {alt_case} must not infer {}",
                                    case.name
                                );
                            }
                        }
                    }
                    if vars.len() > 1 {
                        for active in vars {
                            let pairs: Vec<(&str, &str)> = vars
                                .iter()
                                .map(|var| (*var, if var == active { "1" } else { "" }))
                                .collect();
                            assert_eq!(
                                infer_from(&pairs),
                                Some(case.vendor),
                                "{active} should still infer {} when sibling vars are empty",
                                case.name
                            );
                        }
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
                    for target in vars {
                        let omitted: Vec<(&str, &str)> = vars
                            .iter()
                            .filter(|var| *var != target)
                            .map(|var| (*var, "1"))
                            .collect();
                        assert_eq!(infer_from(&omitted), None, "{} needs {target}", case.name);

                        let emptied: Vec<(&str, &str)> = vars
                            .iter()
                            .map(|var| (*var, if var == target { "" } else { "1" }))
                            .collect();
                        assert_eq!(
                            infer_from(&emptied),
                            None,
                            "{} requires non-empty {target}",
                            case.name
                        );

                        let lowered = target.to_ascii_lowercase();
                        let wrong_case: Vec<(&str, &str)> = vars
                            .iter()
                            .map(|var| {
                                (
                                    if var == target {
                                        lowered.as_str()
                                    } else {
                                        *var
                                    },
                                    "1",
                                )
                            })
                            .collect();
                        assert_eq!(
                            infer_from(&wrong_case),
                            None,
                            "{} requires exact casing for {target}",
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
                    let padded = format!(" {value} ");
                    let upper_value = value.to_ascii_uppercase();
                    let lower_key = var.to_ascii_lowercase();
                    for bad in [
                        (var, ""),
                        (var, "other"),
                        (var, padded.as_str()),
                        (var, upper_value.as_str()),
                        (lower_key.as_str(), value),
                    ] {
                        assert_eq!(
                            infer_from(&[bad]),
                            None,
                            "{bad:?} must not infer {}",
                            case.name
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn vendor_infer_in_resolves_overlaps_fallthroughs_and_ci_flag_contracts() {
        let cases: &[(EnvPairs<'_>, bool, Option<Vendor>)] = &[
            (&[], false, None),
            (
                &[("CI_NAME", "codeship"), ("GITHUB_ACTIONS", "true")],
                true,
                Some(Vendor::Codeship),
            ),
            (
                &[
                    ("HUDSON", "1"),
                    ("JENKINS_URL", "https://ci.example"),
                    ("BUILD_ID", "1"),
                ],
                true,
                Some(Vendor::Hudson),
            ),
            (
                &[("CI", "woodpecker"), ("GITHUB_ACTIONS", "true")],
                true,
                Some(Vendor::GitHubActions),
            ),
            (
                &[("CI_NAME", "sourcehut"), ("TRAVIS", "true")],
                true,
                Some(Vendor::Sourcehut),
            ),
            (
                &[
                    ("JENKINS_URL", "https://ci.example"),
                    ("BUILD_ID", "1"),
                    ("VERCEL", "1"),
                ],
                true,
                Some(Vendor::Jenkins),
            ),
            (
                &[("GITHUB_ACTIONS", "true"), ("VERCEL", "1")],
                false,
                Some(Vendor::GitHubActions),
            ),
            (
                &[("RUN_ID", "1"), ("VERCEL", "1")],
                true,
                Some(Vendor::TaskCluster),
            ),
            (
                &[("GITHUB_ACTIONS", ""), ("VERCEL", "1")],
                false,
                Some(Vendor::Vercel),
            ),
            (
                &[("JENKINS_URL", ""), ("BUILD_ID", "1"), ("VERCEL", "1")],
                true,
                Some(Vendor::Vercel),
            ),
            (
                &[("CI_NAME", "other"), ("VERCEL", "1")],
                true,
                Some(Vendor::Vercel),
            ),
            (
                &[("CI_NAME", "CODESHIP"), ("VERCEL", "1")],
                true,
                Some(Vendor::Vercel),
            ),
            (
                &[("CI", "true"), ("VERCEL", "1")],
                true,
                Some(Vendor::Vercel),
            ),
            (
                &[("CI_NAME", "sourcehut"), ("CI", "woodpecker")],
                true,
                Some(Vendor::Sourcehut),
            ),
            (
                &[
                    ("bamboo_planKey", ""),
                    ("BAMBOO_PLANKEY", "1"),
                    ("VERCEL", "1"),
                ],
                false,
                Some(Vendor::Vercel),
            ),
            (&[("CI", "true")], true, None),
            (&[("BUILD_ID", "1")], true, None),
            (&[("CI", "woodpecker")], true, Some(Vendor::Woodpecker)),
        ];

        for &(pairs, expected_ci, expected_vendor) in cases {
            assert_eq!(is_ci_from(pairs), expected_ci, "is_ci pairs={pairs:?}");
            assert_eq!(infer_from(pairs), expected_vendor, "vendor pairs={pairs:?}");
        }
    }
}
