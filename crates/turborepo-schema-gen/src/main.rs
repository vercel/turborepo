//! turbo-schema-gen: Generate JSON Schema and TypeScript types from Rust types
//!
//! This binary generates both `schema.json` and TypeScript type definitions
//! from the Rust source of truth in `turborepo-turbo-json`.
//!
//! ## Usage
//!
//! ```bash
//! # Generate JSON Schema to stdout
//! turbo-schema-gen schema
//!
//! # Generate TypeScript types to stdout  
//! turbo-schema-gen typescript
//!
//! # Write to files
//! turbo-schema-gen schema -o schema.json
//! turbo-schema-gen typescript -o types.ts
//! ```

use std::{fs, io::Write, path::PathBuf, str::FromStr};

use schemars::{schema::RootSchema, schema_for};
use ts_rs::TS;
use turborepo_turbo_json::{
    ArtifactFormat, ArtifactPlatform, DependencyPolicy, RawTurboJson, ToolPolicy,
};
use turborepo_types::{EnvMode, OutputLogsMode, UIMode};
use usage::{Cli as UsageCli, Subcommands};

pub mod typescript;

/// Generate JSON Schema and TypeScript types for turbo.json
#[derive(UsageCli, Debug)]
#[usage(name = "turbo-schema-gen")]
#[usage(about = "Generate JSON Schema and TypeScript types from Rust types")]
struct Cli {
    #[usage(subcommand)]
    command: Commands,
}

// A value-taking boolean, rather than usage-rs's default boolean switch.
#[derive(Debug)]
struct Pretty(bool);

impl std::fmt::Display for Pretty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Pretty {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<bool>()
            .map(Self)
            .map_err(|_| format!("invalid boolean value: {value}"))
    }
}

#[derive(Subcommands, Debug)]
enum Commands {
    /// Generate JSON Schema for turbo.json
    Schema {
        /// Output file path (defaults to stdout)
        #[usage(short = 'o', long)]
        output: Option<PathBuf>,

        /// Pretty print the JSON (default: true)
        #[usage(long, default_value_t = Pretty(true), default = "true")]
        pretty: Pretty,
    },

    /// Generate TypeScript type definitions
    Typescript {
        /// Output file path (defaults to stdout)
        #[usage(short = 'o', long)]
        output: Option<PathBuf>,
    },

    /// Verify generated files match current Rust types
    Verify {
        /// Path to existing schema.json
        #[usage(long)]
        schema: Option<PathBuf>,

        /// Path to existing TypeScript types
        #[usage(long)]
        typescript: Option<PathBuf>,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Schema { output, pretty } => {
            let schema = generate_schema();
            let json = if pretty.0 {
                serde_json::to_string_pretty(&schema)?
            } else {
                serde_json::to_string(&schema)?
            };

            write_output(&json, output.as_ref())?;
        }

        Commands::Typescript { output } => {
            let typescript = generate_typescript();
            write_output(&typescript, output.as_ref())?;
        }

        Commands::Verify { schema, typescript } => {
            let mut success = true;

            if let Some(schema_path) = schema
                && !verify_schema(&schema_path)?
            {
                success = false;
            }

            if let Some(ts_path) = typescript
                && !verify_typescript(&ts_path)?
            {
                success = false;
            }

            if !success {
                std::process::exit(1);
            }
        }
    }

    Ok(())
}

/// Generate the JSON Schema for turbo.json (both root and workspace schemas)
fn generate_schema() -> RootSchema {
    // Generate schema for RawTurboJson which is the complete turbo.json structure
    // This includes both root-level and workspace-level configurations
    let mut schema = schema_for!(RawTurboJson);

    // Add allowComments and allowTrailingCommas to the root schema
    // These tell editors like VSCode that JSONC (JSON with comments) is supported
    schema
        .schema
        .extensions
        .insert("allowComments".to_string(), serde_json::json!(true));
    schema
        .schema
        .extensions
        .insert("allowTrailingCommas".to_string(), serde_json::json!(true));

    schema
}

/// Generate TypeScript type definitions
fn generate_typescript() -> String {
    let mut output = String::new();

    // Enum types first (matching original order)
    add_type_decl::<OutputLogsMode>(&mut output, "");
    add_type_decl::<EnvMode>(&mut output, "");
    add_type_decl::<UIMode>(&mut output, "");
    add_type_decl::<ToolPolicy>(&mut output, "");
    add_type_decl::<DependencyPolicy>(&mut output, "");
    add_type_decl::<ArtifactPlatform>(&mut output, "");
    add_type_decl::<ArtifactFormat>(&mut output, "");

    // Simple type aliases for compatibility
    output.push_str("/**\n");
    output.push_str(
        " * This is a relative Unix-style path (e.g. `./src/index.ts` or `src/index.ts`).  \
         Absolute paths (e.g. `/tmp/foo`) are not valid.\n",
    );
    output.push_str(" */\n");
    output.push_str("export type RelativeUnixPath = string;\n");
    output.push_str("export type EnvWildcard = string;\n\n");

    // Generate interface types (in original file order)
    output.push_str(&generate_base_schema_interface());
    output.push_str(&generate_workspace_schema_interface());
    output.push_str(&generate_root_schema_interface());
    output.push_str(&generate_global_config_interface());
    output.push_str(&generate_setup_policy_interfaces());
    output.push_str(&generate_pipeline_interface());
    output.push_str(&generate_remote_cache_interface());
    output.push_str(&generate_permissions_interface());
    output.push_str(&generate_tag_rules_interface());
    output.push_str("export type BoundariesRulesMap = Record<string, TagRules>;\n\n");
    output.push_str(&generate_boundaries_config_interface());
    output.push_str(&generate_root_boundaries_config_interface());

    // Type guards at the end
    output.push_str("export const isRootSchemaV2 = (schema: Schema): schema is RootSchema =>\n");
    output.push_str("  !(\"extends\" in schema);\n\n");
    output.push_str("export const isWorkspaceSchemaV2 = (\n");
    output.push_str("  schema: Schema\n");
    output.push_str("): schema is WorkspaceSchema => !isRootSchemaV2(schema);\n\n");
    output.push_str("export type Schema = RootSchema | WorkspaceSchema;\n");

    output
}

/// Generate the Permissions interface
fn generate_permissions_interface() -> String {
    r#"export interface Permissions {
  /**
   * Lists which tags are allowed. Any tag not included will be banned
   * If omitted, all tags are permitted
   */
  allow?: Array<string>;
  /**
   * Lists which tags are banned.
   */
  deny?: Array<string>;
}

"#
    .to_string()
}

/// Generate the TagRules interface (Rule in Rust)
fn generate_tag_rules_interface() -> String {
    r#"interface TagRules {
  /**
   * Rules for a tag's dependencies. Restricts which packages a tag can import
   */
  dependencies?: Permissions;
  /**
   * Rules for a tag's dependents. Restricts which packages can import this tag.
   */
  dependents?: Permissions;
}

