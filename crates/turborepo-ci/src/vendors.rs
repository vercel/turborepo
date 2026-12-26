//! The CI vendor table.
//!
//! `vendors!` expands the table into the [`Vendor`] enum and its accessors,
//! so each vendor's name, constant, environment rule, and commit metadata are
//! declared once. Rows are in detection order; the first whose rule matches is
//! the inferred vendor.

<<<<<<< HEAD
use crate::vendor_behavior::VendorBehavior;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VendorEnvs {
    pub(crate) any: Vec<&'static str>,
    pub(crate) all: Vec<&'static str>,
=======
/// How a vendor's environment is recognized.
#[derive(Clone, Copy)]
enum EnvMatch {
    /// Any one of these variables is set and non-empty.
    Any(&'static [&'static str]),
    /// Every one of these variables is set and non-empty.
    All(&'static [&'static str]),
    /// This variable equals this value.
    Equals(&'static str, &'static str),
>>>>>>> origin/main
}

const fn any(vars: &'static [&'static str]) -> EnvMatch {
    EnvMatch::Any(vars)
}

const fn all(vars: &'static [&'static str]) -> EnvMatch {
    EnvMatch::All(vars)
}

const fn equals(name: &'static str, value: &'static str) -> EnvMatch {
    EnvMatch::Equals(name, value)
}

/// One vendor's row in the table.
struct VendorSpec {
    name: &'static str,
    constant: &'static str,
    env: EnvMatch,
    sha_env_var: Option<&'static str>,
    branch_env_var: Option<&'static str>,
    username_env_var: Option<&'static str>,
}

impl VendorSpec {
    fn matches(&self, lookup: &impl Fn(&str) -> Option<String>) -> bool {
        match self.env {
            EnvMatch::Any(vars) => vars
                .iter()
                .any(|var| lookup(var).is_some_and(|value| !value.is_empty())),
            EnvMatch::All(vars) => vars
                .iter()
                .all(|var| lookup(var).is_some_and(|value| !value.is_empty())),
            EnvMatch::Equals(var, value) => lookup(var).as_deref() == Some(value),
        }
    }
}

// A row declares the variant, display name, telemetry constant, environment
// rule, and the commit, branch, and user variables the vendor sets.
macro_rules! vendors {
    (
        $(
            $variant:ident: $name:literal, $constant:literal, $env:expr, $sha:expr,
            $branch:expr, $user:expr;
        )+
    ) => {
        /// A CI vendor recognized from its environment variables.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Vendor {
            $(
                $variant,
            )+
        }

        impl Vendor {
            /// Every vendor in detection order.
            pub(crate) const ALL: &'static [Vendor] = &[$(Vendor::$variant),+];

            fn spec(self) -> VendorSpec {
                match self {
                    $(
                        Vendor::$variant => VendorSpec {
                            name: $name,
                            constant: $constant,
                            env: $env,
                            sha_env_var: $sha,
                            branch_env_var: $branch,
                            username_env_var: $user,
                        },
                    )+
                }
            }

            pub(crate) fn name(self) -> &'static str {
                self.spec().name
            }

            /// The vendor's constant, as recorded in telemetry and platform
            /// environment warnings.
            pub fn constant(self) -> &'static str {
                self.spec().constant
            }

            pub fn sha_env_var(self) -> Option<&'static str> {
                self.spec().sha_env_var
            }

            pub fn branch_env_var(self) -> Option<&'static str> {
                self.spec().branch_env_var
            }

            pub(crate) fn username_env_var(self) -> Option<&'static str> {
                self.spec().username_env_var
            }

            /// Whether `lookup` satisfies this vendor's environment rule.
            pub(crate) fn matches(self, lookup: &impl Fn(&str) -> Option<String>) -> bool {
                self.spec().matches(lookup)
            }
        }
    };
}

