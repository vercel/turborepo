//! `Dockerfile`/`.dockerignore` and compose files: `COPY`/`ADD` sources, base
//! images as toolchain.
//!
//! See [`crate::sources`] for the [`TaskSource`]
//! contract and [`mod@crate::registry`] for the [`Recognizer`] contract.
//!
//! # Tasks
//!
//! | Task | What |
//! |---|---|
//! | `docker:<path>#<stage>` | one build stage (`FROM … AS stage`; unnamed stages by index) |
//! | `docker:<path>` | the image: the final stage |
//! | `docker:<compose>#<service>` | a compose service with a `build:` section (its context, `dockerfile`, `args`, `target`) |
//! | `docker:<compose>` | every service of a compose file |
//!
//! # What a stage depends on
//!
//! | Instruction | Becomes |
//! |---|---|
//! | `FROM image` | a `docker` toolchain entry (the reference string; a tag change also changes the Dockerfile, a config) |
//! | `FROM stage`, `COPY --from=stage`, `RUN --mount=from=stage` | a dep on that stage's task |
//! | `COPY`/`ADD` sources | inputs relative to the build context, filtered by `.dockerignore`; directories and globs become memberships (`COPY . .` is the whole context minus the ignore patterns) |
//! | `COPY --from=image`, `ADD <url>` | toolchain (`docker` image, `url`) |
//! | `RUN --mount=type=bind,source=x` | an input/membership of the context |
//! | `RUN` commands | the shell parser and the registry, with the image's `WORKDIR` mapped back to the repo directory it was copied from: task deps (`pnpm build`, `turbo run build --filter=x`, `make x`) and toolchain packages are kept. File paths in `RUN` refer to the image, whose repo files all come from `COPY`/`ADD` (already inputs), so unknown commands add nothing |
//! | `ARG`/`ENV` | substitution in `FROM`, `COPY`, `ADD`, `WORKDIR` (`ARG` defaults and compose `args`); an unknown variable in a source is an uncertainty with the whole context as a membership |
//!
//! The Dockerfile and both ignore-file locations (`<Dockerfile>.dockerignore`,
//! then `<context>/.dockerignore`; missing ones are probes) are configs.
//!
//! # Build context
//!
//! The compose file or `docker build` command decides the context. For a
//! standalone `docker:<path>` task it is inferred: the Dockerfile's directory,
//! unless an ancestor (up to the repo root) contains more of the `COPY` sources
//! (`docker build -f apps/web/Dockerfile .` from the root is common).
//! [`DockerBuild`] links a `docker build` whose context and build args match
//! the inferred ones to the `docker:` task, and inlines the analysis otherwise.

pub mod compose;
pub mod dockerfile;
pub mod ignore;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use turborepo_trace_core::{Fsx, UncertaintyKind, fsx};

use self::{
    dockerfile::{Args as DArgs, BuildVars, Instruction, substitute},
    ignore::{Ignore, MAX_MEMBERSHIP_BYTES, clean},
};
use crate::{
    recognizers::util::{Arg, Args, opt, opts, positionals},
    registry::{Budget, CommandReport, Recognition, RecognizeCx, Recognizer, registry},
    sources::{DiscoveredTask, SourceCx, TaskSource, Workspace},
    spec::{Command, OutputKind, TaskId, TaskRef, TaskSpec},
};

/// Task sources of this module.
pub fn sources() -> Vec<&'static dyn TaskSource> {
    vec![&DockerSource]
}

/// Recognizers of this module (registered before the generic fallbacks).
pub fn recognizers() -> Vec<&'static dyn Recognizer> {
    vec![&DockerBuild]
}

/// How deep below a package root Dockerfiles and compose files are looked for.
const MAX_DEPTH: usize = 8;

/// How many Docker or compose analyses may enclose one another.
///
/// A `RUN docker build` of the file being analyzed, or a compose file whose
/// Dockerfile runs `docker compose`, would otherwise recurse until the stack
/// overflows. Indirect chains of distinct files are bounded the same way.
const MAX_ANALYSIS_DEPTH: u32 = 8;

/// How many Docker or compose analyses one outermost analysis may start.
const MAX_ANALYSIS_WORK: u32 = 64;

/// Dockerfile/context and compose files currently being analyzed on this
/// thread.
struct AnalysisFrame {
    active: BTreeSet<(u8, PathBuf, PathBuf)>,
    depth: u32,
    work: u32,
}

thread_local! {
    static ANALYSIS: RefCell<AnalysisFrame> = const { RefCell::new(AnalysisFrame {
        active: BTreeSet::new(),
        depth: 0,
        work: 0,
    }) };
}

/// Pops one analysis from [`ANALYSIS`]. The outermost guard clears the frame so
/// the next Dockerfile starts with a fresh budget.
struct AnalysisGuard {
    key: (u8, PathBuf, PathBuf),
    outermost: bool,
}

impl Drop for AnalysisGuard {
    fn drop(&mut self) {
        ANALYSIS.with(|f| {
            let mut f = f.borrow_mut();
            f.active.remove(&self.key);
            f.depth = f.depth.saturating_sub(1);
            if self.outermost {
                f.active.clear();
                f.depth = 0;
                f.work = 0;
            }
        });
    }
}

/// Enters an analysis of `file` at `context`. `kind` separates a Dockerfile
/// from a compose file that share a directory.
fn enter_analysis(kind: u8, file: &Path, context: &Path) -> Result<AnalysisGuard, &'static str> {
    let key = (kind, fsx::normalize(file), fsx::normalize(context));
    ANALYSIS.with(|f| {
        let mut f = f.borrow_mut();
        if f.active.contains(&key) {
            return Err("reentered while already in progress");
        }
        if f.depth >= MAX_ANALYSIS_DEPTH || f.work >= MAX_ANALYSIS_WORK {
            return Err("exceeded its nesting budget");
        }
        let outermost = f.depth == 0 && f.work == 0;
        f.active.insert(key.clone());
        f.depth += 1;
        f.work += 1;
        Ok(AnalysisGuard { key, outermost })
    })
}

/// A compose-file analysis. A reentry or an exhausted budget is `Err`.
fn guard_compose(file: &Path) -> Result<AnalysisGuard, &'static str> {
    enter_analysis(1, file, file)
}

/// The listing recorded for discovery: the file names [`is_dockerfile_name`]
/// and [`is_compose_name`] accept (a superset), at any depth.
const DISCOVERY_LISTING: &str = "**/{Dockerfile,dockerfile,Dockerfile.*,dockerfile.*,*.Dockerfile,\
                                 *.dockerfile,compose.yml,compose.yaml,compose.*.yml,compose.*.\
                                 yaml,docker-compose.yml,docker-compose.yaml,docker-compose.*.yml,\
                                 docker-compose.*.yaml,*.compose.yml,*.compose.yaml,*.\
                                 docker-compose.yml,*.docker-compose.yaml}";

/// Whether `name` is a Dockerfile name: `Dockerfile`, `Dockerfile.<x>`,
/// `<x>.Dockerfile`.
pub fn is_dockerfile_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "dockerfile" {
        return true;
    }
    let skip_ext = [
        ".dockerignore",
        ".md",
        ".txt",
        ".bak",
        ".orig",
        ".swp",
        ".json",
        ".yml",
        ".yaml",
        ".lock",
        ".sh",
        ".j2",
        ".tmpl",
        ".template",
    ];
    if skip_ext.iter().any(|e| lower.ends_with(e)) {
        return false;
    }
    lower.starts_with("dockerfile.") || (lower.ends_with(".dockerfile") && lower.len() > 11)
}

/// Whether `name` is a compose file name (`compose.yaml`,
/// `docker-compose.prod.yml`, …).
pub fn is_compose_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_suffix(".yml")
        .or_else(|| name.strip_suffix(".yaml"))
    else {
        return false;
    };
    stem == "compose"
        || stem == "docker-compose"
        || stem.starts_with("compose.")
        || stem.starts_with("docker-compose.")
        || stem.ends_with(".compose")
        || stem.ends_with(".docker-compose")
}

/// Whether [`DockerSource`] discovers `file` (by name and location), so a
/// `docker:` task id for it resolves; otherwise recognizers inline the
/// analysis.
fn discoverable(repo_root: &Path, file: &Path, by_name: fn(&str) -> bool) -> bool {
    let Ok(rel) = file.strip_prefix(repo_root) else {
        return false;
    };
    let comps: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let Some((name, dirs)) = comps.split_last() else {
        return false;
    };
    by_name(name)
        && dirs.len() <= MAX_DEPTH
        && dirs
            .iter()
            .all(|d| !fsx::skip_dir(d) && !matches!(d.as_str(), "dist" | "build" | "target"))
}

/// One build stage.
#[derive(Clone, Debug, Default)]
pub struct Stage {
    /// Position in the file.
    pub index: usize,
    /// `AS` name (lowercased), if any.
    pub alias: Option<String>,
    /// What it depends on (its own instructions only).
    pub spec: TaskSpec,
    /// Earlier stages it depends on.
    pub deps: BTreeSet<usize>,
}

impl Stage {
    /// The stage id used in task ids: the alias, else the index.
    pub fn id(&self) -> String {
        self.alias.clone().unwrap_or_else(|| self.index.to_string())
    }
}

/// One recognized `RUN` command (for coverage reports).
#[derive(Clone, Debug)]
pub struct RunReport {
    /// Stage index.
    pub stage: usize,
    /// The recognition.
    pub report: CommandReport,
}

/// A Dockerfile analyzed for one build context.
#[derive(Clone, Debug, Default)]
pub struct Analysis {
    /// The Dockerfile.
    pub dockerfile: PathBuf,
    /// The build context directory.
    pub context: PathBuf,
    /// Ignore-file locations (configs; the first existing one applies).
    pub ignore_files: Vec<PathBuf>,
    /// Stages in order.
    pub stages: Vec<Stage>,
    /// `RUN` command recognition.
    pub runs: Vec<RunReport>,
    /// The Dockerfile could not be read.
    pub missing: bool,
    /// This call reentered an analysis already on the stack, or the shared
    /// nesting budget was spent. Callers record an uncertainty and the whole
    /// context instead of trusting the stages.
    pub stopped: bool,
}

/// Build variables of a stage or the global scope, with an index of the short
/// known values eviction may reclaim.
#[derive(Clone, Debug, Default)]
struct Vars {
    map: BuildVars,
    /// `(len, name)` of known non-empty short values in `map`.
    short: BTreeSet<(usize, String)>,
}

impl Vars {
    fn new() -> Vars {
        Vars::default()
    }

    fn insert(&mut self, name: String, value: dockerfile::VarValue) {
        if let Some(old) = self.map.remove(&name) {
            self.unindex(&name, &old);
        }
        if let dockerfile::VarValue::Known(v) = &value
            && !v.is_empty()
            && v.len() <= dockerfile::MAX_SMALL_VAR_BYTES
        {
            self.short.insert((v.len(), name.clone()));
        }
        self.map.insert(name, value);
    }

    fn remove(&mut self, name: &str) -> Option<dockerfile::VarValue> {
        let old = self.map.remove(name)?;
        self.unindex(name, &old);
        Some(old)
    }

    fn unindex(&mut self, name: &str, value: &dockerfile::VarValue) {
        if let dockerfile::VarValue::Known(v) = value
            && !v.is_empty()
            && v.len() <= dockerfile::MAX_SMALL_VAR_BYTES
        {
            self.short.remove(&(v.len(), name.to_string()));
        }
    }
}

impl std::ops::Deref for Vars {
    type Target = BuildVars;

    fn deref(&self) -> &BuildVars {
        &self.map
    }
}

/// Per-stage evaluation state.
#[derive(Clone, Debug, Default)]
struct State {
    vars: Vars,
    workdir: String,
    /// Whether `workdir` is the directory itself rather than the last known
    /// one before a substitution could not be resolved completely.
    workdir_known: bool,
    /// Image directory ← repo directory, from `COPY`/`ADD`.
    mounts: Vec<(String, PathBuf)>,
    posix_shell: bool,
}

/// Aggregate limits for the context-inference pre-scan, which runs before the
/// budgeted analyzer and therefore keeps its own bounds.
const MAX_SCAN_VARS: usize = 65_536;
const MAX_SCAN_STAGES: usize = 65_536;
const MAX_SCAN_KEY_BYTES: usize = dockerfile::MAX_FILE;
/// Largest aggregate of known values one batched `ENV` instruction may hold
/// while it is evaluated.
const MAX_PENDING_BYTES: usize = dockerfile::MAX_VAR_BYTES + dockerfile::MAX_SMALL_VAR_TOTAL;

/// Most short-value evictions one analysis may perform.
const MAX_EVICTIONS: usize = 1_000_000;

/// The retained bytes and entries of one context-inference scan.
struct ScanBudget {
    values: dockerfile::VarBudget,
    keys: usize,
    entries: usize,
    /// Whether a known value was downgraded here although the analyzer's
    /// eviction could have kept it.
    diverged: bool,
}

impl ScanBudget {
    fn new() -> ScanBudget {
        ScanBudget {
            values: dockerfile::VarBudget::new(),
            keys: 0,
            entries: 0,
            diverged: false,
        }
    }

    /// Stores `value` for `key`, refunding the value it replaces. Over-budget
    /// known values are kept as unknown; `false` when the key itself cannot be
    /// retained.
    fn set(&mut self, vars: &mut BuildVars, key: String, value: dockerfile::VarValue) -> bool {
        if let Some(old) = vars.remove(&key) {
            if let dockerfile::VarValue::Known(v) = old {
                self.values.refund(v.len());
            }
        } else {
            if !self.add_entry(&key) {
                return false;
            }
        }
        let value = match value {
            dockerfile::VarValue::Known(v) if self.values.take(v.len()) => {
                dockerfile::VarValue::Known(v)
            }
            dockerfile::VarValue::Known(_) => {
                self.diverged = true;
                dockerfile::VarValue::UnknownNonEmpty
            }
            other => other,
        };
        vars.insert(key, value);
        true
    }

    /// A copy of `vars` within the aggregate budget, or `None` when its
    /// entries cannot be retained.
    fn copy(&mut self, vars: &BuildVars) -> Option<BuildVars> {
        let mut out = BuildVars::new();
        for (key, value) in vars {
            if !self.add_entry(key) {
                return None;
            }
            let value = match value {
                dockerfile::VarValue::Known(v) if self.values.take(v.len()) => {
                    dockerfile::VarValue::Known(v.clone())
                }
                dockerfile::VarValue::Known(_) => {
                    self.diverged = true;
                    dockerfile::VarValue::UnknownNonEmpty
                }
                other => other.clone(),
            };
            out.insert(key.clone(), value);
        }
        Some(out)
    }

    fn add_entry(&mut self, key: &str) -> bool {
        if self.entries >= MAX_SCAN_VARS || self.keys.saturating_add(key.len()) > MAX_SCAN_KEY_BYTES
        {
            return false;
        }
        self.entries += 1;
        self.keys += key.len();
        true
    }

    /// Refunds the budget of a map the scan no longer retains.
    fn release(&mut self, vars: &BuildVars) {
        for (key, value) in vars {
            self.entries = self.entries.saturating_sub(1);
            self.keys = self.keys.saturating_sub(key.len());
            if let dockerfile::VarValue::Known(v) = value {
                self.values.refund(v.len());
            }
        }
    }
}

/// Evaluates one batched `ENV` instruction against its pre-instruction
/// environment. The pending batch is bounded; after its large-value allowance
/// fills, remaining bindings use a per-binding small expansion and a bounded
/// short-value pool that evicts its longest prior entries, preserving trailing
/// short bindings within the file-size bound.
struct EnvBatch {
    values: Vec<(String, dockerfile::VarValue)>,
    pending_bytes: usize,
    exhausted: bool,
    /// Known non-empty short values retained after exhaustion: `(len, index)`.
    short: BTreeSet<(usize, usize)>,
    short_bytes: usize,
}

impl EnvBatch {
    fn new(capacity: usize) -> EnvBatch {
        EnvBatch {
            values: Vec::with_capacity(capacity),
            pending_bytes: 0,
            exhausted: false,
            short: BTreeSet::new(),
            short_bytes: 0,
        }
    }

    fn push(&mut self, name: String, raw: &str, vars: &BuildVars, escape: char) {
        let value = if self.exhausted {
            overflowed_env_value(raw, vars, escape)
        } else {
            match var_value(substitute(raw, vars, escape)) {
                dockerfile::VarValue::Known(text)
                    if self.pending_bytes.saturating_add(text.len()) > MAX_PENDING_BYTES =>
                {
                    self.exhausted = true;
                    // The binding that crosses the pending cap still gets
                    // short-value recovery, so a trailing TASK binding at the
                    // exact boundary is not discarded.
                    overflowed_env_value(raw, vars, escape)
                }
                value => {
                    if let dockerfile::VarValue::Known(text) = &value {
                        self.pending_bytes = self.pending_bytes.saturating_add(text.len());
                    }
                    value
                }
            }
        };
        let short_len = match &value {
            dockerfile::VarValue::Known(text)
                if self.exhausted
                    && !text.is_empty()
                    && text.len() <= dockerfile::MAX_SMALL_VAR_BYTES =>
            {
                Some(text.len())
            }
            _ => None,
        };
        if let Some(len) = short_len {
            while self.short_bytes.saturating_add(len) > dockerfile::MAX_SMALL_VAR_TOTAL {
                let Some((old_len, old)) = self.short.iter().next_back().copied() else {
                    break;
                };
                self.short.remove(&(old_len, old));
                self.short_bytes = self.short_bytes.saturating_sub(old_len);
                if let Some((_, old_value)) = self.values.get_mut(old) {
                    *old_value = dockerfile::VarValue::UnknownNonEmpty;
                }
            }
            if self.short_bytes.saturating_add(len) <= dockerfile::MAX_SMALL_VAR_TOTAL {
                self.short_bytes = self.short_bytes.saturating_add(len);
                self.short.insert((len, self.values.len()));
            }
        }
        self.values.push((name, value));
    }