"#
    .to_string()
}

/// Generate the BoundariesConfig interface (for workspace configs)
fn generate_boundaries_config_interface() -> String {
    r#"export interface BoundariesConfig {
  /**
   * Declares any implicit dependencies, i.e. any dependency not declared in a package.json.
   * These can include dependencies automatically injected by a framework or a testing library.
   */
  implicitDependencies?: Array<string>;
  /**
   * Rules for a package's dependencies.
   *
   * Restricts which packages this package can import.
   */
  dependencies?: Permissions;
  /**
   * Rules for a package's dependents.
   *
   * Restricts which packages can import this package.
   */
  dependents?: Permissions;
}

"#
    .to_string()
}

/// Generate the RootBoundariesConfig interface (for root config)
fn generate_root_boundaries_config_interface() -> String {
    r#"export interface RootBoundariesConfig extends BoundariesConfig {
  /**
   * The boundaries rules for tags. Restricts which packages
   * can import a tag and which packages a tag can import
   */
  tags?: BoundariesRulesMap;
}

"#
    .to_string()
}

/// Generate the RemoteCache interface
fn generate_remote_cache_interface() -> String {
    r#"export interface RemoteCache {
  /**
   * Indicates if signature verification is enabled for requests to the remote cache. When
   * `true`, Turborepo will sign every uploaded artifact using the value of the environment
   * variable `TURBO_REMOTE_CACHE_SIGNATURE_KEY`. Turborepo will reject any downloaded artifacts
   * that have an invalid signature or are missing a signature.
   *
   * @defaultValue `false`
   */
  signature?: boolean;

  /**
   * Indicates if the remote cache is enabled. When `false`, Turborepo will disable
   * all remote cache operations, even if the repo has a valid token. If true, remote caching
   * is enabled, but still requires the user to login and link their repo to a remote cache.
   * Documentation: https://turborepo.dev/docs/core-concepts/remote-caching
   *
   * @defaultValue `true`
   */
  enabled?: boolean;

  /**
   * When enabled, any HTTP request will be preceded by an OPTIONS request to
   * determine if the request is supported by the endpoint.
   *
   * Documentation: https://developer.mozilla.org/en-US/docs/Web/HTTP/CORS#preflighted_requests
   *
   * @defaultValue `false`
   */
  preflight?: boolean;
  /**
   * Set endpoint for API calls to the remote cache.
   * Documentation: https://turborepo.dev/docs/core-concepts/remote-caching#self-hosting
   *
   * @defaultValue `"https://vercel.com/api"`
   */
  apiUrl?: string;
  /**
   * Set endpoint for requesting tokens during `turbo login`.
   * Documentation: https://turborepo.dev/docs/core-concepts/remote-caching#self-hosting
   *
   * @defaultValue `"https://vercel.com"`
   */
  loginUrl?: string;
  /**
   * Sets a timeout for remote cache operations. Value is given in seconds and
   * only whole values are accepted. If `0` is passed, then there is no timeout
   * for any cache operations.
   *
   * @defaultValue `30`
   */
  timeout?: number;
  /**
   * Sets a timeout for remote cache uploads. Value is given in seconds and
   * only whole values are accepted. If `0` is passed, then there is no timeout
   * for any remote cache uploads.
   *
   * @defaultValue `60`
   */
  uploadTimeout?: number;

  /**
   * The ID of the Remote Cache team. Value will be passed as `teamId` in the
   * querystring for all Remote Cache HTTP calls. Must start with `team_` or it will
   * not be used.
   */
  teamId?: string;

  /**
   * The slug of the Remote Cache team. Value will be passed as `slug` in the
   * querystring for all Remote Cache HTTP calls.
   */
  teamSlug?: string;
}

"#
    .to_string()
}

/// Generate the Pipeline interface (task definition)
fn generate_pipeline_interface() -> String {
    r#"export interface StartupInput {
  mode: "startup";
  globs?: Array<string>;
  withDefaults?: boolean;
}

export interface JitInput {
  mode: "jit";
  globs?: Array<string>;
  withDefaults?: boolean;
}

export interface DependencyOutputsInput {
  mode: "dependencyOutputs";
  from?: Array<string>;
  globs?: Array<string>;
}

export interface Pipeline {
  /**
   * A human-readable description of what this task does.
   *
   * This field is for documentation purposes only and does not affect
   * task execution or caching behavior.
   */
  description?: string;

  /**
   * Arbitrary string labels for this task. Package configurations replace
   * inherited tags by default; an empty array clears them. Include
   * `$TURBO_EXTENDS$` to append labels to inherited tags.
   *
   * @defaultValue `[]`
   */
  tags?: Array<string>;

  /**
   * The list of tasks that this task depends on.
   *
   * Prefixing an item in dependsOn with a ^ prefix tells turbo that this task depends
   * on the package's topological dependencies completing the task first.
   * (e.g. "A package's build tasks should only run once all of its workspace dependencies
   * have completed their own build commands.")
   *
   * Items in dependsOn without a ^ prefix express the relationships between tasks within the
   * same package (e.g. "A package's test and lint commands depend on its own build being
   * completed first.")
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#dependson
   *
   * @defaultValue `[]`
   */
  dependsOn?: Array<string>;

  /**
   * A list of environment variables that this task depends on.
   *
   * Note: If you are migrating from a turbo version 1.5 or below,
   * you may be used to prefixing your variables with a $.
   * You no longer need to use the $ prefix.
   * (e.g. $GITHUB_TOKEN → GITHUB_TOKEN)
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#env
   *
   * @defaultValue `[]`
   */
  env?: Array<EnvWildcard>;

  /**
   * An allowlist of environment variables that should be made available in this
   * task's environment, but should not contribute to the task's cache key,
   * e.g. `AWS_SECRET_KEY`.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#passthroughenv
   *
   * @defaultValue `null`
   */
  passThroughEnv?: null | Array<EnvWildcard>;

  /**
   * The set of glob patterns indicating a task's cacheable filesystem outputs.
   *
   * Turborepo captures task logs for all tasks. This enables us to cache tasks whose runs
   * produce no artifacts other than logs (such as linters). Logs are always treated as a
   * cacheable artifact and never need to be specified.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#outputs
   *
   * @defaultValue `[]`
   */
  outputs?: Array<string>;

  /**
   * Whether or not to cache the outputs of the task.
   *
   * Setting cache to false is useful for long-running "watch" or development mode tasks.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#cache
   *
   * @defaultValue `true`
   */
  cache?: boolean;

