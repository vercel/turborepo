use turbopath::AbsoluteSystemPath;
use turborepo_api_client::CacheClient;
use turborepo_auth::Token;
use turborepo_json_rewrite::set_path;
use turborepo_types::APIClientOpts;

use super::{Error, write_token};
use crate::{cli::prompt, commands::ConfigCtx};

#[derive(Default, Debug, PartialEq)]
struct ManualLoginOptions<'a> {
    api_url: Option<&'a str>,
    team_identifier: Option<TeamIdentifier<&'a str>>,
    token: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
struct ResolvedManualLoginOptions {
    api_url: String,
    team_identifier: TeamIdentifier<String>,
    token: String,
}

#[derive(Debug, PartialEq)]
enum TeamIdentifier<T> {
    Id(T),
    Slug(T),
}

/// Manually write a turborepo token, API url, teamid
pub(crate) async fn login_manual(base: &ConfigCtx, force: bool) -> Result<(), Error> {
    let manual_login_opts = force
        .then(ManualLoginOptions::default)
        .unwrap_or_else(|| ManualLoginOptions::from(base.api_client_opts()));
    let mut api_client = base.api_client()?;
    let ResolvedManualLoginOptions {
        api_url,
        team_identifier,
        token,
    } = manual_login_opts.resolve()?;
    api_client.with_base_url(api_url);
    let token = Token::new(token);
    check_credentials(&api_client, &token, &team_identifier).await?;
    write_token(token, None)?;
    let turbo_json_path = base.root_turbo_json_path()?;
    write_remote(&turbo_json_path, api_client.base_url(), team_identifier)?;
    Ok(())
}

impl<'a> From<&'a APIClientOpts> for ManualLoginOptions<'a> {
    fn from(value: &'a APIClientOpts) -> Self {
        let api_url = Some(value.api_url.as_str())
            .filter(|api_url| *api_url != crate::config::ResolvedConfig::default().api_url());
        let team_id = value.team_id.as_deref().map(TeamIdentifier::Id);
        let team_slug = value.team_slug.as_deref().map(TeamIdentifier::Slug);
        let team_identifier = team_id.or(team_slug);
        let token = None;
        ManualLoginOptions {
            api_url,
            team_identifier,
            token,
        }
    }
}

impl TeamIdentifier<String> {
    fn as_tuple(&self) -> (Option<&str>, Option<&str>) {
        match self {
            TeamIdentifier::Id(id) => (Some(id.as_str()), None),
            TeamIdentifier::Slug(slug) => (None, Some(slug.as_str())),
        }
    }
}

impl ManualLoginOptions<'_> {
    fn resolve(&self) -> Result<ResolvedManualLoginOptions, Error> {
        let Self {
            api_url,
            team_identifier,
            token,
        } = self;

        let api_url = match api_url {
            Some(api_url) => api_url.to_string(),
            None => Self::ask("Remote Cache URL", false)?,
        };

        let team_identifier = match team_identifier {
            Some(TeamIdentifier::Id(id)) => TeamIdentifier::Id(id.to_string()),
            Some(TeamIdentifier::Slug(slug)) => TeamIdentifier::Slug(slug.to_string()),
            None => {
                let ask_for_team_id =
                    prompt::select("How do you want to specify your team?", &["id", "slug"], 0)
                        .map_err(|error| {
                            turbopath::IoError::new("select_team_identifier", error)
                        })?
                        == 0;
                if ask_for_team_id {
                    TeamIdentifier::Id(Self::ask("Team Id", false)?)
                } else {
                    TeamIdentifier::Slug(Self::ask("Team slug", false)?)
                }
            }
        };

        let token = match token {
            Some(token) => token.to_string(),
            None => Self::ask("Enter token", true)?,
        };
        Ok(ResolvedManualLoginOptions {
            api_url,
            team_identifier,
            token,
        })
    }

    fn ask(prompt: &'static str, pass: bool) -> Result<String, Error> {
        Ok(if pass {
            prompt::password(prompt)
                .map_err(|error| turbopath::IoError::new("read_password", error))?
        } else {
            prompt::input(prompt).map_err(|error| turbopath::IoError::new("read_input", error))?
        })
    }
}

async fn check_credentials<T: CacheClient>(
    client: &T,
    token: &Token,
    team: &TeamIdentifier<String>,
) -> Result<(), Error> {
    let (team_id, team_slug) = team.as_tuple();
    let has_cache_access = token.has_cache_access(client, team_id, team_slug).await?;
    if has_cache_access {
        Ok(())
    } else {
        Err(Error::NoCacheAccess)
    }
}

