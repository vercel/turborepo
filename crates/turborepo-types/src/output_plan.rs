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

    const PRESENTERS: [UIMode; 3] = [UIMode::Tui, UIMode::Stream, UIMode::StreamWithTimestamps];
    const LOG_ORDERS: [ResolvedLogOrder; 2] = [ResolvedLogOrder::Stream, ResolvedLogOrder::Grouped];

    fn sample_log_file() -> AbsoluteSystemPathBuf {
        AbsoluteSystemPathBuf::new(if cfg!(windows) {
            r"C:\repo\.turbo\logs\run.json"
        } else {
            "/repo/.turbo/logs/run.json"
        })
        .expect("sample log path is absolute")
    }

    #[test]
    fn structured_output_default_is_disabled() {
        let structured = StructuredOutput::default();
        assert!(!structured.terminal);
        assert!(structured.file.is_none());
        assert!(!structured.is_enabled());

        let plan = OutputPlan::resolve(OutputRequest {
            json: false,
            dry_run: None,
            graph: None,
            presenter: UIMode::default(),
            log_order: ResolvedLogOrder::Stream,
            log_file: None,
        });
        assert!(!plan.stdout_reserved);
        assert_eq!(plan.presenter, UIMode::Tui);
        assert_eq!(plan.log_order, ResolvedLogOrder::Stream);
        assert_eq!(plan.structured, StructuredOutput::default());
    }

    #[test]
    fn human_and_file_outputs_preserve_configured_defaults_across_all_combinations() {
        let file_graph = GraphOpts::File("graph.svg".to_string());
        let log_file = sample_log_file();
        let graphs = [None, Some(&file_graph)];
        let dry_runs = [None, Some(DryRunMode::Text)];
        let log_files: [Option<&AbsoluteSystemPath>; 2] = [None, Some(&log_file)];

        let mut cases = 0;
        for dry_run in dry_runs {
            for graph in graphs {
                for presenter in PRESENTERS {
                    for log_order in LOG_ORDERS {
                        for file in log_files {
                            cases += 1;
                            let plan = OutputPlan::resolve(OutputRequest {
                                json: false,
                                dry_run,
                                graph,
                                presenter,
                                log_order,
                                log_file: file,
                            });

                            assert!(
                                !plan.stdout_reserved,
                                "human/file output must leave stdout to the user ({dry_run:?}, \
                                 {graph:?})"
                            );
                            assert_eq!(plan.presenter, presenter);
                            assert_eq!(plan.log_order, log_order);
                            assert!(!plan.structured.terminal);
                            assert_eq!(plan.structured.file.as_deref(), file);
                            assert_eq!(plan.structured.is_enabled(), file.is_some());
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 48);
    }

    #[test]
    fn machine_stdout_flags_reserve_stdout_without_altering_terminal_presentation() {
        let stdout_graph = GraphOpts::Stdout;
        let file_graph = GraphOpts::File("graph.svg".to_string());
        let log_file = sample_log_file();
        let machine_stdout_pairs = [
            (None, Some(&stdout_graph)),
            (Some(DryRunMode::Text), Some(&stdout_graph)),
            (Some(DryRunMode::Json), None),
            (Some(DryRunMode::Json), Some(&file_graph)),
            (Some(DryRunMode::Json), Some(&stdout_graph)),
        ];
        let log_files: [Option<&AbsoluteSystemPath>; 2] = [None, Some(&log_file)];

        let mut cases = 0;
        for (dry_run, graph) in machine_stdout_pairs {
            for presenter in PRESENTERS {
                for log_order in LOG_ORDERS {
                    for file in log_files {
                        cases += 1;
                        let plan = OutputPlan::resolve(OutputRequest {
                            json: false,
                            dry_run,
                            graph,
                            presenter,
                            log_order,
                            log_file: file,
                        });

                        assert!(
                            plan.stdout_reserved,
                            "machine stdout flag must reserve stdout ({dry_run:?}, {graph:?})"
                        );
                        assert_eq!(
                            plan.presenter, presenter,
                            "the terminal UI stays configured"
                        );
                        assert_eq!(plan.log_order, log_order, "the log order stays configured");
                        assert!(
                            !plan.structured.terminal,
                            "only --json gives the structured sink the terminal"
                        );
                        assert_eq!(plan.structured.file.as_deref(), file);
                        assert_eq!(plan.structured.is_enabled(), file.is_some());
                    }
                }
            }
        }
        assert_eq!(cases, 60);
    }

    #[test]
    fn json_always_claims_stdout_and_terminal_stream_while_keeping_log_file() {
        let stdout_graph = GraphOpts::Stdout;
        let file_graph = GraphOpts::File("graph.svg".to_string());
        let log_file = sample_log_file();
        let dry_runs = [None, Some(DryRunMode::Text), Some(DryRunMode::Json)];
        let graphs = [None, Some(&stdout_graph), Some(&file_graph)];
        let log_files: [Option<&AbsoluteSystemPath>; 2] = [None, Some(&log_file)];

        let mut cases = 0;
        for dry_run in dry_runs {
            for graph in graphs {
                for presenter in PRESENTERS {
                    for log_order in LOG_ORDERS {
                        for file in log_files {
                            cases += 1;
                            let plan = OutputPlan::resolve(OutputRequest {
                                json: true,
                                dry_run,
                                graph,
                                presenter,
                                log_order,
                                log_file: file,
                            });

                            assert!(plan.stdout_reserved, "--json keeps stdout machine-readable");
                            assert_eq!(
                                plan.presenter,
                                UIMode::Stream,
                                "--json overrides any presenter to Stream"
                            );
                            assert_eq!(
                                plan.log_order,
                                ResolvedLogOrder::Stream,
                                "--json never groups output"
                            );
                            assert!(
                                plan.structured.terminal,
                                "--json writes NDJSON to the terminal's stdout"
                            );
                            assert_eq!(
                                plan.structured.file.as_deref(),
                                file,
                                "the log file survives the JSON override"
                            );
                            assert!(plan.structured.is_enabled());
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 108);
    }
}
