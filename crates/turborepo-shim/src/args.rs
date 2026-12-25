// miette's Diagnostic derive macro generates code that triggers these warnings
#![allow(unused_assignments)]

use std::ffi::{OsStr, OsString};

use miette::{Diagnostic, SourceSpan};
use thiserror::Error;
use turbopath::AbsoluteSystemPathBuf;
use turborepo_style::ColorConfig;

// all arguments that result in a stdout that much be directly parsable and
// should not be paired with additional output (from the update notifier for
// example)
static TURBO_PURE_OUTPUT_ARGS: [&str; 6] = [
    "--json",
    "--dry",
    "--dry-run",
    "--dry=json",
    "--graph",
    "--dry-run=json",
];

static TURBO_SKIP_NOTIFIER_ARGS: [&str; 5] =
    ["--help", "--h", "--version", "--v", "--no-update-notifier"];

/// The global flags of a command line, as the scan of it through turbo's own
/// grammar read them.
///
/// Start-up answers every question below from this value instead of reading the
/// process arguments a second time. Each field is named after the field the
/// grammar declares in `turborepo_cli::cli::Args`, so the grammar stays the one
/// declaration of the spellings.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GlobalFlags {
    /// The `--cwd` this invocation asks for, before it is resolved against the
    /// invocation directory.
    pub cwd: Option<String>,
    /// The `--root-turbo-json` this invocation asks for, resolved the same way.
    pub root_turbo_json: Option<String>,
    /// Raw value from `--profile` (Some("") means flag present with no value).
    pub profile: Option<String>,
    /// Raw value from `--anon-profile` (Some("") means flag present with no
    /// value).
    pub anon_profile: Option<String>,
    /// Raw value from `--heap` (Some("") means flag present with no value).
    pub heap: Option<String>,
    pub skip_infer: bool,
    pub force_update_check: bool,
    pub color: bool,
    pub no_color: bool,
    /// Read from `--verbosity` and `-v` the way the CLI reads them.
    pub verbosity: usize,
}

/// Errors that can occur during shim argument parsing.
#[derive(Debug, Error, Diagnostic)]
pub enum Error {
    #[error(transparent)]
    #[diagnostic(transparent)]
    MultipleCwd(Box<MultipleCwd>),
    #[error("No value assigned to `--cwd` flag.")]
    #[diagnostic(code(turbo::shim::empty_cwd))]
    EmptyCwd {
        #[source_code]
        args_string: String,
        #[label = "Requires a path to be passed after it"]
        flag_range: SourceSpan,
    },
    #[error("No value assigned to `--root-turbo-json` flag.")]
    #[diagnostic(code(turbo::shim::empty_root_turbo_json))]
    EmptyRootTurboJson {
        #[source_code]
        args_string: String,
        #[label = "Requires a path to be passed after it"]
        flag_range: SourceSpan,
    },
    #[error("The {flag} flag is not supported. {suggestion}")]
    UnsupportedFlag { flag: String, suggestion: String },
    #[error("turbo arguments before `--` must be valid UTF-8, found {arg}")]
    #[diagnostic(
        code(turbo::shim::non_utf8_argument),
        help("Arguments after `--` are passed through unchanged.")
    )]
    NonUtf8 { arg: String },
}

#[derive(Debug, Error, Diagnostic)]
#[error("cannot have multiple `--cwd` flags in command")]
#[diagnostic(code(turbo::shim::multiple_cwd))]
pub struct MultipleCwd {
    #[source_code]
    args_string: String,
    #[label("first flag declared here")]
    flag1: Option<SourceSpan>,
    #[label("but second flag declared here")]
    flag2: Option<SourceSpan>,
    #[label("and here")]
    flag3: Option<SourceSpan>,
    // The user should get the idea after the first 4 examples.
    #[label("and here")]
    flag4: Option<SourceSpan>,
}

/// The names the grammar gives the flags start-up answers itself, so the words
/// that spell them are not passed on to another `turbo`.
///
/// The switches have no value: start-up applies them to its own logger and
/// update check. The two paths are resolved against the invocation directory,
/// and a hand-off changes directory to the repository root, so passing a
/// relative one on would resolve it twice.
pub const STARTUP_SWITCHES: [&str; 4] = ["skip-infer", "check-for-update", "color", "no-color"];
pub const STARTUP_PATHS: [&str; 2] = ["cwd", "root-turbo-json"];

