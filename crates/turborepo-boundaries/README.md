# turborepo-boundaries

## Purpose

Enforces architectural boundaries between packages. Validates that import relationships respect configured rules about which packages can depend on which others.

## Architecture

```
turborepo-boundaries
    ├── tags/ - Package tag system for grouping
    ├── imports/ - Import location tracking
    └── Validation engine
        ├── Parse source files (oxc)
        ├── Trace imports (turborepo-trace-lang-js)
        └── Check against rules
```

Rules can specify:
- Allowed/denied dependencies between tagged packages
- Per-package import restrictions

## Notes

Uses `oxc` for fast TypeScript/JavaScript parsing and `turborepo-trace-lang-js` for import resolution. Produces actionable error messages with source locations via `miette`.
