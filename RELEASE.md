# Release Documentation

## Quick Start

### Automated Canary Releases

Canary releases run on an hourly schedule via the [Release workflow][1]:

1. Runs every hour via cron, skipping if no relevant files in `crates/` or `packages/` changed since the last canary tag
2. Skips if the latest commit is a release PR merge (to avoid releasing the version bump itself)
3. Publishes to npm with the `canary` tag
4. Opens and merges a PR to return the version bump to `main` after required checks pass

No manual intervention required for canary releases.

### Manual Releases (Stable/Custom)

1. Create a release by triggering the [Turborepo Release][1] workflow
   - For stable releases, use `patch`, `minor`, or `major`
   - For custom pre-releases, use `prepatch`, `preminor`, or `premajor`
   - Check the "Dry Run" box to test the workflow without publishing

2. A PR is automatically opened and merged into `main` after its required workflows are approved and pass.

### Release `@turbo/repository`

1. Run [`bump-version.sh`][4] to update the versions of the packages. Merge in the changes to `main`.

2. Create a release by triggering the [Turborepo Library Release][5] workflow.
   - Check the "Dry Run" box to run the full release workflow without publishing any packages.
   - The release PR is automatically merged after its required workflows are approved and pass.

### Notes

- GitHub Release Notes are published automatically using the config from [`turborepo-release.yml`][2],
  triggered by the [`turbo-orchestrator`][3] bot.

---

## Turborepo CLI Release Process - In-Depth Guide

This section provides comprehensive documentation on how the Turborepo CLI is released, including the architecture, workflows, and detailed step-by-step processes.

### Table of Contents