/// The one start-up path whose value also travels on, in
/// `TURBO_INVOCATION_CWD`, for a `turbo` that changed directory to find the
/// repository root.
const CWD: &str = STARTUP_PATHS[0];

#[derive(Debug, PartialEq, Eq)]
pub struct ShimArgs {
    pub cwd: AbsoluteSystemPathBuf,
    pub invocation_dir: AbsoluteSystemPathBuf,
    pub skip_infer: bool,
    pub verbosity: usize,
    pub force_update_check: bool,
    pub remaining_turbo_args: Vec<String>,
    /// Kept byte-for-byte; only turbo's own arguments must be UTF-8.
    pub forwarded_args: Vec<OsString>,
    pub color: bool,
    pub no_color: bool,
    pub root_turbo_json: Option<AbsoluteSystemPathBuf>,
    /// Raw value from `--profile` (Some("") means flag present with no value).
    pub profile: Option<String>,
    /// Raw value from `--anon-profile` (Some("") means flag present with no
    /// value).
    pub anon_profile: Option<String>,
    /// Raw value from `--heap` (Some("") means flag present with no value).
    pub heap: Option<String>,
}

impl ShimArgs {
    /// The arguments start-up resolves before the strict parse, built from the
    /// global flags a scan of the command line read plus the words it read
    /// them from.
    ///
    /// `words` is everything before the first `--` and `tail` everything after
    /// it, or `None` when the line has no separator. The flags start-up answers
    /// itself are not passed on, so another
    /// `turbo` never reads them again. `--cwd` and `--root-turbo-json` are
    /// resolved here against the invocation directory, because a hand-off
    /// changes directory to the repository root and re-adds the config path
    /// absolute.
    pub fn new(
        invocation_dir: AbsoluteSystemPathBuf,
        globals: &GlobalFlags,
        words: &[OsString],
        tail: Option<&[OsString]>,
    ) -> Result<Self, Error> {
        let mut remaining_turbo_args = Vec::with_capacity(words.len());
        let mut cwd = None;
        let mut cwd_indices = Vec::new();
        let mut root_turbo_json = None;
        let mut index = 0;
        while index < words.len() {
            let text = Self::text_of(&words[index])?;
            let (name, attached) = split_long_flag(&text);
            let flag_index = index;
            if STARTUP_SWITCHES.contains(&name) && attached.is_none() {
                // Start-up reads these itself. A value attached to a switch is
                // not one of its spellings, and travels on to the parse that
                // reports it.
            } else if STARTUP_PATHS.contains(&name) {
                let value = match attached {
                    Some(value) => Some(value.to_string()),
                    None => match words.get(index + 1) {
                        // A word start-up answers is a flag of its own, not a
                        // path, so this one has no value. The grammar refuses a
                        // detached value that looks like a flag for the same
                        // reason, and the line names the flag that came first.
                        Some(next) if Self::start_up_answers(next) => None,
                        Some(next) => {
                            index += 1;
                            Some(Self::text_of(next)?)
                        }
                        None => None,
                    },
                };
                match value {
                    Some(path) if name == CWD => {
                        cwd_indices.push(flag_index);
                        cwd = Some(path);
                    }
                    None if name == CWD => {
                        let (spans, args_string) = Self::get_spans_in_args_string(
                            vec![flag_index],
                            Self::command_line(words, tail),
                        );
                        return Err(Error::EmptyCwd {
                            args_string,
                            flag_range: spans[0],
                        });
                    }
                    Some(path) => root_turbo_json = Some(path),
                    None => {
                        let (spans, args_string) = Self::get_spans_in_args_string(
                            vec![flag_index],
                            Self::command_line(words, tail),
                        );
                        return Err(Error::EmptyRootTurboJson {
                            args_string,
                            flag_range: spans[0],
                        });
                    }
                }
            } else if name == "debug" && attached.is_none() {
                return Err(Error::UnsupportedFlag {
                    flag: "--debug".to_string(),
                    suggestion: "Please use --verbosity instead.\n if you are trying to pass \
                                 `--debug` as a value, use `-- --debug`."
                        .to_string(),
                });
            } else {
                remaining_turbo_args.push(text);
            }
            index += 1;
        }

        if cwd_indices.len() > 1 {
            let (indices, args_string) =
                Self::get_spans_in_args_string(cwd_indices, Self::command_line(words, tail));

            let mut flags = indices.into_iter();
            return Err(Error::MultipleCwd(Box::new(MultipleCwd {
                args_string,
                flag1: flags.next(),
                flag2: flags.next(),
                flag3: flags.next(),
                flag4: flags.next(),
            })));
        }

        let cwd = cwd.map_or_else(
            || invocation_dir.clone(),
            |cwd| AbsoluteSystemPathBuf::from_unknown(&invocation_dir, cwd),
        );

        Ok(ShimArgs {
            cwd,
            root_turbo_json: root_turbo_json
                .map(|path| AbsoluteSystemPathBuf::from_unknown(&invocation_dir, path)),
            invocation_dir,
            skip_infer: globals.skip_infer,
            verbosity: globals.verbosity,
            force_update_check: globals.force_update_check,
            remaining_turbo_args,
            forwarded_args: tail.unwrap_or_default().to_vec(),
            color: globals.color,
            no_color: globals.no_color,
            profile: globals.profile.clone(),
            anon_profile: globals.anon_profile.clone(),
            heap: globals.heap.clone(),
        })
    }

