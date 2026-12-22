//! The command line, read once before any strict parsing.

use std::ffi::OsString;

use crate::cli::Args;

/// The words a `turbo` process was handed, scanned through the grammar
/// [`Args`] declares rather than a list of flag names kept beside it.
///
/// Every step before the strict parse asks this value instead of reading the
/// process arguments again or walking the words on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invocation<'a> {
    args: &'a [OsString],
    command: Option<&'static str>,
}

impl<'a> Invocation<'a> {
    /// Scan the raw arguments, program name first.
    ///
    /// The scan is lenient: a global `turbo` can be older than the repository's
    /// copy, so a word this build cannot place ends the scan instead of being
    /// reported. Whatever the words before it named is still returned.
    pub fn scan(args: &'a [OsString]) -> Self {
        // The legacy `--single-package` flag is stripped before the grammar
        // reads the words, so `turbo --single-package hook bash` is the hook.
        let stripped: Vec<OsString> = Args::remove_single_package(args.to_vec()).1.collect();
        let argv: Vec<_> = stripped.iter().skip(1).map(OsString::as_os_str).collect();
        let mut parser = usage::Parser::new(Args::command(), &argv);
        while let Some(Ok(event)) = parser.next_event() {
            if let usage::Event::Command(command) = event {
                return Self {
                    args,
                    command: Some(command.name),
                };
            }
        }
        Self {
            args,
            command: None,
        }
    }

    /// The raw arguments this scan read.
    pub fn args(&self) -> &'a [OsString] {
        self.args
    }

    /// The named command, when the words name one. Global values are consumed
    /// by the grammar, so a flag's value is never read as a command and a
    /// `--` tail never is either.
    pub fn command(&self) -> Option<&'static str> {
        self.command
    }

    /// Whether the words name `name`.
    pub fn is_command(&self, name: &str) -> bool {
        self.command() == Some(name)
    }

    /// Whether the invoking binary answers this invocation itself.
    ///
    /// `turbo setup` provisions the repository and `turbo hook` prints the
    /// shell integration for the prompt. Neither hands off to a repository's
    /// copy, reaches for a repository to infer, or writes a profile.
    pub fn is_global_command(&self) -> bool {
        matches!(self.command(), Some("setup" | "hook"))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::Invocation;

    fn words(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn command(args: &[&str]) -> Option<&'static str> {
        Invocation::scan(&words(args)).command()
    }

    fn is_global_command(args: &[&str]) -> bool {
        Invocation::scan(&words(args)).is_global_command()
    }

    #[test]
    fn the_command_grammar_consumes_global_values_and_task_names() {
        for (args, expected) in [
            (vec!["turbo", "setup"], Some("setup")),
            (vec!["turbo", "setup", "--help"], Some("setup")),
            (vec!["turbo", "setup", "--unknown"], Some("setup")),
            (
                vec!["turbo", "--cwd", "repo", "setup", "--offline"],
                Some("setup"),
            ),
            (vec!["turbo", "--token", "setup", "setup"], Some("setup")),
            (
                vec!["turbo", "--root-turbo-json=setup", "setup"],
                Some("setup"),
            ),
            (vec!["turbo", "hook", "bash"], Some("hook")),
            (vec!["turbo", "--skip-infer", "hook", "zsh"], Some("hook")),
            (vec!["turbo", "run", "setup"], Some("run")),
            (vec!["turbo", "build", "--", "setup"], Some("run")),
            (
                vec!["turbo", "--token", "setup", "run", "build"],
                Some("run"),
            ),
            (vec!["turbo", "--cwd", "setup", "bin"], Some("bin")),
            (
                vec!["turbo", "--root-turbo-json", "setup", "bin"],
                Some("bin"),
            ),
            (vec!["turbo", "exec", "--", "setup"], Some("exec")),
        ] {
            assert_eq!(command(&args), expected, "{args:?}");
        }
    }

    #[test]
    fn setup_and_hook_are_the_commands_the_invoking_binary_answers() {
        for (args, expected) in [
            (vec!["turbo", "setup"], true),
            (vec!["turbo", "setup", "--help"], true),
            (vec!["turbo", "setup", "--plan", "--unknown"], true),
            (vec!["turbo", "--cwd", "repo", "setup"], true),
            (vec!["turbo", "hook"], true),
            (vec!["turbo", "hook", "bash"], true),
            (vec!["turbo", "hook", "bash", "--export"], true),
            (vec!["turbo", "--skip-infer", "hook", "bash"], true),
            (vec!["turbo", "run", "setup"], false),
            (vec!["turbo", "build", "--", "setup"], false),
            (vec!["turbo", "build", "--", "hook"], false),
            (vec!["turbo", "--token", "hook", "run", "build"], false),
            (vec!["turbo", "exec", "--", "hook", "bash"], false),
            (vec!["turbo"], false),
            (vec!["turbo", "--help"], false),
        ] {
            assert_eq!(is_global_command(&args), expected, "{args:?}");
        }
    }

    #[test]
    fn a_word_the_grammar_cannot_place_ends_the_scan_without_an_error() {
        // A flag a newer `turbo` declares is still a word this build forwards.
        let args = words(&["turbo", "--not-a-flag", "setup"]);
        let invocation = Invocation::scan(&args);
        assert_eq!(invocation.command(), None);
        assert!(!invocation.is_global_command());
        assert_eq!(invocation.args(), args.as_slice());
    }

    #[test]
    fn the_stripped_single_package_flag_does_not_hide_the_command() {
        // The strict parse removes `--single-package` before the grammar reads
        // the words, so a `setup` or `hook` behind it is that command here too.
        assert_eq!(
            command(&["turbo", "--single-package", "hook", "bash"]),
            Some("hook")
        );
        assert_eq!(
            command(&["turbo", "--single-package", "setup", "--help"]),
            Some("setup")
        );
        assert!(is_global_command(&[
            "turbo",
            "--single-package",
            "hook",
            "bash"
        ]));
        // After `--` the word is a forwarded task argument, not this flag.
        assert_eq!(
            command(&["turbo", "run", "build", "--", "--single-package"]),
            Some("run")
        );
    }
}
