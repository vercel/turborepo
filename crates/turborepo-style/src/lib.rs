//! How `turbo` styles its own text: its colors, the print macros, and when
//! color is off.
mod color_strip_writer;

use std::{borrow::Cow, env, f64::consts::PI, sync::LazyLock, time::Duration};

use console::{Style, StyledObject};
use indicatif::{ProgressBar, ProgressStyle};
use turborepo_ci::is_ci_in;
#[doc(hidden)]
pub use turborepo_stdio as __stdio;

pub use crate::color_strip_writer::ColorStripWriter;

#[allow(clippy::disallowed_methods)]
pub fn start_spinner(color_config: &ColorConfig, message: &str) -> ProgressBar {
    let pb = ProgressBar::new_spinner();
    let ticks = spinner_ticks(color_config);
    let tick_strings: Vec<&str> = ticks.iter().map(String::as_str).collect();
    pb.set_style(ProgressStyle::default_spinner().tick_strings(&tick_strings));
    pb.set_message(message.to_string());
    // Ticking draws immediately, so it starts only once style and message are
    // set; otherwise the first frame is indicatif's unstyled default.
    if is_ci_in(|name| env::var(name).ok()) {
        pb.enable_steady_tick(Duration::from_secs(30));
    } else {
        pb.enable_steady_tick(Duration::from_millis(125));
    }

    pb
}

/// The spinner's frames, styled by the same rule as turbo's other text.
fn spinner_ticks(color_config: &ColorConfig) -> [String; 5] {
    let grey = |frame: &str| color_config.apply(GREY.apply_to(frame)).to_string();
    [
        "   ".to_owned(),
        grey(">  "),
        grey(">> "),
        grey(">>>"),
        ">>>".to_owned(),
    ]
}

#[macro_export]
macro_rules! color {
    ($ui:expr, $color:expr, $format_string:expr $(, $arg:expr)*) => {{
        let formatted_str = format!($format_string $(, $arg)*);

        let colored_str = $color.apply_to(formatted_str);

        $ui.apply(colored_str)
    }};
}

#[macro_export]
macro_rules! cprintln {
    ($ui:expr, $color:expr, $format_string:expr $(, $arg:expr)*) => {{
        let formatted_str = format!($format_string $(, $arg)*);

        let colored_str = $color.apply_to(formatted_str);

        $crate::__stdio::stdoutln!("{}", $ui.apply(colored_str))
    }};
}

#[macro_export]
macro_rules! cprint {
    ($ui:expr, $color:expr, $format_string:expr $(, $arg:expr)*) => {{
        let formatted_str = format!($format_string $(, $arg)*);

        let colored_str = $color.apply_to(formatted_str);

        $crate::__stdio::stdout!("{}", $ui.apply(colored_str))
    }};
}

#[macro_export]
macro_rules! cwrite {
    ($dst:expr, $ui:expr, $color:expr, $format_string:expr $(, $arg:expr)*) => {{
        let formatted_str = format!($format_string $(, $arg)*);

        let colored_str = $color.apply_to(formatted_str);

        write!($dst, "{}", $ui.apply(colored_str))
    }};
}

#[macro_export]
macro_rules! cwriteln {
    ($writer:expr, $ui:expr, $color:expr, $format_string:expr $(, $arg:expr)*) => {{
        let formatted_str = format!($format_string $(, $arg)*);

        let colored_str = $color.apply_to(formatted_str);

        writeln!($writer, "{}", $ui.apply(colored_str))
    }};
}

#[macro_export]
macro_rules! ceprintln {
    ($ui:expr, $color:expr, $format_string:expr $(, $arg:expr)*) => {{
        let formatted_str = format!($format_string $(, $arg)*);

        let colored_str = $color.apply_to(formatted_str);

        $crate::__stdio::stderrln!("{}", $ui.apply(colored_str))
    }};
}

#[macro_export]
macro_rules! ceprint {
    ($ui:expr, $color:expr, $format_string:expr $(, $arg:expr)*) => {{
        let formatted_str = format!($format_string $(, $arg)*);

        let colored_str = $color.apply_to(formatted_str);

        $crate::__stdio::stderr!("{}", $ui.apply(colored_str))
    }};
}

/// Helper struct to apply any necessary formatting to UI output
#[derive(Debug, Clone, Copy)]
pub struct ColorConfig {
    mode: ColorMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorMode {
    On,
    /// Off because of the environment, e.g. stdout isn't a TTY.
    Off,
    /// Off because the user asked (`--no-color`, `NO_COLOR`, `FORCE_COLOR=0`).
    /// Only this mode strips color from task output, so a non-TTY run (e.g.
    /// CI) shows task logs the way the task wrote them.
    OffByUser,
}

impl ColorConfig {
    pub fn new(should_strip_ansi: bool) -> Self {
        let mode = if should_strip_ansi {
            ColorMode::Off
        } else {
            ColorMode::On
        };
        Self { mode }
    }