  /**
   * The set of glob patterns to consider as inputs to this task.
   *
   * Changes to files covered by these globs will cause a cache miss and
   * the task will be rerun.
   *
   * If a file has been changed that is **not** included in the set of globs,
   * it will not cause a cache miss.
   *
   * If omitted or empty, all files in the package are considered as inputs.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#inputs
   *
   * @defaultValue `[]`
   */
  inputs?: Array<string | StartupInput | JitInput | DependencyOutputsInput>;

  /**
   * Output mode for the task.
   *
   * "full": Displays all output
   *
   * "hash-only": Show only the hashes of the tasks
   *
   * "new-only": Only show output from cache misses
   *
   * "errors-only": Only show output from task failures
   *
   * "none": Hides all task output
   *
   * Documentation: https://turborepo.dev/docs/reference/run#--output-logs-option
   *
   * @defaultValue `"full"`
   */
  outputLogs?: OutputLogs;

  /**
   * Indicates whether the task exits or not. Setting `persistent` to `true` tells
   * turbo that this is a long-running task and will ensure that other tasks
   * cannot depend on it.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#persistent
   *
   * @defaultValue `false`
   */
  persistent?: boolean;

  /**
   * Mark a task as interactive allowing it to receive input from stdin.
   * Interactive tasks must be marked with "cache": false as the input
   * they receive from stdin can change the outcome of the task.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#interactive
   *
   * @defaultValue `false`
   */
  interactive?: boolean;

  /**
   * Label a persistent task as interruptible to allow it to be restarted by `turbo watch`.
   * `turbo watch` watches for changes to your packages and automatically
   * restarts tasks that are affected. However, if a task is persistent, it will
   * not be restarted by default. To enable restarting persistent tasks, set
   * `interruptible` to true.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#interruptible
   *
   * @defaultValue `false`
   */
  interruptible?: boolean;

  /**
   * A list of tasks that will run alongside this task.
   *
   * Tasks in this list will not be run until completion before this task starts execution.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#with
   *
   * @defaultValue `[]`
   */
  with?: Array<string>;
}

"#
    .to_string()
}

/// Generate the BaseSchema interface
fn generate_base_schema_interface() -> String {
    r#"export interface BaseSchema {
  /** @defaultValue `https://turborepo.dev/schema.v2.json` */
  $schema?: string;
  /**
   * An object representing the task dependency graph of your project. turbo interprets
   * these conventions to schedule, execute, and cache the outputs of tasks in
   * your project.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#tasks
   *
   * @defaultValue `{}`
   */

  // eslint-disable-next-line @typescript-eslint/consistent-indexed-object-style -- it's more readable to specify a name for the key
  tasks: {
    /**
     * The name of a task that can be executed by turbo. If turbo finds a workspace
     * package with a package.json scripts object with a matching key, it will apply the
     * pipeline task configuration to that npm script during execution.
     */
    [script: string]: Pipeline;
  };
}

"#
    .to_string()
}

/// Generate the WorkspaceSchema interface
fn generate_workspace_schema_interface() -> String {
    r#"/** A `turbo.json` file in a package in the monorepo (not the root) */
export interface WorkspaceSchema extends BaseSchema {
  /**
   * This key is only available in Workspace Configs
   * and cannot be used in your root turbo.json.
   *
   * Tells turbo to extend your root `turbo.json`
   * and overrides with the keys provided
   * in your Workspace Configs.
   *
   * Currently, only the "//" value is allowed.
   *
   * @defaultValue `["//"]`
   */
  extends: Array<string>;
  /**
   * Arbitrary string labels for this package. In the root configuration,
   * these labels apply to the root package.
   */
  tags?: Array<string>;
  /**
   * Configuration for `turbo boundaries` that is specific to this package
   */
  boundaries?: BoundariesConfig;
}

"#
    .to_string()
}

/// Generate the RootSchema interface
fn generate_root_schema_interface() -> String {
    r#"export interface RootSchema extends BaseSchema {
  /**
   * Arbitrary string labels for this package. In the root configuration,
   * these labels apply to the root package.
   */
  tags?: Array<string>;

  /**
   * Controls whether turbo maintains a root AGENTS.md block for AI agents.
   * Set to true to opt in to future automatic updates.
   *
   * @defaultValue `false`
   */
  agentGuidance?: boolean;

  /**
   * A list of globs to include in the set of implicit global hash dependencies.
   *
   * The contents of these files will be included in the global hashing
   * algorithm and affect the hashes of all tasks.
   *
   * This is useful for busting the cache based on:
   *
   * - .env files (not in Git)
   *
   * - any root level file that impacts package tasks
   * that are not represented in the traditional dependency graph
   * (e.g. a root tsconfig.json, jest.config.ts, .eslintrc, etc.)
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#globaldependencies
   *
   * @defaultValue `[]`
   */
  globalDependencies?: Array<string>;

  /**
   * A list of environment variables for implicit global hash dependencies.
   *
   * The variables included in this list will affect all task hashes.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#globalenv
   *
   * @defaultValue `[]`
   */
  globalEnv?: Array<EnvWildcard>;

  /**
   * An allowlist of environment variables that should be made available to all tasks,
   * but should not contribute to the task's cache key, e.g. `AWS_SECRET_KEY`.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#globalpassthroughenv
   *
   * @defaultValue `null`
   */
  globalPassThroughEnv?: null | Array<EnvWildcard>;

  /**
   * Configuration options that control how turbo interfaces with the remote cache.
   *
   * Documentation: https://turborepo.dev/docs/core-concepts/remote-caching
   *
   * @defaultValue `{}`
   */
  remoteCache?: RemoteCache;

  /**
   * Enable use of the UI for `turbo`.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#ui
   *
   * @defaultValue `"stream"`
   */
  ui?: UI;

  /**
   * Set/limit the maximum concurrency for task execution. Must be an integer greater than or equal to `1` or a percentage value like `50%`.
   *
   *  - Use `1` to force serial execution (one task at a time).
   *  - Use `100%` to use all available logical processors.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#concurrency
   *
   * @defaultValue `"10"`
   */
  concurrency?: string;

  /**
   * Disable package manager declaration checks in root `package.json`.
   *
   * This is highly discouraged as it leaves `turbo` dependent on system
   * configuration to infer the correct package manager.
   *
   * Some turbo features are disabled if this is set to true.
   *
   * @defaultValue `false`
   */
  dangerouslyDisablePackageManagerCheck?: boolean;

  /**
   * Specify the filesystem cache directory.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#cachedir
   *
   * @defaultValue `".turbo/cache"`
   */
  cacheDir?: RelativeUnixPath;

  /**
   * Maximum age of local cache entries before automatic eviction.
   *
   * Accepts a human-readable duration string (e.g. `"7d"`, `"24h"`, `"2w"`).
   * Set to `"0"` to disable eviction (the default).
   * Entries older than this value are removed at the start of each run.
   *
   * @defaultValue `"0"`
   */
  cacheMaxAge?: string;

  /**
   * Maximum total size of the local filesystem cache.
   *
   * Accepts a human-readable size string (e.g. `"10GB"`, `"500MB"`).
   * When exceeded, the oldest entries are evicted until the cache is
   * under the limit. Set to `"0"` to disable (the default).
   *
   * @defaultValue `"0"`
   */
  cacheMaxSize?: string;

  /**
   * Deprecated: The daemon is no longer used for `turbo run` and this option will be removed in version 3.0.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#daemon
   *
   * @defaultValue `false`
   */
  daemon?: boolean;

  /**
   * Turborepo's Environment Modes allow you to control which environment variables are available to a task at runtime:
   *
   * - `"strict"`: Filter environment variables to only those that are specified in the `env` and `globalEnv` keys in `turbo.json`.
   * - `"loose"`: Allow all environment variables for the process to be available.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#envmode
   *
   * @defaultValue `"strict"`
   */
  envMode?: EnvMode;

  /**
   * Configuration for `turbo boundaries`. Allows users to restrict a package's dependencies and dependents
   */
  boundaries?: RootBoundariesConfig;

  /**
   * When set to `true`, disables the update notification that appears when a new version of `turbo` is available.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#noupdatenotifier
   *
   * @defaultValue `false`
   */
  noUpdateNotifier?: boolean;

  /**
   * Global configuration block.
   *
   * When `futureFlags.globalConfiguration` is enabled, global settings
   * like `inputs`, `env`, `ui`, etc. are placed here instead of at the
   * top level.
   */
  global?: GlobalConfig;

  /**
   * Opt into breaking changes prior to major releases, experimental features, and beta features.
   *
   * @defaultValue `{}`
   */
  futureFlags?: FutureFlags;

  /**
   * Repository policy for `turbo setup`. Only allowed in the root turbo.json
   * and requires `futureFlags.experimentalSetup`.
   */
  setup?: SetupPolicy;
}

