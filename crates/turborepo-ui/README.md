# turborepo-ui

## Purpose

Output library for Turborepo. Renders a run's output as a stream. `turborepo-style` owns how `turbo` colors and styles its own text, `turborepo-tui` owns the interactive terminal UI, and `turborepo-run-cache` owns task log files.

## Architecture

```
turborepo-ui
    ├── TerminalSink - Streamed output with per-task prefixes
    └── ColorSelector - Assign colors to concurrent tasks
```

Key components:
- `TerminalSink` - Renders log events and task output to stdout and stderr
- `ColorSelector` - Assigns per-resource colors

## Notes

Supports multiple output modes: streaming, grouped, and errors-only.