    pub fn disabled_by_user() -> Self {
        Self {
            mode: ColorMode::OffByUser,
        }
    }

    /// Whether turbo's own output should omit ANSI styling.
    pub fn should_strip_ansi(&self) -> bool {
        self.mode != ColorMode::On
    }

    /// Whether color codes should be stripped from task output too.
    pub fn color_disabled_by_user(&self) -> bool {
        self.mode == ColorMode::OffByUser
    }

    /// Infer the color choice from environment variables and whether stdout is
    /// a terminal that supports ANSI codes.
    #[allow(clippy::disallowed_methods)]
    pub fn infer(supports_ansi: bool) -> Self {
        Self::infer_from(
            std::env::var("FORCE_COLOR").ok().as_deref(),
            env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()),
            turborepo_stdio::stdout().is_terminal(),
            supports_ansi,
        )
    }

    /// `FORCE_COLOR` takes precedence over `NO_COLOR`, matching Node.js.
    /// `NO_COLOR` counts when set to any non-empty value (https://no-color.org).
    fn infer_from(
        force_color: Option<&str>,
        no_color: bool,
        is_terminal: bool,
        supports_ansi: bool,
    ) -> Self {
        match force_color {
            Some("false" | "0") => Self::disabled_by_user(),
            Some("true" | "1" | "2" | "3") => Self::new(!supports_ansi),
            _ if no_color => Self::disabled_by_user(),
            _ => Self::new(!(supports_ansi && is_terminal)),
        }
    }

    /// Apply the UI color mode to the given styled object
    pub fn apply<D>(&self, obj: StyledObject<D>) -> StyledObject<D> {
        obj.force_styling(!self.should_strip_ansi())
    }

    fn rainbow_rgb(i: usize) -> (u8, u8, u8) {
        let f = 0.275;
        let r = (f * i as f64 + 4.0 * PI / 3.0).sin() * 127.0 + 128.0;
        let g = 45.0;
        let b = (f * i as f64).sin() * 127.0 + 128.0;

        (r as u8, g as u8, b as u8)
    }

    #[allow(clippy::disallowed_methods)]
    pub fn rainbow<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.should_strip_ansi() {
            return Cow::Borrowed(text);
        }

        // On the macOS Terminal, the rainbow colors don't show up correctly.
        if matches!(env::var("TERM_PROGRAM"), Ok(terminal_program) if terminal_program == "Apple_Terminal")
        {
            return BOLD.apply_to(MAGENTA.apply_to(text)).to_string().into();
        }

        let mut out = Vec::new();
        for (i, c) in text.char_indices() {
            let (r, g, b) = Self::rainbow_rgb(i);
            out.push(format!("\x1b[1m\x1b[38;2;{r};{g};{b}m{c}\x1b[0m\x1b[0;1m"));
        }
        out.push(RESET.to_string());

        Cow::Owned(out.join(""))
    }
}

pub static GREY: LazyLock<Style> = LazyLock::new(|| Style::new().dim());
pub static LIGHT_GREY: LazyLock<Style> = LazyLock::new(|| Style::new().color256(245));
pub static CYAN: LazyLock<Style> = LazyLock::new(|| Style::new().cyan());
pub static BOLD: LazyLock<Style> = LazyLock::new(|| Style::new().bold());
pub static MAGENTA: LazyLock<Style> = LazyLock::new(|| Style::new().magenta());
pub static YELLOW: LazyLock<Style> = LazyLock::new(|| Style::new().yellow());
pub static BOLD_YELLOW_REVERSE: LazyLock<Style> =
    LazyLock::new(|| Style::new().yellow().bold().reverse());
pub static UNDERLINE: LazyLock<Style> = LazyLock::new(|| Style::new().underlined());
pub static BOLD_CYAN: LazyLock<Style> = LazyLock::new(|| Style::new().cyan().bold());
pub static BOLD_GREEN: LazyLock<Style> = LazyLock::new(|| Style::new().green().bold());
pub static BOLD_RED: LazyLock<Style> = LazyLock::new(|| Style::new().red().bold());

pub const RESET: &str = "\x1b[0m";

#[cfg(test)]
mod test {
    use std::io::Write;

    use super::*;

    fn strip_bytes_whole_and_bytewise(input: &[u8]) -> Vec<u8> {
        let mut whole = Vec::new();
        {
            let mut writer = ColorStripWriter::new(&mut whole, true);
            writer.write_all(input).unwrap();
        }
        let mut bytewise = Vec::new();
        {
            let mut writer = ColorStripWriter::new(&mut bytewise, true);
            for b in input.chunks(1) {
                writer.write_all(b).unwrap();
            }
        }
        assert_eq!(whole, bytewise, "1-byte and whole stripping must agree");
        whole
    }