fn write_remote(
    root_turbo_json: &AbsoluteSystemPath,
    api_url: &str,
    team_id: TeamIdentifier<String>,
) -> Result<(), Error> {
    let turbo_json_before = root_turbo_json
        .read_existing_to_string()
        .map_err(|source| {
            crate::commands::login::Error::Io(turbopath::IoError::new("write_remote", source))
        })?
        .unwrap_or_else(|| r#"{}"#.to_string());
    let with_api_url = set_path(
        &turbo_json_before,
        &["remoteCache", "apiUrl"],
        &serde_json::to_string(api_url)?,
    )?;
    let (key, value) = match team_id {
        TeamIdentifier::Id(id) => ("teamId", id),
        TeamIdentifier::Slug(slug) => ("teamSlug", slug),
    };
    let with_team = set_path(
        &with_api_url,
        &["remoteCache", key],
        &serde_json::to_string(&value)?,
    )?;
    root_turbo_json.ensure_dir().map_err(|source| {
        crate::commands::login::Error::Io(turbopath::IoError::new("write_remote", source))
    })?;
    root_turbo_json
        .create_with_contents(with_team)
        .map_err(|source| {
            crate::commands::login::Error::Io(turbopath::IoError::new("write_remote", source))
        })?;
    Ok(())
}

#[cfg(test)]
mod test {
    use insta::assert_snapshot;
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn test_default_api_url_filtered_out() {
        let api_opts = APIClientOpts {
            api_url: crate::config::DEFAULT_API_URL.into(),
            api_url_source: None,
            team_id: None,
            team_slug: None,
            token: None,
            timeout: 0,
            upload_timeout: 0,
            login_url: "".into(),
            login_url_source: None,
            preflight: false,
            sso_login_callback_port: None,
            vercel_dpop_login_detected: false,
        };
        let login_opts = ManualLoginOptions::from(&api_opts);
        assert_eq!(
            login_opts,
            ManualLoginOptions {
                api_url: None,
                team_identifier: None,
                token: None
            }
        );
    }

    #[test]
    fn test_finds_existing_values() {
        let api_opts = APIClientOpts {
            api_url: "https://my-remote-cache.com".into(),
            api_url_source: None,
            team_slug: Some("custom-cache".into()),
            team_id: None,
            token: Some("token".into()),
            timeout: 0,
            upload_timeout: 0,
            login_url: "".into(),
            login_url_source: None,
            preflight: false,
            sso_login_callback_port: None,
            vercel_dpop_login_detected: false,
        };
        let login_opts = ManualLoginOptions::from(&api_opts);
        assert_eq!(
            login_opts,
            ManualLoginOptions {
                api_url: Some("https://my-remote-cache.com"),
                team_identifier: Some(TeamIdentifier::Slug("custom-cache")),
                token: None
            }
        );
    }

    #[test]
    fn test_write_remote_handles_missing_file() {
        let tmpdir = tempdir().unwrap();
        let tmpdir_path = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let root_turbo_json = tmpdir_path.join_component("turbo.json");
        write_remote(
            &root_turbo_json,
            "http://example.com",
            TeamIdentifier::Slug("slugworth".into()),
        )
        .unwrap();
        let contents = root_turbo_json.read_existing_to_string().unwrap().unwrap();
        assert_snapshot!(contents, @r#"{"remoteCache":{"teamSlug":"slugworth","apiUrl":"http://example.com"}}"#);
    }

    #[test]
    fn test_keeps_existing_remote_cache() {
        let tmpdir = tempdir().unwrap();
        let tmpdir_path = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let root_turbo_json = tmpdir_path.join_component("turbo.json");
        root_turbo_json
            .create_with_contents(r#"{"remoteCache": {"enabled": true}}"#)
            .unwrap();
        write_remote(
            &root_turbo_json,
            "http://example.com",
            TeamIdentifier::Slug("slugworth".into()),
        )
        .unwrap();
        let contents = root_turbo_json.read_existing_to_string().unwrap().unwrap();
        assert_snapshot!(contents, @r#"{"remoteCache": {"teamSlug":"slugworth","apiUrl":"http://example.com","enabled": true}}"#);
    }

    #[test]
    fn test_write_remote_preserves_jsonc_comments_and_updates_existing_fields() {
        let tmpdir = tempdir().unwrap();
        let tmpdir_path = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let root_turbo_jsonc = tmpdir_path.join_component("turbo.jsonc");
        let before = "// root config comment\r\n{\r\n  /* task config */\r\n  \"tasks\": {\r\n    \"build\": {\r\n      \"outputs\": [\"dist/**\"],\r\n    },\r\n  },\r\n  \"remoteCache\": {\r\n    \"apiUrl\": \"https://old.example\",\r\n    \"teamId\": \"team_old\",\r\n    \"enabled\": true,\r\n  },\r\n}\r\n";
        root_turbo_jsonc.create_with_contents(before).unwrap();

        write_remote(
            &root_turbo_jsonc,
            "https://new.example",
            TeamIdentifier::Id("team_new".into()),
        )
        .unwrap();

        let after = root_turbo_jsonc.read_existing_to_string().unwrap().unwrap();
        assert!(after.contains("// root config comment"), "{after}");
        assert!(after.contains("/* task config */"), "{after}");
        assert!(
            !tmpdir_path.join_component("turbo.json").exists(),
            "write_remote must update the selected turbo.jsonc rather than creating turbo.json"
        );
        let parsed = turborepo_turbo_json::RawRootTurboJson::parse(&after, "turbo.jsonc").unwrap();
        let remote_cache = parsed.remote_cache.unwrap();
        assert_eq!(
            remote_cache.api_url.as_deref().map(String::as_str),
            Some("https://new.example")
        );
        assert_eq!(
            remote_cache.team_id.as_deref().map(String::as_str),
            Some("team_new")
        );
        assert_eq!(remote_cache.enabled.as_deref().copied(), Some(true));
        let tasks = parsed.tasks.unwrap();
        assert!(tasks.contains_key(&turborepo_task_id::TaskName::from("build")));
    }

    #[test]
    fn test_write_remote_leaves_malformed_file_unchanged_on_error() {
        let tmpdir = tempdir().unwrap();
        let tmpdir_path = AbsoluteSystemPath::new(tmpdir.path().to_str().unwrap()).unwrap();
        let root_turbo_jsonc = tmpdir_path.join_component("turbo.jsonc");
        let malformed = "{\n  // broken config\n  \"tasks\": [\n}";
        root_turbo_jsonc.create_with_contents(malformed).unwrap();

        let err = write_remote(
            &root_turbo_jsonc,
            "https://cache.example",
            TeamIdentifier::Id("team_123".into()),
        )
        .unwrap_err();
        assert!(matches!(err, Error::JsonEdit(_)), "{err:?}");
        assert_eq!(
            root_turbo_jsonc.read_existing_to_string().unwrap().unwrap(),
            malformed
        );
    }
}
