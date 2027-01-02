//! Independent expected-task-definition oracle and bounded property/exhaustive
//! tests for `turbo.json` `extends` inheritance, chain ordering, explicit
//! empties, non-commutativity, cycle detection, and source-span preservation.

use std::collections::{BTreeMap, HashMap, HashSet};

use miette::{NamedSource, SourceSpan};
use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, contextualize_config},
};
use serde_json::{Map, Value, json};
use turbopath::RelativeUnixPath;
use turborepo_repository::package_graph::PackageName;
use turborepo_spanned::Spanned;
use turborepo_task_id::{TaskId, TaskName};
use turborepo_types::{
    DependencyOutputsInput, EnvMode, ExperimentalCIConfig, OutputLogsMode, TaskDefinition,
    TaskInputs, TaskOutputs,
};
use turborepo_unescape::UnescapedString;

use crate::{
    ChainError, ChainLoader, ConfigResolver, Error, FutureFlags, HasConfigBeyondExtends,
    RawPackageTurboJson, RawRootTurboJson, RawTaskDefinition, RawTurboJson, TaskConfig, TaskKeys,
    TaskLookup, TurboJson, Validator,
    processed::ProcessedCommand,
    raw::{RawCommand, RawTaskInput},
    resolver::task_is_excluded,
};

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

const DEFAULT_DAG_CASES: u32 = 96;
const DEFAULT_CHAIN_CASES: u32 = 128;
const DEFAULT_CYCLE_CASES: u32 = 96;
const DEFAULT_MISSING_CASES: u32 = 64;

const EXTENDED_DAG_CASES: u32 = 1000;
const EXTENDED_CHAIN_CASES: u32 = 1500;
const EXTENDED_CYCLE_CASES: u32 = 500;

const TASK_ALPHABET: &[&str] = &["build", "lint", "test"];
const PACKAGE_NAMES: &[&str] = &["p0", "p1", "p2", "p3"];

fn all_future_flags() -> FutureFlags {
    FutureFlags {
        experimental_task_command: true,
        experimental_cargo_workspaces: true,
        ..Default::default()
    }
}

fn config_path(package: &str) -> String {
    if package == "//" {
        "turbo.json".to_string()
    } else {
        format!("packages/{package}/turbo.json")
    }
}

fn path_to_root(package: &str) -> &'static RelativeUnixPath {
    if package == "//" {
        RelativeUnixPath::new(".").unwrap()
    } else {
        RelativeUnixPath::new("../..").unwrap()
    }
}

fn span_slice(span: Option<SourceSpan>, text: &NamedSource<String>) -> &str {
    let span = span.expect("diagnostic must carry a source span");
    &text.inner()[span.offset()..span.offset() + span.len()]
}

