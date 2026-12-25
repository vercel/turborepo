//! Processed task definition types with DSL token handling
//! Processed turbo.json types
//!
//! This module contains types that represent processed/resolved turbo.json
//! configuration after validation and normalization.

use turbopath::RelativeUnixPath;
use turborepo_errors::Spanned;
use turborepo_task_id::TaskName;
use turborepo_types::{TaskDefinition, TaskInputs};
use turborepo_unescape::UnescapedString;

use crate::{
    error::Error,
    future_flags::FutureFlags,
    raw::{RawCommand, RawStructuredInput, RawTaskDefinition, RawTaskInput, TaskConfig},
    task_fields::{
        Glob, GlobField, TURBO_DEFAULT, TURBO_EXTENDS, extract_turbo_extends, parse_depends_on,
        parse_env_patterns, parse_globs,
    },
    validator::TOPOLOGICAL_PIPELINE_DELIMITER,
};

/// A parsed value together with whether its source list contained
/// `$TURBO_EXTENDS$`. When set, merging appends to the inherited value instead
/// of replacing it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Inheritable<T> {
    pub value: T,
    pub extends: bool,
}

/// Processed inputs field with DSL detection
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProcessedInputs {
    pub globs: Vec<Glob>,
    pub default: bool,
    pub jit_globs: Vec<Glob>,
    pub jit_default: bool,
    pub dependency_outputs: Option<ProcessedDependencyOutputsInput>,
    pub legacy_startup: bool,
    pub structured_startup: bool,
    pub structured_jit: bool,
    pub structured_dependency_outputs: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessedDependencyOutputsInput {
    pub from: Option<Vec<Spanned<UnescapedString>>>,
    pub globs: Vec<Glob>,
}

impl ProcessedInputs {
    pub fn new_legacy(
        raw_globs: Vec<Spanned<UnescapedString>>,
        future_flags: &FutureFlags,
    ) -> Result<Inheritable<Self>, Error> {
        Self::new(
            raw_globs
                .into_iter()
                .map(|glob| glob.map(RawTaskInput::String))
                .collect(),
            future_flags,
        )
    }

    pub fn new(
        raw_inputs: Vec<Spanned<RawTaskInput>>,
        _future_flags: &FutureFlags,
    ) -> Result<Inheritable<Self>, Error> {
        let (processed_inputs, extends) = extract_turbo_extends(raw_inputs, |input| {
            matches!(
                input,
                RawTaskInput::String(value) if value.as_str() == TURBO_EXTENDS
            )
        });

        let mut globs = Vec::with_capacity(processed_inputs.len());
        let mut jit_globs = Vec::new();
        let mut default = false;
        let mut jit_default = false;
        let mut dependency_outputs = None;
        let mut legacy_startup = false;
        let mut structured_startup = false;
        let mut structured_jit = false;
        let mut structured_dependency_outputs = false;

        for raw_input in processed_inputs {
            let span = raw_input.to(());
            match raw_input.into_inner() {
                RawTaskInput::String(raw_glob) => {
                    legacy_startup = true;
                    if raw_glob.as_str() == TURBO_DEFAULT {
                        default = true;
                        continue;
                    }
                    globs.push(Glob::parse_input(span.map(|()| raw_glob))?);
                }
                RawTaskInput::Structured(input) => match structured_input_mode(&input, &span)? {
                    StructuredInputMode::Startup => {
                        if structured_startup {
                            return Err(structured_input_error(
                                &span,
                                "duplicate structured \"startup\" input mode".to_string(),
                            ));
                        }
                        structured_startup = true;
                        reject_from(&input, &span)?;
                        default = input.with_defaults.as_ref().is_some_and(|value| **value);
                        globs = structured_globs(input.globs, &span)?;
                        reject_negative_only_globs("startup", default, &globs, &span)?;
                    }
                    StructuredInputMode::Jit => {
                        if structured_jit {
                            return Err(structured_input_error(
                                &span,
                                "duplicate structured \"jit\" input mode".to_string(),
                            ));
                        }
                        structured_jit = true;
                        reject_from(&input, &span)?;
                        jit_default = input.with_defaults.as_ref().is_some_and(|value| **value);
                        jit_globs = structured_globs(input.globs, &span)?;
                        reject_negative_only_globs("jit", jit_default, &jit_globs, &span)?;
                    }
                    StructuredInputMode::DependencyOutputs => {
                        if structured_dependency_outputs {
                            return Err(structured_input_error(
                                &span,
                                "duplicate structured \"dependencyOutputs\" input mode".to_string(),
                            ));
                        }
                        structured_dependency_outputs = true;
                        if input.with_defaults.is_some() {
                            return Err(structured_input_error(
                                &span,
                                "withDefaults is only valid for startup or jit inputs".to_string(),
                            ));
                        }
                        dependency_outputs = Some(ProcessedDependencyOutputsInput {
                            from: input.from,
                            globs: structured_globs(input.globs, &span)?,
                        });
                    }
                },
            }
        }

        if legacy_startup && structured_startup {
            return Err(duplicate_startup_error(None));
        }

        Ok(Inheritable {
            value: ProcessedInputs {
                globs,
                default,
                jit_globs,
                jit_default,
                dependency_outputs,
                legacy_startup,
                structured_startup,
                structured_jit,
                structured_dependency_outputs,
            },
            extends,
        })
    }

    /// Resolves all globs with the given turbo_root path
    pub fn resolve(&self, turbo_root_path: &RelativeUnixPath) -> Vec<String> {
        self.globs
            .iter()
            .map(|glob| glob.resolve(turbo_root_path))
            .collect()
    }

    pub fn resolve_jit(&self, turbo_root_path: &RelativeUnixPath) -> Vec<String> {
        self.jit_globs
            .iter()
            .map(|glob| glob.resolve(turbo_root_path))
            .collect()
    }
}

enum StructuredInputMode {
    Startup,
    Jit,
    DependencyOutputs,
}

fn structured_input_mode(
    input: &RawStructuredInput,
    span: &Spanned<()>,
) -> Result<StructuredInputMode, Error> {
    let Some(mode) = input.mode.as_ref() else {
        return Err(structured_input_error(
            span,
            "Structured input entries must specify mode".to_string(),
        ));
    };

    match mode.as_str() {
        "startup" => Ok(StructuredInputMode::Startup),
        "jit" => Ok(StructuredInputMode::Jit),
        "dependencyOutputs" => Ok(StructuredInputMode::DependencyOutputs),
        unknown => Err(structured_input_error(
            &mode.to(()),
            format!("Unknown input mode \"{unknown}\""),
        )),
    }
}

fn reject_from(input: &RawStructuredInput, span: &Spanned<()>) -> Result<(), Error> {
    if input.from.is_some() {
        return Err(structured_input_error(
            span,
            "from is only valid for dependencyOutputs inputs".to_string(),
        ));
    }
    Ok(())
}

fn structured_globs(
    raw_globs: Option<Vec<Spanned<UnescapedString>>>,
    span: &Spanned<()>,
) -> Result<Vec<Glob>, Error> {
    raw_globs
        .unwrap_or_default()
        .into_iter()
        .map(|glob| {
            if matches!(glob.as_str(), TURBO_DEFAULT | TURBO_EXTENDS) {
                return Err(structured_input_error(
                    &glob.to(()),
                    format!(
                        "Sentinel string \"{}\" is not valid inside structured globs",
                        glob.as_str()
                    ),
                ));
            }
            Glob::parse_input(glob)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| match err {
            Error::AbsolutePathInConfig { .. }
            | Error::InvalidTurboRootUse { .. }
            | Error::InvalidTurboRootNeedsSlash { .. } => err,
            _ => structured_input_error(span, err.to_string()),
        })
}

fn reject_negative_only_globs(
    mode: &str,
    with_defaults: bool,
    globs: &[Glob],
    span: &Spanned<()>,
) -> Result<(), Error> {
    if !with_defaults && !globs.is_empty() && globs.iter().all(Glob::is_negated) {
        return Err(structured_input_error(
            span,
            format!("negative-only {mode} globs require withDefaults: true"),
        ));
    }
    Ok(())
}

pub fn duplicate_startup_error(span: Option<&Spanned<()>>) -> Error {
    let message = "Legacy input strings normalize to mode \"startup\", but this task also \
                   declares a structured \"startup\" input.\n\nUse either legacy startup \
                   inputs:\n\n  \"inputs\": [\"$TURBO_DEFAULT$\", \"src/**\"]\n\nOr one \
                   structured startup input:\n\n  \"inputs\": [\n    {\n      \"mode\": \
                   \"startup\",\n      \"withDefaults\": true,\n      \"globs\": [\"src/**\"]\n    \
                   }\n  ]"
        .to_string();
    match span {
        Some(span) => structured_input_error(span, message),
        None => Error::StructuredInput {
            message,
            span: None,
            text: miette::NamedSource::new("turbo.json", String::new()),
        },
    }
}

fn structured_input_error(span: &Spanned<()>, message: String) -> Error {
    let (span, text) = span.span_and_text("turbo.json");
    Error::StructuredInput {
        message,
        span,
        text,
    }
}

/// Parses one `with` entry, rejecting topological prefixes.
pub(crate) fn parse_with_entry(
    sibling: Spanned<UnescapedString>,
) -> Result<Spanned<TaskName<'static>>, Error> {
    if sibling.starts_with(TOPOLOGICAL_PIPELINE_DELIMITER) {
        let (span, text) = sibling.span_and_text("turbo.json");
        return Err(Error::InvalidTaskWith { span, text });
    }
    let (sibling, span) = sibling.split();
    Ok(span.to(TaskName::from(String::from(sibling))))
}

/// Parses the `with` list, rejecting topological prefixes and recording
/// whether the list extends inherited siblings.
pub(crate) fn parse_with(
    raw_with: Vec<Spanned<UnescapedString>>,
    _future_flags: &FutureFlags,
) -> Result<Inheritable<Vec<Spanned<TaskName<'static>>>>, Error> {
    let (processed_with, extends) =
        extract_turbo_extends(raw_with, |task| task.as_str() == TURBO_EXTENDS);

    let tasks = processed_with
        .into_iter()
        .map(parse_with_entry)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Inheritable {
        value: tasks,
        extends,
    })
}