export interface FutureFlags {
  /**
   * Include file executable permissions in task hashes. Disabled by default.
   * Enabling this flag changes all task hashes. On Unix, any executable bit
   * marks a regular file as executable. On Windows, files are non-executable.
   * Symlink permissions and other permission bits do not affect hashes.
   *
   * @defaultValue `false`
   */
  hashFilePermissions?: boolean;
  /**
   * When using `outputLogs: "errors-only"`, show task hashes when tasks
   * complete successfully. This provides visibility into which tasks are
   * running without showing full output logs.
   *
   * @defaultValue `false`
   */
  errorsOnlyShowHash?: boolean;
  /**
   * Enable experimental OpenTelemetry exporter support.
   *
   * When enabled, Turborepo will honor the `experimentalObservability`
   * configuration block (if present) to send run summaries to an
   * observability backend.
   *
   * @defaultValue `false`
   */
  experimentalObservability?: boolean;
  /**
   * Enforce a minimum length of 32 bytes for
   * `TURBO_REMOTE_CACHE_SIGNATURE_KEY` when `remoteCache.signature` is
   * enabled. Short keys weaken the HMAC-SHA256 signature, making brute-force
   * tag collision feasible.
   *
   * @defaultValue `false`
   */
  longerSignatureKey?: boolean;
  /**
   * Use task-level `inputs` globs to determine which tasks are affected by
   * changed files when running with `--affected`. When enabled, only tasks
   * whose declared inputs match the changed files are selected, rather than
   * selecting all tasks in changed packages.
   *
   * @defaultValue `false`
   */
  affectedUsingTaskInputs?: boolean;
  /**
   * When GitHub Actions reports a base branch that is not available as a
   * local ref, fall back to `origin/<branch>`. This supports detached
   * checkouts where only remote-tracking refs are present.
   *
   * @defaultValue `false`
   */
  githubActionsRemoteBaseRefFallback?: boolean;
  /**
   * Use task-level `inputs` globs to determine which tasks to re-run when
   * files change in `turbo watch`. When enabled, only tasks whose declared
   * inputs match the changed files are re-executed, rather than re-running
   * all tasks in changed packages.
   *
   * @defaultValue `false`
   */
  watchUsingTaskInputs?: boolean;
  /**
   * Include files matching `globalDependencies` globs in the `turbo prune`
   * output. Without this flag, `globalDependencies` entries are preserved in
   * the pruned `turbo.json` but the actual files are not copied.
   *
   * @defaultValue `false`
   */
  pruneIncludesGlobalFiles?: boolean;
  /**
   * Resolve `--filter` at the task level instead of the package level.
   * Git-range filters (e.g. `--filter=[main]`) will match against task
   * `inputs` globs, and the `...` dependency/dependent syntax will
   * traverse the task graph in addition to the package graph.
   *
   * @defaultValue `false`
   */
  filterUsingTasks?: boolean;
  /**
   * Select requested task entrypoints according to whether the task resolves
   * a command in the repository. When any package can run a requested task,
   * packages without a command are skipped as entrypoints. Tasks with no
   * command anywhere remain available for graph-only orchestration.
   *
   * @defaultValue `false`
   */
  strictTaskEntrypointSelection?: boolean;
  /**
   * Move global configuration keys under a top-level `global` key.
   *
   * When enabled, keys like `globalDependencies`, `globalEnv`, `ui`,
   * etc. must be placed inside the `global` block with new names:
   * `globalDependencies` becomes `inputs`, `globalEnv` becomes `env`,
   * and `globalPassThroughEnv` becomes `passThroughEnv`.
   *
   * @defaultValue `false`
   */
  globalConfiguration?: boolean;
  /**
   * Treat the crates of a Cargo workspace as Turborepo packages.
   *
   * When enabled, Rust crates are discovered via `cargo metadata` and
   * participate in the package graph: they resolve in `--filter`
   * expressions, propagate `--affected`, and appear in `turbo query`.
   * Filtered builds execute each selected crate. Unfiltered builds prefer
   * entrypoints, falling back to libraries when no entrypoints exist.
   * Entrypoints also expose `run` and `dev`. The `test`, `check`, `lint`, and
   * `format` tasks are selectable per crate with `--filter`. An
   * unfiltered run executes one workspace-wide Cargo verification command;
   * filtered runs use the selected crates, or the workspace command when the
   * workspace package is selected directly.
   *
   * All crates implicitly register `build` and the verification tasks;
   * entrypoints with one binary also register `run` and `dev`. The workspace
   * package registers the verification tasks. Normal task definitions
   * configure or override these defaults, and package configuration can
   * exclude them with `extends: false`.
   *
   * Task caching uses Cargo-derived inputs and caches entrypoint build
   * deliverables. Library builds and formatting default to uncached. This
   * feature is experimental.
   *
   * @defaultValue `false`
   */
  experimentalCargoWorkspaces?: boolean;

