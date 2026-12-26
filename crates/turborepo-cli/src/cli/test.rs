use std::{assert_matches, ffi::OsString};

use camino::Utf8PathBuf;
use insta::assert_snapshot;
use itertools::Itertools;
use pretty_assertions::assert_eq;
use turborepo_run::opts::RunInvocation;
use turborepo_types::{ContinueMode, DryRunMode, EnvMode, LogOrder, LogPrefix, OutputLogsMode};

use crate::{
    cli::{
        ExecutionArgs, GenerateCommand, GeneratorCustomArgs, GraphOutput, NonEmptyPath, PrintEnv,
        RunArgs, should_maintain_agent_guidance,
    },
    invocation::Invocation,
};

fn parse_args<I, S>(args: I) -> Result<Args, super::ParseError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    Args::parse_args(args.into_iter().map(Into::into).collect())
}

#[test]
fn agent_guidance_requires_repository_context_and_detected_agent() {
    assert!(should_maintain_agent_guidance(true, false, true));
    assert!(should_maintain_agent_guidance(false, true, true));
    assert!(!should_maintain_agent_guidance(false, false, true));
    assert!(!should_maintain_agent_guidance(true, false, false));
}

fn get_subcommand(name: &str) -> &'static usage::Command<'static> {
    Args::command()
        .subcommands
        .iter()
        .find(|command| command.name == name)
        .unwrap_or_else(|| panic!("subcommand '{name}' not found"))
}

#[test]
fn log_order_flag_is_case_insensitive_and_rejects_unknown_values() {
    let args = parse_args(["turbo", "run", "build", "--log-order", "StReAm"]).unwrap();
    assert_eq!(
        args.execution_args().unwrap().log_order,
        Some(LogOrder::Stream)
    );
    assert_matches!(
        parse_args(["turbo", "run", "build", "--log-order", "sideways"]),
        Err(err) if err.to_string().contains("invalid log order: sideways")
    );
}

#[test]
fn ui_flag_accepts_every_shared_ui_mode() {
    let args = parse_args([
        "turbo",
        "--ui",
        "stream-with-experimental-timestamps",
        "run",
        "build",
    ])
    .unwrap();
    assert_eq!(args.ui, Some(turborepo_types::UIMode::StreamWithTimestamps));
}

#[test]
fn default_run_invocation_matches_default_arguments() {
    let args = Args {
        command: Some(Command::Run {
            run_args: RunArgs::default(),
            execution_args: ExecutionArgs::default(),
        }),
        ..Default::default()
    };

    assert_eq!(args.run_invocation(), RunInvocation::default());
}

#[test]
fn run_invocation_converts_run_command_arguments() {
    let run_args = RunArgs {
        graph: Some(GraphOutput("graph.svg".into())),
        parallel: true,
        profile: Some("profile.json".into()),
        dry_run: Some(DryRunMode::Json),
        no_cache: true,
        cache_workers: 20,
        ..Default::default()
    };
    let execution_args = ExecutionArgs {
        output_logs: Some(OutputLogsMode::ErrorsOnly),
        log_prefix: LogPrefix::None,
        json: true,
        log_file: Some(Some("turbo.log".into())),
        tasks: vec!["build".into()],
        framework_inference: Some(false),
        continue_execution: ContinueMode::Always,
        pass_through_args: vec!["--watch".into()],
        only: true,
        single_package: true,
        affected: true,
        global_deps: vec![".env".into()],
        pkg_inference_root: Some("apps/web".into()),
        filter: vec!["web".into()],
        ..Default::default()
    };
    let args = Args {
        command: Some(Command::Run {
            run_args,
            execution_args,
        }),
        ..Default::default()
    };

    assert_eq!(
        args.run_invocation(),
        RunInvocation {
            graph: Some("graph.svg".into()),
            parallel: true,
            dry_run: Some(DryRunMode::Json),
            no_cache: true,
            cache_workers: 20,
            output_logs: Some(OutputLogsMode::ErrorsOnly),
            log_prefix: LogPrefix::None,
            json: true,
            log_file: Some(Some("turbo.log".into())),
            tasks: vec!["build".into()],
            framework_inference: Some(false),
            continue_execution: ContinueMode::Always,
            pass_through_args: vec!["--watch".into()],
            only: true,
            single_package: true,
            affected: true,
            global_deps: vec![".env".into()],
            pkg_inference_root: Some("apps/web".into()),
            filter: vec!["web".into()],
        }
    );
}

#[test]
fn run_invocation_normalizes_watch_command() {
    let args = parse_args(["turbo", "watch", "build", "--filter", "web"]).unwrap();

    assert_eq!(
        args.run_invocation(),
        RunInvocation {
            tasks: vec!["build".into()],
            framework_inference: Some(true),
            filter: vec!["web".into()],
            ..Default::default()
        }
    );
}

#[test_case::test_case(&["turbo", "ls", "--affected", "--filter", "web"] ; "ls")]
#[test_case::test_case(&["turbo", "boundaries", "--filter", "web"] ; "boundaries")]
#[test_case::test_case(&["turbo", "query", "ls", "--affected", "--filter", "web"] ; "query ls")]
fn run_invocation_normalizes_non_execution_commands(argv: &[&str]) {
    let args = parse_args(argv).unwrap();
    let invocation = args.run_invocation();

    assert_eq!(invocation.filter, ["web"]);
    assert_eq!(
        invocation.affected,
        !matches!(args.command, Some(Command::Boundaries { .. }))
    );
    assert_eq!(
        invocation,
        RunInvocation {
            filter: vec!["web".into()],
            affected: invocation.affected,
            ..Default::default()
        }
    );
}

#[test]
fn run_invocation_preserves_root_single_package_for_other_commands() {
    let args = Args {
        single_package: true,
        command: Some(Command::Bin),
        ..Default::default()
    };

    assert_eq!(
        args.run_invocation(),
        RunInvocation {
            single_package: true,
            ..Default::default()
        }
    );
}

#[test_case::test_case(&["turbo", "query", "affected"] ; "affected")]
#[test_case::test_case(&["turbo", "query", r#"{ package(name: "//") { tasks { length } } }"#] ; "graphql")]
#[test_case::test_case(&["turbo", "query", "ls"] ; "ls")]
#[test_case::test_case(&["turbo", "query"] ; "server")]
fn query_invocation_preserves_inferred_and_explicit_repository_mode(argv: &[&str]) {
    use turborepo_ecosystems::inference::{RepoMode, RepoState};

    let tmp = tempfile::tempdir().unwrap();
    let root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    for (mode, explicit, expected) in [
        (Some(RepoMode::SinglePackage), false, true),
        (Some(RepoMode::MultiPackage), false, false),
        (None, false, false),
        (Some(RepoMode::MultiPackage), true, true),
        (None, true, true),
    ] {
        let repo_state = mode.map(|mode| RepoState {
            root: root.clone(),
            mode,
            javascript: None,
        });
        let mut args = parse_args(argv).unwrap();
        args.single_package = explicit;
        let mut command = args.command.take().unwrap();
        super::set_run_flags(&mut command, &repo_state, &mut args).unwrap();
        args.command = Some(command);

        assert_eq!(args.run_invocation().single_package, expected);
    }
}

#[test_case::test_case("", None ; "root")]
#[test_case::test_case("apps/web", Some("apps/web") ; "workspace")]
#[test_case::test_case("crates", Some("crates") ; "plain directory")]
#[test_case::test_case("crates/super-crate/tests/test-package", Some("crates/super-crate/tests/test-package") ; "nested package")]
#[test_case::test_case("packages/ui-library/src", Some("packages/ui-library/src") ; "nested source directory")]
fn inferred_package_root_returns_repo_relative_invocation_path(
    invocation_suffix: &str,
    expected: Option<&str>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let repo_root = turbopath::AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let invocation_path = if invocation_suffix.is_empty() {
        repo_root.clone()
    } else {
        repo_root.join_unix_path(turbopath::RelativeUnixPathBuf::new(invocation_suffix).unwrap())
    };
    invocation_path.ensure_dir().unwrap();
    let invocation_path = camino::Utf8Path::from_path(invocation_path.as_std_path()).unwrap();

    assert_eq!(
        super::inferred_package_root(invocation_path, &repo_root),
        expected.map(str::to_string)
    );
}

#[test_case::test_case(vec!["turbo", "run", "build"], None ; "missing")]
#[test_case::test_case(vec!["turbo", "run", "build", "--summarize"], Some(true) ; "bare flag")]
#[test_case::test_case(vec!["turbo", "run", "build", "--summarize=true"], Some(true) ; "enabled")]
#[test_case::test_case(vec!["turbo", "run", "build", "--summarize=false"], Some(false) ; "disabled")]
fn run_args_summarize_parses_optional_boolean(args: Vec<&str>, expected: Option<bool>) {
    let args = parse_args(args).unwrap();
    let Command::Run { run_args, .. } = args.command.unwrap() else {
        panic!("expected run command");
    };

    assert_eq!(
        run_args.summarize.map(|value| value.unwrap_or(true)),
        expected
    );
}