1. [Architecture Overview](#architecture-overview)
2. [Automated Canary Releases](#automated-canary-releases)
3. [Version Management](#version-management)
4. [Release Workflow Stages](#release-workflow-stages)
5. [Packages Released](#packages-released)
6. [Platform-Specific Binaries](#platform-specific-binaries)
7. [Technical Reference](#technical-reference)
8. [Best Practices](#best-practices)

---

### Architecture Overview

The Turborepo release process is a multi-stage pipeline that:

1. **Manages versions centrally** via `version.txt` at the repository root
2. **Builds Rust binaries** for 6 different platforms (macOS, Linux, Windows on x64 and ARM64)
3. **Packages native binaries** as separate npm packages (e.g., `@turbo/darwin-64`, `@turbo/linux-arm64`)
4. **Publishes JavaScript packages** (main `turbo` package, `create-turbo`, codemods, ESLint plugins, etc.)
5. **Aliases versioned documentation** to subdomains (e.g., `v2-5-4.turborepo.dev`)
6. **Creates a release branch** with version bumps and automatically opens a PR to merge back to `main`

The process is orchestrated through one GitHub Actions workflow:

- **`.github/workflows/turborepo-release.yml`** - Handles both scheduled canary releases and manual releases

---

### Automated Canary Releases

The canary release system runs on an hourly cron schedule, publishing a new canary version if relevant files have changed since the last release.

#### How It Works

```
┌─────────────────────────────────────────────────────────────┐
│ Hourly cron fires                                            │
└──────────────────────┬──────────────────────────────────────┘
                       │
                       ▼
┌─────────────────────────────────────────────────────────────┐
│ check-skip job                                               │
│ - Skips if no relevant files changed since last release      │
└──────────────────────┬──────────────────────────────────────┘
                       │
                       ▼
┌─────────────────────────────────────────────────────────────┐
│ turborepo-release.yml continues                              │
│ - Stages version bump                                        │
│ - Runs smoke tests                                           │
│ - Builds binaries                                            │
│ - Publishes to npm                                           │
│ - Aliases versioned docs                                     │
│ - Creates and merges the release PR after required checks    │
└─────────────────────────────────────────────────────────────┘
```

#### Skip Detection

The `check-skip` job finds the commit that last modified `version.txt` (which is always the release PR merge) and diffs from there to HEAD. If no files in `crates/` or `packages/` changed since that commit, there's nothing new to release and the run is skipped.

#### Concurrency

All releases (scheduled and manual) share a single concurrency group:

```yaml
concurrency:
  group: turborepo-release
  cancel-in-progress: false
```

This ensures only one release runs at a time. If a manual release is triggered while a scheduled run is in progress, it waits for the current run to finish.

The `stage` job depends on this when it replaces a staging branch. It treats the branch of a version with no release tag and nothing on npm as left over from a release that stopped, not as another run's work in progress. If two runs ever did overlap, npm still accepts only one set of contents per version, and publishing stops when the contents differ.

---

### Version Management

#### Version Storage

The single source of truth for the Turborepo version is **`version.txt`** at the repository root. This file contains two lines:

- Line 1: Version number (e.g., 2.6.1)
- Line 2: NPM dist-tag (e.g., latest, canary)

See: `version.txt`

#### Version Calculation

When a release is triggered, the `@turbo/releaser` `version` command:

1. Reads the current version from `version.txt`
2. Applies the specified SemVer increment (using the `semver` npm package)
3. Checks that version against npm and the release tags (the release passes `--check-registry`, see below)
4. Determines the npm dist-tag based on whether it's a pre-release
5. Writes the new version and tag back to `version.txt`

**Increment Types:**

| Increment Type | Description                       | Example                             | NPM Tag  |
| -------------- | --------------------------------- | ----------------------------------- | -------- |
| `prerelease`   | Bump canary of existing version   | `2.6.1-canary.0` → `2.6.1-canary.1` | `canary` |
| `prepatch`     | Create first canary of next patch | `2.6.1` → `2.6.2-canary.0`          | `canary` |
| `preminor`     | Create first canary of next minor | `2.6.1` → `2.7.0-canary.0`          | `canary` |
| `premajor`     | Create first canary of next major | `2.6.1` → `3.0.0-canary.0`          | `canary` |
| `patch`        | Stable patch release              | `2.6.1` → `2.6.2`                   | `latest` |
| `minor`        | Stable minor release              | `2.6.1` → `2.7.0`                   | `latest` |
| `major`        | Stable major release              | `2.6.1` → `3.0.0`                   | `latest` |

**Note**: Pre-release versions always use `canary` as the SemVer identifier. The `tag-override` input changes only the npm dist-tag.

#### Registry Check

npm versions are immutable, so the release checks npm before it builds anything:

- **Every package must already exist on npm.** Trusted publishing cannot create a package. A new package would fail with `ENEEDAUTH` after the packages before it were published, so the run fails here instead. Publish a new package once by hand and configure its trusted publisher first.
- **A version with a release tag was released.** `version.txt` is behind, so the run fails and asks for that version's release PR to be merged.
- **A prerelease version with no tag that is on npm was left by a release that stopped.** The run skips it and takes the next prerelease number. It skips at most 3 versions in a row, because more than that means publishing keeps failing.
- **A stable version in that state is never skipped.** Finish it by re-running the failed jobs of the run that published it.

See: `packages/turbo-releaser/src/release-state.ts`

#### Version Synchronization

Once the version is calculated, the `@turbo/releaser` `prepare-stage` command updates every published package by running `pnpm version`. It also updates the Turborepo skill version and versioned schema URLs.

Additionally, the `packages/turbo/bump-version.js` postversion hook updates the `optionalDependencies` in `packages/turbo/package.json` to reference the correct versions of platform-specific packages.

See: `packages/turbo-releaser/src/stage.ts` and `packages/turbo/bump-version.js`

---

### Release Workflow Stages

The release workflow consists of 7 sequential and parallel stages:

```
┌─────────────────────────────────────────────────────────────┐
│ Stage 1: Version & Stage Commit                             │
│ - Calculate new version                                      │
│ - Create staging branch (staging-X.Y.Z)                      │
│ - Update all package.json files                              │
│ - Commit staging branch through GitHub API                    │
└──────────────────────┬──────────────────────────────────────┘
                       │
          ┌────────────┴────────────┐
          │                         │
          ▼                         ▼
┌──────────────────────┐  ┌──────────────────────┐
│ Stage 2:             │  │ Stage 3:             │
│ Rust Smoke Test      │  │ JS Smoke Test        │
│ - cargo groups test  │  │ - turbo run test     │
└──────────┬───────────┘  └──────────┬───────────┘
           │                         │
           └────────────┬────────────┘
                        │
                        ▼
           ┌────────────────────────┐
           │ Stage 4: Build Rust    │
           │ (5 parallel targets)   │
           │ - macOS x64 & ARM64    │
           │ - Linux x64 & ARM64    │
           │ - Windows x64          │
           └───────────┬────────────┘
                       │
                       ▼
           ┌────────────────────────┐
           │ Stage 5: NPM Publish   │
           │ - Pack every tarball   │
           │ - Publish native pkgs  │
           │ - Publish JS packages  │
           └───────────┬────────────┘
                       │
          ┌────────────┴────────────┐
          │                         │
          ▼                         ▼
┌──────────────────────┐  ┌──────────────────────┐
│ Stage 6:             │  │ Stage 7:             │
│ Alias Versioned Docs │  │ Release PR           │
│ - Find deployment    │  │ - Create PR to main  │
│ - Create subdomain   │  │ - Include docs link  │
│   alias              │  │   or warning         │
└──────────────────────┘  └──────────────────────┘
```

#### Stage 1: Version & Stage Commit

**Job**: `stage` (runs on `ubuntu-latest`)

**Steps**:

1. Checkout repository at the specified SHA (defaults to latest commit on `main`)
2. Setup Node.js environment
3. Run `turboreleaser version --check-registry` to pick the version (see [Registry Check](#registry-check))
4. Execute `turboreleaser prepare-stage`, which:
   - Verifies `version.txt` was updated
   - Updates all published packages with the new version
   - Updates the Turborepo skill version and schema URLs
   - Creates staging branch: `staging-$(VERSION)` (e.g., `staging-2.6.2`)
5. Delete the staging branches that stopped releases left for this version and for any version skipped to reach it
6. Create the staging commit through `scripts/create-github-api-commit.mjs`

**Outputs**: `stage-branch` (e.g., `staging-2.6.2`) and `stage-sha`, the staging commit. Later jobs check out `stage-sha`, so every job and every re-run builds the same commit. The release PR job is the exception: it commits to the staging branch, so it checks out the branch.

**Safety Checks**: The workflow verifies that the selected SHA belongs to protected `main`. The `version` command is the one place that decides a version can be released: it verifies that the release tag is absent and that nothing from the version is on npm. `prepare-stage` verifies that `version.txt` was updated. The commit helper creates the remote branch from local `HEAD`, uploads selected file changes through GitHub's `createCommitOnBranch` API, waits for GitHub commit verification, and then updates the local branch ref.

**Stale staging branches**: A release that stops before publishing leaves its staging branch behind so its failed jobs can be re-run. The next release run replaces that branch. It does so only for a version the `version` command accepted, which has no release tag and nothing on npm. Once a branch is replaced or deleted, the run that created it refuses to publish or tag: those two jobs check that the staging branch still points at their `stage-sha` (`.github/actions/verify-release-stage`).

If the API commit is created but verification does not complete, the helper leaves the remote branch in place and exits with the commit SHA in the logs. Re-running the job replaces the branch.

See: `packages/turbo-releaser/src/stage.ts` and `scripts/create-github-api-commit.mjs`

#### Stage 2: Rust Smoke Test

**Job**: `rust-smoke-test` (depends on `stage`)

**Steps**:

1. Checkout the staged commit
2. Setup Turborepo environment (Rust toolchain only, skips Node.js setup)
3. Run: `cargo test --workspace`

This runs all Rust unit tests to ensure the code builds and tests pass before publishing.

#### Stage 3: JavaScript Package Tests

**Job**: `js-smoke-test` (depends on `stage`)

**Steps**:

1. Checkout the staged commit
2. Setup Node.js and install project dependencies
3. Install global Turbo from npm (using `ci-tag-override` if provided)
4. Run: `turbo run check-types test --filter="./packages/*" --color`

This runs TypeScript type checking and all Jest/Vitest tests for JavaScript packages.

**Note**: The `ci-tag-override` parameter is useful when a recent release was faulty and you need to test against a specific npm tag.

#### Stage 4: Build Rust Binaries

**Job**: `build-rust` (parallel matrix across 5 target platforms)

**Build Targets**:

| Platform    | Target Triple                | Runner                 | Binary Name |
| ----------- | ---------------------------- | ---------------------- | ----------- |
| macOS x64   | `x86_64-apple-darwin`        | `macos-13`             | `turbo`     |
| macOS ARM64 | `aarch64-apple-darwin`       | `macos-latest` (ARM64) | `turbo`     |
| Linux x64   | `x86_64-unknown-linux-musl`  | `ubuntu-latest`        | `turbo`     |
| Linux ARM64 | `aarch64-unknown-linux-musl` | `ubuntu-latest`        | `turbo`     |
| Windows x64 | `x86_64-pc-windows-msvc`     | `windows-latest`       | `turbo.exe` |

**Note**: Windows ARM64 (`aarch64-pc-windows-msvc`) is not currently built but the wrapper supports it for future compatibility.

**Build Configuration**:

The Rust binaries are built using the `release-turborepo` profile (inherits from release profile with stripping enabled) and Link-time optimization (LTO) enabled via the `CARGO_PROFILE_RELEASE_LTO=true` environment variable.

See: `Cargo.toml` (release-turborepo profile) and `.github/workflows/turborepo-release.yml`

**Build Steps**:

1. Install system dependencies (clang, musl-tools for Linux cross-compilation)
2. Install Protoc (v26.x), which generates code during the build
3. Run: `cargo build --profile release-turborepo -p turbo --target <target>`
4. Upload binary artifact from `target/<target>/release-turborepo/turbo*`

#### Stage 5: NPM Publish

Publishing is split into two jobs. `pack` builds every tarball and saves them as one artifact. `npm-publish` downloads that artifact and publishes it. Because publishing never builds anything, re-running it sends the same bytes as the first attempt.

##### 5a. Pack (`pack` job, depends on `stage` and `build-rust`)

1. Download all platform-specific binary artifacts from Stage 4
2. Move binaries to platform-specific directories:
   ```
   rust-artifacts/turbo-aarch64-apple-darwin    → release-artifacts/dist-darwin-arm64/turbo
   rust-artifacts/turbo-x86_64-apple-darwin     → release-artifacts/dist-darwin-x64/turbo
   rust-artifacts/turbo-aarch64-unknown-linux-musl → release-artifacts/dist-linux-arm64/turbo
   rust-artifacts/turbo-x86_64-unknown-linux-musl  → release-artifacts/dist-linux-x64/turbo
   rust-artifacts/turbo-x86_64-pc-windows-msvc  → release-artifacts/dist-windows-x64/turbo.exe
   ```
3. Run `turboreleaser pack`, which:
   - Runs `turbo run build copy-schema` with filters for all released JavaScript/TypeScript packages
   - **For each platform** (6 total), generates a native package:
     - Platform-specific metadata (name, os, cpu, etc.), plus `LICENSE` and `README.md` from the template
     - For Windows: a `bin/turbo` Node.js wrapper script (to work around npm `.exe` stripping)
     - The prebuilt binary from `release-artifacts/dist-<os>-<arch>/`, made executable
     - A `.tar.gz` archive
   - Packs every JavaScript package with `pnpm pack`
   - Copies all 16 tarballs into `release-tarballs/` and writes `release-tarballs/manifest.json`, which lists them in publish order with the version, dist-tag, and each tarball's integrity
4. Upload `release-tarballs/` as the `npm-tarballs` artifact

The artifact is never overwritten. Replacing tarballs that are partly published would make the rest of the release impossible to finish.

See: `packages/turbo-releaser/src/publish.ts` and `packages/turbo-releaser/` for native package generation logic

##### 5b. Publish (`npm-publish` job, depends on all previous stages)

1. Check that the staging branch still points at this run's staging commit
2. Download the `npm-tarballs` artifact
3. Run `turboreleaser publish`, which:
   - Reads the version, dist-tag, and publish order from the manifest
   - Verifies every tarball against the integrity recorded when it was packed, before publishing any
   - Asks npm for a publish token for every package, before publishing any. npm grants one only to a workflow that the package lists as its trusted publisher, so a package that is not set up stops the job while npm is still untouched
   - Publishes each tarball in manifest order with the dist-tag: `npm publish <tarball> --tag <npm-tag>`

This job installs dependencies and builds the release tool, but it does not install `turbo`, download managed tools, or build packages. Those steps live in `pack`, where a failure costs nothing.

**Published native packages** (published first, with `--access public`):

- `@turbo/darwin-64`
- `@turbo/darwin-arm64`
- `@turbo/linux-64`
- `@turbo/linux-arm64`
- `@turbo/windows-64`
- `@turbo/windows-arm64` (package structure only, binary not yet built)

**Why fixed order?**

- Prevents race conditions where dependent packages are published before their dependencies
- Ensures packages are published consistently in the configured order.
- `turbo` is last, so an interrupted release is never exposed through the main package.

**Dry Run**: If the workflow was triggered with `dry_run: true`, `pack` still builds and uploads every tarball, and `npm-publish` verifies them with `--skip-publish` instead of publishing. It still checks every package's trusted publisher, so a dry run is the way to try a new package's setup.

#### Stage 6: Alias Versioned Docs

**Job**: `alias-versioned-docs` (depends on `stage`, `npm-publish`)

This stage creates a versioned subdomain alias for the documentation site, making docs for each release accessible at a version-specific URL (e.g., `v2-5-4.turborepo.dev`).

**Steps**:

1. Checkout the staged commit
2. Read version from `version.txt` and transform to subdomain format:
   - `2.5.4` → `v2-5-4`
   - `2.7.5-canary.0` → `v2-7-5-canary-0`
3. Get the SHA for the version tag using `git rev-list`
4. Query Vercel API to find the deployment for that SHA
5. Use Vercel CLI to assign the subdomain alias

**Failure Handling**:

- If aliasing fails, a Slack notification is sent to `#team-turborepo`
- The release PR will include a prominent warning banner
- The release itself is **not blocked** - the PR will still be created

**Skipped during dry runs**: This stage only runs when `dry_run` is `false`.

**Required Secrets**:

| Secret              | Purpose                          |
| ------------------- | -------------------------------- |
| `TURBO_TOKEN`       | Vercel API authentication        |
| `VERCEL_ORG_ID`     | Vercel team ID                   |
| `VERCEL_PROJECT_ID` | Vercel project ID for turbo-site |

**Example URLs**:

| Version          | Subdomain URL                           |
| ---------------- | --------------------------------------- |
| `2.5.4`          | `https://v2-5-4.turborepo.dev`          |
| `2.7.5-canary.0` | `https://v2-7-5-canary-0.turborepo.dev` |
| `3.0.0`          | `https://v3-0-0.turborepo.dev`          |

#### Stage 7: Release PR

For stable, custom, and canary releases, the release workflow uses its ephemeral `GITHUB_TOKEN` to create a PR as `github-actions[bot]` with the title `chore: Release Turborepo <version>`. After validating the exact generated manifest, skill, and version changes, it approves only the held release review, Turborepo test, and JavaScript package test workflows for the pinned staging head. Those workflows validate the generated file set but skip their test matrices for release PRs. The release workflow waits for their required summary checks, revalidates the PR metadata and immutable SHAs, and squash-merges the pinned head.

Re-running this job continues with the PR an earlier attempt opened.

If the merge is refused because branch policy requires a review, the job ends with a warning and a link to the PR instead of failing: the release itself is already published. A maintainer must merge the PR. Until it is merged, `version.txt` is behind and the next release fails with `Tag v<version> already exists`.

The PR includes:

- A list of commits/PRs included since the last canary
- A link to versioned docs (if aliasing succeeded)

The PR body will include:

- **On success**: A link to the versioned docs (e.g., `https://v2-5-4.turborepo.dev`)
- **On failure**: A warning banner indicating the docs aliasing failed and needs manual intervention

---

### Packages Released

The Turborepo release publishes **16 npm packages** (6 native + 10 JavaScript):

#### Native Packages (Platform-Specific Binaries)

| Package                | Description                | OS       | Arch    |
| ---------------------- | -------------------------- | -------- | ------- |
| `@turbo/darwin-64`     | macOS Intel binary         | `darwin` | `x64`   |
| `@turbo/darwin-arm64`  | macOS Apple Silicon binary | `darwin` | `arm64` |
| `@turbo/linux-64`      | Linux x64 binary (musl)    | `linux`  | `x64`   |
| `@turbo/linux-arm64`   | Linux ARM64 binary (musl)  | `linux`  | `arm64` |
| `@turbo/windows-64`    | Windows x64 binary         | `win32`  | `x64`   |
| `@turbo/windows-arm64` | Windows ARM64 binary       | `win32`  | `arm64` |

**Note**: Native packages use musl for Linux to ensure maximum compatibility across distributions.

#### JavaScript/TypeScript Packages

| Package               | Description                                                      | Location                        |
| --------------------- | ---------------------------------------------------------------- | ------------------------------- |
| **`turbo`**           | Main CLI package (platform detection and loader)                 | `packages/turbo/`               |
| `create-turbo`        | Scaffold new Turborepo projects                                  | `packages/create-turbo/`        |
| `@turbo/codemod`      | Codemods for version upgrades                                    | `packages/turbo-codemod/`       |
| `turbo-ignore`        | CI/CD ignore utility (determines if deployment is needed)        | `packages/turbo-ignore/`        |
| `@turbo/workspaces`   | Workspace management tools                                       | `packages/turbo-workspaces/`    |
| `@turbo/gen`          | Generator for extending Turborepo                                | `packages/turbo-gen/`           |
| `eslint-plugin-turbo` | ESLint plugin for Turborepo                                      | `packages/eslint-plugin-turbo/` |
| `eslint-config-turbo` | Shared ESLint configuration                                      | `packages/eslint-config-turbo/` |
| `@turbo/types`        | TypeScript types and JSON schema                                 | `packages/turbo-types/`         |
| `@turbo/trace`        | Jest and Vitest plugins that run the tests `turbo trace` selects | `packages/turbo-trace/`         |

#### Main Package: `turbo`

The `turbo` package is unique:

1. **Doesn't contain the binary** - it's a JavaScript wrapper that:
   - Detects the current platform and architecture
   - Requires the appropriate platform-specific package
   - Falls back to x64 on ARM64 for macOS/Windows (Rosetta/emulation support)
   - Provides just-in-time installation if the platform package is missing

2. **Declares platform packages as optional dependencies** - all six platform-specific packages are listed as `optionalDependencies` in the package.json, allowing npm to install only the relevant one for the current platform.

3. **Entry point**: `packages/turbo/bin/turbo` (Node.js script)

See: `packages/turbo/package.json` and `packages/turbo/bin/turbo`

---

### Platform-Specific Binaries

#### Binary Selection Logic

When a user runs `turbo`, the `packages/turbo/bin/turbo` script:

1. **Checks `TURBO_BINARY_PATH`** environment variable (for local development)
2. **Detects platform**: `process.platform` and `process.arch`
3. **Maps to package name** using a platform-to-package mapping
4. **Attempts to require the correct platform package**
5. **Falls back** to x64 on ARM64 for macOS and Windows (Rosetta 2 / emulation support)
6. **Just-in-time install**: If the package is missing, attempts `npm install` for that specific platform
7. **Errors with diagnostics** if all attempts fail

See: `packages/turbo/bin/turbo` for the complete platform detection logic

#### Windows Special Handling

Windows has special considerations:

1. **Binary name**: `turbo.exe`
2. **npm `.exe` stripping issue**: npm strips `.exe` files from the `bin/` directory
3. **Solution**: Native Windows packages include a `bin/turbo` Node.js wrapper script that spawns `turbo.exe` and forwards all arguments and stdio

See: `packages/turbo-releaser/` for the Windows wrapper generation

---

### Technical Reference

#### Key Scripts and Commands

| Script/Command                                     | Location                   | Purpose                                           |
| -------------------------------------------------- | -------------------------- | ------------------------------------------------- |
| `turboreleaser version`                            | `packages/turbo-releaser/` | Calculate new version and update `version.txt`    |
| `turboreleaser prepare-stage`                      | `packages/turbo-releaser/` | Update package versions and create staging branch |
| `node scripts/create-github-api-commit.mjs`        | `scripts/`                 | Create a GitHub-verified API commit on a branch   |
| `cargo build --profile release-turborepo -p turbo` | `Cargo.toml`               | Build Rust binary for release                     |
| `turboreleaser pack`                               | `packages/turbo-releaser/` | Build and pack all npm tarballs with a manifest   |
| `turboreleaser publish`                            | `packages/turbo-releaser/` | Verify and publish the packed tarballs            |
| `turboreleaser tag`                                | `packages/turbo-releaser/` | Create and push the release tag                   |
| `pnpm version <version> --allow-same-version`      | package.json               | Update package version                            |

The workflow builds and invokes the private release tool directly:

```bash
pnpm --filter @turbo/releaser build
packages/turbo-releaser/dist/index.js version --version-path version.txt --increment prerelease --check-registry
packages/turbo-releaser/dist/index.js prepare-stage --repo-root . --version-path version.txt
packages/turbo-releaser/dist/index.js pack --repo-root . --artifacts-dir release-artifacts --version-path version.txt --out-dir release-tarballs
packages/turbo-releaser/dist/index.js publish --tarballs-dir release-tarballs
packages/turbo-releaser/dist/index.js tag --repo-root . --version-path version.txt
```

#### Environment Variables

| Variable                    | Purpose                                                      | Example                       |
| --------------------------- | ------------------------------------------------------------ | ----------------------------- |
| `CARGO_PROFILE_RELEASE_LTO` | Enable link-time optimization for Rust                       | `true`                        |
| `TURBO_BINARY_PATH`         | Override binary path (development only)                      | `/path/to/turbo`              |
| `GH_TOKEN`                  | GitHub API token for commit and workflow-owned PR operations | `${{ secrets.GITHUB_TOKEN }}` |

The main branch ruleset exempts exact generated release paths from the native team-review requirement and requires the `Release Semantic Validation` check. Non-release changes to those paths still require a write-authorized human approval through the review gate. Validation reads files through the GitHub API using immutable base and head SHAs.

#### API Commit Helper

`scripts/create-github-api-commit.mjs` replaces local release `git commit` and branch pushes for generated release commits. It requires `GITHUB_REPOSITORY` and `GH_TOKEN` or `GITHUB_TOKEN`, creates a missing branch from local `HEAD`, then calls GitHub's `createCommitOnBranch` mutation with selected file changes.

Use explicit `--path` values when possible. `--all-tracked` includes all tracked changes compared to `HEAD`, and `--include-untracked` also includes unignored untracked files. The helper refuses sensitive-looking files, unsupported non-regular files, and oversized payloads before creating or updating the remote branch.

By default the helper fails when the remote branch already exists. The release workflow deletes a stale staging branch before calling it. Use `--if-exists update` only for idempotent workflows, such as the examples update PR, where reruns should commit onto an existing branch.

#### Rust Build Profile

The `release-turborepo` profile inherits from the release profile with debug symbol stripping enabled. Link-time optimization is enabled via the `CARGO_PROFILE_RELEASE_LTO=true` environment variable during the build.

See: `Cargo.toml` (release-turborepo profile)

#### Workflow Inputs Reference

| Input             | Type    | Required | Default      | Description                                                                                        |
| ----------------- | ------- | -------- | ------------ | -------------------------------------------------------------------------------------------------- |
| `increment`       | choice  | Yes      | `prerelease` | SemVer increment type: `prerelease`, `prepatch`, `preminor`, `premajor`, `patch`, `minor`, `major` |
| `dry_run`         | boolean | No       | `false`      | Skip npm publish and PR creation (test mode)                                                       |
| `tag-override`    | string  | No       | -            | Override npm dist-tag (e.g., for backports)                                                        |
| `ci-tag-override` | string  | No       | -            | Override npm tag for running tests (when recent release was faulty)                                |
| `sha`             | string  | No       | -            | Override SHA to release from (rarely used, mainly for debugging)                                   |

#### Common npm Dist-tags

| Tag        | Usage                              | Example Version    |
| ---------- | ---------------------------------- | ------------------ |
| `latest`   | Stable releases                    | `2.6.2`            |
| `canary`   | Pre-release versions               | `2.6.3-canary.0`   |
| `next`     | Beta releases (manual override)    | `3.0.0-beta.1`     |
| `backport` | Backported fixes (manual override) | `2.5.2-backport.0` |

Users can install specific tags:

```bash
npm install turbo@latest    # Stable
npm install turbo@canary    # Pre-release
npm install turbo@2.6.2     # Specific version
```

#### Rust Crate Versions

**Important Note**: Rust crate versions in `Cargo.toml` are **not updated during releases**. The Rust crates remain at version `0.1.0` in the manifest.

The version management is handled entirely through:

- `version.txt` for the release pipeline
- npm package versions for distribution

This is because the Rust binary is never published to crates.io; it's only published to npm as platform-specific packages.

---

### Best Practices

1. **Let canary releases happen automatically**: The hourly cron handles canary releases. No need to manually trigger `prerelease` for normal development.

2. **Use manual releases for stable versions**: When ready to promote to stable, manually trigger the release workflow with `patch`, `minor`, or `major`.

3. **Use dry run for testing**: When in doubt, use `dry_run: true` to test the entire pipeline without publishing.

4. **Monitor canary PRs**: Canary release PRs merge automatically after required checks pass. If a canary PR fails to merge, investigate promptly.

5. **Check npm after publishing**: Verify that all packages were published correctly:

   ```bash
   npm view turbo@<version>
   npm view @turbo/darwin-64@<version>
   npm view create-turbo@<version>
   # ... etc
   ```

6. **Re-run failed jobs instead of starting over**: A failed release keeps everything a re-run needs. Use "Re-run failed jobs" on the failed run. See [Troubleshooting & Recovery](#troubleshooting--recovery).

7. **Backporting**: Use `tag-override` when backporting fixes to older major versions. For example, releasing `2.5.3` when `main` is on `3.0.0`.

---

### Troubleshooting & Recovery

This section covers common failure scenarios and how to recover from them.

#### A Release Failed: Re-run the Failed Jobs

For any failure, the first move is **"Re-run failed jobs" on the failed run**. A failed run keeps its staging branch, its binaries, and its npm tarballs, and every job is safe to repeat:

- Every job checks out the staging commit by SHA, so a re-run builds the same source.
- `npm-publish` publishes the tarballs that `pack` saved. For each package it asks the public npm registry what exists: missing packages are published, and existing packages are skipped only when tarball integrity and the requested dist-tag match and a provenance attestation is present. The primary `turbo` package is published last so it does not expose an incomplete release through the main package entry point.
- After `npm publish` reports an error, the releaser polls npm before retrying. If the registry accepted the package despite the CLI error, matching integrity confirms the publish and the release continues.
- The tag job skips a tag that already points at the staging commit, and the GitHub release step skips a release that exists.
- The release PR job continues with the PR an earlier attempt opened.

The GitHub release step waits for the pushed tag to become visible through the GitHub API before creating the release. If that wait times out, verify that the tag points to the staging commit before re-running the failed jobs.

Use "Re-run failed jobs", not "Re-run all jobs". Re-running all jobs stages the release again, which is the same as starting a new run.

#### A Release Failed and Needs a Code Change

If the failure needs a fix on `main`, a re-run cannot help, because it builds the old staging commit. Merge the fix and start a new run. What happens depends on how far the failed run got:

| The failed run stopped              | A new run                                                                                    |
| ----------------------------------- | -------------------------------------------------------------------------------------------- |
| Before anything reached npm         | Uses the same version and replaces the stale staging branch                                  |
| Partway through publishing a canary | Skips that version and releases the next canary number (at most 3 skipped versions in a row) |
| Partway through publishing a stable | Fails. A stable version is never skipped                                                     |
| After the tag was created           | Fails with `Tag v<version> already exists` until that version's release PR is merged         |

A skipped canary stays partly published. Deprecate what it published so nobody installs a mix of versions:

```bash
VERSION="2.6.1-canary.5"  # The skipped version
for pkg in turbo @turbo/darwin-64 @turbo/darwin-arm64 @turbo/linux-64 @turbo/linux-arm64 @turbo/windows-64 @turbo/windows-arm64 create-turbo @turbo/codemod turbo-ignore @turbo/workspaces @turbo/gen eslint-plugin-turbo eslint-config-turbo @turbo/types @turbo/trace; do
  npm view "$pkg@$VERSION" version >/dev/null 2>&1 && npm deprecate "$pkg@$VERSION" "Partial release, use a later canary"
done
```

Once a new run has replaced or moved past a version, the run that staged it can no longer be resumed. Its publish and tag jobs fail at "Verify staging commit".

A stable version that is partly published can only be finished from its own tarballs. Fix what stopped it (for example a package's trusted publisher configuration on npm) and re-run the failed jobs. If the cause is in the code, that version cannot be completed: deprecate what it published, set `version.txt` to that version in a reviewed PR, and release the next patch.

#### A Package Does Not Exist on npm

`stage` fails with `Not on npm yet: <package>` when the release would publish a package that has never been published. Trusted publishing cannot create a package. Publish it once by hand, configure its trusted publisher on npm, then start the release again. Nothing was built or published, so there is nothing to clean up. See [Adding a Package to the Release](#adding-a-package-to-the-release).

#### npm Does Not Accept the Workflow as a Trusted Publisher

`npm-publish` fails with `npm does not accept this workflow as a trusted publisher of: <package>` when npm refuses the workflow a publish token for a package. The package exists, but its trusted publisher is missing or names another repository, workflow file, or environment. Nothing was published. Correct the package's trusted publisher on npmjs.com and re-run the failed job.

#### Adding a Package to the Release

Trusted publishing cannot create a package, and npm does not say whether a package has a trusted publisher. Do these steps before merging the PR that adds the package to `releasePackages` in `packages/turbo-releaser/src/config.ts`. Until the first step is done, every release fails in `stage`.

1. Publish the package once by hand, from the PR's branch, at the version the other release packages have in their `package.json`, with that version's dist-tag (`latest` for a stable version, `canary` for a canary). That is the last released version: it has a release tag, so no later release asks for it. Do not use the version in `version.txt` or the one after it. After a stable release `version.txt` names a canary that was never published, and the next canary is the version the next release publishes for every package.
2. On npmjs.com, open the package's settings and add a trusted publisher: GitHub Actions, organization `vercel`, repository `turborepo`, workflow file `turborepo-release.yml`, no environment.
3. Add the package's `package.json` to the lists in `scripts/validate-release-pr.mjs`, `.github/actions/check-release-pr/action.yml`, and `.github/workflows/turborepo-test.yml`, so the release PR may change it.
4. After merging, start the release workflow with `dry_run: true`. Its `npm-publish` job publishes nothing, and fails if npm does not accept the workflow for the new package.

See: `packages/turbo-releaser/src/trusted-publisher.ts`

#### Release PR Won't Merge Automatically

If the release PR job ends with the warning "Release PR needs a maintainer", validation and required checks passed and only branch policy stands in the way. Merge the PR.

If the job failed instead:

1. **Check semantic validation**: Inspect the `Release review gate` workflow for unexpected files or manifest fields.
2. **Check branch protection**: Ensure `Release Semantic Validation`, `Test Summary`, and `JS Test Summary` are passing.
3. **Check workflow approval**: Ensure the release job found and approved the allowlisted workflow run for the release head SHA.
4. **Check the PR head**: A new commit invalidates the validated head SHA and requires validation to restart.
5. **Check for conflicts**: The staging branch may have diverged from `main`.
6. **Re-run the job**: It continues with the open PR.
7. **Manual merge**: If checks pass, manually merge the PR via GitHub UI.

#### Unexpected Repeated Releases

If canary releases keep firing when they shouldn't:

1. **Disable the workflow temporarily**:
   - Go to Actions → Release → "..." menu → Disable workflow

2. **Investigate the cause**:
   - Check if the skip detection is working: the `check-skip` job should skip when the latest commit is a release PR merge or when no relevant files changed since the last canary tag
   - Verify that the release PR was opened by `github-actions[bot]` with the title `chore: Release Turborepo <version>`

3. **Fix and re-enable**:
   - Ensure the release PR title follows the expected format
   - Re-enable the workflow once the issue is resolved

#### Broken Package Released

If a canary release contains a critical bug:

1. **Deprecate immediately** (does NOT remove the package, just warns users):

   ```bash
   npm deprecate turbo@2.6.1-canary.5 "Critical bug in task scheduling, use 2.6.1-canary.6 or later"
   ```

2. **Cut a fix release**: Merge the fix to main; the next hourly canary run will pick it up automatically

3. **Unpublish (last resort, time-limited)**:
   - npm allows unpublish within 72 hours for packages with few downloads
   - Generally NOT recommended; deprecation is preferred

   ```bash
   # Only if absolutely necessary and within 72 hours
   npm unpublish turbo@2.6.1-canary.5
   ```

#### Staging Branch Cleanup

Staging branches (`staging-X.Y.Z`) are normally deleted when the PR merges. A release that fails keeps its branch so its jobs can be re-run, and the next release run deletes it when it replaces or skips that version. Branches of dry runs and of abandoned versions can still be left over:

```bash
# List staging branches
git ls-remote --heads origin 'refs/heads/staging-*'

# Delete one. Only do this for a version you will not resume: its run can no longer publish or tag.
git push origin --delete staging-2.6.1-canary.5
```

#### Version Conflict

Two release runs cannot use the same version at the same time, because only one runs at a time. If a publish reports that a package `already exists on npm with different contents`, the tarballs being published are not the ones a previous attempt published. Do not rebuild: re-run the failed jobs of the run that published first, or start a new run so a canary moves to the next version.

#### Vercel Docs Aliasing Failed

If the versioned docs subdomain wasn't created:

1. Check the workflow logs for the specific error
2. Manually create the alias:

   ```bash
   # Find the deployment URL for the release commit
   vercel list turbo-site --scope=vercel -m githubCommitSha="<commit-sha>"

   # Create the alias
   vercel alias set <deployment-url> v2-6-1-canary-5.turborepo.dev --scope=vercel
   ```

3. A Slack notification is sent to `#team-turborepo` when this fails

---

### Security Considerations

The release pipeline handles sensitive operations (npm publishing, git tagging). Keep these security practices in mind:

1. **Commit messages are trusted input**: The skip detection reads the latest commit message via `git log`. This is safe because commits to `main` require PR approval, but never copy this pattern for workflows triggered by fork PRs.

2. **Version format is validated**: The pipeline validates that version strings match expected semver patterns before using them in shell commands.

3. **Secrets scope**: The canary workflow inherits secrets to the release workflow. Only maintainers with write access can trigger releases.

4. **OIDC publishing**: npm packages are published using GitHub's OIDC trusted publishing, which provides cryptographic provenance without storing long-lived tokens.

---

[1]: https://github.com/vercel/turborepo/actions/workflows/turborepo-release.yml
[2]: https://github.com/vercel/turborepo/blob/main/.github/workflows/turborepo-release.yml
[3]: https://github.com/apps/turbo-orchestrator
[4]: https://github.com/vercel/turborepo/blob/main/packages/turbo-repository/scripts/bump-version.sh
[5]: https://github.com/vercel/turborepo/actions/workflows/turborepo-library-release.yml
