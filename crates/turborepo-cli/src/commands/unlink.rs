use turborepo_json_rewrite::unset_path;
use turborepo_style::GREY;
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::{
    cli::{self, CliCommand},
    commands::ConfigCtx,
    config,
};

fn unlink_remote_caching(base: &ConfigCtx) -> Result<(), cli::Error> {
    let needs_disabling =
        base.api_client_opts().team_id.is_some() || base.api_client_opts().team_slug.is_some();

    let output = if needs_disabling {
        let local_config_path = base.local_config_path();

        let before = local_config_path
            .read_existing_to_string()
            .map_err(|error| config::Error::FailedToReadConfig {
                config_path: local_config_path.clone(),
                error,
            })?
            .unwrap_or_else(|| String::from("{}"));
        let no_id = unset_path(&before, &["teamid"], false)?.unwrap_or(before);
        let no_slug = unset_path(&no_id, &["teamslug"], false)?.unwrap_or(no_id);

        local_config_path
            .ensure_dir()
            .map_err(|error| config::Error::FailedToSetConfig {
                config_path: local_config_path.clone(),
                error,
            })?;

        local_config_path
            .create_with_contents(no_slug)
            .map_err(|error| config::Error::FailedToSetConfig {
                config_path: local_config_path.clone(),
                error,
            })?;

        "> Disabled Remote Caching"
    } else {
        "> No Remote Caching config found"
    };

    turborepo_stdio::stdoutln!("{}", base.color_config.apply(GREY.apply_to(output)));

    Ok(())
}

/// Unlinks the current directory from a Vercel organization.
pub(crate) struct Unlink;

/// The test-run early return or the configuration the unlink command reads.
pub(crate) enum UnlinkContext {
    TestRun,
    Config(Box<ConfigCtx>),
}

impl CliCommand for Unlink {
    type Context = UnlinkContext;
    const NAME: &'static str = "unlink";

    async fn run(
        self,
        context: UnlinkContext,
        event: CommandEventBuilder,
    ) -> Result<i32, cli::Error> {
        let base = match context {
            UnlinkContext::TestRun => {
                turborepo_stdio::stdoutln!("Unlink test run successful");
                return Ok(0);
            }
            UnlinkContext::Config(base) => *base,
        };
        event.track_ui_mode(base.ui_mode());
        unlink(&base)?;
        Ok(0)
    }
}

pub(crate) fn unlink(base: &ConfigCtx) -> Result<(), cli::Error> {
    unlink_remote_caching(base)?;
    Ok(())
}

#[cfg(test)]
mod test {
    use std::{collections::HashMap, ffi::OsString};

    use tempfile::TempDir;
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_style::ColorConfig;

    use super::unlink;
    use crate::{
        cli,
        commands::ConfigCtx,
        config::{ConfigurationFileInputs, TurborepoConfigBuilder},
    };

    fn make_ctx(
        repo_root: &AbsoluteSystemPathBuf,
        root: &AbsoluteSystemPathBuf,
        env_vars: HashMap<OsString, OsString>,
    ) -> ConfigCtx {
        let file_inputs = ConfigurationFileInputs {
            global_config_path: root.join_components(&["global", "config.json"]),
            global_auth_path: root.join_components(&["global", "auth.json"]),
            legacy_auth_path: None,
        };
        let config = TurborepoConfigBuilder::new(repo_root)
            .build_with_inputs(env_vars, file_inputs)
            .unwrap();
        ConfigCtx::from_config(
            repo_root.clone(),
            "1.0.0",
            ColorConfig::new(false),
            &crate::Env::default(),
            &config,
            None,
        )
    }

