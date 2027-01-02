#![allow(clippy::unwrap_used, clippy::expect_used)]

mod oracle;

use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    process::Command,
};

use oracle::{
    EvidenceGap, MissedFailure, MissedFailureReason, NormalSkips, OracleRun, OracleRunner,
    ProposalDecision, SelectorInventory, SelectorProposal, TargetId, TargetKind, TestConfig,
    TestKey, TestOutcome, compare, record_doctest_results,
};
use turbopath::AbsoluteSystemPathBuf;
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_scm::SCM;
use turborepo_trace::{CargoSelection, Packages, Repo, affected_cargo_packages};

struct FixtureRepo {
    _tmp: tempfile::TempDir,
    _cargo_home: tempfile::TempDir,
    root: PathBuf,
    probe_env: ProbeEnv,
}

impl FixtureRepo {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let cargo_home = tempfile::tempdir().unwrap();
        let probe_env = ProbeEnv::from_managed_overrides([(
            "CARGO_HOME".to_owned(),
            cargo_home.path().to_str().unwrap().to_owned(),
        )]);

        let repo = Self {
            _tmp: tmp,
            _cargo_home: cargo_home,
            root,
            probe_env,
        };
        repo.populate_base_workspace();
        repo.git(&["init", "-q"]);
        repo.commit("base");
        repo
    }

    fn populate_base_workspace(&self) {
        self.write("turbo.json", "{\"tasks\":{\"test\":{}}}\n");
        self.write(
            ".config/nextest.toml",
            "[profile.default]\nfail-fast = false\n",
        );
        self.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\n    \"crates/lib-a\",\n    \"crates/app\",\n    \
             \"crates/test-support\",\n    \"crates/unrelated\",\n]\nresolver = \"2\"\n",
        );

        self.write(
            "crates/lib-a/Cargo.toml",
            "[package]\nname = \"lib-a\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[features]\nstrict = []\n",
        );
        self.write("crates/lib-a/fixtures/expected.txt", "expected-value\n");
        self.write(
            "crates/lib-a/src/lib.rs",
            r#"/// ```
/// assert_eq!(lib_a::value(), 1);
/// ```
pub fn value() -> i32 {
    if cfg!(feature = "strict") {
        2
    } else {
        1
    }
}

/// ```ignore
/// panic!("ignored doctest must not run");
/// ```
pub fn ignored_doc_example() {}

/// ```
/// panic!("baseline_skip doctest must be preserved as normal skip");
/// ```
pub fn baseline_skip_doc_example() {}

/// ```
/// panic!("cfg-gated doctest fails when extra_gate is enabled");
/// ```
#[cfg(extra_gate)]
pub fn cfg_gated_doc_example() {}

#[cfg(test)]
mod tests {
    #[test]
    fn unit_value_is_one() {
        assert_eq!(crate::value(), 1);
    }

    #[test]
    fn config_sensitive() {
        assert_eq!(crate::value(), 1);
    }

    #[cfg(feature = "strict")]
    #[test]
    fn strict_only_check() {
        assert_eq!(crate::value(), 2);
    }

    #[cfg(extra_gate)]
    #[test]
    fn cfg_gated_check() {
        panic!("cfg-gated test fails when extra_gate is enabled");
    }

    #[test]
    #[ignore]
    fn ignored_unit_panics() {
        panic!("ignored unit test must not run");
    }

    #[test]
    fn baseline_skip_unit_panics() {
        panic!("normally skipped unit test must not run");
    }
}
"#,
        );
        self.write(
            "crates/lib-a/tests/common/mod.rs",
            "pub fn helper_token() -> &'static str {\n    \"ok\"\n}\n",
        );
        self.write(
            "crates/lib-a/tests/alpha.rs",
            r#"mod common;

mod shared {
    #[test]
    fn check_value() {
        assert_eq!(lib_a::value(), 1);
    }
}

#[test]
fn reads_fixture_data() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/expected.txt");
    let text = std::fs::read_to_string(path).unwrap();
    assert_eq!(text.trim(), "expected-value");
}

#[test]
fn uses_test_helper() {
    assert_eq!(common::helper_token(), "ok");
}

#[test]
fn unaffected_sibling() {
    assert_eq!(2 + 2, 4);
}
"#,
        );
        self.write(
            "crates/lib-a/tests/beta.rs",
            r#"mod shared {
    #[test]
    fn check_value() {
        assert_eq!(lib_a::value(), 1);
    }
}

#[test]
fn beta_independent() {
    assert_eq!(6, 6);
}

fn sibling_noop() {}

#[test]
fn beta_sibling() {
    sibling_noop();
}
"#,
        );

        self.write(
            "crates/test-support/Cargo.toml",
            "[package]\nname = \"test-support\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        self.write(
            "crates/test-support/src/lib.rs",
            "pub fn expected_app_value() -> i32 {\n    1\n}\n",
        );

        self.write(
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \
             \"2021\"\n\n[dependencies]\nlib-a = { path = \"../lib-a\" \
             }\n\n[dev-dependencies]\ntest-support = { path = \"../test-support\" }\n",
        );
        self.write(
            "crates/app/src/lib.rs",
            r#"/// ```
/// assert_eq!(app::forwarded(), 1);
/// ```
pub fn forwarded() -> i32 {
    lib_a::value()
}
"#,
        );
        self.write(
            "crates/app/tests/integration.rs",
            r#"#[test]
fn app_matches_lib_and_helper() {
    assert_eq!(app::forwarded(), test_support::expected_app_value());
}
"#,
        );

        self.write(
            "crates/unrelated/Cargo.toml",
            "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        self.write(
            "crates/unrelated/src/lib.rs",
            r#"pub fn constant() -> i32 {
    42
}

