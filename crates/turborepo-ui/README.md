# turborepo-ui

## Purpose

Output library for Turborepo. Renders a run's output as a stream and handles task log files. `turborepo-style` owns how `turbo` colors and styles its own text, and `turborepo-tui` owns the interactive terminal UI.

## Architecture

```
turborepo-ui
    ├── TerminalSink - Streamed output with per-task prefixes
    ├── ColorSelector - Assign colors to concurrent tasks
    └── LogWriter - Task log handling and replay
```

Key components:
- `TerminalSink` - Renders log events and task output to stdout and stderr
- `ColorSelector` - Assigns per-resource colors
- Log replay for cached task output

## Notes

Supports multiple output modes: streaming, grouped, and errors-only.