vendors! {
    Appcircle: "Appcircle", "APPCIRCLE", any(&["AC_APPCIRCLE"]), None, None, None;
    AppVeyor: "AppVeyor", "APPVEYOR", any(&["APPVEYOR"]), None, None, None;
    AwsCodeBuild: "AWS CodeBuild", "CODEBUILD", any(&["CODEBUILD_BUILD_ARN"]), None, None, None;
    AzurePipelines: "Azure Pipelines", "AZURE_PIPELINES",
        any(&["SYSTEM_TEAMFOUNDATIONCOLLECTIONURI", "TF_BUILD"]), None, None, None;
    Bamboo: "Bamboo", "BAMBOO", any(&["bamboo_planKey"]), None, None, None;
    BitbucketPipelines: "Bitbucket Pipelines", "BITBUCKET", any(&["BITBUCKET_COMMIT"]), None, None,
        None;
    Bitrise: "Bitrise", "BITRISE", any(&["BITRISE_IO"]), None, None, None;
    Buddy: "Buddy", "BUDDY", any(&["BUDDY_WORKSPACE_ID"]), None, None, None;
    Buildkite: "Buildkite", "BUILDKITE", any(&["BUILDKITE"]), None, None, None;
    CircleCi: "CircleCI", "CIRCLE", any(&["CIRCLECI"]), None, None, None;
    CirrusCi: "Cirrus CI", "CIRRUS", any(&["CIRRUS_CI"]), None, None, None;
    Codefresh: "Codefresh", "CODEFRESH", any(&["CF_BUILD_ID"]), None, None, None;
    Codemagic: "Codemagic", "CODEMAGIC", any(&["CM_BUILD_ID"]), None, None, None;
    Codeship: "Codeship", "CODESHIP", equals("CI_NAME", "codeship"), None, None, None;
    Drone: "Drone", "DRONE", any(&["DRONE"]), None, None, None;
    Dsari: "dsari", "DSARI", any(&["DSARI"]), None, None, None;
    ExpoApplicationServices: "Expo Application Services", "EAS", any(&["EAS_BUILD"]), None, None,
        None;
    GitHubActions: "GitHub Actions", "GITHUB_ACTIONS", any(&["GITHUB_ACTIONS"]), Some("GITHUB_SHA"),
        Some("GITHUB_REF_NAME"), Some("GITHUB_ACTOR");
    GitLabCi: "GitLab CI", "GITLAB", any(&["GITLAB_CI"]), None, None, None;
    GoCd: "GoCD", "GOCD", any(&["GO_PIPELINE_LABEL"]), None, None, None;
    GoogleCloudBuild: "Google Cloud Build", "GOOGLE_CLOUD_BUILD", any(&["BUILDER_OUTPUT"]), None,
        None, None;
    LayerCi: "LayerCI", "LAYERCI", any(&["LAYERCI"]), None, None, None;
    Gerrit: "Gerrit", "GERRIT", any(&["GERRIT_PROJECT"]), None, None, None;
    Hudson: "Hudson", "HUDSON", any(&["HUDSON"]), None, None, None;
    Jenkins: "Jenkins", "JENKINS", all(&["JENKINS_URL", "BUILD_ID"]), None, None, None;
    MagnumCi: "Magnum CI", "MAGNUM", any(&["MAGNUM"]), None, None, None;
    NetlifyCi: "Netlify CI", "NETLIFY", any(&["NETLIFY"]), None, None, None;
    Nevercode: "Nevercode", "NEVERCODE", any(&["NEVERCODE"]), None, None, None;
    ReleaseHub: "ReleaseHub", "RELEASEHUB", any(&["RELEASE_BUILD_ID"]), None, None, None;
    Render: "Render", "RENDER", any(&["RENDER"]), None, None, None;
    SailCi: "Sail CI", "SAIL", any(&["SAILCI"]), None, None, None;
    Screwdriver: "Screwdriver", "SCREWDRIVER", any(&["SCREWDRIVER"]), None, None, None;
    Semaphore: "Semaphore", "SEMAPHORE", any(&["SEMAPHORE"]), None, None, None;
    Shippable: "Shippable", "SHIPPABLE", any(&["SHIPPABLE"]), None, None, None;
    SolanoCi: "Solano CI", "SOLANO", any(&["TDDIUM"]), None, None, None;
    Sourcehut: "Sourcehut", "SOURCEHUT", equals("CI_NAME", "sourcehut"), None, None, None;
    StriderCd: "Strider CD", "STRIDER", any(&["STRIDER"]), None, None, None;
    TaskCluster: "TaskCluster", "TASKCLUSTER", any(&["TASK_ID", "RUN_ID"]), None, None, None;
    TeamCity: "TeamCity", "TEAMCITY", any(&["TEAMCITY_VERSION"]), None, None, None;
    TravisCi: "Travis CI", "TRAVIS", any(&["TRAVIS"]), None, None, None;
    Vercel: "Vercel", "VERCEL", any(&["NOW_BUILDER", "VERCEL"]), Some("VERCEL_GIT_COMMIT_SHA"),
        Some("VERCEL_GIT_COMMIT_REF"), Some("VERCEL_GIT_COMMIT_AUTHOR_LOGIN");
    VisualStudioAppCenter: "Visual Studio App Center", "APPCENTER", any(&["APPCENTER"]), None, None,
        None;
    Woodpecker: "Woodpecker", "WOODPECKER", equals("CI", "woodpecker"), None, None, None;
    XcodeCloud: "Xcode Cloud", "XCODE_CLOUD", any(&["CI_XCODE_PROJECT"]), None, None, None;
    XcodeServer: "Xcode Server", "XCODE_SERVER", any(&["XCS"]), None, None, None;
}