#[cfg(test)]
mod tests {
    #[test]
    fn unaffected_unit() {
        assert_eq!(crate::constant(), 42);
    }

    #[test]
    #[ignore = "kept ignored"]
    fn ignored_unrelated() {
        panic!("ignored unrelated test must not run");
    }

    #[test]
    fn baseline_skip_unrelated() {
        panic!("baseline skipped unrelated test must not run");
    }
}
"#,
        );
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn replace(&self, rel: &str, from: &str, to: &str) {
        let path = self.root.join(rel);
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(before.contains(from), "{rel} did not contain {from:?}");
        std::fs::write(path, before.replacen(from, to, 1)).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .args(["-C", self.root.to_str().unwrap()])
            .args(["-c", "user.email=test@example.com", "-c", "user.name=test"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit(&self, message: &str) {
        let out = self
            .probe_env
            .command("cargo", &self.root)
            .current_dir(&self.root)
            .args(["generate-lockfile", "--offline"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cargo generate-lockfile: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", message]);
    }

    fn workspace_members(&self) -> HashMap<String, String> {
        let out = self
            .probe_env
            .command("cargo", &self.root)
            .current_dir(&self.root)
            .args([
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--offline",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cargo metadata: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let ids: Vec<&str> = value["workspace_members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap())
            .collect();
        value["packages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|pkg| ids.contains(&pkg["id"].as_str().unwrap()))
            .map(|pkg| {
                (
                    pkg["id"].as_str().unwrap().to_owned(),
                    pkg["name"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    fn cargo_selection(&self) -> Option<CargoSelection> {
        let abs = AbsoluteSystemPathBuf::try_from(self.root.as_path()).unwrap();
        let scm = SCM::new(&abs);
        let packages = Packages::default();
        let turbo_json = abs.join_component("turbo.json");
        let cache = abs.join_components(&[".turbo", "cache"]);
        let repo = Repo {
            root: &abs,
            cwd: &abs,
            packages: &packages,
            scm: &scm,
            root_turbo_json: &turbo_json,
            cache_dir: &cache,
        };
        affected_cargo_packages(
            &repo,
            &self.workspace_members(),
            &[],
            Some("HEAD".to_owned()),
            None,
            &self.probe_env,
        )
        .unwrap()
    }

    fn oracle(&self) -> OracleRunner<'_> {
        OracleRunner::new(&self.root, &self.probe_env)
    }

    fn selector_inventory(&self, config: &TestConfig) -> SelectorInventory {
        self.oracle().discover_inventory(config)
    }
}

#[test]
fn source_edit_compares_real_selector_against_unfiltered_suite_and_skips_unaffected() {
    let repo = FixtureRepo::new();
    repo.replace(
        "crates/lib-a/src/lib.rs",
        "    } else {\n        1\n    }",
        "    } else {\n        99\n    }",
    );

    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);
    let selection = repo.cargo_selection();
    assert!(
        selection.is_some(),
        "source edit to lib-a should produce a narrowed CargoSelection"
    );

    let inventory = repo.selector_inventory(&config);
    let oracle_run = repo.oracle().run(config.clone(), normal_skips.clone());
    let proposal = SelectorProposal::from_cargo_selection(
        &inventory,
        &config,
        selection.as_ref(),
        &normal_skips,
    );
    let report = compare(&oracle_run, &proposal);
    report.verify().unwrap_or_else(|err| panic!("{err}"));

    let lib_unit = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &config,
            "tests::unit_value_is_one",
        )
        .unwrap();
    let lib_doc = oracle_run.find_doctest("lib-a", &config, "value").unwrap();
    let app_doc = oracle_run
        .find_doctest("app", &config, "forwarded")
        .unwrap();
    let app_integration = oracle_run
        .find_key(
            "app",
            TargetKind::IntegrationTest,
            "integration",
            &config,
            "app_matches_lib_and_helper",
        )
        .unwrap();
    let unrelated_unit = oracle_run
        .find_key(
            "unrelated",
            TargetKind::Lib,
            "unrelated",
            &config,
            "tests::unaffected_unit",
        )
        .unwrap();
    let ignored_unit = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &config,
            "tests::ignored_unit_panics",
        )
        .unwrap();
    let ignored_unrelated = oracle_run
        .find_key(
            "unrelated",
            TargetKind::Lib,
            "unrelated",
            &config,
            "tests::ignored_unrelated",
        )
        .unwrap();
    let ignored_doc = oracle_run
        .find_doctest("lib-a", &config, "ignored_doc_example")
        .unwrap();
    let normal_skip_unit = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &config,
            "tests::baseline_skip_unit_panics",
        )
        .unwrap();
    let normal_skip_unrelated = oracle_run
        .find_key(
            "unrelated",
            TargetKind::Lib,
            "unrelated",
            &config,
            "tests::baseline_skip_unrelated",
        )
        .unwrap();
    let normal_skip_doc = oracle_run
        .find_doctest("lib-a", &config, "baseline_skip_doc_example")
        .unwrap();

    for failing in [&lib_unit, &lib_doc, &app_doc, &app_integration] {
        assert!(
            report.failed_ids.contains(failing),
            "expected unfiltered failure for {failing}"
        );
        assert!(
            report.proposed_run_ids.contains(failing),
            "expected selector to run failing test {failing}"
        );
    }

    assert!(
        report.proposed_skip_ids.contains(&unrelated_unit),
        "known unaffected test should be proposed as skipped"
    );
    assert_eq!(oracle_run.tests[&unrelated_unit], TestOutcome::Passed);

    for ignored in [&ignored_unit, &ignored_unrelated, &ignored_doc] {
        assert!(
            report.ignored_ids.contains(ignored),
            "ignored test {ignored} must be classified as Ignored"
        );
        assert!(!report.normal_skipped_ids.contains(ignored));
        assert!(!report.proposed_skip_ids.contains(ignored));
    }

    for skipped in [&normal_skip_unit, &normal_skip_unrelated, &normal_skip_doc] {
        assert!(
            report.normal_skipped_ids.contains(skipped),
            "baseline skip {skipped} must be preserved as NormalSkipped"
        );
        assert!(!report.ignored_ids.contains(skipped));
        assert!(!report.proposed_skip_ids.contains(skipped));
    }

    assert!(report.doctest_ids.contains(&lib_doc));
    assert!(report.doctest_ids.contains(&app_doc));
    assert!(report.doctest_ids.contains(&ignored_doc));
    assert!(report.doctest_ids.contains(&normal_skip_doc));
    assert!(!report.doctest_ids.contains(&lib_unit));
    assert_eq!(report.counts.discovered_total, 19);
    assert_eq!(report.counts.runnable_total, 13);
    assert_eq!(report.counts.ignored_total, 3);
    assert_eq!(report.counts.normal_skipped_total, 3);
    assert_eq!(report.counts.doctests_total, 4);
    assert_eq!(report.counts.failed_total, 7);
    assert_eq!(report.counts.proposed_run, 12);
    assert_eq!(report.counts.proposed_skip, 1);
    assert_eq!(
        report.counts.proposed_run + report.counts.proposed_skip,
        report.counts.runnable_total
    );
}

#[test]
fn test_only_helper_edits_detect_dependent_failures_and_keep_unaffected_skips() {
    let repo = FixtureRepo::new();
    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);

    // Case 1: dev-dependency helper crate used only by `app`.
    repo.replace("crates/test-support/src/lib.rs", "1", "777");
    let selection = repo.cargo_selection();
    assert!(selection.is_some());
    let inventory = repo.selector_inventory(&config);
    let oracle_run = repo.oracle().run(config.clone(), normal_skips.clone());
    let proposal = SelectorProposal::from_cargo_selection(
        &inventory,
        &config,
        selection.as_ref(),
        &normal_skips,
    );
    let report = compare(&oracle_run, &proposal);
    report.verify().unwrap_or_else(|err| panic!("{err}"));

    let app_test = oracle_run
        .find_key(
            "app",
            TargetKind::IntegrationTest,
            "integration",
            &config,
            "app_matches_lib_and_helper",
        )
        .unwrap();
    let lib_unit = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &config,
            "tests::unit_value_is_one",
        )
        .unwrap();
    let unrelated_unit = oracle_run
        .find_key(
            "unrelated",
            TargetKind::Lib,
            "unrelated",
            &config,
            "tests::unaffected_unit",
        )
        .unwrap();

    assert!(report.failed_ids.contains(&app_test));
    assert!(report.proposed_run_ids.contains(&app_test));
    assert!(report.proposed_skip_ids.contains(&lib_unit));
    assert!(report.proposed_skip_ids.contains(&unrelated_unit));
    assert_eq!(report.counts.runnable_total, 13);
    assert_eq!(report.counts.failed_total, 1);
    assert_eq!(report.counts.proposed_run, 2);
    assert_eq!(report.counts.proposed_skip, 11);

    // Case 2: test-only helper module shared only by `lib-a`'s `alpha` target.
    repo.replace("crates/test-support/src/lib.rs", "777", "1");
    repo.replace("crates/lib-a/tests/common/mod.rs", "\"ok\"", "\"broken\"");
    let selection = repo.cargo_selection();
    assert!(selection.is_some());
    let inventory = repo.selector_inventory(&config);
    let oracle_run = repo.oracle().run(config.clone(), normal_skips.clone());
    let proposal = SelectorProposal::from_cargo_selection(
        &inventory,
        &config,
        selection.as_ref(),
        &normal_skips,
    );
    let report = compare(&oracle_run, &proposal);
    report.verify().unwrap_or_else(|err| panic!("{err}"));

    let alpha_helper = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "alpha",
            &config,
            "uses_test_helper",
        )
        .unwrap();
    let beta_test = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "beta_independent",
        )
        .unwrap();
    assert!(report.failed_ids.contains(&alpha_helper));
    assert!(report.proposed_run_ids.contains(&alpha_helper));
    assert!(report.proposed_skip_ids.contains(&beta_test));
    assert!(report.proposed_skip_ids.contains(&unrelated_unit));
    assert_eq!(report.counts.runnable_total, 13);
    assert_eq!(report.counts.failed_total, 1);
    assert_eq!(report.counts.proposed_run, 4);
    assert_eq!(report.counts.proposed_skip, 9);
}

#[test]
fn data_file_edit_detects_reader_failure_and_keeps_unrelated_tests_skipped() {
    let repo = FixtureRepo::new();
    repo.write("crates/lib-a/fixtures/expected.txt", "changed-value\n");

    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);
    let selection = repo.cargo_selection();
    assert!(selection.is_some());

    let inventory = repo.selector_inventory(&config);
    let oracle_run = repo.oracle().run(config.clone(), normal_skips.clone());
    let proposal = SelectorProposal::from_cargo_selection(
        &inventory,
        &config,
        selection.as_ref(),
        &normal_skips,
    );
    let report = compare(&oracle_run, &proposal);
    report.verify().unwrap_or_else(|err| panic!("{err}"));

    let reader_test = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "alpha",
            &config,
            "reads_fixture_data",
        )
        .unwrap();
    let beta_test = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "beta_independent",
        )
        .unwrap();
    let unrelated_unit = oracle_run
        .find_key(
            "unrelated",
            TargetKind::Lib,
            "unrelated",
            &config,
            "tests::unaffected_unit",
        )
        .unwrap();

    assert!(report.failed_ids.contains(&reader_test));
    assert!(report.proposed_run_ids.contains(&reader_test));
    assert!(report.proposed_skip_ids.contains(&beta_test));
    assert!(report.proposed_skip_ids.contains(&unrelated_unit));
    assert_eq!(report.counts.runnable_total, 13);
    assert_eq!(report.counts.failed_total, 1);
    assert_eq!(report.counts.proposed_run, 4);
    assert_eq!(report.counts.proposed_skip, 9);
}

