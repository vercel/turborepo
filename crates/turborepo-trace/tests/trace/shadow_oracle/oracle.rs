use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    process::Command,
};

use serde::Deserialize;
use turborepo_repository::toolchain::ProbeEnv;
use turborepo_trace::{CargoSelection, CargoTests};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum TargetKind {
    Lib,
    Bin,
    IntegrationTest,
    Example,
    Bench,
    DocTest,
}

impl TargetKind {
    fn from_cargo_kinds(kinds: &[String]) -> Option<Self> {
        if kinds.iter().any(|k| k == "test") {
            Some(Self::IntegrationTest)
        } else if kinds.iter().any(|k| k == "bin") {
            Some(Self::Bin)
        } else if kinds.iter().any(|k| k == "example") {
            Some(Self::Example)
        } else if kinds.iter().any(|k| k == "bench") {
            Some(Self::Bench)
        } else if kinds.iter().any(|k| {
            matches!(
                k.as_str(),
                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
            )
        }) {
            Some(Self::Lib)
        } else {
            None
        }
    }
}

impl fmt::Display for TargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lib => f.write_str("lib"),
            Self::Bin => f.write_str("bin"),
            Self::IntegrationTest => f.write_str("test"),
            Self::Example => f.write_str("example"),
            Self::Bench => f.write_str("bench"),
            Self::DocTest => f.write_str("doctest"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct TestConfig {
    pub(super) default_features: bool,
    pub(super) all_features: bool,
    pub(super) features: BTreeSet<String>,
    pub(super) cfg_flags: BTreeSet<String>,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            default_features: true,
            all_features: false,
            features: BTreeSet::new(),
            cfg_flags: BTreeSet::new(),
        }
    }
}

impl TestConfig {
    pub(super) fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.insert(feature.into());
        self
    }

    pub(super) fn with_cfg(mut self, flag: impl Into<String>) -> Self {
        self.cfg_flags.insert(flag.into());
        self
    }

    fn apply_cargo_args(&self, cmd: &mut Command) {
        if self.all_features {
            cmd.arg("--all-features");
        } else {
            if !self.default_features {
                cmd.arg("--no-default-features");
            }
            if !self.features.is_empty() {
                let joined: Vec<&str> = self.features.iter().map(String::as_str).collect();
                cmd.arg("--features").arg(joined.join(","));
            }
        }
        if !self.cfg_flags.is_empty() {
            let flags = self
                .cfg_flags
                .iter()
                .map(|cfg| format!("--cfg {cfg}"))
                .collect::<Vec<_>>()
                .join(" ");
            cmd.env("RUSTFLAGS", &flags).env("RUSTDOCFLAGS", &flags);
        }
    }

    fn satisfies_required_features(
        &self,
        package_name: &str,
        package_default_features: &BTreeSet<String>,
        required: &[String],
    ) -> bool {
        if required.is_empty() || self.all_features {
            return true;
        }
        required.iter().all(|req| {
            self.features.contains(req)
                || self.features.contains(&format!("{package_name}/{req}"))
                || (self.default_features && package_default_features.contains(req))
        })
    }
}

impl fmt::Display for TestConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if self.all_features {
            parts.push("all-features".to_owned());
        } else if self.default_features {
            parts.push("default".to_owned());
        } else {
            parts.push("no-default".to_owned());
        }
        if !self.features.is_empty() {
            let list: Vec<&str> = self.features.iter().map(String::as_str).collect();
            parts.push(format!("features=[{}]", list.join(",")));
        }
        if !self.cfg_flags.is_empty() {
            let list: Vec<&str> = self.cfg_flags.iter().map(String::as_str).collect();
            parts.push(format!("cfg=[{}]", list.join(",")));
        }
        f.write_str(&parts.join("+"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct TargetId {
    pub(super) package: String,
    pub(super) kind: TargetKind,
    pub(super) name: String,
    pub(super) config: TestConfig,
}

impl TargetId {
    pub(super) fn new(
        package: impl Into<String>,
        kind: TargetKind,
        name: impl Into<String>,
        config: TestConfig,
    ) -> Self {
        Self {
            package: package.into(),
            kind,
            name: name.into(),
            config,
        }
    }
}

impl fmt::Display for TargetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}::{}:{}[{}]",
            self.package, self.kind, self.name, self.config
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct TestKey {
    pub(super) target: TargetId,
    pub(super) name: String,
}

impl TestKey {
    pub(super) fn new(target: TargetId, name: impl Into<String>) -> Self {
        Self {
            target,
            name: name.into(),
        }
    }
}

impl fmt::Display for TestKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}::{}", self.target, self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum TestOutcome {
    Passed,
    Failed,
    Ignored,
    NormalSkipped,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct NormalSkips {
    pub(super) patterns: Vec<String>,
    pub(super) exact: bool,
}