#[test_case::test_case(&["-F", "api-proxy", "test:integration"] ; "short filter")]
#[test_case::test_case(&["-Fapi-proxy", "test:integration"] ; "attached short filter")]
#[test_case::test_case(&["-F=api-proxy", "test:integration"] ; "equals short filter")]
#[test_case::test_case(&["--filter", "api-proxy", "test:integration"] ; "long filter")]
#[test_case::test_case(&["--filter=api-proxy", "test:integration"] ; "equals long filter")]
#[test_case::test_case(&["-F", "api-proxy", "test:integration", "--env-mode", "loose", "--output-logs=errors-only", "--log-order=stream"] ; "api integration regression")]
#[test_case::test_case(&["--cwd", "run", "-F", "api-proxy", "build"] ; "global flag before filter")]
#[test_case::test_case(&["-F", "run", "--cwd", "watch", "build"] ; "command names as flag values")]
#[test_case::test_case(&["-vFapi-proxy", "build"] ; "bundled global and run flags")]
#[test_case::test_case(&["-F", "web", "-F", "api", "build", "test"] ; "repeated filters and tasks")]
#[test_case::test_case(&["--affected", "build"] ; "execution switch")]
#[test_case::test_case(&["--concurrency", "2", "build"] ; "execution value")]
#[test_case::test_case(&["--force=true", "build"] ; "run boolean")]
#[test_case::test_case(&["--dry=json", "build"] ; "run alias")]
#[test_case::test_case(&["--graph", "run", "build"] ; "optional value")]
#[test_case::test_case(&["--affected", "build", "run"] ; "command name after task")]
#[test_case::test_case(&["-F", "web", "build", "--", "-F", "untouched", "--help"] ; "pass through")]
#[test_case::test_case(&["--single-package", "-F", "web", "build"] ; "legacy single package")]
#[test_case::test_case(&["--affected"] ; "flags only")]
fn leading_run_flags_match_explicit_run(words: &[&str]) {
    let explicit = parse_args(["turbo", "run"].into_iter().chain(words.iter().copied())).unwrap();
    let implicit = parse_args(["turbo"].into_iter().chain(words.iter().copied())).unwrap();
    assert_eq!(implicit, explicit);
}

#[test_case::test_case(&["-F", "web", "run", "build"] ; "explicit run")]
#[test_case::test_case(&["-F", "web", "watch", "build"] ; "explicit watch")]
#[test_case::test_case(&["--filter=web", "boundaries"] ; "explicit boundaries")]
#[test_case::test_case(&["--affected", "g"] ; "explicit alias")]
#[test_case::test_case(&["-F"] ; "missing value")]
#[test_case::test_case(&["-Z", "build"] ; "unknown short flag")]
#[test_case::test_case(&["--unknown", "build"] ; "unknown long flag")]
#[test_case::test_case(&["--env-mode=invalid", "build"] ; "invalid value")]
#[test_case::test_case(&["--concurrency=1", "--concurrency=2", "build"] ; "duplicate scalar")]
fn leading_run_flags_preserve_errors(words: &[&str]) {
    assert!(parse_args(["turbo"].into_iter().chain(words.iter().copied())).is_err());
}

#[test_case::test_case(&["build"], None ; "absent")]
#[test_case::test_case(&["build", "--force"], Some(true) ; "bare flag after task")]
#[test_case::test_case(&["--force=true", "build"], Some(true) ; "attached true before task")]
#[test_case::test_case(&["--force=false", "build"], Some(false) ; "attached false before task")]
#[test_case::test_case(&["--force", "true", "build"], Some(true) ; "detached true before task")]
#[test_case::test_case(&["--force", "false", "build"], Some(false) ; "detached false before task")]
fn force_preserves_optional_boolean_semantics(words: &[&str], expected: Option<bool>) {
    for prefix in [&["turbo"][..], &["turbo", "run"][..]] {
        let args = parse_args(prefix.iter().chain(words).copied()).unwrap();
        let Command::Run {
            run_args,
            execution_args,
        } = args.command.unwrap()
        else {
            panic!("expected run command");
        };
        assert_eq!(run_args.force.flatten(), expected);
        assert_eq!(execution_args.tasks, ["build"]);
    }
}

#[test]
fn config_accepts_run_configuration_flags_before_command() {
    let args = parse_args([
        "turbo",
        "--concurrency=5",
        "--env-mode=loose",
        "--cache-dir=.turbo",
        "config",
    ])
    .unwrap();

    assert_eq!(args.command, Some(Command::Config));
    let execution_args = args.execution_args().unwrap();
    assert_eq!(execution_args.concurrency.as_deref(), Some("5"));
    assert_eq!(execution_args.env_mode, Some(EnvMode::Loose));
    assert_eq!(
        execution_args
            .cache_dir
            .as_ref()
            .map(|path| path.0.as_str()),
        Some(".turbo")
    );

    let task = parse_args(["turbo", "build", "config"]).unwrap();
    assert!(matches!(
        task.command,
        Some(Command::Run {
            execution_args: ExecutionArgs { ref tasks, .. },
            ..
        }) if tasks == &["build", "config"]
    ));
}

#[test]
fn setup_verbose_and_global_log_verbosity_are_independent() {
    let args = parse_args(["turbo", "-vv", "setup", "--verbose"]).unwrap();
    let Some(Command::Setup { setup_args }) = &args.command else {
        panic!("not setup: {:?}", args.command);
    };
    assert!(setup_args.verbose);
    assert_eq!(u8::from(args.verbosity), 2);
}

#[test]
fn verbose_is_setup_only_and_points_other_commands_at_verbosity() {
    for words in [
        &["turbo", "setup", "--verbose"][..],
        &["turbo", "--cwd", "repo", "setup", "--verbose"],
        &["turbo", "run", "build", "--", "--verbose"],
        &["turbo", "build", "--", "--verbose"],
    ] {
        assert!(parse_args(words.iter().copied()).is_ok(), "{words:?}");
    }
    for words in [
        &["turbo", "build", "--verbose"][..],
        &["turbo", "run", "build", "--verbose"],
        &["turbo", "--verbose", "setup"],
        &["turbo", "prune", "web", "--verbose"],
    ] {
        let error = parse_args(words.iter().copied()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("The --verbose flag is not supported. Please use --verbosity instead."),
            "{words:?}: {error}"
        );
    }
}

#[test]
fn setup_parser_keeps_controls_separate_from_tasks() {
    use crate::cli::SetupArgs;

    for flag in [
        "--plan",
        "--check",
        "--force",
        "--frozen",
        "--no-frozen",
        "--offline",
        "--tools-only",
        "--no-lock",
        "--update-lock",
        "--verbose",
    ] {
        let args = parse_args(["turbo", "--verbosity=2", "setup", flag, "--cwd", "repo"]).unwrap();
        assert!(matches!(args.command, Some(Command::Setup { .. })));
        assert!(args.run_args().is_none() && args.execution_args().is_none());
        assert_eq!(args.run_invocation(), RunInvocation::default());
        assert_eq!(
            super::configuration::cli_overrides_from_args(&args)
                .unwrap()
                .force,
            None
        );
        assert_eq!(args.verbosity.verbosity, Some(2));
        assert_eq!(args.cwd, Some("repo".into()));
    }
    assert_eq!(
        parse_args(["turbo", "setup"]).unwrap().command,
        Some(Command::Setup {
            setup_args: SetupArgs::default()
        })
    );
    for flags in [
        ["--plan", "--force"],
        ["--plan", "--update-lock"],
        ["--no-lock", "--no-frozen"],
    ] {
        assert!(parse_args(["turbo", "setup", flags[0], flags[1]]).is_ok());
    }
}

#[test]
fn setup_explicit_conflicts_are_order_independent() {
    for (a, b) in [
        ("--frozen", "--no-frozen"),
        ("--frozen", "--no-lock"),
        ("--frozen", "--update-lock"),
        ("--no-lock", "--update-lock"),
        ("--plan", "--check"),
        ("--check", "--force"),
        ("--check", "--update-lock"),
        ("--check", "--no-lock"),
    ] {
        for flags in [[a, b], [b, a]] {
            let error = parse_args(["turbo", "setup", flags[0], flags[1]]).unwrap_err();
            assert!(
                error.to_string().contains("cannot be used"),
                "{flags:?}: {error}"
            );
        }
    }
}

#[test]
fn setup_rejects_tasks_selectors_subcommands_and_exec_syntax() {
    for tail in [
        vec!["build"],
        vec!["update-lock"],
        vec!["lock"],
        vec!["--force", "config"],
        vec!["--", "echo", "hello"],
        vec!["--filter", "web"],
        vec!["--affected"],
        vec!["--dry"],
        vec!["--node"],
        vec!["--force=false"],
        vec!["--plan=true"],
        vec!["--frozen=false"],
        vec!["--no-frozen=true"],
        vec!["--plan", "--plan"],
    ] {
        assert!(
            parse_args(["turbo", "setup"].into_iter().chain(tail.iter().copied())).is_err(),
            "{tail:?}"
        );
    }
    assert!(parse_args(["turbo", "run", "build", "--update-lock"]).is_err());
}

fn exec(command: &[&str]) -> Option<Command> {
    Some(Command::Exec {
        print_env: None,
        command: command.iter().map(OsString::from).collect(),
    })
}

#[test]
fn exec_preserves_every_word_after_the_separator() {
    for command in [
        vec!["node"],
        vec!["-x"],
        vec!["pnpm", "--filter", "web", "build"],
        vec!["run", "build", "--", "--force", "config"],
        vec!["setup", "--update-lock", "--frozen"],
        vec!["tool", "--help", "-h", "--version", "--single-package"],
        vec![
            "tool",
            "--cwd",
            "elsewhere",
            "--color=true",
            "--preflight=false",
        ],
        vec!["tool", "--cwd", "a", "--cwd", "b", "--", "--"],
        vec!["tool", "a b", "", "*", "$HOME"],
    ] {
        let words = ["turbo", "exec", "--"].into_iter().chain(command.clone());
        let args = parse_args(words).unwrap();
        assert_eq!(args.command, exec(&command), "{command:?}");
        assert!(!args.single_package && args.cwd.is_none(), "{command:?}");
        assert!(args.run_args().is_none() && args.execution_args().is_none());
    }
}

