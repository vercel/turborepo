# Package manager design

Turborepo describes a JavaScript package manager as the answers to three
questions: which binary to run, which lockfile format to read, and where a
repository lists its workspaces. `JsPackageManager` holds one answer per
question. `JavaScriptWorkspace::resolve` builds it once per workspace and
passes the result to later phases.

## The composed value

`JsPackageManager` lives in
`crates/turborepo-repository/src/package_manager/javascript.rs`. It is a
copyable value with three fields:

| Field              | Type              | Question                                 |
| ------------------ | ----------------- | ---------------------------------------- |
| `family`           | `Family`          | Which binary to run                      |
| `lockfile_format`  | `LockfileFormat`  | Which lockfile to read, parse, and prune |
| `workspace_source` | `WorkspaceSource` | Where the workspaces are listed          |

`JsPackageManager::new(family, lockfile_format)` derives the workspace source
from the other two fields. Convenience constructors cover the native managers:
`npm`, `pnpm`, `pnpm6`, `pnpm9`, `yarn`, `berry`, `bun`, and `vlt`. Wrapper
constructors pair a wrapper binary with the concrete lockfile format found on
disk: `nub(lockfile_format)` and `aube(lockfile_format)`.

### Family

`Family` belongs to `turborepo-package-manager`
(`crates/turborepo-package-manager/src/lib.rs`). That crate holds no filesystem,
lockfile, or workspace policy, so `turborepo-setup` can share the manager names
and the `packageManager` and `devEngines.packageManager` structure without
depending on the repository model. The repository crate re-exports `Family`.

The variants are `Npm`, `Pnpm`, `Yarn`, `Bun`, `Vlt`, `Nub`, and `Aube`.
`JsPackageManager::command()` returns the family name. `name()` keeps the pnpm
major and Yarn flavor labels (`pnpm6`, `pnpm9`, `berry`) for diagnostics and
displays.

### LockfileFormat

`LockfileFormat` owns every operation that depends on the lockfile schema:

- The file name and path through `lockfile_name` and `lockfile_path`.
- Reading and parsing through `read_lockfile`, `parse_lockfile`, and
  `read_yarnrc`.
- Pruning through `prune_patched_packages`.
- Format comparisons and install constraints through `same_family`, `is_pnpm`,
  and `requires_dev_workspaces_on_install`.

The variants are `Pnpm(PnpmVersion)`, `Npm`, `Yarn`, `Berry`, `Bun`, and `Vlt`.
`PnpmVersion` carries the registry major (`Pnpm6`, `Pnpm7And8`, `Pnpm9`) inside
the pnpm variant, so pnpm behavior reads the version from the format instead of
from separate manager variants. All pnpm majors share one family for
comparison. Every other format matches only itself.

`LockfileFormat::Pnpm` also owns the per-workspace lockfile read. When `.npmrc`
sets `shared-workspace-lockfile=false`, it reads the root lockfile and merges
the lockfile in each workspace that has one. The workspace globs are available
to that read.

### WorkspaceSource

`WorkspaceSource` is an ordered list of candidate files at the repository root.
The first candidate that exists supplies the workspace globs. The source is
derived from `Family` and `LockfileFormat` by `WorkspaceSource::for_manager`.

| Manager                      | Candidate files in order                                                |
| ---------------------------- | ----------------------------------------------------------------------- |
| `Npm`, `Yarn`, `Bun`         | `package.json`                                                          |
| `Pnpm`                       | `pnpm-workspace.yaml`                                                   |
| `Vlt`                        | `vlt.json`, `package.json`, then `pnpm-workspace.yaml`, in vlt's shapes |
| `Nub` with a pnpm lockfile   | `pnpm-workspace.yaml`, then `package.json`                              |
| `Nub` with another lockfile  | `package.json`                                                          |
| `Aube` with a pnpm lockfile  | `aube-workspace.yaml`, `pnpm-workspace.yaml`, then `package.json`       |
| `Aube` with another lockfile | `aube-workspace.yaml`, then `package.json`                              |

The methods derive every workspace query from that one list:

- `path` is the first candidate.
- `read_path` is the candidate the repository actually reads.
- `configuration_path` is the dedicated workspace configuration file, when the
  source has one before `package.json`.