#[test]
fn isolated_test_body_edit_validates_function_level_skip_exact() {
    let repo = FixtureRepo::new();
    repo.replace(
        "crates/lib-a/tests/beta.rs",
        "assert_eq!(6, 6);",
        "assert_eq!(6, 7);",
    );

    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);
    let selection = repo.cargo_selection();
    assert!(
        selection
            .as_ref()
            .is_some_and(|s| s.skip_exact.contains("beta_sibling")),
        "expected function-level skip_exact for beta_sibling: {selection:?}"
    );

    let inventory = repo.selector_inventory(&config);
    let oracle_run = repo.oracle().run(config.clone(), normal_skips.clone());
    let proposal = SelectorProposal::from_cargo_selection(
        &inventory,
        &config,
        selection.as_ref(),
        &normal_skips,
    );
    let report = compare(&oracle_run, &proposal);
    report.verify().unwrap_or_else(|err| panic!("{err}"));

    let edited_test = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "beta_independent",
        )
        .unwrap();
    let sibling_test = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "beta_sibling",
        )
        .unwrap();

    assert!(report.failed_ids.contains(&edited_test));
    assert!(report.proposed_run_ids.contains(&edited_test));
    assert!(report.proposed_skip_ids.contains(&sibling_test));
    assert_eq!(oracle_run.tests[&sibling_test], TestOutcome::Passed);
    assert_eq!(report.counts.runnable_total, 13);
    assert_eq!(report.counts.failed_total, 1);
    assert_eq!(report.counts.proposed_run, 2);
    assert_eq!(report.counts.proposed_skip, 11);
}