impl NormalSkips {
    pub(super) fn substring<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            patterns: patterns.into_iter().map(Into::into).collect(),
            exact: false,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    fn libtest_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.exact && !self.patterns.is_empty() {
            args.push("--exact".to_owned());
        }
        for pat in &self.patterns {
            args.push("--skip".to_owned());
            args.push(pat.clone());
        }
        args
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum ProposalDecision {
    Run,
    Skip,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SelectorInventory {
    pub(super) targets: BTreeSet<TargetId>,
    pub(super) tests: BTreeSet<TestKey>,
    pub(super) gaps: Vec<EvidenceGap>,
}

impl SelectorInventory {
    pub(super) fn drop_test(&mut self, key: &TestKey) -> bool {
        self.tests.remove(key)
    }

    pub(super) fn drop_target(&mut self, target: &TargetId) -> bool {
        let removed = self.targets.remove(target);
        self.tests.retain(|k| &k.target != target);
        removed
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SelectorProposal {
    pub(super) targets: BTreeSet<TargetId>,
    pub(super) decisions: BTreeMap<TestKey, ProposalDecision>,
    pub(super) gaps: Vec<EvidenceGap>,
}

impl SelectorProposal {
    pub(super) fn run_all(oracle: &OracleRun) -> Self {
        Self {
            targets: oracle.targets.keys().cloned().collect(),
            decisions: oracle
                .tests
                .keys()
                .cloned()
                .map(|k| (k, ProposalDecision::Run))
                .collect(),
            gaps: Vec::new(),
        }
    }

    pub(super) fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            targets: BTreeSet::new(),
            decisions: BTreeMap::new(),
            gaps: vec![EvidenceGap::ProposalUnavailable {
                detail: detail.into(),
            }],
        }
    }

    /// Translate a `turborepo-trace` `CargoSelection` into per-test decisions
    /// using selector-side inventory independent of `OracleRun`.
    /// Any target or test under a different `TestConfig`, omitted from
    /// `inventory`, or omitted from `selection.harness_names` is left out so
    /// differential verification flags missing or stale inventory directly.
    pub(super) fn from_cargo_selection(
        inventory: &SelectorInventory,
        analyzed_config: &TestConfig,
        selection: Option<&CargoSelection>,
        normal_skips: &NormalSkips,
    ) -> Self {
        let targets: BTreeSet<TargetId> = inventory
            .targets
            .iter()
            .filter(|t| &t.config == analyzed_config)
            .cloned()
            .collect();

        let can_apply_skip_exact = match selection {
            Some(sel) => normal_skips.is_empty() || sel.harness_names.is_some(),
            None => false,
        };

        let mut decisions = BTreeMap::new();
        let mut gaps = inventory.gaps.clone();
        let mut matched_harness_names = BTreeSet::new();
        let mut first_selected_target: Option<TargetId> = None;

        for key in inventory
            .tests
            .iter()
            .filter(|k| &k.target.config == analyzed_config)
        {
            match selection {
                None => {
                    decisions.insert(key.clone(), ProposalDecision::Run);
                }
                Some(sel) => {
                    let target_selected = match sel.packages.get(&key.target.package) {
                        None => false,
                        Some(CargoTests::Package) => true,
                        Some(CargoTests::Integration(names)) => {
                            key.target.kind == TargetKind::IntegrationTest
                                && names.contains(&key.target.name)
                        }
                        Some(CargoTests::Library { doctests }) => match key.target.kind {
                            TargetKind::Lib => true,
                            TargetKind::DocTest => *doctests,
                            _ => false,
                        },
                    };
                    if target_selected {
                        if first_selected_target.is_none() {
                            first_selected_target = Some(key.target.clone());
                        }
                        if let Some(harness_names) = sel.harness_names.as_ref() {
                            if !harness_names.contains(&key.name) {
                                continue;
                            }
                            matched_harness_names.insert(key.name.clone());
                        }
                    }
                    let decision = if !target_selected
                        || (can_apply_skip_exact && sel.skip_exact.contains(&key.name))
                    {
                        ProposalDecision::Skip
                    } else {
                        ProposalDecision::Run
                    };
                    decisions.insert(key.clone(), decision);
                }
            }
        }

        if let Some(sel) = selection
            && let Some(harness_names) = sel.harness_names.as_ref()
        {
            for name in harness_names {
                if !matched_harness_names.contains(name) {
                    if let Some(target) = &first_selected_target {
                        gaps.push(EvidenceGap::UnknownTestInProposal {
                            key: TestKey::new(target.clone(), name.clone()),
                        });
                    } else {
                        gaps.push(EvidenceGap::ProposalUnavailable {
                            detail: format!(
                                "selector harness_names references `{name}` without a matching \
                                 selected target in selector inventory"
                            ),
                        });
                    }
                }
            }
        }

        Self {
            targets,
            decisions,
            gaps,
        }
    }

    pub(super) fn propose_skip(&mut self, key: &TestKey) -> Option<ProposalDecision> {
        self.decisions.insert(key.clone(), ProposalDecision::Skip)
    }

    pub(super) fn propose_run(&mut self, key: &TestKey) -> Option<ProposalDecision> {
        self.decisions.insert(key.clone(), ProposalDecision::Run)
    }

    pub(super) fn drop_test(&mut self, key: &TestKey) -> Option<ProposalDecision> {
        self.decisions.remove(key)
    }

    pub(super) fn drop_target(&mut self, target: &TargetId) -> bool {
        let removed = self.targets.remove(target);
        self.decisions.retain(|k, _| &k.target != target);
        removed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum MissedFailureReason {
    ProposedSkip,
    MissingFromInventory,
}

impl fmt::Display for MissedFailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProposedSkip => f.write_str("proposed skip"),
            Self::MissingFromInventory => f.write_str("missing from selector inventory"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct MissedFailure {
    pub(super) key: TestKey,
    pub(super) reason: MissedFailureReason,
}

impl fmt::Display for MissedFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.key, self.reason)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum EvidenceGap {
    MetadataFailed {
        stderr: String,
    },
    BuildFailed {
        config: TestConfig,
        command: String,
        stderr: String,
    },
    MissingTargetArtifact {
        target: TargetId,
    },
    ListFailed {
        target: TargetId,
        phase: String,
        stderr: String,
    },
    ExecutionIncomplete {
        target: TargetId,
        detail: String,
    },
    MissingTargetInProposal {
        target: TargetId,
    },
    UnknownTargetInProposal {
        target: TargetId,
    },
    MissingTestInProposal {
        key: TestKey,
    },
    UnknownTestInProposal {
        key: TestKey,
    },
    ProposalUnavailable {
        detail: String,
    },
}

impl fmt::Display for EvidenceGap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MetadataFailed { stderr } => write!(f, "cargo metadata failed: {stderr}"),
            Self::BuildFailed {
                config,
                command,
                stderr,
            } => write!(f, "build failed [{config}] ({command}): {stderr}"),
            Self::MissingTargetArtifact { target } => {
                write!(f, "missing compiled artifact for expected target {target}")
            }
            Self::ListFailed {
                target,
                phase,
                stderr,
            } => write!(f, "test listing failed for {target} ({phase}): {stderr}"),
            Self::ExecutionIncomplete { target, detail } => {
                write!(f, "incomplete execution evidence for {target}: {detail}")
            }
            Self::MissingTargetInProposal { target } => {
                write!(f, "target missing from selector inventory: {target}")
            }
            Self::UnknownTargetInProposal { target } => {
                write!(f, "unknown target in selector inventory: {target}")
            }
            Self::MissingTestInProposal { key } => {
                write!(f, "test missing from selector inventory: {key}")
            }
            Self::UnknownTestInProposal { key } => {
                write!(f, "unknown test in selector inventory: {key}")
            }
            Self::ProposalUnavailable { detail } => {
                write!(f, "selector proposal unavailable: {detail}")
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TargetSummary {
    pub(super) total_discovered: usize,
    pub(super) runnable: usize,
    pub(super) passed: usize,
    pub(super) failed: usize,
    pub(super) ignored: usize,
    pub(super) normal_skipped: usize,
}

#[derive(Debug, Clone, Default)]
pub(super) struct OracleRun {
    pub(super) targets: BTreeMap<TargetId, TargetSummary>,
    pub(super) tests: BTreeMap<TestKey, TestOutcome>,
    pub(super) evidence_gaps: Vec<EvidenceGap>,
}

impl OracleRun {
    pub(super) fn find_key(
        &self,
        package: &str,
        kind: TargetKind,
        target_name: &str,
        config: &TestConfig,
        test_name: &str,
    ) -> Option<TestKey> {
        let key = TestKey::new(
            TargetId::new(package, kind, target_name, config.clone()),
            test_name,
        );
        self.tests.contains_key(&key).then_some(key)
    }

    pub(super) fn find_doctest(
        &self,
        package: &str,
        config: &TestConfig,
        substring: &str,
    ) -> Option<TestKey> {
        self.tests
            .keys()
            .find(|k| {
                k.target.package == package
                    && k.target.kind == TargetKind::DocTest
                    && &k.target.config == config
                    && k.name.contains(substring)
            })
            .cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OracleCounts {
    pub(super) discovered_total: usize,
    pub(super) runnable_total: usize,
    pub(super) passed_total: usize,
    pub(super) failed_total: usize,
    pub(super) ignored_total: usize,
    pub(super) normal_skipped_total: usize,
    pub(super) doctests_total: usize,
    pub(super) proposed_run: usize,
    pub(super) proposed_skip: usize,
    pub(super) missed_failures: usize,
    pub(super) evidence_gaps: usize,
}

#[derive(Debug, Clone)]
pub(super) struct OracleReport {
    pub(super) counts: OracleCounts,
    pub(super) proposed_run_ids: BTreeSet<TestKey>,
    pub(super) proposed_skip_ids: BTreeSet<TestKey>,
    pub(super) ignored_ids: BTreeSet<TestKey>,
    pub(super) normal_skipped_ids: BTreeSet<TestKey>,
    pub(super) doctest_ids: BTreeSet<TestKey>,
    pub(super) failed_ids: BTreeSet<TestKey>,
    pub(super) missed_failures: Vec<MissedFailure>,
    pub(super) evidence_gaps: Vec<EvidenceGap>,
}

impl OracleReport {
    pub(super) fn is_sound(&self) -> bool {
        self.missed_failures.is_empty() && self.evidence_gaps.is_empty()
    }

    pub(super) fn verify(&self) -> Result<(), OracleFailure> {
        if self.is_sound() {
            Ok(())
        } else {
            Err(OracleFailure {
                report: Box::new(self.clone()),
            })
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct OracleFailure {
    pub(super) report: Box<OracleReport>,
}

impl fmt::Display for OracleFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = &self.report.counts;
        writeln!(
            f,
            "shadow oracle check failed: missed_failures={}, evidence_gaps={} (discovered={}, \
             runnable={}, passed={}, failed={}, ignored={}, normal_skipped={}, doctests={}, \
             proposed_run={}, proposed_skip={})",
            c.missed_failures,
            c.evidence_gaps,
            c.discovered_total,
            c.runnable_total,
            c.passed_total,
            c.failed_total,
            c.ignored_total,
            c.normal_skipped_total,
            c.doctests_total,
            c.proposed_run,
            c.proposed_skip,
        )?;
        if !self.report.missed_failures.is_empty() {
            writeln!(f, "missed failures:")?;
            for miss in &self.report.missed_failures {
                writeln!(f, "  - {miss}")?;
            }
        }
        if !self.report.evidence_gaps.is_empty() {
            writeln!(f, "incomplete evidence:")?;
            for gap in &self.report.evidence_gaps {
                writeln!(f, "  - {gap}")?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for OracleFailure {}

pub(super) fn compare(oracle: &OracleRun, proposal: &SelectorProposal) -> OracleReport {
    let mut evidence_gaps = oracle.evidence_gaps.clone();
    evidence_gaps.extend(proposal.gaps.iter().cloned());

    for target in oracle.targets.keys() {
        if !proposal.targets.contains(target) {
            evidence_gaps.push(EvidenceGap::MissingTargetInProposal {
                target: target.clone(),
            });
        }
    }
    for target in &proposal.targets {
        if !oracle.targets.contains_key(target) {
            evidence_gaps.push(EvidenceGap::UnknownTargetInProposal {
                target: target.clone(),
            });
        }
    }

    let mut proposed_run_ids = BTreeSet::new();
    let mut proposed_skip_ids = BTreeSet::new();
    let mut ignored_ids = BTreeSet::new();
    let mut normal_skipped_ids = BTreeSet::new();
    let mut doctest_ids = BTreeSet::new();
    let mut failed_ids = BTreeSet::new();
    let mut missed_failures = Vec::new();
    let mut passed_total = 0usize;

    for (key, &outcome) in &oracle.tests {
        if key.target.kind == TargetKind::DocTest {
            doctest_ids.insert(key.clone());
        }
        match outcome {
            TestOutcome::Passed => passed_total += 1,
            TestOutcome::Failed => {
                failed_ids.insert(key.clone());
            }
            TestOutcome::Ignored => {
                ignored_ids.insert(key.clone());
            }
            TestOutcome::NormalSkipped => {
                normal_skipped_ids.insert(key.clone());
            }
        }

        let runnable = matches!(outcome, TestOutcome::Passed | TestOutcome::Failed);
        match proposal.decisions.get(key) {
            None => {
                evidence_gaps.push(EvidenceGap::MissingTestInProposal { key: key.clone() });
                if outcome == TestOutcome::Failed {
                    missed_failures.push(MissedFailure {
                        key: key.clone(),
                        reason: MissedFailureReason::MissingFromInventory,
                    });
                }
            }
            Some(ProposalDecision::Run) => {
                if runnable {
                    proposed_run_ids.insert(key.clone());
                }
            }
            Some(ProposalDecision::Skip) => {
                if runnable {
                    proposed_skip_ids.insert(key.clone());
                }
                if outcome == TestOutcome::Failed {
                    missed_failures.push(MissedFailure {
                        key: key.clone(),
                        reason: MissedFailureReason::ProposedSkip,
                    });
                }
            }
        }
    }

    for key in proposal.decisions.keys() {
        if !oracle.tests.contains_key(key) {
            evidence_gaps.push(EvidenceGap::UnknownTestInProposal { key: key.clone() });
        }
    }

    let runnable_total = passed_total + failed_ids.len();
    let counts = OracleCounts {
        discovered_total: oracle.tests.len(),
        runnable_total,
        passed_total,
        failed_total: failed_ids.len(),
        ignored_total: ignored_ids.len(),
        normal_skipped_total: normal_skipped_ids.len(),
        doctests_total: doctest_ids.len(),
        proposed_run: proposed_run_ids.len(),
        proposed_skip: proposed_skip_ids.len(),
        missed_failures: missed_failures.len(),
        evidence_gaps: evidence_gaps.len(),
    };

    OracleReport {
        counts,
        proposed_run_ids,
        proposed_skip_ids,
        ignored_ids,
        normal_skipped_ids,
        doctest_ids,
        failed_ids,
        missed_failures,
        evidence_gaps,
    }
}

pub(super) struct OracleRunner<'a> {
    root: &'a Path,
    probe_env: &'a ProbeEnv,
}

impl<'a> OracleRunner<'a> {
    pub(super) fn new(root: &'a Path, probe_env: &'a ProbeEnv) -> Self {
        Self { root, probe_env }
    }

    pub(super) fn discover_inventory(&self, config: &TestConfig) -> SelectorInventory {
        let mut inventory = SelectorInventory::default();

        let metadata = match self.load_metadata() {
            Ok(meta) => meta,
            Err(stderr) => {
                inventory.gaps.push(EvidenceGap::MetadataFailed { stderr });
                return inventory;
            }
        };

        let built = match self.build_config_targets(&metadata, config) {
            Ok(built) => built,
            Err(gap) => {
                inventory.gaps.push(*gap);
                return inventory;
            }
        };
        inventory.gaps.extend(built.missing_artifacts);

        for (target_id, (exe, manifest_dir)) in built.built_binaries {
            match list_binary_tests(&exe, &manifest_dir, &[]) {
                Ok(names) => {
                    inventory.targets.insert(target_id.clone());
                    for name in names {
                        inventory
                            .tests
                            .insert(TestKey::new(target_id.clone(), name));
                    }
                }
                Err(stderr) => {
                    inventory.gaps.push(EvidenceGap::ListFailed {
                        target: target_id,
                        phase: "selector-inventory".to_owned(),
                        stderr,
                    });
                }
            }
        }

        if !built.doctest_targets.is_empty() {
            let fallback_target = built.doctest_targets[0].1.clone();
            match self.list_workspace_doctests(config, &[]) {
                Ok(names) => {
                    let mut by_prefix: Vec<(&str, &TargetId)> = built
                        .doctest_targets
                        .iter()
                        .map(|(dir, target)| (dir.as_str(), target))
                        .collect();
                    by_prefix
                        .sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

                    for (_, target) in &built.doctest_targets {
                        inventory.targets.insert(target.clone());
                    }
                    for name in names {
                        if let Some(target) = owner_for_doctest(&name, &by_prefix) {
                            inventory.tests.insert(TestKey::new(target.clone(), name));
                        } else {
                            inventory.gaps.push(EvidenceGap::ExecutionIncomplete {
                                target: fallback_target.clone(),
                                detail: format!(
                                    "could not map doctest `{name}` to a workspace library target"
                                ),
                            });
                        }
                    }
                }
                Err(stderr) => {
                    inventory.gaps.push(EvidenceGap::ListFailed {
                        target: fallback_target,
                        phase: "selector-inventory-doctests".to_owned(),
                        stderr,
                    });
                }
            }
        }

        inventory
    }

    pub(super) fn run(&self, config: TestConfig, normal_skips: NormalSkips) -> OracleRun {
        self.run_configs(&[config], normal_skips)
    }

    pub(super) fn run_configs(
        &self,
        configs: &[TestConfig],
        normal_skips: NormalSkips,
    ) -> OracleRun {
        let mut run = OracleRun::default();

        let metadata = match self.load_metadata() {
            Ok(meta) => meta,
            Err(stderr) => {
                run.evidence_gaps
                    .push(EvidenceGap::MetadataFailed { stderr });
                return run;
            }
        };

        for config in configs {
            self.run_single_config(&metadata, config, &normal_skips, &mut run);
        }

        run
    }

    fn cargo_command(&self) -> Command {
        let mut cmd = self.probe_env.command("cargo", self.root);
        cmd.current_dir(self.root).env("CARGO_TERM_COLOR", "never");
        cmd
    }

    fn load_metadata(&self) -> Result<WorkspaceMetadata, String> {
        let output = self
            .cargo_command()
            .args([
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--offline",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        let raw: CargoMetadata =
            serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
        let member_ids: BTreeSet<String> = raw.workspace_members.into_iter().collect();
        let workspace_root = std::fs::canonicalize(Path::new(&raw.workspace_root))
            .unwrap_or_else(|_| PathBuf::from(&raw.workspace_root));

        let mut packages_by_id = BTreeMap::new();
        for pkg in raw.packages {
            if !member_ids.contains(&pkg.id) {
                continue;
            }
            let manifest_path = std::fs::canonicalize(Path::new(&pkg.manifest_path))
                .unwrap_or_else(|_| PathBuf::from(&pkg.manifest_path));
            let manifest_dir = manifest_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| workspace_root.clone());
            let rel_dir = manifest_dir
                .strip_prefix(&workspace_root)
                .ok()
                .map(normalize_rel_path)
                .unwrap_or_default();
            let default_features = pkg
                .features
                .get("default")
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            packages_by_id.insert(
                pkg.id.clone(),
                MemberPackage {
                    name: pkg.name,
                    manifest_dir,
                    rel_dir,
                    default_features,
                    targets: pkg.targets,
                },
            );
        }

        Ok(WorkspaceMetadata { packages_by_id })
    }

    fn build_config_targets(
        &self,
        metadata: &WorkspaceMetadata,
        config: &TestConfig,
    ) -> Result<BuiltConfigTargets, Box<EvidenceGap>> {
        let mut cmd = self.cargo_command();
        cmd.args([
            "test",
            "--workspace",
            "--no-run",
            "--offline",
            "--message-format=json",
        ]);
        config.apply_cargo_args(&mut cmd);

        let output = cmd.output().map_err(|err| {
            Box::new(EvidenceGap::BuildFailed {
                config: config.clone(),
                command: "cargo test --workspace --no-run".to_owned(),
                stderr: err.to_string(),
            })
        })?;

        if !output.status.success() {
            return Err(Box::new(EvidenceGap::BuildFailed {
                config: config.clone(),
                command: "cargo test --workspace --no-run".to_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            }));
        }

        let mut built_binaries: BTreeMap<TargetId, (PathBuf, PathBuf)> = BTreeMap::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Ok(msg) = serde_json::from_str::<CargoArtifactMessage>(line) else {
                continue;
            };
            if msg.reason != "compiler-artifact" {
                continue;
            }
            let (Some(pkg_id), Some(target), Some(profile), Some(exe)) =
                (msg.package_id, msg.target, msg.profile, msg.executable)
            else {
                continue;
            };
            if !profile.test {
                continue;
            }
            let Some(member) = metadata.packages_by_id.get(&pkg_id) else {
                continue;
            };
            let Some(kind) = TargetKind::from_cargo_kinds(&target.kind) else {
                continue;
            };
            let target_id = TargetId::new(member.name.clone(), kind, target.name, config.clone());
            built_binaries.insert(target_id, (PathBuf::from(exe), member.manifest_dir.clone()));
        }

        let mut expected_binary_targets = BTreeSet::new();
        let mut doctest_targets = Vec::new();
        for member in metadata.packages_by_id.values() {
            for target in &member.targets {
                let Some(kind) = TargetKind::from_cargo_kinds(&target.kind) else {
                    continue;
                };
                if !config.satisfies_required_features(
                    &member.name,
                    &member.default_features,
                    &target.required_features,
                ) {
                    continue;
                }
                if target.test && kind != TargetKind::Example {
                    expected_binary_targets.insert(TargetId::new(
                        member.name.clone(),
                        kind,
                        target.name.clone(),
                        config.clone(),
                    ));
                }
                if target.doctest && kind == TargetKind::Lib {
                    doctest_targets.push((
                        member.rel_dir.clone(),
                        TargetId::new(
                            member.name.clone(),
                            TargetKind::DocTest,
                            target.name.clone(),
                            config.clone(),
                        ),
                    ));
                }
            }
        }

        let mut missing_artifacts = Vec::new();
        for expected in &expected_binary_targets {
            if !built_binaries.contains_key(expected) {
                missing_artifacts.push(EvidenceGap::MissingTargetArtifact {
                    target: expected.clone(),
                });
            }
        }

        Ok(BuiltConfigTargets {
            built_binaries,
            doctest_targets,
            missing_artifacts,
        })
    }

    fn run_single_config(
        &self,
        metadata: &WorkspaceMetadata,
        config: &TestConfig,
        normal_skips: &NormalSkips,
        run: &mut OracleRun,
    ) {
        let built = match self.build_config_targets(metadata, config) {
            Ok(built) => built,
            Err(gap) => {
                run.evidence_gaps.push(*gap);
                return;
            }
        };
        run.evidence_gaps.extend(built.missing_artifacts);

        for (target_id, (exe, manifest_dir)) in built.built_binaries {
            self.discover_and_run_binary(&target_id, &exe, &manifest_dir, normal_skips, run);
        }

        if !built.doctest_targets.is_empty() {
            self.discover_and_run_doctests(config, &built.doctest_targets, normal_skips, run);
        }
    }

    fn discover_and_run_binary(
        &self,
        target: &TargetId,
        exe: &Path,
        manifest_dir: &Path,
        normal_skips: &NormalSkips,
        run: &mut OracleRun,
    ) {
        let all_listed = match list_binary_tests(exe, manifest_dir, &[]) {
            Ok(names) => names,
            Err(stderr) => {
                run.evidence_gaps.push(EvidenceGap::ListFailed {
                    target: target.clone(),
                    phase: "all".to_owned(),
                    stderr,
                });
                return;
            }
        };

        let ignored_listed = match list_binary_tests(exe, manifest_dir, &["--ignored".to_owned()]) {
            Ok(names) => names,
            Err(stderr) => {
                run.evidence_gaps.push(EvidenceGap::ListFailed {
                    target: target.clone(),
                    phase: "ignored".to_owned(),
                    stderr,
                });
                return;
            }
        };

        let after_normal_skip = if normal_skips.is_empty() {
            all_listed.clone()
        } else {
            match list_binary_tests(exe, manifest_dir, &normal_skips.libtest_args()) {
                Ok(names) => names,
                Err(stderr) => {
                    run.evidence_gaps.push(EvidenceGap::ListFailed {
                        target: target.clone(),
                        phase: "normal-skips".to_owned(),
                        stderr,
                    });
                    return;
                }
            }
        };

        let mut cmd = Command::new(exe);
        cmd.current_dir(manifest_dir)
            .env("CARGO_MANIFEST_DIR", manifest_dir)
            .args(["--test-threads=1", "--color=never"]);
        for arg in normal_skips.libtest_args() {
            cmd.arg(arg);
        }
        let output = match cmd.output() {
            Ok(out) => out,
            Err(err) => {
                run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
                    target: target.clone(),
                    detail: format!("failed to execute {}: {err}", exe.display()),
                });
                return;
            }
        };

        let parsed = parse_libtest_output(&String::from_utf8_lossy(&output.stdout), &all_listed);
        record_target_results(
            target,
            &all_listed,
            &ignored_listed,
            &after_normal_skip,
            &parsed,
            output.status.success(),
            run,
        );
    }

    fn discover_and_run_doctests(
        &self,
        config: &TestConfig,
        doctest_targets: &[(String, TargetId)],
        normal_skips: &NormalSkips,
        run: &mut OracleRun,
    ) {
        let fallback_target = doctest_targets[0].1.clone();
        let all_listed = match self.list_workspace_doctests(config, &[]) {
            Ok(names) => names,
            Err(stderr) => {
                run.evidence_gaps.push(EvidenceGap::ListFailed {
                    target: fallback_target,
                    phase: "doctest-all".to_owned(),
                    stderr,
                });
                return;
            }
        };

        let ignored_listed = match self.list_workspace_doctests(config, &["--ignored".to_owned()]) {
            Ok(names) => names,
            Err(stderr) => {
                run.evidence_gaps.push(EvidenceGap::ListFailed {
                    target: fallback_target,
                    phase: "doctest-ignored".to_owned(),
                    stderr,
                });
                return;
            }
        };

        let after_normal_skip = if normal_skips.is_empty() {
            all_listed.clone()
        } else {
            match self.list_workspace_doctests(config, &normal_skips.libtest_args()) {
                Ok(names) => names,
                Err(stderr) => {
                    run.evidence_gaps.push(EvidenceGap::ListFailed {
                        target: fallback_target,
                        phase: "doctest-normal-skips".to_owned(),
                        stderr,
                    });
                    return;
                }
            }
        };

        let mut cmd = self.cargo_command();
        cmd.args([
            "test",
            "--doc",
            "--workspace",
            "--no-fail-fast",
            "--offline",
        ]);
        config.apply_cargo_args(&mut cmd);
        cmd.args(["--", "--test-threads=1", "--color=never"]);
        for arg in normal_skips.libtest_args() {
            cmd.arg(arg);
        }
        let output = match cmd.output() {
            Ok(out) => out,
            Err(err) => {
                run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
                    target: fallback_target,
                    detail: format!("failed to run cargo test --doc: {err}"),
                });
                return;
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let exit_detail = format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        record_doctest_results(
            doctest_targets,
            &all_listed,
            &ignored_listed,
            &after_normal_skip,
            &stdout,
            output.status.success(),
            &exit_detail,
            run,
        );
    }

    fn list_workspace_doctests(
        &self,
        config: &TestConfig,
        extra_libtest_args: &[String],
    ) -> Result<BTreeSet<String>, String> {
        let mut cmd = self.cargo_command();
        cmd.args(["test", "--doc", "--workspace", "--offline"]);
        config.apply_cargo_args(&mut cmd);
        cmd.args(["--", "--list", "--format=terse"]);
        for arg in extra_libtest_args {
            cmd.arg(arg);
        }
        let output = cmd.output().map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        Ok(parse_terse_list(&String::from_utf8_lossy(&output.stdout)))
    }
}

fn list_binary_tests(
    exe: &Path,
    manifest_dir: &Path,
    extra_args: &[String],
) -> Result<BTreeSet<String>, String> {
    let mut cmd = Command::new(exe);
    cmd.current_dir(manifest_dir)
        .env("CARGO_MANIFEST_DIR", manifest_dir)
        .args(["--list", "--format=terse"]);
    for arg in extra_args {
        cmd.arg(arg);
    }
    let output = cmd.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(parse_terse_list(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_terse_list(stdout: &str) -> BTreeSet<String> {
    stdout
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .map(str::to_owned)
        .collect()
}

struct ParsedRun {
    outcomes: BTreeMap<String, TestOutcome>,
    unmatched: Vec<String>,
    summary_count: usize,
    unterminated_block: bool,
    summary_passed: usize,
    summary_failed: usize,
    summary_ignored: usize,
}

fn parse_libtest_output(stdout: &str, known_names: &BTreeSet<String>) -> ParsedRun {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Outside,
        InResults,
        InFailures,
    }

    let mut state = State::Outside;
    let mut outcomes = BTreeMap::new();
    let mut unmatched = Vec::new();
    let mut summary_count = 0usize;
    let mut summary_passed = 0usize;
    let mut summary_failed = 0usize;
    let mut summary_ignored = 0usize;

    for line in stdout.lines() {
        let trimmed = line.trim_end_matches('\r');
        if state == State::Outside
            && trimmed.starts_with("running ")
            && (trimmed.ends_with(" test") || trimmed.ends_with(" tests"))
        {
            state = State::InResults;
            continue;
        }

        if let Some((passed, failed, ignored)) = parse_summary_line(trimmed) {
            summary_count += 1;
            summary_passed += passed;
            summary_failed += failed;
            summary_ignored += ignored;
            state = State::Outside;
            continue;
        }

        if state == State::InResults {
            if trimmed == "failures:" {
                state = State::InFailures;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("test ")
                && let Some((raw_name, raw_status)) = rest.rsplit_once(" ... ")
            {
                let resolved = resolve_test_name(raw_name, known_names);
                let parsed_outcome = if raw_status == "ok" {
                    Some(TestOutcome::Passed)
                } else if raw_status == "FAILED" {
                    Some(TestOutcome::Failed)
                } else if raw_status == "ignored" || raw_status.starts_with("ignored, ") {
                    Some(TestOutcome::Ignored)
                } else {
                    None
                };

                match (resolved, parsed_outcome) {
                    (Some(name), Some(outcome)) => {
                        outcomes.insert(name.to_owned(), outcome);
                    }
                    _ => unmatched.push(trimmed.to_owned()),
                }
            }
        }
    }

    ParsedRun {
        outcomes,
        unmatched,
        summary_count,
        unterminated_block: state != State::Outside,
        summary_passed,
        summary_failed,
        summary_ignored,
    }
}

fn resolve_test_name<'a>(raw_name: &'a str, known_names: &BTreeSet<String>) -> Option<&'a str> {
    if known_names.contains(raw_name) {
        return Some(raw_name);
    }
    for suffix in [" - should panic", " - compile fail", " - compile"] {
        if let Some(stripped) = raw_name.strip_suffix(suffix)
            && known_names.contains(stripped)
        {
            return Some(stripped);
        }
    }
    None
}

fn parse_summary_line(line: &str) -> Option<(usize, usize, usize)> {
    let rest = line.strip_prefix("test result: ")?;
    let (_, counts) = rest.split_once(". ")?;
    let mut parts = counts.split(';');
    let passed = parts.next()?.trim().strip_suffix(" passed")?.parse().ok()?;
    let failed = parts.next()?.trim().strip_suffix(" failed")?.parse().ok()?;
    let ignored = parts
        .next()?
        .trim()
        .strip_suffix(" ignored")?
        .parse()
        .ok()?;
    Some((passed, failed, ignored))
}

fn record_target_results(
    target: &TargetId,
    all_listed: &BTreeSet<String>,
    ignored_listed: &BTreeSet<String>,
    after_normal_skip: &BTreeSet<String>,
    parsed: &ParsedRun,
    exit_success: bool,
    run: &mut OracleRun,
) {
    let summary = summarize_and_insert_target(
        target,
        all_listed,
        ignored_listed,
        after_normal_skip,
        &parsed.outcomes,
        run,
    );

    if !parsed.unmatched.is_empty() {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: target.clone(),
            detail: format!("unmatched test output lines: {:?}", parsed.unmatched),
        });
    }
    if parsed.summary_count == 0 {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: target.clone(),
            detail: "test binary produced no summary line".to_owned(),
        });
    } else if parsed.summary_count != 1 || parsed.unterminated_block {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: target.clone(),
            detail: format!(
                "expected 1 test summary line, observed {} (unterminated={})",
                parsed.summary_count, parsed.unterminated_block
            ),
        });
    } else if summary.passed != parsed.summary_passed
        || summary.failed != parsed.summary_failed
        || summary.ignored != parsed.summary_ignored
    {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: target.clone(),
            detail: format!(
                "summary mismatch: recorded ({} passed, {} failed, {} ignored) vs harness ({} \
                 passed, {} failed, {} ignored)",
                summary.passed,
                summary.failed,
                summary.ignored,
                parsed.summary_passed,
                parsed.summary_failed,
                parsed.summary_ignored
            ),
        });
    }
    if (summary.failed == 0) != exit_success {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: target.clone(),
            detail: format!(
                "exit success ({exit_success}) disagrees with observed failure count ({})",
                summary.failed
            ),
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_doctest_results(
    doctest_targets: &[(String, TargetId)],
    all_listed: &BTreeSet<String>,
    ignored_listed: &BTreeSet<String>,
    after_normal_skip: &BTreeSet<String>,
    stdout: &str,
    exit_success: bool,
    exit_detail: &str,
    run: &mut OracleRun,
) {
    let fallback_target = doctest_targets[0].1.clone();
    let parsed = parse_libtest_output(stdout, all_listed);

    // Sort package directories longest-first so nested workspace members
    // match before a root package.
    let mut by_prefix: Vec<(&str, &TargetId)> = doctest_targets
        .iter()
        .map(|(dir, target)| (dir.as_str(), target))
        .collect();
    by_prefix.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut grouped_all: BTreeMap<TargetId, BTreeSet<String>> = doctest_targets
        .iter()
        .map(|(_, target)| (target.clone(), BTreeSet::new()))
        .collect();
    let mut grouped_ignored: BTreeMap<TargetId, BTreeSet<String>> = doctest_targets
        .iter()
        .map(|(_, target)| (target.clone(), BTreeSet::new()))
        .collect();
    let mut grouped_after_skip: BTreeMap<TargetId, BTreeSet<String>> = doctest_targets
        .iter()
        .map(|(_, target)| (target.clone(), BTreeSet::new()))
        .collect();

    for name in all_listed {
        if let Some(target) = owner_for_doctest(name, &by_prefix) {
            grouped_all
                .entry(target.clone())
                .or_default()
                .insert(name.clone());
            if ignored_listed.contains(name) {
                grouped_ignored
                    .entry(target.clone())
                    .or_default()
                    .insert(name.clone());
            }
            if after_normal_skip.contains(name) {
                grouped_after_skip
                    .entry(target.clone())
                    .or_default()
                    .insert(name.clone());
            }
        } else {
            run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
                target: fallback_target.clone(),
                detail: format!("could not map doctest `{name}` to a workspace library target"),
            });
        }
    }

    let mut total_recorded_passed = 0usize;
    let mut total_recorded_failed = 0usize;
    let mut total_recorded_ignored = 0usize;
    for (_, target) in doctest_targets {
        let empty = BTreeSet::new();
        let target_all = grouped_all.get(target).unwrap_or(&empty);
        let target_ignored = grouped_ignored.get(target).unwrap_or(&empty);
        let target_after_skip = grouped_after_skip.get(target).unwrap_or(&empty);

        let mut target_outcomes = BTreeMap::new();
        for name in target_all {
            if let Some(&outcome) = parsed.outcomes.get(name) {
                target_outcomes.insert(name.clone(), outcome);
            }
        }
        let summary = summarize_and_insert_target(
            target,
            target_all,
            target_ignored,
            target_after_skip,
            &target_outcomes,
            run,
        );
        total_recorded_passed += summary.passed;
        total_recorded_failed += summary.failed;
        total_recorded_ignored += summary.ignored;
    }

    if !parsed.unmatched.is_empty() {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: fallback_target.clone(),
            detail: format!("unmatched doctest output lines: {:?}", parsed.unmatched),
        });
    }
    if parsed.summary_count != doctest_targets.len() || parsed.unterminated_block {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: fallback_target.clone(),
            detail: format!(
                "expected {} doctest target completion summaries, observed {} (unterminated={})",
                doctest_targets.len(),
                parsed.summary_count,
                parsed.unterminated_block
            ),
        });
    }
    if parsed.summary_count > 0
        && (total_recorded_passed != parsed.summary_passed
            || total_recorded_failed != parsed.summary_failed
            || total_recorded_ignored != parsed.summary_ignored)
    {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: fallback_target.clone(),
            detail: format!(
                "doctest summary mismatch: recorded ({total_recorded_passed} passed, \
                 {total_recorded_failed} failed, {total_recorded_ignored} ignored) vs summary ({} \
                 passed, {} failed, {} ignored)",
                parsed.summary_passed, parsed.summary_failed, parsed.summary_ignored
            ),
        });
    }
    if (total_recorded_failed == 0) != exit_success {
        run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
            target: fallback_target,
            detail: format!(
                "cargo test --doc exit status disagrees with observed failure count \
                 ({total_recorded_failed}): {exit_detail}"
            ),
        });
    }
}