    #[test]
    fn exhaustive_color_inference_matrix() {
        let force_values = [
            None,
            Some("0"),
            Some("false"),
            Some("1"),
            Some("2"),
            Some("3"),
            Some("true"),
            Some(""),
            Some("invalid"),
        ];

        for force_color in force_values {
            for no_color in [false, true] {
                for is_terminal in [false, true] {
                    for supports_ansi in [false, true] {
                        let actual = ColorConfig::infer_from(
                            force_color,
                            no_color,
                            is_terminal,
                            supports_ansi,
                        );
                        let (expected_strip, expected_user_disabled) = match force_color {
                            Some("0" | "false") => (true, true),
                            Some("1" | "2" | "3" | "true") => (!supports_ansi, false),
                            _ if no_color => (true, true),
                            _ => (!(is_terminal && supports_ansi), false),
                        };

                        assert_eq!(
                            actual.should_strip_ansi(),
                            expected_strip,
                            "should_strip_ansi mismatch for force_color={force_color:?} \
                             no_color={no_color} is_terminal={is_terminal} \
                             supports_ansi={supports_ansi}"
                        );
                        assert_eq!(
                            actual.color_disabled_by_user(),
                            expected_user_disabled,
                            "color_disabled_by_user mismatch for force_color={force_color:?} \
                             no_color={no_color} is_terminal={is_terminal} \
                             supports_ansi={supports_ansi}"
                        );
                    }
                }
            }
        }

        assert!(!ColorConfig::new(false).should_strip_ansi());
        assert!(!ColorConfig::new(false).color_disabled_by_user());
        assert!(ColorConfig::new(true).should_strip_ansi());
        assert!(!ColorConfig::new(true).color_disabled_by_user());
        assert!(ColorConfig::disabled_by_user().should_strip_ansi());
        assert!(ColorConfig::disabled_by_user().color_disabled_by_user());
    }

    #[test]
    fn styled_output_stripped_matches_non_color_output_including_unicode() {
        let on = ColorConfig::new(false);
        let off_modes = [ColorConfig::new(true), ColorConfig::disabled_by_user()];

        assert_eq!(
            format!("{}", on.apply(GREY.apply_to("gray"))),
            "\u{1b}[2mgray\u{1b}[0m"
        );

        let all_styles: [&Style; 11] = [
            &GREY,
            &LIGHT_GREY,
            &CYAN,
            &BOLD,
            &MAGENTA,
            &YELLOW,
            &BOLD_YELLOW_REVERSE,
            &UNDERLINE,
            &BOLD_CYAN,
            &BOLD_GREEN,
            &BOLD_RED,
        ];
        let samples = ["", "gray", "café 🚀 日本語", "line 1\nline 2"];

        for style in all_styles {
            for sample in samples {
                let colored = format!("{}", on.apply(style.apply_to(sample)));
                if !sample.is_empty() {
                    assert!(
                        colored.contains('\x1b'),
                        "enabled style must emit ANSI for {sample:?}"
                    );
                }
                let stripped = strip_bytes_whole_and_bytewise(colored.as_bytes());
                assert_eq!(stripped, sample.as_bytes());

                for off in off_modes {
                    assert_eq!(format!("{}", off.apply(style.apply_to(sample))), sample);
                }
            }
        }

        for sample in samples {
            let mut colored_buf = Vec::new();
            cwriteln!(&mut colored_buf, on, BOLD_CYAN, "msg: {sample}").unwrap();
            let stripped = strip_bytes_whole_and_bytewise(&colored_buf);
            for off in off_modes {
                let mut plain_buf = Vec::new();
                cwriteln!(&mut plain_buf, off, BOLD_CYAN, "msg: {sample}").unwrap();
                assert_eq!(plain_buf, format!("msg: {sample}\n").as_bytes());
                assert_eq!(stripped, plain_buf);
                assert_eq!(format!("{}", color!(off, YELLOW, "{sample}")), sample);
            }

            let rainbow_on = on.rainbow(sample);
            assert_eq!(
                strip_bytes_whole_and_bytewise(rainbow_on.as_bytes()),
                sample.as_bytes()
            );
            for off in off_modes {
                let rainbow_off = off.rainbow(sample);
                assert!(matches!(rainbow_off, Cow::Borrowed(_)));
                assert_eq!(rainbow_off.as_ref(), sample);
            }
        }

        let styled_ticks = spinner_ticks(&on);
        assert!(
            styled_ticks.iter().any(|tick| tick.contains('\x1b')),
            "a spinner frame is styled when color is on: {styled_ticks:?}"
        );
        let stripped_ticks: Vec<String> = styled_ticks
            .iter()
            .map(|tick| String::from_utf8(strip_bytes_whole_and_bytewise(tick.as_bytes())).unwrap())
            .collect();
        for off in off_modes {
            let plain_ticks = spinner_ticks(&off);
            assert_eq!(plain_ticks, ["   ", ">  ", ">> ", ">>>", ">>>"]);
            assert_eq!(stripped_ticks, plain_ticks);
        }
    }
}