#[test]
fn deliberately_omitted_failing_test_and_doctest_fail_check_explicitly() {
    let repo = FixtureRepo::new();
    repo.replace(
        "crates/lib-a/src/lib.rs",
        "    } else {\n        1\n    }",
        "    } else {\n        99\n    }",
    );

    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);
    let oracle_run = repo.oracle().run(config.clone(), normal_skips);

    let failing_unit = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &config,
            "tests::unit_value_is_one",
        )
        .unwrap();
    let failing_doc = oracle_run.find_doctest("lib-a", &config, "value").unwrap();

    // Omit a failing unit test.
    let mut omit_unit = SelectorProposal::run_all(&oracle_run);
    omit_unit.propose_skip(&failing_unit);
    let err = compare(&oracle_run, &omit_unit)
        .verify()
        .expect_err("omitting a failing unit test must fail verification");
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: failing_unit.clone(),
            reason: MissedFailureReason::ProposedSkip,
        }]
    );
    let rendered = err.to_string();
    assert!(rendered.contains(&failing_unit.to_string()), "{rendered}");
    assert!(rendered.contains("proposed skip"), "{rendered}");

    // Omit a failing doctest while still running the library unit tests.
    let mut omit_doc = SelectorProposal::run_all(&oracle_run);
    omit_doc.propose_skip(&failing_doc);
    let err = compare(&oracle_run, &omit_doc)
        .verify()
        .expect_err("omitting a failing doctest must fail verification");
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: failing_doc.clone(),
            reason: MissedFailureReason::ProposedSkip,
        }]
    );
    let rendered = err.to_string();
    assert!(rendered.contains("lib-a::doctest:lib_a"), "{rendered}");
}

#[test]
fn duplicate_test_names_across_binaries_are_not_masked() {
    let repo = FixtureRepo::new();
    // Break only `beta`'s `shared::check_value`; `alpha`'s identical name still
    // passes.
    repo.replace(
        "crates/lib-a/tests/beta.rs",
        "assert_eq!(lib_a::value(), 1);",
        "assert_eq!(lib_a::value(), 2);",
    );

    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);
    let oracle_run = repo.oracle().run(config.clone(), normal_skips);

    let alpha_dup = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "alpha",
            &config,
            "shared::check_value",
        )
        .unwrap();
    let beta_dup = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "shared::check_value",
        )
        .unwrap();
    assert_eq!(alpha_dup.name, beta_dup.name);
    assert_ne!(alpha_dup, beta_dup);
    assert_eq!(oracle_run.tests[&alpha_dup], TestOutcome::Passed);
    assert_eq!(oracle_run.tests[&beta_dup], TestOutcome::Failed);

    // Proposing Run for alpha's `shared::check_value` must not mask skipping
    // beta's.
    let mut proposal = SelectorProposal::run_all(&oracle_run);
    proposal.propose_run(&alpha_dup);
    proposal.propose_skip(&beta_dup);

    let err = compare(&oracle_run, &proposal)
        .verify()
        .expect_err("skipping failing duplicate in beta must fail even when alpha passes");
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: beta_dup.clone(),
            reason: MissedFailureReason::ProposedSkip,
        }]
    );
    let rendered = err.to_string();
    assert!(rendered.contains("lib-a::test:beta"), "{rendered}");
    assert!(rendered.contains("shared::check_value"), "{rendered}");
}

