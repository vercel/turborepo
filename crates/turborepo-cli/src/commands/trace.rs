//! `turbo trace`: the tests a change can affect (experimental, hidden).
//!
//! The command is gated by `TURBO_EXPERIMENTAL_TRACE`, read here, directly
//! from the environment. Without it, `turbo trace ...` is parsed as `turbo run
//! trace ...` (`Args::new`), as before the command existed, so a task named
//! `trace` still runs. It is not a configuration key, not a configuration
//! environment variable, and not a task-hash input.
#![allow(clippy::disallowed_methods)]

use std::{env, io::Write, time::Instant};

use serde::Serialize;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_run::builder::RunBuilder;
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_trace::{
    AffectedRequest, AffectedTest, AffectedTests, Changes, Framework, LintRequest, Packages, Repo,
    UncoveredTask, WhyRequest, transport,
};

use crate::{
    cli::{self, Args, CliCommand, TraceAffectedArgs, TraceCommand, TraceWhyArgs},
    commands::{RunCtx, exec},
};

/// The environment variable that enables `turbo trace`.
pub const GATE_ENV_VAR: &str = "TURBO_EXPERIMENTAL_TRACE";

/// What the command prints, to stderr, when the gate is off.
pub const GATE_MESSAGE: &str = "`turbo trace` is experimental: set TURBO_EXPERIMENTAL_TRACE=1";

/// Whether `turbo trace` is enabled: `TURBO_EXPERIMENTAL_TRACE` is `1` or
/// `true` (any case). Every other value, the empty one included, is off.
pub fn enabled() -> bool {
    env::var(GATE_ENV_VAR).is_ok_and(|value| gate_value_enables(&value))
}

fn gate_value_enables(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

/// The gate check `cli::run` performs first: `Some(exit code)` when the gate
/// is off and the command must stop.
pub fn refuse_unless_enabled() -> Option<i32> {
    if enabled() {
        None
    } else {
        turborepo_stdio::stderrln!("{GATE_MESSAGE}");
        Some(1)
    }
}

/// The `--json` document of `turbo trace affected`: each list has the same
/// shape as the `affectedTasks` field of `turbo query` (`items`, `length`), so
/// the command can graduate there. An item of `affectedTests` is one test
/// file as one framework takes it (`framework`, with the `task` of that
/// framework's run): a file that two frameworks take is two items.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AffectedJson<'a> {
    affected_tests: List<'a, AffectedTest>,
    uncovered_tasks: List<'a, UncoveredTask>,
}

#[derive(Serialize)]
struct List<'a, T> {
    items: &'a [T],
    length: usize,
}

fn affected_json(tests: &AffectedTests) -> Result<String, serde_json::Error> {
    let mut json = serde_json::to_string_pretty(&AffectedJson {
        affected_tests: List {
            items: &tests.items,
            length: tests.items.len(),
        },
        uncovered_tasks: List {
            items: &tests.uncovered_tasks,
            length: tests.uncovered_tasks.len(),
        },
    })?;
    json.push('\n');
    Ok(json)
}

/// The `--for-runners` document: what test runner plugins read through
/// `TURBO_TRACE_SELECTION`.
fn runners_json(tests: &AffectedTests) -> Result<String, serde_json::Error> {
    let mut json = serde_json::to_string(&tests.for_runners())?;
    json.push('\n');
    Ok(json)
}

/// The tasks that must run whole, for stderr in text mode (stdout stays one
/// test path per line).
fn uncovered_text(tests: &AffectedTests) -> String {
    tests
        .uncovered_tasks
        .iter()
        .map(|t| {
            format!(
                "turbo trace: {} runs whole ({})\n",
                one_line(&t.task),
                one_line(&t.description)
            )
        })
        .collect()
}

/// `text` with its control characters escaped: a name from the repository
/// stays on its line of the output.
fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// One test path per line: a file that several frameworks take (one item
/// each, next to each other) is printed once.
fn affected_text(tests: &AffectedTests) -> String {
    let mut text = String::new();
    let mut last: Option<&str> = None;
    for test in &tests.items {
        if last != Some(test.path.as_str()) {
            text.push_str(&one_line(&test.path));
            text.push('\n');
        }
        last = Some(&test.path);
    }
    text
}

