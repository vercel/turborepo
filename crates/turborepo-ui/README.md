# turborepo-ui

## Purpose

Terminal UI library for Turborepo. Handles log output, task log files, and the interactive TUI mode. `turborepo-style` owns how `turbo` colors and styles its own text.

## Architecture

```
turborepo-ui
    ├── PrefixedUI - Output with task prefixes
    ├── ColorSelector - Assign colors to concurrent tasks
    ├── LogWriter - Task log handling
    └── tui/ - Interactive terminal UI (ratatui)
```

Key components:
- `OutputClient` - Manages where output goes
- `TaskTable` - TUI task status display
- Log replay for cached task output

## Notes

Supports multiple output modes: streaming, grouped, and errors-only. The TUI mode provides an interactive view of task execution. Includes panic recovery to restore terminal state if something goes wrong.