    fn finish(self) -> Vec<(String, dockerfile::VarValue)> {
        self.values
    }
}

/// The local sources and `--from` of each `COPY`/`ADD`, with global `ARG`
/// defaults applied (for context inference).
fn local_sources_scanned(df: &dockerfile::Dockerfile) -> (Vec<String>, bool) {
    let mut budget = ScanBudget::new();
    let mut global = BuildVars::new();
    let mut vars = BuildVars::new();
    let mut in_stage = false;
    let mut current_alias: Option<String> = None;
    let mut stages: Vec<(Option<String>, BuildVars)> = Vec::new();
    let mut out = Vec::new();
    let mut uncertain = false;
    'instructions: for ins in &df.instructions {
        match ins.keyword.as_str() {
            "FROM" => {
                if in_stage {
                    // Only named stages can be inherited; drop unnamed state
                    // instead of retaining it for the rest of the scan.
                    if let Some(alias) = current_alias.take() {
                        if stages.len() >= MAX_SCAN_STAGES {
                            uncertain = true;
                            break 'instructions;
                        }
                        stages.push((Some(alias), std::mem::take(&mut vars)));
                    } else {
                        budget.release(&vars);
                        vars.clear();
                    }
                }
                let words = ins.args.words();
                let image_raw = words.first().cloned().unwrap_or_default();
                let image = substitute(&image_raw, &global, df.escape);
                let alias = words
                    .iter()
                    .position(|w| w.eq_ignore_ascii_case("as"))
                    .and_then(|i| words.get(i + 1))
                    .map(|s| s.to_ascii_lowercase());
                vars = if image.known() {
                    let lower = image.text.to_ascii_lowercase();
                    match stages
                        .iter()
                        .find(|(name, _)| name.as_deref() == Some(lower.as_str()))
                    {
                        Some((_, inherited)) => match budget.copy(inherited) {
                            Some(vars) => vars,
                            None => {
                                uncertain = true;
                                break 'instructions;
                            }
                        },
                        None => BuildVars::new(),
                    }
                } else {
                    // A computed image may name an earlier stage and inherit
                    // its environment, so this stage's sources cannot be
                    // narrowed to one package when a stage is available.
                    if !stages.is_empty() {
                        uncertain = true;
                    }
                    BuildVars::new()
                };
                current_alias = alias;
                in_stage = true;
            }
            "ARG" => {
                for (k, default) in dockerfile::arg_pairs(&ins.args, df.escape) {
                    let value = if in_stage {
                        match default {
                            Some(d) => {
                                var_value(dockerfile::substitute_arg_default(&d, &vars, df.escape))
                            }
                            None => vars
                                .get(&k)
                                .cloned()
                                .or_else(|| global.get(&k).cloned())
                                .unwrap_or(dockerfile::VarValue::Unset),
                        }
                    } else {
                        match default {
                            Some(d) => var_value(dockerfile::substitute_arg_default(
                                &d, &global, df.escape,
                            )),
                            None => dockerfile::VarValue::Unset,
                        }
                    };
                    let map = if in_stage { &mut vars } else { &mut global };
                    if !budget.set(map, k, value) {
                        uncertain = true;
                        break 'instructions;
                    }
                }
            }
            "ENV" if in_stage => {
                if let DArgs::Shell(s) = &ins.args {
                    // Every binding in one ENV instruction expands against the
                    // environment before the instruction.
                    let pairs = dockerfile::env_pairs(s);
                    let mut batch = EnvBatch::new(pairs.len());
                    for (k, v) in pairs {
                        batch.push(k, &v, &vars, df.escape);
                    }
                    for (k, value) in batch.finish() {
                        if !budget.set(&mut vars, k, value) {
                            uncertain = true;
                            break 'instructions;
                        }
                    }
                }
            }
            "ONBUILD" => {
                // ONBUILD runs its trigger in an inheriting stage; its local
                // inputs cannot be known without that inheritance.
                uncertain = true;
            }
            "COPY" | "ADD" if ins.flag("from").is_none() => {
                let mut w = source_words(ins);
                w.pop();
                for s in w {
                    let e = substitute(&s, &vars, df.escape);
                    if e.known() {
                        if !is_url(&e.text) {
                            let c = clean(&e.text);
                            if !c.is_empty() {
                                out.push(c);
                            }
                        }
                    } else {
                        uncertain = true;
                    }
                }
            }
            _ => {}
        }
    }
    (out, uncertain || budget.diverged)
}

/// A binding after a batched `ENV` instruction's pending budget is exhausted:
/// literal short bindings stay known, and expanded bindings use a bounded
/// small expansion so trailing short known values are still recovered.
fn overflowed_env_value(raw: &str, vars: &BuildVars, escape: char) -> dockerfile::VarValue {
    if !raw.contains('$') {
        return if raw.len() <= dockerfile::MAX_SMALL_VAR_BYTES {
            dockerfile::VarValue::Known(raw.to_string())
        } else {
            // A literal that is too large for the short pool is still known
            // non-empty, preserving `:+` and `+` modifier decisions.
            dockerfile::VarValue::UnknownNonEmpty
        };
    }
    let e = dockerfile::substitute_limited(raw, vars, escape, dockerfile::MAX_SMALL_VAR_BYTES);
    if e.known() {
        dockerfile::VarValue::Known(e.text)
    } else if e.nonempty {
        dockerfile::VarValue::UnknownNonEmpty
    } else {
        dockerfile::VarValue::Unknown
    }
}

/// The analyzed value of a substitution: known text, or an unknown value that
/// is guaranteed non-empty.
fn var_value(e: dockerfile::Substitution) -> dockerfile::VarValue {
    if e.known() {
        dockerfile::VarValue::Known(e.text)
    } else if e.nonempty {
        dockerfile::VarValue::UnknownNonEmpty
    } else {
        dockerfile::VarValue::Unknown
    }
}

#[cfg(test)]
fn local_sources(df: &dockerfile::Dockerfile) -> Vec<String> {
    local_sources_scanned(df).0
}

/// The words of a `COPY`/`ADD` (sources and destination), without heredoc
/// markers.
fn source_words(ins: &Instruction) -> Vec<String> {
    let mut w = match &ins.args {
        DArgs::Json(v) => v.clone(),
        DArgs::Shell(s) => dockerfile::shell_words(s),
    };
    w.retain(|x| !x.starts_with("<<"));
    w
}

fn is_url(s: &str) -> bool {
    s.contains("://") || s.starts_with("git@")
}

/// Infers the build context of a standalone Dockerfile: the directory (from the
/// Dockerfile's own up to the repo root) where most `COPY` sources exist; ties
/// go to the nearest.
pub fn infer_context(
    fs: &Fsx,
    ws: &Workspace,
    dockerfile: &Path,
    df: &dockerfile::Dockerfile,
) -> PathBuf {
    infer_context_with_uncertainty(fs, ws, dockerfile, df).0
}