  /**
   * Treat the members of a uv workspace as Turborepo packages.
   *
   * When enabled, Python packages are discovered from the root
   * `pyproject.toml`'s `[tool.uv.workspace]` members and participate in the
   * package graph: they resolve in `--filter` expressions, propagate
   * `--affected`, and appear in `turbo query`. Buildable packages register `build`
   * (`uv build --package`), and all packages register `format` and `check`.
   * Direct pytest declarations register ownership-scoped `test` tasks; the
   * user-named workspace package registers workspace-wide quality tasks.
   * External dependencies hash from `uv.lock` per
   * package, and `turbo prune` produces a reachability-pruned `uv.lock`
   * and root `pyproject.toml`. uv is the only supported Python package
   * manager. This feature is experimental.
   *
   * @defaultValue `false`
   */
  experimentalPythonWorkspaces?: boolean;

  /**
   * Treat the modules listed in a `go.work` file as Turborepo packages.
   *
   * When enabled, Go modules are discovered from the repository-root
   * `go.work` via the Go toolchain and participate in the package graph:
   * they resolve in `--filter` expressions, propagate `--affected`, and
   * appear in `turbo query`. This feature is experimental.
   *
   * @defaultValue `false`
   */
  experimentalGoWorkspaces?: boolean;

  /**
   * Opt into experimental setup features that are still in progress.
   *
   * All future setup surfaces must require this flag. The `turbo.lock`
   * format is unstable. This parser-only foundation ships no setup commands
   * and does not interpret `turbo.lock` or change run or hash behavior.
   *
   * @defaultValue `false`
   */
  experimentalSetup?: boolean;
}

"#
    .to_string()
}

/// Generate the GlobalConfig interface
fn generate_global_config_interface() -> String {
    r#"export interface GlobalConfig {
  /**
   * A list of globs for files that implicitly affect all tasks.
   *
   * These files are prepended to every task's `inputs` instead of being
   * included in the global hash. Tasks can exclude specific files via
   * negation globs (e.g. `"inputs": ["$TURBO_DEFAULT$", "!$TURBO_ROOT$/tsconfig.json"]`).
   *
   * Replaces `globalDependencies` when `futureFlags.globalConfiguration` is enabled.
   *
   * @defaultValue `[]`
   */
  inputs?: Array<string>;

  /**
   * A list of environment variables for implicit global hash dependencies.
   *
   * Replaces `globalEnv` when `futureFlags.globalConfiguration` is enabled.
   *
   * @defaultValue `[]`
   */
  env?: Array<EnvWildcard>;

  /**
   * An allowlist of environment variables that should be made available to all tasks,
   * but should not contribute to the task's cache key.
   *
   * Replaces `globalPassThroughEnv` when `futureFlags.globalConfiguration` is enabled.
   *
   * @defaultValue `null`
   */
  passThroughEnv?: null | Array<EnvWildcard>;

  /**
   * Configuration options that control how turbo interfaces with the remote cache.
   *
   * Documentation: https://turborepo.dev/docs/core-concepts/remote-caching
   *
   * @defaultValue `{}`
   */
  remoteCache?: RemoteCache;

  /**
   * Enable use of the UI for `turbo`.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#ui
   *
   * @defaultValue `"stream"`
   */
  ui?: UI;

  /**
   * Set/limit the maximum concurrency for task execution.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#concurrency
   *
   * @defaultValue `"10"`
   */
  concurrency?: string;

  /**
   * Disable package manager declaration checks in root `package.json`.
   *
   * @defaultValue `false`
   */
  dangerouslyDisablePackageManagerCheck?: boolean;

  /**
   * Specify the filesystem cache directory.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#cachedir
   *
   * @defaultValue `".turbo/cache"`
   */
  cacheDir?: RelativeUnixPath;

  /**
   * Maximum age of local cache entries before automatic eviction.
   *
   * Accepts a human-readable duration string (e.g. `"7d"`, `"24h"`, `"2w"`).
   * Set to `"0"` to disable eviction (the default).
   * Entries older than this value are removed at the start of each run.
   *
   * @defaultValue `"0"`
   */
  cacheMaxAge?: string;

  /**
   * Maximum total size of the local filesystem cache.
   *
   * Accepts a human-readable size string (e.g. `"10GB"`, `"500MB"`).
   * When exceeded, the oldest entries are evicted until the cache is
   * under the limit. Set to `"0"` to disable (the default).
   *
   * @defaultValue `"0"`
   */
  cacheMaxSize?: string;

  /**
   * Deprecated: The daemon is no longer used for `turbo run`.
   *
   * @defaultValue `false`
   */
  daemon?: boolean;

  /**
   * Turborepo's Environment Modes allow you to control which environment variables are available to a task at runtime.
   *
   * Documentation: https://turborepo.dev/docs/reference/configuration#envmode
   *
   * @defaultValue `"strict"`
   */
  envMode?: EnvMode;

  /**
   * When set to `true`, disables the update notification.
   *
   * @defaultValue `false`
   */
  noUpdateNotifier?: boolean;
}

"#
    .to_string()
}

/// Generate the SetupPolicy and ToolchainSetupPolicy interfaces
fn generate_setup_policy_interfaces() -> String {
    r#"export interface SetupPolicy {
  /**
   * How `turbo setup` prepares tools for every toolchain.
   *
   * - `"managed"`: Provision the locked version for this repository.
   * - `"skip"`: Neither provision nor verify the tool, which also skips the toolchain's dependencies.
   *
   * Without `setup`, `turbo setup` infers what to prepare from native
   * declaration files, and detected tools are managed. Toolchain keys
   * override root values.
   */
  tools?: ToolPolicy;

  /**
   * How `turbo setup` prepares dependencies for every toolchain.
   *
   * - `"locked"`: Install from the committed ecosystem lockfile without changing it.
   * - `"skip"`: Do not install dependencies.
   */
  dependencies?: DependencyPolicy;

  /** Setup policy for the JavaScript toolchain. */
  javascript?: ToolchainSetupPolicy;

  /** Setup policy for the Rust toolchain. Requires `futureFlags.experimentalCargoWorkspaces`. */
  rust?: ToolchainSetupPolicy;

  /** Setup policy for the Python toolchain. Requires `futureFlags.experimentalPythonWorkspaces`. */
  python?: ToolchainSetupPolicy;

  /** Setup policy for the Go toolchain. Requires `futureFlags.experimentalGoWorkspaces`. */
  go?: ToolchainSetupPolicy;

  /**
   * The registries that `turbo setup` asks where an additional tool comes
   * from, in order. Without it, only `"aqua"` is asked. Leave `"aqua"` out to
   * block it.
   */
  registries?: SetupRegistry[];

  /** Tools that no built-in adapter manages, keyed by tool ID. */
  additionalTools?: Record<string, AdditionalTool>;

  /**
   * Credential-free HTTPS mirrors for setup downloads. `turbo.lock` keeps the
   * official URLs, and environment variables override these values.
   */
  mirrors?: SetupMirrors;

  /**
   * Toolchain IDs in the order `turbo setup` installs their dependencies,
   * one at a time. Without it, every toolchain's installer runs at the same
   * time. Set it when one ecosystem's install needs another's dependencies,
   * such as a Python build hook that runs npm.
   *
   * It must list each of the repository's toolchains exactly once; a
   * missing, unknown, or repeated toolchain is an error.
   */
  dependencyInstallOrder?: string[];
}