/// The canonical toolchain ids accepted as `command` map keys, alongside
/// their accepted aliases. Kept as literals: this crate sits below the
/// toolchain registry, and these ids are stable public API.
const KNOWN_TOOLCHAINS: [&str; 4] = ["javascript", "rust", "python", "go"];
const TOOLCHAIN_ALIASES: [(&str, &str); 1] = [("typescript", "javascript")];

/// A task `command` after alias resolution and validation: the argv the
/// task runs, an explicit opt-out, or per-toolchain argv defaults keyed by
/// canonical toolchain id.
#[derive(Debug, Clone, PartialEq)]
pub enum ProcessedCommand {
    /// Explicitly no command: the task is a no-op for this package.
    OptOut(Spanned<()>),
    /// The argv to execute: program first, arguments after.
    Argv(Spanned<Vec<String>>),
    /// Per-toolchain argv defaults, in source order with canonicalized
    /// keys.
    PerToolchain(Spanned<Vec<(String, Vec<String>)>>),
}

impl ProcessedCommand {
    pub fn from_raw(raw: Spanned<RawCommand>, future_flags: &FutureFlags) -> Result<Self, Error> {
        if !future_flags.experimental_task_command {
            let (span, text) = raw.span_and_text("turbo.json");
            return Err(Error::TaskCommandRequiresFlag { span, text });
        }
        let span_marker = raw.clone().map(|_| ());
        match raw.into_inner() {
            RawCommand::OptOut => Ok(Self::OptOut(span_marker)),
            RawCommand::Argv(items) => {
                let argv = Self::validate_argv(items)?;
                Ok(Self::Argv(span_marker.map(|()| argv)))
            }
            RawCommand::PerToolchain(entries) => {
                let mut canonical_entries: Vec<(String, Vec<String>)> = Vec::new();
                for (key, argv) in entries {
                    let canonical = Self::canonical_toolchain(&key, future_flags)?;
                    if let Some((prior, _)) = canonical_entries
                        .iter()
                        .find(|(existing, _)| existing == &canonical)
                    {
                        let (span, text) = key.span_and_text("turbo.json");
                        return Err(Error::TaskCommandAliasConflict {
                            alias: key.as_inner().clone(),
                            canonical: prior.clone(),
                            span,
                            text,
                        });
                    }
                    canonical_entries.push((canonical, Self::validate_argv(argv)?));
                }
                Ok(Self::PerToolchain(span_marker.map(|()| canonical_entries)))
            }
        }
    }

