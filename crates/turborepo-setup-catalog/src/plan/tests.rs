use proptest::{
    prelude::*,
    test_runner::{TestCaseError, TestRunner},
};
use turborepo_setup::lock::additional::{TARGETS, lock_platform};
use turborepo_turbo_json::ArtifactFormat::{Binary, TarGz, TarXz, Zip};

use super::*;
use crate::{
    Registry,
    tests::{proptest_config, request},
};

const NAMES: &str = concat!(
    "# Fixture names.\n",
    "prefixed\texample/prefixed\n",
    "http-tool\texample/http-tool\n",
    "raw\texample/raw\n",
);

pub(crate) const REGISTRY: &str = r#"
packages:
  - type: github_release
    repo_owner: example
    repo_name: prefixed
    version_prefix: tool-
    asset: prefixed-{{.SemVer}}-{{.OS}}-{{.Arch}}.{{.Format}}
    format: tar.gz
    replacements:
      amd64: x86_64
      darwin: macos
    files:
      - name: prefixed
        src: "{{.AssetWithoutExt}}/bin/prefixed"
      - name: prefixed-helper
        src: "{{.AssetWithoutExt}}/libexec/helper"
    overrides:
      - goos: windows
        format: zip
  - type: http
    repo_owner: example
    repo_name: http-tool
    url: https://downloads.example.test/http-tool/{{trimV .Version}}/http-tool_{{.OS}}_{{.Arch}}.zip
    supported_envs:
      - darwin
      - linux/amd64
  - repo_owner: example
    repo_name: raw
    asset: raw-{{.OS}}-{{.Arch}}
    format: raw
  - repo_owner: other
    repo_name: raw
    asset: raw.tar.gz
  - repo_owner: example
    repo_name: xz
    asset: xz-{{.Version}}-{{.OS}}-{{.Arch}}.tar.xz
    overrides:
      - goos: windows
        asset: xz-{{.Version}}-{{.OS}}-{{.Arch}}.zip
  - repo_owner: example
    repo_name: zst
    asset: zst-{{.Version}}-{{.OS}}-{{.Arch}}.tar.zst
    overrides:
      - goos: windows
        asset: zst-{{.Version}}-{{.OS}}-{{.Arch}}.zip
  - type: go_install
    repo_owner: example
    repo_name: from-source
  - repo_owner: example
    repo_name: renamed
    version_constraint: "false"
    version_overrides:
      - version_constraint: semver("< 2.0.0")
        version_prefix: cli/v
        asset: renamed-{{.OS}}-{{.Arch}}
        format: raw
        complete_windows_ext: false
      - version_constraint: "true"
        version_prefix: "@example/renamed@"
        asset: renamed-{{.SemVer}}-{{.OS}}-{{.Arch}}.zip
  - repo_owner: example
    repo_name: moved
    asset: moved-{{.OS}}-{{.Arch}}
    format: raw
    aliases:
      - name: elsewhere/old-name
  - type: http
    name: example/suite/cli
    repo_owner: example
    repo_name: suite-monorepo
    url: https://downloads.example.test/suite-{{.OS}}.tar.gz
  - type: http
    repo_owner: example
    repo_name: unsafe
    url: http://downloads.example.test/unsafe-{{.OS}}.tar.gz
    files:
      - name: unsafe
        src: ../unsafe
    overrides:
      - goos: darwin
        url: https://downloads.example.test/unsafe.tar.gz
      - goos: windows
        url: https://downloads.example.test/unsafe.tar.gz
        files:
          - name: npm
"#;

fn catalog() -> Catalog<'static> {
    Catalog::new(vec![Registry::aqua_for_tests(NAMES, REGISTRY)])
}

fn plan(id: &str, version: &str, from: Option<&str>) -> Plan {
    catalog().plan(&request(id, version, from)).unwrap()
}

fn first(plan: &Plan, platform: Platform) -> Result<PlannedArtifact, Unavailable> {
    plan.releases[0].platforms[&platform].clone()
}

fn executables(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, path)| ((*name).to_owned(), (*path).to_owned()))
        .collect()
}

