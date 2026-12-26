# turborepo-ci

## Purpose

CI/CD environment detection. Detects which CI system is running and provides its name, constant, and commit metadata.

## Architecture

```
Environment variables
    └── turborepo-ci
        ├── is_ci() - Detect if running in CI
        └── Vendor::infer() - Identify specific CI vendor
            ├── GitHub Actions
            ├── GitLab CI
            ├── CircleCI
            ├── Jenkins
            └── Many others...
```

Per-vendor information:
- Commit SHA environment variable
- Branch name environment variable
- Username environment variable

## Notes

Detection uses environment variables that each CI system sets. The vendor table lives in `vendors.rs`; each row declares one `Vendor` variant and the environment rule that recognizes it.