    /// Returns the resolved profile file path and whether to include args
    /// (true for `--profile`, false for `--anon-profile`).
    pub fn profile_file_and_include_args(&self) -> Option<(String, bool)> {
        let resolve = |file: &str| -> String {
            if file.is_empty() {
                let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                    Ok(duration) => duration.as_millis(),
                    Err(_) => 0,
                };
                format!("profile.{now}")
            } else {
                file.to_string()
            }
        };

        match (self.profile.as_deref(), self.anon_profile.as_deref()) {
            (Some(file), None) => Some((resolve(file), true)),
            (None, Some(file)) => Some((resolve(file), false)),
            // Both set should be caught by the CLI parser later; just ignore here.
            _ => None,
        }
    }

    pub fn heap_profile_file(&self) -> Option<String> {
        self.heap.as_deref().map(|file| {
            if file.is_empty() {
                let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                    Ok(duration) => duration.as_millis(),
                    Err(_) => 0,
                };
                format!("heap.{now}.json")
            } else {
                file.to_string()
            }
        })
    }

    /// Whether start-up answers this word itself, so it is a flag rather than a
    /// value for the one before it.
    fn start_up_answers(word: &OsString) -> bool {
        let Some(text) = word.to_str() else {
            return false;
        };
        let (name, _) = split_long_flag(text);
        STARTUP_SWITCHES.contains(&name) || STARTUP_PATHS.contains(&name)
    }

    /// The command line as it was typed, for a diagnostic that points at one of
    /// its words. The separator is part of the line, so a diagnostic that says
    /// a flag has no value cannot appear to show it one. Never panics on
    /// non-UTF-8 input.
    fn command_line<'w>(
        words: &'w [OsString],
        tail: Option<&'w [OsString]>,
    ) -> impl Iterator<Item = &'w OsStr> {
        let words = words.iter().map(OsString::as_os_str);
        let tail = tail.into_iter().flat_map(|tail| {
            std::iter::once(OsStr::new("--")).chain(tail.iter().map(OsString::as_os_str))
        });
        words.chain(tail)
    }

    /// One word before `--`, which turbo itself reads and so must be UTF-8.
    fn text_of(word: &OsString) -> Result<String, Error> {
        word.to_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::NonUtf8 {
                arg: word.to_string_lossy().into_owned(),
            })
    }

    /// Takes a list of indices into the words of a command line, i.e.
    /// [\"--graph\", \"foo\", \"--cwd\"] and converts them into `SourceSpan`'s
    /// into the string of those words, i.e. \"-- graph foo --cwd\". Returns the
    /// spans and the args string, both built from the same words so a label
    /// always points at the text it names. Never panics on non-UTF-8 input.
    fn get_spans_in_args_string(
        mut args_indices: Vec<usize>,
        args: impl Iterator<Item = impl AsRef<OsStr>>,
    ) -> (Vec<SourceSpan>, String) {
        // Sort the indices to keep the invariant
        // that if i > j then output[i] > output[j]
        args_indices.sort();
        let words: Vec<String> = args
            .into_iter()
            .map(|word| word.as_ref().to_string_lossy().into_owned())
            .collect();
        let mut indices_in_args_string = Vec::new();
        let mut next = 0;
        let mut current_args_string_idx = 0;

        for (idx, word) in words.iter().enumerate() {
            if args_indices.get(next) == Some(&idx) {
                indices_in_args_string.push((current_args_string_idx, word.len()).into());
                next += 1;
            }
            current_args_string_idx += word.len() + 1;
        }

        (indices_in_args_string, words.join(" "))
    }

    // returns true if any flags result in pure json output to stdout
    fn has_json_flags(&self) -> bool {
        self.remaining_turbo_args
            .iter()
            .any(|arg| TURBO_PURE_OUTPUT_ARGS.contains(&arg.as_str()))
    }

    // returns true if any flags should bypass the update notifier
    fn has_notifier_skip_flags(&self) -> bool {
        self.remaining_turbo_args
            .iter()
            .any(|arg| TURBO_SKIP_NOTIFIER_ARGS.contains(&arg.as_str()))
    }

    pub fn should_check_for_update(&self) -> bool {
        if self.force_update_check {
            return true;
        }

        if self.has_notifier_skip_flags() || self.has_json_flags() {
            return false;
        }

        true
    }

    pub fn color_config(&self) -> ColorConfig {
        if self.no_color {
            ColorConfig::disabled_by_user()
        } else if self.color {
            // Do our best to enable ansi colors, but even if the terminal doesn't support
            // still emit ANSI escape sequences.
            Self::supports_ansi();
            ColorConfig::new(false)
        } else {
            ColorConfig::infer(Self::supports_ansi())
        }
    }

    #[cfg(windows)]
    fn supports_ansi() -> bool {
        // This call has the side effect of setting ENABLE_VIRTUAL_TERMINAL_PROCESSING
        // to true. https://learn.microsoft.com/en-us/windows/console/setconsolemode
        crossterm::ansi_support::supports_ansi()
    }

    #[cfg(not(windows))]
    fn supports_ansi() -> bool {
        true
    }
}