#[test]
fn missing_inventory_stale_ids_and_build_errors_fail_check_explicitly() {
    let repo = FixtureRepo::new();
    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);

    // Baseline clean workspace: every runnable test passes.
    let oracle_run = repo.oracle().run(config.clone(), normal_skips.clone());
    assert!(oracle_run.evidence_gaps.is_empty());
    let base_proposal = SelectorProposal::run_all(&oracle_run);
    compare(&oracle_run, &base_proposal)
        .verify()
        .expect("complete inventory on passing suite should pass");

    // 1. Missing entire target binary from selector inventory.
    let beta_target = TargetId::new("lib-a", TargetKind::IntegrationTest, "beta", config.clone());
    let mut missing_target = base_proposal.clone();
    assert!(missing_target.drop_target(&beta_target));
    let err = compare(&oracle_run, &missing_target)
        .verify()
        .expect_err("missing target inventory must fail even when all tests pass");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::MissingTargetInProposal {
                target: beta_target.clone(),
            }),
        "{:?}",
        err.report.evidence_gaps
    );

    // 2. Missing a single test ID inside a known target.
    let one_key = oracle_run
        .find_key(
            "unrelated",
            TargetKind::Lib,
            "unrelated",
            &config,
            "tests::unaffected_unit",
        )
        .unwrap();
    let mut missing_test = base_proposal.clone();
    missing_test.drop_test(&one_key);
    let err = compare(&oracle_run, &missing_test)
        .verify()
        .expect_err("missing test ID must fail even when all tests pass");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::MissingTestInProposal {
                key: one_key.clone(),
            }),
        "{:?}",
        err.report.evidence_gaps
    );

    // 3. Stale/unknown test ID present in proposal but absent from real discovery.
    let phantom_key = TestKey::new(beta_target.clone(), "renamed_or_deleted_test");
    let mut stale_proposal = base_proposal.clone();
    stale_proposal
        .decisions
        .insert(phantom_key.clone(), ProposalDecision::Run);
    let err = compare(&oracle_run, &stale_proposal)
        .verify()
        .expect_err("unknown/stale test ID in proposal must fail verification");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::UnknownTestInProposal { key: phantom_key }),
        "{:?}",
        err.report.evidence_gaps
    );

    // 4. Failing test missing from inventory records BOTH MissingTestInProposal and
    //    MissedFailure.
    repo.replace(
        "crates/lib-a/tests/beta.rs",
        "assert_eq!(6, 6);",
        "assert_eq!(6, 7);",
    );
    let failing_run = repo.oracle().run(config.clone(), normal_skips.clone());
    let failing_beta = failing_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "beta_independent",
        )
        .unwrap();
    let mut missing_failing = SelectorProposal::run_all(&failing_run);
    missing_failing.drop_test(&failing_beta);
    let err = compare(&failing_run, &missing_failing)
        .verify()
        .expect_err("missing failing test must surface both evidence gap and missed failure");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::MissingTestInProposal {
                key: failing_beta.clone(),
            })
    );
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: failing_beta,
            reason: MissedFailureReason::MissingFromInventory,
        }]
    );

    // 5. Unavailable selector proposal produces explicit incomplete evidence.
    let err = compare(
        &oracle_run,
        &SelectorProposal::unavailable("stale trace graph"),
    )
    .verify()
    .expect_err("unavailable selector proposal must fail verification");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::ProposalUnavailable {
                detail: "stale trace graph".to_owned(),
            }),
        "{:?}",
        err.report.evidence_gaps
    );

    // 6. Compilation error produces explicit BuildFailed incomplete evidence.
    repo.write("crates/unrelated/src/lib.rs", "pub fn broken( { }\n");
    let broken_run = repo.oracle().run(config, normal_skips);
    let err = compare(&broken_run, &SelectorProposal::run_all(&broken_run))
        .verify()
        .expect_err("compilation failure must fail verification with incomplete evidence");
    assert!(
        err.report
            .evidence_gaps
            .iter()
            .any(|gap| matches!(gap, EvidenceGap::BuildFailed { .. })),
        "{:?}",
        err.report.evidence_gaps
    );
}