export interface SetupMirrors {
  /** Replaces `https://nodejs.org/dist` for Node.js release metadata and archives. */
  node?: string;

  /** Replaces `https://registry.npmjs.org` for npm, pnpm, and Yarn packages. */
  npmRegistry?: string;

  /** Replaces the `https://github.com` origin for Bun releases, keeping official paths. */
  bun?: string;

  /** Replaces the `https://releases.astral.sh` origin for uv, keeping official paths. */
  uv?: string;

  /** Replaces the `https://releases.astral.sh` origin for CPython, keeping official paths. */
  python?: string;

  /** Replaces `https://go.dev` and `https://dl.google.com` for Go, keeping official paths. */
  go?: string;

  /** Replaces the `https://static.rust-lang.org` origin for rustup and Rust, keeping official paths. */
  rust?: string;
}

/**
 * A registry that `turbo setup` asks where an additional tool comes from.
 * `"aqua"` is the registry built into `turbo`. An object is a registry file
 * in the repository.
 */
export type SetupRegistry = "aqua" | SetupRegistryDeclaration;

export interface SetupRegistryDeclaration {
  /**
   * The name that `from` and `turbo.lock` use for this registry: a lowercase
   * letter, then lowercase letters, digits, `-`, or `_`. It cannot be `aqua`.
   */
  name: string;

  /**
   * The registry file, as a path relative to the repository root that ends in
   * `.yaml` or `.yml`.
   */
  path: string;
}

/**
 * A tool that `turbo setup` installs. A string is the exact version of a tool
 * that a registry knows by its tool ID.
 */
export type AdditionalTool = string | AdditionalToolDeclaration;

export interface AdditionalToolDeclaration {
  /** The exact version of the tool. Ranges and channels are not allowed. */
  version: string;

  /**
   * The registry entry that provides the downloads, as a registry from
   * `setup.registries`, `:`, and a package ID, such as `aqua:jj-vcs/jj`.
   * Without `from` and `artifacts`, the registries are asked for the tool ID
   * in order. Not allowed with `artifacts`.
   */
  from?: string;

  /**
   * Artifacts keyed by platform. Platforms without an artifact are
   * unsupported. Not allowed with `from`.
   */
  artifacts?: Partial<Record<ArtifactPlatform, AdditionalToolArtifact>>;
}

export interface AdditionalToolArtifact {
  /** HTTPS download URL without credentials, a query, or a fragment. */
  url: string;

  /** Lowercase hex SHA-256 digest of the downloaded bytes. */
  sha256: string;

  /** `binary` for a single executable file, or the archive format. */
  format: ArtifactFormat;

  /** The single top-level archive directory. Omit it for archives without one. */
  rootPrefix?: string;

  /** Executable names mapped to paths relative to `rootPrefix` or the archive top level. */
  executables: Record<string, string>;
}

export interface ToolchainSetupPolicy {
  /** How `turbo setup` prepares this toolchain's tools. */
  tools?: ToolPolicy;

  /** How `turbo setup` prepares this toolchain's dependencies. */
  dependencies?: DependencyPolicy;
}

"#
    .to_string()
}

/// Add a type declaration with an optional doc comment
fn add_type_decl<T: TS>(output: &mut String, description: &str) {
    let decl = T::decl();
    if !decl.is_empty() {
        if !description.is_empty() {
            output.push_str(&format!("/** {} */\n", description));
        }
        output.push_str("export ");
        output.push_str(&format_type_decl(&decl));
        output.push('\n');
    }
}

fn format_type_decl(decl: &str) -> String {
    if decl.len() + "export ".len() <= 80 || !decl.contains(" | ") {
        return decl.to_string();
    }

    let Some((name, variants)) = decl.trim_end_matches(';').split_once(" = ") else {
        return decl.to_string();
    };

    let mut formatted = format!("{name} =\n");
    for (index, variant) in variants.split(" | ").enumerate() {
        if index > 0 {
            formatted.push('\n');
        }
        formatted.push_str("  | ");
        formatted.push_str(variant);
    }
    formatted.push(';');
    formatted
}

/// Write output to file or stdout
fn write_output(content: &str, path: Option<&PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    match path {
        Some(path) => {
            // Ensure parent directory exists
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, content)?;
            turborepo_stdio::stderrln!("Wrote output to {}", path.display());
        }
        None => {
            turborepo_stdio::stdout().write_all(content.as_bytes())?;
        }
    }
    Ok(())
}

/// Verify that the existing schema matches what we would generate
fn verify_schema(path: &PathBuf) -> Result<bool, Box<dyn std::error::Error>> {
    let existing = fs::read_to_string(path)?;
    let generated = serde_json::to_string_pretty(&generate_schema())?;

    // Normalize both for comparison (parse and re-serialize)
    let existing_value: serde_json::Value = serde_json::from_str(&existing)?;
    let generated_value: serde_json::Value = serde_json::from_str(&generated)?;

    if existing_value == generated_value {
        turborepo_stdio::stderrln!("Schema verification passed: {}", path.display());
        Ok(true)
    } else {
        turborepo_stdio::stderrln!("Schema verification FAILED: {}", path.display());
        turborepo_stdio::stderrln!("Generated schema differs from existing file.");
        turborepo_stdio::stderrln!(
            "Run `turbo-schema-gen schema -o {}` to update.",
            path.display()
        );
        Ok(false)
    }
}

/// Verify that the existing TypeScript types match what we would generate
fn verify_typescript(path: &PathBuf) -> Result<bool, Box<dyn std::error::Error>> {
    let existing = fs::read_to_string(path)?;
    let generated = generate_typescript();

    // Simple string comparison (could be smarter about whitespace)
    if existing.trim() == generated.trim() {
        turborepo_stdio::stderrln!("TypeScript verification passed: {}", path.display());
        Ok(true)
    } else {
        turborepo_stdio::stderrln!("TypeScript verification FAILED: {}", path.display());
        turborepo_stdio::stderrln!("Generated types differ from existing file.");
        turborepo_stdio::stderrln!(
            "Run `turbo-schema-gen typescript -o {}` to update.",
            path.display()
        );
        Ok(false)
    }
}

