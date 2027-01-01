use std::path::Path;

use anyhow::{Context, Result};
use thiserror::Error;

use crate::{
    cargo_env::{StableCargoEnv, ensure_success},
    model::{TargetKind, TargetSummary, TestId},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleInventory {
    pub test_ids: Vec<TestId>,
    pub targets: Vec<TargetSummary>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum OracleParseError {
    #[error(
        "target banner count ({banners}) does not match stdout summary section count ({sections})"
    )]
    BannerSectionCountMismatch { banners: usize, sections: usize },
    #[error(
        "section {section_index} ({target_source}) listed {listed_tests} tests and {listed_benches} benchmarks, but footer reported {reported_tests} tests and {reported_benches} benchmarks"
    )]
    SummaryCountMismatch {
        section_index: usize,
        target_source: String,
        listed_tests: usize,
        reported_tests: usize,
        listed_benches: usize,
        reported_benches: usize,
    },
    #[error("unexpected line in `cargo test -- --list` stdout: {line:?}")]
    UnexpectedStdoutLine { line: String },
    #[error("trailing test lines in `cargo test -- --list` stdout without a summary footer")]
    TrailingLinesWithoutSummary,
    #[error("failed to parse target banner in stderr: {line:?}")]
    InvalidTargetBanner { line: String },
}

/// Independent oracle invocation: plain `cargo test --locked -p <package> -- --list`.
pub fn run_independent_cargo_test_list(
    workspace_root: &Path,
    repo_slug: &str,
    package_name: &str,
    env: &StableCargoEnv,
) -> Result<OracleInventory> {
    let output = env
        .cargo_command(workspace_root)
        .args(["test", "--locked", "-p", package_name, "--", "--list"])
        .output()
        .context("failed to run independent `cargo test -- --list`")?;
    ensure_success(&output, "cargo test --locked -- --list")?;

    let stdout = String::from_utf8(output.stdout)
        .context("`cargo test -- --list` emitted non-UTF-8 stdout")?;
    let stderr = String::from_utf8(output.stderr)
        .context("`cargo test -- --list` emitted non-UTF-8 stderr")?;

    parse_cargo_test_list(repo_slug, package_name, &stdout, &stderr)
        .context("failed to parse independent `cargo test -- --list` output")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSection {
    test_names: Vec<String>,
    benchmark_count: usize,
}

/// Pure parser for standard `cargo test -- --list` stdout and stderr streams.
///
/// Pairs each Cargo target execution banner on stderr (`Running ...`, `Doc-tests ...`)
/// with its corresponding `<N> tests, <M> benchmarks` stdout block and verifies every
/// section's listed count against its libtest summary line.
pub fn parse_cargo_test_list(
    repo: &str,
    package: &str,
    stdout: &str,
    stderr: &str,
) -> std::result::Result<OracleInventory, OracleParseError> {
    let banners = parse_stderr_banners(stderr)?;
    let sections = parse_stdout_sections(stdout)?;

    if banners.len() != sections.len() {
        return Err(OracleParseError::BannerSectionCountMismatch {
            banners: banners.len(),
            sections: sections.len(),
        });
    }

    let mut test_ids = Vec::new();
    let mut targets = Vec::new();

    for ((target_kind, target_source), section) in banners.into_iter().zip(sections.into_iter()) {
        let test_count = section.test_names.len();
        for test_name in section.test_names {
            test_ids.push(TestId {
                repo: repo.to_owned(),
                package: package.to_owned(),
                target_kind,
                target_source: target_source.clone(),
                test_name,
            });
        }
        targets.push(TargetSummary {
            target_kind,
            target_source,
            test_count,
            benchmark_count: section.benchmark_count,
        });
    }

    Ok(OracleInventory { test_ids, targets })
}

fn parse_stderr_banners(
    stderr: &str,
) -> std::result::Result<Vec<(TargetKind, String)>, OracleParseError> {
    let mut banners = Vec::new();

    for raw_line in stderr.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix("Running unittests ") {
            let source = extract_banner_source(rest, trimmed)?;
            banners.push((TargetKind::UnitTest, source));
        } else if let Some(rest) = trimmed.strip_prefix("Running ") {
            let source = extract_banner_source(rest, trimmed)?;
            let kind = if source.starts_with("tests/") {
                TargetKind::IntegrationTest
            } else if source.starts_with("benches/") {
                TargetKind::Bench
            } else if source.starts_with("examples/") {
                TargetKind::Example
            } else {
                TargetKind::IntegrationTest
            };
            banners.push((kind, source));
        } else if let Some(crate_name) = trimmed.strip_prefix("Doc-tests ") {
            let name = crate_name.trim();
            if name.is_empty() {
                return Err(OracleParseError::InvalidTargetBanner {
                    line: trimmed.to_owned(),
                });
            }
            banners.push((TargetKind::Doctest, format!("doctests:{name}")));
        }
    }

    Ok(banners)
}

fn extract_banner_source(
    rest: &str,
    full_line: &str,
) -> std::result::Result<String, OracleParseError> {
    let Some((src, _)) = rest.split_once(" (") else {
        return Err(OracleParseError::InvalidTargetBanner {
            line: full_line.to_owned(),
        });
    };
    let normalized = src.trim().replace('\\', "/");
    if normalized.is_empty() {
        return Err(OracleParseError::InvalidTargetBanner {
            line: full_line.to_owned(),
        });
    }
    Ok(normalized)
}