#[test]
fn configuration_key_distinguishes_cargo_features_cfg_flags_and_unification() {
    let repo = FixtureRepo::new();
    let default_cfg = TestConfig::default();
    let strict_cfg = TestConfig::default().with_feature("lib-a/strict");
    let cfg_flag = TestConfig::default().with_cfg("extra_gate");
    let normal_skips = NormalSkips::substring(["baseline_skip"]);

    let oracle_run = repo.oracle().run_configs(
        &[default_cfg.clone(), strict_cfg.clone(), cfg_flag.clone()],
        normal_skips.clone(),
    );
    assert!(
        oracle_run.evidence_gaps.is_empty(),
        "{:?}",
        oracle_run.evidence_gaps
    );

    let default_key = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &default_cfg,
            "tests::config_sensitive",
        )
        .unwrap();
    let strict_key = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &strict_cfg,
            "tests::config_sensitive",
        )
        .unwrap();
    let strict_only_key = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &strict_cfg,
            "tests::strict_only_check",
        )
        .unwrap();
    let cfg_gated_key = oracle_run
        .find_key(
            "lib-a",
            TargetKind::Lib,
            "lib_a",
            &cfg_flag,
            "tests::cfg_gated_check",
        )
        .unwrap();
    let app_strict_doc = oracle_run
        .find_doctest("app", &strict_cfg, "forwarded")
        .unwrap();
    assert!(
        oracle_run
            .find_doctest("lib-a", &default_cfg, "cfg_gated_doc_example")
            .is_none(),
        "cfg-gated doctest must not appear under default config"
    );
    let cfg_gated_doc = oracle_run
        .find_doctest("lib-a", &cfg_flag, "cfg_gated_doc_example")
        .unwrap();
    let cfg_inventory = repo.selector_inventory(&cfg_flag);
    assert!(
        cfg_inventory.tests.contains(&cfg_gated_doc),
        "RUSTDOCFLAGS must pass cfg flags during selector doctest inventory listing"
    );

    assert_eq!(oracle_run.tests[&default_key], TestOutcome::Passed);
    assert_eq!(oracle_run.tests[&strict_key], TestOutcome::Failed);
    assert_eq!(oracle_run.tests[&strict_only_key], TestOutcome::Passed);
    assert_eq!(oracle_run.tests[&cfg_gated_key], TestOutcome::Failed);
    assert_eq!(
        oracle_run.tests[&cfg_gated_doc],
        TestOutcome::Failed,
        "cfg-gated doctest must run and fail when extra_gate is passed via RUSTDOCFLAGS"
    );
    assert_eq!(
        oracle_run.tests[&app_strict_doc],
        TestOutcome::Failed,
        "workspace feature unification must surface cross-crate doctest failure under strict"
    );

    // A proposal generated only for the default config must fail with missing
    // inventory + missed failures for the unanalyzed strict and cfg configs.
    let default_inventory = repo.selector_inventory(&default_cfg);
    let default_only_proposal = SelectorProposal::from_cargo_selection(
        &default_inventory,
        &default_cfg,
        None,
        &normal_skips,
    );
    let err = compare(&oracle_run, &default_only_proposal)
        .verify()
        .expect_err("default-only proposal must not silently satisfy non-default config runs");
    assert!(
        err.report.evidence_gaps.iter().any(
            |gap| matches!(gap, EvidenceGap::MissingTargetInProposal { target } if target.config == strict_cfg)
        )
    );
    assert!(
        err.report.evidence_gaps.iter().any(
            |gap| matches!(gap, EvidenceGap::MissingTargetInProposal { target } if target.config == cfg_flag)
        )
    );
    assert!(
        err.report
            .missed_failures
            .iter()
            .any(|m| m.key == strict_key),
        "{:?}",
        err.report.missed_failures
    );
    assert!(
        err.report
            .missed_failures
            .iter()
            .any(|m| m.key == cfg_gated_key),
        "{:?}",
        err.report.missed_failures
    );
    assert!(
        err.report
            .missed_failures
            .iter()
            .any(|m| m.key == app_strict_doc),
        "{:?}",
        err.report.missed_failures
    );
    assert!(
        err.report
            .missed_failures
            .iter()
            .any(|m| m.key == cfg_gated_doc),
        "{:?}",
        err.report.missed_failures
    );

    // Even with full multi-config inventory, running default does not mask skipping
    // strict.
    let mut partial_cfg_proposal = SelectorProposal::run_all(&oracle_run);
    partial_cfg_proposal.propose_run(&default_key);
    partial_cfg_proposal.propose_skip(&strict_key);
    let err = compare(&oracle_run, &partial_cfg_proposal)
        .verify()
        .expect_err("skipping failing test under strict config must fail verification");
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: strict_key,
            reason: MissedFailureReason::ProposedSkip,
        }]
    );
}