/// `--base`/`--head` override the refs the configuration resolved from
/// `TURBO_SCM_BASE`/`TURBO_SCM_HEAD`, as in `turbo query affected`.
fn affected_request(
    args: &TraceAffectedArgs,
    packages: Option<Vec<String>>,
    scm_base: Option<&str>,
    scm_head: Option<&str>,
) -> Result<AffectedRequest, turborepo_trace::Error> {
    let changes = if args.changed.is_empty() {
        Changes::Scm {
            base: args.base.clone().or_else(|| scm_base.map(str::to_owned)),
            head: args.head.clone().or_else(|| scm_head.map(str::to_owned)),
        }
    } else {
        Changes::Files(args.changed.clone())
    };
    let tests = args
        .tests
        .iter()
        .map(|t| t.parse::<Framework>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(turborepo_trace::Error::InvalidRequest)?;
    Ok(AffectedRequest {
        changes,
        tests,
        strict: args.strict,
        packages,
    })
}

/// The request of `turbo trace why`: its changes are read as those of
/// `affected` (`--base`, `--head`, `--changed`, the same configuration).
fn why_request(
    args: &TraceWhyArgs,
    scm_base: Option<&str>,
    scm_head: Option<&str>,
) -> Result<WhyRequest, turborepo_trace::Error> {
    let changes = TraceAffectedArgs {
        base: args.base.clone(),
        head: args.head.clone(),
        changed: args.changed.clone(),
        tests: args.tests.clone(),
        strict: args.strict,
        ..Default::default()
    };
    Ok(WhyRequest {
        test: args.test.clone(),
        file: args.file.clone(),
        affected: affected_request(&changes, None, scm_base, scm_head)?,
        summary: args.summary,
        top: args.top,
        json: args.json,
    })
}

/// Runs `turbo trace <command>` after the gate. With `affected --exit-code`
/// every error becomes exit code 2 (turbo's `--exit-code` contract).
pub(crate) struct Trace<'a> {
    pub command: Option<TraceCommand>,
    pub args: &'a Args,
}

impl CliCommand for Trace<'_> {
    type Context = RunCtx;
    const NAME: &'static str = "trace";

    async fn run(self, base: RunCtx, telemetry: CommandEventBuilder) -> Result<i32, cli::Error> {
        let Trace { command, args } = self;
        let exit_code_contract = matches!(
            &command,
            Some(TraceCommand::Affected(TraceAffectedArgs {
                exit_code: true,
                ..
            }))
        );
        match run_inner(base, args, telemetry, command).await {
            Err(error) if exit_code_contract => {
                turborepo_stdio::stderrln!("{:?}", miette::Report::new(error));
                Ok(2)
            }
            result => result,
        }
    }
}