#[test]
fn release_names_try_the_recipe_prefix_then_v_then_the_bare_version() {
    let names =
        |plan: &Plan| -> Vec<String> { plan.releases.iter().map(|r| r.name.clone()).collect() };
    assert_eq!(
        names(&plan("prefixed", "1.2.3", None)),
        ["tool-1.2.3", "tool-v1.2.3", "v1.2.3", "1.2.3"]
    );
    assert_eq!(names(&plan("raw", "26.1", None)), ["v26.1", "26.1"]);
    let renamed = plan("renamed", "2.3.0", Some("aqua:example/renamed"));
    assert_eq!(
        names(&renamed),
        [
            "cli/v2.3.0",
            "@example/renamed@2.3.0",
            "@example/renamed@v2.3.0",
            "v2.3.0",
            "2.3.0"
        ]
    );
    let linux =
        |release: usize| renamed.releases[release].platforms[&Platform::LinuxX64Gnu].clone();
    assert!(
        matches!(linux(0), Err(Unavailable::Recipe(_))),
        "{:?}",
        linux(0)
    );
    assert_eq!(
        linux(1).unwrap().url,
        "https://github.com/example/renamed/releases/download/@example/renamed@2.3.0/\
         renamed-2.3.0-linux-amd64.zip"
    );
    let planned = renamed.releases.iter();
    let planned = planned.filter(|release| release.platforms[&Platform::LinuxX64Gnu].is_ok());
    assert_eq!(
        planned.map(|release| &release.name).collect::<Vec<_>>(),
        ["@example/renamed@2.3.0", "@example/renamed@v2.3.0"]
    );
    let old = plan("renamed", "1.9.4", Some("aqua:example/renamed"));
    assert_eq!(
        first(&old, Platform::LinuxX64Gnu).unwrap().url,
        "https://github.com/example/renamed/releases/download/cli/v1.9.4/renamed-linux-amd64"
    );
    assert_eq!(
        first(&old, Platform::WindowsX64),
        Ok(PlannedArtifact {
            url: "https://github.com/example/renamed/releases/download/cli/v1.9.4/\
                  renamed-windows-amd64"
                .into(),
            format: Binary,
            executables: executables(&[("renamed", "renamed.exe")]),
        })
    );
    for release in plan("prefixed", "1.2.3", None).releases {
        assert_eq!(
            release.platforms.keys().copied().collect::<Vec<_>>(),
            [
                Platform::MacosX64,
                Platform::MacosArm64,
                Platform::LinuxX64Gnu,
                Platform::LinuxArm64Gnu,
                Platform::WindowsX64
            ]
        );
    }

    // A prefix ending in `/` still receives a `v`-prefixed release candidate,
    // while one ending in `v` does not double the `v`.
    let slash_prefix = r#"
packages:
  - type: github_release
    repo_owner: example
    repo_name: slashed
    version_prefix: slashed/
    asset: slashed_{{.Version}}_{{.OS}}_{{.Arch}}.tar.gz
"#;
    let slashed = Catalog::new(vec![Registry::aqua_for_tests(
        "slashed\texample/slashed\n",
        slash_prefix,
    )])
    .plan(&request("slashed", "5.8.3", None))
    .unwrap();
    assert_eq!(
        names(&slashed),
        ["slashed/5.8.3", "slashed/v5.8.3", "v5.8.3", "5.8.3"]
    );
    assert_eq!(
        slashed.releases[1].platforms[&Platform::LinuxX64Gnu]
            .as_ref()
            .unwrap()
            .url,
        "https://github.com/example/slashed/releases/download/slashed/v5.8.3/\
         slashed_slashed/v5.8.3_linux_amd64.tar.gz"
    );
}