#[test]
fn real_selector_adapter_detects_missing_and_stale_selector_inventory() {
    let repo = FixtureRepo::new();
    let config = TestConfig::default();
    let normal_skips = NormalSkips::substring(["baseline_skip"]);

    // Capture selector-side inventory before the edit introduces a new failing
    // test.
    let stale_inventory = repo.selector_inventory(&config);
    repo.replace(
        "crates/lib-a/tests/beta.rs",
        "fn beta_sibling() {\n    sibling_noop();\n}\n",
        "fn beta_sibling() {\n    sibling_noop();\n}\n\n#[test]\nfn added_failing_test() {\n    \
         assert_eq!(1, 2);\n}\n",
    );

    let selection = repo.cargo_selection();
    let oracle_run = repo.oracle().run(config.clone(), normal_skips.clone());
    let added_key = oracle_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "added_failing_test",
        )
        .unwrap();

    // 1. Stale selector inventory missing the newly added failing test.
    let stale_proposal = SelectorProposal::from_cargo_selection(
        &stale_inventory,
        &config,
        selection.as_ref(),
        &normal_skips,
    );
    let err = compare(&oracle_run, &stale_proposal)
        .verify()
        .expect_err("real selector adapter must fail when selector inventory misses a new test");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::MissingTestInProposal {
                key: added_key.clone(),
            }),
        "{:?}",
        err.report.evidence_gaps
    );
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: added_key,
            reason: MissedFailureReason::MissingFromInventory,
        }]
    );

    // 2. Omitting a test or target from the independent selector inventory input.
    let mut partial_inventory = repo.selector_inventory(&config);
    let unrelated_unit = oracle_run
        .find_key(
            "unrelated",
            TargetKind::Lib,
            "unrelated",
            &config,
            "tests::unaffected_unit",
        )
        .unwrap();
    assert!(partial_inventory.drop_test(&unrelated_unit));
    let alpha_target = TargetId::new(
        "lib-a",
        TargetKind::IntegrationTest,
        "alpha",
        config.clone(),
    );
    assert!(partial_inventory.drop_target(&alpha_target));

    let partial_proposal = SelectorProposal::from_cargo_selection(
        &partial_inventory,
        &config,
        selection.as_ref(),
        &normal_skips,
    );
    let err = compare(&oracle_run, &partial_proposal)
        .verify()
        .expect_err("real selector adapter must report gaps omitted from selector inventory");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::MissingTestInProposal {
                key: unrelated_unit,
            }),
        "{:?}",
        err.report.evidence_gaps
    );
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::MissingTargetInProposal {
                target: alpha_target,
            }),
        "{:?}",
        err.report.evidence_gaps
    );

    // 3. Incomplete `harness_names` on a real CargoSelection omits the missing
    //    test.
    let repo_isolated = FixtureRepo::new();
    repo_isolated.replace(
        "crates/lib-a/tests/beta.rs",
        "assert_eq!(6, 6);",
        "assert_eq!(6, 7);",
    );
    let mut isolated_selection = repo_isolated
        .cargo_selection()
        .expect("isolated edit should produce a narrowed CargoSelection");
    assert!(
        isolated_selection
            .harness_names
            .as_mut()
            .expect("expected harness_names on isolated test edit")
            .remove("beta_independent")
    );
    let isolated_inventory = repo_isolated.selector_inventory(&config);
    let isolated_run = repo_isolated
        .oracle()
        .run(config.clone(), normal_skips.clone());
    let beta_independent = isolated_run
        .find_key(
            "lib-a",
            TargetKind::IntegrationTest,
            "beta",
            &config,
            "beta_independent",
        )
        .unwrap();

    let incomplete_harness_proposal = SelectorProposal::from_cargo_selection(
        &isolated_inventory,
        &config,
        Some(&isolated_selection),
        &normal_skips,
    );
    let err = compare(&isolated_run, &incomplete_harness_proposal)
        .verify()
        .expect_err("omitting a failing test from harness_names must surface missing inventory");
    assert!(
        err.report
            .evidence_gaps
            .contains(&EvidenceGap::MissingTestInProposal {
                key: beta_independent.clone(),
            }),
        "{:?}",
        err.report.evidence_gaps
    );
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: beta_independent,
            reason: MissedFailureReason::MissingFromInventory,
        }]
    );
}

