use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_config::ExperimentalObservabilityOptions;
use turborepo_secret::{Credential, CredentialOrigin};
use turborepo_turbo_json::RootConfig;

use super::Args;
use crate::config::{
    ConfigurationOptions, Error as ConfigError, resolve_configuration_with_overrides_and_root,
};

/// The run flags whose values the resolved configuration reads, bare of the
/// leading `--`.
///
/// This is the one set of flag spellings the grammar cannot answer: a table
/// entry says how a flag is spelled and whether it takes a value, not whether
/// the resolved configuration reads it. So the set is declared here, beside the
/// override layer it feeds, and a test holds it to both sides: every spelling
/// names a flag the run commands declare, and every flag in it asks for
/// configuration when `config` is the last word.
pub(crate) const CONFIGURATION_FLAGS: &[&str] = &[
    "cache",
    "cache-dir",
    "concurrency",
    "daemon",
    "env-mode",
    "force",
    "log-order",
    "no-daemon",
    "remote-cache-read-only",
    "remote-only",
    "summarize",
];

/// Converts CLI args into the top-precedence configuration override layer.
pub(crate) fn cli_overrides_from_args(args: &Args) -> Result<ConfigurationOptions, ConfigError> {
    Ok(ConfigurationOptions {
        api_url: args.api.clone(),
        login_url: args.login.clone(),
        team_slug: args.team.clone(),
        token: args
            .token
            .clone()
            .map(|token| Credential::from(token).with_origin(CredentialOrigin::Flag("--token"))),
        timeout: args.remote_cache_timeout,
        preflight: args.preflight.then_some(true),
        ui: args.ui.map(Into::into),
        allow_no_package_manager: args
            .dangerously_disable_package_manager_check
            .then_some(true),
        daemon: args.run_args().and_then(|run_args| run_args.daemon()),
        env_mode: args
            .execution_args()
            .and_then(|execution_args| execution_args.env_mode.map(Into::into)),
        cache_dir: args
            .execution_args()
            .and_then(|execution_args| execution_args.cache_dir.clone())
            .or_else(|| args.trace_affected_args()?.cache_dir.clone())
            .map(Into::into),
        root_turbo_json_path: args
            .root_turbo_json
            .clone()
            .map(AbsoluteSystemPathBuf::from_cwd)
            .transpose()?,
        force: args
            .run_args()
            .and_then(|run_args| run_args.force.map(|value| value.unwrap_or(true))),
        log_order: args
            .execution_args()
            .and_then(|execution_args| execution_args.log_order.map(Into::into)),
        remote_only: args.run_args().and_then(|run_args| run_args.remote_only()),
        remote_cache_read_only: args
            .run_args()
            .and_then(|run_args| run_args.remote_cache_read_only()),
        cache: args
            .run_args()
            .and_then(|run_args| run_args.cache.as_deref())
            .or_else(|| args.trace_affected_args()?.cache.as_deref())
            .map(|cache| cache.parse())
            .transpose()?,
        run_summary: args.run_args().and_then(|run_args| run_args.summarize()),
        allow_no_turbo_json: args.allow_no_turbo_json.then_some(true),
        concurrency: args
            .execution_args()
            .and_then(|execution_args| execution_args.concurrency.clone()),
        no_update_notifier: args.no_update_notifier.then_some(true),
        experimental_observability: args
            .experimental_otel_args
            .to_config()
            .map(|otel| ExperimentalObservabilityOptions { otel: Some(otel) }),
        ..Default::default()
    })
}

pub(crate) fn resolve_configuration_from_args(
    repo_root: &AbsoluteSystemPath,
    args: &Args,
    env: &crate::Env,
) -> Result<ConfigurationOptions, ConfigError> {
    resolve_configuration_from_args_and_root(repo_root, args, env).map(|(config, _)| config)
}

/// Like [`resolve_configuration_from_args`], but also returns the root
/// configuration loaded while resolving settings, so the command state can
/// share it without re-reading the file.
pub(crate) fn resolve_configuration_from_args_and_root(
    repo_root: &AbsoluteSystemPath,
    args: &Args,
    env: &crate::Env,
) -> Result<(ConfigurationOptions, Option<RootConfig>), ConfigError> {
    let overrides = cli_overrides_from_args(args)?;
    let (environment, file_inputs) = crate::cli::configuration_inputs(env)?;
    let (config, root_config) = resolve_configuration_with_overrides_and_root(
        repo_root,
        overrides,
        environment,
        file_inputs,
    )?;
    Ok((config, root_config))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, ffi::OsString};

    use turborepo_types::LogOrder;
    use usage::spec::CommandArgs;

    use super::{Args, CONFIGURATION_FLAGS, cli_overrides_from_args};
    use crate::cli::{ExecutionArgs, RunArgs};

    fn parse_args(args: &[&str]) -> Args {
        Args::parse_args(args.iter().map(OsString::from).collect()).unwrap()
    }

    #[test]
    fn the_configuration_flags_are_declared_by_the_run_commands() {
        let run_flags: BTreeSet<&str> = [RunArgs::META, ExecutionArgs::META]
            .iter()
            .flat_map(|meta| meta.flags.iter())
            .flat_map(|flag| flag.flag.longs.iter().copied())
            .collect();
        for flag in CONFIGURATION_FLAGS {
            assert!(
                run_flags.contains(flag),
                "`--{flag}` is not a flag of the run commands"
            );
        }
    }

    #[test]
    fn test_cli_token_override_records_flag_origin() {
        use turborepo_secret::CredentialOrigin;

        let args = parse_args(&["turbo", "--token", "sentinel", "run", "build"]);
        let overrides = cli_overrides_from_args(&args).unwrap();
        let token = overrides
            .token
            .as_ref()
            .expect("token override is captured");

        assert_eq!(token.expose(), "sentinel");
        assert_eq!(token.origin(), CredentialOrigin::Flag("--token"));
    }

    #[test]
    fn test_cli_overrides_capture_no_update_notifier() {
        let args = parse_args(&["turbo", "--no-update-notifier", "run", "build"]);
        let overrides = cli_overrides_from_args(&args).unwrap();

        assert_eq!(overrides.no_update_notifier, Some(true));
    }

    #[test]
    fn test_cli_overrides_capture_log_order() {
        let args = parse_args(&["turbo", "run", "build", "--log-order", "stream"]);
        let overrides = cli_overrides_from_args(&args).unwrap();

        assert_eq!(overrides.log_order, Some(LogOrder::Stream));
    }

    #[test]
    fn test_cli_force_override_parses_optional_boolean() {
        for (args, expected) in [
            (vec!["turbo", "run", "build"], None),
            (vec!["turbo", "run", "build", "--force"], Some(true)),
            (vec!["turbo", "run", "build", "--force=true"], Some(true)),
            (vec!["turbo", "run", "build", "--force=false"], Some(false)),
        ] {
            let args = parse_args(&args);
            let overrides = cli_overrides_from_args(&args).unwrap();

            assert_eq!(overrides.force, expected);
        }
    }
}
