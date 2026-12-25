use std::fmt::Display;

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};
use turborepo_config::ExperimentalObservabilityOptions;
use turborepo_secret::{Credential, CredentialOrigin};
use turborepo_telemetry::events::{
    EventType, command::CommandEventBuilder, generic::GenericEventBuilder,
};
use turborepo_turbo_json::RootConfig;

use super::Args;
use crate::config::{
    ConfigLayer, Error as ConfigError, ResolvedConfig,
    resolve_configuration_with_overrides_and_root,
};

/// Records the CLI flags the configuration table declares. Implemented for the
/// telemetry builders and, in tests, for a recorder.
pub(crate) trait FlagTelemetry {
    fn track_flag_usage(&self, flag: &str, is_set: bool);
    fn track_flag_value<T: Display>(&self, flag: &str, value: T);
}

impl FlagTelemetry for GenericEventBuilder {
    fn track_flag_usage(&self, flag: &str, is_set: bool) {
        self.track_arg_usage(flag, is_set);
    }

    fn track_flag_value<T: Display>(&self, flag: &str, value: T) {
        self.track_arg_value(flag, value, EventType::NonSensitive);
    }
}

impl FlagTelemetry for CommandEventBuilder {
    fn track_flag_usage(&self, flag: &str, is_set: bool) {
        self.track_arg_usage(flag, is_set);
    }

    fn track_flag_value<T: Display>(&self, flag: &str, value: T) {
        self.track_arg_value(flag, value, EventType::NonSensitive);
    }
}

/// Builds the override value from the CLI field named by a table row.
macro_rules! cli_mapping_expr {
    (clone, $args:ident, $cli:ident) => {
        $args.$cli.clone()
    };
    (copy, $args:ident, $cli:ident) => {
        $args.$cli
    };
    (switch, $args:ident, $cli:ident) => {
        $args.$cli.then_some(true)
    };
    (token, $args:ident, $cli:ident) => {
        $args
            .$cli
            .clone()
            .map(|token| Credential::from(token).with_origin(CredentialOrigin::Flag("--token")))
    };
    (execution_copy, $args:ident, $cli:ident) => {
        $args.execution_args().and_then(|args| args.$cli)
    };
    (execution_clone, $args:ident, $cli:ident) => {
        $args.execution_args().and_then(|args| args.$cli.clone())
    };
    (run_switch, $args:ident, $cli:ident) => {
        $args
            .run_args()
            .and_then(|args| args.$cli.map(|value| value.unwrap_or(true)))
    };
}