#[test]
fn exec_print_env_takes_a_format_and_no_command() {
    for (word, format) in [
        ("bin", PrintEnv::Bin),
        ("sh", PrintEnv::Sh),
        ("fish", PrintEnv::Fish),
        ("pwsh", PrintEnv::Pwsh),
        ("json", PrintEnv::Json),
    ] {
        let flag = format!("--print-env={word}");
        let args = parse_args(["turbo", "exec", flag.as_str()]).unwrap();
        assert_eq!(
            args.command,
            Some(Command::Exec {
                print_env: Some(format),
                command: vec![],
            })
        );
    }
    for words in [
        vec!["turbo", "exec", "--print-env=json", "--", "node"],
        vec!["turbo", "exec", "--print-env"],
        vec!["turbo", "exec", "--print-env=yaml"],
        vec!["turbo", "exec"],
    ] {
        assert!(parse_args(words.clone()).is_err(), "{words:?}");
    }
}

#[test]
#[cfg(unix)]
fn exec_preserves_non_utf8_arguments() {
    use std::os::unix::ffi::OsStringExt;

    let word = OsString::from_vec(vec![b'a', 0xff, b'z']);
    let args = parse_args([
        OsString::from("turbo"),
        "exec".into(),
        "--".into(),
        word.clone(),
    ])
    .unwrap();
    assert_eq!(
        args.command,
        Some(Command::Exec {
            print_env: None,
            command: vec![word]
        })
    );
}

#[test]
fn exec_accepts_global_options_before_the_separator() {
    for words in [
        vec!["--cwd", "repo", "exec", "--verbosity=2", "--", "node"],
        vec!["exec", "--cwd=repo", "--verbosity", "2", "--", "node"],
        vec![
            "--verbosity=2",
            "exec",
            "--cwd",
            "repo",
            "--no-color",
            "--",
            "node",
        ],
    ] {
        let args = parse_args(["turbo"].into_iter().chain(words.clone())).unwrap();
        assert_eq!(args.command, exec(&["node"]), "{words:?}");
        assert_eq!(args.cwd, Some("repo".into()), "{words:?}");
        assert_eq!(args.verbosity.verbosity, Some(2), "{words:?}");
    }
    let args = parse_args([
        "turbo",
        "--root-turbo-json",
        "exec",
        "exec",
        "--token=t",
        "--team",
        "team",
        "--skip-infer",
        "--no-update-notifier",
        "--single-package",
        "-vv",
        "--",
        "node",
    ])
    .unwrap();
    assert_eq!(args.command, exec(&["node"]));
    assert_eq!(args.root_turbo_json, Some("exec".into()));
    assert_eq!(args.token.as_deref(), Some("t"));
    assert_eq!(args.team.as_deref(), Some("team"));
    assert!(args.skip_infer && args.no_update_notifier && args.single_package);
    assert_eq!(args.verbosity.v, 2);
}

#[test]
fn exec_rejects_missing_programs_and_turbo_controls() {
    for (tail, expected) in [
        (vec![], "required arguments were not provided"),
        (vec!["--"], "required arguments were not provided"),
        (
            vec!["--verbosity=1"],
            "required arguments were not provided",
        ),
        (vec!["--", ""], "`turbo exec` requires a command after `--`"),
        // The separator is required, so the program is never read as turbo input.
        (vec!["node"], "can only be given after '--'"),
        (
            vec!["node", "--", "--version"],
            "can only be given after '--'",
        ),
    ] {
        let error = parse_args(["turbo", "exec"].into_iter().chain(tail.clone())).unwrap_err();
        assert!(error.to_string().contains(expected), "{tail:?}: {error}");
    }
    for tail in [
        // No setup, installation, or lock controls.
        vec!["--plan", "--", "node"],
        vec!["--check", "--", "node"],
        vec!["--force", "--", "node"],
        vec!["--frozen", "--", "node"],
        vec!["--no-frozen", "--", "node"],
        vec!["--offline", "--", "node"],
        vec!["--tools-only", "--", "node"],
        vec!["--no-lock", "--", "node"],
        vec!["--update-lock", "--", "node"],
        // No task selection or run controls.
        vec!["--filter", "web", "--", "node"],
        vec!["-F", "web", "--", "node"],
        vec!["--affected", "--", "node"],
        vec!["--dry", "--", "node"],
        vec!["--env-mode=strict", "--", "node"],
        vec!["--force", "config"],
        // Existing global option validation still applies before the separator.
        vec!["--color=true", "--", "node"],
        vec!["--cwd", "a", "--cwd", "b", "--", "node"],
    ] {
        assert!(
            parse_args(["turbo", "exec"].into_iter().chain(tail.clone())).is_err(),
            "{tail:?}"
        );
    }
}

#[test]
fn exec_is_a_command_distinct_from_tasks_and_aliases() {
    for (words, tasks, pass_through) in [
        (vec!["run", "exec"], vec!["exec"], vec![]),
        (vec!["build", "exec"], vec!["build", "exec"], vec![]),
        (vec!["build", "--", "exec"], vec!["build"], vec!["exec"]),
        (vec!["run", "-F", "web", "exec"], vec!["exec"], vec![]),
    ] {
        let args = parse_args(["turbo"].into_iter().chain(words.clone())).unwrap();
        let execution_args = args.execution_args().expect("run arguments");
        assert_eq!(execution_args.tasks, tasks, "{words:?}");
        assert_eq!(execution_args.pass_through_args, pass_through, "{words:?}");
    }
    // A named command keeps its own flag scope; leading run flags do not
    // turn it into a task.
    assert!(parse_args(["turbo", "-F", "web", "exec", "--", "node"]).is_err());
    for alias in ["g", "gen", "generate"] {
        assert!(matches!(
            parse_args(["turbo", alias]).unwrap().command,
            Some(Command::Generate { .. })
        ));
        assert_eq!(
            parse_args(["turbo", "exec", "--", alias]).unwrap().command,
            exec(&[alias])
        );
    }
    // Exec follows the normal local CLI handoff, unlike global-only setup.
    let words: Vec<_> = ["turbo", "exec", "--", "setup"]
        .into_iter()
        .map(OsString::from)
        .collect();
    assert!(!Invocation::scan(&words).is_global_command());
}

#[test]
fn exec_short_help() {
    assert_snapshot!(Args::render_help(get_subcommand("exec"), false).unwrap());
}

#[test]
fn setup_short_help() {
    assert_snapshot!(Args::render_help(get_subcommand("setup"), false).unwrap());
}

#[test]
fn turbo_short_help() {
    assert_snapshot!(Args::render_help(Args::command(), false).unwrap());
}

#[test]
fn turbo_long_help() {
    assert_snapshot!(Args::render_help(Args::command(), true).unwrap());
}

#[test]
fn flag_help_is_greppable_on_one_line() {
    let run = get_subcommand("run");
    let help = super::args::unwrap_flag_help(&Args::render_help(run, false).unwrap());
    let remote_only = help
        .lines()
        .find(|line| line.contains("--remote-only"))
        .expect("remote-only help line");

    assert!(remote_only.contains("Ignore the local filesystem cache for all tasks."));
    assert!(remote_only.contains("Equivalent to `--cache=remote:rw`"));
}

#[test]
fn link_short_help() {
    let cmd = get_subcommand("link");
    assert_snapshot!(Args::render_help(cmd, false).unwrap());
}

#[test]
fn unlink_short_help() {
    let cmd = get_subcommand("unlink");
    assert_snapshot!(Args::render_help(cmd, false).unwrap());
}

#[test]
fn login_short_help() {
    let cmd = get_subcommand("login");
    assert_snapshot!(Args::render_help(cmd, false).unwrap());
}

#[test]
fn logout_short_help() {
    let cmd = get_subcommand("logout");
    assert_snapshot!(Args::render_help(cmd, false).unwrap());
}

fn get_trace_subcommand(name: &str) -> &'static usage::Command<'static> {
    get_subcommand("trace")
        .subcommands
        .iter()
        .find(|command| command.name == name)
        .unwrap_or_else(|| panic!("trace subcommand '{name}' not found"))
}

#[test]
fn trace_short_help() {
    assert_snapshot!(Args::render_help(get_subcommand("trace"), false).unwrap());
}

#[test]
fn trace_affected_short_help() {
    assert_snapshot!(Args::render_help(get_trace_subcommand("affected"), false).unwrap());
}

#[test]
fn trace_why_short_help() {
    assert_snapshot!(Args::render_help(get_trace_subcommand("why"), false).unwrap());
}

#[test]
fn trace_lint_short_help() {
    assert_snapshot!(Args::render_help(get_trace_subcommand("lint"), false).unwrap());
}

#[test]
fn trace_is_hidden_from_top_level_help() {
    for long in [false, true] {
        let help = Args::render_help(Args::command(), long).unwrap();
        assert!(
            !help
                .lines()
                .any(|line| line.trim_start().starts_with("trace")),
            "{help}"
        );
    }
}