#[test]
fn conflicting_doctest_normal_skip_listing_and_execution_fails_explicitly() {
    let config = TestConfig::default();
    let lib_doc_target = TargetId::new("lib-a", TargetKind::DocTest, "lib_a", config.clone());
    let app_doc_target = TargetId::new("app", TargetKind::DocTest, "app", config);
    let doctest_targets = vec![
        ("crates/lib-a".to_owned(), lib_doc_target.clone()),
        ("crates/app".to_owned(), app_doc_target),
    ];

    let doc_a = "crates/lib-a/src/lib.rs - value (line 1)".to_owned();
    let doc_b = "crates/app/src/lib.rs - forwarded (line 1)".to_owned();
    let all_listed: BTreeSet<String> = [doc_a.clone(), doc_b.clone()].into_iter().collect();
    let ignored_listed = BTreeSet::new();
    // Conflicting normal-skip listing omits `doc_a`, while execution actually
    // runs and fails both `doc_a` and `doc_b`.
    let after_normal_skip: BTreeSet<String> = [doc_b.clone()].into_iter().collect();
    let stdout = format!(
        "running 1 test\ntest {doc_a} ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 \
         ignored; 0 measured; 0 filtered out\n\nrunning 1 test\ntest {doc_b} ... FAILED\n\ntest \
         result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    );

    let mut run = OracleRun::default();
    record_doctest_results(
        &doctest_targets,
        &all_listed,
        &ignored_listed,
        &after_normal_skip,
        &stdout,
        false,
        "exit status: 101",
        &mut run,
    );

    let doc_a_key = TestKey::new(lib_doc_target.clone(), doc_a.clone());
    let proposal = SelectorProposal::run_all(&run);
    let err = compare(&run, &proposal)
        .verify()
        .expect_err("conflicting doctest normal-skip listing and execution must fail verification");

    assert!(
        err.report.failed_ids.contains(&doc_a_key),
        "unexpected failure on normally skipped doctest must not be hidden: {:?}",
        err.report.failed_ids
    );
    assert!(
        err.report.evidence_gaps.iter().any(|gap| matches!(
            gap,
            EvidenceGap::ExecutionIncomplete { target, detail }
                if target == &lib_doc_target
                    && detail.contains(&doc_a)
                    && detail.contains("normally skipped")
                    && detail.contains("Failed")
        )),
        "expected ExecutionIncomplete for unexpectedly executed normally skipped doctest: {:?}",
        err.report.evidence_gaps
    );

    // Also verify unexpected Passed outcome on a normally skipped doctest while
    // a second doctest fails.
    let stdout_passed = format!(
        "running 1 test\ntest {doc_a} ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 \
         measured; 0 filtered out\n\nrunning 1 test\ntest {doc_b} ... FAILED\n\ntest result: \
         FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    );
    let mut run_passed = OracleRun::default();
    record_doctest_results(
        &doctest_targets,
        &all_listed,
        &ignored_listed,
        &after_normal_skip,
        &stdout_passed,
        false,
        "exit status: 101",
        &mut run_passed,
    );
    let err = compare(&run_passed, &SelectorProposal::run_all(&run_passed))
        .verify()
        .expect_err("unexpected Passed outcome on normally skipped doctest must fail verification");
    assert!(
        err.report.evidence_gaps.iter().any(|gap| matches!(
            gap,
            EvidenceGap::ExecutionIncomplete { target, detail }
                if target == &lib_doc_target
                    && detail.contains(&doc_a)
                    && detail.contains("normally skipped")
                    && detail.contains("Passed")
        )),
        "{:?}",
        err.report.evidence_gaps
    );
    assert!(
        err.report.evidence_gaps.iter().any(|gap| matches!(
            gap,
            EvidenceGap::ExecutionIncomplete { detail, .. }
                if detail.contains("doctest summary mismatch")
        )),
        "{:?}",
        err.report.evidence_gaps
    );
}

#[test]
fn missing_doctest_target_summary_fails_even_with_matching_failure_counts() {
    let config = TestConfig::default();
    let lib_doc_target = TargetId::new("lib-a", TargetKind::DocTest, "lib_a", config.clone());
    let unrelated_doc_target = TargetId::new("unrelated", TargetKind::DocTest, "unrelated", config);
    let doctest_targets = vec![
        ("crates/lib-a".to_owned(), lib_doc_target),
        ("crates/unrelated".to_owned(), unrelated_doc_target),
    ];

    let doc_a = "crates/lib-a/src/lib.rs - value (line 1)".to_owned();
    let all_listed: BTreeSet<String> = [doc_a.clone()].into_iter().collect();
    let ignored_listed = BTreeSet::new();
    let after_normal_skip = all_listed.clone();

    // `lib-a` reports its failing doctest and summary, while `unrelated`
    // (0 runnable doctests) aborts without emitting a completion summary.
    let stdout = format!(
        "running 1 test\ntest {doc_a} ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 \
         ignored; 0 measured; 0 filtered out\n"
    );

    let mut run = OracleRun::default();
    record_doctest_results(
        &doctest_targets,
        &all_listed,
        &ignored_listed,
        &after_normal_skip,
        &stdout,
        false,
        "exit status: 101",
        &mut run,
    );

    let err = compare(&run, &SelectorProposal::run_all(&run))
        .verify()
        .expect_err("missing completion summary for zero-doctest target must fail verification");
    assert!(
        err.report.evidence_gaps.iter().any(|gap| matches!(
            gap,
            EvidenceGap::ExecutionIncomplete { detail, .. }
                if detail.contains("expected 2 doctest target completion summaries, observed 1")
        )),
        "{:?}",
        err.report.evidence_gaps
    );
}

#[test]
fn conflicting_ignored_test_failure_is_retained_and_reported_as_gap() {
    let config = TestConfig::default();
    let lib_doc_target = TargetId::new("lib-a", TargetKind::DocTest, "lib_a", config);
    let doctest_targets = vec![("crates/lib-a".to_owned(), lib_doc_target.clone())];

    let doc_ignored = "crates/lib-a/src/lib.rs - ignored_doc_example (line 1)".to_owned();
    let all_listed: BTreeSet<String> = [doc_ignored.clone()].into_iter().collect();
    let ignored_listed: BTreeSet<String> = [doc_ignored.clone()].into_iter().collect();
    let after_normal_skip = all_listed.clone();

    // Listing marked `doc_ignored` as ignored, but execution ran and failed it.
    let stdout = format!(
        "running 1 test\ntest {doc_ignored} ... FAILED\n\ntest result: FAILED. 0 passed; 1 \
         failed; 0 ignored; 0 measured; 0 filtered out\n"
    );

    let mut run = OracleRun::default();
    record_doctest_results(
        &doctest_targets,
        &all_listed,
        &ignored_listed,
        &after_normal_skip,
        &stdout,
        false,
        "exit status: 101",
        &mut run,
    );

    let ignored_key = TestKey::new(lib_doc_target.clone(), doc_ignored.clone());
    let mut proposal = SelectorProposal::run_all(&run);
    proposal.propose_skip(&ignored_key);

    let err = compare(&run, &proposal)
        .verify()
        .expect_err("conflicting ignored listing and observed failure must fail verification");

    assert!(
        err.report.failed_ids.contains(&ignored_key),
        "observed failure on listed ignored test must be retained in failed_ids: {:?}",
        err.report.failed_ids
    );
    assert_eq!(
        err.report.missed_failures,
        vec![MissedFailure {
            key: ignored_key,
            reason: MissedFailureReason::ProposedSkip,
        }]
    );
    assert!(
        err.report.evidence_gaps.iter().any(|gap| matches!(
            gap,
            EvidenceGap::ExecutionIncomplete { target, detail }
                if target == &lib_doc_target
                    && detail.contains(&doc_ignored)
                    && detail.contains("ignored")
                    && detail.contains("Failed")
        )),
        "{:?}",
        err.report.evidence_gaps
    );
}
