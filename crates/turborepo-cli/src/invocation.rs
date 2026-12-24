//! The command line, read once before any strict parsing.

use std::ffi::OsString;

use turborepo_shim::GlobalFlags;

use crate::cli::{Args, Verbosity};

/// The words a `turbo` process was handed, scanned through the grammar
/// [`Args`] declares rather than a list of flag names kept beside it.
///
/// Every step before the strict parse asks this value instead of reading the
/// process arguments again or walking the words on its own: the command name,
/// the global flags start-up resolves, and the words before and after `--`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation<'a> {
    args: &'a [OsString],
    /// Where the first `--` sits in `args`, when the line has one.
    separator: Option<usize>,
    command: Option<&'static str>,
    globals: GlobalFlags,
}

impl<'a> Invocation<'a> {
    /// Scan the raw arguments, program name first.
    ///
    /// The scan is lenient: a global `turbo` can be older than the repository's
    /// copy, so a word this build cannot place ends the scan instead of being
    /// reported. Whatever the words before it named is still returned.
    pub fn scan(args: &'a [OsString]) -> Self {
        let separator = args.iter().position(|word| word == "--");
        // The legacy `--single-package` flag is stripped before the grammar
        // reads the words, so `turbo --single-package hook bash` is the hook.
        let mut words: Vec<OsString> = Args::remove_single_package(args.to_vec()).1.collect();
        // A run flag may come before the command, and the strict parse inserts
        // the default command for it so the flags after it are in scope. Scan
        // the same line the strict parse reads, so a global it sees there (a
        // `--profile` before the command, say) is one this scan sees too.
        Args::normalize_leading_run_flags(&mut words);

        let argv: Vec<_> = words.iter().skip(1).map(OsString::as_os_str).collect();
        let mut parser = usage::Parser::new(Args::command(), &argv);
        let mut command = None;
        let mut globals = GlobalFlags::default();
        let mut verbosity = Verbosity::default();
        while let Some(Ok(event)) = parser.next_event() {
            match event {
                // The first command is the one that was typed; a nested one
                // (`turbo query ls`) is a subcommand of it.
                usage::Event::Command(named) => {
                    command.get_or_insert(named.name);
                }
                usage::Event::Flag { flag, value, .. } => match flag.name {
                    "cwd" => globals.cwd = value.map(text),
                    "root-turbo-json" => globals.root_turbo_json = value.map(text),
                    "heap" => globals.heap = value.map(text),
                    // `--profile` and `--anon-profile` take an optional value,
                    // so the grammar answers an empty one for a bare flag.
                    "profile" => globals.profile = Some(value.map_or_else(String::new, text)),
                    "anon-profile" => {
                        globals.anon_profile = Some(value.map_or_else(String::new, text));
                    }
                    "skip-infer" => globals.skip_infer = true,
                    "check-for-update" => globals.force_update_check = true,
                    "color" => globals.color = true,
                    "no-color" => globals.no_color = true,
                    "verbosity" => {
                        verbosity.verbosity = value.and_then(|value| text(value).parse().ok())
                    }
                    "v" => verbosity.v = verbosity.v.saturating_add(1),
                    _ => {}
                },
                _ => {}
            }
        }
        globals.verbosity = u8::from(verbosity).into();

        Self {
            args,
            separator,
            command,
            globals,
        }
    }

