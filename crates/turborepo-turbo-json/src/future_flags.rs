//! Future flags for enabling experimental or upcoming features
//!
//! This module contains the `FutureFlags` structure which allows users to
//! opt-in to experimental features before they become the default behavior.
//!
//! ## Usage
//!
//! Future flags can be configured in the root `turbo.json`:
//!
//! ```json
//! {
//!   "futureFlags": {
//!     "affectedUsingTaskInputs": true
//!   }
//! }
//! ```
//!
//! Note: Future flags are only allowed in the root `turbo.json` and will cause
//! an error if specified in workspace packages.

use biome_deserialize_macros::Deserializable;
use schemars::JsonSchema;
use serde::Serialize;
use ts_rs::TS;

// The one declaration of every future flag. A row names the flag's Rust field,
// the key it uses in `turbo.json` and TypeScript, and its documentation. The
// struct, its defaults, and every TypeScript form are generated from the rows.
macro_rules! future_flags {
    (
        $(
            $(#[$meta:meta])*
            $field:ident => $key:literal
        ),+ $(,)?
    ) => {
        /// Opt into breaking changes prior to major releases, experimental
        /// features, and beta features.
        #[derive(Serialize, Default, Debug, Copy, Clone, Deserializable, PartialEq, Eq, JsonSchema)]
        #[serde(rename_all = "camelCase")]
        #[schemars(rename_all = "camelCase")]
        #[deserializable()]
        pub struct FutureFlags {
            $(
                $(#[$meta])*
                #[serde(default)]
                pub $field: bool,
            )+
        }

        // Manual TS impl because `#[derive(TS)]` conflicts with the
        // `Deserializable` derive. Every form renders the same field list.
        impl TS for FutureFlags {
            type WithoutGenerics = Self;
            type OptionInnerType = Self;

            fn name() -> String {
                "FutureFlags".to_string()
            }

            fn inline() -> String {
                format!("{{ {} }}", FutureFlags::typescript_fields())
            }

            fn inline_flattened() -> String {
                Self::inline()
            }

            fn decl() -> String {
                format!(
                    "type FutureFlags = {{ {} }};",
                    FutureFlags::typescript_fields()
                )
            }

            fn decl_concrete() -> String {
                Self::decl()
            }

            fn dependencies() -> Vec<ts_rs::Dependency> {
                vec![]
            }
        }

        impl FutureFlags {
            fn typescript_fields() -> String {
                [$( $key ),+]
                    .iter()
                    .map(|key| format!("{key}?: boolean"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
    };
}

future_flags! {
    /// Include file executable permissions in task hashes. Disabled by default.
    /// Enabling this flag changes all task hashes. On Unix, any executable bit
    /// marks a regular file as executable. On Windows, files are
    /// non-executable. Symlink permissions and other permission bits do not
    /// affect hashes.
    ///
    /// @defaultValue `false`
    hash_file_permissions => "hashFilePermissions",

    /// When using `outputLogs: "errors-only"`, show task hashes when tasks
    /// complete successfully. This provides visibility into which tasks are
    /// running without showing full output logs.
    ///
    /// @defaultValue `false`
    errors_only_show_hash => "errorsOnlyShowHash",

    /// Enable experimental OpenTelemetry exporter support.
    ///
    /// When enabled, Turborepo will honor the `experimentalObservability`
    /// configuration block (if present) to send run summaries to an
    /// observability backend.
    ///
    /// @defaultValue `false`
    experimental_observability => "experimentalObservability",

    /// Enforce a minimum length of 32 bytes for
    /// `TURBO_REMOTE_CACHE_SIGNATURE_KEY` when `remoteCache.signature` is
    /// enabled. Short keys weaken the HMAC-SHA256 signature, making
    /// brute-force tag collision feasible.
    ///
    /// @defaultValue `false`
    longer_signature_key => "longerSignatureKey",

    /// Use task-level `inputs` globs to determine which tasks are affected by
    /// changed files when running with `--affected`. When enabled, only tasks
    /// whose declared inputs match the changed files are selected, rather than
    /// selecting all tasks in changed packages. `turbo query`'s
    /// `affectedPackages` reports the owners of affected tasks, including
    /// dependents connected only by explicit task dependencies. `turbo prune`
    /// retains task dependency owners and their package dependencies, including
    /// across enabled toolchains, in addition to its package-based closure.
    ///
    /// @defaultValue `false`
    affected_using_task_inputs => "affectedUsingTaskInputs",

    /// When GitHub Actions reports a base branch that is not available as a
    /// local ref, fall back to `origin/<branch>`. This supports detached
    /// checkouts where only remote-tracking refs are present.
    ///
    /// @defaultValue `false`
    github_actions_remote_base_ref_fallback => "githubActionsRemoteBaseRefFallback",

    /// Use task-level `inputs` globs to determine which tasks to re-run when
    /// files change in `turbo watch`. When enabled, only tasks whose declared
    /// inputs match the changed files are re-executed, rather than re-running
    /// all tasks in changed packages.
    ///
    /// @defaultValue `false`
    watch_using_task_inputs => "watchUsingTaskInputs",

    /// Include files matching `globalDependencies` globs in the `turbo prune`
    /// output. Without this flag, `globalDependencies` entries are preserved in
    /// the pruned `turbo.json` but the actual files are not copied.
    ///
    /// @defaultValue `false`
    prune_includes_global_files => "pruneIncludesGlobalFiles",

    /// Resolve `--filter` at the task level instead of the package level.
    /// Git-range filters (e.g. `--filter=[main]`) will match against task
    /// `inputs` globs, and the `...` dependency/dependent syntax will
    /// traverse the task graph in addition to the package graph.
    ///
    /// @defaultValue `false`
    filter_using_tasks => "filterUsingTasks",

    /// Select requested task entrypoints according to whether the task resolves
    /// a command in the repository. When any package can run a requested task,
    /// packages without a command are not used as entrypoints. Tasks with no
    /// command anywhere remain available for graph-only orchestration, and
    /// missing tasks reached as dependencies remain in the Task Graph.
    ///
    /// @defaultValue `false`
    strict_task_entrypoint_selection => "strictTaskEntrypointSelection",

    /// Move global configuration keys under a top-level `global` key.
    ///
    /// When enabled, keys like `globalDependencies`, `globalEnv`, `ui`,
    /// etc. must be placed inside the `global` block with new names:
    /// `globalDependencies` becomes `inputs`, `globalEnv` becomes `env`,
    /// and `globalPassThroughEnv` becomes `passThroughEnv`.
    ///
    /// @defaultValue `false`
    global_configuration => "globalConfiguration",

    /// Treat the crates of a Cargo workspace as Turborepo packages.
    ///
    /// When enabled, Rust crates are discovered via `cargo metadata` and
    /// participate in the package graph: they resolve in `--filter`
    /// expressions, propagate `--affected`, and appear in `turbo query`.
    /// Filtered builds execute each selected crate. Unfiltered builds prefer
    /// entrypoints, falling back to libraries when no entrypoints exist.
    /// Entrypoints also expose `run` and `dev`. The `test`, `check`, `lint`,
    /// and `format` tasks are selectable per crate with `--filter`. An
    /// unfiltered run executes one workspace-wide
    /// Cargo verification command; filtered runs use the selected crates,
    /// or the workspace command when the workspace package is selected
    /// directly.
    ///
    /// All crates implicitly register `build` and the verification tasks;
    /// entrypoints with one binary also register `run` and `dev`. The workspace
    /// package registers the verification tasks. Normal task definitions
    /// configure or override these defaults, and package configuration can
    /// exclude them with `extends: false`.
    ///
    /// Task caching uses Cargo-derived inputs and caches entrypoint build
    /// deliverables. Library builds and formatting default to uncached. This
    /// feature is experimental.
    ///
    /// @defaultValue `false`
    experimental_cargo_workspaces => "experimentalCargoWorkspaces",

    /// Treat the members of a uv workspace as Turborepo packages.
    ///
    /// When enabled, Python packages are discovered from the root
    /// `pyproject.toml`'s `[tool.uv.workspace]` members and participate in the
    /// package graph: they resolve in `--filter` expressions, propagate
    /// `--affected`, and appear in `turbo query`. Buildable packages register
    /// `build` (`uv build --package`), and all packages register `format` and
    /// `check`. Direct pytest declarations register ownership-scoped `test`
    /// tasks; the user-named workspace package registers workspace-wide
    /// quality tasks. External dependencies hash from `uv.lock` per package,
    /// and `turbo prune` produces a reachability-pruned `uv.lock` and root
    /// `pyproject.toml`. uv is the only supported Python package manager. This
    /// feature is experimental.
    ///
    /// @defaultValue `false`
    experimental_python_workspaces => "experimentalPythonWorkspaces",

    /// Treat the modules listed in a `go.work` file as Turborepo packages.
    ///
    /// When enabled, Go modules are discovered from the repository-root
    /// `go.work` via the Go toolchain and participate in the package graph:
    /// they resolve in `--filter` expressions, propagate `--affected`, and
    /// appear in `turbo query`. This feature is experimental.
    ///
    /// @defaultValue `false`
    experimental_go_workspaces => "experimentalGoWorkspaces",

    /// Allow task definitions to declare the command they run via the
    /// `command` field, replacing the toolchain's own resolution
    /// (package.json scripts, Cargo verb tables). Using `command` without
    /// this flag is a hard error — silently ignoring it would change what
    /// executes.
    #[schemars(skip)]
    experimental_task_command => "experimentalTaskCommand",

    /// Opt into experimental setup features that are still in progress.
    ///
    /// All future setup surfaces must require this flag. Setup invocation
    /// requires it; help is available without it. The `turbo.lock` format is
    /// unstable. Only parsing and help are implemented; provisioning,
    /// planning, and checking return a diagnostic. Setup does not interpret
    /// `turbo.lock` or change run or hash behavior.
    ///
    /// @defaultValue `false`
    experimental_setup => "experimentalSetup",
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag_keys() -> Vec<String> {
        serde_json::to_value(FutureFlags::default())
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn hash_file_permissions_defaults_to_false_and_parses() {
        assert!(!FutureFlags::default().hash_file_permissions);
        for (json, expected) in [
            (r#"{}"#, false),
            (r#"{"futureFlags":{}}"#, false),
            (r#"{"futureFlags":{"hashFilePermissions":false}}"#, false),
            (r#"{"futureFlags":{"hashFilePermissions":true}}"#, true),
        ] {
            let raw = crate::RawRootTurboJson::parse(json, "turbo.json").unwrap();
            assert_eq!(
                raw.future_flags
                    .as_ref()
                    .map(|flags| flags.as_inner().hash_file_permissions)
                    .unwrap_or_default(),
                expected
            );
            let raw: crate::RawTurboJson = raw.try_into().unwrap();
            let config = crate::TurboJson::try_from(raw).unwrap();
            assert_eq!(config.future_flags.hash_file_permissions, expected);
        }
    }

    #[test]
    fn every_flag_parses_a_boolean_and_rejects_other_values() {
        let keys = flag_keys();
        assert!(!keys.is_empty());
        for key in keys {
            let raw = crate::RawRootTurboJson::parse(
                &format!(r#"{{"futureFlags":{{"{key}":true}}}}"#),
                "turbo.json",
            )
            .unwrap();
            let flags = raw.future_flags.as_ref().unwrap().as_inner();
            let serialized = serde_json::to_value(flags).unwrap();
            for (other, value) in serialized.as_object().unwrap() {
                assert_eq!(value, &serde_json::Value::Bool(other == &key), "{other}");
            }

            let err = crate::RawRootTurboJson::parse(
                &format!(r#"{{"futureFlags":{{"{key}":"yes"}}}}"#),
                "turbo.json",
            )
            .unwrap_err();
            assert!(!err.diagnostics.is_empty(), "{key}");
        }
    }

    #[test]
    fn future_flags_are_optional_in_all_typescript_forms() {
        for typescript in [
            FutureFlags::inline(),
            FutureFlags::inline_flattened(),
            FutureFlags::decl(),
            FutureFlags::decl_concrete(),
        ] {
            assert!(typescript.contains("experimentalSetup?: boolean"));
            assert!(typescript.contains("hashFilePermissions?: boolean"));
        }
    }

    #[test]
    fn every_typescript_form_lists_the_declared_keys_in_one_order() {
        let inline = FutureFlags::inline();
        let body = inline
            .strip_prefix("{ ")
            .and_then(|rest| rest.strip_suffix(" }"))
            .unwrap();
        assert_eq!(FutureFlags::inline_flattened(), inline);
        assert_eq!(
            FutureFlags::decl(),
            format!("type FutureFlags = {{ {body} }};")
        );
        assert_eq!(FutureFlags::decl_concrete(), FutureFlags::decl());

        let mut typescript_keys: Vec<&str> = body
            .split(", ")
            .map(|field| field.strip_suffix("?: boolean").unwrap())
            .collect();
        let mut json_keys = flag_keys();
        json_keys.sort();
        typescript_keys.sort();
        assert_eq!(typescript_keys, json_keys);
    }
}