#[test]
fn github_releases_plan_their_asset_and_declared_files() {
    let plan = plan("prefixed", "1.2.3", None);
    assert_eq!(plan.source, "aqua:example/prefixed");
    assert_eq!(
        first(&plan, Platform::LinuxX64Gnu),
        Ok(PlannedArtifact {
            url: "https://github.com/example/prefixed/releases/download/tool-1.2.3/\
                  prefixed-1.2.3-linux-x86_64.tar.gz"
                .into(),
            format: TarGz,
            executables: executables(&[
                ("prefixed", "prefixed-1.2.3-linux-x86_64/bin/prefixed"),
                ("prefixed-helper", "prefixed-1.2.3-linux-x86_64/libexec/helper"),
            ]),
        })
    );
    assert_eq!(
        first(&plan, Platform::MacosArm64).unwrap().url,
        "https://github.com/example/prefixed/releases/download/tool-1.2.3/\
         prefixed-1.2.3-macos-arm64.tar.gz"
    );
    assert_eq!(
        first(&plan, Platform::WindowsX64),
        Ok(PlannedArtifact {
            url: "https://github.com/example/prefixed/releases/download/tool-1.2.3/\
                  prefixed-1.2.3-windows-x86_64.zip"
                .into(),
            format: Zip,
            executables: executables(&[
                ("prefixed", "prefixed-1.2.3-windows-x86_64/bin/prefixed.exe"),
                (
                    "prefixed-helper",
                    "prefixed-1.2.3-windows-x86_64/libexec/helper.exe"
                ),
            ]),
        })
    );
    let v = plan.releases[2].platforms[&Platform::LinuxX64Gnu]
        .clone()
        .unwrap();
    assert_eq!(
        v.url,
        "https://github.com/example/prefixed/releases/download/v1.2.3/\
         prefixed-v1.2.3-linux-x86_64.tar.gz"
    );
}

#[test]
fn http_recipes_plan_their_url_default_file_and_supported_platforms() {
    let plan = plan("http-tool", "2.0.0", None);
    assert_eq!(plan.source, "aqua:example/http-tool");
    assert_eq!(
        first(&plan, Platform::LinuxX64Gnu),
        Ok(PlannedArtifact {
            url: "https://downloads.example.test/http-tool/2.0.0/http-tool_linux_amd64.zip".into(),
            format: Zip,
            executables: executables(&[("http-tool", "http-tool")]),
        })
    );
    assert!(first(&plan, Platform::MacosX64).is_ok());
    assert!(first(&plan, Platform::MacosArm64).is_ok());
    for unsupported in [Platform::LinuxArm64Gnu, Platform::WindowsX64] {
        assert_eq!(first(&plan, unsupported), Err(Unavailable::Platform));
    }
}

#[test]
fn the_default_command_is_named_after_the_recipe_not_the_declared_id() {
    let command = |from: &str| {
        let planned = first(&plan("tool", "1.0.0", Some(from)), Platform::LinuxX64Gnu);
        planned.unwrap().executables
    };
    assert_eq!(
        command("aqua:example/moved"),
        executables(&[("moved", "moved")])
    );
    assert_eq!(
        command("aqua:elsewhere/old-name"),
        command("aqua:example/moved")
    );
    assert_eq!(
        command("aqua:example/suite/cli"),
        executables(&[("cli", "cli")])
    );
}

#[test]
fn raw_downloads_are_one_binary_installed_under_its_name() {
    let plan = plan("raw", "26.1", None);
    assert_eq!(
        first(&plan, Platform::MacosArm64),
        Ok(PlannedArtifact {
            url: "https://github.com/example/raw/releases/download/v26.1/raw-darwin-arm64".into(),
            format: Binary,
            executables: executables(&[("raw", "raw")]),
        })
    );
    assert_eq!(
        first(&plan, Platform::WindowsX64),
        Ok(PlannedArtifact {
            url: "https://github.com/example/raw/releases/download/v26.1/raw-windows-amd64.exe"
                .into(),
            format: Binary,
            executables: executables(&[("raw", "raw.exe")]),
        })
    );
}

