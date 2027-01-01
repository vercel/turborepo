use std::fmt;

use serde::{Deserialize, Serialize};

/// Required repositories for a complete verification corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequiredRepo {
    Turborepo,
    NextJs,
    Vpg,
}

impl RequiredRepo {
    pub const ALL: [Self; 3] = [Self::Turborepo, Self::NextJs, Self::Vpg];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Turborepo => "vercel/turborepo",
            Self::NextJs => "vercel/next.js",
            Self::Vpg => "vercel-labs/vpg",
        }
    }
}

/// Cargo test harness category normalized across both compiler-artifact discovery
/// and `cargo test -- --list` stderr banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    /// Unit test harness (`lib` or `bin` target, printed as `Running unittests <src>`).
    UnitTest,
    /// Integration test binary (`tests/*.rs` or `tests/*/main.rs`).
    IntegrationTest,
    /// Documentation test harness (`Doc-tests <crate_name>`).
    Doctest,
    /// Benchmark harness (`benches/*.rs`).
    Bench,
    /// Example harness (`examples/*.rs`).
    Example,
}

impl TargetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnitTest => "unit-test",
            Self::IntegrationTest => "integration-test",
            Self::Doctest => "doctest",
            Self::Bench => "bench",
            Self::Example => "example",
        }
    }
}

/// Canonical identifier for a single executable Rust test case.
///
/// Scoped by `(repo, package, target_kind, target_source, test_name)` so identical
/// test function names in distinct targets are tracked without conflation, while
/// duplicates within a single target are surfaced directly.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TestId {
    pub repo: String,
    pub package: String,
    pub target_kind: TargetKind,
    pub target_source: String,
    pub test_name: String,
}

impl TestId {
    pub fn canonical_key(&self) -> String {
        format!(
            "{}::{}::{}::{}::{}",
            self.repo,
            self.package,
            self.target_kind.as_str(),
            self.target_source,
            self.test_name
        )
    }
}

impl fmt::Display for TestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.canonical_key())
    }
}

/// Metadata recorded per Cargo test harness discovered or parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSummary {
    pub target_kind: TargetKind,
    pub target_source: String,
    pub test_count: usize,
    pub benchmark_count: usize,
}

/// Coverage scope for one required repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RepoCoverage {
    AllWorkspaceCrates {
        crate_count: usize,
    },
    PinnedCrateSubset {
        crates: Vec<String>,
        total_workspace_crates: usize,
    },
    Missing {
        reason: String,
    },
}

/// Pinned repository state included in a verification run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoScope {
    pub repo: RequiredRepo,
    pub repo_slug: String,
    pub pinned_commit: Option<String>,
    pub coverage: RepoCoverage,
}

/// Pinned verification manifest describing inputs and deterministic seed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusManifest {
    pub pinned_seed: u64,
    pub repos: Vec<RepoScope>,
}

/// Provenance of the Cargo/Rust toolchain used for verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainProvenance {
    pub rustup_toolchain: String,
    pub rustc_version: String,
    pub cargo_version: String,
    pub rustflags: String,
    pub rustdocflags: String,
}
