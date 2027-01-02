use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    process::Stdio,
};

use itertools::Itertools;
use turbopath::AbsoluteSystemPathBuf;

use crate::child::{StdioSetup, stdio_setup};

/// A command builder that can be used to build both regular
/// child processes and ones spawned hooked up to a PTY
#[derive(Debug, Clone)]
pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<AbsoluteSystemPathBuf>,
    env: BTreeMap<OsString, OsString>,
    open_stdin: bool,
    env_clear: bool,
    serial_group: Option<String>,
}

impl Command {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        let program = program.as_ref().to_os_string();
        Self {
            program,
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            open_stdin: false,
            env_clear: false,
            serial_group: None,
        }
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        self
    }

    pub fn current_dir(&mut self, dir: AbsoluteSystemPathBuf) -> &mut Self {
        self.cwd = Some(dir);
        self
    }

    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        for (ref key, ref val) in vars {
            self.env
                .insert(key.as_ref().to_os_string(), val.as_ref().to_os_string());
        }
        self
    }

    pub fn env<K, V>(&mut self, key: K, val: V) -> &mut Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.env
            .insert(key.as_ref().to_os_string(), val.as_ref().to_os_string());
        self
    }

    /// Configure the child process to spawn with a piped stdin
    pub fn open_stdin(&mut self) -> &mut Self {
        self.open_stdin = true;
        self
    }

    /// Clears the environment variables for the child process
    pub fn env_clear(&mut self) -> &mut Self {
        self.env_clear = true;
        self.env.clear();
        self
    }

    pub fn label(&self) -> String {
        format!(
            "({}) {} {}",
            self.cwd
                .as_deref()
                .map(|dir| dir.as_str())
                .unwrap_or_default(),
            self.program.to_string_lossy(),
            self.args.iter().map(|s| s.to_string_lossy()).join(" ")
        )
    }

    /// If stdin is expected to be opened
    pub fn will_open_stdin(&self) -> bool {
        self.open_stdin
    }

    /// Program for the command
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    /// Arguments for the command
    pub fn get_args(&self) -> &[OsString] {
        &self.args
    }

    /// Working directory for the command, if explicitly configured
    pub fn get_cwd(&self) -> Option<&AbsoluteSystemPathBuf> {
        self.cwd.as_ref()
    }

    /// Explicit environment variable overrides for the command
    pub fn get_env(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    /// Whether the parent process environment is cleared before applying `env`
    pub fn is_env_clear(&self) -> bool {
        self.env_clear
    }

    /// Mark this command as part of a mutually-exclusive execution group:
    /// the executor runs at most one command per group at a time. Used for
    /// tools that hold global locks (e.g. Cargo's build-directory lock),
    /// where concurrent processes cannot make progress anyway and just emit
    /// "waiting for file lock" noise.
    pub fn serial_group(&mut self, group: impl Into<String>) -> &mut Self {
        self.serial_group = Some(group.into());
        self
    }

    /// The command's mutually-exclusive execution group, if any.
    pub fn serial_group_name(&self) -> Option<&str> {
        self.serial_group.as_deref()
    }
}

impl From<Command> for std::process::Command {
    fn from(value: Command) -> Self {
        let Command {
            program,
            args,
            cwd,
            env,
            open_stdin,
            env_clear,
            serial_group: _,
        } = value;

        let mut cmd = std::process::Command::new(program);
        if env_clear {
            cmd.env_clear();
        }
        cmd.args(args)
            .envs(env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(match stdio_setup(open_stdin) {
                StdioSetup::Piped => Stdio::piped(),
                StdioSetup::Null => Stdio::null(),
            });
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd.as_std_path());
        }
        cmd
    }
}

impl From<Command> for tokio::process::Command {
    fn from(value: Command) -> Self {
        tokio::process::Command::from(std::process::Command::from(value))
    }
}

impl From<Command> for portable_pty::CommandBuilder {
    fn from(value: Command) -> Self {
        let Command {
            program,
            args,
            cwd,
            env,
            env_clear,
            ..
        } = value;
        let mut cmd = portable_pty::CommandBuilder::new(program);
        if env_clear {
            cmd.env_clear();
        }
        cmd.args(args);
        if let Some(cwd) = cwd {
            cmd.cwd(cwd.as_std_path());
        } else if let Ok(cwd) = std::env::current_dir() {
            // portably_pty defaults to a users home directory instead of cwd if one isn't
            // configured on the command builder.
            cmd.cwd(&cwd);
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd
    }
}
