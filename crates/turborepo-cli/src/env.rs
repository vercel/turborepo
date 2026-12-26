//! The process environment, captured once at start-up.
//!
//! A variable a command depends on has one owner: the captured [`Env`], read
//! through a typed accessor. Tests build an `Env` from their own values instead
//! of changing the process environment.
#![allow(clippy::disallowed_methods)]

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    sync::Arc,
};

use turborepo_ci::{Vendor, is_ci_in};
use turborepo_run::opts::Ambient;

/// Short-circuits `turbo login`, `link` and `unlink`, and makes `turbo setup`
/// refuse, without touching the network or the store.
pub(crate) const TEST_RUN_ENV_VAR: &str = "TURBO_TEST_RUN";
const TURBO_TOKEN_ENV_VAR: &str = "TURBO_TOKEN";
const TERM_ENV_VAR: &str = "TERM";
const TERM_PROGRAM_ENV_VAR: &str = "TERM_PROGRAM";
const TERM_PROGRAM_VERSION_ENV_VAR: &str = "TERM_PROGRAM_VERSION";
const SHELL_ENV_VAR: &str = "SHELL";

/// The environment `turbo` was started with.
#[derive(Clone, Debug)]
pub struct Env {
    vars: Arc<HashMap<OsString, OsString>>,
    case_insensitive: bool,
}

impl Default for Env {
    fn default() -> Self {
        Self {
            vars: Arc::new(HashMap::new()),
            case_insensitive: cfg!(windows),
        }
    }
}

impl Env {
    /// Captures the process environment.
    pub fn capture() -> Self {
        Self::from_vars(std::env::vars_os())
    }

    /// Builds a snapshot from an arbitrary set of variables.
    pub fn from_vars(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self::from_vars_with_case(vars, cfg!(windows))
    }

    fn from_vars_with_case(
        vars: impl IntoIterator<Item = (OsString, OsString)>,
        case_insensitive: bool,
    ) -> Self {
        let map = vars
            .into_iter()
            .map(|(key, value)| {
                let key = if case_insensitive {
                    key.to_ascii_lowercase()
                } else {
                    key
                };
                (key, value)
            })
            .collect();
        Self {
            vars: Arc::new(map),
            case_insensitive,
        }
    }

    /// The value of `name`, when it is set to valid UTF-8.
    pub fn var(&self, name: &str) -> Option<&str> {
        self.var_os(name).and_then(OsStr::to_str)
    }

    /// The value of `name`, whether or not it is valid UTF-8.
    pub fn var_os(&self, name: &str) -> Option<&OsStr> {
        if self.case_insensitive {
            let lowered = name.to_ascii_lowercase();
            self.vars.get(OsStr::new(&lowered)).map(OsString::as_os_str)
        } else {
            self.vars.get(OsStr::new(name)).map(OsString::as_os_str)
        }
    }