/// Emits one row's telemetry when the row belongs to the target context.
macro_rules! emit_setting_telemetry {
    (root, root, usage, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {
        if cli_mapping_expr!($rule, $args, $cli).is_some() {
            $tel.track_flag_usage($flag, true);
        }
    };
    (root, root, value, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {
        if let Some(value) = cli_mapping_expr!($rule, $args, $cli) {
            $tel.track_flag_value($flag, value);
        }
    };
    (root, root, none, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (execution, execution, usage, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {
        if cli_mapping_expr!($rule, $args, $cli).is_some() {
            $tel.track_flag_usage($flag, true);
        }
    };
    (execution, execution, value, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {
        if let Some(value) = cli_mapping_expr!($rule, $args, $cli) {
            $tel.track_flag_value($flag, value);
        }
    };
    (execution, execution, none, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (run, run, usage, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {
        if cli_mapping_expr!($rule, $args, $cli).is_some() {
            $tel.track_flag_usage($flag, true);
        }
    };
    (run, run, value, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {
        if let Some(value) = cli_mapping_expr!($rule, $args, $cli) {
            $tel.track_flag_value($flag, value);
        }
    };
    (run, run, none, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (root, execution, $telemetry:ident, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (root, run, $telemetry:ident, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (execution, root, $telemetry:ident, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (execution, run, $telemetry:ident, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (run, root, $telemetry:ident, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
    (run, execution, $telemetry:ident, $tel:ident, $args:ident, $cli:ident, $rule:ident, $flag:literal) => {};
}

/// Expands the configuration table into this crate's CLI override mapping and
/// per-flag telemetry. Both ride on the setting rows in `turborepo-config`.
macro_rules! define_configuration_cli {
    (
        rows {
            $(
                $(#[$meta:meta])*
                $field:ident: $ty:ty => $source:ident
                $(cli($ctx:ident, $cli_field:ident, $flag:literal, $rule:ident, $telemetry:ident))?
                ;
            )+
        }
        nested {
            $(
                $(#[$nested_meta:meta])*
                $nested:ident: $nested_ty:ty => $nested_source:ident;
            )*
        }
    ) => {
        #[cfg(test)]
        pub(crate) const SETTING_FLAGS: &[&str] = &[
            $(
                $(
                    $flag,
                )?
            )+
        ];

        fn cli_overrides_from_table(args: &Args) -> ConfigLayer {
            let mut layer = ConfigLayer::default();
            $(
                $(
                    layer.$field = cli_mapping_expr!($rule, args, $cli_field);
                )?
            )+
            layer
        }

        fn emit_root_flag_telemetry(args: &Args, tel: &impl FlagTelemetry) {
            $(
                $(
                    emit_setting_telemetry!(root, $ctx, $telemetry, tel, args, $cli_field, $rule, $flag);
                )?
            )+
        }

        fn emit_execution_flag_telemetry(args: &Args, tel: &impl FlagTelemetry) {
            $(
                $(
                    emit_setting_telemetry!(execution, $ctx, $telemetry, tel, args, $cli_field, $rule, $flag);
                )?
            )+
        }

        fn emit_run_flag_telemetry(args: &Args, tel: &impl FlagTelemetry) {
            $(
                $(
                    emit_setting_telemetry!(run, $ctx, $telemetry, tel, args, $cli_field, $rule, $flag);
                )?
            )+
        }
    };
}

turborepo_config::configuration_settings!(define_configuration_cli);

impl Args {
    pub(crate) fn track_root_config_flags(&self, tel: &impl FlagTelemetry) {
        emit_root_flag_telemetry(self, tel);
    }

    pub(crate) fn track_execution_config_flags(&self, tel: &impl FlagTelemetry) {
        emit_execution_flag_telemetry(self, tel);
        if self
            .execution_args()
            .is_some_and(|args| args.cache_dir.is_some())
        {
            tel.track_flag_usage("cache-dir", true);
        }
    }

    pub(crate) fn track_run_config_flags(&self, tel: &impl FlagTelemetry) {
        emit_run_flag_telemetry(self, tel);
    }
}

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
///
/// Regular settings come from the configuration table's CLI columns. The
/// irregular settings stay here: two flags that feed one setting (`daemon`),
/// fallible conversions, a second source (`turbo trace affected`), and the
/// nested observability block.
pub(crate) fn cli_overrides_from_args(args: &Args) -> Result<ConfigLayer, ConfigError> {
    let mut layer = cli_overrides_from_table(args);
    layer.daemon = args.run_args().and_then(|run_args| run_args.daemon());
    layer.cache_dir = args
        .execution_args()
        .and_then(|execution_args| execution_args.cache_dir.clone())
        .or_else(|| args.trace_affected_args()?.cache_dir.clone())
        .map(Into::into);
    layer.root_turbo_json_path = args
        .root_turbo_json
        .clone()
        .map(AbsoluteSystemPathBuf::from_cwd)
        .transpose()?;
    layer.cache = args
        .run_args()
        .and_then(|run_args| run_args.cache.as_deref())
        .or_else(|| args.trace_affected_args()?.cache.as_deref())
        .map(|cache| cache.parse())
        .transpose()?;
    layer.experimental_observability = args
        .experimental_otel_args
        .to_config()
        .map(|otel| ExperimentalObservabilityOptions { otel: Some(otel) });
    Ok(layer)
}

pub(crate) fn resolve_configuration_from_args(
    repo_root: &AbsoluteSystemPath,
    args: &Args,
    env: &crate::Env,
) -> Result<ResolvedConfig, ConfigError> {
    resolve_configuration_from_args_and_root(repo_root, args, env).map(|(config, _)| config)
}

/// Like [`resolve_configuration_from_args`], but also returns the root
/// configuration loaded while resolving settings, so the command state can
/// share it without re-reading the file.
pub(crate) fn resolve_configuration_from_args_and_root(
    repo_root: &AbsoluteSystemPath,
    args: &Args,
    env: &crate::Env,
) -> Result<(ResolvedConfig, Option<RootConfig>), ConfigError> {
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
    use std::{
        cell::RefCell,
        collections::{BTreeSet, HashMap},
        ffi::OsString,
        fmt::Display,
    };

    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_types::{ConfigurationSource, LogOrder};
    use usage::spec::CommandArgs;

    use super::{Args, CONFIGURATION_FLAGS, FlagTelemetry, SETTING_FLAGS, cli_overrides_from_args};
    use crate::{
        cli::{ExecutionArgs, RunArgs},
        config::{ConfigurationFileInputs, TurborepoConfigBuilder},
    };

    fn parse_args(args: &[&str]) -> Args {
        Args::parse_args(args.iter().map(OsString::from).collect()).unwrap()
    }

    #[derive(Default)]
    struct RecordingTelemetry {
        events: RefCell<Vec<String>>,
    }

    impl RecordingTelemetry {
        fn events(&self) -> Vec<String> {
            self.events.borrow().clone()
        }
    }

    impl FlagTelemetry for RecordingTelemetry {
        fn track_flag_usage(&self, flag: &str, is_set: bool) {
            self.events
                .borrow_mut()
                .push(format!("usage:{flag}:{is_set}"));
        }

        fn track_flag_value<T: Display>(&self, flag: &str, value: T) {
            self.events
                .borrow_mut()
                .push(format!("value:{flag}:{value}"));
        }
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
    fn table_flags_are_declared_by_the_grammar() {
        let mut grammar = BTreeSet::new();
        crate::cli::flag_names::each_flag(&mut |_, flag| {
            grammar.extend(flag.flag.longs.iter().copied());
        });
        for flag in SETTING_FLAGS {
            assert!(grammar.contains(flag), "`--{flag}` is not a declared flag");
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

    #[test]
    fn cli_cache_override_accepts_valid_and_rejects_invalid_values() {
        let args = parse_args(&["turbo", "run", "build", "--cache", "local:r,remote:rw"]);
        let overrides = cli_overrides_from_args(&args).unwrap();
        assert_eq!(
            overrides.cache,
            Some("local:r,remote:rw".parse().expect("cache config parses"))
        );

        let args = parse_args(&["turbo", "run", "build", "--cache", "local:bogus"]);
        let error = cli_overrides_from_args(&args).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("Invalid cache action"),
            "unexpected diagnostic: {message}"
        );
    }

    #[test]
    fn cli_override_wins_over_environment() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(temp_dir.path()).unwrap();
        let args = parse_args(&["turbo", "run", "build", "--log-order", "stream"]);
        let overrides = cli_overrides_from_args(&args).unwrap();
        let environment =
            HashMap::from([(OsString::from("TURBO_LOG_ORDER"), OsString::from("grouped"))]);

        let config = TurborepoConfigBuilder::new(&repo_root)
            .with_override_config(overrides)
            .build_with_inputs(
                environment,
                ConfigurationFileInputs {
                    global_config_path: repo_root.join_component("global-config.json"),
                    global_auth_path: repo_root.join_component("global-auth.json"),
                    legacy_auth_path: None,
                },
            )
            .unwrap();

        assert_eq!(config.log_order(), LogOrder::Stream);
        assert_eq!(config.log_order_source(), Some(ConfigurationSource::Cli));
    }

    #[test]
    fn generated_root_telemetry_names_flags_from_the_table() {
        let args = parse_args(&[
            "turbo",
            "--api",
            "https://api.example",
            "--token",
            "sentinel",
            "--remote-cache-timeout",
            "12",
            "--ui",
            "stream",
            "run",
            "build",
        ]);
        let tel = RecordingTelemetry::default();
        args.track_root_config_flags(&tel);

        assert_eq!(
            tel.events(),
            [
                "usage:api:true",
                "usage:token:true",
                "value:remote-cache-timeout:12",
            ]
        );
    }

    #[test]
    fn generated_telemetry_records_execution_and_run_flags() {
        let args = parse_args(&[
            "turbo",
            "run",
            "build",
            "--log-order",
            "stream",
            "--env-mode",
            "loose",
            "--concurrency",
            "4",
            "--cache-dir",
            ".turbo/custom",
            "--force=false",
            "--remote-only=false",
            "--remote-cache-read-only",
            "--summarize",
        ]);
        let execution = RecordingTelemetry::default();
        args.track_execution_config_flags(&execution);
        assert_eq!(
            execution.events(),
            [
                "value:env-mode:loose",
                "value:log-order:stream",
                "value:concurrency:4",
                "usage:cache-dir:true",
            ]
        );

        let run = RecordingTelemetry::default();
        args.track_run_config_flags(&run);
        assert_eq!(
            run.events(),
            [
                "usage:force:true",
                "usage:remote-only:true",
                "usage:remote-cache-read-only:true",
                "usage:summarize:true",
            ]
        );
    }

    #[test]
    fn generated_telemetry_skips_unset_flags() {
        let args = parse_args(&["turbo", "run", "build"]);
        let tel = RecordingTelemetry::default();
        args.track_root_config_flags(&tel);
        args.track_execution_config_flags(&tel);
        args.track_run_config_flags(&tel);

        assert!(
            tel.events().is_empty(),
            "unexpected events: {:?}",
            tel.events()
        );
    }
}
