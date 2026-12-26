//! The output decisions of one run, resolved from the options exactly once.

use serde::Serialize;
use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use crate::{DryRunMode, GraphOpts, ResolvedLogOrder, UIMode};

/// The output facts a command states before its output is resolved into an
/// [`OutputPlan`].
///
/// Every command that runs tasks fills this from its resolved options, so the
/// same inputs reach the same plan no matter which command asked.
#[derive(Clone, Debug)]
pub struct OutputRequest<'a> {
    /// `--json`: machine-readable NDJSON on stdout instead of human text.
    pub json: bool,
    /// The dry-run mode; a JSON dry run writes its report to stdout.
    pub dry_run: Option<DryRunMode>,
    /// The requested graph; a graph written to stdout makes stdout machine
    /// output.
    pub graph: Option<&'a GraphOpts>,
    /// The configured presenter, before machine output has its say.
    pub presenter: UIMode,
    /// The configured log order, before machine output has its say.
    pub log_order: ResolvedLogOrder,
    /// The structured log file named by `--log-file`, `logFile`, or
    /// `TURBO_LOG_FILE`, already resolved to an absolute path.
    pub log_file: Option<&'a AbsoluteSystemPath>,
}

/// Where one run's structured logs go.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct StructuredOutput {
    /// The NDJSON stream written to stdout in place of the terminal sinks,
    /// when `--json` asked for it.
    pub terminal: bool,
    /// The log file to write.
    pub file: Option<AbsoluteSystemPathBuf>,
}

impl StructuredOutput {
    /// Whether this run needs a structured sink at all.
    pub fn is_enabled(&self) -> bool {
        self.terminal || self.file.is_some()
    }
}

/// How one run's output reaches the screen and its log files.
///
/// Resolved once from an [`OutputRequest`], so the consequences of asking for
/// machine output live in one place instead of at every sink call site. The
/// structured sink installs from this plan, and the plan states what the
/// terminal sinks are allowed to do.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OutputPlan {
    /// Whether stdout is reserved for machine-readable output, leaving only
    /// warnings and errors on stderr.
    pub stdout_reserved: bool,
    /// The presenter that draws task output.
    pub presenter: UIMode,
    /// Whether task logs stream as they arrive or group by task.
    pub log_order: ResolvedLogOrder,
    /// Where structured logs go.
    pub structured: StructuredOutput,
}