fn expand_glob(glob: &str, turbo_root: &RelativeUnixPath) -> String {
    if let Some(rest) = glob.strip_prefix("!$TURBO_ROOT$/") {
        format!("!{turbo_root}/{rest}")
    } else if let Some(rest) = glob.strip_prefix("$TURBO_ROOT$/") {
        format!("{turbo_root}/{rest}")
    } else {
        glob.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
enum ListSpec {
    #[default]
    Omitted,
    Replace(Vec<&'static str>),
    Extend {
        items: Vec<&'static str>,
        marker_pos: usize,
    },
}

impl ListSpec {
    fn is_present(&self) -> bool {
        !matches!(self, Self::Omitted)
    }

    fn to_json(&self) -> Option<Value> {
        match self {
            Self::Omitted => None,
            Self::Replace(items) => Some(json!(items)),
            Self::Extend { items, marker_pos } => {
                let mut raw: Vec<&str> = items.clone();
                let pos = (*marker_pos).min(raw.len());
                raw.insert(pos, "$TURBO_EXTENDS$");
                Some(json!(raw))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct StructuredStartupSpec {
    with_defaults: bool,
    globs: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
struct StructuredJitSpec {
    with_defaults: bool,
    globs: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
struct DepOutputsSpec {
    from: Option<Vec<&'static str>>,
    globs: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Default)]
enum InputsSpec {
    #[default]
    Omitted,
    ReplaceEmpty,
    ReplaceLegacy {
        default: bool,
        globs: Vec<&'static str>,
    },
    ExtendLegacy {
        default: bool,
        globs: Vec<&'static str>,
        marker_pos: usize,
    },
    ReplaceStructured {
        startup: Option<StructuredStartupSpec>,
        jit: Option<StructuredJitSpec>,
        dep_outputs: Option<DepOutputsSpec>,
    },
    ExtendStructured {
        startup: Option<StructuredStartupSpec>,
        jit: Option<StructuredJitSpec>,
        dep_outputs: Option<DepOutputsSpec>,
        marker_pos: usize,
    },
}

impl InputsSpec {
    fn is_present(&self) -> bool {
        !matches!(self, Self::Omitted)
    }

    fn to_json(&self) -> Option<Value> {
        match self {
            Self::Omitted => None,
            Self::ReplaceEmpty => Some(json!([])),
            Self::ReplaceLegacy { default, globs } => {
                let mut items: Vec<Value> = Vec::new();
                if *default {
                    items.push(json!("$TURBO_DEFAULT$"));
                }
                items.extend(globs.iter().map(|g| json!(g)));
                Some(Value::Array(items))
            }
            Self::ExtendLegacy {
                default,
                globs,
                marker_pos,
            } => {
                let mut items: Vec<Value> = Vec::new();
                if *default {
                    items.push(json!("$TURBO_DEFAULT$"));
                }
                items.extend(globs.iter().map(|g| json!(g)));
                let pos = (*marker_pos).min(items.len());
                items.insert(pos, json!("$TURBO_EXTENDS$"));
                Some(Value::Array(items))
            }
            Self::ReplaceStructured {
                startup,
                jit,
                dep_outputs,
            } => Some(Value::Array(structured_items_json(
                startup.as_ref(),
                jit.as_ref(),
                dep_outputs.as_ref(),
            ))),
            Self::ExtendStructured {
                startup,
                jit,
                dep_outputs,
                marker_pos,
            } => {
                let mut items =
                    structured_items_json(startup.as_ref(), jit.as_ref(), dep_outputs.as_ref());
                let pos = (*marker_pos).min(items.len());
                items.insert(pos, json!("$TURBO_EXTENDS$"));
                Some(Value::Array(items))
            }
        }
    }
}

fn structured_items_json(
    startup: Option<&StructuredStartupSpec>,
    jit: Option<&StructuredJitSpec>,
    dep_outputs: Option<&DepOutputsSpec>,
) -> Vec<Value> {
    let mut items = Vec::new();
    if let Some(s) = startup {
        items.push(json!({
            "mode": "startup",
            "withDefaults": s.with_defaults,
            "globs": s.globs,
        }));
    }
    if let Some(j) = jit {
        items.push(json!({
            "mode": "jit",
            "withDefaults": j.with_defaults,
            "globs": j.globs,
        }));
    }
    if let Some(d) = dep_outputs {
        let mut obj = Map::new();
        obj.insert("mode".to_string(), json!("dependencyOutputs"));
        if let Some(from) = &d.from {
            obj.insert("from".to_string(), json!(from));
        }
        obj.insert("globs".to_string(), json!(d.globs));
        items.push(Value::Object(obj));
    }
    items
}

#[derive(Debug, Clone, PartialEq)]
enum CiSpec {
    Enabled(bool),
    Options {
        provider: &'static str,
        attempts: u64,
    },
}

impl CiSpec {
    fn to_json(&self) -> Value {
        match self {
            Self::Enabled(b) => json!(b),
            Self::Options { provider, attempts } => {
                json!({ "provider": provider, "attempts": attempts })
            }
        }
    }

    fn to_config(&self) -> ExperimentalCIConfig {
        match self {
            Self::Enabled(b) => ExperimentalCIConfig::Enabled(*b),
            Self::Options { provider, attempts } => {
                let mut map = Map::new();
                map.insert("provider".to_string(), json!(provider));
                map.insert("attempts".to_string(), json!(attempts));
                ExperimentalCIConfig::Options(map)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum CommandSpec {
    OptOut,
    Argv(Vec<&'static str>),
    PerToolchain(Vec<(&'static str, Vec<&'static str>)>),
}

impl CommandSpec {
    fn to_json(&self) -> Value {
        match self {
            Self::OptOut => Value::Null,
            Self::Argv(items) => json!(items),
            Self::PerToolchain(entries) => {
                let mut map = Map::new();
                for (k, v) in entries {
                    map.insert((*k).to_string(), json!(v));
                }
                Value::Object(map)
            }
        }
    }

    fn canonicalize(&self) -> ExpectedCommand {
        match self {
            Self::OptOut => ExpectedCommand::OptOut,
            Self::Argv(items) => {
                ExpectedCommand::Argv(items.iter().map(|s| (*s).to_string()).collect())
            }
            Self::PerToolchain(entries) => ExpectedCommand::PerToolchain(
                entries
                    .iter()
                    .map(|(k, v)| {
                        let canonical = match *k {
                            "typescript" | "js" | "ts" => "javascript",
                            other => other,
                        };
                        (
                            canonical.to_string(),
                            v.iter().map(|s| (*s).to_string()).collect(),
                        )
                    })
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpectedCommand {
    OptOut,
    Argv(Vec<String>),
    PerToolchain(Vec<(String, Vec<String>)>),
}

impl ExpectedCommand {
    fn from_processed(cmd: &ProcessedCommand) -> Self {
        match cmd {
            ProcessedCommand::OptOut(_) => Self::OptOut,
            ProcessedCommand::Argv(v) => Self::Argv(v.as_inner().clone()),
            ProcessedCommand::PerToolchain(v) => Self::PerToolchain(v.as_inner().clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
struct TaskSpec {
    extends: Option<bool>,
    description: Option<&'static str>,
    tags: ListSpec,
    cache: Option<bool>,
    depends_on: ListSpec,
    env: ListSpec,
    inputs: InputsSpec,
    pass_through_env: ListSpec,
    persistent: Option<bool>,
    interruptible: Option<bool>,
    outputs: ListSpec,
    output_logs: Option<OutputLogsMode>,
    interactive: Option<bool>,
    env_mode: Option<EnvMode>,
    with: ListSpec,
    experimental_ci: Option<CiSpec>,
    command: Option<CommandSpec>,
}

impl TaskSpec {
    fn has_config_beyond_extends(&self) -> bool {
        self.description.is_some()
            || self.tags.is_present()
            || self.cache.is_some()
            || self.depends_on.is_present()
            || self.env.is_present()
            || self.inputs.is_present()
            || self.pass_through_env.is_present()
            || self.persistent.is_some()
            || self.interruptible.is_some()
            || self.outputs.is_present()
            || self.output_logs.is_some()
            || self.interactive.is_some()
            || self.env_mode.is_some()
            || self.with.is_present()
            || self.experimental_ci.is_some()
            || self.command.is_some()
    }

    fn is_excluded(&self) -> bool {
        self.extends == Some(false) && !self.has_config_beyond_extends()
    }

    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(extends) = self.extends {
            obj.insert("extends".to_string(), json!(extends));
        }
        if let Some(description) = self.description {
            obj.insert("description".to_string(), json!(description));
        }
        if let Some(tags) = self.tags.to_json() {
            obj.insert("tags".to_string(), tags);
        }
        if let Some(cache) = self.cache {
            obj.insert("cache".to_string(), json!(cache));
        }
        if let Some(depends_on) = self.depends_on.to_json() {
            obj.insert("dependsOn".to_string(), depends_on);
        }
        if let Some(env) = self.env.to_json() {
            obj.insert("env".to_string(), env);
        }
        if let Some(inputs) = self.inputs.to_json() {
            obj.insert("inputs".to_string(), inputs);
        }
        if let Some(pass_through_env) = self.pass_through_env.to_json() {
            obj.insert("passThroughEnv".to_string(), pass_through_env);
        }
        if let Some(persistent) = self.persistent {
            obj.insert("persistent".to_string(), json!(persistent));
        }
        if let Some(interruptible) = self.interruptible {
            obj.insert("interruptible".to_string(), json!(interruptible));
        }
        if let Some(outputs) = self.outputs.to_json() {
            obj.insert("outputs".to_string(), outputs);
        }
        if let Some(output_logs) = self.output_logs {
            obj.insert("outputLogs".to_string(), json!(output_logs));
        }
        if let Some(interactive) = self.interactive {
            obj.insert("interactive".to_string(), json!(interactive));
        }
        if let Some(env_mode) = self.env_mode {
            obj.insert("envMode".to_string(), json!(env_mode.to_string()));
        }
        if let Some(with) = self.with.to_json() {
            obj.insert("with".to_string(), with);
        }
        if let Some(ci) = &self.experimental_ci {
            obj.insert("experimentalCI".to_string(), ci.to_json());
        }
        if let Some(cmd) = &self.command {
            obj.insert("command".to_string(), cmd.to_json());
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone)]
struct ExpectedInputsState {
    default: bool,
    globs: Vec<String>,
    jit_default: bool,
    jit_globs: Vec<String>,
    dep_outputs: Option<(Option<Vec<String>>, Vec<String>)>,
    legacy_startup: bool,
    structured_startup: bool,
}

impl ExpectedInputsState {
    fn empty() -> Self {
        Self {
            default: false,
            globs: Vec::new(),
            jit_default: false,
            jit_globs: Vec::new(),
            dep_outputs: None,
            legacy_startup: false,
            structured_startup: false,
        }
    }

    fn includes_default_files(&self) -> bool {
        self.default || (self.globs.is_empty() && self.jit_globs.is_empty() && !self.jit_default)
    }

    fn apply(prev: Option<Self>, spec: &InputsSpec) -> Option<Self> {
        match spec {
            InputsSpec::Omitted => prev,
            InputsSpec::ReplaceEmpty => Some(Self::empty()),
            InputsSpec::ReplaceLegacy { default, globs } => Some(Self {
                default: *default,
                globs: globs.iter().map(|s| (*s).to_string()).collect(),
                jit_default: false,
                jit_globs: Vec::new(),
                dep_outputs: None,
                legacy_startup: *default || !globs.is_empty(),
                structured_startup: false,
            }),
            InputsSpec::ExtendLegacy { default, globs, .. } => {
                let mut base = prev.unwrap_or_else(Self::empty);
                base.default = base.includes_default_files() || *default;
                base.globs.extend(globs.iter().map(|s| (*s).to_string()));
                base.legacy_startup = base.legacy_startup || *default || !globs.is_empty();
                Some(base)
            }
            InputsSpec::ReplaceStructured {
                startup,
                jit,
                dep_outputs,
            } => Some(Self {
                default: startup.as_ref().is_some_and(|s| s.with_defaults),
                globs: startup
                    .as_ref()
                    .map(|s| s.globs.iter().map(|g| (*g).to_string()).collect())
                    .unwrap_or_default(),
                jit_default: jit.as_ref().is_some_and(|j| j.with_defaults),
                jit_globs: jit
                    .as_ref()
                    .map(|j| j.globs.iter().map(|g| (*g).to_string()).collect())
                    .unwrap_or_default(),
                dep_outputs: dep_outputs.as_ref().map(|d| {
                    (
                        d.from
                            .as_ref()
                            .map(|f| f.iter().map(|s| (*s).to_string()).collect()),
                        d.globs.iter().map(|g| (*g).to_string()).collect(),
                    )
                }),
                legacy_startup: false,
                structured_startup: startup.is_some(),
            }),
            InputsSpec::ExtendStructured {
                startup,
                jit,
                dep_outputs,
                ..
            } => {
                let mut base = prev.unwrap_or_else(Self::empty);
                let other_default = startup.as_ref().is_some_and(|s| s.with_defaults);
                base.default = base.includes_default_files() || other_default;
                if let Some(s) = startup {
                    base.globs.extend(s.globs.iter().map(|g| (*g).to_string()));
                    base.structured_startup = true;
                }
                if let Some(j) = jit {
                    base.jit_default = base.jit_default || j.with_defaults;
                    base.jit_globs
                        .extend(j.globs.iter().map(|g| (*g).to_string()));
                }
                if let Some(d) = dep_outputs {
                    base.dep_outputs = Some((
                        d.from
                            .as_ref()
                            .map(|f| f.iter().map(|s| (*s).to_string()).collect()),
                        d.globs.iter().map(|g| (*g).to_string()).collect(),
                    ));
                }
                Some(base)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum ExpectedResolveError {
    InteractiveNoCacheable { source_path: String },
    InterruptibleButNotPersistent { source_path: String },
    DuplicateStartupInput,
}

#[derive(Debug, Clone)]
struct ExpectedTaskOutcome {
    description: Option<String>,
    command: Option<ExpectedCommand>,
    raw_depends_on: Option<Vec<String>>,
    raw_outputs: Option<Vec<String>>,
    depends_on_sources: Vec<(String, String)>,
    with_sources: Option<Vec<(String, String)>>,
    resolved: Result<TaskDefinition, ExpectedResolveError>,
}

fn apply_ordered_list(prev: Option<Vec<String>>, spec: &ListSpec) -> Option<Vec<String>> {
    match spec {
        ListSpec::Omitted => prev,
        ListSpec::Replace(items) => Some(items.iter().map(|s| (*s).to_string()).collect()),
        ListSpec::Extend { items, .. } => {
            let mut acc = prev.unwrap_or_default();
            acc.extend(items.iter().map(|s| (*s).to_string()));
            Some(acc)
        }
    }
}

fn apply_spanned_ordered_list(
    prev: Option<Vec<(String, String)>>,
    spec: &ListSpec,
    layer_path: &str,
) -> Option<Vec<(String, String)>> {
    match spec {
        ListSpec::Omitted => prev,
        ListSpec::Replace(items) => Some(
            items
                .iter()
                .map(|s| ((*s).to_string(), layer_path.to_string()))
                .collect(),
        ),
        ListSpec::Extend { items, .. } => {
            let mut acc = prev.unwrap_or_default();
            acc.extend(
                items
                    .iter()
                    .map(|s| ((*s).to_string(), layer_path.to_string())),
            );
            Some(acc)
        }
    }
}

/// Intentional contract difference: `env` and `passThroughEnv` sort on single
/// layer / replace (without deduplicating), and sort + deduplicate on
/// `$TURBO_EXTENDS$` merge.
fn apply_env_list(prev: Option<Vec<String>>, spec: &ListSpec) -> Option<Vec<String>> {
    match spec {
        ListSpec::Omitted => prev,
        ListSpec::Replace(items) => {
            let mut v: Vec<String> = items.iter().map(|s| (*s).to_string()).collect();
            v.sort();
            Some(v)
        }
        ListSpec::Extend { items, .. } => {
            let mut acc = prev.unwrap_or_default();
            acc.extend(items.iter().map(|s| (*s).to_string()));
            acc.sort();
            acc.dedup();
            Some(acc)
        }
    }
}

/// Independent oracle computing the expected `TaskConfig` and `TaskDefinition`
/// (or cross-layer diagnostic with exact originating file) directly from plain
/// `(layer_path, TaskSpec)` specs, without calling production merge helpers.
fn compute_expected_task(
    layers: &[(&str, &TaskSpec)],
    turbo_root: &RelativeUnixPath,
) -> ExpectedTaskOutcome {
    let mut description: Option<String> = None;
    let mut tags: Option<Vec<String>> = None;
    let mut cache: Option<bool> = None;
    let mut depends_on: Option<Vec<(String, String)>> = None;
    let mut env: Option<Vec<String>> = None;
    let mut inputs: Option<ExpectedInputsState> = None;
    let mut pass_through_env: Option<Vec<String>> = None;
    let mut persistent: Option<bool> = None;
    let mut interruptible: Option<(bool, String)> = None;
    let mut outputs: Option<Vec<String>> = None;
    let mut output_logs: Option<OutputLogsMode> = None;
    let mut interactive: Option<(bool, String)> = None;
    let mut env_mode: Option<EnvMode> = None;
    let mut with: Option<Vec<(String, String)>> = None;
    let mut experimental_ci: Option<ExperimentalCIConfig> = None;
    let mut command: Option<ExpectedCommand> = None;

    for (path, spec) in layers {
        if let Some(d) = spec.description {
            description = Some(d.to_string());
        }
        tags = apply_ordered_list(tags, &spec.tags);
        if let Some(c) = spec.cache {
            cache = Some(c);
        }
        depends_on = apply_spanned_ordered_list(depends_on, &spec.depends_on, path);
        env = apply_env_list(env, &spec.env);
        inputs = ExpectedInputsState::apply(inputs, &spec.inputs);
        pass_through_env = apply_env_list(pass_through_env, &spec.pass_through_env);
        if let Some(p) = spec.persistent {
            persistent = Some(p);
        }
        if let Some(i) = spec.interruptible {
            interruptible = Some((i, (*path).to_string()));
        }
        outputs = apply_ordered_list(outputs, &spec.outputs);
        if let Some(o) = spec.output_logs {
            output_logs = Some(o);
        }
        if let Some(i) = spec.interactive {
            interactive = Some((i, (*path).to_string()));
        }
        if let Some(m) = spec.env_mode {
            env_mode = Some(m);
        }
        with = apply_spanned_ordered_list(with, &spec.with, path);
        if let Some(ci) = &spec.experimental_ci {
            experimental_ci = Some(ci.to_config());
        }
        if let Some(cmd) = &spec.command {
            command = Some(cmd.canonicalize());
        }
    }

    let raw_depends_on = depends_on
        .as_ref()
        .map(|items| items.iter().map(|(v, _)| v.clone()).collect());
    let depends_on_sources = depends_on.clone().unwrap_or_default();
    let with_sources = with.clone();
    let raw_outputs = outputs.clone();

    let resolved_cache = cache.unwrap_or(true);
    let resolved_interactive = interactive.as_ref().map(|(v, _)| *v).unwrap_or(false);
    let resolved_persistent = persistent.unwrap_or(false);
    let resolved_interruptible = interruptible.as_ref().map(|(v, _)| *v).unwrap_or(false);

    let resolved = if let Some((true, source_path)) = &interactive
        && resolved_cache
    {
        Err(ExpectedResolveError::InteractiveNoCacheable {
            source_path: source_path.clone(),
        })
    } else if let Some((true, source_path)) = &interruptible
        && !resolved_persistent
    {
        Err(ExpectedResolveError::InterruptibleButNotPersistent {
            source_path: source_path.clone(),
        })
    } else if let Some(ref inp) = inputs
        && inp.legacy_startup
        && inp.structured_startup
    {
        Err(ExpectedResolveError::DuplicateStartupInput)
    } else {
        let mut inclusions = Vec::new();
        let mut exclusions = Vec::new();
        if let Some(raw_out) = outputs {
            for glob in raw_out {
                let resolved_glob = expand_glob(&glob, turbo_root);
                if let Some(excl) = resolved_glob.strip_prefix('!') {
                    exclusions.push(excl.to_string());
                } else {
                    inclusions.push(resolved_glob);
                }
            }
            inclusions.sort();
            exclusions.sort();
        }

        let mut topo_deps: Vec<Spanned<TaskName<'static>>> = Vec::new();
        let mut task_deps: Vec<Spanned<TaskName<'static>>> = Vec::new();
        if let Some(deps) = depends_on {
            for (raw_dep, _) in deps {
                if let Some(topo) = raw_dep.strip_prefix('^') {
                    topo_deps.push(Spanned::new(TaskName::from(topo.to_string())));
                } else {
                    task_deps.push(Spanned::new(TaskName::from(raw_dep)));
                }
            }
        }
        task_deps.sort_by(|a, b| a.value.cmp(&b.value));
        topo_deps.sort_by(|a, b| a.value.cmp(&b.value));

        let resolved_inputs = match inputs {
            None => TaskInputs::default(),
            Some(inp) => {
                let globs: Vec<String> = inp
                    .globs
                    .iter()
                    .map(|g| expand_glob(g, turbo_root))
                    .collect();
                let jit_globs: Vec<String> = inp
                    .jit_globs
                    .iter()
                    .map(|g| expand_glob(g, turbo_root))
                    .collect();
                let dependency_outputs =
                    inp.dep_outputs
                        .map(|(from, d_globs)| DependencyOutputsInput {
                            from,
                            globs: d_globs.iter().map(|g| expand_glob(g, turbo_root)).collect(),
                        });
                let eager =
                    inp.default || !globs.is_empty() || (!inp.jit_default && jit_globs.is_empty());
                TaskInputs {
                    globs,
                    derived_globs: Vec::new(),
                    default: inp.default,
                    jit_globs,
                    jit_default: inp.jit_default,
                    dependency_outputs,
                    eager,
                }
            }
        };

        Ok(TaskDefinition {
            tags: tags.unwrap_or_default(),
            outputs: TaskOutputs {
                inclusions,
                exclusions,
            },
            cache: resolved_cache,
            topological_dependencies: topo_deps,
            task_dependencies: task_deps,
            env: env.unwrap_or_default(),
            inputs: resolved_inputs,
            pass_through_env,
            output_logs: output_logs.unwrap_or_default(),
            persistent: resolved_persistent,
            interruptible: resolved_interruptible,
            interactive: resolved_interactive,
            env_mode,
            with: with.map(|items| {
                items
                    .into_iter()
                    .map(|(name, _)| Spanned::new(TaskName::from(name)))
                    .collect()
            }),
            experimental_ci,
            command: None,
            added_args: Vec::new(),
            cargo_test_binaries: Default::default(),
            cargo_test_libraries: Default::default(),
            cargo_test_execution_filter: None,
        })
    };

    ExpectedTaskOutcome {
        description,
        command,
        raw_depends_on,
        raw_outputs,
        depends_on_sources,
        with_sources,
        resolved,
    }
}

fn assert_merged_matches_expected(
    merged: TaskConfig,
    expected: &ExpectedTaskOutcome,
    turbo_root: &RelativeUnixPath,
) -> Result<(), TestCaseError> {
    prop_assert_eq!(
        merged
            .description
            .as_ref()
            .map(|d| d.as_inner().as_str().to_string()),
        expected.description.clone()
    );
    prop_assert_eq!(
        merged.command.as_ref().map(ExpectedCommand::from_processed),
        expected.command.clone()
    );

    let actual_raw_deps = merged.depends_on.as_ref().map(|deps| {
        deps.value
            .iter()
            .map(|entry| {
                let e = entry.as_inner();
                if e.is_topological() {
                    format!("^{}", e.task())
                } else {
                    e.task().to_string()
                }
            })
            .collect::<Vec<_>>()
    });
    prop_assert_eq!(actual_raw_deps, expected.raw_depends_on.clone());

    if let Some(deps) = &merged.depends_on {
        let actual_dep_sources: Vec<(String, String)> = deps
            .value
            .iter()
            .map(|entry| {
                let e = entry.as_inner();
                let name = if e.is_topological() {
                    format!("^{}", e.task())
                } else {
                    e.task().to_string()
                };
                let path = entry.path.as_deref().unwrap_or("").to_string();
                (name, path)
            })
            .collect();
        prop_assert_eq!(actual_dep_sources, expected.depends_on_sources.clone());
        for entry in &deps.value {
            let (span, text) = entry.span_and_text("turbo.json");
            let e = entry.as_inner();
            let raw = if e.is_topological() {
                format!("\"^{}\"", e.task())
            } else {
                format!("\"{}\"", e.task())
            };
            prop_assert_eq!(span_slice(span, &text), raw.as_str());
        }
    }

    let actual_raw_outputs = merged.outputs.as_ref().map(|outputs| {
        outputs
            .value
            .iter()
            .map(|g| g.resolve(turbo_root))
            .collect::<Vec<_>>()
    });
    let expected_raw_outputs = expected.raw_outputs.as_ref().map(|outputs| {
        outputs
            .iter()
            .map(|g| expand_glob(g, turbo_root))
            .collect::<Vec<_>>()
    });
    prop_assert_eq!(actual_raw_outputs, expected_raw_outputs);

    if let Some(with_items) = &merged.with {
        let actual_with_sources: Vec<(String, String)> = with_items
            .value
            .iter()
            .map(|entry| {
                (
                    entry.as_inner().to_string(),
                    entry.path.as_deref().unwrap_or("").to_string(),
                )
            })
            .collect();
        prop_assert_eq!(Some(actual_with_sources), expected.with_sources.clone());
        for entry in &with_items.value {
            let (span, text) = entry.span_and_text("turbo.json");
            let raw = format!("\"{}\"", entry.as_inner());
            prop_assert_eq!(span_slice(span, &text), raw.as_str());
        }
    } else {
        prop_assert_eq!(expected.with_sources.clone(), None);
    }

    match (&expected.resolved, merged.resolve(turbo_root)) {
        (Ok(exp_def), Ok(act_def)) => {
            prop_assert_eq!(&act_def.tags, &exp_def.tags);
            prop_assert_eq!(&act_def.outputs, &exp_def.outputs);
            prop_assert_eq!(act_def.cache, exp_def.cache);
            prop_assert_eq!(
                act_def
                    .topological_dependencies
                    .iter()
                    .map(|d| d.as_inner().to_string())
                    .collect::<Vec<_>>(),
                exp_def
                    .topological_dependencies
                    .iter()
                    .map(|d| d.as_inner().to_string())
                    .collect::<Vec<_>>()
            );
            prop_assert_eq!(
                act_def
                    .task_dependencies
                    .iter()
                    .map(|d| d.as_inner().to_string())
                    .collect::<Vec<_>>(),
                exp_def
                    .task_dependencies
                    .iter()
                    .map(|d| d.as_inner().to_string())
                    .collect::<Vec<_>>()
            );
            prop_assert_eq!(&act_def.env, &exp_def.env);
            prop_assert_eq!(&act_def.inputs, &exp_def.inputs);
            prop_assert_eq!(&act_def.pass_through_env, &exp_def.pass_through_env);
            prop_assert_eq!(act_def.output_logs, exp_def.output_logs);
            prop_assert_eq!(act_def.persistent, exp_def.persistent);
            prop_assert_eq!(act_def.interruptible, exp_def.interruptible);
            prop_assert_eq!(act_def.interactive, exp_def.interactive);
            prop_assert_eq!(act_def.env_mode, exp_def.env_mode);
            prop_assert_eq!(
                act_def.with.as_ref().map(|items| items
                    .iter()
                    .map(|t| t.as_inner().to_string())
                    .collect::<Vec<_>>()),
                exp_def.with.as_ref().map(|items| items
                    .iter()
                    .map(|t| t.as_inner().to_string())
                    .collect::<Vec<_>>())
            );
            prop_assert_eq!(&act_def.experimental_ci, &exp_def.experimental_ci);
            prop_assert_eq!(&act_def.command, &exp_def.command);
        }
        (
            Err(ExpectedResolveError::InteractiveNoCacheable { source_path }),
            Err(Error::InteractiveNoCacheable { span, text }),
        ) => {
            prop_assert_eq!(text.name(), source_path.as_str());
            prop_assert_eq!(span_slice(span, &text), "true");
        }
        (
            Err(ExpectedResolveError::InterruptibleButNotPersistent { source_path }),
            Err(Error::InterruptibleButNotPersistent { span, text }),
        ) => {
            prop_assert_eq!(text.name(), source_path.as_str());
            prop_assert_eq!(span_slice(span, &text), "true");
        }
        (Err(ExpectedResolveError::DuplicateStartupInput), Err(Error::StructuredInput { .. })) => {}
        (exp, act) => {
            prop_assert!(
                false,
                "resolve outcome mismatch:\nexpected: {exp:?}\nactual:   {act:?}"
            );
        }
    }

    Ok(())
}

struct MapLoader {
    configs: HashMap<PackageName, TurboJson>,
}

impl<'a> ChainLoader<'a> for &'a MapLoader {
    type Error = Error;

    fn load(&self, package: &PackageName) -> Result<Option<&'a TurboJson>, Self::Error> {
        Ok(self.configs.get(package))
    }
}

fn parse_root_config(tasks: &BTreeMap<String, TaskSpec>) -> TurboJson {
    let mut task_map = Map::new();
    for (name, spec) in tasks {
        task_map.insert(name.clone(), spec.to_json());
    }
    let value = json!({
        "futureFlags": {
            "experimentalTaskCommand": true,
            "experimentalCargoWorkspaces": true
        },
        "tasks": task_map
    });
    let json_text = serde_json::to_string(&value).unwrap();
    let raw: RawTurboJson = RawRootTurboJson::parse(&json_text, "turbo.json")
        .unwrap()
        .try_into()
        .unwrap();
    TurboJson::try_from(raw).unwrap()
}

fn parse_package_config(
    package: &str,
    extends: &[String],
    tasks: &BTreeMap<String, TaskSpec>,
) -> TurboJson {
    let mut task_map = Map::new();
    for (name, spec) in tasks {
        task_map.insert(name.clone(), spec.to_json());
    }
    let value = json!({
        "extends": extends,
        "tasks": task_map
    });
    let path = config_path(package);
    let json_text = serde_json::to_string(&value).unwrap();
    let raw: RawTurboJson = RawPackageTurboJson::parse(&json_text, &path)
        .unwrap()
        .into();
    let mut config = TurboJson::try_from(raw).unwrap();
    config.future_flags = all_future_flags();
    config
}

fn collect_task_configs_from_chain(chain: &[&TurboJson], task_id: &TaskId<'_>) -> Vec<TaskConfig> {
    let keys = TaskKeys::new(task_id, None);
    let mut definitions = Vec::new();
    for config in chain.iter().rev() {
        for (raw, _) in keys.matches(config, true).rev() {
            let reset = raw
                .extends
                .as_ref()
                .is_some_and(|extends| !*extends.as_inner());
            if !task_is_excluded(raw) {
                definitions.push(
                    TaskConfig::from_raw(raw.clone(), &config.future_flags)
                        .expect("generated raw task is valid"),
                );
            }
            if reset {
                definitions.reverse();
                return definitions;
            }
        }
    }
    definitions.reverse();
    definitions
}

#[derive(Debug, Clone)]
struct PackageConfigSpec {
    name: &'static str,
    extends: Vec<String>,
    tasks: BTreeMap<String, TaskSpec>,
}

#[derive(Debug, Clone)]
struct WorkspaceDagSpec {
    root_tasks: BTreeMap<String, TaskSpec>,
    packages: Vec<PackageConfigSpec>,
    target: &'static str,
    target_has_config: bool,
}

fn reachable_packages(spec: &WorkspaceDagSpec) -> HashSet<String> {
    let by_name: HashMap<&str, &PackageConfigSpec> =
        spec.packages.iter().map(|p| (p.name, p)).collect();
    let mut seen = HashSet::new();
    if !spec.target_has_config {
        seen.insert("//".to_string());
        return seen;
    }
    let mut stack = vec![spec.target.to_string()];
    while let Some(node) = stack.pop() {
        if !seen.insert(node.clone()) {
            continue;
        }
        if let Some(pkg) = by_name.get(node.as_str()) {
            for parent in &pkg.extends {
                stack.push(parent.clone());
            }
        }
    }
    seen
}

fn check_workspace_dag(spec: &WorkspaceDagSpec) -> Result<(), TestCaseError> {
    let mut configs = HashMap::new();
    configs.insert(PackageName::Root, parse_root_config(&spec.root_tasks));
    for pkg in &spec.packages {
        if pkg.name == spec.target && !spec.target_has_config {
            continue;
        }
        configs.insert(
            PackageName::from(pkg.name),
            parse_package_config(pkg.name, &pkg.extends, &pkg.tasks),
        );
    }
    let loader = MapLoader { configs };
    let resolver = ConfigResolver::new(&loader, Validator::new());
    let target_pkg = PackageName::from(spec.target);

    let chain = resolver
        .chain(&target_pkg)
        .expect("valid DAG must resolve a chain");
    let chain_names: Vec<String> = chain
        .iter()
        .map(|cfg| {
            let path = cfg.path().unwrap().as_ref();
            if path == "turbo.json" {
                "//".to_string()
            } else {
                path.strip_prefix("packages/")
                    .unwrap()
                    .strip_suffix("/turbo.json")
                    .unwrap()
                    .to_string()
            }
        })
        .collect();

    // Structural chain invariants: exact reachability set, no duplicates,
    // root first, target last, and declared sibling extends order preserved.
    let expected_reachable = reachable_packages(spec);
    let actual_set: HashSet<String> = chain_names.iter().cloned().collect();
    prop_assert_eq!(actual_set.len(), chain_names.len());
    prop_assert_eq!(&actual_set, &expected_reachable);
    prop_assert_eq!(chain_names.first().map(String::as_str), Some("//"));

    let by_name: HashMap<&str, &PackageConfigSpec> =
        spec.packages.iter().map(|p| (p.name, p)).collect();
    let positions: HashMap<&str, usize> = chain_names
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.as_str(), idx))
        .collect();

    if spec.target_has_config {
        prop_assert_eq!(chain_names.last().map(String::as_str), Some(spec.target));
        let target_spec = by_name[spec.target];
        let mut seen_siblings = HashSet::new();
        let mut prev_pos = None;
        for ext in &target_spec.extends {
            if seen_siblings.insert(ext.as_str()) {
                let pos = positions[ext.as_str()];
                if let Some(prev) = prev_pos {
                    prop_assert!(
                        prev < pos,
                        "target extends order violated: {ext} at {pos} after {prev} in \
                         {chain_names:?}"
                    );
                }
                prop_assert!(pos < positions[spec.target]);
                prev_pos = Some(pos);
            }
        }
    } else {
        prop_assert_eq!(&chain_names, &vec!["//".to_string()]);
    }

    // Independent task_names oracle along the resolved chain order.
    let mut expected_active: HashSet<TaskName<'static>> = HashSet::new();
    let mut expected_defined: HashSet<TaskName<'static>> = HashSet::new();
    let mut expected_task_names_err: Option<String> = None;

    for layer_name in &chain_names {
        let tasks = if layer_name == "//" {
            &spec.root_tasks
        } else {
            &by_name[layer_name.as_str()].tasks
        };
        let is_target = layer_name == spec.target;
        for (name, task_spec) in tasks {
            let task_name = TaskName::from(name.clone());
            if task_spec.extends == Some(false) {
                if is_target && !expected_defined.contains(&task_name) {
                    expected_task_names_err = Some(name.clone());
                    break;
                }
                if task_spec.is_excluded() {
                    expected_active.remove(&task_name);
                } else {
                    expected_active.insert(task_name.clone());
                    expected_defined.insert(task_name);
                }
            } else {
                expected_active.insert(task_name.clone());
                expected_defined.insert(task_name);
            }
        }
        if expected_task_names_err.is_some() {
            break;
        }
    }

    let actual_task_names = resolver.task_names(&target_pkg, &HashSet::new());
    match (expected_task_names_err, actual_task_names) {
        (Some(missing_task), Err(ChainError::TaskNotInExtendsChain(err))) => {
            if let Error::TaskNotInExtendsChain {
                task_name,
                span,
                text,
                ..
            } = *err
            {
                // Note: HashMap/BTreeMap iteration order can pick a different
                // missing task if multiple exist in target; verify whichever
                // was reported is genuinely an invalid `extends: false` with a
                // valid source span pointing at `"false"`.
                let _ = missing_task;
                prop_assert!(by_name[spec.target].tasks.contains_key(&task_name));
                let expected_path = config_path(spec.target);
                prop_assert_eq!(text.name(), expected_path.as_str());
                prop_assert_eq!(span_slice(span, &text), "false");
            } else {
                prop_assert!(false, "expected TaskNotInExtendsChain, got {err:?}");
            }
        }
        (None, Ok(actual_names)) => {
            prop_assert_eq!(actual_names, expected_active);
        }
        (exp, act) => {
            prop_assert!(
                false,
                "task_names mismatch:\nexpected err: {exp:?}\nactual:       {act:?}"
            );
        }
    }

    // Independent lookup + field-by-field TaskConfig/TaskDefinition oracle for
    // every task in TASK_ALPHABET.
    let turbo_root = path_to_root(spec.target);
    for &task in TASK_ALPHABET {
        let task_id_str = format!("{}#{task}", spec.target);
        let task_id = TaskId::try_from(task_id_str.as_str()).unwrap();
        let task_name = TaskName::from(task_id_str.as_str()).into_owned();

        let mut matched_layers: Vec<(String, &TaskSpec)> = Vec::new();
        let mut expected_lookup = TaskLookup::NotFound;

        for layer_name in &chain_names {
            let matched = if layer_name == "//" {
                spec.root_tasks
                    .get(&task_id_str)
                    .or_else(|| spec.root_tasks.get(task))
            } else {
                by_name[layer_name.as_str()].tasks.get(task)
            };
            if let Some(layer_spec) = matched {
                if layer_spec.extends == Some(false) {
                    matched_layers.clear();
                    if layer_spec.is_excluded() {
                        expected_lookup = TaskLookup::Excluded;
                    } else {
                        matched_layers.push((config_path(layer_name), layer_spec));
                        expected_lookup = TaskLookup::Defined;
                    }
                } else {
                    matched_layers.push((config_path(layer_name), layer_spec));
                    expected_lookup = TaskLookup::Defined;
                }
            }
        }

        let actual_lookup = resolver
            .lookup(&target_pkg, &task_name, &task_id)
            .expect("lookup on valid DAG succeeds");
        prop_assert_eq!(actual_lookup, expected_lookup);

        let collected = collect_task_configs_from_chain(&chain, &task_id);
        match expected_lookup {
            TaskLookup::NotFound | TaskLookup::Excluded => {
                prop_assert!(collected.is_empty());
            }
            TaskLookup::Defined => {
                prop_assert_eq!(collected.len(), matched_layers.len());
                let merged: TaskConfig = collected.into_iter().collect();
                let layer_refs: Vec<(&str, &TaskSpec)> = matched_layers
                    .iter()
                    .map(|(p, s)| (p.as_str(), *s))
                    .collect();
                let expected_outcome = compute_expected_task(&layer_refs, turbo_root);
                assert_merged_matches_expected(merged, &expected_outcome, turbo_root)?;
            }
        }
    }

    Ok(())
}

// --- Proptest strategies ---

fn list_strategy(pool: &'static [&'static str]) -> impl Strategy<Value = ListSpec> {
    let items = prop::collection::vec(prop::sample::select(pool), 0..=4);
    prop_oneof![
        3 => Just(ListSpec::Omitted),
        2 => items.clone().prop_map(ListSpec::Replace),
        2 => (items, 0usize..=4).prop_map(|(items, marker_pos)| ListSpec::Extend {
            items,
            marker_pos,
        }),
    ]
}

fn inputs_strategy() -> impl Strategy<Value = InputsSpec> {
    const LEGACY_GLOBS: &[&str] = &[
        "src/**",
        "lib/**",
        "!src/ignored.ts",
        "$TURBO_ROOT$/shared.json",
        "!$TURBO_ROOT$/README.md",
    ];
    const POS_GLOBS: &[&str] = &["src/**", "lib/**", "$TURBO_ROOT$/shared.json"];
    const DEP_FROM: &[&str] = &["codegen", "build"];

    let legacy_globs = prop::collection::vec(prop::sample::select(LEGACY_GLOBS), 0..=3);
    let pos_globs = prop::collection::vec(prop::sample::select(POS_GLOBS), 0..=2);

    let structured_startup = prop::option::of((any::<bool>(), pos_globs.clone()).prop_map(
        |(with_defaults, globs)| StructuredStartupSpec {
            with_defaults,
            globs,
        },
    ));
    let structured_jit = prop::option::of((any::<bool>(), pos_globs.clone()).prop_map(
        |(with_defaults, globs)| StructuredJitSpec {
            with_defaults,
            globs,
        },
    ));
    let dep_outputs = prop::option::of(
        (
            prop::option::of(prop::collection::vec(prop::sample::select(DEP_FROM), 0..=2)),
            pos_globs,
        )
            .prop_map(|(from, globs)| DepOutputsSpec { from, globs }),
    );

    prop_oneof![
        3 => Just(InputsSpec::Omitted),
        1 => Just(InputsSpec::ReplaceEmpty),
        2 => (any::<bool>(), legacy_globs.clone())
            .prop_map(|(default, globs)| InputsSpec::ReplaceLegacy { default, globs }),
        2 => (any::<bool>(), legacy_globs, 0usize..=4).prop_map(
            |(default, globs, marker_pos)| InputsSpec::ExtendLegacy {
                default,
                globs,
                marker_pos,
            }
        ),
        1 => (
            structured_startup.clone(),
            structured_jit.clone(),
            dep_outputs.clone()
        )
            .prop_map(|(startup, jit, dep_outputs)| InputsSpec::ReplaceStructured {
                startup,
                jit,
                dep_outputs,
            }),
        1 => (structured_startup, structured_jit, dep_outputs, 0usize..=4).prop_map(
            |(startup, jit, dep_outputs, marker_pos)| InputsSpec::ExtendStructured {
                startup,
                jit,
                dep_outputs,
                marker_pos,
            }
        ),
    ]
}

fn command_strategy(is_root_unscoped: bool) -> impl Strategy<Value = Option<CommandSpec>> {
    let argv_pool: &[&[&str]] = &[&["vitest", "run"], &["cargo", "test"], &["echo", "ok"]];
    let argv = prop::sample::select(argv_pool).prop_map(|s| CommandSpec::Argv(s.to_vec()));
    if is_root_unscoped {
        let per_tc = prop_oneof![
            Just(CommandSpec::PerToolchain(vec![(
                "javascript",
                vec!["vitest"]
            )])),
            Just(CommandSpec::PerToolchain(vec![
                ("typescript", vec!["vitest", "run"]),
                ("rust", vec!["cargo", "test"]),
            ])),
        ];
        prop_oneof![
            4 => Just(None),
            2 => argv.prop_map(Some),
            1 => per_tc.prop_map(Some),
        ]
        .boxed()
    } else {
        prop_oneof![
            4 => Just(None),
            2 => argv.prop_map(Some),
            1 => Just(Some(CommandSpec::OptOut)),
        ]
        .boxed()
    }
}

fn task_spec_strategy(
    allow_extends: bool,
    is_root_unscoped: bool,
) -> impl Strategy<Value = TaskSpec> {
    const DESCRIPTIONS: &[&str] = &["build app", "run lint", "fast check"];
    const TAGS: &[&str] = &["web", "ci", "slow", ""];
    const DEPS: &[&str] = &["build", "lint", "^build", "^lint", "p0#build"];
    const ENVS: &[&str] = &["Z_VAR", "A_VAR", "M_VAR", "!SECRET", "NEXT_*"];
    const OUTPUTS: &[&str] = &[
        "dist/**",
        "build/**",
        "!dist/cache/**",
        "$TURBO_ROOT$/out/**",
        "!$TURBO_ROOT$/out/tmp/**",
    ];
    const WITHS: &[&str] = &["web#dev", "api#serve", "watch"];
    const OUTPUT_LOGS: &[OutputLogsMode] = &[
        OutputLogsMode::Full,
        OutputLogsMode::None,
        OutputLogsMode::HashOnly,
        OutputLogsMode::NewOnly,
        OutputLogsMode::ErrorsOnly,
    ];
    const ENV_MODES: &[EnvMode] = &[EnvMode::Loose, EnvMode::Strict];
    const CI_SPECS: &[CiSpec] = &[
        CiSpec::Enabled(true),
        CiSpec::Enabled(false),
        CiSpec::Options {
            provider: "github",
            attempts: 2,
        },
        CiSpec::Options {
            provider: "vercel",
            attempts: 3,
        },
    ];

    let extends_strat = if allow_extends {
        prop_oneof![5 => Just(None), 1 => Just(Some(true)), 2 => Just(Some(false))].boxed()
    } else {
        Just(None).boxed()
    };

    let part_a = (
        extends_strat,
        prop::option::of(prop::sample::select(DESCRIPTIONS)),
        list_strategy(TAGS),
        prop::option::of(any::<bool>()),
        list_strategy(DEPS),
        list_strategy(ENVS),
        inputs_strategy(),
        list_strategy(ENVS),
    );
    let part_b = (
        prop::option::of(any::<bool>()),
        prop::option::of(any::<bool>()),
        list_strategy(OUTPUTS),
        prop::option::of(prop::sample::select(OUTPUT_LOGS)),
        prop::option::of(any::<bool>()),
        prop::option::of(prop::sample::select(ENV_MODES)),
        list_strategy(WITHS),
        prop::option::of(prop::sample::select(CI_SPECS)),
        command_strategy(is_root_unscoped),
    );

    (part_a, part_b).prop_map(
        |(
            (extends, description, tags, cache, depends_on, env, inputs, pass_through_env),
            (
                persistent,
                interruptible,
                outputs,
                output_logs,
                interactive,
                env_mode,
                with,
                experimental_ci,
                command,
            ),
        )| {
            TaskSpec {
                extends,
                description,
                tags,
                cache,
                depends_on,
                env,
                inputs,
                pass_through_env,
                persistent,
                interruptible,
                outputs,
                output_logs,
                interactive,
                env_mode,
                with,
                experimental_ci,
                command,
            }
        },
    )
}

/// Generates a valid workspace DAG (root + 1..=4 packages) where every package
/// extends `"//"` first followed by any chosen ordered subset of earlier
/// packages, naturally exercising linear chains, multi-parent diamonds, and
/// nested-preset deferring.
fn workspace_dag_strategy() -> impl Strategy<Value = WorkspaceDagSpec> {
    (1usize..=PACKAGE_NAMES.len()).prop_flat_map(|pkg_count| {
        let target = PACKAGE_NAMES[pkg_count - 1];
        let scoped_key = format!("{target}#build");

        let root_unscoped = prop::collection::btree_map(
            prop::sample::select(TASK_ALPHABET).prop_map(str::to_string),
            task_spec_strategy(false, true),
            0..=TASK_ALPHABET.len(),
        );
        let root_scoped = prop::option::of(task_spec_strategy(false, false));

        let pkg_strats: Vec<_> = (0..pkg_count)
            .map(|idx| {
                let name = PACKAGE_NAMES[idx];
                let earlier: Vec<String> = PACKAGE_NAMES[..idx]
                    .iter()
                    .map(|p| (*p).to_string())
                    .collect();
                let extends_strat = if earlier.is_empty() {
                    Just(vec!["//".to_string()]).boxed()
                } else {
                    Just(earlier)
                        .prop_shuffle()
                        .prop_flat_map(|shuffled| {
                            let len = shuffled.len();
                            (0..=len).prop_map(move |take| {
                                let mut ext = Vec::with_capacity(take + 1);
                                ext.push("//".to_string());
                                ext.extend(shuffled[..take].iter().cloned());
                                ext
                            })
                        })
                        .boxed()
                };
                let tasks_strat = prop::collection::btree_map(
                    prop::sample::select(TASK_ALPHABET).prop_map(str::to_string),
                    task_spec_strategy(true, false),
                    0..=TASK_ALPHABET.len(),
                );
                (extends_strat, tasks_strat).prop_map(move |(extends, tasks)| PackageConfigSpec {
                    name,
                    extends,
                    tasks,
                })
            })
            .collect();

        (
            root_unscoped,
            root_scoped,
            pkg_strats,
            prop_oneof![4 => Just(true), 1 => Just(false)],
        )
            .prop_map(
                move |(mut root_tasks, scoped_build, packages, target_has_config)| {
                    if let Some(scoped) = scoped_build {
                        root_tasks.insert(scoped_key.clone(), scoped);
                    }
                    WorkspaceDagSpec {
                        root_tasks,
                        packages,
                        target,
                        target_has_config,
                    }
                },
            )
    })
}

#[derive(Debug, Clone)]
struct CyclicGraphSpec {
    /// `(package_name, extends_list)` for each workspace package.
    packages: Vec<(String, Vec<String>)>,
    start: String,
}

fn cyclic_graph_strategy() -> impl Strategy<Value = CyclicGraphSpec> {
    (0usize..=2, 1usize..=4, 0usize..=1).prop_flat_map(|(prefix_len, cycle_len, valid_siblings)| {
        let total_cycle_and_prefix = prefix_len + cycle_len;
        (
            prop::collection::vec(0usize..=2, total_cycle_and_prefix),
            0usize..cycle_len,
        )
            .prop_map(move |(insert_positions, entry_offset)| {
                let mut packages: Vec<(String, Vec<String>)> = Vec::new();
                let sibling_names: Vec<String> =
                    (0..valid_siblings).map(|i| format!("valid-{i}")).collect();
                for sibling in &sibling_names {
                    packages.push((sibling.clone(), vec!["//".to_string()]));
                }

                let prefix_names: Vec<String> =
                    (0..prefix_len).map(|i| format!("pre-{i}")).collect();
                let cycle_names: Vec<String> = (0..cycle_len).map(|i| format!("cyc-{i}")).collect();

                for i in 0..prefix_len {
                    let next = if i + 1 < prefix_len {
                        prefix_names[i + 1].clone()
                    } else {
                        cycle_names[entry_offset].clone()
                    };
                    let mut ext = vec!["//".to_string()];
                    ext.extend(sibling_names.iter().cloned());
                    let pos = (insert_positions[i] % ext.len()).max(1);
                    ext.insert(pos.min(ext.len()), next);
                    packages.push((prefix_names[i].clone(), ext));
                }

                for i in 0..cycle_len {
                    let next = cycle_names[(i + 1) % cycle_len].clone();
                    let mut ext = vec!["//".to_string()];
                    if i == 0 {
                        ext.extend(sibling_names.iter().cloned());
                    }
                    let pos = (insert_positions[prefix_len + i] % ext.len()).max(1);
                    ext.insert(pos.min(ext.len()), next);
                    packages.push((cycle_names[i].clone(), ext));
                }

                let start = prefix_names
                    .first()
                    .cloned()
                    .unwrap_or_else(|| cycle_names[entry_offset].clone());

                CyclicGraphSpec { packages, start }
            })
    })
}

fn check_cyclic_graph(spec: &CyclicGraphSpec) -> Result<(), TestCaseError> {
    let mut configs = HashMap::new();
    configs.insert(PackageName::Root, parse_root_config(&BTreeMap::new()));
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    for (name, ext) in &spec.packages {
        edges.insert(name.clone(), ext.clone());
        configs.insert(
            PackageName::from(name.as_str()),
            parse_package_config(name, ext, &BTreeMap::new()),
        );
    }

    let loader = MapLoader { configs };
    let resolver = ConfigResolver::new(&loader, Validator::new());
    let start_pkg = PackageName::from(spec.start.as_str());

    let err = resolver
        .chain(&start_pkg)
        .expect_err("cyclic extends must fail");
    match err {
        ChainError::CyclicExtends(cycle_err) => {
            prop_assert!(cycle_err.cycle.len() >= 2);
            prop_assert_eq!(cycle_err.cycle.first(), cycle_err.cycle.last());

            let unique_nodes: HashSet<&String> = cycle_err.cycle[..cycle_err.cycle.len() - 1]
                .iter()
                .collect();
            prop_assert_eq!(unique_nodes.len(), cycle_err.cycle.len() - 1);

            for pair in cycle_err.cycle.windows(2) {
                let from = &pair[0];
                let to = &pair[1];
                prop_assert!(
                    edges.get(from).is_some_and(|targets| targets.contains(to)),
                    "reported cycle edge {from} -> {to} is not in graph {edges:?}"
                );
            }

            prop_assert!(
                cycle_err
                    .to_string()
                    .contains(&cycle_err.cycle.join(" -> "))
            );

            let closer = &cycle_err.cycle[cycle_err.cycle.len() - 2];
            let back_target = cycle_err.cycle.last().unwrap();
            let expected_path = config_path(closer);
            prop_assert_eq!(cycle_err.text.name(), expected_path.as_str());
            let slice = span_slice(cycle_err.span, &cycle_err.text);
            prop_assert!(
                slice.contains(&format!("\"{back_target}\"")),
                "cycle span slice {slice:?} should contain back-edge target {back_target:?}"
            );
        }
        other => {
            prop_assert!(false, "expected CyclicExtends, got {other:?}");
        }
    }

    let task_id_str = format!("{}#build", spec.start);
    let task_id = TaskId::try_from(task_id_str.as_str()).unwrap();
    let task_name = TaskName::from(task_id_str.as_str()).into_owned();
    prop_assert!(matches!(
        resolver.lookup(&start_pkg, &task_name, &task_id),
        Err(ChainError::CyclicExtends(_))
    ));
    prop_assert!(matches!(
        resolver.task_names(&start_pkg, &HashSet::new()),
        Err(ChainError::CyclicExtends(_))
    ));

    Ok(())
}

// --- Exhaustive finite-domain tables & pinned intentional-difference checks
// ---

#[test]
fn exhaustive_has_config_beyond_extends_and_task_is_excluded() {
    let bare_cases = [(None, false), (Some(true), false), (Some(false), true)];
    for (extends_flag, expected_excluded) in bare_cases {
        let raw = RawTaskDefinition {
            extends: extends_flag.map(Spanned::new),
            ..Default::default()
        };
        assert!(
            !raw.has_config_beyond_extends(),
            "raw extends={extends_flag:?}"
        );
        assert_eq!(
            task_is_excluded(&raw),
            expected_excluded,
            "task_is_excluded extends={extends_flag:?}"
        );
        let processed = TaskConfig::from_raw(raw, &all_future_flags()).unwrap();
        assert!(
            !processed.has_config_beyond_extends(),
            "processed extends={extends_flag:?}"
        );
    }

    let one_field_raws: [(&str, RawTaskDefinition); 16] = [
        (
            "description",
            RawTaskDefinition {
                description: Some(Spanned::new(UnescapedString::from("desc"))),
                ..Default::default()
            },
        ),
        (
            "tags",
            RawTaskDefinition {
                tags: Some(vec![]),
                ..Default::default()
            },
        ),
        (
            "cache",
            RawTaskDefinition {
                cache: Some(Spanned::new(false)),
                ..Default::default()
            },
        ),
        (
            "depends_on",
            RawTaskDefinition {
                depends_on: Some(Spanned::new(vec![])),
                ..Default::default()
            },
        ),
        (
            "env",
            RawTaskDefinition {
                env: Some(vec![]),
                ..Default::default()
            },
        ),
        (
            "inputs",
            RawTaskDefinition {
                inputs: Some(vec![]),
                ..Default::default()
            },
        ),
        (
            "pass_through_env",
            RawTaskDefinition {
                pass_through_env: Some(vec![]),
                ..Default::default()
            },
        ),
        (
            "persistent",
            RawTaskDefinition {
                persistent: Some(Spanned::new(false)),
                ..Default::default()
            },
        ),
        (
            "interruptible",
            RawTaskDefinition {
                interruptible: Some(Spanned::new(false)),
                ..Default::default()
            },
        ),
        (
            "outputs",
            RawTaskDefinition {
                outputs: Some(vec![]),
                ..Default::default()
            },
        ),
        (
            "output_logs",
            RawTaskDefinition {
                output_logs: Some(Spanned::new(OutputLogsMode::Full)),
                ..Default::default()
            },
        ),
        (
            "interactive",
            RawTaskDefinition {
                interactive: Some(Spanned::new(false)),
                ..Default::default()
            },
        ),
        (
            "env_mode",
            RawTaskDefinition {
                env_mode: Some(Spanned::new(EnvMode::Loose)),
                ..Default::default()
            },
        ),
        (
            "with",
            RawTaskDefinition {
                with: Some(vec![]),
                ..Default::default()
            },
        ),
        (
            "experimental_ci",
            RawTaskDefinition {
                experimental_ci: Some(Spanned::new(ExperimentalCIConfig::Enabled(true))),
                ..Default::default()
            },
        ),
        (
            "command",
            RawTaskDefinition {
                command: Some(Spanned::new(RawCommand::OptOut)),
                ..Default::default()
            },
        ),
    ];

    for (field_name, mut raw) in one_field_raws {
        assert!(
            raw.has_config_beyond_extends(),
            "RawTaskDefinition.{field_name} must count as config beyond extends"
        );
        raw.extends = Some(Spanned::new(false));
        assert!(
            !task_is_excluded(&raw),
            "RawTaskDefinition.{field_name} with extends: false must not be excluded"
        );
        let processed = TaskConfig::from_raw(raw, &all_future_flags()).unwrap();
        assert!(
            processed.has_config_beyond_extends(),
            "TaskConfig.{field_name} must count as config beyond extends"
        );
    }

    // Also verify `TaskConfig::from_raw` handles every non-empty payload shape.
    let populated = RawTaskDefinition {
        inputs: Some(vec![Spanned::new(RawTaskInput::String(
            UnescapedString::from("src/**"),
        ))]),
        ..Default::default()
    };
    assert!(
        TaskConfig::from_raw(populated, &all_future_flags())
            .unwrap()
            .has_config_beyond_extends()
    );
}

#[test]
fn exhaustive_inputs_default_preservation_on_extend() {
    let parents: &[(&str, InputsSpec, bool)] = &[
        ("omitted", InputsSpec::Omitted, true),
        ("explicit_empty", InputsSpec::ReplaceEmpty, true),
        (
            "turbo_default",
            InputsSpec::ReplaceLegacy {
                default: true,
                globs: vec![],
            },
            true,
        ),
        (
            "explicit_startup_globs",
            InputsSpec::ReplaceLegacy {
                default: false,
                globs: vec!["src/**"],
            },
            false,
        ),
        (
            "jit_only_globs",
            InputsSpec::ReplaceStructured {
                startup: None,
                jit: Some(StructuredJitSpec {
                    with_defaults: false,
                    globs: vec!["gen/**"],
                }),
                dep_outputs: None,
            },
            false,
        ),
        (
            "jit_with_defaults",
            InputsSpec::ReplaceStructured {
                startup: None,
                jit: Some(StructuredJitSpec {
                    with_defaults: true,
                    globs: vec![],
                }),
                dep_outputs: None,
            },
            false,
        ),
        (
            "dep_outputs_only",
            InputsSpec::ReplaceStructured {
                startup: None,
                jit: None,
                dep_outputs: Some(DepOutputsSpec {
                    from: Some(vec!["codegen"]),
                    globs: vec!["dist/**"],
                }),
            },
            true,
        ),
    ];

    let children: &[(&str, InputsSpec, bool)] = &[
        (
            "extends_marker_only",
            InputsSpec::ExtendLegacy {
                default: false,
                globs: vec![],
                marker_pos: 0,
            },
            false,
        ),
        (
            "extends_with_glob",
            InputsSpec::ExtendLegacy {
                default: false,
                globs: vec!["lib/**"],
                marker_pos: 0,
            },
            false,
        ),
        (
            "extends_with_default_and_glob",
            InputsSpec::ExtendLegacy {
                default: true,
                globs: vec!["lib/**"],
                marker_pos: 1,
            },
            true,
        ),
        (
            "extends_with_structured_jit",
            InputsSpec::ExtendStructured {
                startup: None,
                jit: Some(StructuredJitSpec {
                    with_defaults: false,
                    globs: vec!["jit/**"],
                }),
                dep_outputs: None,
                marker_pos: 0,
            },
            false,
        ),
    ];

    let turbo_root = RelativeUnixPath::new("../..").unwrap();
    for (p_name, p_inputs, parent_includes_default) in parents {
        for (c_name, c_inputs, child_has_default) in children {
            let p_spec = TaskSpec {
                inputs: p_inputs.clone(),
                ..Default::default()
            };
            let c_spec = TaskSpec {
                inputs: c_inputs.clone(),
                ..Default::default()
            };

            let root = parse_root_config(&BTreeMap::from([("build".to_string(), p_spec.clone())]));
            let pkg = parse_package_config(
                "app",
                &["//".to_string()],
                &BTreeMap::from([("build".to_string(), c_spec.clone())]),
            );
            let p_cfg = TaskConfig::from_raw(
                root.tasks[&TaskName::from("build")].as_inner().clone(),
                &all_future_flags(),
            )
            .unwrap();
            let c_cfg = TaskConfig::from_raw(
                pkg.tasks[&TaskName::from("build")].as_inner().clone(),
                &all_future_flags(),
            )
            .unwrap();

            let merged = TaskConfig::from_iter([p_cfg, c_cfg]);
            let expected = compute_expected_task(
                &[
                    ("turbo.json", &p_spec),
                    ("packages/app/turbo.json", &c_spec),
                ],
                turbo_root,
            );
            let expected_default = *parent_includes_default || *child_has_default;
            assert_eq!(
                merged.inputs.as_ref().unwrap().value.default,
                expected_default,
                "parent={p_name} child={c_name}"
            );
            assert_merged_matches_expected(merged, &expected, turbo_root).unwrap();
        }
    }
}

#[test]
fn exhaustive_intentional_field_differences_and_non_commutativity() {
    let turbo_root = RelativeUnixPath::new("../..").unwrap();

    // 1. `TaskConfig::from_iter` empty & single-task identity, and `merge`
    // intentionally leaves `extends` untouched.
    assert_eq!(TaskConfig::from_iter(Vec::new()), TaskConfig::default());
    let single_only = TaskConfig {
        cache: Some(Spanned::new(true)),
        persistent: Some(Spanned::new(false)),
        ..Default::default()
    };
    assert_eq!(TaskConfig::from_iter([single_only.clone()]), single_only);
    let mut base_with_extends = TaskConfig {
        extends: Some(Spanned::new(true)),
        cache: Some(Spanned::new(true)),
        ..Default::default()
    };
    base_with_extends.merge(TaskConfig {
        extends: Some(Spanned::new(false)),
        cache: Some(Spanned::new(false)),
        ..Default::default()
    });
    assert_eq!(base_with_extends.extends, Some(Spanned::new(true)));
    assert_eq!(base_with_extends.cache, Some(Spanned::new(false)));

    // 2. Intentional difference: `env` and `passThroughEnv` keep sorted
    // duplicates on single-layer replace, but sort + dedup on `$TURBO_EXTENDS$`.
    // Also `passThroughEnv` distinguishes `None` vs `Some([])` vs extending
    // `None` (which becomes `Some([])`).
    let single_dup = TaskSpec {
        env: ListSpec::Replace(vec!["Z_ENV", "A_ENV", "A_ENV"]),
        pass_through_env: ListSpec::Replace(vec!["B_PT", "A_PT", "A_PT"]),
        ..Default::default()
    };
    let root = parse_root_config(&BTreeMap::from([("build".to_string(), single_dup)]));
    let single_cfg = TaskConfig::from_raw(
        root.tasks[&TaskName::from("build")].as_inner().clone(),
        &all_future_flags(),
    )
    .unwrap();
    let single_def = single_cfg.clone().resolve(turbo_root).unwrap();
    assert_eq!(single_def.env, vec!["A_ENV", "A_ENV", "Z_ENV"]);
    assert_eq!(
        single_def.pass_through_env,
        Some(vec!["A_PT".into(), "A_PT".into(), "B_PT".into()])
    );

    let ext_only = TaskSpec {
        env: ListSpec::Extend {
            items: vec![],
            marker_pos: 0,
        },
        pass_through_env: ListSpec::Extend {
            items: vec!["A_PT", "C_PT"],
            marker_pos: 0,
        },
        ..Default::default()
    };
    let pkg = parse_package_config(
        "app",
        &["//".to_string()],
        &BTreeMap::from([("build".to_string(), ext_only)]),
    );
    let ext_cfg = TaskConfig::from_raw(
        pkg.tasks[&TaskName::from("build")].as_inner().clone(),
        &all_future_flags(),
    )
    .unwrap();
    let merged_env_def = TaskConfig::from_iter([single_cfg, ext_cfg])
        .resolve(turbo_root)
        .unwrap();
    assert_eq!(merged_env_def.env, vec!["A_ENV", "Z_ENV"]);
    assert_eq!(
        merged_env_def.pass_through_env,
        Some(vec!["A_PT".into(), "B_PT".into(), "C_PT".into()])
    );

    // Omitted `passThroughEnv` -> None; explicit `[]` -> Some([]); extending
    // omitted `passThroughEnv` -> Some([]).
    let none_def = TaskConfig::default().resolve(turbo_root).unwrap();
    assert_eq!(none_def.pass_through_env, None);
    assert_eq!(none_def.with, None);

    let empty_pkg = parse_package_config(
        "app",
        &["//".to_string()],
        &BTreeMap::from([(
            "build".to_string(),
            TaskSpec {
                pass_through_env: ListSpec::Replace(vec![]),
                with: ListSpec::Replace(vec![]),
                ..Default::default()
            },
        )]),
    );
    let empty_def = TaskConfig::from_raw(
        empty_pkg.tasks[&TaskName::from("build")].as_inner().clone(),
        &all_future_flags(),
    )
    .unwrap()
    .resolve(turbo_root)
    .unwrap();
    assert_eq!(empty_def.pass_through_env, Some(vec![]));
    assert_eq!(empty_def.with, Some(vec![]));

    let ext_from_none_pkg = parse_package_config(
        "app",
        &["//".to_string()],
        &BTreeMap::from([(
            "build".to_string(),
            TaskSpec {
                pass_through_env: ListSpec::Extend {
                    items: vec![],
                    marker_pos: 0,
                },
                with: ListSpec::Extend {
                    items: vec![],
                    marker_pos: 0,
                },
                ..Default::default()
            },
        )]),
    );
    let ext_from_none_cfg = TaskConfig::from_raw(
        ext_from_none_pkg.tasks[&TaskName::from("build")]
            .as_inner()
            .clone(),
        &all_future_flags(),
    )
    .unwrap();
    let ext_from_none_def = TaskConfig::from_iter([TaskConfig::default(), ext_from_none_cfg])
        .resolve(turbo_root)
        .unwrap();
    assert_eq!(ext_from_none_def.pass_through_env, Some(vec![]));
    assert_eq!(ext_from_none_def.with, Some(vec![]));

    // 3. Root-level `$TURBO_EXTENDS$` without a parent is stripped, preserving
    // order, duplicates, and empty-string labels.
    let root_marker = parse_root_config(&BTreeMap::from([(
        "build".to_string(),
        TaskSpec {
            tags: ListSpec::Extend {
                items: vec!["root", "", "root"],
                marker_pos: 1,
            },
            ..Default::default()
        },
    )]));
    let root_marker_def = TaskConfig::from_raw(
        root_marker.tasks[&TaskName::from("build")]
            .as_inner()
            .clone(),
        &all_future_flags(),
    )
    .unwrap()
    .resolve(RelativeUnixPath::new(".").unwrap())
    .unwrap();
    assert_eq!(root_marker_def.tags, vec!["root", "", "root"]);

    // 4. Non-commutativity of ordered `extends` (`[//, base1, base2]` vs
    // `[//, base2, base1]`) affects both replaced scalars and ordered lists
    // (`tags`, `with`, `inputs.globs`).
    let base1_spec = TaskSpec {
        cache: Some(true),
        tags: ListSpec::Extend {
            items: vec!["b1", "shared"],
            marker_pos: 0,
        },
        with: ListSpec::Extend {
            items: vec!["w1"],
            marker_pos: 0,
        },
        inputs: InputsSpec::ExtendLegacy {
            default: false,
            globs: vec!["src/**", "!src/a.ts"],
            marker_pos: 0,
        },
        ..Default::default()
    };
    let base2_spec = TaskSpec {
        cache: Some(false),
        tags: ListSpec::Extend {
            items: vec!["b2", "shared"],
            marker_pos: 0,
        },
        with: ListSpec::Extend {
            items: vec!["w2"],
            marker_pos: 0,
        },
        inputs: InputsSpec::ExtendLegacy {
            default: false,
            globs: vec!["!src/b.ts", "lib/**"],
            marker_pos: 0,
        },
        ..Default::default()
    };
    let run_order = |extends_order: Vec<String>| {
        let loader = MapLoader {
            configs: HashMap::from([
                (PackageName::Root, parse_root_config(&BTreeMap::new())),
                (
                    PackageName::from("base1"),
                    parse_package_config(
                        "base1",
                        &["//".to_string()],
                        &BTreeMap::from([("build".to_string(), base1_spec.clone())]),
                    ),
                ),
                (
                    PackageName::from("base2"),
                    parse_package_config(
                        "base2",
                        &["//".to_string()],
                        &BTreeMap::from([("build".to_string(), base2_spec.clone())]),
                    ),
                ),
                (
                    PackageName::from("app"),
                    parse_package_config("app", &extends_order, &BTreeMap::new()),
                ),
            ]),
        };
        let resolver = ConfigResolver::new(&loader, Validator::new());
        let chain = resolver.chain(&PackageName::from("app")).unwrap();
        let task_id = TaskId::try_from("app#build").unwrap();
        TaskConfig::from_iter(collect_task_configs_from_chain(&chain, &task_id))
            .resolve(turbo_root)
            .unwrap()
    };
    let forward = run_order(vec!["//".into(), "base1".into(), "base2".into()]);
    let reverse = run_order(vec!["//".into(), "base2".into(), "base1".into()]);
    assert!(!forward.cache);
    assert!(reverse.cache);
    assert_eq!(forward.tags, vec!["b1", "shared", "b2", "shared"]);
    assert_eq!(reverse.tags, vec!["b2", "shared", "b1", "shared"]);
    assert_eq!(
        forward.inputs.globs,
        vec!["src/**", "!src/a.ts", "!src/b.ts", "lib/**"]
    );
    assert_eq!(
        reverse.inputs.globs,
        vec!["!src/b.ts", "lib/**", "src/**", "!src/a.ts"]
    );
    assert_eq!(
        forward
            .with
            .unwrap()
            .into_iter()
            .map(|t| t.into_inner().to_string())
            .collect::<Vec<_>>(),
        vec!["w1", "w2"]
    );
    assert_eq!(
        reverse
            .with
            .unwrap()
            .into_iter()
            .map(|t| t.into_inner().to_string())
            .collect::<Vec<_>>(),
        vec!["w2", "w1"]
    );

    // 5. Nested-preset deferring: explicit sibling order in `app`
    // (`[//, preset-a, preset-b]`) defers `preset-b` past `preset-a` even when
    // `preset-a` extends `preset-b`.
    let nested_loader = MapLoader {
        configs: HashMap::from([
            (PackageName::Root, parse_root_config(&BTreeMap::new())),
            (
                PackageName::from("preset-a"),
                parse_package_config(
                    "preset-a",
                    &["//".into(), "preset-b".into()],
                    &BTreeMap::from([(
                        "build".to_string(),
                        TaskSpec {
                            cache: Some(true),
                            tags: ListSpec::Extend {
                                items: vec!["from-a"],
                                marker_pos: 0,
                            },
                            ..Default::default()
                        },
                    )]),
                ),
            ),
            (
                PackageName::from("preset-b"),
                parse_package_config(
                    "preset-b",
                    &["//".into()],
                    &BTreeMap::from([(
                        "build".to_string(),
                        TaskSpec {
                            cache: Some(false),
                            tags: ListSpec::Extend {
                                items: vec!["from-b"],
                                marker_pos: 0,
                            },
                            ..Default::default()
                        },
                    )]),
                ),
            ),
            (
                PackageName::from("app"),
                parse_package_config(
                    "app",
                    &["//".into(), "preset-a".into(), "preset-b".into()],
                    &BTreeMap::new(),
                ),
            ),
        ]),
    };
    let nested_resolver = ConfigResolver::new(&nested_loader, Validator::new());
    let nested_chain = nested_resolver.chain(&PackageName::from("app")).unwrap();
    let nested_paths: Vec<&str> = nested_chain
        .iter()
        .map(|cfg| cfg.path().unwrap().as_ref())
        .collect();
    assert_eq!(
        nested_paths,
        vec![
            "turbo.json",
            "packages/preset-a/turbo.json",
            "packages/preset-b/turbo.json",
            "packages/app/turbo.json",
        ]
    );
    let nested_def = TaskConfig::from_iter(collect_task_configs_from_chain(
        &nested_chain,
        &TaskId::try_from("app#build").unwrap(),
    ))
    .resolve(turbo_root)
    .unwrap();
    assert!(!nested_def.cache);
    assert_eq!(nested_def.tags, vec!["from-a", "from-b"]);

    // 6. `inputs.dependencyOutputs` replaces atomically on `$TURBO_EXTENDS$`
    // when child specifies one, and preserves parent when child omits it;
    // extending legacy startup with structured startup fails on `resolve`,
    // while replacing succeeds.
    let parent_dep_out = TaskSpec {
        inputs: InputsSpec::ReplaceStructured {
            startup: Some(StructuredStartupSpec {
                with_defaults: false,
                globs: vec!["src/**"],
            }),
            jit: None,
            dep_outputs: Some(DepOutputsSpec {
                from: Some(vec!["codegen"]),
                globs: vec!["dist/**"],
            }),
        },
        ..Default::default()
    };
    let child_replaces_dep_out = TaskSpec {
        inputs: InputsSpec::ExtendStructured {
            startup: None,
            jit: None,
            dep_outputs: Some(DepOutputsSpec {
                from: None,
                globs: vec!["out/**"],
            }),
            marker_pos: 0,
        },
        ..Default::default()
    };
    let root = parse_root_config(&BTreeMap::from([("build".to_string(), parent_dep_out)]));
    let pkg = parse_package_config(
        "app",
        &["//".to_string()],
        &BTreeMap::from([("build".to_string(), child_replaces_dep_out)]),
    );
    let dep_out_def = TaskConfig::from_iter([
        TaskConfig::from_raw(
            root.tasks[&TaskName::from("build")].as_inner().clone(),
            &all_future_flags(),
        )
        .unwrap(),
        TaskConfig::from_raw(
            pkg.tasks[&TaskName::from("build")].as_inner().clone(),
            &all_future_flags(),
        )
        .unwrap(),
    ])
    .resolve(turbo_root)
    .unwrap();
    assert_eq!(
        dep_out_def.inputs.dependency_outputs,
        Some(DependencyOutputsInput {
            from: None,
            globs: vec!["out/**".to_string()],
        })
    );

    // 7. Cross-layer `command` merges atomically (`PerToolchain` -> `Argv` ->
    // `OptOut` -> `None` preserves `OptOut`).
    let cmd_layers = [
        (
            "turbo.json",
            TaskSpec {
                command: Some(CommandSpec::PerToolchain(vec![(
                    "typescript",
                    vec!["vitest"],
                )])),
                ..Default::default()
            },
        ),
        (
            "packages/p0/turbo.json",
            TaskSpec {
                command: Some(CommandSpec::Argv(vec!["cargo", "test"])),
                ..Default::default()
            },
        ),
        (
            "packages/p1/turbo.json",
            TaskSpec {
                command: Some(CommandSpec::OptOut),
                ..Default::default()
            },
        ),
        ("packages/app/turbo.json", TaskSpec::default()),
    ];
    let configs: Vec<TaskConfig> = cmd_layers
        .iter()
        .enumerate()
        .map(|(idx, (path, spec))| {
            let cfg = if idx == 0 {
                parse_root_config(&BTreeMap::from([("build".to_string(), spec.clone())]))
            } else {
                let pkg_name = path
                    .strip_prefix("packages/")
                    .unwrap()
                    .strip_suffix("/turbo.json")
                    .unwrap();
                parse_package_config(
                    pkg_name,
                    &["//".to_string()],
                    &BTreeMap::from([("build".to_string(), spec.clone())]),
                )
            };
            TaskConfig::from_raw(
                cfg.tasks[&TaskName::from("build")].as_inner().clone(),
                &all_future_flags(),
            )
            .unwrap()
        })
        .collect();
    assert!(matches!(
        TaskConfig::from_iter(configs[..2].to_vec()).command,
        Some(ProcessedCommand::Argv(_))
    ));
    assert!(matches!(
        TaskConfig::from_iter(configs).command,
        Some(ProcessedCommand::OptOut(_))
    ));

    // 8. Package exclusion overrides root package-qualified key (`web#build`),
    // while a later `extends` entry re-defines a task excluded by an earlier
    // entry for both `lookup` and `task_names`.
    let exclusion_loader = MapLoader {
        configs: HashMap::from([
            (
                PackageName::Root,
                parse_root_config(&BTreeMap::from([
                    (
                        "build".to_string(),
                        TaskSpec {
                            cache: Some(true),
                            ..Default::default()
                        },
                    ),
                    (
                        "web#build".to_string(),
                        TaskSpec {
                            cache: Some(false),
                            ..Default::default()
                        },
                    ),
                ])),
            ),
            (
                PackageName::from("web"),
                parse_package_config(
                    "web",
                    &["//".into()],
                    &BTreeMap::from([(
                        "build".to_string(),
                        TaskSpec {
                            extends: Some(false),
                            ..Default::default()
                        },
                    )]),
                ),
            ),
            (
                PackageName::from("base-excludes"),
                parse_package_config(
                    "base-excludes",
                    &["//".into()],
                    &BTreeMap::from([(
                        "build".to_string(),
                        TaskSpec {
                            extends: Some(false),
                            ..Default::default()
                        },
                    )]),
                ),
            ),
            (
                PackageName::from("base-defines"),
                parse_package_config(
                    "base-defines",
                    &["//".into()],
                    &BTreeMap::from([(
                        "build".to_string(),
                        TaskSpec {
                            cache: Some(false),
                            ..Default::default()
                        },
                    )]),
                ),
            ),
            (
                PackageName::from("redefined-app"),
                parse_package_config(
                    "redefined-app",
                    &["//".into(), "base-excludes".into(), "base-defines".into()],
                    &BTreeMap::new(),
                ),
            ),
        ]),
    };
    let exclusion_resolver = ConfigResolver::new(&exclusion_loader, Validator::new());
    let web_build_id = TaskId::try_from("web#build").unwrap();
    let web_build_name = TaskName::from("web#build").into_owned();
    assert_eq!(
        exclusion_resolver
            .lookup(&PackageName::from("web"), &web_build_name, &web_build_id)
            .unwrap(),
        TaskLookup::Excluded
    );
    let other_build_id = TaskId::try_from("other#build").unwrap();
    let other_build_name = TaskName::from("other#build").into_owned();
    assert_eq!(
        exclusion_resolver
            .lookup(
                &PackageName::from("other"),
                &other_build_name,
                &other_build_id
            )
            .unwrap(),
        TaskLookup::Defined
    );
    let redef_build_id = TaskId::try_from("redefined-app#build").unwrap();
    let redef_build_name = TaskName::from("redefined-app#build").into_owned();
    assert_eq!(
        exclusion_resolver
            .lookup(
                &PackageName::from("redefined-app"),
                &redef_build_name,
                &redef_build_id
            )
            .unwrap(),
        TaskLookup::Defined
    );
    assert!(
        exclusion_resolver
            .task_names(&PackageName::from("redefined-app"), &HashSet::new())
            .unwrap()
            .contains(&TaskName::from("build"))
    );
}

fn check_task_config_chain(
    root_spec: Option<TaskSpec>,
    pkg_specs: Vec<TaskSpec>,
) -> Result<(), TestCaseError> {
    let mut parsed_configs: Vec<TaskConfig> = Vec::new();
    let mut expected_layers: Vec<(String, TaskSpec)> = Vec::new();

    if let Some(root_task) = root_spec {
        let root = parse_root_config(&BTreeMap::from([("build".to_string(), root_task.clone())]));
        parsed_configs.push(
            TaskConfig::from_raw(
                root.tasks[&TaskName::from("build")].as_inner().clone(),
                &all_future_flags(),
            )
            .unwrap(),
        );
        expected_layers.push(("turbo.json".to_string(), root_task));
    }

    for (idx, pkg_task) in pkg_specs.into_iter().enumerate() {
        let pkg_name = PACKAGE_NAMES[idx];
        let pkg = parse_package_config(
            pkg_name,
            &["//".to_string()],
            &BTreeMap::from([("build".to_string(), pkg_task.clone())]),
        );
        parsed_configs.push(
            TaskConfig::from_raw(
                pkg.tasks[&TaskName::from("build")].as_inner().clone(),
                &all_future_flags(),
            )
            .unwrap(),
        );
        expected_layers.push((config_path(pkg_name), pkg_task));
    }

    let turbo_root = RelativeUnixPath::new("../..").unwrap();
    let merged = TaskConfig::from_iter(parsed_configs);
    let layer_refs: Vec<(&str, &TaskSpec)> = expected_layers
        .iter()
        .map(|(p, s)| (p.as_str(), s))
        .collect();
    let expected = compute_expected_task(&layer_refs, turbo_root);
    assert_merged_matches_expected(merged, &expected, turbo_root)
}

#[test]
fn proptest_valid_extends_dag_matches_expected_task_definitions() {
    proptest!(proptest_config(DEFAULT_DAG_CASES), |(spec in workspace_dag_strategy())| {
        check_workspace_dag(&spec)?;
    });
}

#[test]
fn proptest_task_config_chain_merge_and_resolve_matches_oracle() {
    let chain_strat = (
        prop::option::of(task_spec_strategy(false, true)),
        prop::collection::vec(task_spec_strategy(false, false), 0..=4),
    );
    proptest!(proptest_config(DEFAULT_CHAIN_CASES), |((root_spec, pkg_specs) in chain_strat)| {
        check_task_config_chain(root_spec, pkg_specs)?;
    });
}

#[test]
fn proptest_invalid_extends_cycles_report_valid_cycle_and_source_span() {
    proptest!(proptest_config(DEFAULT_CYCLE_CASES), |(spec in cyclic_graph_strategy())| {
        check_cyclic_graph(&spec)?;
    });
}

#[test]
fn proptest_missing_extends_target_preserves_source_span() {
    let missing_strat = (1usize..=3, 0usize..=2, any::<bool>());
    proptest!(proptest_config(DEFAULT_MISSING_CASES), |((prefix_len, insert_pos, root_missing) in missing_strat)| {
        let mut configs = HashMap::new();
        if !root_missing {
            configs.insert(PackageName::Root, parse_root_config(&BTreeMap::new()));
        }
        let missing_name = if root_missing { "//" } else { "ghost-pkg" };
        let leaf_idx = prefix_len - 1;
        for i in 0..prefix_len {
            let name = PACKAGE_NAMES[i];
            let mut ext = vec!["//".to_string()];
            if i < leaf_idx {
                ext.push(PACKAGE_NAMES[i + 1].to_string());
            } else if !root_missing {
                let pos = (insert_pos % 2).max(1).min(ext.len());
                ext.insert(pos, missing_name.to_string());
            }
            configs.insert(
                PackageName::from(name),
                parse_package_config(name, &ext, &BTreeMap::new()),
            );
        }

        let loader = MapLoader { configs };
        let resolver = ConfigResolver::new(&loader, Validator::new());
        let err = resolver
            .chain(&PackageName::from(PACKAGE_NAMES[0]))
            .expect_err("missing extends target must fail");
        match err {
            ChainError::MissingTurboJsonExtends(missing_err) => {
                prop_assert_eq!(missing_err.package_name.as_str(), missing_name);
                prop_assert!(missing_err.to_string().contains(missing_name));
                let expected_declarer = if root_missing {
                    PACKAGE_NAMES[0]
                } else {
                    PACKAGE_NAMES[leaf_idx]
                };
                let expected_path = config_path(expected_declarer);
                prop_assert_eq!(missing_err.text.name(), expected_path.as_str());
                let slice = span_slice(missing_err.span, &missing_err.text);
                prop_assert!(
                    slice.contains(&format!("\"{missing_name}\"")),
                    "missing extends span {slice:?} should contain {missing_name:?}"
                );
            }
            other => {
                prop_assert!(false, "expected MissingTurboJsonExtends, got {other:?}");
            }
        }
    });
}

#[test]
#[ignore = "extended inheritance DAG exploration; run with --ignored"]
fn extended_valid_extends_dag_exploration() {
    proptest!(proptest_config(EXTENDED_DAG_CASES), |(spec in workspace_dag_strategy())| {
        check_workspace_dag(&spec)?;
    });
}

#[test]
#[ignore = "extended task config chain exploration; run with --ignored"]
fn extended_task_config_chain_exploration() {
    let chain_strat = (
        prop::option::of(task_spec_strategy(false, true)),
        prop::collection::vec(task_spec_strategy(false, false), 0..=4),
    );
    proptest!(proptest_config(EXTENDED_CHAIN_CASES), |((root_spec, pkg_specs) in chain_strat)| {
        check_task_config_chain(root_spec, pkg_specs)?;
    });
}

#[test]
#[ignore = "extended invalid extends cycle exploration; run with --ignored"]
fn extended_invalid_extends_cycle_exploration() {
    proptest!(proptest_config(EXTENDED_CYCLE_CASES), |(spec in cyclic_graph_strategy())| {
        check_cyclic_graph(&spec)?;
    });
}