#[cfg(test)]
mod cli_tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::OsStr,
        path::PathBuf,
    };

    use super::{Cli, Commands};

    struct TypeScriptInterface {
        extends: Option<String>,
        keys: BTreeSet<String>,
    }

    fn interface_property_name(line: &str) -> Option<String> {
        let first = line.chars().next()?;
        if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
            return None;
        }
        for (index, character) in line.char_indices().skip(1) {
            if character.is_ascii_alphanumeric() || character == '_' || character == '$' {
                continue;
            }
            return (character == '?' || character == ':').then(|| line[..index].to_string());
        }
        None
    }

    fn parse_typescript_interfaces(typescript: &str) -> BTreeMap<String, TypeScriptInterface> {
        let mut interfaces = BTreeMap::new();
        let mut lines = typescript.lines();
        let mut in_block_comment = false;

        while let Some(line) = lines.next() {
            let trimmed = line.trim();
            if in_block_comment {
                if trimmed.contains("*/") {
                    in_block_comment = false;
                }
                continue;
            }
            if trimmed.starts_with("/*") {
                if !trimmed.contains("*/") {
                    in_block_comment = true;
                }
                continue;
            }
            if trimmed.starts_with("//") {
                continue;
            }

            let header = trimmed.strip_prefix("export ").unwrap_or(trimmed);
            let Some(rest) = header.strip_prefix("interface ") else {
                continue;
            };
            let Some(header) = rest.strip_suffix('{') else {
                continue;
            };
            let mut words = header.split_whitespace();
            let name = words
                .next()
                .unwrap_or_else(|| panic!("interface without a name: {trimmed}"))
                .to_string();
            let extends = match (words.next(), words.next()) {
                (None, _) => None,
                (Some("extends"), Some(base)) => Some(base.to_string()),
                (Some(word), _) => panic!("unexpected interface header: {word}"),
            };

            let mut keys = BTreeSet::new();
            let mut depth = 1usize;
            for body_line in lines.by_ref() {
                let trimmed = body_line.trim();
                if in_block_comment {
                    if trimmed.contains("*/") {
                        in_block_comment = false;
                    }
                    continue;
                }
                if trimmed.starts_with("/*") {
                    if !trimmed.contains("*/") {
                        in_block_comment = true;
                    }
                    continue;
                }
                if trimmed.starts_with("//") {
                    continue;
                }

                if depth == 1
                    && let Some(key) = interface_property_name(trimmed)
                {
                    keys.insert(key);
                }
                depth += body_line.matches('{').count();
                depth -= body_line.matches('}').count();
                if depth == 0 {
                    break;
                }
            }

            interfaces.insert(name, TypeScriptInterface { extends, keys });
        }

        interfaces
    }

    fn typescript_keys(
        name: &str,
        interfaces: &BTreeMap<String, TypeScriptInterface>,
    ) -> BTreeSet<String> {
        fn collect(
            name: &str,
            interfaces: &BTreeMap<String, TypeScriptInterface>,
            visiting: &mut BTreeSet<String>,
        ) -> BTreeSet<String> {
            assert!(
                visiting.insert(name.to_string()),
                "TypeScript interface inheritance cycles at {name}"
            );
            let interface = interfaces
                .get(name)
                .unwrap_or_else(|| panic!("missing TypeScript interface {name}"));
            let mut keys = interface.keys.clone();
            if let Some(base) = &interface.extends {
                keys.extend(collect(base, interfaces, visiting));
            }
            visiting.remove(name);
            keys
        }

        collect(name, interfaces, &mut BTreeSet::new())
    }

    #[test]
    fn typescript_keys_match_schema_keys() {
        let schema = serde_json::to_value(super::generate_schema()).unwrap();
        let typescript = super::generate_typescript();
        let interfaces = parse_typescript_interfaces(&typescript);

        let mut root_keys = typescript_keys("RootSchema", &interfaces);
        root_keys.extend(typescript_keys("WorkspaceSchema", &interfaces));
        let schema_root_keys = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            root_keys, schema_root_keys,
            "the root and workspace TypeScript interfaces must cover every top-level turbo.json \
             key"
        );

        let mut object_definitions = BTreeSet::new();
        for (name, definition) in schema["definitions"].as_object().unwrap() {
            let Some(properties) = definition.get("properties").and_then(|p| p.as_object()) else {
                continue;
            };
            object_definitions.insert(name.clone());
            let schema_keys = properties.keys().cloned().collect::<BTreeSet<_>>();
            let ts_keys = match name.as_str() {
                // Boundary `tags` are root-only, so the workspace interface
                // omits them while the root interface extends it with `tags`.
                "BoundariesConfig" => {
                    let workspace_keys = typescript_keys("BoundariesConfig", &interfaces);
                    let expected_workspace_keys = schema_keys
                        .iter()
                        .filter(|key| key.as_str() != "tags")
                        .cloned()
                        .collect::<BTreeSet<_>>();
                    assert_eq!(
                        workspace_keys, expected_workspace_keys,
                        "workspace BoundariesConfig keys do not match the schema minus root-only \
                         tags"
                    );
                    typescript_keys("RootBoundariesConfig", &interfaces)
                }
                // TypeScript narrows the structured input by mode, while the
                // schema keeps one shared object shape.
                "StructuredInput" => ["StartupInput", "JitInput", "DependencyOutputsInput"]
                    .into_iter()
                    .flat_map(|interface| typescript_keys(interface, &interfaces))
                    .collect(),
                _ => typescript_keys(name, &interfaces),
            };
            assert_eq!(
                ts_keys, schema_keys,
                "TypeScript keys for {name} do not match the schema"
            );
        }

        let mut expected_interfaces = object_definitions;
        expected_interfaces.remove("StructuredInput");
        expected_interfaces.extend(
            [
                "BaseSchema",
                "RootSchema",
                "WorkspaceSchema",
                "RootBoundariesConfig",
                "StartupInput",
                "JitInput",
                "DependencyOutputsInput",
            ]
            .map(str::to_string),
        );
        assert_eq!(
            interfaces.keys().cloned().collect::<BTreeSet<_>>(),
            expected_interfaces,
            "TypeScript interfaces must match the schema object definitions"
        );
    }

    #[test]
    fn experimental_setup_is_an_optional_boolean_future_flag() {
        let schema = serde_json::to_value(super::generate_schema()).unwrap();
        let flags = &schema["definitions"]["FutureFlags"];
        let setup = &flags["properties"]["experimentalSetup"];
        assert_eq!(setup["type"], "boolean");
        assert_eq!(setup["default"], false);
        assert!(
            flags["required"]
                .as_array()
                .is_none_or(|fields| !fields.contains(&serde_json::json!("experimentalSetup")))
        );
        assert!(super::generate_root_schema_interface().contains("experimentalSetup?: boolean;"));
        assert!(!super::generate_workspace_schema_interface().contains("futureFlags"));
    }

    #[test]
    fn hash_file_permissions_is_an_optional_boolean_future_flag() {
        let schema = serde_json::to_value(super::generate_schema()).unwrap();
        let flags = &schema["definitions"]["FutureFlags"];
        let permissions = &flags["properties"]["hashFilePermissions"];
        assert_eq!(permissions["type"], "boolean");
        assert_eq!(permissions["default"], false);
        assert!(
            flags["required"]
                .as_array()
                .is_none_or(|fields| !fields.contains(&serde_json::json!("hashFilePermissions")))
        );
        assert!(super::generate_typescript().contains("hashFilePermissions?: boolean;"));
    }

    #[test]
    fn setup_policy_is_an_optional_root_object() {
        let schema = serde_json::to_value(super::generate_schema()).unwrap();
        let setup = &schema["properties"]["setup"]["anyOf"][0]["$ref"];
        assert_eq!(setup, "#/definitions/SetupPolicy");
        let tools = &schema["definitions"]["ToolPolicy"]["enum"];
        assert_eq!(tools, &serde_json::json!(["managed", "skip"]));
        assert!(super::generate_typescript().contains("export interface ToolchainSetupPolicy {"));
        let tool = &schema["definitions"]["AdditionalTool"]["anyOf"];
        assert_eq!(
            tool[1]["$ref"], "#/definitions/AdditionalToolDeclaration",
            "{tool}"
        );
        assert_eq!(
            schema["definitions"]["AdditionalToolDeclaration"]["required"],
            serde_json::json!(["version"])
        );
        assert_eq!(
            schema["definitions"]["AdditionalToolArtifact"]["required"],
            serde_json::json!(["executables", "format", "sha256", "url"])
        );
        assert!(
            super::generate_typescript()
                .contains("additionalTools?: Record<string, AdditionalTool>;")
        );
        let registry = &schema["definitions"]["SetupRegistry"]["anyOf"];
        assert_eq!(
            registry[1]["$ref"], "#/definitions/SetupRegistryDeclaration",
            "{registry}"
        );
        assert_eq!(
            schema["definitions"]["BuiltinRegistry"]["enum"],
            serde_json::json!(["aqua"])
        );
        assert_eq!(
            schema["definitions"]["SetupRegistryDeclaration"]["required"],
            serde_json::json!(["name", "path"])
        );
        assert!(super::generate_typescript().contains("registries?: SetupRegistry[];"));
        assert!(super::generate_root_schema_interface().contains("setup?: SetupPolicy;"));
        assert!(!super::generate_workspace_schema_interface().contains("setup?"));
    }

    #[test]
    fn task_tags_are_optional_string_arrays() {
        let schema = serde_json::to_value(super::generate_schema()).unwrap();
        let pipeline = &schema["definitions"]["Pipeline"];
        let tags = &pipeline["properties"]["tags"];
        assert_eq!(tags["type"], serde_json::json!(["array", "null"]));
        assert_eq!(tags["items"]["$ref"], "#/definitions/String");
        assert!(
            pipeline["required"]
                .as_array()
                .is_none_or(|fields| { !fields.contains(&serde_json::json!("tags")) })
        );
        assert!(super::generate_pipeline_interface().contains("tags?: Array<string>;"));
        assert!(super::generate_pipeline_interface().contains("`$TURBO_EXTENDS$`"));
        assert!(
            tags["description"]
                .as_str()
                .unwrap()
                .contains("`$TURBO_EXTENDS$`")
        );
    }

    #[test]
    fn package_tags_are_supported_in_root_and_workspace_types() {
        let schema = serde_json::to_value(super::generate_schema()).unwrap();
        let tags = &schema["properties"]["tags"];
        assert_eq!(tags["anyOf"][0]["$ref"], "#/definitions/Array_of_String");
        let description = tags["description"].as_str().unwrap();
        assert!(description.contains("Arbitrary string labels"));
        assert!(description.contains("root package"));
        for interface in [
            super::generate_root_schema_interface(),
            super::generate_workspace_schema_interface(),
        ] {
            assert!(interface.contains("tags?: Array<string>;"));
            assert!(interface.contains("Arbitrary string labels"));
            assert!(interface.contains("root package"));
        }
    }

    #[test]
    fn schema_defaults_and_explicit_values() {
        let Cli {
            command: Commands::Schema { output, pretty },
        } = Cli::parse_from(&[OsStr::new("schema")]).unwrap()
        else {
            panic!("expected schema command");
        };
        assert!(output.is_none());
        assert!(pretty.0);

        let Cli {
            command: Commands::Schema { output, pretty },
        } = Cli::parse_from(&[
            OsStr::new("schema"),
            OsStr::new("-o"),
            OsStr::new("schema.json"),
            OsStr::new("--pretty"),
            OsStr::new("false"),
        ])
        .unwrap()
        else {
            panic!("expected schema command");
        };
        assert_eq!(output, Some(PathBuf::from("schema.json")));
        assert!(!pretty.0);
    }

    #[test]
    fn typescript_and_verify_flags() {
        let Cli {
            command: Commands::Typescript { output },
        } = Cli::parse_from(&[
            OsStr::new("typescript"),
            OsStr::new("--output"),
            OsStr::new("types.ts"),
        ])
        .unwrap()
        else {
            panic!("expected typescript command");
        };
        assert_eq!(output, Some(PathBuf::from("types.ts")));

        let Cli {
            command: Commands::Verify { schema, typescript },
        } = Cli::parse_from(&[
            OsStr::new("verify"),
            OsStr::new("--schema"),
            OsStr::new("schema.json"),
            OsStr::new("--typescript"),
            OsStr::new("types.ts"),
        ])
        .unwrap()
        else {
            panic!("expected verify command");
        };
        assert_eq!(schema, Some(PathBuf::from("schema.json")));
        assert_eq!(typescript, Some(PathBuf::from("types.ts")));
    }

    #[test]
    fn help_and_invalid_arguments() {
        use usage::embedded::Outcome;

        for args in [
            vec![OsStr::new("--help")],
            vec![OsStr::new("schema"), OsStr::new("--help")],
        ] {
            let argv: Vec<_> = args.iter().map(|arg| arg.to_os_string()).collect();
            let Outcome::Exit(exit) = Cli::embedded_outcome(&argv) else {
                panic!("expected help");
            };
            assert_eq!(exit.code, 0);
            assert!(exit.text.contains("--output") || exit.text.contains("schema"));
        }

        for args in [
            vec![OsStr::new("unknown")],
            vec![
                OsStr::new("schema"),
                OsStr::new("--pretty"),
                OsStr::new("no"),
            ],
            vec![OsStr::new("verify"), OsStr::new("--unknown")],
        ] {
            let argv: Vec<_> = args.iter().map(|arg| arg.to_os_string()).collect();
            let Outcome::Exit(exit) = Cli::embedded_outcome(&argv) else {
                panic!("expected parse error");
            };
            assert_ne!(exit.code, 0);
            assert!(exit.stderr);
        }
    }
}