    #[test]
    fn test_unlink_removes_team_keys_across_casings_and_formatting() {
        let cases = [
            (
                "camelCase teamId with sibling",
                "{\n  \"apiurl\": \"https://cache.example\",\n  \"teamId\": \"team_123\"\n}\n",
            ),
            (
                "uppercase TEAMID and TEAMSLUG with CRLF and trailing comma",
                "// local config\r\n{\r\n  \"apiurl\": \"https://cache.example\",\r\n  \"TEAMID\": \"team_123\",\r\n  \"TEAMSLUG\": \"acme\",\r\n  \"timeout\": 15,\r\n}\r\n/* end */",
            ),
            (
                "lowercase teamid and teamslug with tabs",
                "/* header */\n{\n\t\"teamid\": \"team_123\",\n\t\"apiurl\": \"https://cache.example\",\n\t\"teamslug\": \"acme\"\n}\n",
            ),
        ];

        for (label, contents) in cases {
            let tmp = TempDir::new().unwrap();
            let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
            let repo_root = root.join_component("repo");
            repo_root.create_dir_all().unwrap();
            let turbo_jsonc = repo_root.join_component("turbo.jsonc");
            let turbo_jsonc_before = "// keep root config\n{\n  \"tasks\": {}\n}\n";
            turbo_jsonc
                .create_with_contents(turbo_jsonc_before)
                .unwrap();

            let mut env_vars = HashMap::new();
            env_vars.insert(OsString::from("TURBO_TEAM"), OsString::from("acme"));
            let ctx = make_ctx(&repo_root, &root, env_vars);

            let local_config = repo_root.join_components(&[".turbo", "config.json"]);
            local_config.ensure_dir().unwrap();
            local_config.create_with_contents(contents).unwrap();
            unlink(&ctx).unwrap_or_else(|err| panic!("{label}: unexpected error: {err}"));

            let after = local_config.read_existing_to_string().unwrap().unwrap();
            assert_eq!(
                turborepo_json_rewrite::unset_path(&after, &["teamid"], false).unwrap(),
                None,
                "{label}: teamid remained in {after}"
            );
            assert_eq!(
                turborepo_json_rewrite::unset_path(&after, &["teamslug"], false).unwrap(),
                None,
                "{label}: teamslug remained in {after}"
            );
            assert!(
                after.contains("\"apiurl\": \"https://cache.example\""),
                "{label}: lost apiurl in {after}"
            );
            if contents.contains("// local config") {
                assert!(after.contains("// local config"), "{label}: {after}");
                assert!(after.contains("/* end */"), "{label}: {after}");
                assert!(after.contains("\"timeout\": 15"), "{label}: {after}");
            } else if contents.contains("/* header */") {
                assert!(after.contains("/* header */"), "{label}: {after}");
            } else {
                let parsed: serde_json::Value = serde_json::from_str(&after).unwrap();
                assert_eq!(parsed["apiurl"], "https://cache.example");
                assert!(parsed.get("teamId").is_none(), "{parsed}");
            }
            assert_eq!(
                turbo_jsonc.read_existing_to_string().unwrap().unwrap(),
                turbo_jsonc_before,
                "{label}: unlink must not touch root turbo.jsonc"
            );
        }
    }

    #[test]
    fn test_unlink_without_remote_cache_config_does_not_write_local_config() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let repo_root = root.join_component("repo");
        repo_root.create_dir_all().unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents("{}")
            .unwrap();

        let ctx = make_ctx(&repo_root, &root, HashMap::new());
        unlink(&ctx).unwrap();

        assert!(
            !repo_root
                .join_components(&[".turbo", "config.json"])
                .exists()
        );
    }

    #[test]
    fn test_unlink_leaves_malformed_local_config_unchanged_on_error() {
        let tmp = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
        let repo_root = root.join_component("repo");
        repo_root.create_dir_all().unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents("{}")
            .unwrap();

        let mut env_vars = HashMap::new();
        env_vars.insert(OsString::from("TURBO_TEAMID"), OsString::from("team_123"));
        let ctx = make_ctx(&repo_root, &root, env_vars);

        let local_config = repo_root.join_components(&[".turbo", "config.json"]);
        local_config.ensure_dir().unwrap();
        let malformed = "{\n  // truncated\n  \"teamId\": ";
        local_config.create_with_contents(malformed).unwrap();

        let err = unlink(&ctx).unwrap_err();
        assert!(matches!(err, cli::Error::Rewrite(_)), "{err:?}");
        assert_eq!(
            local_config.read_existing_to_string().unwrap().unwrap(),
            malformed
        );
    }
}