#[test]
fn trace_parses_its_subcommands() {
    use crate::cli::{TraceAffectedArgs, TraceCommand, TraceWhyArgs};

    let trace = |words: &[&str]| {
        parse_args(["turbo", "trace"].iter().chain(words))
            .map(|args| args.command)
            .map_err(|error| error.to_string())
    };
    assert_eq!(trace(&[]).unwrap(), Some(Command::Trace { command: None }));
    assert_eq!(
        trace(&[
            "affected",
            "--base",
            "main",
            "--head",
            "HEAD",
            "-F",
            "web",
            "--tests",
            "jest",
            "vitest",
            "--strict",
            "--json",
            "--exit-code",
        ])
        .unwrap(),
        Some(Command::Trace {
            command: Some(TraceCommand::Affected(TraceAffectedArgs {
                base: Some("main".into()),
                head: Some("HEAD".into()),
                filter: vec!["web".into()],
                tests: vec!["jest".into(), "vitest".into()],
                strict: true,
                json: true,
                exit_code: true,
                ..Default::default()
            })),
        })
    );
    assert_eq!(
        trace(&["affected", "--changed", "a.ts", "b.ts"]).unwrap(),
        Some(Command::Trace {
            command: Some(TraceCommand::Affected(TraceAffectedArgs {
                changed: vec!["a.ts".into(), "b.ts".into()],
                ..Default::default()
            })),
        })
    );
    assert_eq!(
        trace(&["why", "a.test.ts", "src/a.ts"]).unwrap(),
        Some(Command::Trace {
            command: Some(TraceCommand::Why(TraceWhyArgs {
                test: Some("a.test.ts".into()),
                file: Some("src/a.ts".into()),
                top: 20,
                ..Default::default()
            })),
        })
    );
    assert_eq!(
        trace(&["lint", "--json"]).unwrap(),
        Some(Command::Trace {
            command: Some(TraceCommand::Lint { json: true }),
        })
    );
    // The explicit file list replaces git; the explanation replaces the list.
    assert!(trace(&["affected", "--changed", "a.ts", "--base", "main"]).is_err());
    assert!(trace(&["affected", "--explain", "a.test.ts", "--json"]).is_err());
    assert!(trace(&["affected", "--explain", "a.test.ts", "--exit-code"]).is_err());
    // `why` takes the changes as `affected` does, or one file, or neither.
    assert_eq!(
        trace(&["why", "a.test.ts", "--base", "main", "--json"]).unwrap(),
        Some(Command::Trace {
            command: Some(TraceCommand::Why(TraceWhyArgs {
                test: Some("a.test.ts".into()),
                base: Some("main".into()),
                json: true,
                top: 20,
                ..Default::default()
            })),
        })
    );
    assert_eq!(
        trace(&["why", "--summary", "--changed", "a.ts", "--top", "5"]).unwrap(),
        Some(Command::Trace {
            command: Some(TraceCommand::Why(TraceWhyArgs {
                changed: vec!["a.ts".into()],
                summary: true,
                top: 5,
                ..Default::default()
            })),
        })
    );
    assert!(trace(&["why", "a.test.ts", "--changed", "a.ts", "--base", "main"]).is_err());
}

#[test]
fn trace_filter_selects_output_packages() {
    let args = parse_args(["turbo", "trace", "affected", "-F", "web..."]).unwrap();
    let invocation = args.run_invocation();
    assert_eq!(invocation.filter, vec!["web...".to_string()]);
}

#[test]
fn devtools_short_help() {
    let cmd = get_subcommand("devtools");
    assert_snapshot!(Args::render_help(cmd, false).unwrap());
}

struct CommandTestCase {
    command: &'static str,
    command_args: Vec<Vec<&'static str>>,
    global_args: Vec<Vec<&'static str>>,
    expected_output: Args,
}

fn get_default_run_args() -> RunArgs {
    RunArgs {
        cache_workers: 10,
        ..RunArgs::default()
    }
}

fn get_default_execution_args() -> ExecutionArgs {
    ExecutionArgs {
        output_logs: None,
        framework_inference: Some(true),
        ..ExecutionArgs::default()
    }
}

impl CommandTestCase {
    fn test(&self) {
        let permutations = self.create_all_arg_permutations();
        for command in permutations {
            assert_eq!(parse_args(command).unwrap(), self.expected_output)
        }
    }

    fn create_all_arg_permutations(&self) -> Vec<Vec<&'static str>> {
        let mut permutations = Vec::new();
        let mut global_args = vec![vec![self.command]];
        global_args.extend(self.global_args.clone());
        let global_args_len = global_args.len();
        let command_args_len = self.command_args.len();

        // Iterate through all the different permutations of args
        for global_args_permutation in global_args.into_iter().permutations(global_args_len) {
            let command_args = self.command_args.clone();
            for command_args_permutation in command_args.into_iter().permutations(command_args_len)
            {
                let mut command = vec![vec!["turbo"]];
                command.extend(global_args_permutation.clone());
                command.extend(command_args_permutation);
                permutations.push(command.into_iter().flatten().collect())
            }
        }

        permutations
    }
}

use crate::cli::{Args, Command};

#[test_case::test_case(
    &["turbo", "run", "build"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "default case"
)]
#[test_case::test_case(
    &["turbo", "run", "build"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                framework_inference: Some(true),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "framework_inference: default to true"
)]
#[test_case::test_case(
		&["turbo", "run", "build", "--framework-inference"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                 tasks: vec!["build".to_string()],
                 framework_inference: Some(true),
                 ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "framework_inference: flag only"
)]
#[test_case::test_case(
		&["turbo", "run", "build", "--framework-inference", "true"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                framework_inference: Some(true),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
		} ;
    "framework_inference: flag set to true"
)]
#[test_case::test_case(
		&["turbo", "run", "build", "--framework-inference",
"false"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                framework_inference: Some(false),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
		} ;
    "framework_inference: flag set to false"
	)]
#[test_case::test_case(
    &["turbo", "run", "build", "--env-mode"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                env_mode: Some(EnvMode::Strict),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "env_mode: not fully-specified"
)]
#[test_case::test_case(
		&["turbo", "run", "build", "--env-mode", "loose"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                env_mode: Some(EnvMode::Loose),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
		} ;
    "env_mode: specified loose"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--env-mode", "strict"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                env_mode: Some(EnvMode::Strict),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
		} ;
    "env_mode: specified strict"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "lint", "test"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string(), "lint".to_string(), "test".to_string()],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "multiple tasks"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--cache-dir", "foobar"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                cache_dir: Some(NonEmptyPath(Utf8PathBuf::from("foobar"))),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "cache dir"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--cache-workers", "100"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec ! ["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                cache_workers: 100,
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "cache workers"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--concurrency", "20"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                concurrency: Some("20".to_string()),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "concurrency"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--continue"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                continue_execution: ContinueMode::Always,
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "continue option with no value"
	)]
#[test_case::test_case(
		&["turbo", "run", "--continue", "build"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                continue_execution: ContinueMode::Always,
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "continue option with no value before task"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--continue=dependencies-successful"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                continue_execution: ContinueMode::DependenciesSuccessful,
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "continue option with explicit value"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--dry-run"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                dry_run: Some(DryRunMode::Text),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "dry run"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--dry-run", "json"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                dry_run: Some(DryRunMode::Json),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "dry run json"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--filter", "water", "--filter", "earth", "--filter", "fire", "--filter", "air"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                filter: vec![
                    "water".to_string(),
                    "earth".to_string(),
                    "fire".to_string(),
                    "air".to_string()
                ],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "multiple filters"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "-F", "water", "-F", "earth", "-F", "fire", "-F", "air"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                filter: vec![
                    "water".to_string(),
                    "earth".to_string(),
                    "fire".to_string(),
                    "air".to_string()
                ],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "multiple filters short"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--filter", "water", "-F", "earth", "--filter", "fire", "-F", "air"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                filter: vec![
                    "water".to_string(),
                    "earth".to_string(),
                    "fire".to_string(),
                    "air".to_string()
                ],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "multiple filters short and long"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--force"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                force: Some(Some(true)),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "force"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--global-deps", ".env"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                global_deps: vec![".env".to_string()],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "global deps"
	)]
#[test_case::test_case(
		&[ "turbo", "run", "build", "--global-deps", ".env", "--global-deps", ".env.development"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                global_deps: vec![".env".to_string(), ".env.development".to_string()],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "multiple global deps"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--graph"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                graph: Some(GraphOutput("".to_string())),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "graph"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--graph", "out.html"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                graph: Some(GraphOutput("out.html".to_string())),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "graph with output"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--no-cache"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                no_cache: true,
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "no cache"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--only"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                only: true,
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "only"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--no-daemon"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                no_daemon: true,
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "no daemon"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--daemon"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                daemon: true,
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "daemon"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--output-logs", "full"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                output_logs: Some(OutputLogsMode::Full),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "output logs full"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--output-logs", "none"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                output_logs: Some(OutputLogsMode::None),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "output logs none"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--output-logs", "hash-only"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                output_logs: Some(OutputLogsMode::HashOnly),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "output logs hash only"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--log-order", "stream"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                log_order: Some(LogOrder::Stream),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "log order stream"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--log-order", "grouped"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                log_order: Some(LogOrder::Grouped),
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    };
    "log order grouped"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--log-prefix", "auto"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                log_prefix: LogPrefix::Auto,
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "log prefix auto"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--log-prefix", "none"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                log_prefix: LogPrefix::None,
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "log prefix none"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--log-prefix", "task"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                 tasks: vec!["build".to_string()],
                 log_prefix: LogPrefix::Task,
                 ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "log prefix task"
	)]
#[test_case::test_case(
		&["turbo", "run", "build"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: get_default_run_args()
        }),
        ..Args::default()
    } ;
    "just build"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--parallel"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                parallel: true,
                ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "parallel"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--profile", "profile_out"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
              profile: Some("profile_out".to_string()),
              ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "profile"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--profile"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
              profile: Some(String::new()),
              ..get_default_run_args()
            }
        }),
        ..Args::default()
    } ;
    "profile_no_value"
	)]
// remote-only flag tests
#[test_case::test_case(
		&["turbo", "run", "build"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                remote_only: None,
                ..get_default_run_args()
            }
        }),
        ..Args::default()
		} ;
    "remote_only default to false"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--remote-only"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                remote_only: Some(Some(true)),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
		} ;
    "remote_only with no value, means true"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--remote-only", "true"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                remote_only: Some(Some(true)),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
		} ;
    "remote_only=true works"
	)]
#[test_case::test_case(
		&["turbo", "run", "build", "--remote-only", "false"],
    Args {
        command: Some(Command::Run {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            run_args: RunArgs {
                remote_only: Some(Some(false)),
                ..get_default_run_args()
            }
        }),
        ..Args::default()
		} ;
    "remote_only=false works"
	)]
