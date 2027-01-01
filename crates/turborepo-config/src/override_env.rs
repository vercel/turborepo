use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
};

use turborepo_secret::{Credential, CredentialOrigin};
use turborepo_types::UIMode;

use crate::{
    ConfigLayer, ConfigLayerSource, Error, ResolvedConfig,
    env::{EnvReader, truth_env_var},
};

/*
Hi! If you're new here:
1. The general pattern is that:
  - ConfigLayer.token corresponds to TURBO_TOKEN or VERCEL_ARTIFACTS_TOKEN
  - ConfigLayer.team_id corresponds to TURBO_TEAMID or VERCEL_ARTIFACTS_OWNER
  - ConfigLayer.team_slug corresponds to TURBO_TEAM
1. We're ultimately poking around the env vars looking for _pairs_ that make sense.
   Since we presume that users are the only ones sending TURBO_* and Vercel is the only one sending VERCEL_*, we can make some assumptions.  Namely, we assume that if we have one of VERCEL_ARTIFACTS_OWNER or VERCEL_ARTIFACTS_TOKEN we will always have both.
1. Watch out for mixing up `TURBO_TEAM` and `TURBO_TEAMID`.  Same for ConfigLayer.team_id and ConfigLayer.team_slug.
*/

/// these correspond directly to the environment variables that this module
/// needs to do it's work
#[allow(non_snake_case)]
#[derive(Default, Debug, PartialEq)]
struct Input {
    TURBO_TEAM: Option<String>,
    TURBO_TEAMID: Option<String>,
    TURBO_TOKEN: Option<String>,
    VERCEL_ARTIFACTS_OWNER: Option<String>,
    VERCEL_ARTIFACTS_TOKEN: Option<String>,
}

impl<'a> TryFrom<&'a HashMap<OsString, OsString>> for Input {
    type Error = Error;

    fn try_from(environment: &'a HashMap<OsString, OsString>) -> Result<Self, Self::Error> {
        let env = EnvReader::new(environment);
        Ok(Self {
            TURBO_TEAM: env.string("TURBO_TEAM")?,
            TURBO_TEAMID: env.string("TURBO_TEAMID")?,
            TURBO_TOKEN: env.string("TURBO_TOKEN")?,
            VERCEL_ARTIFACTS_OWNER: env.string("VERCEL_ARTIFACTS_OWNER")?,
            VERCEL_ARTIFACTS_TOKEN: env.string("VERCEL_ARTIFACTS_TOKEN")?,
        })
    }
}

struct Output {
    /// maps to ConfigLayer.team_id
    team_id: Option<String>,
    team_slug: Option<String>,
    token: Option<String>,
    token_origin: Option<CredentialOrigin>,
}

impl From<Input> for Output {
    fn from(input: Input) -> Self {
        if input.TURBO_TOKEN.is_some()
            && (input.TURBO_TEAMID.is_some() || input.TURBO_TEAM.is_some())
        {
            Output {
                team_id: input.TURBO_TEAMID,
                team_slug: input.TURBO_TEAM,
                token: input.TURBO_TOKEN,
                token_origin: Some(CredentialOrigin::EnvironmentVariable("TURBO_TOKEN")),
            }
        } else if input.VERCEL_ARTIFACTS_TOKEN.is_some() && input.VERCEL_ARTIFACTS_OWNER.is_some() {
            Output {
                team_id: input.VERCEL_ARTIFACTS_OWNER,
                team_slug: input.TURBO_TEAM, /* this may or may not be Some, but if it is we can
                                              * pass it along too */
                token: input.VERCEL_ARTIFACTS_TOKEN,
                token_origin: Some(CredentialOrigin::EnvironmentVariable(
                    "VERCEL_ARTIFACTS_TOKEN",
                )),
            }
        } else {
            Output {
                team_id: input.TURBO_TEAMID.or(input.VERCEL_ARTIFACTS_OWNER),
                team_slug: input.TURBO_TEAM,
                token: None,
                token_origin: None,
            }
        }
    }
}

pub(crate) struct OverrideEnvVars<'a> {
    environment: &'a HashMap<OsString, OsString>,
    output: Output,
}

impl<'a> OverrideEnvVars<'a> {
    pub(crate) fn new(environment: &'a HashMap<OsString, OsString>) -> Result<Self, Error> {
        let input = Input::try_from(environment)?;
        let output = Output::from(input);

        Ok(Self {
            environment,
            output,
        })
    }

    fn ui(&self) -> Option<UIMode> {
        if let Some(ci) = self.environment.get(OsStr::new("ci")) {
            return truth_env_var(ci.to_str()?)?.then_some(UIMode::Stream);
        }
        // Any non-empty value counts (https://no-color.org), matching how
        // `ColorConfig` reads `NO_COLOR`.
        let no_color = self.environment.get(OsStr::new("no_color"))?;
        (!no_color.is_empty()).then_some(UIMode::Stream)
    }
}