fn summarize_and_insert_target(
    target: &TargetId,
    all_listed: &BTreeSet<String>,
    ignored_listed: &BTreeSet<String>,
    after_normal_skip: &BTreeSet<String>,
    outcomes: &BTreeMap<String, TestOutcome>,
    run: &mut OracleRun,
) -> TargetSummary {
    let mut summary = TargetSummary {
        total_discovered: all_listed.len(),
        ..TargetSummary::default()
    };

    for name in all_listed {
        let key = TestKey::new(target.clone(), name.clone());
        if !after_normal_skip.contains(name) {
            if let Some(&unexpected) = outcomes.get(name) {
                run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
                    target: target.clone(),
                    detail: format!(
                        "normally skipped test `{name}` unexpectedly executed with outcome \
                         {unexpected:?}"
                    ),
                });
                if unexpected == TestOutcome::Failed {
                    summary.runnable += 1;
                    summary.failed += 1;
                    run.tests.insert(key, TestOutcome::Failed);
                    continue;
                }
            }
            summary.normal_skipped += 1;
            run.tests.insert(key, TestOutcome::NormalSkipped);
            continue;
        }
        if ignored_listed.contains(name) {
            match outcomes.get(name) {
                Some(&TestOutcome::Ignored) => {
                    summary.ignored += 1;
                    run.tests.insert(key, TestOutcome::Ignored);
                }
                Some(&TestOutcome::Failed) => {
                    run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
                        target: target.clone(),
                        detail: format!(
                            "ignored test `{name}` unexpectedly executed with outcome Failed"
                        ),
                    });
                    summary.runnable += 1;
                    summary.failed += 1;
                    run.tests.insert(key, TestOutcome::Failed);
                }
                other => {
                    run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
                        target: target.clone(),
                        detail: format!(
                            "ignored test `{name}` was not reported as ignored (got {other:?})"
                        ),
                    });
                    summary.ignored += 1;
                    run.tests.insert(key, TestOutcome::Ignored);
                }
            }
            continue;
        }

        summary.runnable += 1;
        match outcomes.get(name) {
            Some(&TestOutcome::Passed) => {
                summary.passed += 1;
                run.tests.insert(key, TestOutcome::Passed);
            }
            Some(&TestOutcome::Failed) => {
                summary.failed += 1;
                run.tests.insert(key, TestOutcome::Failed);
            }
            other => {
                run.evidence_gaps.push(EvidenceGap::ExecutionIncomplete {
                    target: target.clone(),
                    detail: format!(
                        "runnable test `{name}` missing pass/fail outcome (got {other:?})"
                    ),
                });
            }
        }
    }

    run.targets.insert(target.clone(), summary.clone());
    summary
}

