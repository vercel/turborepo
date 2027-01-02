//! AI coding agent detection.
//!
//! Detects whether `turbo` is being invoked by an AI coding agent
//! (e.g. Claude Code, Cursor, Codex, etc.) by inspecting environment
//! variables and filesystem markers.
//!
//! Heuristics match [`@vercel/detect-agent`](https://github.com/vercel/vercel)
//! so that Turborepo and the Vercel CLI report the same agent names.

use std::{borrow::Cow, env, path::Path, sync::OnceLock};

static AGENT: OnceLock<Option<Cow<'static, str>>> = OnceLock::new();

const DEVIN_LOCAL_PATH: &str = "/opt/.devin";

const AGENT_ENV_RULES: &[(&[&str], &str)] = &[
    (&["CURSOR_TRACE_ID"], "cursor"),
    (&["CURSOR_AGENT"], "cursor-cli"),
    (&["GEMINI_CLI"], "gemini"),
    (&["CODEX_SANDBOX"], "codex"),
    (&["AUGMENT_AGENT"], "augment-cli"),
    (&["OPENCODE_CLIENT", "OPENCODE"], "opencode"),
    (&["CLAUDECODE", "CLAUDE_CODE"], "claude"),
    (&["REPL_ID"], "replit"),
];

#[allow(clippy::disallowed_methods)]
pub fn get_agent() -> Option<&'static str> {
    AGENT
        .get_or_init(|| {
            detect_in(
                |name| env::var(name).ok(),
                || Path::new(DEVIN_LOCAL_PATH).exists(),
            )
        })
        .as_deref()
}