- `membership_paths` lists every file besides manifests that can change which
  packages the repository has.
- `configuration_paths` lists the membership files an install reads, for a
  copy of the repository to carry along.
- `read` reads the configured globs and parses a `pnpm-workspace.yaml` once.
- `configured_globs` returns just the configured globs.

`ResolvedJavaScript` keeps the globs and the parsed pnpm settings, so discovery,
the JavaScript contributor, per-workspace pnpm lockfile reads, and `turbo watch`
reuse one read.

### JsPackageManager behavior

`JsPackageManager` delegates each question to the field that owns it. Lockfile
name, parsing, and patch pruning go to `LockfileFormat`. Workspace glob sources,
configuration paths, membership paths, and configured globs go to
`WorkspaceSource`. `get_workspace_globs` compiles the configured globs with the
manager's default exclusions.

Some behavior intentionally combines the family and the lockfile format:

- Default exclusions depend on the pair, including bare `**/node_modules` for
  bun and Berry, no defaults for Yarn classic, and `**/node_modules/**` for npm,
  vlt, nub, and aube.
- `arg_separator` follows the binary's CLI rules, including pnpm 6, yarn, bun,
  npm, vlt, and the pnpm-compatible nub and aube binaries.
- `link_workspace_packages` follows the manager's resolution rules. Nub links
  workspace packages for bare version specifiers like npm, yarn, and bun even
  when its lockfile format is pnpm. Aube uses pnpm settings when its lockfile
  format is pnpm and `aube-workspace.yaml` exists.
- `read_catalogs` reads vlt catalogs from `vlt.json` and pnpm catalogs from the
  workspace file pnpm or aube reads. Berry and bun catalogs come from lockfile
  parsing.
- For wrapper managers with a pnpm lockfile format, `lockfile_path` and
  `read_lockfile` prefer the wrapper's native pnpm-format lockfile
  (`nub.lock` or the legacy `lock.yaml`, and `aube-lock.yaml`). With any other
  lockfile format, the wrapper uses the format's own lockfile path and reader.
- `with_resolved_nub_lockfile` re-probes the concrete lockfile format for nub
  and aube from disk. It is a no-op for native managers.

## Resolution

`JavaScriptWorkspace::resolve`
(`crates/turborepo-repository/src/bootstrap/javascript.rs`) is the single entry
point that resolves a JavaScript workspace:

1. It calls `JsPackageManager::resolve_package_manager` with the caller's
   `PackageManagerFallback` policy. The policy reads `packageManager`, then
   `devEngines.packageManager`, validates the declaration, maps the declared
   family and version to a concrete manager, and applies the fallback when
   allowed.
2. It reads the workspace source once for the configured globs and pnpm
   settings.
3. It compiles the globs with the manager's default exclusions and returns
   `ResolvedJavaScript` with the package manager, the declared version for
   display, the globs, and the pnpm settings.

Callers pass the fallback policy in and pass `ResolvedJavaScript` downstream
instead of resolving again. Workspace configuration has no process-wide cache,
so a later resolution, including `turbo watch` rediscovery, reads the current
files.

`PackageManagerFallback` is the single policy owner for declaration handling:

| Policy                     | Behavior                                                                                                                                                                                                    |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `DeclarationOnly`          | Use the declaration only. Any declaration error returns.                                                                                                                                                    |
| `InvalidDeclaration`       | A malformed legacy `packageManager` declaration or invalid version falls back to lockfile detection. A missing declaration or invalid `devEngines.packageManager` declaration stays an error.               |
| `Detect`                   | Any declaration error falls back to lockfile detection. A detection error surfaces.                                                                                                                         |
| `DetectKeepingDeclaration` | Any declaration error falls back to lockfile detection. When detection also fails, keep the declaration error, except for a declaration whose own fallback already failed and surfaced its detection error. |
| `DetectOrNpm`              | Any declaration error falls back to lockfile detection, then to npm.                                                                                                                                        |

The callers choose the policy explicitly:

| Caller                                            | Policy                                                                  |
| ------------------------------------------------- | ----------------------------------------------------------------------- |
| Root observation (`JavaScriptBootstrap::observe`) | `InvalidDeclaration`                                                    |
| Local package discovery                           | `Detect` when a missing manager is allowed, otherwise `DeclarationOnly` |
| Package graph construction                        | `DeclarationOnly`                                                       |
| `turbo info`                                      | `InvalidDeclaration`                                                    |
| `turbo generate`                                  | `DetectOrNpm`                                                           |
| Shim download                                     | `DetectOrNpm`                                                           |

The legacy helpers (`get_package_manager`, `read_or_detect_package_manager`, and
`detect_package_manager`) use the same declaration parser and detection code.
`get_package_manager` is declaration-only.
`read_or_detect_package_manager` uses `InvalidDeclaration`.

### Detection and wrappers

The legacy `packageManager` field accepts `name@semver` or `name@URL`.
`devEngines.packageManager` requires a name and a semver range limited to one
major version, and validates its lockfile family against the lockfile detected
on disk when one is present. An explicit declaration picks the pnpm major
(`pnpm6`, `pnpm`, `pnpm9`) and the Yarn flavor (`yarn` or `berry`).

Lockfile detection checks for a native aube lockfile, pnpm, npm, yarn, bun, and
vlt lockfiles, and reports an error when it finds more than one. Nub is detected
only from a declaration field: a `nub.lock` file alone does not select nub,
because nub reads and writes the project's existing lockfile format.

Aube can also be detected from its native `aube-lock.yaml`, and it reads and
writes the lockfile format already in the repository. When the declaration names
nub or aube, `nub::underlying_lockfile_manager` or
`aube::underlying_lockfile_manager` probes the lockfile on disk and returns the
concrete `LockfileFormat`.

## Explicit choices

These behaviors are deliberate and should stay when the model changes:

- Family names and declaration structure are shared with `turborepo-setup`
  through `turborepo-package-manager`. Version and filesystem policy stays in
  `turborepo-repository`.
- A `JsPackageManager` is derived from the family and lockfile format. The
  workspace source is not stored independently in configuration.
- Nub and aube keep their own binary identity while using the repository's
  concrete lockfile format. Their lockfile operations go through
  `LockfileFormat`, and their workspace source follows the table above.
- Nub links workspace packages for bare version specifiers, matching npm, yarn,
  and bun behavior, not pnpm's default.
- Pnpm per-workspace lockfile support belongs to `LockfileFormat::Pnpm` and
  reads the workspace globs from the same resolution.
- Detection order, declaration diagnostics, and unsupported or malformed
  declaration errors stay user-facing behavior. Changing one requires a
  deliberate decision and regression coverage.

## Related files

- `crates/turborepo-package-manager/src/lib.rs` contains `Family`, `Spec`, and
  `Entry`.
- `crates/turborepo-repository/src/package_manager/javascript.rs` contains
  `JsPackageManager`, `LockfileFormat`, `WorkspaceSource`, the wrapper
  constructors, and the regression table for all manager cases.
- `crates/turborepo-repository/src/package_manager/mod.rs` contains the
  re-exports, `PackageManagerFallback`, `resolve_package_manager`, declaration
  validation, lockfile detection, and manager behavior methods.
- `crates/turborepo-repository/src/package_manager/nub.rs` contains nub's native
  lockfile paths and underlying lockfile probe.
- `crates/turborepo-repository/src/package_manager/aube.rs` contains aube's
  underlying lockfile probe.
- `crates/turborepo-repository/src/package_manager/pnpm.rs` contains
  `PnpmVersion`, pnpm lockfile detection, and pnpm workspace settings.
- `crates/turborepo-repository/src/bootstrap/javascript.rs` contains
  `JavaScriptWorkspace::resolve` and `ResolvedJavaScript`.
- `crates/turborepo-repository/src/discovery.rs` uses the resolved globs for
  local package discovery.
- `crates/turborepo-repository/src/package_graph/builder.rs` resolves once and
  passes the result to the graph and toolchain.
- `crates/turborepo-cli/src/commands/generate.rs`,
  `crates/turborepo-cli/src/commands/info.rs`, and
  `crates/turborepo-shim/src/run.rs` are direct callers with their own fallback
  policies.