    /// The raw arguments this scan read.
    pub fn args(&self) -> &'a [OsString] {
        self.args
    }

    /// The words turbo reads itself: everything after the program name and
    /// before the first `--`.
    pub fn words(&self) -> &'a [OsString] {
        let end = self.separator.unwrap_or(self.args.len());
        self.args.get(1..end).unwrap_or_default()
    }

    /// The words after the first `--`, handed to the tasks unchanged.
    pub fn tail(&self) -> &'a [OsString] {
        match self.separator {
            Some(separator) => self.args.get(separator + 1..).unwrap_or_default(),
            None => &[],
        }
    }

    /// The global flags this scan read.
    pub fn globals(&self) -> &GlobalFlags {
        &self.globals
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

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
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

    #[test]
    fn an_empty_command_line_scans_to_nothing() {
        let invocation = Invocation::scan(&[]);
        assert_eq!(invocation.command(), None);
        assert!(invocation.words().is_empty());
        assert!(invocation.tail().is_empty());
        assert_eq!(
            invocation.globals(),
            &turborepo_shim::GlobalFlags::default()
        );
    }

    #[test]
    fn a_nested_subcommand_does_not_become_the_command() {
        assert_eq!(command(&["turbo", "query", "ls"]), Some("query"));
        assert_eq!(
            command(&["turbo", "query", "affected", "--packages"]),
            Some("query")
        );
        assert_eq!(command(&["turbo", "setup", "plan"]), Some("setup"));
        assert!(!is_global_command(&["turbo", "query", "hook"]));
    }

    #[test]
    fn the_scan_reads_the_global_flags_start_up_resolves() {
        let args = words(&[
            "turbo",
            "--cwd",
            "apps",
            "-vv",
            "--color",
            "--root-turbo-json=turbo.jsonc",
            "--heap=heap.json",
            "run",
            "build",
            "--",
            "--json",
        ]);
        let invocation = Invocation::scan(&args);
        let globals = invocation.globals();
        assert_eq!(globals.cwd.as_deref(), Some("apps"));
        assert_eq!(globals.verbosity, 2);
        assert!(globals.color);
        assert!(!globals.no_color);
        assert_eq!(globals.root_turbo_json.as_deref(), Some("turbo.jsonc"));
        assert_eq!(globals.heap.as_deref(), Some("heap.json"));
        assert_eq!(globals.profile, None);
        assert_eq!(
            invocation.words(),
            words(&[
                "--cwd",
                "apps",
                "-vv",
                "--color",
                "--root-turbo-json=turbo.jsonc",
                "--heap=heap.json",
                "run",
                "build"
            ])
        );
        assert_eq!(invocation.tail(), words(&["--json"]));
    }

    #[test]
    fn verbosity_is_read_the_way_the_cli_reads_it() {
        for (args, expected) in [
            (vec!["turbo", "-v"], 1),
            (vec!["turbo", "-vv"], 2),
            (vec!["turbo", "-vvv"], 3),
            (vec!["turbo", "--verbosity=3"], 3),
            (vec!["turbo", "--verbosity", "3"], 3),
            // A line that names both is a parse error the CLI reports; reading
            // it here answers what the CLI's own `Verbosity` answers, so the
            // subscription that renders that error matches the parse.
            (vec!["turbo", "--verbosity=3", "-vv"], 3),
            (vec!["turbo", "-vv", "--verbosity=3"], 3),
        ] {
            assert_eq!(
                Invocation::scan(&words(&args)).globals().verbosity,
                expected,
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_run_flag_before_the_command_is_scanned_where_the_strict_parse_reads_it() {
        // The strict parse inserts the default command for a leading run flag,
        // so `--profile` is in scope and start-up still writes the profile.
        let args = words(&["turbo", "--profile=out.trace", "build"]);
        let invocation = Invocation::scan(&args);
        assert_eq!(invocation.command(), Some("run"));
        assert_eq!(invocation.globals().profile.as_deref(), Some("out.trace"));
    }

    #[test]
    fn a_profile_after_the_command_is_read_for_a_bare_and_a_valued_flag() {
        for (args, expected) in [
            (
                vec!["turbo", "run", "build", "--profile=out.trace"],
                Some("out.trace"),
            ),
            (vec!["turbo", "run", "build", "--profile"], Some("")),
            (vec!["turbo", "run", "build", "--anon-profile"], Some("")),
            // After `--` it belongs to the tasks.
            (vec!["turbo", "run", "build", "--", "--profile=x"], None),
        ] {
            let scanned = words(&args);
            let invocation = Invocation::scan(&scanned);
            let profile = match args.contains(&"--anon-profile") {
                true => invocation.globals().anon_profile.clone(),
                false => invocation.globals().profile.clone(),
            };
            assert_eq!(profile.as_deref(), expected, "{args:?}");
        }
    }
}