/// The long spelling a word names and the value it carried attached, e.g.
/// `("cwd", Some("apps"))` for `--cwd=apps` and `("cwd", None)` for `--cwd`.
/// A word that names no long flag yields an empty name and no value.
fn split_long_flag(word: &str) -> (&str, Option<&str>) {
    match word.strip_prefix("--") {
        Some(rest) => match rest.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (rest, None),
        },
        None => ("", None),
    }
}

#[cfg(test)]
mod test {
    use std::ffi::OsString;

    use miette::SourceSpan;
    use pretty_assertions::assert_eq;
    use test_case::test_case;
    use turbopath::AbsoluteSystemPathBuf;

    use super::{GlobalFlags, ShimArgs};

    fn dir() -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::new(if cfg!(windows) {
            "Z:\\some\\dir"
        } else {
            "/some/dir"
        })
        .unwrap()
    }

    /// The startup arguments the words before `--` and the words after it name,
    /// split where the scan of a command line splits them.
    fn parsed(globals: &GlobalFlags, args: &[&str]) -> Result<ShimArgs, super::Error> {
        let words: Vec<OsString> = args.iter().map(OsString::from).collect();
        let (words, tail) = match words.iter().position(|word| word == "--") {
            Some(separator) => (&words[..separator], Some(&words[separator + 1..])),
            None => (&words[..], None),
        };
        ShimArgs::new(dir(), globals, words, tail)
    }

    #[test_case(vec![3], vec!["--graph", "foo", "--cwd", "apple"], vec![(18, 5).into()])]
    #[test_case(vec![0], vec!["--graph", "foo", "--cwd"], vec![(0, 7).into()])]
    #[test_case(vec![0, 2], vec!["--graph", "foo", "--cwd"], vec![(0, 7).into(), (12, 5).into()])]
    #[test_case(vec![], vec!["--cwd"], vec![])]
    fn test_get_indices_in_arg_string(
        arg_indices: Vec<usize>,
        args: Vec<&'static str>,
        expected_indices_in_arg_string: Vec<SourceSpan>,
    ) {
        let (indices_in_args_string, args_string) =
            ShimArgs::get_spans_in_args_string(arg_indices, args.clone().into_iter());
        assert_eq!(indices_in_args_string, expected_indices_in_arg_string);
        // The label's source line is the same words the spans index into.
        assert_eq!(args_string, args.join(" "));
    }

    #[test]
    fn the_global_flags_are_the_scanned_ones_and_not_read_again_here() {
        let globals = GlobalFlags {
            skip_infer: true,
            force_update_check: true,
            color: true,
            verbosity: 3,
            profile: Some(String::new()),
            ..Default::default()
        };
        let args = parsed(&globals, &["run", "build"]).unwrap();
        assert!(args.skip_infer);
        assert!(args.force_update_check);
        assert!(args.color);
        assert_eq!(args.verbosity, 3);
        assert_eq!(args.profile.as_deref(), Some(""));
        assert!(args.profile_file_and_include_args().is_some());
        // A flag start-up resolves itself never reaches the next `turbo`.
        assert_eq!(args.remaining_turbo_args, ["run", "build"]);
    }

    #[test]
    fn profile_file_defaults_when_the_flag_has_no_value() {
        let default_profile = parsed(
            &GlobalFlags {
                profile: Some(String::new()),
                ..Default::default()
            },
            &["run", "build"],
        )
        .unwrap();
        let (file, include_args) = default_profile.profile_file_and_include_args().unwrap();
        assert!(
            file.starts_with("profile."),
            "expected default profile filename, got: {file}"
        );
        assert!(include_args);

        let default_anon = parsed(
            &GlobalFlags {
                anon_profile: Some(String::new()),
                ..Default::default()
            },
            &["run", "build"],
        )
        .unwrap();
        let (file, include_args) = default_anon.profile_file_and_include_args().unwrap();
        assert!(
            file.starts_with("profile."),
            "expected default profile filename, got: {file}"
        );
        assert!(!include_args);

        let custom = parsed(
            &GlobalFlags {
                profile: Some("custom.json".to_string()),
                ..Default::default()
            },
            &["run", "build"],
        )
        .unwrap();
        let (file, include_args) = custom.profile_file_and_include_args().unwrap();
        assert_eq!(file, "custom.json");
        assert!(include_args);
    }

    #[test]
    fn the_flags_start_up_answers_are_not_passed_on_and_the_rest_are() {
        let args = parsed(
            &GlobalFlags::default(),
            &[
                "--skip-infer",
                "--check-for-update",
                "--color",
                "--no-color",
                "--cwd",
                "apps",
                "--root-turbo-json=turbo.jsonc",
                "--verbosity",
                "2",
                "--profile=out.trace",
                "run",
                "build",
                "--",
                "--task-flag",
            ],
        )
        .unwrap();
        assert_eq!(
            args.remaining_turbo_args,
            ["--verbosity", "2", "--profile=out.trace", "run", "build"]
        );
        assert_eq!(args.cwd, dir().join_component("apps"));
        assert_eq!(
            args.root_turbo_json.as_ref(),
            Some(&dir().join_component("turbo.jsonc"))
        );
        assert_eq!(args.forwarded_args, ["--task-flag"]);
    }

    #[test]
    fn a_cwd_with_no_value_is_reported_at_its_own_word() {
        let error = parsed(&GlobalFlags::default(), &["foo", "bar", "--cwd"]).unwrap_err();
        let super::Error::EmptyCwd {
            args_string,
            flag_range,
        } = error
        else {
            panic!("expected the empty `--cwd` diagnostic")
        };
        assert_eq!(args_string, "foo bar --cwd");
        assert_eq!(flag_range, (8, 5).into());
    }

    #[test]
    fn a_root_turbo_json_with_no_value_is_reported_at_its_own_word() {
        let error = parsed(
            &GlobalFlags::default(),
            &["run", "build", "--root-turbo-json"],
        )
        .unwrap_err();
        let super::Error::EmptyRootTurboJson {
            args_string,
            flag_range,
        } = error
        else {
            panic!("expected the empty `--root-turbo-json` diagnostic")
        };
        assert_eq!(args_string, "run build --root-turbo-json");
        assert_eq!(flag_range, (10, 17).into());
    }

    #[test]
    fn a_word_start_up_answers_is_not_taken_as_a_path() {
        // Each path flag is missing its value, and the first one in the line is
        // the one reported.
        let error = parsed(&GlobalFlags::default(), &["--root-turbo-json", "--cwd"]).unwrap_err();
        assert!(matches!(error, super::Error::EmptyRootTurboJson { .. }));
        let error = parsed(&GlobalFlags::default(), &["--cwd", "--no-color"]).unwrap_err();
        assert!(matches!(error, super::Error::EmptyCwd { .. }));
        // A word start-up does not answer is still a path.
        let args = parsed(&GlobalFlags::default(), &["--cwd", "--bar"]).unwrap();
        assert_eq!(args.cwd, dir().join_component("--bar"));
    }

    #[test]
    fn a_missing_value_diagnostic_shows_the_separator_it_stops_at() {
        let error = parsed(&GlobalFlags::default(), &["--cwd", "--", "foo"]).unwrap_err();
        let super::Error::EmptyCwd {
            args_string,
            flag_range,
        } = error
        else {
            panic!("expected the empty `--cwd` diagnostic")
        };
        // The line a reader typed, so the flag does not appear to have a value.
        assert_eq!(args_string, "--cwd -- foo");
        assert_eq!(flag_range, (0, 5).into());
    }

    #[test]
    fn every_cwd_is_labelled_once() {
        // The fourth label is one more than a reader needs: it says "and here".
        let error = parsed(
            &GlobalFlags::default(),
            &[
                "--cwd", "foo", "--cwd", "--bar", "--cwd", "baz", "--cwd", "qux",
            ],
        )
        .unwrap_err();
        let super::Error::MultipleCwd(error) = error else {
            panic!("expected the multiple `--cwd` diagnostic")
        };
        assert_eq!(
            error.to_string(),
            "cannot have multiple `--cwd` flags in command"
        );
        assert_eq!(
            error.args_string,
            "--cwd foo --cwd --bar --cwd baz --cwd qux"
        );
        assert_eq!(error.flag1, Some((0, 5).into()));
        assert_eq!(error.flag2, Some((10, 5).into()));
        assert_eq!(error.flag3, Some((22, 5).into()));
        assert_eq!(error.flag4, Some((32, 5).into()));
    }

    #[test]
    fn the_debug_flag_is_refused_with_the_verbosity_hint() {
        let error = parsed(&GlobalFlags::default(), &["run", "build", "--debug"]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "The --debug flag is not supported. Please use --verbosity instead.\n if you are \
             trying to pass `--debug` as a value, use `-- --debug`."
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_arguments_are_forwarded_exactly_or_rejected_before_the_separator() {
        use std::os::unix::ffi::OsStringExt;

        let bad = OsString::from_vec(vec![b'a', 0xff, b'z']);
        let words = [
            OsString::from("run"),
            OsString::from("build"),
            OsString::from("--"),
            bad.clone(),
            OsString::from("--"),
            OsString::from("--cwd"),
        ];
        let tail = &words[3..];
        let args = ShimArgs::new(dir(), &GlobalFlags::default(), &words[..2], Some(tail)).unwrap();
        assert_eq!(args.remaining_turbo_args, ["run", "build"]);
        assert_eq!(
            args.forwarded_args,
            [bad.clone(), "--".into(), "--cwd".into()]
        );
        // A word turbo reads itself must be UTF-8.
        let error = ShimArgs::new(dir(), &GlobalFlags::default(), &[bad], None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "turbo arguments before `--` must be valid UTF-8, found a\u{FFFD}z"
        );
    }
}