impl OutputPlan {
    /// Resolve the output decisions of one run.
    ///
    /// Three flags put machine output on stdout, and each one reserves it:
    /// `--json` writes NDJSON there, `--dry=json` writes the dry run's report,
    /// and `--graph` writes a graph.
    ///
    /// `--json` also takes the terminal. It forces streaming rather than
    /// grouping, forces the stream presenter rather than the terminal UI, and
    /// gives the structured sink the terminal's place, so nothing human is
    /// interleaved with the NDJSON a script parses.
    pub fn resolve(request: OutputRequest<'_>) -> Self {
        let machine_stdout = matches!(request.dry_run, Some(DryRunMode::Json))
            || matches!(request.graph, Some(GraphOpts::Stdout));

        Self {
            stdout_reserved: request.json || machine_stdout,
            presenter: if request.json {
                UIMode::Stream
            } else {
                request.presenter
            },
            log_order: if request.json {
                ResolvedLogOrder::Stream
            } else {
                request.log_order
            },
            structured: StructuredOutput {
                terminal: request.json,
                file: request.log_file.map(|path| path.to_owned()),
            },
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::GraphOpts;

    fn request() -> OutputRequest<'static> {
        OutputRequest {
            json: false,
            dry_run: None,
            graph: None,
            presenter: UIMode::Tui,
            log_order: ResolvedLogOrder::Grouped,
            log_file: None,
        }
    }

    #[test]
    fn configured_output_is_kept_when_nothing_asks_for_machine_output() {
        let plan = OutputPlan::resolve(request());

        assert!(!plan.stdout_reserved, "stdout belongs to the user");
        assert_eq!(plan.presenter, UIMode::Tui);
        assert_eq!(plan.log_order, ResolvedLogOrder::Grouped);
        assert!(!plan.structured.is_enabled());
    }

    #[test]
    fn json_takes_stdout_and_the_terminal() {
        let plan = OutputPlan::resolve(OutputRequest {
            json: true,
            ..request()
        });

        assert!(plan.stdout_reserved, "--json keeps stdout machine-readable");
        assert_eq!(
            plan.presenter,
            UIMode::Stream,
            "--json never opens the terminal UI"
        );
        assert_eq!(
            plan.log_order,
            ResolvedLogOrder::Stream,
            "--json never groups, which would hold output back"
        );
        assert!(
            plan.structured.is_enabled() && plan.structured.terminal,
            "--json writes NDJSON to the terminal's stdout"
        );
    }

    #[test]
    fn timestamps_mode_survives_until_json_takes_the_terminal() {
        let plan = OutputPlan::resolve(OutputRequest {
            presenter: UIMode::StreamWithTimestamps,
            ..request()
        });
        assert_eq!(plan.presenter, UIMode::StreamWithTimestamps);

        let plan = OutputPlan::resolve(OutputRequest {
            json: true,
            presenter: UIMode::StreamWithTimestamps,
            ..request()
        });
        assert_eq!(
            plan.presenter,
            UIMode::Stream,
            "--json gives the terminal to the structured stream"
        );
    }

    #[test]
    fn json_keeps_a_configured_log_file_alongside_the_terminal_stream() {
        let repo_root = AbsoluteSystemPathBuf::try_from(std::env::current_dir().unwrap())
            .expect("current directory is absolute");
        let path = repo_root.join_components(&[".turbo", "logs", "run.json"]);
        let plan = OutputPlan::resolve(OutputRequest {
            json: true,
            log_file: Some(&path),
            ..request()
        });

        assert_eq!(
            plan.structured.file.as_ref(),
            Some(&path),
            "the log file survives the JSON override"
        );
        assert!(plan.structured.terminal);
    }

    #[test]
    fn every_machine_stdout_flag_reserves_stdout_and_leaves_the_terminal_alone() {
        let graph = GraphOpts::Stdout;
        let plan = OutputPlan::resolve(OutputRequest {
            graph: Some(&graph),
            ..request()
        });
        assert!(plan.stdout_reserved, "--graph writes its graph to stdout");
        assert_terminal_stays_configured(&plan, UIMode::Tui, ResolvedLogOrder::Grouped);

        let plan = OutputPlan::resolve(OutputRequest {
            dry_run: Some(DryRunMode::Json),
            ..request()
        });
        assert!(
            plan.stdout_reserved,
            "--dry=json writes its report to stdout"
        );
        assert_terminal_stays_configured(&plan, UIMode::Tui, ResolvedLogOrder::Grouped);
    }

    #[test]
    fn a_text_dry_run_leaves_stdout_to_the_user() {
        let plan = OutputPlan::resolve(OutputRequest {
            dry_run: Some(DryRunMode::Text),
            ..request()
        });

        assert!(
            !plan.stdout_reserved,
            "--dry prints for a person, so stdout is still the user's"
        );
    }

    #[test]
    fn a_graph_written_to_a_file_leaves_stdout_to_the_user() {
        let graph = GraphOpts::File("graph.svg".to_string());
        let plan = OutputPlan::resolve(OutputRequest {
            graph: Some(&graph),
            ..request()
        });

        assert!(
            !plan.stdout_reserved,
            "only a graph on stdout makes stdout machine output"
        );
    }

    fn assert_terminal_stays_configured(
        plan: &OutputPlan,
        presenter: UIMode,
        log_order: ResolvedLogOrder,
    ) {
        assert_eq!(
            plan.presenter, presenter,
            "the terminal UI stays configured"
        );
        assert_eq!(plan.log_order, log_order, "the log order stays configured");
        assert!(
            !plan.structured.terminal,
            "only --json gives the structured sink the terminal"
        );
    }
}