fn parse_stdout_sections(
    stdout: &str,
) -> std::result::Result<Vec<ParsedSection>, OracleParseError> {
    let mut sections = Vec::new();
    let mut current_tests = Vec::new();
    let mut current_benches = 0usize;

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some((reported_tests, reported_benches)) = parse_summary_line(line) {
            if current_tests.len() != reported_tests || current_benches != reported_benches {
                return Err(OracleParseError::SummaryCountMismatch {
                    section_index: sections.len(),
                    target_source: format!("section#{}", sections.len()),
                    listed_tests: current_tests.len(),
                    reported_tests,
                    listed_benches: current_benches,
                    reported_benches,
                });
            }
            sections.push(ParsedSection {
                test_names: std::mem::take(&mut current_tests),
                benchmark_count: current_benches,
            });
            current_benches = 0;
        } else if let Some(name) = line.strip_suffix(": test") {
            if name.is_empty() {
                return Err(OracleParseError::UnexpectedStdoutLine {
                    line: line.to_owned(),
                });
            }
            current_tests.push(name.to_owned());
        } else if line.ends_with(": benchmark") {
            current_benches += 1;
        } else if is_merged_doctest_timing_line(line) {
            continue;
        } else {
            return Err(OracleParseError::UnexpectedStdoutLine {
                line: line.to_owned(),
            });
        }
    }

    if !current_tests.is_empty() || current_benches > 0 {
        return Err(OracleParseError::TrailingLinesWithoutSummary);
    }

    Ok(sections)
}

fn is_merged_doctest_timing_line(line: &str) -> bool {
    line.starts_with("all doctests ran in ") && line.contains("; merged doctests compilation took ")
}

fn parse_summary_line(line: &str) -> Option<(usize, usize)> {
    let (left, right) = line.split_once(", ")?;
    let tests_str = left
        .strip_suffix(" tests")
        .or_else(|| left.strip_suffix(" test"))?;
    let benches_str = right
        .strip_suffix(" benchmarks")
        .or_else(|| right.strip_suffix(" benchmark"))?;
    let tests = tests_str.parse::<usize>().ok()?;
    let benches = benches_str.parse::<usize>().ok()?;
    Some((tests, benches))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_target_cargo_test_list_output() {
        let stdout = "\
json::tests::alpha: test
json::tests::beta: test

2 tests, 0 benchmarks
integration_one: test

1 tests, 0 benchmarks
0 tests, 0 benchmarks
";
        let stderr = "\
    Finished `test` profile [unoptimized] target(s) in 0.12s
     Running unittests src/lib.rs (target/debug/deps/demo-111)
     Running tests/check/main.rs (target/debug/deps/check-222)
   Doc-tests demo
";
        let parsed = match parse_cargo_test_list("vercel/turborepo", "demo", stdout, stderr) {
            Ok(inv) => inv,
            Err(err) => panic!("unexpected parse error: {err}"),
        };
        assert_eq!(parsed.test_ids.len(), 3);
        assert_eq!(parsed.targets.len(), 3);
        assert_eq!(parsed.targets[0].target_kind, TargetKind::UnitTest);
        assert_eq!(parsed.targets[0].target_source, "src/lib.rs");
        assert_eq!(parsed.targets[0].test_count, 2);
        assert_eq!(parsed.targets[1].target_kind, TargetKind::IntegrationTest);
        assert_eq!(parsed.targets[1].target_source, "tests/check/main.rs");
        assert_eq!(parsed.targets[1].test_count, 1);
        assert_eq!(parsed.targets[2].target_kind, TargetKind::Doctest);
        assert_eq!(parsed.targets[2].target_source, "doctests:demo");
        assert_eq!(parsed.targets[2].test_count, 0);
    }

    #[test]
    fn rejects_mismatched_summary_counts() {
        let stdout = "a: test\n\n2 tests, 0 benchmarks\n";
        let stderr = "     Running unittests src/lib.rs (target/debug/deps/demo-111)\n";
        let err = parse_cargo_test_list("vercel/turborepo", "demo", stdout, stderr);
        assert!(matches!(
            err,
            Err(OracleParseError::SummaryCountMismatch {
                listed_tests: 1,
                reported_tests: 2,
                ..
            })
        ));
    }

    #[test]
    fn rejects_mismatched_banner_and_section_counts() {
        let stdout = "a: test\n\n1 tests, 0 benchmarks\n";
        let stderr = "\
     Running unittests src/lib.rs (target/debug/deps/demo-111)
   Doc-tests demo
";
        let err = parse_cargo_test_list("vercel/turborepo", "demo", stdout, stderr);
        assert_eq!(
            err,
            Err(OracleParseError::BannerSectionCountMismatch {
                banners: 2,
                sections: 1
            })
        );
    }

    #[test]
    fn parses_edition_2024_merged_doctest_timing_footer() {
        let stdout = "\
tests::one: test

1 test, 0 benchmarks
crates/demo/src/lib.rs - Demo (line 10): test

1 test, 0 benchmarks
all doctests ran in 0.15s; merged doctests compilation took 0.15s
";
        let stderr = "\
     Running unittests src/lib.rs (target/debug/deps/demo-111)
   Doc-tests demo
";
        let parsed = match parse_cargo_test_list("vercel/turborepo", "demo", stdout, stderr) {
            Ok(inv) => inv,
            Err(err) => panic!("unexpected parse error: {err}"),
        };
        assert_eq!(parsed.test_ids.len(), 2);
        assert_eq!(parsed.targets.len(), 2);
        assert_eq!(parsed.targets[1].target_kind, TargetKind::Doctest);
        assert_eq!(parsed.targets[1].test_count, 1);
    }
}