/// [`infer_context`] plus whether the scanner could not resolve all sources.
fn infer_context_with_uncertainty(
    fs: &Fsx,
    ws: &Workspace,
    dockerfile: &Path,
    df: &dockerfile::Dockerfile,
) -> (PathBuf, bool) {
    let own = dockerfile
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let (srcs, uncertain) = local_sources_scanned(df);
    if uncertain {
        // A source whose expansion overflowed or read an unknown variable can
        // name any path in the repository; do not infer below the root.
        return (ws.root.clone(), true);
    }
    if srcs.is_empty() {
        return (own, false);
    }
    // Scored by the first path segment of each source in the candidate's listing:
    // listing a directory is not a probe of the paths below it (which may be
    // other tasks' outputs).
    let firsts: BTreeSet<&str> = srcs
        .iter()
        .map(|s| s.split('/').next().unwrap_or(s))
        .collect();
    // A comma in a source's first segment is a literal, not a brace alternative.
    let literal = |s: &str| {
        let mut o = String::new();
        for c in s.chars() {
            if matches!(c, ',' | '{' | '}' | '\\') {
                o.push('\\');
            }
            o.push(c);
        }
        o
    };
    let narrow = if firsts.len() == 1 {
        firsts
            .iter()
            .next()
            .copied()
            .map(literal)
            .unwrap_or_default()
    } else {
        let mut n = String::from("{");
        for (i, s) in firsts.iter().enumerate() {
            if i > 0 {
                n.push(',');
            }
            n.push_str(&literal(s));
        }
        n.push('}');
        n
    };
    let score = |d: &Path| {
        // Only the names checked are observed (a full listing would be shared by every
        // task of the package).
        let Some(entries) = turborepo_trace_core::record::pause_listings(|| fs.read_dir(d)) else {
            return 0;
        };
        turborepo_trace_core::record::listing(d, &narrow);
        let names: BTreeSet<String> = entries
            .iter()
            .filter_map(|(p, _)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        srcs.iter()
            .filter(|s| {
                let first = s.split('/').next().unwrap_or(s);
                if crate::glob::is_glob(first) {
                    names.iter().any(|n| crate::glob::matches(first, n))
                } else {
                    names.contains(first)
                }
            })
            .count()
    };
    let mut best = (score(&own), own.clone());
    let mut d = own.parent();
    while let Some(x) = d {
        if !x.starts_with(&ws.root) {
            break;
        }
        let s = score(x);
        if s > best.0 {
            best = (s, x.to_path_buf());
        }
        if x == ws.root {
            break;
        }
        d = x.parent();
    }
    (best.1, false)
}

/// Analyzes the Dockerfile at `path` (or the inline text `inline`), with build
/// context `context` (inferred when `None`) and build args `args` (values
/// `None` are set from the environment: unknown).
pub fn analyze(
    fs: &Fsx,
    ws: &Workspace,
    path: &Path,
    inline: Option<&str>,
    context: Option<&Path>,
    args: &BuildVars,
) -> Analysis {
    let text = match inline {
        Some(t) => Some(t.to_string()),
        None => fs
            .read(path)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
    };
    let missing = text.is_none();
    let df = dockerfile::parse(text.as_deref().unwrap_or(""));
    let (ctx, inferred_uncertain) = match context {
        Some(c) => (c.to_path_buf(), false),
        None => infer_context_with_uncertainty(fs, ws, path, &df),
    };
    let _guard = match enter_analysis(0, path, &ctx) {
        Ok(g) => g,
        Err(why) => {
            return stopped_analysis(path, ctx, &format!("Dockerfile analysis {why}"));
        }
    };
    let mut a = Analysis {
        dockerfile: path.to_path_buf(),
        context: ctx.clone(),
        missing,
        ..Default::default()
    };
    let mut ignore_files = Vec::new();
    if inline.is_none() {
        let mut specific = path.as_os_str().to_owned();
        specific.push(".dockerignore");
        ignore_files.push(PathBuf::from(specific));
    }
    ignore_files.push(ctx.join(".dockerignore"));
    let ig = ignore_files
        .iter()
        .find_map(|f| fs.read_to_string(f).ok())
        .map(|s| Ignore::parse(&s))
        .unwrap_or_default();
    a.ignore_files = ignore_files;
    let mut cx = Cx {
        fs,
        ws,
        ctx: &ctx,
        ig: &ig,
        vars: dockerfile::VarBudget::new(),
        escape: df.escape,
        membership_bytes: Cell::new(MAX_MEMBERSHIP_BYTES),
        states: Vec::new(),
        state_short: BTreeSet::new(),
        evictions: 0,
        global: Vars::new(),
    };
    let mut cur: Option<(Stage, State)> = None;
    for ins in &df.instructions {
        if ins.keyword == "FROM" {
            if let Some((st, mut s)) = cur.take() {
                if st.alias.is_none() {
                    cx.release_state(&mut s);
                }
                a.stages.push(st);
                cx.push_state(s);
            }
            let index = a.stages.len();
            let mut stage = Stage {
                index,
                ..Default::default()
            };
            let words = ins.args.words();
            let image_raw = words.first().cloned().unwrap_or_default();
            if let Some(p) = words.iter().position(|w| w.eq_ignore_ascii_case("as"))
                && let Some(n) = words.get(p + 1)
            {
                stage.alias = Some(n.to_ascii_lowercase());
            }
            let e = cx.base_image(&image_raw, args);
            let computed = !e.known();
            let from_why = unknown_reason(&e);
            let image = e.text;
            let mut state = State {
                workdir: "/".into(),
                workdir_known: true,
                posix_shell: true,
                ..Default::default()
            };
            let lower = image.to_ascii_lowercase();
            // A computed image that happens to read as an alias (an expansion
            // past the cap leaves its prefix) names no stage for certain.
            let alias = if computed {
                None
            } else {
                a.stages
                    .iter()
                    .position(|s| s.alias.as_deref() == Some(lower.as_str()))
            };
            if let Some(j) = alias {
                stage.deps.insert(j);
                let inherited = cx.states[j].clone();
                state = cx.copy_state(&inherited);
            } else if computed {
                // A computed base: maybe an earlier stage, and inherited inputs
                // cannot be narrowed to one stage's state.
                stage.spec.uncertain(
                    UncertaintyKind::ComputedSpecifier,
                    format!("FROM `{image_raw}` uses {} (line {})", from_why, ins.line),
                );
                stage.deps.extend(0..index);
                stage.spec.tool("docker", image.clone());
                cx.whole_context(&mut stage.spec, "computed FROM");
            } else if lower != "scratch" && !image.is_empty() {
                stage.spec.tool("docker", image.clone());
            }
            if image.is_empty() {
                stage.spec.uncertain(
                    UncertaintyKind::ParseIncomplete,
                    format!("FROM without an image (line {})", ins.line),
                );
            }
            cur = Some((stage, state));
            continue;
        }
        let Some((stage, state)) = cur.as_mut() else {
            // Before the first FROM: only global ARGs matter.
            if ins.keyword == "ARG" {
                let mut global = std::mem::take(&mut cx.global);
                for (k, default) in dockerfile::arg_pairs(&ins.args, df.escape) {
                    let v = match args.get(&k) {
                        Some(x) => x.clone(),
                        None => match default {
                            Some(d) => var_value(dockerfile::substitute_arg_default(
                                &d, &global, df.escape,
                            )),
                            None => dockerfile::VarValue::Unset,
                        },
                    };
                    cx.store(&mut global, k, v);
                }
                cx.global = global;
            }
            continue;
        };
        cx.instruction(ins, stage, state, args, &a.stages, &mut a.runs);
    }
    if let Some((st, s)) = cur.take() {
        a.stages.push(st);
        cx.push_state(s);
    }
    if inferred_uncertain {
        for stage in &mut a.stages {
            stage.spec.uncertain(
                UncertaintyKind::ComputedSpecifier,
                "Dockerfile sources could not be resolved completely during context inference",
            );
            if !stage
                .spec
                .memberships
                .iter()
                .any(|m| m.dir == ctx && m.pattern == "**")
            {
                cx.whole_context(
                    &mut stage.spec,
                    "Dockerfile context inference could not resolve every source",
                );
            }
        }
    }
    a
}

/// What a substitution whose text is not its argument's value is missing.
fn unknown_reason(e: &dockerfile::Substitution) -> String {
    if !e.unknown.is_empty() {
        format!("unknown {}", e.unknown.join(", "))
    } else if e.depth_limited {
        "an expansion nested too deeply".to_string()
    } else {
        format!("an expansion past {} bytes", dockerfile::MAX_EXPANSION)
    }
}

/// An analysis that stopped on a cycle or a nesting budget. One stage carries
/// the uncertainty and a membership of the whole context, so a caller that
/// merges the closure still keeps every file the build might copy.
fn stopped_analysis(path: &Path, ctx: PathBuf, why: &str) -> Analysis {
    let mut spec = TaskSpec::default();
    spec.uncertain(UncertaintyKind::UnknownCommand, why);
    spec.membership(ctx.clone(), "**", why);
    Analysis {
        dockerfile: path.to_path_buf(),
        context: ctx,
        stopped: true,
        stages: vec![Stage {
            spec,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// What instruction evaluation needs.
struct Cx<'a> {
    fs: &'a Fsx,
    ws: &'a Workspace,
    ctx: &'a Path,
    ig: &'a Ignore,
    /// What build variables may still hold.
    vars: dockerfile::VarBudget,
    escape: char,
    /// What the `.dockerignore` memberships of this analysis may still retain.
    membership_bytes: Cell<usize>,
    /// Completed stages, for `FROM` inheritance and pool reclamation.
    states: Vec<State>,
    /// Eligible short known values across completed stages:
    /// `(len, stage index, name)`.
    state_short: BTreeSet<(usize, usize, String)>,
    /// How many short-value evictions this analysis has performed.
    evictions: usize,
    /// Global ARG values before the first FROM.
    global: Vars,
}

impl Cx<'_> {
    /// Drops the variables of a completed stage that no later stage can
    /// inherit, returning their bytes to the budget like the context scanner.
    fn release_state(&mut self, state: &mut State) {
        for value in state.vars.values() {
            if let dockerfile::VarValue::Known(v) = value {
                self.vars.refund(v.len());
            }
        }
        state.vars = Vars::new();
    }

    /// Completes `state`, indexing its eligible short values for eviction.
    fn push_state(&mut self, state: State) {
        let index = self.states.len();
        for (len, name) in &state.vars.short {
            self.state_short.insert((*len, index, name.clone()));
        }
        self.states.push(state);
    }

    /// Evicts one short known value from the active map, the globals or a
    /// completed stage to make room for another short value within the small
    /// pool.
    fn evict_small(&mut self, vars: &mut Vars, need: usize) -> bool {
        loop {
            if self.evictions >= MAX_EVICTIONS {
                return false;
            }
            let mut best = vars
                .short
                .iter()
                .next_back()
                .map(|(len, name)| (*len, 0u8, 0usize, name.clone()));
            if let Some((len, name)) = self.global.short.iter().next_back()
                && best.as_ref().is_none_or(|(best_len, ..)| *len > *best_len)
            {
                best = Some((*len, 1, 0, name.clone()));
            }
            if let Some((len, idx, name)) = self.state_short.iter().next_back()
                && best.as_ref().is_none_or(|(best_len, ..)| *len > *best_len)
            {
                best = Some((*len, 2, *idx, name.clone()));
            }
            let Some((len, kind, idx, name)) = best else {
                return false;
            };
            self.evictions += 1;
            match kind {
                0 => {
                    vars.remove(&name);
                    vars.insert(name, dockerfile::VarValue::UnknownNonEmpty);
                }
                1 => {
                    self.global.remove(&name);
                    self.global
                        .insert(name, dockerfile::VarValue::UnknownNonEmpty);
                }
                _ => {
                    self.states[idx].vars.remove(&name);
                    self.states[idx]
                        .vars
                        .insert(name.clone(), dockerfile::VarValue::UnknownNonEmpty);
                    self.state_short.remove(&(len, idx, name));
                }
            }
            self.vars.refund(len);
            if self.vars.take(need) {
                return true;
            }
        }
    }

    /// Records `value` for `name`, or holds it unknown when the value is not
    /// known or its bytes pass what build variables may hold. The value it
    /// replaces is released first, so a smaller value still fits.
    fn store(&mut self, vars: &mut Vars, name: String, value: dockerfile::VarValue) {
        if let Some(dockerfile::VarValue::Known(old)) = vars.remove(&name) {
            self.vars.refund(old.len());
        }
        let value = match value {
            dockerfile::VarValue::Known(v) if self.vars.take(v.len()) => {
                dockerfile::VarValue::Known(v)
            }
            dockerfile::VarValue::Known(v) if v.is_empty() => dockerfile::VarValue::Unknown,
            dockerfile::VarValue::Known(v)
                if v.len() <= dockerfile::MAX_SMALL_VAR_BYTES && !v.is_empty() =>
            {
                // Keep short values (task names, flags) when the small pool
                // fills: evict another short known value from the active map
                // or a completed stage within the same cap.
                if self.evict_small(vars, v.len()) {
                    dockerfile::VarValue::Known(v)
                } else {
                    dockerfile::VarValue::UnknownNonEmpty
                }
            }
            dockerfile::VarValue::Known(_) => dockerfile::VarValue::UnknownNonEmpty,
            dockerfile::VarValue::Unset => dockerfile::VarValue::Unset,
            dockerfile::VarValue::Unknown => dockerfile::VarValue::Unknown,
            dockerfile::VarValue::UnknownNonEmpty => dockerfile::VarValue::UnknownNonEmpty,
        };
        vars.insert(name, value);
    }

    /// The image of a `FROM`: supplied arguments overlay the declared global
    /// ARGs the image can read, without copying the whole global map per stage.
    fn base_image(&self, raw: &str, args: &BuildVars) -> dockerfile::Substitution {
        if args.is_empty() {
            return substitute(raw, &self.global, self.escape);
        }
        let mut gvars = BuildVars::new();
        for name in dockerfile::referenced_vars(raw) {
            if let Some(global) = self.global.get(&name) {
                let value = args.get(&name).unwrap_or(global);
                gvars.insert(name, value.clone());
            }
        }
        substitute(raw, &gvars, self.escape)
    }

    /// A copy of `vars` whose known values fit the remaining budget: a stage
    /// state is copied for every `FROM` that names it, so a copy pays for the
    /// bytes it holds like a fresh assignment does.
    fn copy_vars(&mut self, vars: &Vars) -> Vars {
        let mut out = Vars::new();
        for (name, value) in vars.iter() {
            let value = match value {
                dockerfile::VarValue::Known(v) if self.vars.take(v.len()) => {
                    dockerfile::VarValue::Known(v.clone())
                }
                dockerfile::VarValue::Known(v) if v.is_empty() => dockerfile::VarValue::Unknown,
                dockerfile::VarValue::Known(v)
                    if v.len() <= dockerfile::MAX_SMALL_VAR_BYTES && !v.is_empty() =>
                {
                    if self.evict_small(&mut out, v.len()) {
                        dockerfile::VarValue::Known(v.clone())
                    } else {
                        dockerfile::VarValue::UnknownNonEmpty
                    }
                }
                dockerfile::VarValue::Known(_) => dockerfile::VarValue::UnknownNonEmpty,
                dockerfile::VarValue::Unset => dockerfile::VarValue::Unset,
                dockerfile::VarValue::Unknown => dockerfile::VarValue::Unknown,
                dockerfile::VarValue::UnknownNonEmpty => dockerfile::VarValue::UnknownNonEmpty,
            };
            out.insert(name.clone(), value);
        }
        out
    }

    fn copy_state(&mut self, state: &State) -> State {
        State {
            vars: self.copy_vars(&state.vars),
            workdir: state.workdir.clone(),
            workdir_known: state.workdir_known,
            mounts: state.mounts.clone(),
            posix_shell: state.posix_shell,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn instruction(
        &mut self,
        ins: &Instruction,
        stage: &mut Stage,
        state: &mut State,
        args: &BuildVars,
        earlier: &[Stage],
        runs: &mut Vec<RunReport>,
    ) {
        match ins.keyword.as_str() {
            "ARG" => {
                for (k, default) in dockerfile::arg_pairs(&ins.args, self.escape) {
                    let v = match args.get(&k) {
                        Some(x) => x.clone(),
                        None => match default {
                            Some(d) => var_value(dockerfile::substitute_arg_default(
                                &d,
                                &state.vars,
                                self.escape,
                            )),
                            None => state
                                .vars
                                .get(&k)
                                .cloned()
                                .or_else(|| self.global.get(&k).cloned())
                                .unwrap_or(dockerfile::VarValue::Unset),
                        },
                    };
                    self.store(&mut state.vars, k, v);
                }
            }
            "ENV" => {
                if let DArgs::Shell(s) = &ins.args {
                    // Every binding in one ENV instruction expands against the
                    // environment before the instruction. Bound the pending
                    // expanded values before applying them through the budget.
                    let pairs = dockerfile::env_pairs(s);
                    let mut batch = EnvBatch::new(pairs.len());
                    for (k, v) in pairs {
                        batch.push(k, &v, &state.vars, self.escape);
                    }
                    for (k, value) in batch.finish() {
                        self.store(&mut state.vars, k, value);
                    }
                }
            }
            "WORKDIR" => {
                let w = match &ins.args {
                    DArgs::Shell(s) => s.trim().to_string(),
                    DArgs::Json(v) => v.first().cloned().unwrap_or_default(),
                };
                let e = substitute(&w, &state.vars, self.escape);
                if !e.known() {
                    stage.spec.uncertain(
                        UncertaintyKind::ComputedSpecifier,
                        format!(
                            "WORKDIR `{w}` uses {} (line {})",
                            unknown_reason(&e),
                            ins.line
                        ),
                    );
                    state.workdir_known = false;
                } else if e.text.starts_with('/') {
                    state.workdir = image_join("/", &e.text);
                    state.workdir_known = true;
                } else if state.workdir_known {
                    state.workdir = image_join(&state.workdir, &e.text);
                } else {
                    // Relative to a working directory that is not known.
                    state.workdir_known = false;
                }
            }
            "SHELL" => {
                if let DArgs::Json(v) = &ins.args {
                    let sh = v
                        .first()
                        .map(|s| s.rsplit('/').next().unwrap_or(s).to_ascii_lowercase())
                        .unwrap_or_default();
                    state.posix_shell = matches!(
                        sh.as_str(),
                        "sh" | "bash" | "ash" | "dash" | "zsh" | "busybox"
                    );
                }
            }
            "COPY" | "ADD" => self.copy(ins, stage, state, earlier),
            "RUN" => self.run(ins, stage, state, earlier, runs),
            "ONBUILD" => {
                stage.spec.uncertain(
                    UncertaintyKind::UnsupportedSyntax,
                    format!("ONBUILD instruction is not modeled (line {})", ins.line),
                );
                self.whole_context(&mut stage.spec, "ONBUILD instruction");
            }
            _ => {}
        }
    }

    /// `--from=x`: a stage dep or an image.
    fn stage_ref(&self, from: &str, stage: &mut Stage, state: &State, earlier: &[Stage]) {
        let e = substitute(from, &state.vars, self.escape);
        let computed = !e.known();
        let f = e.text;
        // A computed reference that happens to read as an alias (an expansion
        // past the cap leaves its prefix) names no stage for certain.
        if !computed {
            let lower = f.to_ascii_lowercase();
            if let Some(j) = earlier
                .iter()
                .position(|s| s.alias.as_deref() == Some(lower.as_str()))
            {
                stage.deps.insert(j);
                return;
            }
            if let Ok(n) = f.parse::<usize>()
                && n < earlier.len()
            {
                stage.deps.insert(n);
                return;
            }
        } else {
            stage.deps.extend(0..earlier.len());
        }
        stage.spec.tool("docker", f);
    }

    /// Adds the memberships of the files the source `src` copies, minus
    /// `extra` excludes, drawn from the analysis's membership budget.
    ///
    /// Past [`MAX_MEMBERSHIP_BYTES`] the memberships cover the whole source and
    /// the task records that its `COPY` inputs are broader than the build's.
    fn memberships(&self, spec: &mut TaskSpec, src: Option<&str>, extra: &[String], reason: &str) {
        let mut budget = self.membership_bytes.get();
        let e = self
            .ig
            .memberships(self.ctx, src, extra, reason, &mut budget);
        self.membership_bytes.set(budget);
        spec.memberships.extend(e.memberships);
        if e.truncated {
            spec.uncertain(
                UncertaintyKind::PatternTooBroad,
                format!(
                    "`.dockerignore` expands past {MAX_MEMBERSHIP_BYTES} bytes of exclusions for \
                     this Dockerfile; `{reason}` covers the whole source, so files the build does \
                     not copy are inputs too"
                ),
            );
        }
    }

    fn whole_context(&self, spec: &mut TaskSpec, reason: &str) {
        self.memberships(spec, None, &[], reason);
    }

    fn copy(&self, ins: &Instruction, stage: &mut Stage, state: &mut State, earlier: &[Stage]) {
        let mut words = source_words(ins);
        if let Some(from) = ins.flag("from") {
            self.stage_ref(from, stage, state, earlier);
            return;
        }
        let Some(dest_raw) = words.pop() else {
            return;
        };
        let dest_e = substitute(&dest_raw, &state.vars, self.escape);
        let dest_known = dest_e.known();
        let dest_known_workdir = state.workdir_known || dest_e.text.starts_with('/');
        let dest_abs = if dest_known && dest_known_workdir {
            image_join(&state.workdir, &dest_e.text)
        } else {
            let why = if dest_known {
                "an unknown WORKDIR".to_string()
            } else {
                unknown_reason(&dest_e)
            };
            stage.spec.uncertain(
                UncertaintyKind::ComputedSpecifier,
                format!(
                    "{} destination `{dest_raw}` uses {why} (line {})",
                    ins.keyword, ins.line
                ),
            );
            UNKNOWN_IMAGE.to_string()
        };
        let dest = dest_e.text;
        let mut excludes = Vec::new();
        for pattern in ins.flags_named("exclude") {
            let e = substitute(pattern, &state.vars, self.escape);
            if e.known() {
                excludes.push(e.text);
            } else {
                // An exclusion taken from partial text could match anything:
                // drop it and keep the whole source.
                stage.spec.uncertain(
                    UncertaintyKind::ComputedSpecifier,
                    format!(
                        "{} exclusion `{pattern}` uses {} (line {})",
                        ins.keyword,
                        unknown_reason(&e),
                        ins.line
                    ),
                );
            }
        }
        let many = words.len() > 1;
        for raw in &words {
            let e = substitute(raw, &state.vars, self.escape);
            if !e.known() {
                stage.spec.uncertain(
                    UncertaintyKind::ComputedSpecifier,
                    format!(
                        "{} source `{raw}` uses {} (line {})",
                        ins.keyword,
                        unknown_reason(&e),
                        ins.line
                    ),
                );
                self.whole_context(&mut stage.spec, "computed COPY source");
                continue;
            }
            let s = e.text;
            if is_url(&s) || (ins.keyword == "ADD" && s.ends_with(".git") && s.contains(':')) {
                stage.spec.tool("url", s);
                continue;
            }
            let c = clean(&s);
            let reason = format!("{} {}", ins.keyword, if c.is_empty() { "." } else { &c });
            if c.is_empty() {
                self.memberships(&mut stage.spec, None, &excludes, &reason);
                state
                    .mounts
                    .push((dest_abs.clone(), self.ctx.to_path_buf()));
                continue;
            }
            // `{c,c/**}` covers a file or a directory source without a filesystem check (a
            // probe during discovery would be shared by every task of the package).
            self.memberships(&mut stage.spec, Some(&c), &excludes, &reason);
            let path = fsx::join(self.ctx, &c);
            let last = c.rsplit('/').next().unwrap_or(&c);
            if crate::glob::is_glob(&c) {
                if dest.ends_with('/') || many {
                    let (prefix, _) = crate::glob::split_static_prefix(&c);
                    state
                        .mounts
                        .push((dest_abs.clone(), fsx::join(self.ctx, prefix)));
                }
            } else if !last.contains('.') && !many {
                // Probably a directory: its contents go to `dest`.
                state.mounts.push((dest_abs.clone(), path));
            } else if dest.ends_with('/') || many {
                if let Some(parent) = path.parent() {
                    state.mounts.push((dest_abs.clone(), parent.to_path_buf()));
                }
            } else if let (Some(ip), Some(rp)) = (dest_abs.rsplit_once('/'), path.parent()) {
                // `COPY package.json /app/package.json`: the directory maps too.
                let ip = if ip.0.is_empty() { "/" } else { ip.0 };
                state.mounts.push((ip.to_string(), rp.to_path_buf()));
            }
        }
    }

    fn run(
        &self,
        ins: &Instruction,
        stage: &mut Stage,
        state: &State,
        earlier: &[Stage],
        runs: &mut Vec<RunReport>,
    ) {
        let mut mounts = state.mounts.clone();
        for m in ins.flags_named("mount") {
            let kv: BTreeMap<&str, &str> = m
                .split(',')
                .map(|p| p.split_once('=').unwrap_or((p, "")))
                .collect();
            let ty = kv.get("type").copied().unwrap_or("bind");
            if ty != "bind" {
                continue;
            }
            let target = kv
                .get("target")
                .or_else(|| kv.get("dst"))
                .or_else(|| kv.get("destination"))
                .copied()
                .unwrap_or("");
            if let Some(from) = kv.get("from") {
                self.stage_ref(from, stage, state, earlier);
                continue;
            }
            let src = kv
                .get("source")
                .or_else(|| kv.get("src"))
                .copied()
                .unwrap_or(".");
            let e = substitute(src, &state.vars, self.escape);
            if !e.known() {
                stage.spec.uncertain(
                    UncertaintyKind::ComputedSpecifier,
                    format!("RUN --mount source `{}` (line {})", e.text, ins.line),
                );
                self.whole_context(&mut stage.spec, "computed RUN --mount source");
                continue;
            }
            let c = clean(&e.text);
            let path = fsx::join(self.ctx, &c);
            let reason = format!("RUN --mount {}", if c.is_empty() { "." } else { &c });
            self.memberships(
                &mut stage.spec,
                (!c.is_empty()).then_some(c.as_str()),
                &[],
                &reason,
            );
            if !target.is_empty() {
                mounts.push((image_join(&state.workdir, target), path));
            }
        }
        if !state.posix_shell {
            return;
        }
        let script = match &ins.args {
            DArgs::Json(v) => v
                .iter()
                .map(|w| shell_quote(w))
                .collect::<Vec<_>>()
                .join(" "),
            DArgs::Shell(s) if s.trim().starts_with("<<") && !ins.heredocs.is_empty() => {
                let body = &ins.heredocs[0].body;
                if let Some(first) = body.lines().next()
                    && first.starts_with("#!")
                    && !["sh", "bash", "ash", "dash"]
                        .iter()
                        .any(|s| first.ends_with(s))
                {
                    return;
                }
                body.clone()
            }
            DArgs::Shell(s) => s.clone(),
        };
        if !state.workdir_known {
            stage.spec.uncertain(
                UncertaintyKind::ComputedSpecifier,
                format!("RUN in an unknown WORKDIR (line {})", ins.line),
            );
            self.whole_context(&mut stage.spec, "RUN in an unknown WORKDIR");
        }
        let repo_cwd = state
            .workdir_known
            .then(|| map_image_path(&mounts, &state.workdir))
            .flatten();
        let cwd = repo_cwd.clone().unwrap_or_else(|| self.ctx.to_path_buf());
        let env: BTreeMap<String, String> = state
            .vars
            .iter()
            .filter_map(|(k, v)| v.known().map(|v| (k.clone(), v.to_owned())))
            .collect();
        let mut parsed = crate::shell::parse(&script, &cwd, &env);
        for cmd in &mut parsed.commands {
            cmd.repo_root = Some(self.ws.root.clone());
        }
        let Some(pkg) = self
            .ws
            .package_of(&cwd)
            .or_else(|| self.ws.packages.first())
        else {
            stage.spec.uncertainties.extend(parsed.uncertainties);
            return;
        };
        if !parsed.uncertainties.is_empty() {
            stage
                .spec
                .membership(pkg.dir.clone(), "**", "unsupported shell syntax");
        }
        stage.spec.uncertainties.extend(parsed.uncertainties);
        let scripts: Vec<String> =
            crate::sources::read_json(self.fs, &pkg.dir.join("package.json"))
                .and_then(|m| {
                    m.get("scripts")
                        .and_then(|s| s.as_object())
                        .map(|o| o.keys().cloned().collect())
                })
                .unwrap_or_default();
        for cmd in &parsed.commands {
            let mut scratch = TaskSpec::default();
            let rcx = RecognizeCx {
                repo_root: &self.ws.root,
                package_root: &pkg.dir,
                env: &env,
                task_name: None,
                scripts: &scripts,
                depth: 0,
                budget: &Budget::default(),
                fs: self.fs,
            };
            // Only task deps and toolchain names are kept, which no listing decides.
            let rep = turborepo_trace_core::record::pause_listings(|| {
                registry().recognize(cmd, &rcx, &mut scratch)
            });
            runs.push(RunReport {
                stage: stage.index,
                report: rep,
            });
            for d in scratch.task_deps {
                let target = match d.target {
                    TaskRef::Local { name } if repo_cwd.is_some() => TaskRef::Package {
                        package: pkg.rel.clone(),
                        name,
                    },
                    TaskRef::Upstream { name } if repo_cwd.is_some() => TaskRef::All { name },
                    TaskRef::Local { .. } | TaskRef::Upstream { .. } => continue,
                    t => t,
                };
                stage.spec.dep(target, format!("RUN: {}", d.reason));
            }
            // An unknown container program (`pip`, `apt-get`) does not run a
            // repository task; its effects stay inside the image. Shell issues and
            // computed task references can lose a task edge, so they keep the
            // package-level fallback. A nested `docker build` / `docker compose`
            // reads the repository: its `UnknownCommand` (a cycle or a nesting
            // budget) and the context membership stay.
            let dockerish = cmd.program_name().is_some_and(|n| {
                matches!(
                    n,
                    "docker"
                        | "podman"
                        | "nerdctl"
                        | "docker-compose"
                        | "podman-compose"
                        | "buildah"
                )
            });
            let task_uncertainties: Vec<_> = scratch
                .uncertainties
                .into_iter()
                .filter(|u| dockerish || u.kind != UncertaintyKind::UnknownCommand)
                .collect();
            if !task_uncertainties.is_empty() {
                stage.spec.uncertainties.extend(task_uncertainties);
                stage.spec.memberships.extend(scratch.memberships);
            }
            stage.spec.toolchain.extend(scratch.toolchain);
        }
    }
}

/// `"word"` quoted for the shell parser.
fn shell_quote(w: &str) -> String {
    if !w.is_empty()
        && w.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@%+,".contains(&b))
    {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', "'\\''"))
    }
}

/// A destination that is not known maps to no image path.
const UNKNOWN_IMAGE: &str = "\0unknown-image-destination";

/// Joins an image path (POSIX) and normalizes it.
fn image_join(base: &str, p: &str) -> String {
    let full = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("{}/{p}", base.trim_end_matches('/'))
    };
    let c = clean(&full);
    format!("/{c}")
}

/// The repo directory an image directory came from (the longest mapped prefix).
fn map_image_path(mounts: &[(String, PathBuf)], dir: &str) -> Option<PathBuf> {
    let dir = image_join("/", dir);
    let mut best: Option<(usize, PathBuf)> = None;
    for (img, repo) in mounts {
        if img == UNKNOWN_IMAGE {
            continue;
        }
        let img = image_join("/", img);
        let rest = if img == "/" {
            Some(dir.trim_start_matches('/'))
        } else if dir == img {
            Some("")
        } else {
            dir.strip_prefix(&format!("{img}/"))
        };
        if let Some(rest) = rest
            && best.as_ref().is_none_or(|(l, _)| img.len() >= *l)
        {
            best = Some((
                img.len(),
                if rest.is_empty() {
                    repo.clone()
                } else {
                    fsx::join(repo, rest)
                },
            ));
        }
    }
    best.map(|(_, p)| p)
}

impl Analysis {
    /// The stage for `target` (a stage name or index), else the final stage.
    pub fn stage_index(&self, target: Option<&str>) -> Option<usize> {
        match target {
            None => self.stages.len().checked_sub(1),
            Some(t) => {
                let t = t.to_ascii_lowercase();
                self.stages
                    .iter()
                    .position(|s| s.alias.as_deref() == Some(t.as_str()))
                    .or_else(|| t.parse::<usize>().ok().filter(|&n| n < self.stages.len()))
            }
        }
    }

    /// Stage `idx` and the stages it depends on, transitively.
    pub fn closure(&self, idx: usize) -> Vec<usize> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![idx];
        while let Some(i) = todo.pop() {
            if i < self.stages.len() && seen.insert(i) {
                todo.extend(self.stages[i].deps.iter().copied());
            }
        }
        seen.into_iter().collect()
    }

    /// The union of stage `idx`'s spec and its dependencies' (for builds whose
    /// context differs from the standalone task's), plus the Dockerfile and
    /// ignore files as configs.
    pub fn closure_spec(&self, idx: usize) -> TaskSpec {
        let mut spec = TaskSpec::default();
        for i in self.closure(idx) {
            spec.merge(self.stages[i].spec.clone());
        }
        self.add_configs(&mut spec);
        spec
    }

    /// The Dockerfile (unless inline) and ignore files as configs; the fallback
    /// membership when uncertain.
    pub fn add_configs(&self, spec: &mut TaskSpec) {
        spec.config(self.dockerfile.clone());
        for f in &self.ignore_files {
            spec.config(f.clone());
        }
        if !spec.uncertainties.is_empty() {
            spec.membership(
                self.context.clone(),
                "**",
                "Dockerfile not fully understood",
            );
        }
    }

    /// The tasks of this Dockerfile: one per stage and one for the file.
    pub fn tasks(&self, ws: &Workspace) -> Vec<DiscoveredTask> {
        let rel = ws.rel(&self.dockerfile);
        let dir = self
            .dockerfile
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let fname = self
            .dockerfile
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut out = Vec::new();
        for s in &self.stages {
            let id = s.id();
            let mut d = DiscoveredTask::new(
                TaskId::docker(rel.clone(), Some(id.clone())),
                id.clone(),
                dir.clone(),
            );
            d.files.push(self.dockerfile.clone());
            d.spec = s.spec.clone();
            for &j in &s.deps {
                d.spec.dep(
                    TaskRef::Id {
                        id: TaskId::docker(rel.clone(), Some(self.stages[j].id())),
                    },
                    "docker stage",
                );
            }
            self.add_configs(&mut d.spec);
            out.push(d);
        }
        let mut d = DiscoveredTask::new(TaskId::docker(rel.clone(), None), fname, dir);
        d.files.push(self.dockerfile.clone());
        match self.stages.last() {
            Some(last) => d.spec.dep(
                TaskRef::Id {
                    id: TaskId::docker(rel, Some(last.id())),
                },
                "final stage",
            ),
            None => d.spec.uncertain(
                UncertaintyKind::ParseIncomplete,
                "Dockerfile without a FROM instruction",
            ),
        }
        self.add_configs(&mut d.spec);
        out.push(d);
        out
    }
}

/// Dockerfiles and compose files.
pub struct DockerSource;

impl TaskSource for DockerSource {
    fn id(&self) -> &'static str {
        "docker"
    }

    fn ci_side_effects(&self) -> bool {
        // Images, not repository files.
        true
    }

    fn config_file_names(&self) -> &'static [&'static str] {
        &[
            "Dockerfile",
            ".dockerignore",
            "compose.yaml",
            "compose.yml",
            "docker-compose.yaml",
            "docker-compose.yml",
        ]
    }

    fn discover(&self, cx: &SourceCx<'_>) -> Vec<DiscoveredTask> {
        let ws = cx.workspace;
        let mut out = Vec::new();
        let files = crate::sources::make::find_quietly(
            cx,
            MAX_DEPTH,
            &|n| is_dockerfile_name(n) || is_compose_name(n),
            DISCOVERY_LISTING,
        );
        for f in files {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_compose_name(name) {
                out.extend(compose::tasks(cx.fs, ws, &f));
            } else {
                let a = analyze(cx.fs, ws, &f, None, None, &BuildVars::new());
                out.extend(a.tasks(ws));
            }
        }
        out
    }
}

/// `docker build`, `docker buildx build`, `docker image build`, `podman build`,
/// `buildah bud`, `docker compose build|up|run`, `docker-compose …`, `docker
/// run -v`.
pub struct DockerBuild;

const BUILD_VALUE_OPTS: &[&str] = &[
    "-f",
    "--file",
    "-t",
    "--tag",
    "--target",
    "--build-arg",
    "--platform",
    "--cache-from",
    "--cache-to",
    "-o",
    "--output",
    "--secret",
    "--ssh",
    "--label",
    "--network",
    "--progress",
    "--iidfile",
    "--metadata-file",
    "--build-context",
    "--add-host",
    "--shm-size",
    "--ulimit",
    "--builder",
    "--allow",
    "--attest",
    "--annotation",
    "--cgroup-parent",
    "--isolation",
    "-m",
    "--memory",
    "--memory-swap",
    "--cpu-shares",
    "--cpuset-cpus",
    "--cpu-period",
    "--cpu-quota",
    "--security-opt",
    "--call",
    "--policy",
    "--format",
    "--authfile",
    "--creds",
    "--layers",
    "--jobs",
    "--env",
    "-e",
];

/// Global options of the `docker` CLI that take a value.
const GLOBAL_VALUE_OPTS: &[&str] = &[
    "--context",
    "-c",
    "-H",
    "--host",
    "--config",
    "--log-level",
    "-l",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];

impl Recognizer for DockerBuild {
    fn id(&self) -> &'static str {
        "docker"
    }

    fn programs(&self) -> &'static [&'static str] {
        &[
            "docker",
            "podman",
            "nerdctl",
            "docker-compose",
            "podman-compose",
            "buildah",
        ]
    }

    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        let prog = cmd.program_name().unwrap_or("docker").to_string();
        out.tool(
            "system",
            if prog == "docker-compose" {
                "docker"
            } else {
                prog.as_str()
            },
        );
        let words: Vec<&str> = cmd.args().collect();
        if prog == "docker-compose" || prog == "podman-compose" {
            return compose_command(cmd, 0, cx, out);
        }
        // Skip global options.
        let mut i = 0;
        while let Some(w) = words.get(i) {
            if GLOBAL_VALUE_OPTS.contains(w) {
                i += 2;
            } else if w.starts_with('-') {
                i += 1;
            } else {
                break;
            }
        }
        let sub = words.get(i).copied().unwrap_or("");
        let sub2 = words.get(i + 1).copied().unwrap_or("");
        match (prog.as_str(), sub, sub2) {
            ("buildah", "bud" | "build", _) | (_, "build", _) => build_command(cmd, i + 1, cx, out),
            (_, "buildx" | "builder" | "image", "build" | "b") => {
                build_command(cmd, i + 2, cx, out)
            }
            (_, "buildx", "bake") => {
                out.uncertain(UncertaintyKind::UnknownCommand, "docker buildx bake");
                cx.whole_package(out, "docker buildx bake");
                Recognition::Partial
            }
            (_, "compose", _) => compose_command(cmd, i + 1, cx, out),
            (_, "run" | "create", _) => run_command(cmd, i + 1, cx, out),
            _ => Recognition::Ignored,
        }
    }
}

