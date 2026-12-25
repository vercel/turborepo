//! The command line, read once before any strict parsing.

use std::ffi::{OsStr, OsString};

use turborepo_shim::GlobalFlags;

use crate::cli::{Args, Verbosity};

/// What one pass over the words found, and the word it could not place.
#[derive(Debug, Default)]
struct Scan {
    command: Option<&'static str>,
    /// Where the default command began in the scanned words, when no declared
    /// command was named.
    default_command_start: Option<usize>,
    globals: GlobalFlags,
    /// The word the grammar refused, which a later pass reads around.
    unplaced: Option<Vec<u8>>,
}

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
    /// The words the grammar read, program name included, after the rewrites
    /// in front of the strict parse.
    scanned: Vec<OsString>,
    /// Where the default command began in `scanned`, after the program name.
    default_command_start: Option<usize>,
    command: Option<&'static str>,
    globals: GlobalFlags,
}

impl<'a> Invocation<'a> {
    /// Scan the raw arguments, program name first.
    ///
    /// The scan is lenient: a global `turbo` can be older than the repository's
    /// copy, so a word this build cannot place is skipped instead of being
    /// reported, and the startup flags after it are still read.
    pub fn scan(args: &'a [OsString]) -> Self {
        let separator = args.iter().position(|word| word == "--");
        // Scan the line the strict parse reads, rewrites and all: the trace
        // gate first, then the words `Args::new` reads, so a flag it reads in one
        // of those shapes (`--profile` before the command, on a task named
        // `trace`, in a trailing `config` question) is one this scan reads too.
        let words = Args::trace_is_a_task_without_the_gate(args.to_vec());
        let words = Args::normalized_words(words).words;

        let mut argv: Vec<&OsStr> = words.iter().skip(1).map(OsString::as_os_str).collect();
        let mut scan = Self::read(&argv);
        // The words before the first one this build cannot place name the
        // command: a word this build refuses must not put a command behind it in
        // place. That word is then dropped from this copy and the scan starts
        // again, so the startup flags behind it are still read. The words
        // themselves are untouched, so the unknown flag is still forwarded.
        let command = scan.command;
        let default_command_start = scan.default_command_start;
        while let Some(unplaced) = scan.unplaced.take() {
            let Some(index) = argv
                .iter()
                .position(|word| word.as_encoded_bytes() == unplaced)
            else {
                break;
            };
            argv.remove(index);
            scan = Self::read(&argv);
        }
        drop(argv);

        Self {
            args,
            separator,
            scanned: words,
            default_command_start,
            command,
            globals: scan.globals,
        }
    }