async fn run_inner(
    base: RunCtx,
    args: &Args,
    telemetry: CommandEventBuilder,
    command: Option<TraceCommand>,
) -> Result<i32, cli::Error> {
    turborepo_trace::supported()?;
    let Some(command) = command else {
        return Err(turborepo_trace::Error::InvalidRequest(
            "missing subcommand: `turbo trace affected`, `turbo trace why <test> [<file>]` or \
             `turbo trace lint` (see `turbo trace --help`)"
                .to_string(),
        )
        .into());
    };
    // Relative paths in the arguments are relative to where the user invoked
    // turbo (or `--cwd`), as for `turbo exec`.
    let cwd: AbsoluteSystemPathBuf = exec::invocation_cwd(args, |key| env::var_os(key))?;

    let filtered = matches!(&command, TraceCommand::Affected(a) if !a.filter.is_empty());
    let scm_base = base.opts.scm_base().map(str::to_owned);
    let scm_head = base.opts.scm_head().map(str::to_owned);

    // `affected` reads its changes through turbo's SCM layer once the run is
    // built: the same queries start now, while turbo builds its package graph.
    let prefetch = match &command {
        TraceCommand::Affected(args) => turborepo_trace::prefetch_requests(
            &base.repo_root,
            &affected_request(args, None, scm_base.as_deref(), scm_head.as_deref())?.changes,
        ),
        TraceCommand::Why(args) if args.file.is_none() => turborepo_trace::prefetch_requests(
            &base.repo_root,
            &why_request(args, scm_base.as_deref(), scm_head.as_deref())?
                .affected
                .changes,
        ),
        _ => Vec::new(),
    };
    // The trace needs turbo's package graph, SCM and cache, not its task graph
    // and not the file hashes: no task is run or hashed. A `--filter` that
    // selects by task (a tag, `filterUsingTasks`) is the exception: its
    // packages come from the task graph, as for `turbo ls`.
    let builder = RunBuilder::new(base.discovery_builder_input()?, None)?
        .skip_repo_index_and_scm_state()
        .do_not_validate_engine()
        .prefetch_changed_files(prefetch);
    let builder = if builder.needs_task_graph_for_scope() {
        builder.add_all_tasks()
    } else {
        builder
    };
    let (run, cache_handle) = builder.plan_with_cache(telemetry).await?;

    // What the library needs of the plan. The plan itself (the package graph,
    // the lockfile, the task graph) is dropped before the trace's heavy phase;
    // the cache handle stays for the graph's transport.
    let root = run.repo_root().to_owned();
    let packages = Packages::new(run.pkg_dep_graph());
    let scm = run.scm().clone();
    let cache_config = run.opts().cache_opts.cache;
    let cache_dir =
        AbsoluteSystemPathBuf::from_unknown(&root, run.opts().cache_opts.cache_dir.clone());
    let cache_max_age = run.opts().cache_opts.cache_max_age;
    let cache_max_size = run.opts().cache_opts.cache_max_size;
    let root_turbo_json = run.opts().repo_opts.root_turbo_json_path.clone();
    // `--filter` narrows the output only: selection always sees the whole
    // repository.
    let filtered_packages = filtered.then(|| {
        let mut names: Vec<String> = run
            .filtered_pkgs()
            .iter()
            .map(|name| name.to_string())
            .collect();
        names.sort();
        names
    });
    drop(run);
    let repo = Repo {
        root: &root,
        cwd: &cwd,
        packages: &packages,
        scm: &scm,
        root_turbo_json: &root_turbo_json,
        cache_dir: &cache_dir,
    };

    // `affected` starts from the graph of a nearby commit in turbo's cache when
    // the repository has none, and CI puts the graph it built back
    // (`turborepo_trace::transport`). Neither can fail the command.
    let cache = cache_handle.async_cache();
    let transport = match &command {
        TraceCommand::Affected(args) => {
            Some(affected_request(args, None, scm_base.as_deref(), scm_head.as_deref())?.changes)
        }
        _ => None,
    };
    if let Some(changes) = &transport
        && (cache_config.local.read || cache_config.remote.read)
    {
        let candidates = transport::candidates(&root, &scm, changes);
        match transport::restore(&root, cache, &candidates).await {
            Ok(Some(restored)) => turborepo_stdio::stderrln!("turbo trace: {restored}"),
            Ok(None) => {}
            Err(error) => {
                turborepo_stdio::stderrln!("turbo trace: {error}; building the graph from scratch")
            }
        }
    }
    let started = Instant::now();

    // The library is synchronous and CPU-bound (rayon inside). It borrows what
    // was taken from the run, so it runs in place on this worker, which tokio
    // replaces meanwhile.
    let code = turborepo_rayon_compat::block_in_place(|| -> Result<i32, cli::Error> {
        let mut out = turborepo_stdio::stdout().lock();
        match command {
            TraceCommand::Affected(args) => {
                let request = affected_request(
                    &args,
                    filtered_packages,
                    scm_base.as_deref(),
                    scm_head.as_deref(),
                )?;
                if !args.explain.is_empty() {
                    turborepo_trace::explain(&repo, &request, &args.explain, &mut out)?;
                    out.flush().map_err(|source| turborepo_trace::Error::Io {
                        operation: "trace_command",
                        source,
                    })?;
                    return Ok(0);
                }
                let tests = turborepo_trace::affected(&repo, &request)?;
                let rendered = if args.json {
                    affected_json(&tests)?
                } else if args.for_runners {
                    runners_json(&tests)?
                } else {
                    turborepo_stdio::stderr!("{}", uncovered_text(&tests));
                    affected_text(&tests)
                };
                out.write_all(rendered.as_bytes())
                    .and_then(|()| out.flush())
                    .map_err(|source| turborepo_trace::Error::Io {
                        operation: "trace_command",
                        source,
                    })?;
                Ok(if args.exit_code { tests.exit_code() } else { 0 })
            }
            TraceCommand::Why(args) => {
                let code = turborepo_trace::why(
                    &repo,
                    &why_request(&args, scm_base.as_deref(), scm_head.as_deref())?,
                    &mut out,
                )?;
                out.flush().map_err(|source| turborepo_trace::Error::Io {
                    operation: "trace_command",
                    source,
                })?;
                Ok(code)
            }
            TraceCommand::Lint { json } => {
                let code = turborepo_trace::lint(&repo, &LintRequest { json }, &mut out)?;
                out.flush().map_err(|source| turborepo_trace::Error::Io {
                    operation: "trace_command",
                    source,
                })?;
                Ok(code)
            }
        }
    })?;
    if transport.is_some()
        && (cache_config.local.write || cache_config.remote.write)
        && transport::should_save()
        && let Some(sha) = transport::head(&root)
    {
        let duration = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match transport::save(&root, cache, &sha, duration).await {
            Ok(true) => {
                turborepo_stdio::stderrln!("turbo trace: put the graph of {sha} into the cache")
            }
            Ok(false) => {}
            Err(error) => turborepo_stdio::stderrln!("turbo trace: {error}"),
        }
    }
    // The graph directory follows `cacheMaxAge` and `cacheMaxSize` as the task
    // cache does: the store is cleaned (`gc`) and the limits are applied to the
    // rest. A store that holds exactly the snapshot costs nothing.
    if cache_max_age.is_some() || cache_max_size.is_some() {
        turborepo_trace::evict_graph(root.as_std_path(), cache_max_age, cache_max_size);
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use turborepo_trace::Reason;

    use super::*;

    #[test]
    fn affected_request_takes_resolved_refs_and_flags_override() {
        let args = TraceAffectedArgs::default();
        let Changes::Scm { base, head } = affected_request(&args, None, Some("main"), Some("HEAD"))
            .unwrap()
            .changes
        else {
            panic!("expected the repository refs to select by SCM changes");
        };
        assert_eq!(base.as_deref(), Some("main"));
        assert_eq!(head.as_deref(), Some("HEAD"));

        let args = TraceAffectedArgs {
            base: Some("origin/main".into()),
            head: Some("feature".into()),
            ..Default::default()
        };
        let Changes::Scm { base, head } = affected_request(&args, None, Some("main"), Some("HEAD"))
            .unwrap()
            .changes
        else {
            panic!("expected the flags to select by SCM changes");
        };
        assert_eq!(base.as_deref(), Some("origin/main"));
        assert_eq!(head.as_deref(), Some("feature"));
    }

    #[test]
    fn affected_request_parses_frameworks() {
        let args = TraceAffectedArgs {
            tests: vec!["jest".into(), "all".into()],
            ..Default::default()
        };
        let request = affected_request(&args, None, None, None).unwrap();
        assert_eq!(request.tests, [Framework::Jest, Framework::All]);

        let args = TraceAffectedArgs {
            tests: vec!["pytest".into()],
            ..Default::default()
        };
        let error = affected_request(&args, None, None, None).unwrap_err();
        assert!(
            error.to_string().contains("unknown test framework"),
            "{error}"
        );
    }

    #[test]
    fn gate_accepts_one_and_true_only() {
        for on in ["1", "true", "TRUE", "True"] {
            assert!(gate_value_enables(on), "{on}");
        }
        for off in ["", "0", "false", "yes", "on", " 1", "2"] {
            assert!(!gate_value_enables(off), "{off:?}");
        }
    }

    #[test]
    fn uncovered_text_keeps_each_task_on_one_line() {
        let tests = AffectedTests {
            uncovered_tasks: vec![UncoveredTask {
                task: "a\n::error::b#test".into(),
                package: "a".into(),
                description: "runs\rpytest".into(),
            }],
            run_all: false,
            run_whole: vec![],
            unselected: vec![],
            items: vec![],
        };
        assert_eq!(
            uncovered_text(&tests),
            "turbo trace: a\\n::error::b#test runs whole (runs\\rpytest)\n"
        );
    }

    fn sample() -> AffectedTests {
        AffectedTests {
            uncovered_tasks: vec![],
            run_all: false,
            run_whole: vec!["packages/c/".into()],
            unselected: vec!["packages/a/other.test.ts".into()],
            items: vec![
                AffectedTest {
                    path: "packages/a/a.test.ts".into(),
                    package: "a".into(),
                    task: Some("a#test".into()),
                    framework: Some(Framework::Vitest),
                    reason: Reason::TestChanged,
                },
                AffectedTest {
                    path: "packages/b/b.test.ts".into(),
                    package: "b".into(),
                    task: None,
                    framework: None,
                    reason: Reason::FileChanged {
                        file_path: "packages/a/src/index.ts".into(),
                    },
                },
            ],
        }
    }

    #[test]
    fn json_has_the_query_shape() {
        let json = affected_json(&sample()).unwrap();
        assert_eq!(
            json,
            r#"{
  "affectedTests": {
    "items": [
      {
        "path": "packages/a/a.test.ts",
        "package": "a",
        "task": "a#test",
        "framework": "vitest",
        "reason": {
          "__typename": "TestChanged"
        }
      },
      {
        "path": "packages/b/b.test.ts",
        "package": "b",
        "task": null,
        "framework": null,
        "reason": {
          "__typename": "FileChanged",
          "filePath": "packages/a/src/index.ts"
        }
      }
    ],
    "length": 2
  },
  "uncoveredTasks": {
    "items": [],
    "length": 0
  }
}
"#
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["affectedTests"]["length"], 2);
        assert_eq!(
            value["affectedTests"]["items"][1]["reason"]["__typename"],
            "FileChanged"
        );
    }

    #[test]
    fn control_characters_are_escaped_only_in_text() {
        let mut tests = sample();
        tests.items[0].path = "a\nb\x1b.test.ts".into();
        assert_eq!(
            affected_text(&tests),
            "a\\nb\\u{1b}.test.ts\npackages/b/b.test.ts\n"
        );
        let selection: serde_json::Value =
            serde_json::from_str(&runners_json(&tests).unwrap()).unwrap();
        assert_eq!(selection["files"][0], tests.items[0].path);
    }

    #[test]
    fn text_is_one_path_per_line() {
        assert_eq!(
            affected_text(&sample()),
            "packages/a/a.test.ts\npackages/b/b.test.ts\n"
        );
        assert_eq!(
            affected_text(&AffectedTests {
                items: vec![],
                uncovered_tasks: vec![],
                run_all: false,
                run_whole: vec![],
                unselected: vec![],
            }),
            ""
        );
    }

    #[test]
    fn the_runners_document_is_one_line_by_path() {
        assert_eq!(
            runners_json(&sample()).unwrap(),
            concat!(
                r#"{"version":1,"runAll":false,"runWhole":["packages/c/"],"#,
                r#""files":["packages/a/a.test.ts","packages/b/b.test.ts"],"#,
                r#""unselected":["packages/a/other.test.ts"],"total":3}"#,
                "\n"
            )
        );
    }
}