fn owner_for_doctest<'a>(name: &str, by_prefix: &'a [(&str, &TargetId)]) -> Option<&'a TargetId> {
    let file_part = name.split(" - ").next().unwrap_or(name).replace('\\', "/");
    for (dir, target) in by_prefix {
        if dir.is_empty() || file_part.starts_with(&format!("{dir}/")) {
            return Some(target);
        }
    }
    None
}

fn normalize_rel_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

struct BuiltConfigTargets {
    built_binaries: BTreeMap<TargetId, (PathBuf, PathBuf)>,
    doctest_targets: Vec<(String, TargetId)>,
    missing_artifacts: Vec<EvidenceGap>,
}

struct WorkspaceMetadata {
    packages_by_id: BTreeMap<String, MemberPackage>,
}

struct MemberPackage {
    name: String,
    manifest_dir: PathBuf,
    rel_dir: String,
    default_features: BTreeSet<String>,
    targets: Vec<MetadataTarget>,
}

#[derive(Deserialize)]
struct CargoMetadata {
    workspace_root: String,
    workspace_members: Vec<String>,
    packages: Vec<MetadataPackage>,
}

#[derive(Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    manifest_path: String,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    targets: Vec<MetadataTarget>,
}

#[derive(Deserialize)]
struct MetadataTarget {
    name: String,
    kind: Vec<String>,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
    #[serde(default)]
    test: bool,
    #[serde(default)]
    doctest: bool,
}

#[derive(Deserialize)]
struct CargoArtifactMessage {
    reason: String,
    package_id: Option<String>,
    target: Option<ArtifactTarget>,
    profile: Option<ArtifactProfile>,
    executable: Option<String>,
}

#[derive(Deserialize)]
struct ArtifactTarget {
    name: String,
    kind: Vec<String>,
}

#[derive(Deserialize)]
struct ArtifactProfile {
    test: bool,
}
