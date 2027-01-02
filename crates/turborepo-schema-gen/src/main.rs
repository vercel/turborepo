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
use turborepo_turbo_json::RawTurboJson;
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
    typescript::generate_typescript(&generate_schema())
}

/// Write output to file or stdout
fn write_output(content: &str, path: Option<&PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    match path {
        Some(path) => {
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

fn schema_matches(existing: &str, generated: &RootSchema) -> Result<bool, serde_json::Error> {
    let existing_value: serde_json::Value = serde_json::from_str(existing)?;
    let generated_value = serde_json::to_value(generated)?;
    Ok(existing_value == generated_value)
}

fn typescript_matches(existing: &str, generated: &str) -> bool {
    existing.trim() == generated.trim()
}

/// Verify that the existing schema matches what we would generate
fn verify_schema(path: &PathBuf) -> Result<bool, Box<dyn std::error::Error>> {
    let existing = fs::read_to_string(path)?;

    if schema_matches(&existing, &generate_schema())? {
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

    if typescript_matches(&existing, &generate_typescript()) {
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
    use std::{ffi::OsStr, path::PathBuf};

    use super::{
        Cli, Commands, generate_schema, generate_typescript, schema_matches, typescript_matches,
    };

    const CHECKED_IN_SCHEMA: &str =
        include_str!("../../../packages/turbo-types/schemas/schema.json");
    const CHECKED_IN_TYPESCRIPT: &str =
        include_str!("../../../packages/turbo-types/src/types/config-v2.ts");

    #[test]
    fn verify_comparators_match_checked_in_contracts_and_reject_drift() {
        let generated_schema = generate_schema();
        assert!(
            schema_matches(CHECKED_IN_SCHEMA, &generated_schema).unwrap(),
            "checked-in packages/turbo-types/schemas/schema.json must match generated schema"
        );

        let parsed: serde_json::Value = serde_json::from_str(CHECKED_IN_SCHEMA).unwrap();
        let minified = serde_json::to_string(&parsed).unwrap();
        assert!(
            schema_matches(&minified, &generated_schema).unwrap(),
            "schema_matches must ignore JSON formatting differences"
        );

        let mut missing_key = parsed.clone();
        missing_key["properties"]
            .as_object_mut()
            .unwrap()
            .remove("setup")
            .expect("checked-in schema should define setup");
        assert!(
            !schema_matches(&missing_key.to_string(), &generated_schema).unwrap(),
            "schema_matches must reject a missing top-level key"
        );

        let mut renamed_key = parsed.clone();
        let future_flags = renamed_key["definitions"]["FutureFlags"]["properties"]
            .as_object_mut()
            .unwrap();
        let value = future_flags
            .remove("experimentalSetup")
            .expect("checked-in schema should define experimentalSetup");
        future_flags.insert("experimental_setup".to_string(), value);
        assert!(
            !schema_matches(&renamed_key.to_string(), &generated_schema).unwrap(),
            "schema_matches must reject a renamed wire key"
        );

        let mut extra_key = parsed;
        extra_key["definitions"]["Pipeline"]["properties"]
            .as_object_mut()
            .unwrap()
            .insert(
                "extraTaskKey".to_string(),
                serde_json::json!({ "type": "string" }),
            );
        assert!(
            !schema_matches(&extra_key.to_string(), &generated_schema).unwrap(),
            "schema_matches must reject an extra nested key"
        );

        let generated_typescript = generate_typescript();
        assert!(
            typescript_matches(CHECKED_IN_TYPESCRIPT, &generated_typescript),
            "checked-in packages/turbo-types/src/types/config-v2.ts must match generated \
             TypeScript"
        );
        assert!(typescript_matches(
            &format!("\n{CHECKED_IN_TYPESCRIPT}\n"),
            &generated_typescript
        ));

        let missing_ts = CHECKED_IN_TYPESCRIPT.replacen("  setup?: SetupPolicy;\n", "", 1);
        assert_ne!(missing_ts, CHECKED_IN_TYPESCRIPT);
        assert!(!typescript_matches(&missing_ts, &generated_typescript));

        let renamed_ts = CHECKED_IN_TYPESCRIPT.replacen(
            "  hashFilePermissions?: boolean;",
            "  hash_file_permissions?: boolean;",
            1,
        );
        assert_ne!(renamed_ts, CHECKED_IN_TYPESCRIPT);
        assert!(!typescript_matches(&renamed_ts, &generated_typescript));

        let extra_ts = CHECKED_IN_TYPESCRIPT.replacen(
            "  setup?: SetupPolicy;\n",
            "  setup?: SetupPolicy;\n  extraKey?: string;\n",
            1,
        );
        assert_ne!(extra_ts, CHECKED_IN_TYPESCRIPT);
        assert!(!typescript_matches(&extra_ts, &generated_typescript));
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