    /// Resolve a `command` map key to its canonical toolchain id, erroring
    /// on unknown keys (with a did-you-mean) and on toolchains whose
    /// feature flag is off.
    fn canonical_toolchain(
        key: &Spanned<String>,
        future_flags: &FutureFlags,
    ) -> Result<String, Error> {
        let raw_key = key.as_inner().as_str();
        let canonical = TOOLCHAIN_ALIASES
            .iter()
            .find(|(alias, _)| *alias == raw_key)
            .map(|(_, canonical)| *canonical)
            .unwrap_or(raw_key);
        if !KNOWN_TOOLCHAINS.contains(&canonical) {
            let (span, text) = key.span_and_text("turbo.json");
            let hint = if raw_key == "cargo" {
                r#"Rust crates are the "rust" toolchain."#.to_string()
            } else if raw_key == "uv" {
                r#"Python packages are the "python" toolchain."#.to_string()
            } else if raw_key == "golang" {
                r#"Go modules are the "go" toolchain."#.to_string()
            } else {
                format!(
                    "Known toolchains: {}.",
                    KNOWN_TOOLCHAINS
                        .iter()
                        .map(|t| format!("{t:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Err(Error::TaskCommandUnknownToolchain {
                key: raw_key.to_string(),
                hint,
                span,
                text,
            });
        }
        let missing_flag = match canonical {
            "rust" if !future_flags.experimental_cargo_workspaces => {
                Some("experimentalCargoWorkspaces")
            }
            "python" if !future_flags.experimental_python_workspaces => {
                Some("experimentalPythonWorkspaces")
            }
            "go" if !future_flags.experimental_go_workspaces => Some("experimentalGoWorkspaces"),
            _ => None,
        };
        if let Some(flag) = missing_flag {
            let (span, text) = key.span_and_text("turbo.json");
            return Err(Error::TaskCommandToolchainRequiresFlag {
                key: raw_key.to_string(),
                flag,
                span,
                text,
            });
        }
        Ok(canonical.to_string())
    }

    /// Validate argv elements: no empty strings, no `$TURBO_EXTENDS$` (a
    /// command is atomic), and warn on shell-variable lookalikes — there is
    /// no shell, so `$VAR` is passed literally.
    fn validate_argv(items: Vec<Spanned<UnescapedString>>) -> Result<Vec<String>, Error> {
        items
            .into_iter()
            .map(|item| {
                let value = item.as_str().to_string();
                if value.is_empty() {
                    let (span, text) = item.span_and_text("turbo.json");
                    return Err(Error::TaskCommandEmptyArgument { span, text });
                }
                if value == TURBO_EXTENDS {
                    let (span, text) = item.span_and_text("turbo.json");
                    return Err(Error::TaskCommandNoExtends {
                        token: value,
                        span,
                        text,
                    });
                }
                if looks_like_shell_variable(&value) {
                    tracing::warn!(
                        "`command` arguments are not shell-interpolated; {value:?} will be passed \
                         literally"
                    );
                }
                Ok(value)
            })
            .collect()
    }
}

/// `$IDENTIFIER` or `%IDENTIFIER%`: almost always someone expecting shell
/// interpolation that does not exist.
fn looks_like_shell_variable(value: &str) -> bool {
    let unix_style = value
        .strip_prefix('$')
        .is_some_and(|rest| !rest.is_empty() && is_identifier(rest));
    let windows_style = value
        .strip_prefix('%')
        .and_then(|rest| rest.strip_suffix('%'))
        .is_some_and(|inner| !inner.is_empty() && is_identifier(inner));
    unix_style || windows_style
}

fn is_identifier(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn resolve_task_inputs(
    inputs: ProcessedInputs,
    turbo_root_path: &RelativeUnixPath,
) -> Result<TaskInputs, Error> {
    if inputs.legacy_startup && inputs.structured_startup {
        return Err(duplicate_startup_error(None));
    }

    // Resolve all globs with the turbo_root path
    // Absolute path validation was already done during glob parsing
    let globs = inputs.resolve(turbo_root_path);
    let default = inputs.default;
    let jit_globs = inputs.resolve_jit(turbo_root_path);
    let jit_default = inputs.jit_default;
    let dependency_outputs =
        inputs
            .dependency_outputs
            .map(|input| turborepo_types::DependencyOutputsInput {
                from: input.from.map(|from| {
                    from.into_iter()
                        .map(|entry| entry.into_inner().into())
                        .collect()
                }),
                globs: input
                    .globs
                    .iter()
                    .map(|glob| glob.resolve(turbo_root_path))
                    .collect(),
            });
    let eager = default || !globs.is_empty() || (!jit_default && jit_globs.is_empty());

    Ok(TaskInputs {
        globs,
        derived_globs: Vec::new(),
        default,
        jit_globs,
        jit_default,
        dependency_outputs,
        eager,
    })
}

impl TaskConfig {
    /// Resolves the merged task configuration into the engine's task
    /// definition, resolving globs against `path_to_repo_root`.
    pub fn resolve(self, path_to_repo_root: &RelativeUnixPath) -> Result<TaskDefinition, Error> {
        let outputs = self
            .outputs
            .map(|outputs| crate::task_outputs_from_processed(outputs.value, path_to_repo_root))
            .transpose()?
            .unwrap_or_default();

        let cache = self.cache.is_none_or(|c| c.into_inner());
        let interactive = self
            .interactive
            .as_ref()
            .map(|value| value.value)
            .unwrap_or_default();

        if let Some(interactive) = &self.interactive {
            let (span, text) = interactive.span_and_text("turbo.json");
            if cache && interactive.value {
                return Err(Error::InteractiveNoCacheable { span, text });
            }
        }

        let persistent = *self.persistent.unwrap_or_default();
        let interruptible = self.interruptible.unwrap_or_default();
        if *interruptible && !persistent {
            let (span, text) = interruptible.span_and_text("turbo.json");
            return Err(Error::InterruptibleButNotPersistent { span, text });
        }

        let mut topological_dependencies: Vec<Spanned<TaskName<'static>>> = Vec::new();
        let mut task_dependencies: Vec<Spanned<TaskName<'static>>> = Vec::new();
        if let Some(depends_on) = self.depends_on {
            for dependency in depends_on.value {
                let (entry, depspan) = dependency.split();
                let (task, topological) = entry.into_parts();
                if topological {
                    topological_dependencies.push(depspan.to(task));
                } else {
                    task_dependencies.push(depspan.to(task));
                }
            }
        }

        task_dependencies.sort_by(|a, b| a.value.cmp(&b.value));
        topological_dependencies.sort_by(|a, b| a.value.cmp(&b.value));

        let env = self
            .env
            .map(|env| env.value.into_iter().map(String::from).collect())
            .unwrap_or_default();

        let inputs = self
            .inputs
            .map(|inputs| resolve_task_inputs(inputs.value, path_to_repo_root))
            .transpose()?
            .unwrap_or_default();

        let pass_through_env = self
            .pass_through_env
            .map(|env| env.value.into_iter().map(String::from).collect());

        let with = self.with.map(|with_tasks| with_tasks.value);

        Ok(TaskDefinition {
            tags: self.tags.map(|tags| tags.value).unwrap_or_default(),
            outputs,
            cache,
            topological_dependencies,
            task_dependencies,
            env,
            inputs,
            pass_through_env,
            output_logs: *self.output_logs.unwrap_or_default(),
            persistent,
            interruptible: *interruptible,
            interactive,
            env_mode: self.env_mode.map(|mode| *mode.as_inner()),
            with,
            experimental_ci: self.experimental_ci.map(Spanned::into_inner),
            // Deliberately not converted here: the engine builder resolves
            // the override across the whole chain (scoped vs unscoped
            // positions, toolchain fan-out) and sets it afterward. See
            // `resolve_command_override`.
            command: None,
            // Never from turbo.json: the run adds them to an inferred command.
            added_args: Vec::new(),
            cargo_test_binaries: Default::default(),
        })
    }

    /// Creates a processed task definition from raw task
    pub fn from_raw(
        raw_task: RawTaskDefinition,
        future_flags: &FutureFlags,
    ) -> Result<Self, Error> {
        Ok(TaskConfig {
            extends: raw_task.extends,
            description: raw_task.description,
            tags: raw_task.tags.map(|tags| {
                let (tags, extends) =
                    extract_turbo_extends(tags, |tag| tag.as_str() == TURBO_EXTENDS);
                Inheritable {
                    value: tags
                        .into_iter()
                        .map(|tag| String::from(tag.into_inner()))
                        .collect(),
                    extends,
                }
            }),
            cache: raw_task.cache,
            depends_on: raw_task
                .depends_on
                .map(|deps| {
                    let (deps, extends) = parse_depends_on(deps.into_inner())?;
                    Ok::<_, Error>(Inheritable {
                        value: deps,
                        extends,
                    })
                })
                .transpose()?,
            env: raw_task
                .env
                .map(|env| {
                    let (vars, extends) = parse_env_patterns(env, "env")?;
                    Ok::<_, Error>(Inheritable {
                        value: vars,
                        extends,
                    })
                })
                .transpose()?,
            inputs: raw_task
                .inputs
                .map(|inputs| ProcessedInputs::new(inputs, future_flags))
                .transpose()?,
            pass_through_env: raw_task
                .pass_through_env
                .map(|env| {
                    let (vars, extends) = parse_env_patterns(env, "passThroughEnv")?;
                    Ok::<_, Error>(Inheritable {
                        value: vars,
                        extends,
                    })
                })
                .transpose()?,
            persistent: raw_task.persistent,
            interruptible: raw_task.interruptible,
            outputs: raw_task
                .outputs
                .map(|outputs| {
                    let (globs, extends) = parse_globs(outputs, GlobField::Outputs)?;
                    Ok::<_, Error>(Inheritable {
                        value: globs,
                        extends,
                    })
                })
                .transpose()?,
            output_logs: raw_task.output_logs,
            interactive: raw_task.interactive,
            env_mode: raw_task.env_mode,
            with: raw_task
                .with
                .map(|with| parse_with(with, future_flags))
                .transpose()?,
            experimental_ci: raw_task.experimental_ci,
            command: raw_task
                .command
                .map(|command| ProcessedCommand::from_raw(command, future_flags))
                .transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use test_case::test_case;
    use turborepo_errors::Spanned;
    use turborepo_types::ExperimentalCIConfig;
    use turborepo_unescape::UnescapedString;

    use super::*;
    use crate::task_fields::EnvPattern;

    #[test_case(&[], &[], false; "empty array clears")]
    #[test_case(&["local", "local"], &["local", "local"], false; "labels preserve duplicates")]
    #[test_case(&["$TURBO_EXTENDS$"], &[], true; "marker only")]
    #[test_case(&["local", "$TURBO_EXTENDS$", "", "local"], &["local", "", "local"], true; "shared marker semantics")]
    fn test_task_tags_processing(raw: &[&str], expected: &[&str], extends: bool) {
        let raw_task = RawTaskDefinition {
            tags: Some(
                raw.iter()
                    .map(|label| Spanned::new(UnescapedString::from(label.to_string())))
                    .collect(),
            ),
            ..Default::default()
        };
        let tags = TaskConfig::from_raw(raw_task, &FutureFlags::default())
            .unwrap()
            .tags
            .unwrap();
        assert_eq!(tags.value, expected);
        assert_eq!(tags.extends, extends);
    }

    fn command_flags() -> FutureFlags {
        FutureFlags {
            experimental_task_command: true,
            experimental_cargo_workspaces: true,
            ..Default::default()
        }
    }

    fn spanned_argv(items: &[&str]) -> Spanned<RawCommand> {
        Spanned::new(RawCommand::Argv(
            items
                .iter()
                .map(|item| Spanned::new(UnescapedString::from(item.to_string())))
                .collect(),
        ))
    }

    fn spanned_map(entries: &[(&str, &[&str])]) -> Spanned<RawCommand> {
        Spanned::new(RawCommand::PerToolchain(
            entries
                .iter()
                .map(|(key, argv)| {
                    (
                        Spanned::new(key.to_string()),
                        argv.iter()
                            .map(|item| Spanned::new(UnescapedString::from(item.to_string())))
                            .collect(),
                    )
                })
                .collect(),
        ))
    }

    #[test]
    fn test_command_requires_flag() {
        let err = ProcessedCommand::from_raw(spanned_argv(&["vitest"]), &FutureFlags::default())
            .unwrap_err();
        assert!(matches!(err, Error::TaskCommandRequiresFlag { .. }));
    }

    #[test]
    fn test_command_argv_processed() {
        let command = ProcessedCommand::from_raw(
            spanned_argv(&["cargo", "nextest", "run"]),
            &command_flags(),
        )
        .unwrap();
        let ProcessedCommand::Argv(argv) = command else {
            panic!("expected argv");
        };
        assert_eq!(argv.as_inner(), &["cargo", "nextest", "run"]);
    }

    #[test]
    fn test_command_opt_out_processed() {
        let command =
            ProcessedCommand::from_raw(Spanned::new(RawCommand::OptOut), &command_flags()).unwrap();
        assert!(matches!(command, ProcessedCommand::OptOut(_)));
    }

    #[test]
    fn test_command_alias_resolves_to_canonical() {
        let command = ProcessedCommand::from_raw(
            spanned_map(&[("typescript", &["vitest"])]),
            &command_flags(),
        )
        .unwrap();
        let ProcessedCommand::PerToolchain(entries) = command else {
            panic!("expected map");
        };
        assert_eq!(
            entries.as_inner(),
            &[("javascript".to_string(), vec!["vitest".to_string()])]
        );
    }

    #[test]
    fn test_command_alias_conflict() {
        let err = ProcessedCommand::from_raw(
            spanned_map(&[("javascript", &["vitest"]), ("typescript", &["jest"])]),
            &command_flags(),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                Error::TaskCommandAliasConflict { ref alias, ref canonical, .. }
                    if alias == "typescript" && canonical == "javascript"
            ),
            "got: {err}"
        );
    }

    #[test]
    fn test_command_unknown_toolchain_hints() {
        let err = ProcessedCommand::from_raw(spanned_map(&[("ruby", &["ruby"])]), &command_flags())
            .unwrap_err();
        assert!(
            matches!(err, Error::TaskCommandUnknownToolchain { ref hint, .. }
                if hint.contains("javascript") && hint.contains("rust")),
            "got: {err}"
        );

        let err = ProcessedCommand::from_raw(spanned_map(&[("golang", &["go"])]), &command_flags())
            .unwrap_err();
        assert!(
            matches!(err, Error::TaskCommandUnknownToolchain { ref hint, .. }
                if hint.contains(r#""go" toolchain"#)),
            "got: {err}"
        );

        // `cargo` gets a targeted correction, not accepted as an alias.
        let err = ProcessedCommand::from_raw(
            spanned_map(&[("cargo", &["cargo", "test"])]),
            &command_flags(),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::TaskCommandUnknownToolchain { ref hint, .. }
                if hint.contains(r#""rust" toolchain"#)),
            "got: {err}"
        );
    }

    #[test]
    fn test_command_rust_key_requires_cargo_flag() {
        let flags = FutureFlags {
            experimental_task_command: true,
            ..Default::default()
        };
        let err = ProcessedCommand::from_raw(spanned_map(&[("rust", &["cargo", "test"])]), &flags)
            .unwrap_err();
        assert!(matches!(
            err,
            Error::TaskCommandToolchainRequiresFlag { .. }
        ));
    }

    #[test]
    fn test_command_go_key_requires_go_flag() {
        let flags = FutureFlags {
            experimental_task_command: true,
            ..Default::default()
        };
        let err = ProcessedCommand::from_raw(spanned_map(&[("go", &["go", "test"])]), &flags)
            .unwrap_err();
        assert!(matches!(
            err,
            Error::TaskCommandToolchainRequiresFlag { .. }
        ));
    }

    #[test]
    fn test_command_rejects_empty_argument_and_extends_token() {
        let err =
            ProcessedCommand::from_raw(spanned_argv(&["cargo", ""]), &command_flags()).unwrap_err();
        assert!(matches!(err, Error::TaskCommandEmptyArgument { .. }));

        let err = ProcessedCommand::from_raw(
            spanned_argv(&["$TURBO_EXTENDS$", "cargo"]),
            &command_flags(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::TaskCommandNoExtends { .. }));
    }

    #[test]
    fn test_from_raw_carries_experimental_ci() {
        let raw_task = RawTaskDefinition {
            experimental_ci: Some(Spanned::new(ExperimentalCIConfig::Enabled(true))),
            ..Default::default()
        };

        let processed = TaskConfig::from_raw(raw_task, &FutureFlags::default()).unwrap();

        assert_eq!(
            processed.experimental_ci,
            Some(Spanned::new(ExperimentalCIConfig::Enabled(true)))
        );
        assert!(crate::HasConfigBeyondExtends::has_config_beyond_extends(
            &processed
        ));
    }

    #[test]
    fn test_resolve_task_tags_inheritance() {
        let root = crate::RawRootTurboJson::parse(
            r#"{"tasks":{"build":{"tags":["root","root"]}}}"#,
            "turbo.json",
        )
        .unwrap();
        let root_task = root
            .tasks
            .unwrap()
            .get(&TaskName::from("build"))
            .unwrap()
            .value
            .clone();
        for (config, expected) in [
            (r#"{}"#, vec!["root", "root"]),
            (
                r#"{"tags":["package","","$TURBO_EXTENDS$","package"]}"#,
                vec!["root", "root", "package", "", "package"],
            ),
            (r#"{"tags":[]}"#, vec![]),
            (r#"{"tags":["$TURBO_EXTENDS$"]}"#, vec!["root", "root"]),
            (r#"{"extends":false,"tags":["package"]}"#, vec!["package"]),
            (
                r#"{"extends":false,"tags":["$TURBO_EXTENDS$","package"]}"#,
                vec!["package"],
            ),
            (r#"{"extends":false,"tags":["$TURBO_EXTENDS$"]}"#, vec![]),
            (r#"{"extends":false,"tags":[]}"#, vec![]),
        ] {
            let package = crate::RawPackageTurboJson::parse(
                &format!(r#"{{"extends":["//"],"tasks":{{"build":{config}}}}}"#),
                "packages/web/turbo.json",
            )
            .unwrap();
            let raw = package
                .tasks
                .unwrap()
                .get(&TaskName::from("build"))
                .unwrap()
                .value
                .clone();
            let processed = TaskConfig::from_raw(raw.clone(), &FutureFlags::default()).unwrap();
            let mut merged = if raw.extends.as_ref().is_some_and(|extends| !extends.value) {
                assert!(crate::HasConfigBeyondExtends::has_config_beyond_extends(
                    &raw
                ));
                assert!(crate::HasConfigBeyondExtends::has_config_beyond_extends(
                    &processed
                ));
                TaskConfig::default()
            } else {
                TaskConfig::from_raw(root_task.clone(), &FutureFlags::default()).unwrap()
            };
            merged.merge(processed);
            let task = merged
                .resolve(RelativeUnixPath::new("../..").unwrap())
                .unwrap();
            assert_eq!(task.tags, expected, "{config}");
        }
        for (tags, expected) in [
            (r#"["$TURBO_EXTENDS$","root","root"]"#, vec!["root", "root"]),
            (r#"["$TURBO_EXTENDS$"]"#, vec![]),
        ] {
            let root = crate::RawRootTurboJson::parse(
                &format!(r#"{{"tasks":{{"build":{{"tags":{tags}}}}}}}"#),
                "turbo.json",
            )
            .unwrap();
            let raw = root
                .tasks
                .unwrap()
                .get(&TaskName::from("build"))
                .unwrap()
                .value
                .clone();
            let task = TaskConfig::from_raw(raw, &FutureFlags::default())
                .unwrap()
                .resolve(RelativeUnixPath::new(".").unwrap())
                .unwrap();
            assert_eq!(
                task.tags, expected,
                "marker must be stripped without a parent"
            );
        }
        assert!(TaskDefinition::default().tags.is_empty());
        let empty = TaskConfig::from_raw(RawTaskDefinition::default(), &FutureFlags::default())
            .unwrap()
            .resolve(RelativeUnixPath::new(".").unwrap())
            .unwrap();
        assert!(empty.tags.is_empty());
    }

    #[test]
    fn test_resolve_merged_task_config_precedence() {
        let root = crate::RawRootTurboJson::parse(
            r#"{
                "tasks": {
                    "build": {
                        "tags": ["root"],
                        "cache": false,
                        "outputs": ["dist/**"],
                        "inputs": ["src/**"],
                        "dependsOn": ["lint", "^build"]
                    }
                }
            }"#,
            "turbo.json",
        )
        .unwrap();
        let root_task = root
            .tasks
            .unwrap()
            .get(&TaskName::from("build"))
            .unwrap()
            .value
            .clone();
        let package = crate::RawPackageTurboJson::parse(
            r#"{
                "extends": ["//"],
                "tasks": {
                    "build": {
                        "tags": ["$TURBO_EXTENDS$", "package"],
                        "cache": true,
                        "outputs": ["build/**"],
                        "inputs": ["$TURBO_EXTENDS$", "lib/**"]
                    }
                }
            }"#,
            "packages/web/turbo.json",
        )
        .unwrap();
        let package_task = package
            .tasks
            .unwrap()
            .get(&TaskName::from("build"))
            .unwrap()
            .value
            .clone();

        let mut merged = TaskConfig::from_raw(root_task, &FutureFlags::default()).unwrap();
        merged.merge(TaskConfig::from_raw(package_task, &FutureFlags::default()).unwrap());
        let task = merged
            .resolve(RelativeUnixPath::new("../..").unwrap())
            .unwrap();

        assert_eq!(task.tags, vec!["root", "package"]);
        assert!(task.cache);
        assert_eq!(task.outputs.inclusions, vec!["build/**"]);
        assert_eq!(task.inputs.globs, vec!["src/**", "lib/**"]);
        assert_eq!(
            task.topological_dependencies
                .iter()
                .map(|dep| dep.as_inner().to_string())
                .collect::<Vec<_>>(),
            vec!["build"]
        );
        assert_eq!(
            task.task_dependencies
                .iter()
                .map(|dep| dep.as_inner().to_string())
                .collect::<Vec<_>>(),
            vec!["lint"]
        );
    }

    #[test]
    fn test_resolve_reports_invalid_interactive_and_interruptible_tasks() {
        let resolve = |json: &str| {
            let raw = crate::RawRootTurboJson::parse(json, "turbo.json").unwrap();
            raw.tasks
                .unwrap()
                .0
                .into_values()
                .next()
                .unwrap()
                .into_inner()
        };

        let config = TaskConfig::from_raw(
            resolve(r#"{"tasks":{"build":{"interactive":true,"cache":false}}}"#),
            &FutureFlags::default(),
        )
        .unwrap()
        .resolve(RelativeUnixPath::new(".").unwrap())
        .unwrap();
        assert!(config.interactive);
        assert!(!config.cache);

        let err = TaskConfig::from_raw(
            resolve(r#"{"tasks":{"build":{"interactive":true}}}"#),
            &FutureFlags::default(),
        )
        .unwrap()
        .resolve(RelativeUnixPath::new(".").unwrap())
        .unwrap_err();
        let Error::InteractiveNoCacheable {
            span: Some(span),
            text,
        } = err
        else {
            panic!("expected InteractiveNoCacheable with a span, got: {err:?}");
        };
        assert_eq!(
            &text.inner()[span.offset()..span.offset() + span.len()],
            "true"
        );
        assert_eq!(text.name(), "turbo.json");

        let config = TaskConfig::from_raw(
            resolve(r#"{"tasks":{"dev":{"persistent":true,"interruptible":true}}}"#),
            &FutureFlags::default(),
        )
        .unwrap()
        .resolve(RelativeUnixPath::new(".").unwrap())
        .unwrap();
        assert!(config.persistent);
        assert!(config.interruptible);

        let err = TaskConfig::from_raw(
            resolve(r#"{"tasks":{"dev":{"interruptible":true}}}"#),
            &FutureFlags::default(),
        )
        .unwrap()
        .resolve(RelativeUnixPath::new(".").unwrap())
        .unwrap_err();
        let Error::InterruptibleButNotPersistent {
            span: Some(span),
            text,
        } = err
        else {
            panic!("expected InterruptibleButNotPersistent with a span, got: {err:?}");
        };
        assert_eq!(
            &text.inner()[span.offset()..span.offset() + span.len()],
            "true"
        );
        assert_eq!(text.name(), "turbo.json");
    }

    #[test]
    fn test_processed_task_definition_resolve() {
        // Create a raw task definition with TURBO_ROOT tokens
        let raw_task = RawTaskDefinition {
            inputs: Some(vec![
                Spanned::new(RawTaskInput::String(UnescapedString::from(
                    "$TURBO_ROOT$/config.txt",
                ))),
                Spanned::new(RawTaskInput::String(UnescapedString::from("src/**/*.ts"))),
            ]),
            outputs: Some(vec![
                Spanned::new(UnescapedString::from("!$TURBO_ROOT$/README.md")),
                Spanned::new(UnescapedString::from("dist/**")),
            ]),
            ..Default::default()
        };

        // Convert to processed task definition
        let processed = TaskConfig::from_raw(raw_task, &FutureFlags::default()).unwrap();
        let turbo_root = RelativeUnixPath::new("../..").unwrap();

        let inputs = processed.inputs.as_ref().unwrap();
        let outputs = processed.outputs.as_ref().unwrap();

        // Resolve with turbo_root path
        let resolved_inputs = inputs.value.resolve(turbo_root);
        assert_eq!(resolved_inputs[0], "../../config.txt");
        assert_eq!(resolved_inputs[1], "src/**/*.ts");

        let resolved_outputs = outputs
            .value
            .iter()
            .map(|glob| glob.resolve(turbo_root))
            .collect::<Vec<_>>();
        assert_eq!(resolved_outputs[0], "!../../README.md");
        assert_eq!(resolved_outputs[1], "dist/**");
    }

    #[test]
    fn test_detects_turbo_default() {
        let raw_globs = vec![Spanned::new(UnescapedString::from(TURBO_DEFAULT))];

        let inputs = ProcessedInputs::new_legacy(raw_globs, &FutureFlags::default()).unwrap();
        assert!(inputs.value.default);
        assert!(inputs.value.globs.is_empty());
    }

    #[test]
    fn test_string_input_keeps_source_position() {
        let json = r#"{"tasks":{"build":{"inputs":["$TURBO_ROOT$config.txt"]}}}"#;
        let root = crate::RawRootTurboJson::parse(json, "turbo.json").unwrap();
        let raw_task = root
            .tasks
            .unwrap()
            .get(&TaskName::from("build"))
            .unwrap()
            .value
            .clone();
        let err = TaskConfig::from_raw(raw_task, &FutureFlags::default()).unwrap_err();
        let Error::InvalidTurboRootNeedsSlash {
            span: Some(span),
            text,
        } = err
        else {
            panic!("expected InvalidTurboRootNeedsSlash with a span, got: {err:?}");
        };
        let labeled = &text.inner()[span.offset()..span.offset() + span.len()];
        assert_eq!(labeled, "\"$TURBO_ROOT$config.txt\"");
    }

    // Test that demonstrates the extends field is properly set when the helper is
    // used
    #[test]
    fn test_processed_inputs_with_turbo_extends() {
        let raw_globs: Vec<Spanned<UnescapedString>> = vec![
            Spanned::new(UnescapedString::from("src/**")),
            Spanned::new(UnescapedString::from("$TURBO_EXTENDS$")),
            Spanned::new(UnescapedString::from("lib/**")),
        ];

        let inputs = ProcessedInputs::new_legacy(raw_globs, &FutureFlags::default()).unwrap();

        assert!(inputs.extends);
        assert_eq!(
            inputs.value.resolve(RelativeUnixPath::new(".").unwrap()),
            vec!["src/**".to_string(), "lib/**".to_string()]
        );
    }

    #[test]
    fn test_processed_env_with_turbo_extends() {
        let raw_task = RawTaskDefinition {
            env: Some(vec![
                Spanned::new(UnescapedString::from("NODE_ENV")),
                Spanned::new(UnescapedString::from("$TURBO_EXTENDS$")),
                Spanned::new(UnescapedString::from("API_KEY")),
            ]),
            ..Default::default()
        };

        let processed = TaskConfig::from_raw(raw_task, &FutureFlags::default()).unwrap();
        let env = processed.env.unwrap();
        assert!(env.extends);
        assert_eq!(
            env.value.iter().map(EnvPattern::as_str).collect::<Vec<_>>(),
            vec!["API_KEY", "NODE_ENV"]
        );
    }

    #[test]
    fn test_processed_depends_on_with_turbo_extends() {
        let raw_task = RawTaskDefinition {
            depends_on: Some(Spanned::new(vec![
                Spanned::new(UnescapedString::from("build")),
                Spanned::new(UnescapedString::from("$TURBO_EXTENDS$")),
                Spanned::new(UnescapedString::from("test")),
            ])),
            ..Default::default()
        };

        let processed = TaskConfig::from_raw(raw_task, &FutureFlags::default()).unwrap();
        let depends_on = processed.depends_on.unwrap();
        assert!(depends_on.extends);
        assert_eq!(depends_on.value.len(), 2);
    }

    #[test_case("env" ; "env")]
    #[test_case("passThroughEnv" ; "passThroughEnv")]
    fn test_task_env_lists_reject_pipeline_delimiter(field: &str) {
        let json = format!(r#"{{"tasks":{{"build":{{"{field}":["API_KEY","$SECRET"]}}}}}}"#);
        let raw = crate::RawRootTurboJson::parse(&json, "turbo.json").unwrap();
        let task = raw
            .tasks
            .unwrap()
            .0
            .into_iter()
            .next()
            .unwrap()
            .1
            .into_inner();
        let err = TaskConfig::from_raw(task, &FutureFlags::default()).unwrap_err();
        let Error::InvalidEnvPrefix(err) = err else {
            panic!("expected InvalidEnvPrefix, got: {err:?}");
        };
        assert_eq!(err.key, field);
        assert_eq!(err.value, "$SECRET");
        let span = err.span.expect("span");
        assert_eq!(
            &err.text.inner()[span.offset()..span.offset() + span.len()],
            "\"$SECRET\""
        );
        assert_eq!(err.text.name(), "turbo.json");
    }

    #[test]
    fn test_task_config_parses_valid_with_and_rejects_topological_prefix() {
        let json = r#"{
            "tasks": {
                "dev": {
                    "with": ["api#serve", "$TURBO_EXTENDS$", "web#dev"]
                }
            }
        }"#;
        let raw = crate::RawRootTurboJson::parse(json, "turbo.json").unwrap();
        let task = raw
            .tasks
            .unwrap()
            .0
            .into_iter()
            .next()
            .unwrap()
            .1
            .into_inner();
        let config = TaskConfig::from_raw(task, &FutureFlags::default()).unwrap();
        let with = config.with.unwrap();
        assert!(with.extends);
        assert_eq!(
            with.value
                .iter()
                .map(|task| task.as_inner().to_string())
                .collect::<Vec<_>>(),
            vec!["api#serve".to_string(), "web#dev".to_string()]
        );

        let invalid = r#"{"tasks":{"dev":{"with":["^build"]}}}"#;
        let raw = crate::RawRootTurboJson::parse(invalid, "turbo.json").unwrap();
        let task = raw
            .tasks
            .unwrap()
            .0
            .into_iter()
            .next()
            .unwrap()
            .1
            .into_inner();
        let err = TaskConfig::from_raw(task, &FutureFlags::default()).unwrap_err();
        let Error::InvalidTaskWith {
            span: Some(span),
            text,
        } = err
        else {
            panic!("expected InvalidTaskWith with a span, got: {err:?}");
        };
        let labeled = &text.inner()[span.offset()..span.offset() + span.len()];
        assert_eq!(labeled, "\"^build\"");
        assert_eq!(text.name(), "turbo.json");

        let report = miette::Report::new(Error::InvalidTaskWith {
            span: Some(span),
            text,
        });
        let mut rendered = String::new();
        miette::NarratableReportHandler::new()
            .render_report(&mut rendered, report.as_ref())
            .unwrap();
        assert!(rendered.contains("`with` cannot use dependency relationships."));
        assert!(rendered.contains("\"^build\""));
        assert!(rendered.contains("snippet line 1"));
    }

    #[test]
    fn test_task_config_parses_valid_values_and_rejects_invalid_env() {
        let json = r#"{
            "tasks": {
                "build": {
                    "env": ["API_KEY", "$TURBO_EXTENDS$", "NODE_ENV"],
                    "dependsOn": ["^build"],
                    "outputs": ["dist/**"]
                }
            }
        }"#;
        let raw = crate::RawRootTurboJson::parse(json, "turbo.json").unwrap();
        let task = raw
            .tasks
            .unwrap()
            .0
            .into_iter()
            .next()
            .unwrap()
            .1
            .into_inner();
        let config = TaskConfig::from_raw(task, &FutureFlags::default()).unwrap();
        let env = config.env.unwrap();
        assert!(env.extends);
        assert_eq!(
            env.value.iter().map(EnvPattern::as_str).collect::<Vec<_>>(),
            vec!["API_KEY", "NODE_ENV"]
        );
        let depends_on = config.depends_on.unwrap();
        assert_eq!(depends_on.value.len(), 1);
        assert!(depends_on.value[0].is_topological());
        assert_eq!(config.outputs.unwrap().value.len(), 1);

        let invalid = r#"{"tasks":{"build":{"env":["$SECRET"]}}}"#;
        let raw = crate::RawRootTurboJson::parse(invalid, "turbo.json").unwrap();
        let task = raw
            .tasks
            .unwrap()
            .0
            .into_iter()
            .next()
            .unwrap()
            .1
            .into_inner();
        let err = TaskConfig::from_raw(task, &FutureFlags::default()).unwrap_err();
        let Error::InvalidEnvPrefix(err) = err else {
            panic!("expected InvalidEnvPrefix, got: {err:?}");
        };
        let span = err.span.expect("span");
        assert_eq!(
            &err.text.inner()[span.offset()..span.offset() + span.len()],
            "\"$SECRET\""
        );
        assert_eq!(err.text.name(), "turbo.json");
    }

    fn process_build_task(inputs: &str) -> Result<TaskConfig, Error> {
        let json = format!(r#"{{"tasks": {{"build": {{"inputs": {inputs}}}}}}}"#);
        let raw = crate::RawRootTurboJson::parse(&json, "turbo.json").expect("turbo.json parses");
        let task = raw
            .tasks
            .expect("tasks are present")
            .0
            .remove(&crate::TaskName::from("build"))
            .expect("build task is present");
        TaskConfig::from_raw(task.into_inner(), &FutureFlags::default())
    }

    #[test_case(
        r#"["$TURBO_DEFAULT$", {"mode": "startup", "globs": ["src/**"]}]"#,
        &["Legacy input strings normalize to mode \"startup\"", "Use either legacy startup inputs", "Or one structured startup input"]
        ; "legacy and structured startup inputs cannot mix"
    )]
    #[test_case(
        r#"[{"mode": "jit", "globs": ["src/generated/**"]}, {"mode": "jit", "globs": ["other/**"]}]"#,
        &["duplicate structured \"jit\" input mode"]
        ; "duplicate structured modes"
    )]
    #[test_case(
        r#"[{"globs": ["src/**"]}]"#,
        &["Structured input entries must specify mode"]
        ; "mode is required"
    )]
    #[test_case(
        r#"[{"mode": "runtime", "globs": ["src/**"]}]"#,
        &["Unknown input mode \"runtime\""]
        ; "unknown modes"
    )]
    #[test_case(
        r#"[{"mode": "jit", "from": ["codegen"], "globs": ["src/generated/**"]}]"#,
        &["from is only valid for dependencyOutputs inputs"]
        ; "from outside dependency outputs"
    )]
    #[test_case(
        r#"[{"mode": "dependencyOutputs", "withDefaults": true}]"#,
        &["withDefaults is only valid for startup or jit inputs"]
        ; "with defaults on dependency outputs"
    )]
    #[test_case(
        r#"[{"mode": "startup", "globs": ["$TURBO_DEFAULT$"]}]"#,
        &["Sentinel string \"$TURBO_DEFAULT$\" is not valid inside structured globs"]
        ; "default sentinel inside structured globs"
    )]
    #[test_case(
        r#"[{"mode": "jit", "globs": ["$TURBO_EXTENDS$"]}]"#,
        &["Sentinel string \"$TURBO_EXTENDS$\" is not valid inside structured globs"]
        ; "extends sentinel inside structured globs"
    )]
    #[test_case(
        r#"[{"mode": "startup", "globs": ["!src/generated/**"]}]"#,
        &["negative-only startup globs require withDefaults: true"]
        ; "negative only startup globs"
    )]
    #[test_case(
        r#"[{"mode": "jit", "globs": ["!src/generated/**"]}]"#,
        &["negative-only jit globs require withDefaults: true"]
        ; "negative only jit globs"
    )]
    fn test_structured_inputs_reject_invalid_configuration(inputs: &str, expected: &[&str]) {
        let err = process_build_task(inputs).unwrap_err();
        assert_matches!(err, Error::StructuredInput { .. });
        let message = err.to_string();
        for fragment in expected {
            assert!(
                message.contains(fragment),
                "expected {fragment:?} in {message:?}"
            );
        }
    }

    #[test_case(r#"[{"mode": "startup", "withDefaults": true, "globs": ["!src/generated/**"]}]"# ; "negative only startup globs with defaults")]
    #[test_case(r#"[{"mode": "jit", "withDefaults": true, "globs": ["!src/generated/**"]}]"# ; "negative only jit globs with defaults")]
    #[test_case(r#"[{"mode": "dependencyOutputs", "from": ["codegen"], "globs": ["dist/**"]}]"# ; "from on dependency outputs")]
    fn test_structured_inputs_accept_valid_counterparts(inputs: &str) {
        process_build_task(inputs).unwrap();
    }
}