#[test_case::test_case(
		&["turbo", "build"],
    Args {
        command: Some(Command::Run { execution_args: ExecutionArgs { tasks: vec!["build".to_string()], ..get_default_execution_args() }, run_args: get_default_run_args() }),
        ..Args::default()
    } ;
    "build no run prefix"
)]
#[test_case::test_case(
	&["turbo", "build", "lint", "test"],
    Args {
        command: Some(Command::Run { execution_args: ExecutionArgs { tasks: vec!["build".to_string(), "lint".to_string(), "test".to_string()], ..get_default_execution_args() }, run_args: get_default_run_args() }),
        ..Args::default()
    } ;
    "multiple tasks no run prefix"
)]
fn test_parse_run(args: &[&str], expected: Args) {
    assert_eq!(parse_args(args).unwrap(), expected);
}

#[test_case::test_case(
    &["turbo", "watch", "build"],
    Args {
        command: Some(Command::Watch {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                ..get_default_execution_args()
            },
            experimental_write_cache: false
        }),
        ..Args::default()
    };
    "default watch"
)]
#[test_case::test_case(
    &["turbo", "watch", "build", "--cache-dir", "foobar"],
    Args {
        command: Some(Command::Watch {
            execution_args: ExecutionArgs {
                tasks: vec!["build".to_string()],
                cache_dir: Some(NonEmptyPath(Utf8PathBuf::from("foobar"))),
                ..get_default_execution_args()
            },
            experimental_write_cache: false
        }),
        ..Args::default()
    };
    "with cache-dir"
)]
#[test_case::test_case(
    &["turbo", "watch", "build", "lint", "check"],
    Args {
        command: Some(Command::Watch {
            execution_args: ExecutionArgs {
              tasks: vec!["build".to_string(), "lint".to_string(), "check".to_string()],
              ..get_default_execution_args()
            },
            experimental_write_cache: false
        }),
        ..Args::default()
    };
    "with multiple tasks"
)]
#[test_case::test_case(
    &["turbo", "watch", "build", "--experimental-write-cache"],
    Args {
        command: Some(Command::Watch {
            execution_args: ExecutionArgs {
              tasks: vec!["build".to_string()],
              ..get_default_execution_args()
            },
            experimental_write_cache: true
        }),
        ..Args::default()
    };
    "with experimental-write-cache"
)]
fn test_parse_watch(args: &[&str], expected: Args) {
    assert_eq!(parse_args(args).unwrap(), expected);
}

#[test_case::test_case(
    &["turbo", "run", "build", "--daemon", "--no-daemon"],
    "cannot be used with" ;
    "daemon and no-daemon at the same time"
)]
#[test_case::test_case(
    &["turbo", "run", "build", "--since", "foo"],
    "unexpected argument '--since' found" ;
    "since without filter or scope"
)]
#[test_case::test_case(
    &["turbo", "run", "build", "--include-dependencies"],
    "unexpected argument '--include-dependencies' found" ;
    "include-dependencies without filter or scope"
)]
#[test_case::test_case(
    &["turbo", "run", "build", "--no-deps"],
    "unexpected argument '--no-deps' found" ;
    "no-deps without filter or scope"
)]
#[test_case::test_case(
    &["turbo", "run", "build", "--log-prefix=blah"],
    "invalid value 'blah' for '--log-prefix" ;
    "invalid log prefix"
)]
#[test_case::test_case(
    &["turbo", "run", "build", "--log-prefix"],
    "a value is required for '--log-prefix" ;
    "missing log prefix value"
)]
#[test_case::test_case(
    &["turbo", "run", "build", "-v", "--verbosity=1"],
    "cannot be used with" ;
    "verbosity flags conflict"
)]
fn test_parse_run_failures(args: &[&str], expected: &str) {
    assert_matches!(
        parse_args(args),
        Err(err) if err.to_string().contains(expected)
    );
}

#[test_case::test_case(&["turbo", "run", "build", "-v"], 1 ; "short once")]
#[test_case::test_case(&["turbo", "run", "build", "-vv"], 2 ; "short twice")]
#[test_case::test_case(&["turbo", "run", "build", "--verbosity=1"], 1 ; "long one")]
#[test_case::test_case(&["turbo", "run", "build", "--verbosity=2"], 2 ; "long two")]
fn test_parse_verbosity(args: &[&str], expected: u8) {
    let args = parse_args(args).unwrap();

    assert_eq!(u8::from(args.verbosity), expected);
}

#[test]
fn test_parse_bin() {
    assert_eq!(
        parse_args(["turbo", "bin"]).unwrap(),
        Args {
            command: Some(Command::Bin {}),
            ..Args::default()
        }
    );

    CommandTestCase {
        command: "bin",
        command_args: vec![],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Bin {}),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();
}