    /// Every variable with its name lowercased, the form the configuration
    /// layer reads.
    pub fn lowercase_vars(&self) -> HashMap<OsString, OsString> {
        self.vars
            .iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value.clone()))
            .collect()
    }

    /// Whether `name` is set, whatever its value.
    pub fn is_set(&self, name: &str) -> bool {
        self.var_os(name).is_some()
    }

    /// Whether the environment is a CI environment.
    pub fn ci(&self) -> bool {
        is_ci_in(|name| self.var(name).map(str::to_owned))
    }

    /// The detected CI vendor, when running under a recognized CI provider.
    pub fn ci_vendor(&self) -> Option<&'static Vendor> {
        Vendor::infer_in(|name| self.var(name).map(str::to_owned))
    }

    /// Whether `TURBO_TOKEN` is set to a non-empty value.
    pub fn has_turbo_token(&self) -> bool {
        self.var(TURBO_TOKEN_ENV_VAR)
            .is_some_and(|value| !value.is_empty())
    }

    /// Ambient environment facts passed into run option resolution.
    pub fn ambient(&self) -> Ambient {
        Ambient {
            has_turbo_token: self.has_turbo_token(),
            ci_vendor_constant: self.ci_vendor().map(|vendor| vendor.constant),
        }
    }

    /// Whether the test-run trigger is set.
    pub fn test_run(&self) -> bool {
        self.is_set(TEST_RUN_ENV_VAR)
    }

    /// `TERM`, when set.
    pub fn term(&self) -> Option<&str> {
        self.var(TERM_ENV_VAR)
    }

    /// `TERM_PROGRAM`, when set.
    pub fn term_program(&self) -> Option<&str> {
        self.var(TERM_PROGRAM_ENV_VAR)
    }

    /// `TERM_PROGRAM_VERSION`, when set.
    pub fn term_program_version(&self) -> Option<&str> {
        self.var(TERM_PROGRAM_VERSION_ENV_VAR)
    }

    /// `SHELL`, when set.
    pub fn shell(&self) -> Option<&str> {
        self.var(SHELL_ENV_VAR)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{Env, TEST_RUN_ENV_VAR};

    fn env(pairs: &[(&str, &str)]) -> Env {
        Env::from_vars(
            pairs
                .iter()
                .map(|(key, value)| (OsString::from(key), OsString::from(value))),
        )
    }

    #[test]
    fn test_run_reads_the_namespaced_trigger_only() {
        assert!(env(&[(TEST_RUN_ENV_VAR, "1")]).test_run());
        assert!(
            env(&[(TEST_RUN_ENV_VAR, "")]).test_run(),
            "the trigger counts when it is set at all"
        );
        assert!(
            !env(&[("TEST_RUN", "1")]).test_run(),
            "the bare name is no longer a trigger"
        );
        assert!(!env(&[]).test_run());
    }

    #[test]
    fn ci_counts_only_non_empty_variables() {
        assert!(env(&[("CI", "1")]).ci());
        assert!(!env(&[("CI", "")]).ci());
        assert!(!env(&[]).ci());
    }

    #[test]
    fn ambient_reads_turbo_token_and_ci_vendor_from_snapshot() {
        assert_eq!(
            env(&[]).ambient(),
            turborepo_run::opts::Ambient {
                has_turbo_token: false,
                ci_vendor_constant: None,
            }
        );
        assert_eq!(
            env(&[("TURBO_TOKEN", ""), ("GITHUB_ACTIONS", "")]).ambient(),
            turborepo_run::opts::Ambient {
                has_turbo_token: false,
                ci_vendor_constant: None,
            }
        );
        assert_eq!(
            env(&[("TURBO_TOKEN", "sentinel"), ("GITHUB_ACTIONS", "true")]).ambient(),
            turborepo_run::opts::Ambient {
                has_turbo_token: true,
                ci_vendor_constant: Some("GITHUB_ACTIONS"),
            }
        );
        assert_eq!(
            env(&[("VERCEL", "1")]).ambient(),
            turborepo_run::opts::Ambient {
                has_turbo_token: false,
                ci_vendor_constant: Some("VERCEL"),
            }
        );
    }

    #[test]
    fn case_insensitive_mode_matches_mixed_case_names_for_windows() {
        let env = Env::from_vars_with_case(
            [
                (OsString::from("ci"), OsString::from("1")),
                (OsString::from("turbo_token"), OsString::from("sentinel")),
                (OsString::from("github_actions"), OsString::from("true")),
                (OsString::from("Term"), OsString::from("dumb")),
                (
                    OsString::from("term_program"),
                    OsString::from("Windows_Terminal"),
                ),
            ],
            true,
        );
        assert!(env.ci());
        assert_eq!(
            env.ambient(),
            turborepo_run::opts::Ambient {
                has_turbo_token: true,
                ci_vendor_constant: Some("GITHUB_ACTIONS"),
            }
        );
        assert_eq!(env.term(), Some("dumb"));
        assert_eq!(env.term_program(), Some("Windows_Terminal"));
    }

    #[test]
    fn terminal_and_shell_accessors_return_the_set_values() {
        let env = env(&[
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("TERM_PROGRAM_VERSION", "455"),
            ("SHELL", "/bin/zsh"),
        ]);

        assert_eq!(env.term(), Some("xterm-256color"));
        assert_eq!(env.term_program(), Some("Apple_Terminal"));
        assert_eq!(env.term_program_version(), Some("455"));
        assert_eq!(env.shell(), Some("/bin/zsh"));
    }

    #[test]
    fn lowercase_vars_lowercase_every_key() {
        let vars = env(&[("TURBO_SCM_BASE", "main"), ("Path", "/bin")]).lowercase_vars();

        assert_eq!(
            vars.get(OsString::from("turbo_scm_base").as_os_str())
                .unwrap(),
            "main"
        );
        assert_eq!(
            vars.get(OsString::from("path").as_os_str()).unwrap(),
            "/bin"
        );
    }

    #[test]
    fn var_needs_utf8_while_var_os_does_not() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::{OsStrExt, OsStringExt};

            let env = Env::from_vars([(
                OsString::from("TURBO_NON_UTF8"),
                OsString::from_vec(vec![b'a', 0xFF]),
            )]);

            assert_eq!(env.var("TURBO_NON_UTF8"), None);
            assert_eq!(
                env.var_os("TURBO_NON_UTF8").map(OsStrExt::as_bytes),
                Some(&[b'a', 0xFF][..])
            );
        }
    }
}