/// Parses `--build-arg K=V` / `--build-arg K` into build vars.
fn build_args(vals: &[&str], env: &BTreeMap<String, String>) -> BuildVars {
    let mut out = BuildVars::new();
    for v in vals {
        match v.split_once('=') {
            Some((k, v)) => out.insert(k.to_string(), dockerfile::VarValue::Known(v.to_string())),
            None => out.insert(
                v.to_string(),
                env.get(*v).map_or(dockerfile::VarValue::Unset, |s| {
                    dockerfile::VarValue::Known(s.clone())
                }),
            ),
        };
    }
    out
}

/// A nested build that reentered an analysis already on the stack, or spent the
/// nesting budget. The context is a membership, so files the build might copy
/// stay inputs.
fn docker_cycle(out: &mut TaskSpec, file: &Path, ctx: &Path, a: &Analysis) -> Recognition {
    let why = a
        .stages
        .first()
        .and_then(|s| s.spec.uncertainties.first())
        .map(|u| u.detail.clone())
        .unwrap_or_else(|| "docker build reentered an analysis already in progress".into());
    out.config(file.to_path_buf());
    out.uncertain(UncertaintyKind::UnknownCommand, why.clone());
    out.membership(ctx, "**", why);
    Recognition::Partial
}

fn build_command(
    cmd: &Command,
    skip: usize,
    cx: &RecognizeCx<'_>,
    out: &mut TaskSpec,
) -> Recognition {
    let args: Vec<Arg<'_>> = Args::new(cmd, skip, BUILD_VALUE_OPTS).collect_all();
    let pos = positionals(&args);
    let Some(ctx_arg) = pos.first().copied() else {
        out.uncertain(
            UncertaintyKind::UnknownCommand,
            "docker build without a context",
        );
        cx.whole_package(out, "docker build without a context");
        return Recognition::Partial;
    };
    if ctx_arg == "-" || is_url(ctx_arg) {
        if is_url(ctx_arg) {
            out.tool("url", ctx_arg);
            return Recognition::Full;
        }
        out.uncertain(UncertaintyKind::UnknownCommand, "docker build from stdin");
        cx.whole_package(out, "docker build from stdin");
        return Recognition::Partial;
    }
    let ctx = cmd.path(ctx_arg);
    let file = match opt(&args, &["-f", "--file"]) {
        Some("-") => {
            out.uncertain(UncertaintyKind::UnknownCommand, "docker build -f - (stdin)");
            out.membership(ctx, "**", "docker build context");
            return Recognition::Partial;
        }
        Some(f) => cmd.path(f),
        None => ctx.join("Dockerfile"),
    };
    let target = opt(&args, &["--target"]);
    let bargs = build_args(&opts(&args, &["--build-arg"]), cx.env);
    for o in opts(&args, &["-o", "--output"]) {
        // `type=local,dest=out` or a plain path.
        let dest = o
            .split(',')
            .find_map(|p| p.strip_prefix("dest=").or_else(|| p.strip_prefix("dst=")))
            .or_else(|| (!o.contains('=') && o != "-").then_some(o));
        // `-o <dir>` exports the build result as real files that tests may load
        // (`require('../build/artifacts/out.js')`), so they link like any build
        // artifact. Inside CI tasks (`gha:`, `docker:` sources) every output is
        // reclassified as a side effect anyway (`analyze_package`).
        if let Some(d) = dest {
            out.output_of_kind(cmd.path(d), OutputKind::Artifact);
        }
    }
    for f in opts(&args, &["--iidfile", "--metadata-file"]) {
        out.output_of_kind(cmd.path(f), OutputKind::CiSideEffect);
    }
    for bc in opts(&args, &["--build-context"]) {
        if let Some((_, v)) = bc.split_once('=')
            && !v.contains("://")
            && !v.starts_with("docker-image:")
            && !v.starts_with("target:")
        {
            out.membership(cmd.path(v), "**", "docker --build-context");
        }
    }
    if !cx.fs.is_file(&file) {
        out.input(file.clone());
        out.uncertain(
            UncertaintyKind::UnresolvedSpecifier,
            format!(
                "missing Dockerfile {}",
                crate::sources::make::rel_of(cx.repo_root, &file)
            ),
        );
        out.membership(ctx, "**", "docker build context");
        return Recognition::Partial;
    }
    let ws = workspace_for(cx);
    let inferred = analyze(cx.fs, &ws, &file, None, None, &BuildVars::new());
    if inferred.stopped {
        return docker_cycle(out, &file, &ctx, &inferred);
    }
    // The standalone `docker:` task describes this build only for the same context
    // and no build args.
    let same = inferred.context == fsx::normalize(&ctx) && bargs.is_empty();
    let a = if same {
        inferred
    } else {
        analyze(cx.fs, &ws, &file, None, Some(&ctx), &bargs)
    };
    if a.stopped {
        return docker_cycle(out, &file, &ctx, &a);
    };
    let Some(idx) = a.stage_index(target) else {
        out.config(file.clone());
        out.uncertain(
            UncertaintyKind::UnresolvedSpecifier,
            format!("docker build --target {} not found", target.unwrap_or("")),
        );
        out.membership(&a.context, "**", "docker build context");
        return Recognition::Partial;
    };
    if same && discoverable(cx.repo_root, &file, is_dockerfile_name) {
        let rel = crate::sources::make::rel_of(cx.repo_root, &file);
        let id = match target {
            Some(_) => TaskId::docker(rel, Some(a.stages[idx].id())),
            None => TaskId::docker(rel, None),
        };
        out.dep(TaskRef::Id { id }, "docker build");
        out.config(file);
        // A linked file can still be mid-cycle (`A` builds `B` builds `A`). The
        // dep does not carry that stop, so the caller keeps the uncertainty and
        // the whole context.
        if let Some(why) = a.stages.iter().find_map(|s| {
            s.spec.uncertainties.iter().find_map(|u| {
                (u.detail.contains("reentered") || u.detail.contains("nesting budget"))
                    .then(|| u.detail.clone())
            })
        }) {
            out.uncertain(UncertaintyKind::UnknownCommand, why.clone());
            out.membership(&ctx, "**", why);
            return Recognition::Partial;
        }
        Recognition::Full
    } else {
        // A different context or build args: the standalone task does not describe this
        // build, so its analysis is inlined.
        let spec = a.closure_spec(idx);
        let uncertain = !spec.uncertainties.is_empty();
        out.merge(spec);
        if uncertain {
            Recognition::Partial
        } else {
            Recognition::Full
        }
    }
}