#[test]
fn test_parse_link() {
    assert_eq!(
        parse_args(["turbo", "link"]).unwrap(),
        Args {
            command: Some(Command::Link {
                no_gitignore: false,
                scope: None,
                yes: false,
            }),
            ..Args::default()
        }
    );

    CommandTestCase {
        command: "link",
        command_args: vec![],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Link {
                no_gitignore: false,
                scope: None,
                yes: false,
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "link",
        command_args: vec![vec!["--yes"]],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Link {
                yes: true,
                no_gitignore: false,
                scope: None,
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "link",
        command_args: vec![vec!["--scope", "foo"]],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Link {
                yes: false,
                no_gitignore: false,
                scope: Some("foo".to_string()),
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "link",
        command_args: vec![vec!["--no-gitignore"]],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Link {
                yes: false,
                no_gitignore: true,
                scope: None,
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();
}

#[test]
fn test_parse_login() {
    assert_eq!(
        parse_args(["turbo", "login"]).unwrap(),
        Args {
            command: Some(Command::Login {
                sso_team: None,
                force: false,
                manual: false,
            }),
            ..Args::default()
        }
    );

    CommandTestCase {
        command: "login",
        command_args: vec![],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Login {
                sso_team: None,
                force: false,
                manual: false,
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "login",
        command_args: vec![vec!["--sso-team", "my-team"]],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Login {
                sso_team: Some("my-team".to_string()),
                force: false,
                manual: false,
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();
}

#[test]
fn test_parse_logout() {
    assert_eq!(
        parse_args(["turbo", "logout"]).unwrap(),
        Args {
            command: Some(Command::Logout {
                invalidate: Some(true)
            }),
            ..Args::default()
        }
    );

    CommandTestCase {
        command: "logout",
        command_args: vec![],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Logout {
                invalidate: Some(true),
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();

    assert_eq!(
        parse_args(["turbo", "logout", "--invalidate=false"]).unwrap(),
        Args {
            command: Some(Command::Logout {
                invalidate: Some(false)
            }),
            ..Args::default()
        }
    );
}

#[test]
fn test_parse_unlink() {
    assert_eq!(
        parse_args(["turbo", "unlink"]).unwrap(),
        Args {
            command: Some(Command::Unlink),
            ..Args::default()
        }
    );

    CommandTestCase {
        command: "unlink",
        command_args: vec![],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Unlink),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();
}

#[test]
fn test_parse_prune() {
    let default_prune = Command::Prune {
        scope: None,
        scope_arg: Some(vec!["foo".into()]),
        docker: false,
        production: false,
        output_dir: "out".to_string(),
        use_gitignore: None,
    };

    assert_eq!(
        parse_args(["turbo", "prune", "foo"]).unwrap(),
        Args {
            command: Some(default_prune.clone()),
            ..Args::default()
        }
    );

    CommandTestCase {
        command: "prune",
        command_args: vec![vec!["foo"]],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(default_prune),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();

    assert_eq!(
        parse_args(["turbo", "prune", "--scope", "bar"]).unwrap(),
        Args {
            command: Some(Command::Prune {
                scope: Some(vec!["bar".to_string()]),
                scope_arg: None,
                docker: false,
                production: false,
                output_dir: "out".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args(["turbo", "prune", "--scope", "foo", "--scope", "bar",]).unwrap(),
        Args {
            command: Some(Command::Prune {
                scope: Some(vec!["foo".to_string(), "bar".to_string()]),
                scope_arg: None,
                docker: false,
                production: false,
                output_dir: "out".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args(["turbo", "prune", "foo", "bar"]).unwrap(),
        Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".to_string(), "bar".to_string()]),
                docker: false,
                production: false,
                output_dir: "out".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args(["turbo", "prune", "--docker", "foo"]).unwrap(),
        Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".into()]),
                docker: true,
                production: false,
                output_dir: "out".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args(["turbo", "prune", "--out-dir", "dist", "foo"]).unwrap(),
        Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".into()]),
                docker: false,
                production: false,
                output_dir: "dist".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        }
    );

    CommandTestCase {
        command: "prune",
        command_args: vec![vec!["foo"], vec!["--out-dir", "dist"], vec!["--docker"]],
        global_args: vec![],
        expected_output: Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".into()]),
                docker: true,
                production: false,
                output_dir: "dist".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "prune",
        command_args: vec![vec!["foo"], vec!["--out-dir", "dist"], vec!["--docker"]],
        global_args: vec![vec!["--cwd", "../examples/with-yarn"]],
        expected_output: Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".into()]),
                docker: true,
                production: false,
                output_dir: "dist".to_string(),
                use_gitignore: None,
            }),
            cwd: Some(Utf8PathBuf::from("../examples/with-yarn")),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "prune",
        command_args: vec![
            vec!["--out-dir", "dist"],
            vec!["--docker"],
            vec!["--scope", "foo"],
        ],
        global_args: vec![],
        expected_output: Args {
            command: Some(Command::Prune {
                scope: Some(vec!["foo".to_string()]),
                scope_arg: None,
                docker: true,
                production: false,
                output_dir: "dist".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "prune",
        command_args: vec![vec!["foo"], vec!["--use-gitignore"]],
        global_args: vec![],
        expected_output: Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".to_string()]),
                docker: false,
                production: false,
                output_dir: "out".to_string(),
                use_gitignore: Some(true),
            }),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "prune",
        command_args: vec![vec!["foo"], vec!["--use-gitignore=true"]],
        global_args: vec![],
        expected_output: Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".to_string()]),
                docker: false,
                production: false,
                output_dir: "out".to_string(),
                use_gitignore: Some(true),
            }),
            ..Args::default()
        },
    }
    .test();

    CommandTestCase {
        command: "prune",
        command_args: vec![vec!["foo"], vec!["--use-gitignore=false"]],
        global_args: vec![],
        expected_output: Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".to_string()]),
                docker: false,
                production: false,
                output_dir: "out".to_string(),
                use_gitignore: Some(false),
            }),
            ..Args::default()
        },
    }
    .test();

    assert_eq!(
        parse_args(["turbo", "prune", "--production", "foo"]).unwrap(),
        Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".to_string()]),
                docker: false,
                production: true,
                output_dir: "out".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args(["turbo", "prune", "--docker", "--production", "foo"]).unwrap(),
        Args {
            command: Some(Command::Prune {
                scope: None,
                scope_arg: Some(vec!["foo".to_string()]),
                docker: true,
                production: true,
                output_dir: "out".to_string(),
                use_gitignore: None,
            }),
            ..Args::default()
        }
    );
}

#[test]
fn test_pass_through_args() {
    assert_eq!(
        parse_args(["turbo", "run", "build", "--", "--script-arg=42"]).unwrap(),
        Args {
            command: Some(Command::Run {
                run_args: RunArgs {
                    ..get_default_run_args()
                },
                execution_args: ExecutionArgs {
                    tasks: vec!["build".to_string()],
                    pass_through_args: vec!["--script-arg=42".to_string()],
                    ..get_default_execution_args()
                },
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args([
            "turbo",
            "run",
            "build",
            "--",
            "--script-arg=42",
            "--foo",
            "--bar",
            "bat"
        ])
        .unwrap(),
        Args {
            command: Some(Command::Run {
                run_args: RunArgs {
                    ..get_default_run_args()
                },
                execution_args: ExecutionArgs {
                    tasks: vec!["build".to_string()],
                    pass_through_args: vec![
                        "--script-arg=42".to_string(),
                        "--foo".to_string(),
                        "--bar".to_string(),
                        "bat".to_string()
                    ],
                    ..get_default_execution_args()
                },
            }),
            ..Args::default()
        }
    );
}

#[test]
fn test_parse_prune_no_mixed_arg_and_flag() {
    assert!(parse_args(["turbo", "prune", "foo", "--scope", "bar"]).is_err(),);
}

#[test]
fn test_parse_gen() {
    let default_gen = Command::Generate {
        tag: None,
        generator_name: None,
        config: None,
        root: None,
        args: vec![],
        command: None,
    };

    assert_eq!(
        parse_args(["turbo", "gen"]).unwrap(),
        Args {
            command: Some(default_gen.clone()),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args([
            "turbo",
            "gen",
            "--args",
            "my long arg string",
            "my-second-arg"
        ])
        .unwrap(),
        Args {
            command: Some(Command::Generate {
                tag: None,
                generator_name: None,
                config: None,
                root: None,
                args: vec![
                    "my long arg string".to_string(),
                    "my-second-arg".to_string()
                ],
                command: None,
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args(["turbo", "gen", "--args", "first", "--args", "second",]).unwrap(),
        Args {
            command: Some(Command::Generate {
                tag: None,
                generator_name: None,
                config: None,
                root: None,
                args: vec!["first".to_string(), "second".to_string()],
                command: None,
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args([
            "turbo",
            "gen",
            "run",
            "my-generator",
            "--args",
            "first",
            "--args",
            "second",
        ])
        .unwrap(),
        Args {
            command: Some(Command::Generate {
                tag: None,
                generator_name: None,
                config: None,
                root: None,
                args: vec![],
                command: Some(GenerateCommand::Run(GeneratorCustomArgs {
                    generator_name: Some("my-generator".to_string()),
                    config: None,
                    root: None,
                    args: vec!["first".to_string(), "second".to_string()],
                })),
            }),
            ..Args::default()
        }
    );

    assert_eq!(
        parse_args([
            "turbo",
            "gen",
            "--tag",
            "canary",
            "--config",
            "~/custom-gen-config/gen",
            "my-generator"
        ])
        .unwrap(),
        Args {
            command: Some(Command::Generate {
                tag: Some("canary".to_string()),
                generator_name: Some("my-generator".to_string()),
                config: Some("~/custom-gen-config/gen".to_string()),
                root: None,
                args: vec![],
                command: None,
            }),
            ..Args::default()
        }
    );
}

#[test]
fn test_gen_default_tag_is_not_latest() {
    let args = parse_args(["turbo", "gen"]).unwrap();
    let tag = match args.command {
        Some(Command::Generate { tag, .. }) => tag,
        _ => panic!("expected Generate command"),
    };
    assert_eq!(tag, None, "default tag should be None, not \"latest\"");
}

#[test]
fn test_gen_default_tag_resolves_to_current_version() {
    let args = parse_args(["turbo", "gen"]).unwrap();
    let tag = match args.command {
        Some(Command::Generate { tag, .. }) => tag,
        _ => panic!("expected Generate command"),
    };
    let resolved = tag.unwrap_or_else(|| crate::get_version().to_string());
    assert_eq!(
        resolved,
        crate::get_version(),
        "gen tag should resolve to the turbo binary version, not \"latest\""
    );
}

#[test]
fn test_gen_explicit_tag_is_preserved() {
    let args = parse_args(["turbo", "gen", "--tag", "1.2.3"]).unwrap();
    let tag = match args.command {
        Some(Command::Generate { tag, .. }) => tag,
        _ => panic!("expected Generate command"),
    };
    assert_eq!(tag, Some("1.2.3".to_string()));
    let resolved = tag.unwrap_or_else(|| crate::get_version().to_string());
    assert_eq!(
        resolved, "1.2.3",
        "explicit --tag should override the default version"
    );
}

#[test]
fn test_profile_usage() {
    // Without a filename, profile should still be accepted
    assert!(parse_args(["turbo", "build", "--profile"]).is_ok());
    assert!(parse_args(["turbo", "build", "--anon-profile"]).is_ok());
    // With a filename, profile should be accepted
    assert!(parse_args(["turbo", "build", "--profile", "foo.json"]).is_ok());
    assert!(parse_args(["turbo", "build", "--anon-profile", "foo.json"]).is_ok());
    // Both flags simultaneously should be rejected
    assert!(
        parse_args([
            "turbo",
            "build",
            "--profile",
            "foo.json",
            "--anon-profile",
            "bar.json"
        ])
        .is_err()
    );
}

#[test]
fn test_empty_cache_dir() {
    assert!(parse_args(["turbo", "build", "--cache-dir"]).is_err());
    assert!(parse_args(["turbo", "build", "--cache-dir="]).is_err());
    assert!(parse_args(["turbo", "build", "--cache-dir", ""]).is_err());
}

#[test]
fn test_preflight() {
    assert!(!parse_args(["turbo", "build",]).unwrap().preflight);
    assert!(
        parse_args(["turbo", "build", "--preflight"])
            .unwrap()
            .preflight
    );
    assert!(parse_args(["turbo", "build", "--preflight=true"]).is_err());
}

#[test]
fn test_log_stream_tui_compatibility() {
    assert!(LogOrder::Auto.compatible_with_tui());
    assert!(!LogOrder::Stream.compatible_with_tui());
    assert!(!LogOrder::Grouped.compatible_with_tui());
}

#[test]
fn test_dangerously_allow_no_package_manager() {
    assert!(
        !parse_args(["turbo", "build",])
            .unwrap()
            .dangerously_disable_package_manager_check
    );
    assert!(
        parse_args([
            "turbo",
            "build",
            "--dangerously-disable-package-manager-check"
        ])
        .unwrap()
        .dangerously_disable_package_manager_check
    );
}

#[test]
fn test_affected_and_filter_can_be_combined() {
    assert!(parse_args(["turbo", "run", "build", "--affected", "--filter", "foo"]).is_ok(),);
    assert!(parse_args(["turbo", "build", "--affected", "--filter", "foo"]).is_ok(),);
    assert!(parse_args(["turbo", "build", "--filter", "foo", "--affected"]).is_ok(),);
    assert!(parse_args(["turbo", "ls", "--filter", "foo", "--affected"]).is_ok(),);
}

struct SinglePackageTestCase {
    args: &'static [&'static str],
    expected_is_single: bool,
    expected: &'static [&'static str],
}

impl SinglePackageTestCase {
    pub(crate) const fn new<const N: usize>(args: &'static [&'static str; N]) -> Self {
        let args = args.as_slice();
        Self {
            args,
            expected_is_single: false,
            expected: args,
        }
    }

    pub(crate) const fn expected<const N: usize>(
        mut self,
        expected: &'static [&'static str; N],
    ) -> Self {
        self.expected_is_single = true;
        self.expected = expected.as_slice();
        self
    }

    pub(crate) fn os_args(&self) -> Vec<OsString> {
        self.args.iter().map(|s| OsString::from(*s)).collect()
    }

    pub(crate) fn assert_actual(&self, actual: (bool, impl Iterator<Item = OsString>)) {
        let (is_single, args) = actual;
        assert_eq!(is_single, self.expected_is_single);
        assert_eq!(
            args.map(|s| s.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
                .as_slice(),
            self.expected
        );
    }
}

const NO_SINGLE_PKG: SinglePackageTestCase = SinglePackageTestCase::new(&["turbo", "--version"]);
const SINGLE_PKG_AFTER_PASS: SinglePackageTestCase =
    SinglePackageTestCase::new(&["turbo", "--", "--single-package"]);
const SINGLE_PKG: SinglePackageTestCase =
    SinglePackageTestCase::new(&["turbo", "--single-package", "run", "build"])
        .expected(&["turbo", "run", "build"]);
const SINGLE_PKG_BEFORE_AFTER: SinglePackageTestCase = SinglePackageTestCase::new(&[
    "turbo",
    "--single-package",
    "run",
    "build",
    "--",
    "--single-package",
])
.expected(&["turbo", "run", "build", "--", "--single-package"]);

#[test_case::test_case(NO_SINGLE_PKG)]
#[test_case::test_case(SINGLE_PKG_AFTER_PASS)]
#[test_case::test_case(SINGLE_PKG)]
#[test_case::test_case(SINGLE_PKG_BEFORE_AFTER)]
fn test_single_package_removal(test: SinglePackageTestCase) {
    let os_args = test.os_args();
    let actual = Args::remove_single_package(os_args);
    test.assert_actual(actual);
}

#[test]
fn a_program_named_config_has_no_configuration_question() {
    // `exec -a config turbo` hands one word: the program name. The trailing
    // `config` question needs a word before it, and start-up must answer that
    // rather than indexing past the end of the line.
    let normalized = Args::normalized_words(vec![OsString::from("config")]);
    assert!(!normalized.trailing_config);
    assert_eq!(normalized.words, [OsString::from("config")]);
}

#[test]
fn test_set_single_package() {
    let inferred_run = Args::parse_args(
        ["turbo", "--single-package", "build"]
            .iter()
            .map(|s| OsString::from(*s))
            .collect(),
    )
    .unwrap();
    let explicit_run = Args::parse_args(
        ["turbo", "run", "--single-package", "build"]
            .iter()
            .map(|s| OsString::from(*s))
            .collect(),
    )
    .unwrap();
    assert!(
        inferred_run
            .execution_args()
            .is_some_and(|e| e.single_package)
    );
    assert!(
        explicit_run
            .command
            .as_ref()
            .and_then(|cmd| if let Command::Run { execution_args, .. } = cmd {
                Some(execution_args.single_package)
            } else {
                None
            })
            .unwrap_or(false)
    );
    assert!(explicit_run.execution_args().is_some());

    let watch = Args::parse_args(
        ["turbo", "watch", "--single-package", "build"]
            .iter()
            .map(|s| OsString::from(*s))
            .collect(),
    )
    .unwrap();
    assert!(
        watch
            .command
            .as_ref()
            .and_then(|cmd| if let Command::Watch { execution_args, .. } = cmd {
                Some(execution_args.single_package)
            } else {
                None
            })
            .unwrap_or(false)
    );
    assert!(watch.execution_args().is_some());
}

#[test_case::test_case(&["turbo", "watch", "build", "--no-daemon"]; "after watch")]
#[test_case::test_case(&["turbo", "--no-daemon", "watch", "build"]; "before watch")]
fn test_no_run_args_outside_of_run(args: &[&str]) {
    let os_args = args.iter().map(|s| OsString::from(*s)).collect();
    let err = Args::parse_args(os_args).unwrap_err();
    assert_snapshot!(args.join("-").as_str(), err.to_string());
}

#[test_case::test_case(&["turbo", "--filter=foo", "run", "build"], false; "execution args")]
#[test_case::test_case(&["turbo", "--no-daemon", "run", "build"], false; "run args")]
#[test_case::test_case(&["turbo", "build", "run"], true; "task")]
#[test_case::test_case(&["turbo", "--filter=web", "watch", "build"], false; "execution before watch")]
fn test_no_run_args_before_run(args: &[&str], is_okay: bool) {
    let os_args = args.iter().map(|s| OsString::from(*s)).collect();
    let cli = Args::parse_args(os_args);
    if is_okay {
        cli.unwrap();
    } else {
        let err = cli.unwrap_err();
        assert_snapshot!(args.join("-").as_str(), err.to_string());
    }
}

#[test_case::test_case(&["turbo", "--filter=foo", "boundaries"], false; "execution args")]
#[test_case::test_case(&["turbo", "--no-daemon", "boundaries"], false; "run args")]
fn test_no_run_args_before_boundaries(args: &[&str], is_okay: bool) {
    let os_args = args.iter().map(|s| OsString::from(*s)).collect();
    let cli = Args::parse_args(os_args);
    if is_okay {
        cli.unwrap();
    } else {
        let err = cli.unwrap_err();
        assert_snapshot!(args.join("-").as_str(), err.to_string());
    }
}

#[test_case::test_case(&["turbo", "boundaries"], true; "empty")]
#[test_case::test_case(&["turbo", "boundaries", "--ignore"], true; "with ignore")]
#[test_case::test_case(&["turbo", "boundaries", "--ignore=all"], true; "with ignore all")]
#[test_case::test_case(&["turbo", "boundaries", "--ignore=prompt"], true; "with ignore prompt")]
#[test_case::test_case(&["turbo", "boundaries", "--filter", "ui"], true; "with filter")]
fn test_boundaries(args: &[&str], is_okay: bool) {
    let os_args = args.iter().map(|s| OsString::from(*s)).collect();
    let cli = Args::parse_args(os_args);
    if is_okay {
        cli.unwrap();
    } else {
        let err = cli.unwrap_err();
        assert_snapshot!(args.join("-").as_str(), err.to_string());
    }
}

#[test]
fn test_query_affected_no_args() {
    let args = parse_args(["turbo", "query", "affected"]).unwrap();
    assert_eq!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(super::AffectedArgs {
                packages: None,
                tasks: None,
                base: None,
                head: None,
                exit_code: false,
            })),
            query: None,
            variables: None,
            schema: false,
        })
    );
}

#[test]
fn test_query_affected_bare_packages_flag() {
    let args = parse_args(["turbo", "query", "affected", "--packages"]).unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.packages == Some(vec![])
    );
}

#[test]
fn test_query_affected_with_packages() {
    let args = parse_args(["turbo", "query", "affected", "--packages", "web"]).unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.packages == Some(vec!["web".to_string()])
    );
}

#[test]
fn test_query_affected_with_multiple_packages() {
    let args = parse_args(["turbo", "query", "affected", "--packages", "web", "docs"]).unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.packages == Some(vec!["web".to_string(), "docs".to_string()])
    );
}

#[test]
fn test_query_affected_bare_tasks_flag() {
    let args = parse_args(["turbo", "query", "affected", "--tasks"]).unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.tasks == Some(vec![])
    );
}

#[test]
fn test_query_affected_with_tasks() {
    let args = parse_args(["turbo", "query", "affected", "--tasks", "build"]).unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.tasks == Some(vec!["build".to_string()])
    );
}

#[test]
fn test_query_affected_with_base_head() {
    let args = parse_args([
        "turbo", "query", "affected", "--base", "main", "--head", "HEAD",
    ])
    .unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.base == Some("main".to_string()) && a.head == Some("HEAD".to_string())
    );
}

#[test]
fn test_query_affected_combined_packages_and_tasks() {
    let args = parse_args([
        "turbo",
        "query",
        "affected",
        "--packages",
        "web",
        "--tasks",
        "build",
    ])
    .unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.packages == Some(vec!["web".to_string()])
            && a.tasks == Some(vec!["build".to_string()])
    );
}

#[test]
fn test_query_affected_combined_bare_packages_and_bare_tasks() {
    let args = parse_args(["turbo", "query", "affected", "--packages", "--tasks"]).unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.packages == Some(vec![]) && a.tasks == Some(vec![])
    );
}

#[test]
fn test_query_affected_exit_code_flag() {
    let args = parse_args(["turbo", "query", "affected", "--exit-code"]).unwrap();
    assert_matches!(
        args.command,
        Some(Command::Query {
            subcommand: Some(super::QuerySubcommand::Affected(ref a)),
            ..
        }) if a.exit_code
    );
}

#[test]
fn test_query_raw_graphql_still_works() {
    let args = parse_args(["turbo", "query", "{ packages { items { name } } }"]).unwrap();
    assert_eq!(
        args.command,
        Some(Command::Query {
            subcommand: None,
            query: Some("{ packages { items { name } } }".to_string()),
            variables: None,
            schema: false,
        })
    );
}

#[test]
fn test_query_schema_still_works() {
    let args = parse_args(["turbo", "query", "--schema"]).unwrap();
    assert_eq!(
        args.command,
        Some(Command::Query {
            subcommand: None,
            query: None,
            variables: None,
            schema: true,
        })
    );
}

#[test]
fn duplicate_flag_diagnostic_renders_only_the_duplicated_flag_names() {
    let argv: Vec<OsString> = [
        "turbo",
        "run",
        "build",
        "--token=inline-token-value",
        "--experimental-otel-header",
        "authorization=Bearer header-token-value",
        "--concurrency",
        "first-concurrency-value",
        "--concurrency=second-concurrency-value",
        "--",
        "--forwarded-token-value",
        "--concurrency=forwarded-concurrency-value",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();

    let error = super::args::duplicate_argument(&argv, "--concurrency")
        .expect("argv repeats --concurrency");
    let rendered = format!("{:?}", miette::Report::new(error));

    assert!(
        rendered.contains("--concurrency --concurrency"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("--concurrency --concurrency --concurrency"),
        "{rendered}"
    );
    assert!(rendered.contains("first flag declared here"), "{rendered}");
    assert!(
        rendered.contains("but second flag declared here"),
        "{rendered}"
    );
    for value in [
        "inline-token-value",
        "header-token-value",
        "first-concurrency-value",
        "second-concurrency-value",
        "forwarded-token-value",
        "forwarded-concurrency-value",
    ] {
        assert!(!rendered.contains(value), "{value} leaked into {rendered}");
    }
}

#[test]
fn parse_failures_are_typed_and_keep_their_messages() {
    assert_eq!(
        parse_args(["turbo", "--concurrency=1", "--concurrency=2", "build"]).unwrap_err(),
        super::ParseError::DuplicateFlag {
            flag: "--concurrency".into()
        }
    );
    assert_eq!(
        parse_args(["turbo", "build", "--preflight=true"]).unwrap_err(),
        super::ParseError::UnexpectedSwitchValue {
            switch: "--preflight".into()
        }
    );
    assert_eq!(
        parse_args(["turbo", "setup", "--plan=true"]).unwrap_err(),
        super::ParseError::UnexpectedSwitchValue {
            switch: "--plan".into()
        }
    );
    assert_eq!(
        parse_args(["turbo", "build", "--verbose"]).unwrap_err(),
        super::ParseError::VerboseOutsideSetup
    );
    assert_eq!(
        parse_args(["turbo", "exec", "--", ""]).unwrap_err(),
        super::ParseError::ExecRequiresCommand
    );
    assert_matches!(
        parse_args(["turbo", "build", "--bad-flag"]).unwrap_err(),
        super::ParseError::Usage(message) if message.contains("unexpected argument '--bad-flag' found")
    );
}

#[test]
fn every_flag_that_collects_values_may_be_given_twice() {
    let mut checked = 0;
    super::flag_names::each_flag(&mut |path, flag| {
        if !flag.repeatable && !flag.flag.variadic {
            return;
        }
        for long in flag.flag.longs {
            let switch = format!("--{long}");
            let words = ["turbo"].into_iter().chain(path.iter().copied()).chain([
                switch.as_str(),
                "a=b",
                switch.as_str(),
                "b=c",
            ]);
            assert!(
                parse_args(words).is_ok(),
                "turbo {path:?}: {switch} refused a second time"
            );
            checked += 1;
        }
    });
    assert!(checked >= 8, "the walk found {checked} list flags");
}

const NPM_WRAPPER: &str = include_str!("../../../../packages/turbo/bin/turbo");

fn npm_wrapper_flag_set(name: &str) -> std::collections::BTreeSet<String> {
    let marker = format!("const {name} = new Set([");
    let (_, after) = NPM_WRAPPER
        .split_once(&marker)
        .unwrap_or_else(|| panic!("the npm wrapper does not declare {name}"));
    let body = after
        .split_once("]);")
        .unwrap_or_else(|| panic!("the npm wrapper does not close {name}"))
        .0;
    body.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

#[derive(Default)]
struct WrapperFlagCategories {
    switches: std::collections::BTreeSet<String>,
    value: std::collections::BTreeSet<String>,
    optional_value: std::collections::BTreeSet<String>,
}

impl WrapperFlagCategories {
    fn from_flags(flags: impl IntoIterator<Item = usage::spec::FlagMeta<'static>>) -> Self {
        let mut categories = Self::default();
        for meta in flags {
            let flag = meta.flag;
            if flag.takes_value && !flag.require_equals {
                let set = if flag.value_optional {
                    &mut categories.optional_value
                } else {
                    &mut categories.value
                };
                set.extend(flag.longs.iter().map(|long| format!("--{long}")));
                set.extend(
                    flag.shorts
                        .iter()
                        .map(|short| format!("-{}", char::from(*short))),
                );
            } else {
                categories
                    .switches
                    .extend(flag.longs.iter().map(|long| format!("--{long}")));
            }
        }
        categories
    }
}

#[test]
fn the_npm_wrapper_reads_its_flag_sets_from_the_same_grammar() {
    use usage::spec::CommandArgs;

    let global = WrapperFlagCategories::from_flags(super::flag_names::root().flags.iter().copied());
    assert_eq!(
        npm_wrapper_flag_set("GLOBAL_VALUE_FLAGS"),
        global.value,
        "GLOBAL_VALUE_FLAGS drifted from the root grammar"
    );
    assert_eq!(
        npm_wrapper_flag_set("GLOBAL_OPTIONAL_VALUE_FLAGS"),
        global.optional_value,
        "GLOBAL_OPTIONAL_VALUE_FLAGS drifted from the root grammar"
    );
    assert!(
        npm_wrapper_flag_set("GLOBAL_VALUE_FLAGS")
            .is_disjoint(&npm_wrapper_flag_set("GLOBAL_OPTIONAL_VALUE_FLAGS"))
    );

    let run_flags: Vec<_> = [RunArgs::META, ExecutionArgs::META]
        .iter()
        .flat_map(|meta| meta.flags.iter().copied())
        .collect();
    let mut run = WrapperFlagCategories::from_flags(run_flags.iter().copied());
    // Native parsing strips `--single-package` before identifying a command, so
    // the wrapper must not treat a bare `--single-package` as selecting `run`.
    assert!(
        run.switches.remove("--single-package"),
        "`--single-package` is no longer a run switch; revisit the npm wrapper's omission"
    );
    assert_eq!(
        npm_wrapper_flag_set("RUN_BOOL_FLAGS"),
        run.switches,
        "RUN_BOOL_FLAGS drifted from the run grammar"
    );
    assert_eq!(
        npm_wrapper_flag_set("RUN_VALUE_FLAGS"),
        run.value,
        "RUN_VALUE_FLAGS drifted from the run grammar"
    );
    assert_eq!(
        npm_wrapper_flag_set("RUN_OPTIONAL_VALUE_FLAGS"),
        run.optional_value,
        "RUN_OPTIONAL_VALUE_FLAGS drifted from the run grammar"
    );
}

#[test]
fn a_switch_refuses_a_value_wherever_it_is_declared() {
    for words in [
        vec!["turbo", "--color=true", "build"],
        vec!["turbo", "--no-color=false", "build"],
        vec!["turbo", "--preflight=true", "build"],
        vec!["turbo", "--skip-infer=true", "build"],
        vec!["turbo", "--no-update-notifier=false", "build"],
        vec!["turbo", "setup", "--plan=true"],
        vec!["turbo", "setup", "--verbose=true"],
    ] {
        assert!(
            matches!(
                parse_args(words.iter().copied()).unwrap_err(),
                super::ParseError::UnexpectedSwitchValue { .. }
            ),
            "{words:?}"
        );
    }
    // A flag that reads a value keeps reading it.
    for words in [
        vec!["turbo", "run", "build", "--force=false"],
        vec!["turbo", "run", "build", "--framework-inference=false"],
        vec!["turbo", "setup", "--plan"],
    ] {
        assert!(parse_args(words.iter().copied()).is_ok(), "{words:?}");
    }
}

#[test]
fn the_config_word_asks_for_configuration_only_when_the_run_configures() {
    for words in [
        vec!["turbo", "--cache=local:w", "config"],
        vec!["turbo", "--cache-dir=.turbo", "config"],
        vec!["turbo", "--concurrency=5", "config"],
        vec!["turbo", "--daemon", "config"],
        vec!["turbo", "--env-mode=loose", "config"],
        vec!["turbo", "--force", "config"],
        vec!["turbo", "--log-order=stream", "config"],
        vec!["turbo", "--no-daemon", "config"],
        vec!["turbo", "--remote-cache-read-only", "config"],
        vec!["turbo", "--remote-only", "config"],
        vec!["turbo", "--summarize", "config"],
    ] {
        assert_eq!(
            parse_args(words.iter().copied()).unwrap().command,
            Some(Command::Config),
            "{words:?}"
        );
    }
    // A run flag that selects tasks leaves `config` the task name it is.
    for words in [
        vec!["turbo", "build", "config"],
        vec!["turbo", "build", "--filter", "web", "config"],
        vec!["turbo", "build", "--dry=json", "config"],
        vec!["turbo", "build", "--parallel", "config"],
    ] {
        assert!(
            matches!(
                parse_args(words.iter().copied()).unwrap().command,
                Some(Command::Run { execution_args: ExecutionArgs { ref tasks, .. }, .. })
                    if tasks == &["build", "config"]
            ),
            "{words:?}"
        );
    }
}

#[test]
fn a_forwarded_switch_keeps_its_value() {
    for (words, forwarded) in [
        (vec!["test", "--", "--color=always"], vec!["--color=always"]),
        (vec!["test", "--", "--color=true"], vec!["--color=true"]),
        (
            vec!["run", "test", "--", "--skip-infer=true"],
            vec!["--skip-infer=true"],
        ),
        (
            vec!["test", "--", "--parallel", "--no-daemon=true"],
            vec!["--parallel", "--no-daemon=true"],
        ),
    ] {
        let args = parse_args(["turbo"].into_iter().chain(words.iter().copied())).unwrap();
        let execution_args = args.execution_args().expect("run arguments");
        assert_eq!(execution_args.pass_through_args, forwarded, "{words:?}");
    }
}

#[test]
fn run_ctx_reuses_the_first_resolved_configuration() {
    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_style::ColorConfig;

    use super::run_ctx;
    use crate::Env;

    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("turbo.json"), r#"{"tasks":{"build":{}}}"#).unwrap();
    std::fs::create_dir_all(tmp.path().join(".turbo")).unwrap();
    let local_config = tmp.path().join(".turbo").join("config.json");
    std::fs::write(&local_config, r#"{"concurrency":"1"}"#).unwrap();

    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let args = parse_args(["turbo", "run", "build"]).unwrap();
    let env = Env::default();
    let mut resolved = None;
    let expected_root = repo_root.join_component("turbo.json");

    let first = run_ctx(
        &args,
        repo_root.clone(),
        "test",
        ColorConfig::new(false),
        &env,
        &mut resolved,
    )
    .unwrap();
    assert_eq!(first.opts.run_opts.concurrency, 1);
    assert_eq!(first.root_config().unwrap().path, expected_root);

    std::fs::write(&local_config, r#"{"concurrency":"2"}"#).unwrap();
    std::fs::write(tmp.path().join("turbo.json"), "{").unwrap();

    let second = run_ctx(
        &args,
        repo_root,
        "test",
        ColorConfig::new(false),
        &env,
        &mut resolved,
    )
    .unwrap();
    assert_eq!(second.opts.run_opts.concurrency, 1);
    assert_eq!(second.root_config().unwrap().path, expected_root);
}