#[test]
fn platforms_a_recipe_cannot_install_are_left_out_with_a_reason() {
    let xz = plan("xz", "5.8.1", Some("aqua:example/xz"));
    assert_eq!(first(&xz, Platform::LinuxX64Gnu).unwrap().format, TarXz);
    assert_eq!(first(&xz, Platform::WindowsX64).unwrap().format, Zip);

    let zst = plan("zst", "5.8.1", Some("aqua:example/zst"));
    assert_eq!(
        first(&zst, Platform::LinuxX64Gnu),
        Err(Unavailable::Format("tar.zst".into()))
    );
    assert!(
        Unavailable::Format("tar.zst".into())
            .to_string()
            .contains("tar.zst")
    );
    assert_eq!(first(&zst, Platform::WindowsX64).unwrap().format, Zip);

    let source = plan("from-source", "1.0.0", Some("aqua:example/from-source"));
    for planned in source.releases[0].platforms.values() {
        assert_eq!(planned, &Err(Unavailable::Kind("go_install".into())));
    }

    let unsafe_recipe = plan("unsafe", "1.0.0", Some("aqua:example/unsafe"));
    for platform in [
        Platform::LinuxX64Gnu,
        Platform::MacosArm64,
        Platform::WindowsX64,
    ] {
        let planned = first(&unsafe_recipe, platform);
        assert!(
            matches!(planned, Err(Unavailable::Recipe(_))),
            "{platform:?}: {planned:?}"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SemVer(u8, u8, u8);

impl SemVer {
    fn bare(self) -> String {
        format!("{}.{}.{}", self.0, self.1, self.2)
    }

    fn v(self) -> String {
        format!("v{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Clone, Debug)]
enum VersionRule {
    Exact(SemVer),
    ExactList(Vec<SemVer>),
    Range { min: SemVer, max_excl: SemVer },
    AtLeast(SemVer),
    Below(SemVer),
    CatchAll,
}

impl VersionRule {
    fn yaml_constraint(&self) -> String {
        match self {
            Self::Exact(v) => format!("Version == \"{}\"", v.v()),
            Self::ExactList(list) => {
                let items: Vec<_> = list.iter().map(|v| format!("\"{}\"", v.v())).collect();
                format!("Version in [{}]", items.join(", "))
            }
            Self::Range { min, max_excl } => {
                format!("semver(\">= {}, < {}\")", min.bare(), max_excl.bare())
            }
            Self::AtLeast(min) => format!("semver(\">= {}\")", min.bare()),
            Self::Below(max_excl) => format!("semver(\"< {}\")", max_excl.bare()),
            Self::CatchAll => "\"true\"".to_owned(),
        }
    }

    fn matches(&self, version: SemVer, with_v: bool) -> bool {
        match self {
            Self::Exact(target) => with_v && version == *target,
            Self::ExactList(list) => with_v && list.contains(&version),
            Self::Range { min, max_excl } => version >= *min && version < *max_excl,
            Self::AtLeast(min) => version >= *min,
            Self::Below(max_excl) => version < *max_excl,
            Self::CatchAll => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleOutcome {
    Asset,
    ErrorMessage,
    NoAsset,
}

fn semver_strategy() -> impl Strategy<Value = SemVer> {
    (0u8..=4, 0u8..=4, 0u8..=4).prop_map(|(maj, min, pat)| SemVer(maj, min, pat))
}

fn version_rule_strategy() -> impl Strategy<Value = VersionRule> {
    prop_oneof![
        3 => semver_strategy().prop_map(VersionRule::Exact),
        2 => prop::collection::vec(semver_strategy(), 1..=3).prop_map(VersionRule::ExactList),
        3 => (semver_strategy(), semver_strategy()).prop_map(|(a, b)| {
            let (min, max_excl) = if a <= b { (a, b) } else { (b, a) };
            VersionRule::Range { min, max_excl }
        }),
        2 => semver_strategy().prop_map(VersionRule::AtLeast),
        2 => semver_strategy().prop_map(VersionRule::Below),
        1 => Just(VersionRule::CatchAll),
    ]
}

fn rule_outcome_strategy() -> impl Strategy<Value = RuleOutcome> {
    prop_oneof![
        4 => Just(RuleOutcome::Asset),
        1 => Just(RuleOutcome::ErrorMessage),
        1 => Just(RuleOutcome::NoAsset),
    ]
}

fn check_version_override_contract(
    base_constraint: Option<VersionRule>,
    overrides: Vec<(VersionRule, RuleOutcome)>,
    requested: SemVer,
) -> Result<(), TestCaseError> {
    let mut yaml = String::from(
        "packages:\n  - type: http\n    repo_owner: example\n    repo_name: tool\n    \
         url: https://downloads.example.test/base/{{.Version}}/tool-{{.OS}}-{{.Arch}}.tar.gz\n",
    );
    match &base_constraint {
        Some(rule) => yaml.push_str(&format!(
            "    version_constraint: {}\n",
            rule.yaml_constraint()
        )),
        None => yaml.push_str("    version_constraint: \"false\"\n"),
    }
    yaml.push_str("    version_overrides:\n");
    for (idx, (rule, outcome)) in overrides.iter().enumerate() {
        yaml.push_str(&format!(
            "      - version_constraint: {}\n",
            rule.yaml_constraint()
        ));
        match outcome {
            RuleOutcome::Asset => yaml.push_str(&format!(
                "        url: https://downloads.example.test/rule-{idx}/{{{{.Version}}}}/tool-{{{{.OS}}}}-{{{{.Arch}}}}.tar.gz\n"
            )),
            RuleOutcome::ErrorMessage => yaml.push_str(&format!(
                "        error_message: rule-{idx} is built from source\n"
            )),
            RuleOutcome::NoAsset => yaml.push_str("        no_asset: true\n"),
        }
    }

    let catalog = Catalog::new(vec![Registry::aqua_for_tests(
        "tool\texample/tool\n",
        &yaml,
    )]);
    let planned = catalog
        .plan(&request("tool", &requested.bare(), None))
        .unwrap();
    prop_assert_eq!(planned.releases.len(), 2);

    for (release_idx, with_v) in [(0usize, true), (1usize, false)] {
        let release = &planned.releases[release_idx];
        let expected_tag = if with_v {
            requested.v()
        } else {
            requested.bare()
        };
        prop_assert_eq!(&release.name, &expected_tag);

        let expected = if base_constraint
            .as_ref()
            .is_some_and(|rule| rule.matches(requested, with_v))
        {
            Ok(format!(
                "https://downloads.example.test/base/{expected_tag}/tool-linux-arm64.tar.gz"
            ))
        } else if let Some((idx, (_, outcome))) = overrides
            .iter()
            .enumerate()
            .find(|(_, (rule, _))| rule.matches(requested, with_v))
        {
            match outcome {
                RuleOutcome::Asset => Ok(format!(
                    "https://downloads.example.test/rule-{idx}/{expected_tag}/tool-linux-arm64.tar.gz"
                )),
                RuleOutcome::ErrorMessage => {
                    Err(Unavailable::Message(format!("rule-{idx} is built from source")))
                }
                RuleOutcome::NoAsset => Err(Unavailable::NoAsset),
            }
        } else {
            Ok(format!(
                "https://downloads.example.test/base/{expected_tag}/tool-linux-arm64.tar.gz"
            ))
        };

        let actual = release.platforms[&Platform::LinuxArm64Gnu]
            .as_ref()
            .map(|artifact| artifact.url.clone())
            .map_err(Clone::clone);
        prop_assert_eq!(actual, expected);
    }

    Ok(())
}

fn run_version_override_contract(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(file!(), cases));
    let strategy = (
        prop::option::of(version_rule_strategy()),
        prop::collection::vec((version_rule_strategy(), rule_outcome_strategy()), 1..=5),
        semver_strategy(),
    );
    runner
        .run(&strategy, |(base, overrides, requested)| {
            check_version_override_contract(base, overrides, requested)
        })
        .unwrap();
}

#[test]
fn exact_and_ranged_version_overrides_follow_first_match_order() {
    run_version_override_contract(48);
}

#[test]
#[ignore = "extended proptest exploration"]
fn exact_and_ranged_version_overrides_follow_first_match_order_extended() {
    run_version_override_contract(256);
}

#[test]
fn exact_vs_ranged_override_order_is_intentional() {
    let exact_first = r#"
packages:
  - type: http
    repo_owner: example
    repo_name: ordered
    url: https://downloads.example.test/fallback/{{.Version}}.tar.gz
    version_constraint: "false"
    version_overrides:
      - version_constraint: Version == "v1.5.0"
        url: https://downloads.example.test/exact/{{.Version}}.tar.gz
      - version_constraint: semver(">= 1.0.0, < 2.0.0")
        url: https://downloads.example.test/range/{{.Version}}.tar.gz
"#;
    let range_first = r#"
packages:
  - type: http
    repo_owner: example
    repo_name: ordered
    url: https://downloads.example.test/fallback/{{.Version}}.tar.gz
    version_constraint: "false"
    version_overrides:
      - version_constraint: semver(">= 1.0.0, < 2.0.0")
        url: https://downloads.example.test/range/{{.Version}}.tar.gz
      - version_constraint: Version == "v1.5.0"
        url: https://downloads.example.test/exact/{{.Version}}.tar.gz
"#;
    let url_of = |yaml: &str, version: &str| {
        let catalog = Catalog::new(vec![Registry::aqua_for_tests(
            "ordered\texample/ordered\n",
            yaml,
        )]);
        first(
            &catalog.plan(&request("ordered", version, None)).unwrap(),
            Platform::LinuxX64Gnu,
        )
        .unwrap()
        .url
    };

    assert_eq!(
        url_of(exact_first, "1.5.0"),
        "https://downloads.example.test/exact/v1.5.0.tar.gz"
    );
    assert_eq!(
        url_of(exact_first, "1.4.0"),
        "https://downloads.example.test/range/v1.4.0.tar.gz"
    );
    assert_eq!(
        url_of(exact_first, "2.0.0"),
        "https://downloads.example.test/fallback/v2.0.0.tar.gz"
    );
    assert_eq!(
        url_of(range_first, "1.5.0"),
        "https://downloads.example.test/range/v1.5.0.tar.gz"
    );
}

const ENV_TOKENS: &[&str] = &[
    "all",
    "darwin",
    "linux",
    "windows",
    "amd64",
    "arm64",
    "darwin/amd64",
    "darwin/arm64",
    "linux/amd64",
    "linux/arm64",
    "windows/amd64",
    "windows/arm64",
    "freebsd",
    "linux/386",
];

fn env_allows_target(envs: &[&str], target: &Target) -> bool {
    envs.is_empty()
        || envs.iter().any(|&env| {
            env == "all"
                || env == target.os
                || env == target.arch
                || env == format!("{}/{}", target.os, target.arch)
        })
}

fn check_supported_envs(envs: &[&str]) -> Result<(), TestCaseError> {
    let mut yaml = String::from(
        "packages:\n  - type: http\n    repo_owner: example\n    repo_name: tool\n    \
         url: https://downloads.example.test/tool-{{.OS}}-{{.Arch}}.zip\n",
    );
    if !envs.is_empty() {
        yaml.push_str("    supported_envs:\n");
        for env in envs {
            yaml.push_str(&format!("      - {env}\n"));
        }
    }
    let catalog = Catalog::new(vec![Registry::aqua_for_tests(
        "tool\texample/tool\n",
        &yaml,
    )]);
    let planned = catalog.plan(&request("tool", "1.0.0", None)).unwrap();
    for platform in TARGETS {
        let target = Target::of(platform);
        let cell = &planned.releases[0].platforms[&lock_platform(platform)];
        if env_allows_target(envs, &target) {
            prop_assert!(
                cell.is_ok(),
                "envs={envs:?} should allow {platform:?}: {cell:?}"
            );
        } else {
            prop_assert_eq!(cell, &Err(Unavailable::Platform));
        }
    }
    Ok(())
}

#[test]
fn supported_envs_filters_target_platforms_and_preserves_precedence() {
    check_supported_envs(&[]).unwrap();
    for &token in ENV_TOKENS {
        check_supported_envs(&[token]).unwrap();
    }

    let mut runner = TestRunner::new(proptest_config(file!(), 48));
    let strategy = prop::collection::vec(0..ENV_TOKENS.len(), 0..=5);
    runner
        .run(&strategy, |indices| {
            let envs: Vec<_> = indices.into_iter().map(|i| ENV_TOKENS[i]).collect();
            check_supported_envs(&envs)
        })
        .unwrap();

    for (extra, expected) in [
        (
            "    supported_envs:\n      - freebsd\n    error_message: gone\n",
            Unavailable::Message("gone".into()),
        ),
        (
            "    supported_envs:\n      - freebsd\n    no_asset: true\n",
            Unavailable::NoAsset,
        ),
        (
            "    supported_envs:\n      - freebsd\n    private: true\n",
            Unavailable::Platform,
        ),
        (
            "    type: go_install\n    supported_envs:\n      - freebsd\n",
            Unavailable::Platform,
        ),
    ] {
        let yaml = format!(
            "packages:\n  - repo_owner: example\n    repo_name: prec\n    \
             url: https://downloads.example.test/prec.zip\n{extra}"
        );
        let catalog = Catalog::new(vec![Registry::aqua_for_tests(
            "prec\texample/prec\n",
            &yaml,
        )]);
        let planned = catalog.plan(&request("prec", "1.0.0", None)).unwrap();
        assert_eq!(
            first(&planned, Platform::LinuxX64Gnu),
            Err(expected),
            "{extra}"
        );
    }
}

#[test]
fn a_long_registry_diagnostic_is_cut_before_every_planned_cell_keeps_it() {
    let wordy = "x".repeat(200 * 1024);
    let prefixes: String = (0..32)
        .map(|prefix| {
            format!("      - version_constraint: \"false\"\n        version_prefix: p{prefix}-\n")
        })
        .collect();
    let registry = format!(
        "packages:\n  - type: http\n    repo_owner: example\n    repo_name: wordy\n    url: \
         https://e.test/wordy\n    format: raw\n    version_constraint: \"false\"\n    \
         version_overrides:\n      - version_constraint: \"true\"\n        error_message: |\n          \
         {wordy}\n{prefixes}"
    );
    let catalog = Catalog::new(vec![Registry::aqua_for_tests(
        "wordy\texample/wordy\n",
        &registry,
    )]);
    let planned = catalog.plan(&request("wordy", "1.0.0", None)).unwrap();
    assert_eq!(planned.releases.len(), 32 * 2 + 2);
    let mut kept = 0;
    for release in &planned.releases {
        for (platform, cell) in &release.platforms {
            let Err(Unavailable::Message(message)) = cell else {
                panic!(
                    "{platform:?} of {} planned something: {cell:?}",
                    release.name
                );
            };
            assert!(message.ends_with('…'), "{}", message.len());
            kept += message.len();
        }
    }
    assert!(
        kept < 1024 * 1024,
        "a plan kept {kept} bytes of a 200 KiB diagnostic"
    );
}

#[test]
fn a_recipe_that_names_more_than_turbo_setup_keeps_is_left_out() {
    let entries: String = (0..32)
        .map(|file| {
            let path = format!("f{file}-{}", "x".repeat(190));
            format!("      - name: {path}\n        src: {path}\n")
        })
        .collect();
    let registry = format!(
        "packages:\n  - type: http\n    repo_owner: example\n    repo_name: heavy\n    url: \
         https://e.test/heavy\n    format: tar.gz\n    files:\n{entries}"
    );
    let catalog = Catalog::new(vec![Registry::aqua_for_tests(
        "heavy\texample/heavy\n",
        &registry,
    )]);
    let planned = catalog.plan(&request("heavy", "1.0.0", None)).unwrap();
    for release in &planned.releases {
        for (platform, cell) in &release.platforms {
            assert_eq!(cell, &Err(Unavailable::ArtifactTooLarge), "{platform:?}");
        }
    }
}