/// The workspace for analysis inside a recognizer (`RUN` deps resolve by
/// package directory): the JS workspace packages plus the current package.
///
/// Discovery re-reads every manifest, so inside a shared dir cache the result
/// is memoized per cache and package root (one docker build after another in a
/// large repo), and what discovery observed is replayed into the caller's
/// recording frame on every use.
fn workspace_for(cx: &RecognizeCx<'_>) -> std::sync::Arc<Workspace> {
    use std::sync::{Arc, OnceLock};

    use crate::recognizers::bins::RecMemo;
    static D: OnceLock<RecMemo<PathBuf, Arc<Workspace>>> = OnceLock::new();
    static M: OnceLock<RecMemo<(PathBuf, PathBuf), Arc<Workspace>>> = OnceLock::new();
    let discovered = D
        .get_or_init(RecMemo::new)
        .get_or(cx.fs, cx.repo_root.to_path_buf(), || {
            Arc::new(Workspace::discover_with_fs(cx.fs, cx.repo_root))
        });
    let rel =
        crate::sources::norm_rel(&crate::sources::make::rel_of(cx.repo_root, cx.package_root));
    if discovered.packages.iter().any(|p| p.rel == rel) {
        // Adding a package that is already there rebuilds the same workspace from the
        // same manifests (whose reads discovery recorded).
        return discovered;
    }
    M.get_or_init(RecMemo::new).get_or(
        cx.fs,
        (cx.repo_root.to_path_buf(), cx.package_root.to_path_buf()),
        || {
            let mut rels: Vec<String> = discovered.packages.iter().map(|p| p.rel.clone()).collect();
            rels.push(rel);
            Arc::new(Workspace::from_roots_with_fs(cx.fs, cx.repo_root, rels))
        },
    )
}

fn compose_command(
    cmd: &Command,
    skip: usize,
    cx: &RecognizeCx<'_>,
    out: &mut TaskSpec,
) -> Recognition {
    let args: Vec<Arg<'_>> = Args::new(
        cmd,
        skip,
        &[
            "-f",
            "--file",
            "-p",
            "--project-name",
            "--project-directory",
            "--profile",
            "--env-file",
            "--ansi",
            "--parallel",
            "--progress",
        ],
    )
    .collect_all();
    // Global options come before the subcommand.
    let pos = positionals(&args);
    let Some(sub) = pos.first().copied() else {
        return Recognition::Ignored;
    };
    let builds = match sub {
        "build" => true,
        // `up --no-build` still starts the services, from the images an earlier build made.
        "up" => true,
        "run" | "create" => !args.iter().any(|a| matches!(a, Arg::Opt("--no-build", _))),
        _ => false,
    };
    if !builds {
        return Recognition::Ignored;
    }
    let starts = sub == "up"
        && !args.iter().any(|a| {
            matches!(
                a,
                Arg::Opt(
                    "--exit-code-from"
                        | "--abort-on-container-exit"
                        | "--abort-on-container-failure",
                    _
                )
            )
        });
    let dir = match opt(&args, &["--project-directory"]) {
        Some(d) => cmd.path(d),
        None => cmd.cwd.clone(),
    };
    for e in opts(&args, &["--env-file"]) {
        out.config(cmd.path(e));
    }
    // Without `-f`, `COMPOSE_FILE` names the files (a `VAR=x` prefix, or the
    // environment of the task: a CI job's `env:`), separated by
    // `COMPOSE_PATH_SEPARATOR` (`:` by default).
    let env_of = |k: &str| -> Option<String> {
        cmd.assigns
            .iter()
            .rev()
            .find(|(n, w)| n == k && !w.dynamic)
            .map(|(_, w)| w.text.clone())
            .or_else(|| cx.env.get(k).cloned())
            .filter(|v| !v.is_empty() && !v.contains('$'))
    };
    let from_env: Vec<PathBuf> = env_of("COMPOSE_FILE")
        .map(|v| {
            let sep = env_of("COMPOSE_PATH_SEPARATOR").unwrap_or_else(|| ":".into());
            v.split(sep.as_str())
                .filter(|p| !p.is_empty())
                .map(|p| fsx::join(&dir, p))
                .collect()
        })
        .unwrap_or_default();
    let files: Vec<PathBuf> = {
        let f = opts(&args, &["-f", "--file"]);
        if f.is_empty() && !from_env.is_empty() {
            from_env
        } else if f.is_empty() {
            match cx.fs.first_existing(
                &dir,
                &[
                    "compose.yaml",
                    "compose.yml",
                    "docker-compose.yaml",
                    "docker-compose.yml",
                ],
            ) {
                Some(p) => vec![p],
                None => Vec::new(),
            }
        } else {
            f.iter().map(|x| cmd.path(x)).collect()
        }
    };
    if files.is_empty() {
        out.uncertain(
            UncertaintyKind::UnknownCommand,
            format!("docker compose {sub}: no compose file"),
        );
        cx.whole_package(out, "docker compose without a compose file");
        return Recognition::Partial;
    }
    // Services named after the subcommand (for build: every positional).
    let services: Vec<&str> = if sub == "build" {
        pos[1..].to_vec()
    } else {
        pos.get(1).copied().into_iter().collect()
    };
    let ws = workspace_for(cx);
    let mut partial = false;
    for f in &files {
        let rel = crate::sources::make::rel_of(cx.repo_root, f);
        out.config(f.clone());
        let tasks = compose::tasks(cx.fs, &ws, f);
        if !discoverable(cx.repo_root, f, is_compose_name) {
            // No `docker:` task for this file: inline the services' analysis.
            for t in tasks {
                let wanted = match &t.id {
                    Some(TaskId::Docker { stage: Some(s), .. }) => {
                        services.is_empty() || services.contains(&s.as_str())
                    }
                    _ => false,
                };
                if wanted {
                    let mut spec = t.spec;
                    spec.task_deps.retain(|d| {
                        !matches!(
                            &d.target,
                            TaskRef::Id {
                                id: TaskId::Docker { .. }
                            }
                        )
                    });
                    if !spec.uncertainties.is_empty() {
                        partial = true;
                    }
                    out.merge(spec);
                }
            }
            continue;
        }
        let have: BTreeSet<TaskId> = tasks.iter().filter_map(|t| t.id.clone()).collect();
        // `up` leaves the project running for the commands after it (the tests a job or
        // script runs next talk to it), unless it waits for a container to exit: then
        // the containers are the run itself.
        let file_id = TaskId::docker(rel.clone(), None);
        if starts && have.contains(&file_id) {
            out.starts_service(TaskRef::Id { id: file_id });
        }
        if services.is_empty() || files.len() > 1 {
            // Several files merge: link the whole files.
            let id = TaskId::docker(rel.clone(), None);
            if have.contains(&id) {
                out.dep(TaskRef::Id { id }, format!("docker compose {sub}"));
            }
            if files.len() > 1 && !services.is_empty() {
                partial = true;
            }
            continue;
        }
        for s in &services {
            let id = TaskId::docker(rel.clone(), Some(s.to_string()));
            if have.contains(&id) {
                out.dep(TaskRef::Id { id }, format!("docker compose {sub}"));
            }
        }
    }
    if partial {
        Recognition::Partial
    } else {
        Recognition::Full
    }
}