/// Detection heuristics in priority order, matching `@vercel/detect-agent`.
fn detect_in(
    lookup: impl Fn(&str) -> Option<String>,
    has_devin_marker: impl FnOnce() -> bool,
) -> Option<Cow<'static, str>> {
    if let Some(val) = lookup("AI_AGENT") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(Cow::Owned(trimmed.to_owned()));
        }
    }

    for &(vars, agent) in AGENT_ENV_RULES {
        if vars
            .iter()
            .any(|var| lookup(var).is_some_and(|val| !val.is_empty()))
        {
            return Some(Cow::Borrowed(agent));
        }
    }

    if has_devin_marker() {
        return Some(Cow::Borrowed("devin"));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    type EnvPairs<'a> = &'a [(&'a str, &'a str)];

    fn detect_from(vars: EnvPairs<'_>, devin_marker: bool) -> Option<String> {
        detect_in(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            },
            || devin_marker,
        )
        .map(Cow::into_owned)
    }

    #[test]
    fn detects_agents_from_input_maps_empty_values_and_casing() {
        let cases: &[(EnvPairs<'_>, bool, Option<&str>)] = &[
            (&[], false, None),
            (&[("UNRELATED", "1")], false, None),
            (&[("AI_AGENT", "custom-agent")], false, Some("custom-agent")),
            (&[("AI_AGENT", "  my-agent  ")], false, Some("my-agent")),
            (
                &[("AI_AGENT", "  MyCustomAgent  ")],
                false,
                Some("MyCustomAgent"),
            ),
            (&[("AI_AGENT", "")], false, None),
            (&[("AI_AGENT", "   \t\n  ")], false, None),
            (&[("CURSOR_TRACE_ID", "some-uuid")], false, Some("cursor")),
            (&[("CURSOR_AGENT", "1")], false, Some("cursor-cli")),
            (&[("GEMINI_CLI", "1")], false, Some("gemini")),
            (&[("CODEX_SANDBOX", "seatbelt")], false, Some("codex")),
            (&[("AUGMENT_AGENT", "1")], false, Some("augment-cli")),
            (&[("OPENCODE_CLIENT", "opencode")], false, Some("opencode")),
            (&[("OPENCODE", "1")], false, Some("opencode")),
            (&[("CLAUDECODE", "1")], false, Some("claude")),
            (&[("CLAUDE_CODE", "1")], false, Some("claude")),
            (&[("REPL_ID", "1")], false, Some("replit")),
            (&[], true, Some("devin")),
            (&[("CURSOR_TRACE_ID", "")], false, None),
            (&[("OPENCODE_CLIENT", ""), ("OPENCODE", "")], false, None),
            (&[("CLAUDECODE", ""), ("CLAUDE_CODE", "")], false, None),
            (&[("CURSOR_TRACE_ID", " ")], false, Some("cursor")),
            (&[("ai_agent", "custom-agent")], false, None),
            (&[("cursor_trace_id", "some-uuid")], false, None),
            (&[("claude_code", "1")], false, None),
            (&[("opencode", "1")], false, None),
        ];

        for &(vars, devin_marker, expected) in cases {
            assert_eq!(
                detect_from(vars, devin_marker).as_deref(),
                expected,
                "vars={vars:?}, devin_marker={devin_marker}"
            );
        }
    }

    #[test]
    fn resolves_overlapping_signals_by_priority_with_empty_fallthrough() {
        let cases: &[(EnvPairs<'_>, bool, Option<&str>)] = &[
            (
                &[
                    ("AI_AGENT", "custom-priority"),
                    ("CURSOR_TRACE_ID", "some-uuid"),
                    ("CLAUDE_CODE", "1"),
                ],
                true,
                Some("custom-priority"),
            ),
            (
                &[("CURSOR_TRACE_ID", "some-uuid"), ("CURSOR_AGENT", "1")],
                false,
                Some("cursor"),
            ),
            (
                &[("CURSOR_TRACE_ID", "some-uuid"), ("CLAUDE_CODE", "1")],
                false,
                Some("cursor"),
            ),
            (
                &[("CURSOR_AGENT", "1"), ("GEMINI_CLI", "1")],
                false,
                Some("cursor-cli"),
            ),
            (
                &[("GEMINI_CLI", "1"), ("CODEX_SANDBOX", "seatbelt")],
                false,
                Some("gemini"),
            ),
            (
                &[("CODEX_SANDBOX", "seatbelt"), ("AUGMENT_AGENT", "1")],
                false,
                Some("codex"),
            ),
            (
                &[("AUGMENT_AGENT", "1"), ("OPENCODE", "1")],
                false,
                Some("augment-cli"),
            ),
            (
                &[("OPENCODE", "1"), ("CLAUDE_CODE", "1")],
                false,
                Some("opencode"),
            ),
            (
                &[("CLAUDECODE", "1"), ("REPL_ID", "1")],
                false,
                Some("claude"),
            ),
            (&[("REPL_ID", "1")], true, Some("replit")),
            (
                &[("AI_AGENT", "   "), ("CURSOR_TRACE_ID", "some-uuid")],
                false,
                Some("cursor"),
            ),
            (
                &[("AI_AGENT", ""), ("CLAUDE_CODE", "1")],
                false,
                Some("claude"),
            ),
            (&[("AI_AGENT", " \t ")], true, Some("devin")),
            (
                &[("CURSOR_TRACE_ID", ""), ("CURSOR_AGENT", "1")],
                false,
                Some("cursor-cli"),
            ),
            (
                &[("OPENCODE_CLIENT", ""), ("OPENCODE", "1")],
                false,
                Some("opencode"),
            ),
            (
                &[("CLAUDECODE", ""), ("CLAUDE_CODE", "1")],
                false,
                Some("claude"),
            ),
            (
                &[("CURSOR_TRACE_ID", ""), ("CLAUDE_CODE", "")],
                true,
                Some("devin"),
            ),
        ];

        for &(vars, devin_marker, expected) in cases {
            assert_eq!(
                detect_from(vars, devin_marker).as_deref(),
                expected,
                "vars={vars:?}, devin_marker={devin_marker}"
            );
        }
    }
}
