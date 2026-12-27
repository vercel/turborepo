use std::{future::Future, io, sync::Arc};

#[cfg(not(test))]
use console::Style;
use console::StyledObject;
use dialoguer::Confirm;
#[cfg(not(test))]
use dialoguer::FuzzySelect;
use dirs_next::home_dir;
#[cfg(test)]
use rand::Rng;
use thiserror::Error;
use tracing::warn;
use turborepo_api_client::{APIAuth, ApiSession, Attempt, CacheClient, Client, SessionOutcome};
use turborepo_gitignore::ensure_turbo_is_gitignored;
use turborepo_json_rewrite::{RewriteError, set_path, unset_path};
use turborepo_secret::Credential;
#[cfg(not(test))]
use turborepo_style::CYAN;
use turborepo_style::{BOLD, DialoguerTheme, GREY};
use turborepo_telemetry::events::command::CommandEventBuilder;
use turborepo_vercel_api::{CachingStatus, Team};

use crate::{
    cli::{CliCommand, Error as CliError},
    commands::ConfigCtx,
    config,
};

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] config::Error),
    #[error("usage limit")]
    UsageLimit,
    #[error("spending paused")]
    SpendingPaused,
    #[error("Could not find home directory.")]
    HomeDirectoryNotFound,
    #[error("User not found. Please login to Turborepo first by running {command}.")]
    TokenNotFound { command: StyledObject<&'static str> },
    #[error(
        "Vercel CLI is using a device-bound DPoP login, which Turborepo cannot reuse. Run \
         {command} to create a Turborepo session."
    )]
    VercelDpopLogin { command: StyledObject<&'static str> },
    // User decided to not link the remote cache
    #[error("Link cancelled.")]
    NotLinking,
    #[error("Canceled.")]
    UserCanceled(#[source] dialoguer::Error),
    #[error("Could not get user information: {0}")]
    UserNotFound(#[source] turborepo_api_client::Error),
    // We failed to fetch the team for whatever reason
    #[error("Could not get information for team: {1}")]
    TeamRequest(#[source] turborepo_api_client::Error, String),
    // We fetched the team, but it doesn't exist.
    #[error("Could not find team: {0}")]
    TeamNotFound(String),
    #[error("Could not get teams information.")]
    TeamsRequest(#[source] turborepo_api_client::Error),
    #[error(
        "Could not get teams information. `turbo link` connects a repository to the Vercel Remote \
         Cache through its `/v2/teams` route. To use a self-hosted Remote Cache, set \
         `remoteCache.teamSlug` or `remoteCache.teamId` in `turbo.json`; a repository that \
         already does is connected and needs no linking."
    )]
    SelfHostedTeamsRequest(#[source] turborepo_api_client::Error),
    #[error("Could not get caching status.")]
    CachingStatusNotFound(#[source] turborepo_api_client::Error),
    #[error("Failed to open browser. Please visit {0} to enable Remote Caching")]
    OpenBrowser(String, #[source] io::Error),
    #[error("Please re-run `link` after enabling caching.")]
    EnableCaching,
    #[error(transparent)]
    Rewrite(#[from] RewriteError),
}

#[derive(Clone)]
pub(crate) enum SelectedTeam<'a> {
    Team(&'a Team),
}

pub(crate) const REMOTE_CACHING_INFO: &str =
    "Remote Caching makes your caching multiplayer,\nsharing build outputs and logs between \
     developers and CI/CD systems.\n\nBuild and deploy faster.";
pub(crate) const REMOTE_CACHING_URL: &str =
    "https://turborepo.dev/docs/core-concepts/remote-caching";

async fn with_recovered_token<T, F, Fut>(
    session: &ApiSession,
    operation: F,
) -> turborepo_api_client::Result<T>
where
    F: Fn(turborepo_secret::Credential) -> Fut,
    Fut: Future<Output = turborepo_api_client::Result<T>>,
{
    let outcome = session
        .run(|auth| {
            let future = operation(auth.token);
            async move {
                match future.await {
                    Ok(value) => Attempt::Done(value),
                    Err(err) if err.is_auth_rejection() => Attempt::Rejected(err),
                    Err(err) => Attempt::Failed(err),
                }
            }
        })
        .await;

    match outcome {
        SessionOutcome::Done(value) | SessionOutcome::Recovered(value) => Ok(value),
        SessionOutcome::Failed(err) | SessionOutcome::Rejected(err) => Err(err),
        SessionOutcome::RecoveryFailed { rejected, error } => {
            warn!("Failed to recover token for `turbo link`: {error}");
            Err(rejected)
        }
    }
}

/// Verifies that caching status for a team is enabled, or prompts the user to
/// enable it.
///
/// # Arguments
///
/// * `team_id`: ID for team selected
/// * `token`: API token
/// * `selected_team`: The team selected
///
/// returns: Result<(), Error>
pub(crate) async fn verify_caching_enabled<'a>(
    api_client: &(impl Client + CacheClient),
    team_id: &str,
    token: &Credential,
    selected_team: Option<SelectedTeam<'a>>,
) -> Result<(), Error> {
    let team_slug = selected_team.as_ref().map(|team| match team {
        SelectedTeam::Team(team) => team.slug.as_str(),
    });

    let response = api_client
        .get_caching_status(token, Some(team_id), team_slug)
        .await
        .map_err(Error::CachingStatusNotFound)?;

    match response.status {
        CachingStatus::Disabled => {
            let should_enable = should_enable_caching()?;
            if should_enable {
                match selected_team {
                    Some(SelectedTeam::Team(team)) if team.is_owner() => {
                        let url =
                            format!("https://vercel.com/teams/{}/settings/billing", team.slug);

                        enable_caching(&url)?;
                    }
                    None => {
                        let team = api_client
                            .get_team(token, team_id)
                            .await
                            .map_err(|err| Error::TeamRequest(err, team_id.to_string()))?
                            .ok_or_else(|| Error::TeamNotFound(team_id.to_string()))?;
                        let url =
                            format!("https://vercel.com/teams/{}/settings/billing", team.slug);

                        enable_caching(&url)?;
                    }
                    _ => {}
                }
            }

            Ok(())
        }
        CachingStatus::OverLimit => Err(Error::UsageLimit),
        CachingStatus::Paused => Err(Error::SpendingPaused),
        CachingStatus::Enabled => Ok(()),
    }
}

/// Links the repository to a Vercel scope and enables Remote Caching.
pub(crate) struct Link {
    pub no_gitignore: bool,
    pub scope: Option<String>,
    pub yes: bool,
}

/// The test-run early return or the configuration the link command reads.
pub(crate) enum LinkContext {
    TestRun,
    Config(Box<ConfigCtx>),
}

pub(crate) fn warn_on_team_flag(team_flag: bool) {
    if team_flag {
        warn!("team flag does not set the scope for linking. Use --scope instead.");
    }
}

impl CliCommand for Link {
    type Context = LinkContext;
    const NAME: &'static str = "link";

    async fn run(self, context: LinkContext, event: CommandEventBuilder) -> Result<i32, CliError> {
        let base = match context {
            LinkContext::TestRun => {
                turborepo_stdio::stdoutln!("Link test run successful");
                return Ok(0);
            }
            LinkContext::Config(base) => *base,
        };
        event.track_ui_mode(base.ui_mode());
        link(&base, self.scope, !self.no_gitignore, self.yes).await?;
        Ok(0)
    }
}

pub(crate) async fn link(
    base: &ConfigCtx,
    scope: Option<String>,
    modify_gitignore: bool,
    yes: bool,
) -> Result<(), Error> {
    let homedir_path = home_dir().ok_or_else(|| Error::HomeDirectoryNotFound)?;
    let homedir = homedir_path.to_string_lossy();
    let repo_root_with_tilde = base.repo_root.to_string().replacen(&*homedir, "~", 1);
    let api_url = base.api_client_opts().api_url.clone();
    let api_client = base.api_client()?;

    let token = base.api_client_opts().token.clone().ok_or_else(|| {
        let command = base.color_config.apply(BOLD.apply_to("`npx turbo login`"));
        if base.api_client_opts().vercel_dpop_login_detected {
            Error::VercelDpopLogin { command }
        } else {
            Error::TokenNotFound { command }
        }
    })?;
    let session = ApiSession::new(
        APIAuth {
            team_id: None,
            team_slug: None,
            token,
        },
        Arc::new(turborepo_auth::AuthCredentialProvider),
    );
    let _ = session.refresh_expired().await;

    turborepo_stdio::stdoutln!(
        "\n{}\n\n{}\n\nFor more information, visit: {}\n",
        base.color_config.rainbow(">>> Remote Caching"),
        REMOTE_CACHING_INFO,
        REMOTE_CACHING_URL
    );

    if !yes && !should_link_remote_cache(base, &repo_root_with_tilde)? {
        return Err(Error::NotLinking);
    }

    with_recovered_token(&session, |token| {
        let api_client = &api_client;
        async move { api_client.get_user(&token).await }
    })
    .await
    .map_err(Error::UserNotFound)?;

    let teams_response = with_recovered_token(&session, |token| {
        let api_client = &api_client;
        async move { api_client.get_teams(&token).await }
    })
    .await
    .map_err(|err| teams_request_error(err, &api_url))?;

    let selected_team = if let Some(team_slug) = scope {
        SelectedTeam::Team(
            teams_response
                .teams
                .iter()
                .find(|team| team.slug == team_slug)
                .ok_or_else(|| Error::TeamNotFound(team_slug.to_string()))?,
        )
    } else {
        select_team(base, &teams_response.teams)?
    };

    let team_id = match selected_team {
        SelectedTeam::Team(team) => team.id.as_str(),
    };

    let token = session.token();
    verify_caching_enabled(&api_client, team_id, &token, Some(selected_team.clone())).await?;

    let local_config_path = base.local_config_path();
    let before = local_config_path
        .read_existing_to_string()
        .map_err(|e| config::Error::FailedToReadConfig {
            config_path: local_config_path.clone(),
            error: e,
        })?
        .unwrap_or_else(|| String::from("{}"));

    let no_preexisting_id = unset_path(&before, &["teamid"], false)?.unwrap_or(before);
    let no_preexisting_slug =
        unset_path(&no_preexisting_id, &["teamslug"], false)?.unwrap_or(no_preexisting_id);

    let after = set_path(&no_preexisting_slug, &["teamId"], &format!("\"{team_id}\""))?;
    let local_config_path = base.local_config_path();
    local_config_path
        .ensure_dir()
        .map_err(|error| config::Error::FailedToSetConfig {
            config_path: local_config_path.clone(),
            error,
        })?;
    local_config_path
        .create_with_contents(after)
        .map_err(|error| config::Error::FailedToSetConfig {
            config_path: local_config_path.clone(),
            error,
        })?;

    let chosen_team_name = match selected_team {
        SelectedTeam::Team(team) => team.name.as_str(),
    };

    if modify_gitignore {
        ensure_turbo_is_gitignored(&base.repo_root).map_err(|error| {
            config::Error::FailedToSetConfig {
                config_path: base.repo_root.join_component(".gitignore"),
                error,
            }
        })?;
    }

    turborepo_stdio::stdoutln!(
        "
    {}  Turborepo CLI authorized for {}

    {}
        ",
        base.color_config.rainbow(">>> Success!"),
        base.color_config.apply(BOLD.apply_to(chosen_team_name)),
        GREY.apply_to("To disable Remote Caching, run `npx turbo unlink`")
    );
    Ok(())
}

fn should_enable_caching() -> Result<bool, Error> {
    let theme = DialoguerTheme::default();

    Confirm::with_theme(&theme)
        .with_prompt(
            "Remote Caching was previously disabled for this team. Would you like to enable it \
             now?",
        )
        .default(true)
        .interact()
        .map_err(Error::UserCanceled)
}

#[cfg(test)]
fn select_team<'a>(_: &ConfigCtx, teams: &'a [Team]) -> Result<SelectedTeam<'a>, Error> {
    let mut rng = rand::rng();
    let idx = rng.random_range(0..teams.len());
    Ok(SelectedTeam::Team(&teams[idx]))
}

#[cfg(not(test))]
fn select_team<'a>(base: &ConfigCtx, teams: &'a [Team]) -> Result<SelectedTeam<'a>, Error> {
    let team_names = teams
        .iter()
        .map(|team| team.name.as_str())
        .collect::<Vec<_>>();

    let theme = DialoguerTheme {
        active_item_style: Style::new().cyan().bold(),
        active_item_prefix: Style::new().cyan().bold().apply_to(">".to_string()),
        prompt_prefix: Style::new().dim().bold().apply_to("?".to_string()),
        values_style: Style::new().cyan(),
        ..DialoguerTheme::default()
    };

    let prompt = format!(
        "{}\n  {}",
        base.color_config.apply(BOLD.apply_to(
            "Which Vercel scope (and Remote Cache) do you want associated with this Turborepo?",
        )),
        base.color_config
            .apply(CYAN.apply_to("[Use arrows to move, type to filter]"))
    );

    let selection = FuzzySelect::with_theme(&theme)
        .with_prompt(prompt)
        .items(&team_names)
        .default(0)
        .interact()
        .map_err(Error::UserCanceled)?;

    Ok(SelectedTeam::Team(&teams[selection]))
}

#[cfg(test)]
fn should_link_remote_cache(_: &ConfigCtx, _: &str) -> Result<bool, Error> {
    Ok(true)
}

#[cfg(not(test))]
fn should_link_remote_cache(base: &ConfigCtx, location: &str) -> Result<bool, Error> {
    let prompt = format!(
        "{}{} {}{}",
        base.color_config.apply(BOLD.apply_to(GREY.apply_to("? "))),
        base.color_config
            .apply(BOLD.apply_to("Enable Vercel Remote Cache for")),
        base.color_config
            .apply(BOLD.apply_to(CYAN.apply_to(location))),
        base.color_config.apply(BOLD.apply_to(" ?"))
    );

    Confirm::new()
        .with_prompt(prompt)
        .interact()
        .map_err(Error::UserCanceled)
}

/// Explains a failed team lookup when the API isn't Vercel's, since a
/// self-hosted Remote Cache is connected through `turbo.json` instead.
fn teams_request_error(error: turborepo_api_client::Error, api_url: &str) -> Error {
    if turborepo_api_client::is_vercel_url(api_url) {
        Error::TeamsRequest(error)
    } else {
        Error::SelfHostedTeamsRequest(error)
    }
}

fn enable_caching(url: &str) -> Result<(), Error> {
    webbrowser::open(url).map_err(|err| Error::OpenBrowser(url.to_string(), err))?;

    turborepo_stdio::stdoutln!("Visit {url} in your browser to enable Remote Caching");

    // We return an error no matter what
    Err(Error::EnableCaching)
}

#[cfg(test)]
mod test {
    use std::{fs, time::Duration};

    use anyhow::Result;
    use tempfile::{NamedTempFile, TempDir};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use turbopath::AbsoluteSystemPathBuf;
    use turborepo_style::ColorConfig;
    use turborepo_vercel_api_mock::start_test_server;

    use crate::{
        commands::{ConfigCtx, link},
        config::TurborepoConfigBuilder,
    };

    /// Runs `turbo link` in a repository whose `turbo.json` points at `api_url`
    /// with the given `remoteCache` fields.
    async fn link_configured_repo(api_url: &str, remote_cache: &str) -> Result<(), link::Error> {
        let repo_root_tmp_dir = TempDir::new().unwrap();
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp_dir.path()).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents(format!(
                r#"{{"remoteCache": {{"apiUrl": "{api_url}"{remote_cache}}}}}"#
            ))
            .unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let user_config_file = NamedTempFile::new().unwrap();
        fs::write(user_config_file.path(), r#"{ "token": "hello" }"#).unwrap();
        let override_global_config_path =
            AbsoluteSystemPathBuf::try_from(user_config_file.path().to_path_buf()).unwrap();

        let config = TurborepoConfigBuilder::new(&repo_root)
            .with_global_config_path(override_global_config_path)
            .with_token(Some("hello".to_string()))
            .build()
            .unwrap();

        let ctx = ConfigCtx::from_config(
            repo_root.clone(),
            "1.0.0",
            ColorConfig::new(false),
            &crate::Env::capture(),
            &config,
            None,
        );

        let result = link::link(&ctx, None, false, false).await;

        // Linking is the only thing that writes the local team, so a cache that
        // can't be linked must never leave one behind.
        assert!(
            !repo_root
                .join_components(&[".turbo", "config.json"])
                .exists()
        );

        result
    }

    /// A self-hosted Remote Cache: it serves `/v2/user`, and like most of them
    /// it has no `/v2/teams` route.
    async fn spawn_self_hosted_cache() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let (status, body) = if request.starts_with("GET /v2/user") {
                    (
                        "200 OK",
                        r#"{"user":{"id":"usr_1","username":"user","email":"user@example.com","name":"User"}}"#,
                    )
                } else {
                    ("401 Unauthorized", r#"{"message":"unknown route"}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: \
                     {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        url
    }

    #[tokio::test]
    async fn test_link_points_self_hosted_cache_at_turbo_json() -> Result<()> {
        let api_url = spawn_self_hosted_cache().await;

        let err = link_configured_repo(&api_url, r#", "teamSlug": "my-team""#)
            .await
            .unwrap_err();

        assert!(
            matches!(err, link::Error::SelfHostedTeamsRequest(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("`remoteCache.teamSlug`"), "{err}");

        Ok(())
    }

    /// A 403 the API answered without a body, which arrives as a transport
    /// error rather than an error code.
    fn rejected_response() -> turborepo_api_client::Error {
        let response = reqwest::Response::from(
            http::Response::builder()
                .status(reqwest::StatusCode::FORBIDDEN)
                .body("")
                .unwrap(),
        );
        turborepo_api_client::Error::ReqwestError(response.error_for_status().unwrap_err())
    }

    fn unavailable_response() -> turborepo_api_client::Error {
        let response = reqwest::Response::from(
            http::Response::builder()
                .status(reqwest::StatusCode::SERVICE_UNAVAILABLE)
                .body("")
                .unwrap(),
        );
        turborepo_api_client::Error::ReqwestError(response.error_for_status().unwrap_err())
    }

    /// A token `--token` or `TURBO_TOKEN` supplied is never the stored Vercel
    /// credential, so there is nothing to recover and the failure comes back
    /// unchanged after a single attempt.
    #[tokio::test]
    async fn test_link_returns_a_rejected_token_unchanged_without_a_replacement() {
        let session = turborepo_api_client::ApiSession::from_token(
            turborepo_secret::Credential::from("expired-token"),
            std::sync::Arc::new(turborepo_auth::AuthCredentialProvider),
        );
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let operation_attempts = attempts.clone();

        let error = super::with_recovered_token(&session, move |_| {
            let operation_attempts = operation_attempts.clone();
            async move {
                operation_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err::<(), _>(rejected_response())
            }
        })
        .await
        .unwrap_err();

        assert!(error.is_auth_rejection(), "{error}");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(session.token().expose(), "expired-token");
    }

    /// A failing service is not a rejected credential, so `link` hands the
    /// failure back unchanged.
    #[tokio::test]
    async fn test_link_does_not_recover_after_an_unavailable_response() {
        let session = turborepo_api_client::ApiSession::from_token(
            turborepo_secret::Credential::from("expired-token"),
            std::sync::Arc::new(turborepo_auth::AuthCredentialProvider),
        );
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let operation_attempts = attempts.clone();

        let error = super::with_recovered_token(&session, move |_| {
            let operation_attempts = operation_attempts.clone();
            async move {
                operation_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err::<(), _>(unavailable_response())
            }
        })
        .await
        .unwrap_err();

        assert!(!error.is_auth_rejection(), "{error}");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn test_vercel_team_lookup_failure_keeps_its_own_message() {
        let error = || turborepo_api_client::Error::UnknownStatus {
            code: "forbidden".to_string(),
            message: "Not authorized".to_string(),
            backtrace: std::backtrace::Backtrace::capture(),
        };

        assert!(matches!(
            super::teams_request_error(error(), "https://vercel.com/api"),
            link::Error::TeamsRequest(_)
        ));
        assert!(matches!(
            super::teams_request_error(error(), "https://token@vercel.com/api"),
            link::Error::SelfHostedTeamsRequest(_)
        ));
    }

    #[tokio::test]
    async fn test_link_remote_cache() -> Result<()> {
        // user config
        let user_config_file = NamedTempFile::new().unwrap();
        fs::write(user_config_file.path(), r#"{ "token": "hello" }"#).unwrap();

        // repo
        let repo_root_tmp_dir = TempDir::new().unwrap();
        let handle = repo_root_tmp_dir.path();
        let repo_root = AbsoluteSystemPathBuf::try_from(handle).unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents("{}")
            .unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let repo_config_path = repo_root.join_components(&[".turbo", "config.json"]);
        repo_config_path.ensure_dir().unwrap();
        repo_config_path
            .create_with_contents(r#"{ "apiurl": "http://localhost:3000" }"#)
            .unwrap();

        let port = turborepo_vercel_api_mock::request_open_port().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(start_test_server(port, Some(ready_tx)));

        // Wait for server to be ready
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| anyhow::anyhow!("Test server failed to start"))??;

        let override_global_config_path =
            AbsoluteSystemPathBuf::try_from(user_config_file.path().to_path_buf())?;
        let file_inputs = turborepo_config::ConfigurationFileInputs {
            global_config_path: override_global_config_path.clone(),
            global_auth_path: override_global_config_path,
            legacy_auth_path: None,
        };

        let config = TurborepoConfigBuilder::new(&repo_root)
            .with_api_url(Some(format!("http://localhost:{}", port)))
            .with_login_url(Some(format!("http://localhost:{}", port)))
            .with_token(Some("token".to_string()))
            .build_with_inputs(std::collections::HashMap::new(), file_inputs.clone())?;

        let ctx = ConfigCtx::from_config(
            repo_root.clone(),
            "1.0.0",
            ColorConfig::new(false),
            &crate::Env::capture(),
            &config,
            None,
        );

        link::link(&ctx, None, true, false).await?;

        assert!(
            fs::read_to_string(repo_root.join_component(".gitignore"))?
                .lines()
                .any(|line| line == ".turbo")
        );
        handle.abort();

        // read the config
        let updated_config = TurborepoConfigBuilder::new(&ctx.repo_root)
            .build_with_inputs(std::collections::HashMap::new(), file_inputs)?;
        let team_id = updated_config.team_id();

        assert_eq!(team_id, Some(turborepo_vercel_api_mock::EXPECTED_TEAM_ID));

        Ok(())
    }

    #[tokio::test]
    async fn test_link_reports_vercel_dpop_login_when_token_is_missing() -> Result<()> {
        let tmp_dir = TempDir::new().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(tmp_dir.path()).unwrap();
        let repo_root = root.join_component("repo");
        repo_root.create_dir_all().unwrap();
        repo_root
            .join_component("turbo.json")
            .create_with_contents("{}")
            .unwrap();
        repo_root
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let vercel_cli = root.join_component("com.vercel.cli");
        vercel_cli.create_dir_all().unwrap();
        vercel_cli
            .join_component("config.json")
            .create_with_contents(r#"{"dpopLogin": true}"#)
            .unwrap();

        let file_inputs = turborepo_config::ConfigurationFileInputs {
            global_config_path: root.join_components(&["turborepo", "config.json"]),
            global_auth_path: root.join_components(&["turborepo", "auth.json"]),
            legacy_auth_path: Some(vercel_cli.join_component("auth.json")),
        };

        let config = TurborepoConfigBuilder::new(&repo_root)
            .build_with_inputs(std::collections::HashMap::new(), file_inputs)?;

        let ctx = ConfigCtx::from_config(
            repo_root,
            "1.0.0",
            ColorConfig::new(false),
            &crate::Env::default(),
            &config,
            None,
        );

        let err = link::link(&ctx, None, false, true).await.unwrap_err();
        assert!(matches!(err, link::Error::VercelDpopLogin { .. }), "{err}");
        assert!(
            err.to_string().contains("device-bound DPoP login")
                && err.to_string().contains("turbo login"),
            "{err}"
        );

        Ok(())
    }
}