/// `docker run`: bind mounts of repo paths are read.
fn run_command(
    cmd: &Command,
    skip: usize,
    cx: &RecognizeCx<'_>,
    out: &mut TaskSpec,
) -> Recognition {
    let words: Vec<&str> = cmd.args().skip(skip).collect();
    let mut mounted = false;
    let mut partial = false;
    let mut i = 0;
    while i < words.len() {
        let w = words[i];
        i += 1;
        let val = if w == "-v" || w == "--volume" || w == "--mount" {
            let v = words.get(i).copied();
            i += 1;
            v
        } else if let Some(v) = w
            .strip_prefix("--volume=")
            .or_else(|| w.strip_prefix("--mount="))
        {
            Some(v)
        } else if !w.starts_with('-') {
            // The image: the rest is the container command.
            break;
        } else {
            None
        };
        let Some(v) = val else { continue };
        let host = if v.contains("type=") {
            v.split(',')
                .find_map(|p| p.strip_prefix("source=").or_else(|| p.strip_prefix("src=")))
        } else {
            v.split(':').next()
        };
        let Some(host) = host else { continue };
        if !(host.starts_with('.') || host.starts_with('/') || host.contains('$')) {
            // A named volume.
            continue;
        }
        mounted = true;
        if host.contains('$') || host.contains('`') {
            partial = true;
            out.uncertain(
                UncertaintyKind::ComputedSpecifier,
                format!("docker run -v {host}"),
            );
            cx.whole_package(out, "docker run bind mount");
            continue;
        }
        let p = cmd.path(host);
        if p.starts_with(cx.repo_root) {
            out.membership(p, "**", "docker run bind mount");
        }
    }
    match (mounted, partial) {
        (_, true) => Recognition::Partial,
        (true, false) => Recognition::Full,
        (false, _) => Recognition::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::{dockerfile::MAX_EXPANSION, *};

    #[test]
    fn names() {
        for n in [
            "Dockerfile",
            "Dockerfile.dev",
            "api.Dockerfile",
            "web.dockerfile",
            "dockerfile",
        ] {
            assert!(is_dockerfile_name(n), "{n}");
        }
        for n in [
            "Dockerfile.dockerignore",
            "Dockerfile.md",
            ".dockerfile",
            "Dockerfiles",
        ] {
            assert!(!is_dockerfile_name(n), "{n}");
        }
        for n in [
            "compose.yaml",
            "docker-compose.yml",
            "docker-compose.prod.yml",
            "compose.override.yaml",
        ] {
            assert!(is_compose_name(n), "{n}");
        }
        for n in ["test.docker-compose.yaml", "local.compose.yml"] {
            assert!(is_compose_name(n), "{n}");
        }
        for n in ["composer.json", "compose.json", "my-compose.yml"] {
            assert!(!is_compose_name(n), "{n}");
        }
    }

    #[test]
    fn image_paths() {
        assert_eq!(image_join("/app", "src"), "/app/src");
        assert_eq!(image_join("/app", "/x/../y/"), "/y");
        let m = vec![
            ("/app".to_string(), PathBuf::from("/repo")),
            ("/app/apps/web".to_string(), PathBuf::from("/repo/apps/web")),
        ];
        assert_eq!(
            map_image_path(&m, "/app/apps/web/src"),
            Some(PathBuf::from("/repo/apps/web/src"))
        );
        assert_eq!(
            map_image_path(&m, "/app/packages"),
            Some(PathBuf::from("/repo/packages"))
        );
        assert_eq!(map_image_path(&m, "/usr"), None);
    }

    #[test]
    fn a_small_task_variable_survives_a_full_value_budget() {
        let root =
            std::env::temp_dir().join(format!("turbo-docker-small-task-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let mut src = String::from("FROM alpine\nCOPY . /repo\nWORKDIR /repo\nENV BIG=x\n");
        for _ in 0..16 {
            src.push_str("ENV BIG=$BIG$BIG\n");
        }
        for i in 0..15 {
            src.push_str(&format!("ENV V{i}=$BIG\n"));
        }
        src.push_str("ENV TASK=build\nRUN pnpm run $TASK\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_small_task_variable_survives_a_full_small_pool() {
        let root =
            std::env::temp_dir().join(format!("turbo-docker-small-pool-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let pad = "y".repeat(1024);
        let mut src = format!("FROM alpine\nCOPY . /repo\nWORKDIR /repo\nENV PAD={pad}\n");
        for i in 0..63 {
            src.push_str(&format!("ENV V{i}=$PAD\n"));
        }
        src.push_str("ENV TASK=build\nRUN pnpm run $TASK\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_env_expanded_copy_source_infers_the_package_root() {
        let root =
            std::env::temp_dir().join(format!("turbo-docker-env-context-{}", std::process::id()));
        std::fs::create_dir_all(root.join("apps/web/src")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src =
            "FROM alpine\nENV SRC=src\nCOPY package.json /app/package.json\nCOPY $SRC /app/src\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert_eq!(
            infer_context(crate::test_fs(), &ws, &dockerfile, &df),
            root.join("apps/web")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_env_from_an_earlier_stage_does_not_change_context() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-stage-env-context-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web/src")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src = "FROM alpine AS unused\nENV SRC=apps/web/src\nFROM alpine\nENV \
                   SRC=${SRC:-src}\nCOPY package.json /app/package.json\nCOPY $SRC /app/src\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert_eq!(
            infer_context(crate::test_fs(), &ws, &dockerfile, &df),
            root.join("apps/web")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_global_arg_pool_does_not_discard_the_stage_task_name() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-global-small-pool-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let pad = "y".repeat(1024);
        let mut src = format!("ARG PAD={pad}\n");
        for i in 0..63 {
            src.push_str(&format!("ARG V{i}=$PAD\n"));
        }
        src.push_str(
            "FROM alpine\nCOPY . /repo\nWORKDIR /repo\nENV TASK=build\nRUN pnpm run $TASK\n",
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_inherited_stage_keeps_its_task_name_when_the_small_pool_is_full() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-inherited-small-pool-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let pad = "y".repeat(1024);
        let last = "z".repeat(1019);
        let mut src = format!(
            "FROM alpine AS base\nCOPY . /repo\nWORKDIR /repo\nENV TASK=build\nENV PAD={pad}\n"
        );
        for i in 0..63 {
            src.push_str(&format!("ENV V{i}=$PAD\n"));
        }
        src.push_str(&format!("ENV LAST={last}\nFROM base\nRUN pnpm run $TASK\n"));
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[1].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_derived_stage_inherits_its_base_environment_for_context() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-derived-env-context-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web/src")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src = "FROM alpine AS base\nENV SRC=src\nFROM base\nENV \
                   SRC=${SRC:-apps/web/src}\nCOPY package.json /app/package.json\nCOPY $SRC \
                   /app/src\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert_eq!(
            infer_context(crate::test_fs(), &ws, &dockerfile, &df),
            root.join("apps/web")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// A bare `ARG` in a derived stage keeps the value inherited from its base
    /// stage instead of resetting it to unset, so context inference selects
    /// `apps/web` and keeps its `config.json` as a build input.
    #[test]
    fn a_derived_stage_bare_arg_preserves_the_inherited_value_for_context() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-derived-bare-arg-context-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web/client")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/config.json"), "{}").unwrap();
        std::fs::write(root.join("config.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src = "FROM alpine AS base\nARG SRC=client\nFROM base\nARG SRC\nCOPY config.json \
                   /app/config.json\nCOPY ${SRC:-src} /app/src\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert_eq!(
            local_sources(&df),
            vec!["config.json".to_string(), "client".to_string()]
        );
        assert_eq!(
            infer_context(crate::test_fs(), &ws, &dockerfile, &df),
            root.join("apps/web")
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            Some(src),
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root.join("apps/web"));
        let memberships = &a.stages[1].spec.memberships;
        assert!(
            memberships
                .iter()
                .any(|m| m.pattern == "{config.json,config.json/**}"),
            "{memberships:?}"
        );
        assert!(
            memberships
                .iter()
                .any(|m| m.pattern == "{client,client/**}"),
            "{memberships:?}"
        );
        assert!(
            memberships.iter().all(|m| !m.pattern.contains("src")),
            "{memberships:?}"
        );
        assert!(
            a.stages[1].spec.uncertainties.is_empty(),
            "{:?}",
            a.stages[1].spec.uncertainties
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// A bare `ARG` in a derived stage keeps the inherited stage value during
    /// full analysis; an explicit default still overrides it.
    #[test]
    fn a_derived_stage_bare_arg_preserves_the_inherited_stage_value() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let src = "FROM alpine AS base\nARG SRC=client\nFROM base\nARG SRC\nCOPY ${SRC:-src} \
                   /out\nFROM base\nARG SRC=other\nCOPY ${SRC:-src} /other\n";
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        assert!(
            a.stages[1].spec.uncertainties.is_empty(),
            "{:?}",
            a.stages[1].spec.uncertainties
        );
        assert!(
            a.stages[1]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "{client,client/**}"),
            "{:?}",
            a.stages[1].spec.memberships
        );
        assert!(
            a.stages[1]
                .spec
                .memberships
                .iter()
                .all(|m| m.pattern != "{src,src/**}"),
            "{:?}",
            a.stages[1].spec.memberships
        );
        assert!(
            a.stages[2]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "{other,other/**}"),
            "{:?}",
            a.stages[2].spec.memberships
        );
    }

    /// Every binding in one `ENV` instruction expands against the environment
    /// before the instruction, so `KEEP=$SRC` keeps the previous `SRC` value
    /// and context inference selects `apps/web`.
    #[test]
    fn multiple_env_bindings_expand_against_the_previous_environment_for_context() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-env-previous-context-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web/client")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/config.json"), "{}").unwrap();
        std::fs::write(root.join("config.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src = "FROM alpine\nENV SRC=client\nENV SRC=src KEEP=$SRC\nCOPY config.json \
                   /out/config.json\nCOPY $KEEP /out/src\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert_eq!(
            local_sources(&df),
            vec!["config.json".to_string(), "client".to_string()]
        );
        assert_eq!(
            infer_context(crate::test_fs(), &ws, &dockerfile, &df),
            root.join("apps/web")
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            Some(src),
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root.join("apps/web"));
        let memberships = &a.stages[0].spec.memberships;
        assert!(
            memberships
                .iter()
                .any(|m| m.pattern == "{config.json,config.json/**}"),
            "{memberships:?}"
        );
        assert!(
            memberships
                .iter()
                .any(|m| m.pattern == "{client,client/**}"),
            "{memberships:?}"
        );
        assert!(
            memberships.iter().all(|m| !m.pattern.contains("src")),
            "{memberships:?}"
        );
        assert!(
            a.stages[0].spec.uncertainties.is_empty(),
            "{:?}",
            a.stages[0].spec.uncertainties
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// One `ENV` instruction expands all of its bindings against the previous
    /// environment before applying any: an existing value is read, and a later
    /// binding does not see one created earlier in the same instruction.
    #[test]
    fn multiple_env_bindings_expand_against_the_previous_environment_for_stage_values() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let src = "FROM alpine\nENV A=old\nENV A=new B=$A C=${B:-fallback}\nCOPY $A /a\nCOPY $B \
                   /b\nCOPY $C /c\n";
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let memberships = &a.stages[0].spec.memberships;
        assert!(
            memberships.iter().any(|m| m.pattern == "{new,new/**}"),
            "{memberships:?}"
        );
        assert!(
            memberships.iter().any(|m| m.pattern == "{old,old/**}"),
            "{memberships:?}"
        );
        assert!(
            memberships
                .iter()
                .any(|m| m.pattern == "{fallback,fallback/**}"),
            "{memberships:?}"
        );
        assert!(
            a.stages[0].spec.uncertainties.is_empty(),
            "{:?}",
            a.stages[0].spec.uncertainties
        );
    }

    #[test]
    fn a_small_task_variable_survives_a_completed_stage_holding_the_pool() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-small-pool-stage-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let pad = "y".repeat(1024);
        let mut src = format!("FROM alpine AS unused\nENV PAD={pad}\n");
        for i in 0..63 {
            src.push_str(&format!("ENV V{i}=$PAD\n"));
        }
        src.push_str(
            "FROM alpine\nCOPY . /repo\nWORKDIR /repo\nENV TASK=build\nRUN pnpm run $TASK\n",
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[1].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_overflowing_copy_source_infers_the_repository_root() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-overflow-context-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web/docker")).unwrap();
        std::fs::create_dir_all(root.join("packages/shared")).unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let mut src = String::from("ARG P=");
        for _ in 0..256 {
            src.push_str("./");
        }
        src.push_str("\nFROM alpine\nCOPY ");
        for _ in 0..129 {
            src.push_str("${P}");
        }
        src.push_str("packages/shared /app/shared\n");
        let df = dockerfile::parse(&src);
        let dockerfile = root.join("apps/web/docker/Dockerfile");
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::remove_dir_all(&root).ok();
    }

    /// `ENV A=$A$A` copies the previous value, so a short Dockerfile doubles it
    /// again on every line: an assignment past what build variables may hold is
    /// kept unknown instead of materialized.
    #[test]
    fn sequential_env_doubling_stops_at_the_value_budget() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let analyze_src = |src: &str| {
            analyze(
                crate::test_fs(),
                &ws,
                Path::new("/nonexistent-docker/Dockerfile"),
                Some(src),
                Some(Path::new("/nonexistent-docker")),
                &BuildVars::new(),
            )
        };
        let doubling = |var: &str, times: usize| {
            let mut s = format!("ENV {var}=x\n");
            for _ in 0..times {
                s.push_str(&format!("ENV {var}=${var}${var}\n"));
            }
            s
        };
        let details = |src: &str| -> Vec<String> {
            analyze_src(src).stages[0]
                .spec
                .uncertainties
                .iter()
                .map(|u| u.detail.chars().take(48).collect())
                .collect()
        };
        let src = format!("FROM alpine\n{}COPY $A ./dst\n", doubling("A", 3));
        let found = details(&src);
        assert!(found.is_empty(), "{found:?}");
        let src = format!("FROM alpine\n{}COPY $A ./dst\n", doubling("A", 24));
        let found = details(&src);
        assert!(
            found
                .iter()
                .any(|d| d.starts_with("COPY source `$A` uses unknown A")),
            "{found:?}"
        );
    }

    /// The budget is the analysis's: values that each stay under the cap still
    /// add up, and the ones past it are held unknown.
    #[test]
    fn the_value_budget_is_shared_by_the_variables() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut src = String::from("FROM alpine\n");
        // 15 doublings reach 32 KiB: 40 of them pass the megabyte budget.
        for i in 0..40 {
            src.push_str(&format!("ENV V{i}=x\n"));
            for _ in 0..15 {
                src.push_str(&format!("ENV V{i}=$V{i}$V{i}\n"));
            }
        }
        src.push_str("COPY $V0 ./dst\nCOPY $V39 ./dst\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<String> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.chars().take(48).collect())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("COPY source `$V39` uses unknown V39")),
            "{details:?}"
        );
        assert!(
            !details.iter().any(|d| d.starts_with("COPY source `$V0`")),
            "{details:?}"
        );
    }

    /// A genuinely unknown value stays unknown through `${A:+x}`: the
    /// instruction may read either branch, so the whole context is kept.
    #[test]
    fn a_dropped_value_is_unknown_in_a_modifier() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut src = String::from("FROM alpine\nENV A=$MISSING\n");
        src.push_str("COPY ${A:+src}/file /out\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<String> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.chars().take(64).collect())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("COPY source `${A:+src}/file` uses unknown A")),
            "{details:?}"
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**"),
            "{:?}",
            a.stages[0].spec.memberships
        );
    }

    /// A `WORKDIR` whose substitution overflows keeps no prefix as the
    /// directory: following `RUN`s resolve to no wrong package.
    #[test]
    fn an_overflowing_workdir_is_not_its_prefix() {
        let ws = Workspace::from_roots(
            Path::new("/repo"),
            vec!["apps/web".to_string(), "apps/api".to_string()],
        );
        let mut src =
            String::from("FROM alpine\nCOPY apps/web /app\nCOPY apps/api /other\nENV P=./\n");
        // 15 doublings reach 64 KiB: substituting the WORKDIR overflows.
        for _ in 0..15 {
            src.push_str("ENV P=$P$P\n");
        }
        src.push_str("WORKDIR /app/${P}../other\nRUN pnpm run build\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/repo/Dockerfile"),
            Some(&src),
            Some(Path::new("/repo")),
            &BuildVars::new(),
        );
        let spec = &a.stages[0].spec;
        let details: Vec<&str> = spec
            .uncertainties
            .iter()
            .map(|u| u.detail.as_str())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("WORKDIR `/app/${P}../other` uses an expansion past")),
            "{details:?}"
        );
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("RUN in an unknown WORKDIR")),
            "{details:?}"
        );
        assert!(spec.task_deps.is_empty(), "{:?}", spec.task_deps);
        assert!(
            spec.memberships.iter().any(|m| m.pattern == "**"),
            "{:?}",
            spec.memberships
        );
    }

    /// A `COPY` destination whose substitution overflows adds no image-to-repo
    /// mapping.
    #[test]
    fn an_overflowing_copy_destination_is_not_its_prefix() {
        let ws = Workspace::from_roots(
            Path::new("/repo"),
            vec!["apps/web".to_string(), "apps/api".to_string()],
        );
        let mut src = String::from("FROM alpine\nCOPY apps/web /app\nENV P=./\n");
        for _ in 0..15 {
            src.push_str("ENV P=$P$P\n");
        }
        src.push_str("COPY apps/api ${P}../other\nRUN pnpm run build\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/repo/Dockerfile"),
            Some(&src),
            Some(Path::new("/repo")),
            &BuildVars::new(),
        );
        let details: Vec<&str> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.as_str())
            .collect();
        assert!(
            details.iter().any(|d| {
                d.starts_with("COPY destination `${P}../other` uses an expansion past")
            }),
            "{details:?}"
        );
        assert!(
            a.stages[0].spec.task_deps.is_empty(),
            "{:?}",
            a.stages[0].spec.task_deps
        );
    }

    /// `RUN` keeps the shell issue and conservative package membership when a
    /// variable budget dropped the task name.
    #[test]
    fn a_run_with_a_dropped_task_variable_keeps_the_fallback() {
        let root =
            std::env::temp_dir().join(format!("turbo-docker-run-env-{}", std::process::id()));
        std::fs::create_dir_all(root.join("app")).unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let mut src = String::from("FROM alpine\nCOPY app /app\nWORKDIR /app\nENV A=$MISSING\n");
        src.push_str("ENV TASK=${A:+build}\nRUN pnpm run $TASK\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let spec = &a.stages[0].spec;
        let details: Vec<&str> = spec
            .uncertainties
            .iter()
            .map(|u| u.detail.as_str())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.contains("unknown variable `$TASK`")),
            "{details:?}"
        );
        assert!(
            details
                .iter()
                .any(|d| d.contains("is computed") || d.contains("$TASK")),
            "{details:?}"
        );
        assert!(
            spec.memberships.iter().any(|m| m.pattern == "**"),
            "{:?}",
            spec.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// An overflowing assignment is still known non-empty, so a `:+` modifier
    /// resolves the script name and keeps the task dependency.
    #[test]
    fn an_overflowing_value_keeps_its_nonempty_modifier_result() {
        let root =
            std::env::temp_dir().join(format!("turbo-docker-nonempty-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let mut src = String::from("FROM alpine\nCOPY . /repo\nWORKDIR /repo\nENV A=x\n");
        for _ in 0..16 {
            src.push_str("ENV A=$A$A\n");
        }
        src.push_str("ENV A=${A}x\nENV B=$A\nENV TASK=${B:+build}\nRUN pnpm run $TASK\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Overflow caused by unknown-variable placeholders does not prove the
    /// value non-empty: `${B:+src/}file` must stay unknown.
    #[test]
    fn placeholder_overflow_does_not_resolve_a_nonempty_modifier() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut src = String::from("FROM alpine\nARG A\nENV B=");
        src.push_str(&"$A".repeat(16_385));
        src.push_str("\nCOPY ${B:+src/}file /out\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<String> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.chars().take(64).collect())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("COPY source `${B:+src/}file` uses unknown B")),
            "{details:?}"
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**"),
            "{:?}",
            a.stages[0].spec.memberships
        );
    }

    /// An overflowing ARG default keeps its non-empty fact too.
    #[test]
    fn an_overflowing_arg_default_keeps_nonempty_modifier_result() {
        let root =
            std::env::temp_dir().join(format!("turbo-docker-arg-nonempty-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let mut src = String::from("FROM alpine\nCOPY . /repo\nWORKDIR /repo\nENV A=x\n");
        for _ in 0..16 {
            src.push_str("ENV A=$A$A\n");
        }
        src.push_str("ENV A=${A}x\nARG B=$A\nENV TASK=${B:+build}\nRUN pnpm run $TASK\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// A pattern-removal modifier can empty a non-empty value, so the result
    /// is not marked non-empty.
    #[test]
    fn a_removal_modifier_does_not_keep_nonempty() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let src = "FROM alpine\nENV A=x$MISSING\nENV B=${A##*}\nCOPY ${B:+src/}file /out\n";
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<&str> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.as_str())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("COPY source `${B:+src/}file` uses unknown B")),
            "{details:?}"
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**"),
            "{:?}",
            a.stages[0].spec.memberships
        );
    }

    /// A RUN with an unknown WORKDIR still keeps cwd-independent task deps.
    #[test]
    fn a_run_in_unknown_workdir_keeps_cwd_independent_deps() {
        let ws = Workspace::from_roots(
            Path::new("/repo"),
            vec!["apps/web".to_string(), "apps/api".to_string()],
        );
        let mut src = String::from("FROM alpine\nENV P=./\n");
        for _ in 0..15 {
            src.push_str("ENV P=$P$P\n");
        }
        src.push_str("WORKDIR /app/${P}../other\nRUN pnpm --filter @acme/api run build\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/repo/Dockerfile"),
            Some(&src),
            Some(Path::new("/repo")),
            &BuildVars::new(),
        );
        let spec = &a.stages[0].spec;
        assert!(
            spec.task_deps.iter().any(|d| matches!(
                &d.target,
                crate::spec::TaskRef::Package { package, name }
                    if package == "@acme/api" && name == "build"
            )),
            "{:?}",
            spec.task_deps
        );
        assert!(
            spec.uncertainties
                .iter()
                .any(|u| u.detail.starts_with("RUN in an unknown WORKDIR")),
            "{:?}",
            spec.uncertainties
        );
    }

    /// A budget-dropped variable feeding an `ARG` default leaves the `ARG`
    /// unknown, not the literal `${A:+src}` text.
    #[test]
    fn an_arg_default_from_a_dropped_value_stays_unknown() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut src = String::from("FROM alpine\nENV A=$MISSING\n");
        src.push_str("ARG B=${A:+src}\nCOPY $B /out\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<String> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.chars().take(64).collect())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("COPY source `$B` uses unknown B")),
            "{details:?}"
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**"),
            "{:?}",
            a.stages[0].spec.memberships
        );
    }

    /// A bare `ARG APP` is unset, not unknown: its conditional default names
    /// the build context, so standalone discovery finds the inputs above the
    /// Dockerfile.
    #[test]
    fn an_unset_arg_resolves_its_conditional_default() {
        let df = dockerfile::parse("FROM alpine\nARG APP\nCOPY ${APP:-apps/web} /app\n");
        assert_eq!(local_sources(&df), vec!["apps/web".to_string()]);

        let root = std::env::temp_dir().join(format!("turbo-docker-ctx-{}", std::process::id()));
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::create_dir_all(root.join("docker")).unwrap();
        let dockerfile = root.join("docker/Dockerfile");
        std::fs::write(
            &dockerfile,
            "FROM alpine\nARG APP\nCOPY ${APP:-apps/web} /app\n",
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::remove_dir_all(&root).ok();
    }

    /// An exclusion whose expansion overflows is dropped instead of applied as
    /// its prefix (`**$H` leaves `**`, which excludes everything).
    #[test]
    fn an_overflowing_exclude_excludes_nothing() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut src = String::from("FROM alpine\nENV H=x\n");
        // 16 doublings reach exactly MAX_EXPANSION.
        for _ in 0..16 {
            src.push_str("ENV H=$H$H\n");
        }
        src.push_str("COPY --exclude=**$H . /out\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<String> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.chars().take(64).collect())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("COPY exclusion `**$H` uses an expansion past")),
            "{details:?}"
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .all(|m| m.exclude.is_empty()),
            "{:?}",
            a.stages[0].spec.memberships
        );
    }

    /// A `FROM` overlay of supplied arguments is charged only while the image
    /// is read, so repeated stages do not exhaust the budget.
    #[test]
    fn from_overlays_give_their_bytes_back() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut src = format!("ARG BIG={}\n", "x".repeat(MAX_EXPANSION));
        for i in 0..16 {
            src.push_str(&format!("FROM alpine AS s{i}\n"));
        }
        src.push_str("FROM s15\nENV SOURCE=src\nCOPY $SOURCE /out\n");
        let mut args = BuildVars::new();
        args.insert("UNRELATED".into(), dockerfile::VarValue::Known("1".into()));
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &args,
        );
        let last = a.stages.last().expect("stages");
        assert!(
            last.spec.uncertainties.is_empty(),
            "{:?}",
            last.spec.uncertainties
        );
        assert!(
            last.spec
                .memberships
                .iter()
                .any(|m| m.pattern.starts_with("{src,src/**}")),
            "{:?}",
            last.spec.memberships
        );
    }

    /// A value replaced by a smaller one frees the bytes it held first.
    #[test]
    fn replacing_a_value_releases_its_bytes() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let big = "x".repeat(MAX_EXPANSION);
        let mut src = String::from("FROM alpine\n");
        for i in 0..16 {
            src.push_str(&format!("ENV V{i}={big}\n"));
        }
        src.push_str("ENV V0=src\nCOPY $V0 /out\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<String> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.chars().take(64).collect())
            .collect();
        assert!(details.is_empty(), "{details:?}");
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern.starts_with("{src,src/**}")),
            "{:?}",
            a.stages[0].spec.memberships
        );
    }

    /// An overflow leaves a prefix that reads like a stage name: it names no
    /// stage for certain, in `--from` or in `FROM`.
    #[test]
    fn an_overflowing_stage_reference_names_no_stage() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut copy = String::from("FROM alpine AS b\nFROM alpine AS c\nFROM alpine\nENV H=x\n");
        for _ in 0..16 {
            copy.push_str("ENV H=$H$H\n");
        }
        copy.push_str("COPY --from=b${H} /x /y\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&copy),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        assert_eq!(a.stages[2].deps, BTreeSet::from([0, 1]));

        let mut from = String::from("ARG H=x\n");
        for _ in 0..16 {
            from.push_str("ARG H=$H$H\n");
        }
        from.push_str("FROM alpine AS b\nFROM alpine AS c\nFROM b${H}\n");
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&from),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        assert_eq!(a.stages[2].deps, BTreeSet::from([0, 1]));
    }

    #[test]
    fn stages_and_sources() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let src = "ARG NODE=20\nFROM node:${NODE}-alpine AS base\nWORKDIR /app\nFROM base AS deps\n\
                   COPY package.json pnpm-lock.yaml ./\nRUN pnpm install --frozen-lockfile\n\
                   FROM base AS build\nCOPY --from=deps /app/node_modules ./node_modules\nCOPY . .\n\
                   ARG APP\nCOPY apps/${APP} ./x\nRUN pnpm build\nFROM nginx:1.27\nCOPY --from=build /app/dist /usr/share/nginx/html\n\
                   ADD https://example.com/x.tgz /tmp/\n";
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        assert_eq!(a.stages.len(), 4);
        assert_eq!(a.stages[0].spec.toolchain[0].name, "node:20-alpine");
        assert_eq!(a.stages[1].deps, BTreeSet::from([0]));
        assert_eq!(a.stages[1].spec.memberships.len(), 2);
        assert_eq!(a.stages[2].deps, BTreeSet::from([0, 1]));
        // `COPY apps/${APP}` with an unknown ARG.
        assert!(!a.stages[2].spec.uncertainties.is_empty());
        assert_eq!(a.stages[3].id(), "3");
        assert!(
            a.stages[3]
                .spec
                .toolchain
                .iter()
                .any(|t| t.ecosystem == "url")
        );
        assert_eq!(a.closure(3), vec![0, 1, 2, 3]);
        assert!(
            a.runs
                .iter()
                .any(|r| r.report.program.as_deref() == Some("pnpm"))
        );
    }

    /// A `.dockerignore` of N exceptions followed by N exclusions expands to
    /// N² globs of `COPY` inputs, which a sub-megabyte file turns into
    /// hundreds of millions of them. Past the budget the `COPY` keeps the whole
    /// context and the task records that its inputs are broader than the build.
    #[test]
    fn dockerignore_expansion_is_bounded() {
        let ctx = Path::new("/nonexistent-docker");
        let ws = Workspace::from_roots(ctx, Vec::<String>::new());
        let n = 500;
        let mut ignore = String::new();
        for i in 0..n {
            ignore.push_str(&format!("!keep{i}/**\n"));
        }
        for i in 0..n {
            ignore.push_str(&format!("drop{i}/**\n"));
        }
        let a = fsx::with_contents(
            vec![(ctx.join(".dockerignore"), ignore.into_bytes())],
            || {
                analyze(
                    crate::test_fs(),
                    &ws,
                    Path::new("/nonexistent-docker/Dockerfile"),
                    Some("FROM node:20\nCOPY . .\n"),
                    Some(ctx),
                    &BuildVars::new(),
                )
            },
        );
        let spec = &a.stages[0].spec;
        assert!(
            spec.uncertainties
                .iter()
                .any(|u| u.kind == UncertaintyKind::PatternTooBroad),
            "{:?}",
            spec.uncertainties
        );
        assert_eq!(spec.memberships.len(), 1, "{:?}", spec.memberships);
        assert_eq!(spec.memberships[0].pattern, "**");
        assert!(spec.memberships[0].exclude.is_empty());
    }

    /// A Dockerfile nobody's CI job builds can still be discovered. One whose
    /// `RUN` builds that same file must stop, and keep the context as an input,
    /// instead of recursing until the stack overflows.
    #[test]
    fn unused_self_referential_dockerfile_stops() {
        let dir = std::env::temp_dir().join(format!("tt-docker-self-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"p"}"#).unwrap();
        std::fs::write(
            dir.join("Dockerfile"),
            "FROM scratch\nCOPY app,notes.txt /out/\nRUN docker build -f Dockerfile .\n",
        )
        .unwrap();
        std::fs::write(dir.join("app,notes.txt"), "x\n").unwrap();
        let ws = Workspace::from_roots(&dir, Vec::<String>::new());
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dir.join("Dockerfile"),
            None,
            Some(&dir),
            &BuildVars::new(),
        );
        assert!(a.stopped || !a.stages.is_empty());
        let spec = &a.stages[0].spec;
        assert!(
            spec.uncertainties
                .iter()
                .any(|u| u.detail.contains("reentered") || u.detail.contains("budget")),
            "{:?}",
            spec.uncertainties
        );
        assert!(
            spec.memberships.iter().any(|m| m.pattern == "**"),
            "{:?}",
            spec.memberships
        );
        // The comma-bearing COPY is still a member, either by its own pattern or
        // by the whole-context fallback.
        let notes = "app,notes.txt";
        assert!(
            spec.memberships.iter().any(|m| {
                crate::glob::matches(&m.pattern, notes)
                    && !m.exclude.iter().any(|e| crate::glob::matches(e, notes))
            }),
            "{:?}",
            spec.memberships
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Distinct files that build each other are the same cycle, one step later.
    #[test]
    fn indirect_docker_cycle_stops() {
        let dir = std::env::temp_dir().join(format!("tt-docker-cycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"p"}"#).unwrap();
        std::fs::write(
            dir.join("a.Dockerfile"),
            "FROM scratch\nRUN docker build -f b.Dockerfile .\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("b.Dockerfile"),
            "FROM scratch\nRUN docker build -f a.Dockerfile .\n",
        )
        .unwrap();
        let ws = Workspace::from_roots(&dir, Vec::<String>::new());
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dir.join("a.Dockerfile"),
            None,
            Some(&dir),
            &BuildVars::new(),
        );
        assert!(
            a.stages[0]
                .spec
                .uncertainties
                .iter()
                .any(|u| u.detail.contains("reentered") || u.detail.contains("budget")),
            "{:?}",
            a.stages[0].spec.uncertainties
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A single Compose-inline `ENV` instruction with many bindings cannot
    /// buffer uncharged expansions: over the pending budget the value is held
    /// unknown, so the conditional input falls back to the whole context.
    #[test]
    fn compose_inline_env_batch_stays_within_the_value_budget() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-compose-env-budget-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let seed = "x".repeat(MAX_EXPANSION);
        let mut env = String::from("ENV ");
        for _ in 0..18 {
            env.push_str("A=$SEED ");
        }
        let src = format!("FROM alpine\nARG SEED={seed}\n{env}\nCOPY $A /out\n");
        let inline = src
            .lines()
            .map(|l| format!("        {l}\n"))
            .collect::<String>();
        let yaml = format!(
            "services:\n  app:\n    build:\n      context: ./app\n      dockerfile_inline: \
             |\n{inline}"
        );
        std::fs::write(root.join("compose.yaml"), yaml).unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let tasks = compose::tasks(crate::test_fs(), &ws, &root.join("compose.yaml"));
        let service = tasks
            .iter()
            .find(|t| t.name == "app")
            .expect("compose service task");
        let details: Vec<&str> = service
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.as_str())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.contains("COPY source `$A` uses unknown A")),
            "{details:?}"
        );
        assert!(
            service.spec.memberships.iter().any(|m| m.pattern == "**"),
            "{:?}",
            service.spec.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Many global ARGs and many derived stages must not multiply into a full
    /// global-map clone per `FROM`.
    #[test]
    fn many_global_args_do_not_multiply_across_stages() {
        let mut src = String::new();
        for i in 0..20_000 {
            src.push_str(&format!("ARG G{i}\n"));
        }
        src.push_str("FROM alpine AS base\n");
        for _ in 0..10_000 {
            src.push_str("FROM base\n");
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let root = Path::new("/nonexistent-docker");
            let ws = Workspace::from_roots(root, Vec::<String>::new());
            let a = analyze(
                crate::test_fs(),
                &ws,
                &root.join("Dockerfile"),
                Some(&src),
                Some(root),
                &BuildVars::new(),
            );
            let _ = tx.send(a.stages.len());
        });
        let stages = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("global ARGs multiplied across stages");
        assert_eq!(stages, 10_001);
    }

    /// A numeric `FROM` image is an external image, not a stage index: it must
    /// not inherit an earlier stage's variables during context inference.
    #[test]
    fn a_numeric_from_image_does_not_inherit_a_stage_by_index() {
        let root =
            std::env::temp_dir().join(format!("turbo-docker-numeric-from-{}", std::process::id()));
        std::fs::create_dir_all(root.join("apps/web/src")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src = "FROM alpine\nARG SRC=src\nFROM 0\nCOPY --from=0 /x /y\nCOPY \
                   ${SRC:-apps/web/src} /out\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::write(&dockerfile, src).unwrap();
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            None,
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root);
        // Numeric `COPY --from` still names the earlier stage.
        assert!(a.stages[1].deps.contains(&0), "{:?}", a.stages[1].deps);
        assert!(
            a.stages[1]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "{apps/web/src,apps/web/src/**}"),
            "{:?}",
            a.stages[1].spec.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Many derived stages inheriting one near-cap variable stay within the
    /// context-inference budget instead of retaining a deep copy per stage.
    #[test]
    fn many_derived_stages_stay_within_the_context_budget() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-derived-stage-budget-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let seed = "x".repeat(MAX_EXPANSION);
        let mut src = format!("FROM alpine AS base\nARG V={seed}\n");
        for i in 0..64 {
            src.push_str(&format!("FROM base AS s{i}\n"));
        }
        src.push_str("COPY ${V:-apps/web} /out\n");
        let df = dockerfile::parse(&src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert!(local_sources_scanned(&df).1);
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Context inference bounds retained ENV values with the aggregate budget;
    /// a COPY that would read an over-budget value falls back to the root.
    #[test]
    fn context_inference_bounds_retained_env_values() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-env-scan-budget-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let seed = "x".repeat(MAX_EXPANSION);
        let mut src = format!("FROM alpine\nARG SEED={seed}\n");
        for i in 0..200 {
            src.push_str(&format!("ENV V{i}=$SEED\n"));
        }
        src.push_str("COPY ${V199:-apps/web} /out\n");
        let df = dockerfile::parse(&src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert!(local_sources_scanned(&df).1);
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::write(&dockerfile, &src).unwrap();
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            None,
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Replacing a retained value in the context scan refunds its bytes, so a
    /// later value can use the freed budget.
    #[test]
    fn context_inference_refunds_replaced_values() {
        let seed = "x".repeat(MAX_EXPANSION);
        let mut src = format!("FROM alpine\nARG SEED={seed}\nENV A=$SEED\n");
        for i in 0..14 {
            src.push_str(&format!("ENV B{i}=$SEED\n"));
        }
        src.push_str("ENV A=small\nENV C=$SEED\nCOPY $C /out\n");
        let df = dockerfile::parse(&src);
        assert!(!local_sources_scanned(&df).1);
    }

    /// A double-quoted ARG default containing only an unset ARG evaluates
    /// empty in Docker; its quotes must not make the value non-empty.
    #[test]
    fn a_quoted_arg_default_does_not_make_an_unknown_value_nonempty() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        for src in [
            "FROM alpine\nARG U\nARG A=\"$U\"\nCOPY ${A:+src/}file /out\n",
            "ARG U\nARG A=\"$U\"\nFROM alpine\nARG A\nCOPY ${A:+src/}file /out\n",
        ] {
            let df = dockerfile::parse(src);
            assert!(local_sources_scanned(&df).1, "{src}");
            let a = analyze(
                crate::test_fs(),
                &ws,
                Path::new("/nonexistent-docker/Dockerfile"),
                Some(src),
                Some(Path::new("/nonexistent-docker")),
                &BuildVars::new(),
            );
            let details: Vec<&str> = a
                .stages
                .last()
                .unwrap()
                .spec
                .uncertainties
                .iter()
                .map(|u| u.detail.as_str())
                .collect();
            assert!(
                details
                    .iter()
                    .any(|d| d.starts_with("COPY source `${A:+src/}file` uses unknown A")),
                "{src}: {details:?}"
            );
            assert!(
                a.stages
                    .last()
                    .unwrap()
                    .spec
                    .memberships
                    .iter()
                    .any(|m| m.pattern == "**"),
                "{src}: {:?}",
                a.stages.last().unwrap().spec.memberships
            );
        }
    }

    /// Unevaluated nested defaults at the substitution depth limit are unknown
    /// and do not certify non-emptiness, so a conditional COPY stays broad.
    #[test]
    fn a_depth_limited_env_value_keeps_the_whole_context() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let mut nested = "$E".to_string();
        for _ in 0..10 {
            nested = format!("${{E:-{nested}}}");
        }
        let src = format!("FROM alpine\nARG A\nENV B=$A{nested}\nCOPY ${{B:+src}}/file /out\n");
        let df = dockerfile::parse(&src);
        assert!(local_sources_scanned(&df).1);
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(&src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let details: Vec<&str> = a.stages[0]
            .spec
            .uncertainties
            .iter()
            .map(|u| u.detail.as_str())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("COPY source `${B:+src}/file` uses unknown B")),
            "{details:?}"
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**"),
            "{:?}",
            a.stages[0].spec.memberships
        );
    }

    /// Filling the small-value pool and then making many distinct short
    /// assignments must not scan the growing variable maps on every failure.
    #[test]
    fn short_value_eviction_does_not_become_quadratic() {
        let mut src = String::new();
        for i in 0..65_536 {
            src.push_str(&format!("ARG G{i}=x\n"));
        }
        src.push_str("FROM alpine\n");
        for i in 0..50_000 {
            src.push_str(&format!("ENV V{i}=y\n"));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let root = Path::new("/nonexistent-docker");
            let ws = Workspace::from_roots(root, Vec::<String>::new());
            let a = analyze(
                crate::test_fs(),
                &ws,
                &root.join("Dockerfile"),
                Some(&src),
                Some(root),
                &BuildVars::new(),
            );
            let _ = tx.send(a.stages.len());
        });
        let stages = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("short-value eviction scanned the full maps per assignment");
        assert_eq!(stages, 1);
    }

    /// Escaped and single-quoted dollars in an ARG default stay literal even
    /// when the referenced ARG is known empty, so a conditional COPY still
    /// selects the real source instead of an empty prefix.
    #[test]
    fn escaped_and_single_quoted_arg_defaults_keep_real_sources() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        for src in [
            "ARG EMPTY=\nFROM alpine\nARG A=\\$EMPTY\nCOPY ${A:+src/}file /out\n",
            "FROM alpine\nARG EMPTY=\nARG A=\\$EMPTY\nCOPY ${A:+src/}file /out\n",
            "FROM alpine\nARG EMPTY=\nARG A='$EMPTY'\nCOPY ${A:+src/}file /out\n",
            "ARG EMPTY=\nFROM alpine\nARG A=\"\\$EMPTY\"\nCOPY ${A:+src/}file /out\n",
            "# escape=`\nARG EMPTY=\nFROM alpine\nARG A=`$EMPTY\nCOPY ${A:+src/}file /out\n",
        ] {
            let df = dockerfile::parse(src);
            assert_eq!(local_sources(&df), vec!["src/file".to_string()], "{src}");
            let a = analyze(
                crate::test_fs(),
                &ws,
                Path::new("/nonexistent-docker/Dockerfile"),
                Some(src),
                Some(Path::new("/nonexistent-docker")),
                &BuildVars::new(),
            );
            let spec = &a.stages.last().unwrap().spec;
            assert!(
                spec.memberships
                    .iter()
                    .any(|m| m.pattern == "{src/file,src/file/**}"),
                "{src}: {:?}",
                spec.memberships
            );
            assert!(
                spec.uncertainties.is_empty(),
                "{src}: {:?}",
                spec.uncertainties
            );
        }

        // Double-quoted dollars without an escape are active substitutions.
        let src =
            "ARG EMPTY=\nFROM alpine\nARG EMPTY\nARG A=\"$EMPTY\"\nCOPY ${A:+src/}file /out\n";
        let df = dockerfile::parse(src);
        assert_eq!(local_sources(&df), vec!["file".to_string()]);
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let spec = &a.stages.last().unwrap().spec;
        assert!(
            spec.memberships
                .iter()
                .any(|m| m.pattern == "{file,file/**}"),
            "{:?}",
            spec.memberships
        );
    }

    /// Explicit-context Compose analysis keeps escaped-dollar ARG defaults
    /// literal and records the real conditional COPY source.
    #[test]
    fn compose_inline_escaped_arg_default_keeps_real_inputs() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-compose-arg-escape-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let src = "FROM alpine\nARG EMPTY=\nARG A=\\$EMPTY\nCOPY ${A:+src/}file /out\n";
        let inline = src
            .lines()
            .map(|l| format!("        {l}\n"))
            .collect::<String>();
        let yaml = format!(
            "services:\n  app:\n    build:\n      context: ./app\n      dockerfile_inline: \
             |\n{inline}"
        );
        std::fs::write(root.join("compose.yaml"), yaml).unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let tasks = compose::tasks(crate::test_fs(), &ws, &root.join("compose.yaml"));
        let service = tasks
            .iter()
            .find(|t| t.name == "app")
            .expect("compose service task");
        assert!(
            service
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "{src/file,src/file/**}"),
            "{:?}",
            service.spec.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// After the batched ENV pending budget fills, later short literal
    /// bindings still reach the short-value pool (e.g. a task name).
    #[test]
    fn batched_env_overflow_keeps_short_literal_task_bindings() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-env-batch-task-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let seed = "x".repeat(MAX_EXPANSION);
        let mut env = String::from("ENV ");
        for _ in 0..18 {
            env.push_str("A=$SEED ");
        }
        env.push_str("TASK=build\n");
        let src = format!(
            "FROM alpine\nARG SEED={seed}\n{env}COPY . /repo\nWORKDIR /repo\nRUN pnpm run $TASK\n"
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        assert!(
            deps.iter()
                .all(|d| !format!("{:?}", d.target).contains("$TASK")),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// After the pending budget fills, a trailing expanded binding that
    /// resolves to a short known value still reaches the small-value pool.
    #[test]
    fn batched_env_overflow_keeps_short_expanded_task_bindings() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-env-batch-expanded-task-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let seed = "x".repeat(MAX_EXPANSION);
        let mut env = String::from("ENV ");
        for _ in 0..18 {
            env.push_str("A=$SEED ");
        }
        env.push_str("TASK=$NAME\n");
        let src = format!(
            "FROM alpine\nARG SEED={seed}\nARG NAME=build\n{env}COPY . /repo\nWORKDIR /repo\nRUN \
             pnpm run $TASK\n"
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        assert!(
            deps.iter()
                .all(|d| !format!("{:?}", d.target).contains("$TASK")),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// A trailing expanded short binding survives after many large bindings
    /// exhaust the pending batch and fill the secondary expansion budget.
    #[test]
    fn batched_env_overflow_keeps_trailing_expanded_task_binding() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-env-batch-trailing-task-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let seed = "x".repeat(MAX_EXPANSION);
        let mut env = String::from("ENV ");
        for _ in 0..36 {
            env.push_str("A=$SEED ");
        }
        env.push_str("TASK=$NAME\n");
        let src = format!(
            "FROM alpine\nARG SEED={seed}\nARG NAME=build\n{env}COPY . /repo\nWORKDIR /repo\nRUN \
             pnpm run $TASK\n"
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        assert!(
            deps.iter()
                .all(|d| !format!("{:?}", d.target).contains("$TASK")),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The first binding that crosses the pending cap still gets short-value
    /// recovery, so a `TASK` at the exact 17-binding boundary is preserved.
    #[test]
    fn batched_env_overflow_recovers_the_crossing_task_binding() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-env-batch-crossing-task-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let seed = "x".repeat(MAX_EXPANSION);
        for (extra, task) in [("", "TASK=build"), ("ARG NAME=build\n", "TASK=$NAME")] {
            let mut env = String::from("ENV ");
            for _ in 0..17 {
                env.push_str("A=$SEED ");
            }
            env.push_str(task);
            env.push('\n');
            let src = format!(
                "FROM alpine\nARG SEED={seed}\n{extra}{env}COPY . /repo\nWORKDIR /repo\nRUN pnpm \
                 run $TASK\n"
            );
            let a = analyze(
                crate::test_fs(),
                &ws,
                &root.join("Dockerfile"),
                Some(&src),
                Some(&root),
                &BuildVars::new(),
            );
            let deps = &a.stages[0].spec.task_deps;
            assert!(
                deps.iter().any(|d| match &d.target {
                    crate::spec::TaskRef::Package { name, .. }
                    | crate::spec::TaskRef::Local { name }
                    | crate::spec::TaskRef::Upstream { name }
                    | crate::spec::TaskRef::All { name } => name == "build",
                    _ => false,
                }),
                "{task}: {deps:?}"
            );
            assert!(
                deps.iter()
                    .all(|d| !format!("{:?}", d.target).contains("$TASK")),
                "{task}: {deps:?}"
            );
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// A long literal binding that crosses the pending cap stays known
    /// non-empty, so a later `:+` modifier still selects its real task.
    #[test]
    fn batched_env_overflow_crossing_long_literal_stays_nonempty() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-env-batch-literal-nonempty-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"app","scripts":{"build":"node gen.js"}}"#,
        )
        .unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let seed = "x".repeat(MAX_EXPANSION);
        let mut env = String::from("ENV ");
        for _ in 0..17 {
            env.push_str("A=$SEED ");
        }
        env.push_str(&format!("B={}\nENV TASK=${{B:+build}}\n", "y".repeat(1025)));
        let src = format!(
            "FROM alpine\nARG SEED={seed}\n{env}COPY . /repo\nWORKDIR /repo\nRUN pnpm run $TASK\n"
        );
        let a = analyze(
            crate::test_fs(),
            &ws,
            &root.join("Dockerfile"),
            Some(&src),
            Some(&root),
            &BuildVars::new(),
        );
        let deps = &a.stages[0].spec.task_deps;
        assert!(
            deps.iter().any(|d| match &d.target {
                crate::spec::TaskRef::Package { name, .. }
                | crate::spec::TaskRef::Local { name }
                | crate::spec::TaskRef::Upstream { name }
                | crate::spec::TaskRef::All { name } => name == "build",
                _ => false,
            }),
            "{deps:?}"
        );
        assert!(
            deps.iter()
                .all(|d| !format!("{:?}", d.target).contains("$TASK")),
            "{deps:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// An ordinary backslash in a double-quoted ARG default is preserved, so
    /// the following COPY records the real literal source.
    #[test]
    fn double_quoted_arg_default_preserves_ordinary_backslashes() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let src = "FROM alpine\nARG P=\"a\\b\"\nCOPY $P /out\n";
        let df = dockerfile::parse(src);
        assert_eq!(local_sources(&df), vec!["a\\b".to_string()]);
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let spec = &a.stages[0].spec;
        assert!(spec.uncertainties.is_empty(), "{:?}", spec.uncertainties);
        assert!(
            spec.memberships
                .iter()
                .any(|m| crate::glob::matches(&m.pattern, r"a\b")
                    && !crate::glob::matches(&m.pattern, "ab")),
            "{:?}",
            spec.memberships
        );
    }

    /// A computed FROM might select an earlier stage, so its environment and
    /// COPY inputs cannot be narrowed below the repository root.
    #[test]
    fn computed_from_inheritance_keeps_context_inference_uncertain() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-computed-from-context-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::fs::create_dir_all(root.join("apps/web/local")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src = "ARG SRC=shared\nARG BASE\nFROM alpine AS base\nARG SRC\nCOPY shared \
                   /base\nFROM $BASE\nCOPY ${SRC:-local} /app/\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert!(local_sources_scanned(&df).1);
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::write(&dockerfile, src).unwrap();
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            None,
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root);
        // The earlier named stage carries a local COPY source and must keep
        // conservative dependency coverage too.
        assert!(
            !a.stages[0].spec.uncertainties.is_empty(),
            "{:?}",
            a.stages[0].spec.uncertainties
        );
        assert!(
            a.stages[0]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**"),
            "{:?}",
            a.stages[0].spec.memberships
        );
        assert!(
            a.stages[1]
                .spec
                .memberships
                .iter()
                .any(|m| m.pattern == "**"),
            "{:?}",
            a.stages[1].spec.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// When the scanner cannot retain a short value that the analyzer keeps by
    /// evicting a longer one, context inference stays conservative.
    #[test]
    fn context_inference_marks_uncertainty_when_budgets_diverge() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-budget-divergence-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web/local")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src_path = format!("local/{}", "a".repeat(1018));
        assert_eq!(src_path.len(), dockerfile::MAX_SMALL_VAR_BYTES);
        let filler = "y".repeat(1023);
        let newer = "z".repeat(100);
        let mut src = format!("FROM alpine\nENV SRC={src_path}\n");
        for i in 0..63 {
            src.push_str(&format!("ENV V{i}={filler}\n"));
        }
        src.push_str(&format!("ENV NEW={newer}\nCOPY $SRC /out\n"));
        let df = dockerfile::parse(&src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert!(local_sources_scanned(&df).1);
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::write(&dockerfile, &src).unwrap();
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            None,
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root);
        let spec = &a.stages[0].spec;
        assert!(!spec.uncertainties.is_empty(), "{:?}", spec.memberships);
        assert!(
            spec.memberships.iter().any(|m| m.pattern == "**"),
            "{:?}",
            spec.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Scanner-only context uncertainty adds a final-stage whole-context
    /// fallback even when the analyzer resolves a literal final COPY itself.
    #[test]
    fn inferred_context_uncertainty_adds_final_dependency_coverage() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-context-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/config.json"), "{}").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src_path = format!("local/{}", "a".repeat(1018));
        let filler = "y".repeat(1023);
        let newer = "z".repeat(100);
        let mut src = format!("FROM alpine\nENV SRC={src_path}\n");
        for i in 0..63 {
            src.push_str(&format!("ENV V{i}={filler}\n"));
        }
        src.push_str(&format!("ENV NEW={newer}\nCOPY config.json /out\n"));
        let df = dockerfile::parse(&src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert!(local_sources_scanned(&df).1);
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::write(&dockerfile, &src).unwrap();
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            None,
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root);
        let spec = &a.stages[0].spec;
        assert!(!spec.uncertainties.is_empty(), "{:?}", spec.memberships);
        assert!(
            spec.memberships.iter().any(|m| m.pattern == "**"),
            "{:?}",
            spec.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// ONBUILD copies run in inheriting stages; uncertainty from an unresolved
    /// unused-stage COPY must still cover the ONBUILD base and final stage.
    #[test]
    fn inferred_context_uncertainty_covers_onbuild_stages() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-onbuild-context-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/script.sh"), "#!/bin/sh\n").unwrap();
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let src = "FROM alpine AS unused\nCOPY ${MISSING}/x /x\nFROM alpine AS base\nONBUILD COPY \
                   script.sh /app/script.sh\nFROM base\n";
        let df = dockerfile::parse(src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert!(local_sources_scanned(&df).1);
        assert_eq!(infer_context(crate::test_fs(), &ws, &dockerfile, &df), root);
        std::fs::write(&dockerfile, src).unwrap();
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            None,
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root);
        assert!(
            !a.stages[1].spec.uncertainties.is_empty(),
            "{:?}",
            a.stages[1].spec.uncertainties
        );
        for stage in &a.stages[1..] {
            assert!(
                stage.spec.memberships.iter().any(|m| m.pattern == "**"),
                "{:?}",
                stage.spec.memberships
            );
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// Dropping unnamed stages refunds their retained variable budget, so a
    /// final stage's short value is not treated as unknown.
    #[test]
    fn unnamed_stages_refund_their_context_budget() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-unnamed-refund-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("apps/web/src")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/package.json"), "{}").unwrap();
        std::fs::write(root.join("apps/web/config.json"), "{}").unwrap();
        let pad = "y".repeat(1024);
        let mut src = String::new();
        for _ in 0..64 {
            src.push_str(&format!("FROM alpine\nENV PAD={pad}\n"));
        }
        src.push_str(
            "FROM alpine\nENV SRC=src\nCOPY config.json /app/config.json\nCOPY $SRC /app/src\n",
        );
        let ws = Workspace::from_roots(&root, vec!["apps/web".to_string()]);
        let df = dockerfile::parse(&src);
        let dockerfile = root.join("apps/web/Dockerfile");
        assert_eq!(
            infer_context(crate::test_fs(), &ws, &dockerfile, &df),
            root.join("apps/web")
        );
        std::fs::write(&dockerfile, &src).unwrap();
        let a = analyze(
            crate::test_fs(),
            &ws,
            &dockerfile,
            None,
            None,
            &BuildVars::new(),
        );
        assert_eq!(a.context, root.join("apps/web"));
        let last = &a.stages.last().unwrap().spec;
        assert!(last.uncertainties.is_empty(), "{:?}", last.uncertainties);
        assert!(
            last.memberships.iter().any(|m| m.pattern == "{src,src/**}"),
            "{:?}",
            last.memberships
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// An escaped dollar in a global ARG default stays a literal filename when
    /// redeclared in a stage, rather than expanding another global ARG.
    #[test]
    fn escaped_global_arg_default_keeps_literal_source() {
        let ws = Workspace::from_roots(Path::new("/nonexistent-docker"), Vec::<String>::new());
        let src = "ARG B=wrong\nARG A=\\$B\nFROM alpine\nARG A\nCOPY $A /out\n";
        let df = dockerfile::parse(src);
        assert_eq!(local_sources(&df), vec!["$B".to_string()]);
        let a = analyze(
            crate::test_fs(),
            &ws,
            Path::new("/nonexistent-docker/Dockerfile"),
            Some(src),
            Some(Path::new("/nonexistent-docker")),
            &BuildVars::new(),
        );
        let spec = &a.stages[0].spec;
        assert!(spec.uncertainties.is_empty(), "{:?}", spec.uncertainties);
        assert!(
            spec.memberships.iter().any(|m| m.pattern == "{$B,$B/**}"),
            "{:?}",
            spec.memberships
        );
        assert!(
            spec.memberships
                .iter()
                .all(|m| !m.pattern.contains("wrong")),
            "{:?}",
            spec.memberships
        );
    }

    /// Quoted fallback and alternate words in ARG parameter expressions use
    /// Docker lexical rules, including in explicit-context Compose analysis.
    #[test]
    fn quoted_arg_fallback_words_keep_real_sources() {
        let root = std::env::temp_dir().join(format!(
            "turbo-docker-compose-arg-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let src = "FROM alpine\nARG A=${EMPTY:-\"\"}\nCOPY ${A:+src/}file /out\nARG \
                   B=${EMPTY:-\"src\"}\nCOPY $B/file /out\n";
        let inline = src
            .lines()
            .map(|l| format!("        {l}\n"))
            .collect::<String>();
        let yaml = format!(
            "services:\n  app:\n    build:\n      context: ./app\n      dockerfile_inline: \
             |\n{inline}"
        );
        std::fs::write(root.join("compose.yaml"), yaml).unwrap();
        let ws = Workspace::from_roots(&root, Vec::<String>::new());
        let tasks = compose::tasks(crate::test_fs(), &ws, &root.join("compose.yaml"));
        let service = tasks
            .iter()
            .find(|t| t.name == "app")
            .expect("compose service task");
        let memberships = &service.spec.memberships;
        assert!(
            memberships.iter().any(|m| m.pattern == "{file,file/**}"),
            "{memberships:?}"
        );
        assert!(
            memberships
                .iter()
                .any(|m| m.pattern == "{src/file,src/file/**}"),
            "{memberships:?}"
        );
        assert!(
            service.spec.uncertainties.is_empty(),
            "{:?}",
            service.spec.uncertainties
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