impl<'a> ConfigLayerSource for OverrideEnvVars<'a> {
    fn layer(&self, _existing_config: &ResolvedConfig) -> Result<ConfigLayer, Error> {
        let output = ConfigLayer {
            team_id: self.output.team_id.clone(),
            token: self.output.token.clone().map(|token| {
                Credential::from(token).with_origin(
                    self.output
                        .token_origin
                        .unwrap_or(CredentialOrigin::Unspecified),
                )
            }),
            team_slug: self.output.team_slug.clone(),
            ui: self.ui(),
            ..Default::default()
        };
        Ok(output)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const VERCEL_ARTIFACTS_OWNER: &str = "valueof:VERCEL_ARTIFACTS_OWNER";
    const VERCEL_ARTIFACTS_TOKEN: &str = "valueof:VERCEL_ARTIFACTS_TOKEN";
    const TURBO_TEAMID: &str = "valueof:TURBO_TEAMID";
    const TURBO_TEAM: &str = "valueof:TURBO_TEAM";
    const TURBO_TOKEN: &str = "valueof:TURBO_TOKEN";

    fn read_layer(vars: &[(&str, &str)]) -> ConfigLayer {
        let env: HashMap<OsString, OsString> = vars
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect();
        OverrideEnvVars::new(&env)
            .unwrap()
            .layer(&ResolvedConfig::default())
            .unwrap()
    }

    #[test]
    fn exhaustive_artifact_and_turbo_env_combinations() {
        for mask in 0u8..32 {
            let has_turbo_team = (mask & 1) != 0;
            let has_turbo_teamid = (mask & 2) != 0;
            let has_turbo_token = (mask & 4) != 0;
            let has_vercel_owner = (mask & 8) != 0;
            let has_vercel_token = (mask & 16) != 0;

            let mut vars = Vec::new();
            if has_turbo_team {
                vars.push(("turbo_team", TURBO_TEAM));
            }
            if has_turbo_teamid {
                vars.push(("turbo_teamid", TURBO_TEAMID));
            }
            if has_turbo_token {
                vars.push(("turbo_token", TURBO_TOKEN));
            }
            if has_vercel_owner {
                vars.push(("vercel_artifacts_owner", VERCEL_ARTIFACTS_OWNER));
            }
            if has_vercel_token {
                vars.push(("vercel_artifacts_token", VERCEL_ARTIFACTS_TOKEN));
            }

            let layer = read_layer(&vars);
            let ctx = format!(
                "mask={mask:#07b} turbo=({has_turbo_team},{has_turbo_teamid},{has_turbo_token}) \
                 vercel=({has_vercel_owner},{has_vercel_token})"
            );

            let turbo_complete = has_turbo_token && (has_turbo_team || has_turbo_teamid);
            let vercel_complete = has_vercel_token && has_vercel_owner;

            assert_eq!(
                layer.team_slug.as_deref(),
                has_turbo_team.then_some(TURBO_TEAM),
                "{ctx}"
            );

            let token = layer
                .token
                .as_ref()
                .map(|cred| (cred.expose(), cred.origin()));
            match (turbo_complete, vercel_complete) {
                (true, _) => {
                    assert_eq!(
                        token,
                        Some((
                            TURBO_TOKEN,
                            CredentialOrigin::EnvironmentVariable("TURBO_TOKEN")
                        )),
                        "{ctx}"
                    );
                    assert_eq!(
                        layer.team_id.as_deref(),
                        has_turbo_teamid.then_some(TURBO_TEAMID),
                        "{ctx}"
                    );
                }
                (false, true) => {
                    assert_eq!(
                        token,
                        Some((
                            VERCEL_ARTIFACTS_TOKEN,
                            CredentialOrigin::EnvironmentVariable("VERCEL_ARTIFACTS_TOKEN"),
                        )),
                        "{ctx}"
                    );
                    assert_eq!(
                        layer.team_id.as_deref(),
                        Some(VERCEL_ARTIFACTS_OWNER),
                        "{ctx}"
                    );
                }
                (false, false) => {
                    assert_eq!(token, None, "{ctx}");
                    let expected_team_id = if has_turbo_teamid {
                        Some(TURBO_TEAMID)
                    } else if has_vercel_owner {
                        Some(VERCEL_ARTIFACTS_OWNER)
                    } else {
                        None
                    };
                    assert_eq!(layer.team_id.as_deref(), expected_team_id, "{ctx}");
                }
            }
        }
    }

    #[test]
    fn ui_mode_respects_ci_precedence_and_no_color_fallback() {
        for (vars, expected) in [
            (&[][..], None),
            (&[("no_color", "")][..], None),
            (&[("no_color", "1")][..], Some(UIMode::Stream)),
            (&[("no_color", "yes")][..], Some(UIMode::Stream)),
            (&[("ci", "true")][..], Some(UIMode::Stream)),
            (&[("ci", "1")][..], Some(UIMode::Stream)),
            (&[("ci", "false")][..], None),
            (&[("ci", "0")][..], None),
            (&[("ci", "")][..], None),
            (&[("ci", "maybe")][..], None),
            (&[("ci", "false"), ("no_color", "1")][..], None),
            (&[("ci", "0"), ("no_color", "1")][..], None),
            (
                &[("ci", "true"), ("no_color", "")][..],
                Some(UIMode::Stream),
            ),
        ] {
            assert_eq!(read_layer(vars).ui, expected, "vars={vars:?}");
        }
    }
}