    /// The command these words name, read the way the scan reads them but
    /// without resolving a flag. The rewrites in front of the strict parse ask
    /// this to tell one command from another.
    pub(crate) fn named_command(words: &[OsString]) -> Option<&'static str> {
        let argv: Vec<&OsStr> = words.iter().skip(1).map(OsString::as_os_str).collect();
        Self::read(&argv).command
    }

    /// One pass over `argv` through the grammar, stopping at the end or at the
    /// first word it cannot place.
    fn read(argv: &[&OsStr]) -> Scan {
        let mut scan = Scan::default();
        let mut verbosity = Verbosity::default();
        let mut parser = usage::Parser::new(Args::command(), argv);
        while let Some(event) = parser.next_event() {
            match event {
                // The first command is the one that was typed; a nested one
                // (`turbo query ls`) is a subcommand of it.
                Ok(usage::Event::Command(named)) => {
                    if scan.command.is_none() {
                        scan.command = Some(named.name);
                        if !names_command_explicitly(argv, named.name) {
                            scan.default_command_start = Some(parser.command_start());
                        }
                    }
                }
                Ok(usage::Event::Flag { flag, value, .. }) => match flag.name {
                    "cwd" => scan.globals.cwd = value.map(text),
                    "root-turbo-json" => scan.globals.root_turbo_json = value.map(text),
                    "heap" => scan.globals.heap = value.map(text),
                    // `--profile` and `--anon-profile` take an optional value,
                    // so the grammar answers an empty one for a bare flag.
                    "profile" => {
                        scan.globals.profile = Some(value.map_or_else(String::new, text));
                    }
                    "anon-profile" => {
                        scan.globals.anon_profile = Some(value.map_or_else(String::new, text));
                    }
                    "skip-infer" => scan.globals.skip_infer = true,
                    "check-for-update" => scan.globals.force_update_check = true,
                    "color" => scan.globals.color = true,
                    "no-color" => scan.globals.no_color = true,
                    "verbosity" => {
                        verbosity.verbosity = value.and_then(|value| text(value).parse().ok());
                    }
                    "v" => verbosity.v = verbosity.v.saturating_add(1),
                    _ => {}
                },
                Ok(_) => {}
                Err(usage::Error::UnknownFlag { token }) => {
                    scan.unplaced = Some(token.to_vec());
                    break;
                }
                // A line turbo itself rejects. The strict parse reports it, and
                // the flags read so far still answer.
                Err(_) => break,
            }
        }
        scan.globals.verbosity = u8::from(verbosity).into();
        scan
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

    /// The words after the first `--`, handed to the tasks unchanged. `None`
    /// means the line has no separator, which reads differently from one that
    /// ends at it.
    pub fn tail(&self) -> Option<&'a [OsString]> {
        self.separator
            .map(|separator| self.args.get(separator + 1..).unwrap_or_default())
    }

    /// The words the grammar gave the default command: the first word after
    /// the global flags that named no declared command, followed by the words
    /// before `--`.
    ///
    /// Empty when the line named a declared command (`turbo run`,
    /// `turbo setup`) or had no such word.
    pub fn default_command_words(&self) -> &[OsString] {
        let Some(start) = self.default_command_start else {
            return &[];
        };
        let words = self.scanned.get(start + 1..).unwrap_or_default();
        let end = words
            .iter()
            .position(|word| word == "--")
            .unwrap_or(words.len());
        &words[..end]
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

/// Whether `argv` names `command` explicitly rather than handing its first
/// word to the default command. The same grammar is read with the default
/// command removed, where only a declared command name produces a command
/// event.
fn names_command_explicitly(argv: &[&OsStr], command: &str) -> bool {
    let root = Args::command();
    let without_default = usage::Command {
        default_subcommand: None,
        ..*root
    };
    let mut parser = usage::Parser::new(&without_default, argv);
    while let Some(event) = parser.next_event() {
        match event {
            Ok(usage::Event::Command(named)) => return named.name == command,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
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

    fn default_command_words(args: &[&str]) -> Vec<OsString> {
        Invocation::scan(&words(args))
            .default_command_words()
            .to_vec()
    }

    #[test]
    fn the_default_command_words_start_after_the_global_flags() {
        assert_eq!(
            default_command_words(&["turbo", "build"]),
            words(&["build"])
        );
        assert_eq!(
            default_command_words(&["turbo", "--cwd", "repo", "build", "--", "--json"]),
            words(&["build"])
        );
        assert_eq!(
            default_command_words(&["turbo", "--skip-infer", "__internal_lsp", "--probe", "--"]),
            words(&["__internal_lsp", "--probe"])
        );
    }

    #[test]
    fn a_global_value_named_run_does_not_hide_the_default_command() {
        assert_eq!(
            default_command_words(&["turbo", "--cwd", "run", "__internal_lsp", "--probe"]),
            words(&["__internal_lsp", "--probe"])
        );
    }

    #[test]
    fn a_declared_command_has_no_default_command_words() {
        for args in [
            vec!["turbo", "run", "build"],
            vec!["turbo", "run", "__internal_lsp"],
            vec!["turbo", "setup", "--help"],
            vec!["turbo", "query", "ls"],
            vec!["turbo", "hook", "bash"],
            vec!["turbo", "--", "build"],
            vec!["turbo", "--not-a-flag", "setup"],
        ] {
            assert!(default_command_words(&args).is_empty(), "{args:?}");
        }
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
    fn the_startup_flags_behind_a_word_this_build_cannot_place_are_still_read() {
        // A global `turbo` can be older than the repository's copy. The word it
        // cannot place is forwarded untouched, and the flags behind it are still
        // start-up's to answer.
        let args = words(&["turbo", "--concurrency=5", "--no-color", "config"]);
        assert!(Invocation::scan(&args).globals().no_color);
        let args = words(&["turbo", "--not-a-flag", "--skip-infer", "run", "build"]);
        assert!(Invocation::scan(&args).globals().skip_infer);
        // The command a refusal hides the way to is not put back in place.
        assert_eq!(Invocation::scan(&args).command(), None);
    }

    #[test]
    fn the_configuration_question_reads_the_profile_it_is_given() {
        // `turbo --concurrency=5 --profile=out.trace config` asks for the
        // configuration the run would use. The parse sets the trailing `config`
        // aside so the run flags are in scope, and start-up reads that same
        // line, so the profile is written.
        let args = words(&["turbo", "--concurrency=5", "--profile=out.trace", "config"]);
        let invocation = Invocation::scan(&args);
        assert_eq!(invocation.globals().profile.as_deref(), Some("out.trace"));
        assert_eq!(invocation.command(), Some("run"));
    }

    #[test]
    fn a_task_named_trace_reads_the_profile_it_is_given() {
        // With the gate off, `turbo trace` is a task named trace and the strict
        // parse rewrites the line before reading it. Start-up reads the same
        // line, or the profile it was asked for is never written.
        if crate::commands::trace::enabled() {
            return;
        }
        let args = words(&["turbo", "trace", "--profile=out.trace"]);
        let invocation = Invocation::scan(&args);
        assert_eq!(invocation.command(), Some("run"));
        assert_eq!(invocation.globals().profile.as_deref(), Some("out.trace"));
    }

    #[test]
    fn a_bare_invocation_named_config_scans_to_nothing() {
        // `exec -a config turbo` names the program `config` and passes nothing
        // else, which the scan must read rather than index past.
        let args = words(&["config"]);
        let invocation = Invocation::scan(&args);
        assert_eq!(invocation.command(), None);
        assert!(invocation.words().is_empty());
        assert_eq!(invocation.tail(), None);
    }

    #[test]
    fn an_empty_command_line_scans_to_nothing() {
        let invocation = Invocation::scan(&[]);
        assert_eq!(invocation.command(), None);
        assert!(invocation.words().is_empty());
        assert_eq!(invocation.tail(), None);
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
        assert_eq!(invocation.tail(), Some(words(&["--json"]).as_slice()));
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
